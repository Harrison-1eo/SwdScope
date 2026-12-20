use swdscope_core::{Result, ScalarSpec, ScalarValue, SwdScopeError, WriteCommand};

/// Result of validating and converting an engineering write value exactly once.
#[derive(Debug, Clone)]
pub(crate) struct PreparedWrite {
    pub(crate) typed: ScalarValue,
    pub(crate) applied: f64,
}

fn invalid_value(message: String) -> SwdScopeError {
    SwdScopeError::InvalidValue(message)
}

/// Validates scaling metadata, optional engineering-range envelope and the typed conversion.
///
/// The worker and every transport call this shared helper so they agree on the exact typed
/// value that must be written and verified by readback.
pub(crate) fn prepare_write_value(cmd: &WriteCommand) -> Result<PreparedWrite> {
    let var = &cmd.var;
    let path = &var.canonical_path;
    let scale = var.scale;
    let offset = var.offset;

    if !scale.is_finite() || scale == 0.0 {
        return Err(invalid_value(format!(
            "variable '{path}' has non-invertible scale {scale}; live tuning is refused \
             (scale must be finite and nonzero)"
        )));
    }
    if !offset.is_finite() {
        return Err(invalid_value(format!(
            "variable '{path}' has non-finite offset {offset}; live tuning is refused"
        )));
    }

    let allowed_range = match cmd.allowed_range {
        Some((min, max)) => {
            if !min.is_finite() || !max.is_finite() {
                return Err(invalid_value(format!(
                    "allowed tuning range [{min}, {max}] for '{path}' must have finite bounds"
                )));
            }
            if min > max {
                return Err(invalid_value(format!(
                    "allowed tuning range for '{path}' is inverted: min {min} > max {max}"
                )));
            }
            Some((min, max))
        }
        None => None,
    };

    const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0; // 2^53
    let identity_scaling = scale == 1.0 && offset == 0.0;
    let exact_direct = if identity_scaling {
        match (&cmd.value, var.value_type) {
            (ScalarValue::Unsigned(u), ScalarSpec::U64) => Some(ScalarValue::Unsigned(*u)),
            (ScalarValue::Signed(i), ScalarSpec::I64) => Some(ScalarValue::Signed(*i)),
            (
                ScalarValue::Unsigned(u),
                ScalarSpec::Bitfield {
                    bit_width,
                    signed: false,
                    ..
                },
            ) if bit_width == 64 || *u < (1_u64 << bit_width) => Some(ScalarValue::Unsigned(*u)),
            (
                ScalarValue::Signed(i),
                ScalarSpec::Bitfield {
                    bit_width,
                    signed: true,
                    ..
                },
            ) if bit_width == 64
                || (*i >= -(1_i64 << (bit_width - 1)) && *i < (1_i64 << (bit_width - 1))) =>
            {
                Some(ScalarValue::Signed(*i))
            }
            _ => None,
        }
    } else {
        None
    };
    if exact_direct.is_none() {
        let direct_large = match &cmd.value {
            ScalarValue::Unsigned(u) => *u > MAX_EXACT_INTEGER as u64,
            ScalarValue::Signed(i) => i.unsigned_abs() > MAX_EXACT_INTEGER as u64,
            _ => false,
        };
        if direct_large {
            return Err(invalid_value(format!(
                "value for '{path}' is a 64-bit integer above the exact f64 range (2^53); \
                 it cannot be scaled or range-checked without silently changing the typed value"
            )));
        }
    }

    let eng = cmd.value.as_f64();
    if !eng.is_finite() {
        return Err(invalid_value(format!(
            "value {eng} for '{path}' is not finite"
        )));
    }
    if let Some((min, max)) = allowed_range {
        // The UI sends the already-quantized engineering value (for example the nearest f32),
        // so allow only representation-level rounding around an inclusive boundary. Integer
        // types still get strict inclusive checks apart from negligible f64 arithmetic noise.
        let low_tolerance = bound_tolerance(var, min);
        let high_tolerance = bound_tolerance(var, max);
        if eng < min - low_tolerance || eng > max + high_tolerance {
            return Err(invalid_value(format!(
                "value {eng} for '{path}' is outside allowed tuning range [{min}, {max}]"
            )));
        }
    }
    let raw = var.unapply_scaling(eng);
    if !raw.is_finite() {
        return Err(invalid_value(format!(
            "value {eng} for '{path}' cannot be converted to a finite raw value with scale {scale}"
        )));
    }
    if is_wide_integer_spec(var.value_type)
        && exact_direct.is_none()
        && raw.abs() > MAX_EXACT_INTEGER
    {
        return Err(invalid_value(format!(
            "raw value {raw} for '{path}' exceeds the exact JSON/f64 range (2^53); \
             refusing a silently rounded 64-bit integer write"
        )));
    }
    if let Some(exact) = &exact_direct
        && allowed_range.is_some()
    {
        let exact_abs = match exact {
            ScalarValue::Unsigned(u) => *u,
            ScalarValue::Signed(i) => i.unsigned_abs(),
            _ => 0,
        };
        if exact_abs > MAX_EXACT_INTEGER as u64 {
            return Err(invalid_value(format!(
                "64-bit integer value for '{path}' exceeds 2^53 and cannot be checked exactly \
                 against a tuning range; refusing the ambiguous range check"
            )));
        }
    }
    let typed = match exact_direct {
        Some(value) => value,
        None => var
            .value_type
            .try_from_f64(raw)
            .map_err(|e| invalid_value(format!("invalid value for '{path}': {e}")))?,
    };
    if let Some(variants) = var.enum_variants.as_deref()
        && !variants.is_empty()
    {
        let actual: i128 = match typed {
            ScalarValue::Unsigned(u) => i128::from(u),
            ScalarValue::Signed(i) => i128::from(i),
            other => other.as_f64() as i128,
        };
        if !variants
            .iter()
            .any(|(value, _)| i128::from(*value) == actual)
        {
            return Err(invalid_value(format!(
                "value {actual} for enum '{path}' is not one of the declared enumerators"
            )));
        }
    }
    let applied = var.apply_scaling(typed.as_f64());
    if !applied.is_finite() {
        return Err(invalid_value(format!(
            "value {eng} for '{path}' cannot be represented as a finite engineering value"
        )));
    }

    if let Some((min, max)) = allowed_range {
        let low_tolerance = bound_tolerance(var, min);
        let high_tolerance = bound_tolerance(var, max);
        if applied < min - low_tolerance || applied > max + high_tolerance {
            return Err(invalid_value(format!(
                "value {eng} for '{path}' converts to {applied}, outside allowed tuning range \
                 [{min}, {max}]"
            )));
        }
    }

    Ok(PreparedWrite { typed, applied })
}

fn is_wide_integer_spec(spec: ScalarSpec) -> bool {
    match spec {
        ScalarSpec::U64 | ScalarSpec::I64 => true,
        ScalarSpec::Bitfield { bit_width, .. } => bit_width > 53,
        _ => false,
    }
}

/// ULP at a finite non-negative magnitude. Zero and non-finite inputs deliberately
/// have no tolerance: a zero-width range must accept only an exact zero.
fn ulp_f64(magnitude: f64) -> f64 {
    let a = magnitude.abs();
    if a == 0.0 || !a.is_finite() {
        return 0.0;
    }
    let bits = a.to_bits();
    let next = f64::from_bits(bits + 1);
    if next.is_finite() {
        next - a
    } else {
        a - f64::from_bits(bits - 1)
    }
}

/// Tolerance around one inclusive engineering bound. Only F32 quantization is
/// allowed a real slack: exactly the distance from the raw bound to the nearest
/// F32 (the value `try_from_f64` produces), scaled back to engineering units.
/// That distance is at most half the *nearer-side* ULP, including asymmetric
/// power-of-two boundaries. Scaled types additionally get one f64 ULP for the
/// two arithmetic operations. Unscaled integers and F64 have zero tolerance.
fn bound_tolerance(var: &swdscope_core::WatchVariable, bound: f64) -> f64 {
    if !bound.is_finite() {
        return 0.0;
    }
    let quantization = if matches!(var.value_type, ScalarSpec::F32) {
        let raw_bound = var.unapply_scaling(bound);
        let rounded = raw_bound as f32;
        if rounded.is_finite() {
            (rounded as f64 - raw_bound).abs() * var.scale.abs()
        } else {
            0.0
        }
    } else {
        0.0
    };
    let arithmetic = if var.scale == 1.0 && var.offset == 0.0 {
        0.0
    } else {
        ulp_f64(bound)
    };
    quantization + arithmetic
}

#[cfg(test)]
mod tests {
    use super::*;
    use swdscope_core::{Endianness, WatchVariable};

    fn cmd(
        spec: ScalarSpec,
        scale: f64,
        offset: f64,
        value: f64,
        allowed_range: Option<(f64, f64)>,
    ) -> WriteCommand {
        WriteCommand {
            var_id: swdscope_core::VariableId(1),
            var: WatchVariable {
                canonical_path: "ram.value".into(),
                address: 0x2000_0000,
                endian: Endianness::Little,
                value_type: spec,
                read_only: false,
                enum_variants: None,
                unit: None,
                scale,
                offset,
            },
            value: ScalarValue::Float(value),
            allowed_range,
        }
    }

    #[test]
    fn rejects_non_finite_or_non_invertible_scale_and_bad_ranges() {
        for scale in [0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = prepare_write_value(&cmd(ScalarSpec::F32, scale, 0.0, 1.0, None))
                .expect_err("bad scale must be rejected");
            assert!(err.to_string().contains("non-invertible scale"), "{err}");
        }
        for small_scale in [1e-16, 1e-100, 1e-300] {
            let prepared =
                prepare_write_value(&cmd(ScalarSpec::F32, small_scale, 0.0, small_scale, None))
                    .expect("finite nonzero invertible scale must be accepted");
            assert_eq!(prepared.typed.as_f64(), 1.0);
        }
        let err = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, f64::NAN, 1.0, None))
            .expect_err("non-finite offset must be rejected");
        assert!(err.to_string().contains("non-finite offset"), "{err}");

        let err = prepare_write_value(&cmd(
            ScalarSpec::F32,
            1.0,
            0.0,
            1.0,
            Some((0.0, f64::INFINITY)),
        ))
        .expect_err("non-finite range bound must be rejected");
        assert!(err.to_string().contains("finite bounds"), "{err}");
        let err = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, 1.0, Some((2.0, 1.0))))
            .expect_err("inverted range must be rejected");
        assert!(err.to_string().contains("inverted"), "{err}");
        let err = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, f64::NAN, Some((0.0, 1.0))))
            .expect_err("non-finite value must be rejected");
        assert!(err.to_string().contains("not finite"), "{err}");
    }

    #[test]
    fn inclusive_allowed_range_rejects_outside_and_allows_quantized_f32_boundary() {
        assert!(
            prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, 1.0, Some((0.0, 1.0)))).is_ok()
        );
        let low = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, -0.01, Some((0.0, 1.0))))
            .expect_err("below range");
        assert!(
            low.to_string().contains("outside allowed tuning range"),
            "{low}"
        );
        let high = prepare_write_value(&cmd(ScalarSpec::I16, 1.0, 0.0, 1.01, Some((0.0, 1.0))))
            .expect_err("above range");
        assert!(
            high.to_string().contains("outside allowed tuning range"),
            "{high}"
        );
        let integer_rounding =
            prepare_write_value(&cmd(ScalarSpec::U8, 1.0, 0.0, 0.6, Some((0.2, 0.8))))
                .expect_err("rounded value outside range must be rejected");
        assert!(
            integer_rounding.to_string().contains("converts to"),
            "{integer_rounding}"
        );

        // The GUI may send the nearest f32 representation of a boundary draft.
        let max_f32 = 0.1_f32 as f64; // 0.10000000149011612
        let prepared =
            prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, max_f32, Some((0.0, 0.1))))
                .expect("half-ULP quantization at boundary is accepted");
        assert_eq!(prepared.typed, ScalarValue::Float(max_f32));

        let scaled =
            prepare_write_value(&cmd(ScalarSpec::I16, 0.1, 10.0, 11.0, Some((10.0, 12.0))))
                .expect("invertible scaling");
        assert_eq!(scaled.typed, ScalarValue::Signed(10));
        assert!((scaled.applied - 11.0).abs() < 1e-12);
    }

    #[test]
    fn tuning_envelope_tolerance_is_half_ulp_only_and_large_integers_are_exact() {
        // One F32 ULP above an inclusive max is a real out-of-range value, not
        // representation noise; a zero-width range accepts only zero.
        let next_f32 = f32::from_bits(1.0_f32.to_bits() + 1) as f64;
        let err = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, next_f32, Some((0.0, 1.0))))
            .expect_err("next f32 above max must be rejected");
        assert!(
            err.to_string().contains("outside allowed tuning range"),
            "{err}"
        );
        let err = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, 5e-16, Some((0.0, 0.0))))
            .expect_err("zero-width range must not accept a subnormal value");
        assert!(
            err.to_string().contains("outside allowed tuning range"),
            "{err}"
        );
        // Power-of-two boundaries have asymmetric spacing below and above. One
        // full lower-side f32 step must not be accepted as quantization slack.
        let prev_f32 = f32::from_bits(1.0_f32.to_bits() - 1) as f64;
        for range in [(1.0, 1.0), (0.99999999, 2.0)] {
            let err = prepare_write_value(&cmd(ScalarSpec::F32, 1.0, 0.0, prev_f32, Some(range)))
                .expect_err(
                    "a full lower-side f32 step below a power-of-two bound must be rejected",
                );
            assert!(
                err.to_string().contains("outside allowed tuning range"),
                "{range:?}: {err}"
            );
        }
        let scaled_prev = (f32::from_bits(16.0_f32.to_bits() - 1) as f64) * 0.25;
        let err = prepare_write_value(&cmd(
            ScalarSpec::F32,
            0.25,
            0.0,
            scaled_prev,
            Some((4.0, 8.0)),
        ))
        .expect_err("scaled power-of-two lower-side step must be rejected");
        assert!(
            err.to_string().contains("outside allowed tuning range"),
            "{err}"
        );
        let err = prepare_write_value(&cmd(
            ScalarSpec::U64,
            1.0,
            0.0,
            10_000_000_000_000_008.0,
            Some((0.0, 1e16)),
        ))
        .expect_err("integer identity scaling must have zero range tolerance");
        assert!(
            err.to_string().contains("outside allowed tuning range"),
            "{err}"
        );

        // Direct 64-bit integer writes keep their exact typed value instead of
        // round-tripping through f64.
        let mut exact = cmd(ScalarSpec::U64, 1.0, 0.0, 0.0, None);
        exact.value = ScalarValue::Unsigned(9_007_199_254_740_993);
        let prepared = prepare_write_value(&exact).expect("unscaled U64 is exact without a range");
        assert_eq!(prepared.typed, ScalarValue::Unsigned(9_007_199_254_740_993));
        exact.allowed_range = Some((0.0, 1e19));
        assert!(
            prepare_write_value(&exact)
                .expect_err("range check above 2^53 must fail closed")
                .to_string()
                .contains("cannot be checked exactly")
        );
        exact.allowed_range = None;
        exact.var.scale = 2.0;
        assert!(
            prepare_write_value(&exact)
                .expect_err("large integer scaling through f64 must be refused")
                .to_string()
                .contains("cannot be scaled or range-checked")
        );

        // A legal engineering input whose raw U64 exceeds 2^53 through scaling
        // must not be silently rounded either.
        let err = prepare_write_value(&cmd(
            ScalarSpec::U64,
            0.5,
            0.0,
            4_503_599_627_370_497.0,
            None,
        ))
        .expect_err("scaled raw U64 above 2^53 must be rejected");
        assert!(
            err.to_string().contains("exceeds the exact JSON/f64 range"),
            "{err}"
        );
    }
}
