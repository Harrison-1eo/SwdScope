use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SwdScopeError};
use crate::memory::MemoryRegion;

/// Compact runtime identifier assigned to an actively watched variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct VariableId(pub u32);

/// Target memory byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Endianness {
    #[default]
    Little,
    Big,
}

/// Specification of how a scalar leaf variable is stored in target memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScalarSpec {
    Bool,
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    U64,
    I64,
    F32,
    F64,
    /// Bitfield inside an enclosing integer storage container (1, 2, 4, or 8 bytes).
    /// `bit_offset` is counted from the LSB of the decoded container value.
    Bitfield {
        container_bytes: u8,
        bit_offset: u8,
        bit_width: u8,
        signed: bool,
    },
}

/// Decoded typed scalar value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ScalarValue {
    Bool(bool),
    Unsigned(u64),
    Signed(i64),
    Float(f64),
}

impl ScalarValue {
    pub fn as_f64(self) -> f64 {
        match self {
            ScalarValue::Bool(b) => {
                if b {
                    1.0
                } else {
                    0.0
                }
            }
            ScalarValue::Unsigned(u) => u as f64,
            ScalarValue::Signed(i) => i as f64,
            ScalarValue::Float(f) => f,
        }
    }

    /// Lossy conversion used by legacy encoders/display helpers. Values outside
    /// `i64` saturate instead of wrapping to a negative value; use
    /// [`Self::try_as_i64`] when exact integer semantics matter.
    pub fn as_i64(self) -> i64 {
        match self {
            ScalarValue::Bool(b) => i64::from(b),
            ScalarValue::Unsigned(u) => i64::try_from(u).unwrap_or(i64::MAX),
            ScalarValue::Signed(i) => i,
            ScalarValue::Float(f) => {
                if f.is_nan() {
                    0
                } else {
                    f.round().clamp(i64::MIN as f64, i64::MAX as f64) as i64
                }
            }
        }
    }

    /// Exact conversion to an enum key / signed integer where possible. Large
    /// unsigned values and fractional or non-finite floats deliberately return
    /// `None` instead of aliasing a different integer value.
    pub fn try_as_i64(self) -> Option<i64> {
        match self {
            ScalarValue::Bool(b) => Some(i64::from(b)),
            ScalarValue::Unsigned(u) => i64::try_from(u).ok(),
            ScalarValue::Signed(i) => Some(i),
            ScalarValue::Float(f) => {
                if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < 2_f64.powi(63) {
                    Some(f as i64)
                } else {
                    None
                }
            }
        }
    }

    pub fn from_f64_for_spec(val: f64, spec: ScalarSpec) -> Self {
        match spec {
            ScalarSpec::Bool => ScalarValue::Bool(val != 0.0),
            ScalarSpec::U8 => ScalarValue::Unsigned(val.clamp(0.0, u8::MAX as f64).round() as u64),
            ScalarSpec::I8 => {
                ScalarValue::Signed(val.clamp(i8::MIN as f64, i8::MAX as f64).round() as i64)
            }
            ScalarSpec::U16 => {
                ScalarValue::Unsigned(val.clamp(0.0, u16::MAX as f64).round() as u64)
            }
            ScalarSpec::I16 => {
                ScalarValue::Signed(val.clamp(i16::MIN as f64, i16::MAX as f64).round() as i64)
            }
            ScalarSpec::U32 => {
                ScalarValue::Unsigned(val.clamp(0.0, u32::MAX as f64).round() as u64)
            }
            ScalarSpec::I32 => {
                ScalarValue::Signed(val.clamp(i32::MIN as f64, i32::MAX as f64).round() as i64)
            }
            ScalarSpec::U64 => ScalarValue::Unsigned(val.max(0.0).round() as u64),
            ScalarSpec::I64 => ScalarValue::Signed(val.round() as i64),
            ScalarSpec::F32 | ScalarSpec::F64 => ScalarValue::Float(val),
            ScalarSpec::Bitfield {
                bit_width, signed, ..
            } => {
                if signed {
                    if bit_width >= 64 {
                        ScalarValue::Signed(val.round() as i64)
                    } else {
                        let shift = bit_width.saturating_sub(1);
                        let min = -(1_i64 << shift);
                        let max = (1_i64 << shift) - 1;
                        ScalarValue::Signed(val.clamp(min as f64, max as f64).round() as i64)
                    }
                } else {
                    let max = if bit_width >= 64 {
                        u64::MAX
                    } else {
                        (1_u64 << bit_width) - 1
                    };
                    ScalarValue::Unsigned(val.clamp(0.0, max as f64).round() as u64)
                }
            }
        }
    }

    pub fn format_display(&self, enum_variants: Option<&[(i64, String)]>) -> String {
        if let Some(variants) = enum_variants
            && let Some(key) = self.try_as_i64()
            && let Some((_, name)) = variants.iter().find(|(v, _)| *v == key)
        {
            return format!("{name} ({key})");
        }
        match self {
            ScalarValue::Bool(b) => b.to_string(),
            ScalarValue::Unsigned(u) => u.to_string(),
            ScalarValue::Signed(i) => i.to_string(),
            ScalarValue::Float(f) => format!("{f:.4}"),
        }
    }
}

impl ScalarSpec {
    /// Checks internal consistency of a bitfield description. All live target
    /// read/write paths must reject malformed specs rather than masking or reading
    /// outside the declared container.
    pub fn validate_bitfield(self) -> Result<()> {
        if let ScalarSpec::Bitfield {
            container_bytes,
            bit_offset,
            bit_width,
            ..
        } = self
        {
            if !matches!(container_bytes, 1 | 2 | 4 | 8) {
                return Err(SwdScopeError::InvalidBitfield(format!(
                    "unsupported container size {container_bytes} bytes"
                )));
            }
            let total_bits = u16::from(container_bytes) * 8;
            if bit_width == 0
                || u16::from(bit_width) > total_bits
                || u16::from(bit_offset) + u16::from(bit_width) > total_bits
            {
                return Err(SwdScopeError::InvalidBitfield(format!(
                    "offset={bit_offset}, width={bit_width}, container={container_bytes}B"
                )));
            }
        }
        Ok(())
    }

    /// Converts an engineering value to a typed target value, rejecting values that are
    /// non-finite or cannot be represented by `self` without silent clamping.
    ///
    /// This is the write-path counterpart to [`ScalarValue::from_f64_for_spec`]; protocol
    /// encoders may still use the clamping helper, while live target writes must not.
    pub fn try_from_f64(self, val: f64) -> Result<ScalarValue> {
        if !val.is_finite() {
            return Err(SwdScopeError::InvalidValue(format!(
                "non-finite value {val} for {self:?}"
            )));
        }
        self.validate_bitfield()?;
        // Use exact exclusive power-of-two upper bounds *after* rounding. Comparing against
        // `u64::MAX as f64` / `i64::MAX as f64` is unsafe because those constants round up
        // to 2^64 / 2^63, letting out-of-range floats saturate in the `as` cast.
        let round_unsigned = |bits: u32| -> Result<u64> {
            let rounded = val.round();
            let upper_exclusive = 2_f64.powi(bits as i32);
            if rounded < 0.0 || rounded >= upper_exclusive {
                Err(SwdScopeError::InvalidValue(format!(
                    "value {val} is outside the unsigned {bits}-bit range for {self:?}"
                )))
            } else {
                Ok(rounded as u64)
            }
        };
        let round_signed = |bits: u32| -> Result<i64> {
            let rounded = val.round();
            let half = 2_f64.powi(bits.saturating_sub(1) as i32);
            if rounded < -half || rounded >= half {
                Err(SwdScopeError::InvalidValue(format!(
                    "value {val} is outside the signed {bits}-bit range for {self:?}"
                )))
            } else {
                Ok(rounded as i64)
            }
        };
        match self {
            ScalarSpec::Bool => Ok(ScalarValue::Bool(val != 0.0)),
            ScalarSpec::U8 => Ok(ScalarValue::Unsigned(round_unsigned(8)?)),
            ScalarSpec::I8 => Ok(ScalarValue::Signed(round_signed(8)?)),
            ScalarSpec::U16 => Ok(ScalarValue::Unsigned(round_unsigned(16)?)),
            ScalarSpec::I16 => Ok(ScalarValue::Signed(round_signed(16)?)),
            ScalarSpec::U32 => Ok(ScalarValue::Unsigned(round_unsigned(32)?)),
            ScalarSpec::I32 => Ok(ScalarValue::Signed(round_signed(32)?)),
            ScalarSpec::U64 => Ok(ScalarValue::Unsigned(round_unsigned(64)?)),
            ScalarSpec::I64 => Ok(ScalarValue::Signed(round_signed(64)?)),
            ScalarSpec::F32 => {
                let v = val as f32;
                if v.is_finite() {
                    Ok(ScalarValue::Float(v as f64))
                } else {
                    Err(SwdScopeError::InvalidValue(format!(
                        "value {val} overflows f32"
                    )))
                }
            }
            ScalarSpec::F64 => Ok(ScalarValue::Float(val)),
            ScalarSpec::Bitfield {
                bit_width, signed, ..
            } => {
                if signed {
                    Ok(ScalarValue::Signed(round_signed(u32::from(bit_width))?))
                } else {
                    Ok(ScalarValue::Unsigned(round_unsigned(u32::from(bit_width))?))
                }
            }
        }
    }

    /// Number of bytes occupied in target memory.
    pub fn byte_size(self) -> usize {
        match self {
            ScalarSpec::Bool | ScalarSpec::U8 | ScalarSpec::I8 => 1,
            ScalarSpec::U16 | ScalarSpec::I16 => 2,
            ScalarSpec::U32 | ScalarSpec::I32 | ScalarSpec::F32 => 4,
            ScalarSpec::U64 | ScalarSpec::I64 | ScalarSpec::F64 => 8,
            ScalarSpec::Bitfield {
                container_bytes, ..
            } => container_bytes as usize,
        }
    }

    pub fn is_bitfield(self) -> bool {
        matches!(self, ScalarSpec::Bitfield { .. })
    }

    pub fn type_label(self) -> String {
        match self {
            ScalarSpec::Bool => "bool".to_string(),
            ScalarSpec::U8 => "u8".to_string(),
            ScalarSpec::I8 => "i8".to_string(),
            ScalarSpec::U16 => "u16".to_string(),
            ScalarSpec::I16 => "i16".to_string(),
            ScalarSpec::U32 => "u32".to_string(),
            ScalarSpec::I32 => "i32".to_string(),
            ScalarSpec::U64 => "u64".to_string(),
            ScalarSpec::I64 => "i64".to_string(),
            ScalarSpec::F32 => "f32".to_string(),
            ScalarSpec::F64 => "f64".to_string(),
            ScalarSpec::Bitfield {
                bit_offset,
                bit_width,
                signed,
                ..
            } => format!(
                "{}bit[{}..{}]",
                if signed { "i" } else { "u" },
                bit_offset,
                bit_offset.saturating_add(bit_width)
            ),
        }
    }

    /// Decode a scalar value from raw target bytes.
    pub fn decode_from_bytes(self, bytes: &[u8], endian: Endianness) -> Result<ScalarValue> {
        let needed = self.byte_size();
        if bytes.len() < needed {
            return Err(SwdScopeError::InvalidBufferLength {
                expected: needed,
                actual: bytes.len(),
            });
        }
        self.validate_bitfield()?;
        let val = match self {
            ScalarSpec::Bool => ScalarValue::Bool(bytes[0] != 0),
            ScalarSpec::U8 => ScalarValue::Unsigned(bytes[0] as u64),
            ScalarSpec::I8 => ScalarValue::Signed((bytes[0] as i8) as i64),
            ScalarSpec::U16 => {
                let arr = [bytes[0], bytes[1]];
                let v = match endian {
                    Endianness::Little => u16::from_le_bytes(arr),
                    Endianness::Big => u16::from_be_bytes(arr),
                };
                ScalarValue::Unsigned(v as u64)
            }
            ScalarSpec::I16 => {
                let arr = [bytes[0], bytes[1]];
                let v = match endian {
                    Endianness::Little => i16::from_le_bytes(arr),
                    Endianness::Big => i16::from_be_bytes(arr),
                };
                ScalarValue::Signed(v as i64)
            }
            ScalarSpec::U32 => {
                let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
                let v = match endian {
                    Endianness::Little => u32::from_le_bytes(arr),
                    Endianness::Big => u32::from_be_bytes(arr),
                };
                ScalarValue::Unsigned(v as u64)
            }
            ScalarSpec::I32 => {
                let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
                let v = match endian {
                    Endianness::Little => i32::from_le_bytes(arr),
                    Endianness::Big => i32::from_be_bytes(arr),
                };
                ScalarValue::Signed(v as i64)
            }
            ScalarSpec::U64 => {
                let arr: [u8; 8] = bytes[..8].try_into().unwrap();
                let v = match endian {
                    Endianness::Little => u64::from_le_bytes(arr),
                    Endianness::Big => u64::from_be_bytes(arr),
                };
                ScalarValue::Unsigned(v)
            }
            ScalarSpec::I64 => {
                let arr: [u8; 8] = bytes[..8].try_into().unwrap();
                let v = match endian {
                    Endianness::Little => i64::from_le_bytes(arr),
                    Endianness::Big => i64::from_be_bytes(arr),
                };
                ScalarValue::Signed(v)
            }
            ScalarSpec::F32 => {
                let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
                let v = match endian {
                    Endianness::Little => f32::from_le_bytes(arr),
                    Endianness::Big => f32::from_be_bytes(arr),
                };
                ScalarValue::Float(v as f64)
            }
            ScalarSpec::F64 => {
                let arr: [u8; 8] = bytes[..8].try_into().unwrap();
                let v = match endian {
                    Endianness::Little => f64::from_le_bytes(arr),
                    Endianness::Big => f64::from_be_bytes(arr),
                };
                ScalarValue::Float(v)
            }
            ScalarSpec::Bitfield {
                container_bytes,
                bit_offset,
                bit_width,
                signed,
            } => {
                let container = decode_container_u64(bytes, container_bytes, endian)?;
                let total_bits = container_bytes.saturating_mul(8);
                if bit_width == 0 || bit_offset.saturating_add(bit_width) > total_bits {
                    return Err(SwdScopeError::InvalidBitfield(format!(
                        "offset={bit_offset}, width={bit_width}, container={container_bytes}B"
                    )));
                }
                let mask = if bit_width >= 64 {
                    u64::MAX
                } else {
                    (1_u64 << bit_width) - 1
                };
                let raw = (container >> bit_offset) & mask;
                if signed {
                    let sign_bit = 1_u64 << (bit_width - 1);
                    let signed_val = if (raw & sign_bit) != 0 {
                        (raw | !mask) as i64
                    } else {
                        raw as i64
                    };
                    ScalarValue::Signed(signed_val)
                } else {
                    ScalarValue::Unsigned(raw)
                }
            }
        };
        Ok(val)
    }

    /// Encode a non-bitfield scalar value into raw target bytes.
    pub fn encode_to_bytes(self, value: ScalarValue, endian: Endianness) -> Result<Vec<u8>> {
        let bytes = match self {
            ScalarSpec::Bool => match value {
                ScalarValue::Bool(b) => vec![u8::from(b)],
                ScalarValue::Unsigned(u) => vec![u8::from(u != 0)],
                ScalarValue::Signed(i) => vec![u8::from(i != 0)],
                ScalarValue::Float(f) if f.is_finite() => vec![u8::from(f != 0.0)],
                ScalarValue::Float(f) => {
                    return Err(SwdScopeError::InvalidValue(format!(
                        "cannot encode non-finite float {f} as bool"
                    )));
                }
            },
            ScalarSpec::U8 => vec![value.as_f64().clamp(0.0, u8::MAX as f64).round() as u8],
            ScalarSpec::I8 => {
                vec![(value.as_f64().clamp(i8::MIN as f64, i8::MAX as f64).round() as i8) as u8]
            }
            ScalarSpec::U16 => {
                let v = value.as_f64().clamp(0.0, u16::MAX as f64).round() as u16;
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::I16 => {
                let v = value
                    .as_f64()
                    .clamp(i16::MIN as f64, i16::MAX as f64)
                    .round() as i16;
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::U32 => {
                let v = match value {
                    ScalarValue::Unsigned(u) => u.min(u32::MAX as u64) as u32,
                    ScalarValue::Signed(i) => i.clamp(0, u32::MAX as i64) as u32,
                    _ => value.as_f64().clamp(0.0, u32::MAX as f64).round() as u32,
                };
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::I32 => {
                let v = match value {
                    ScalarValue::Signed(i) => i.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                    ScalarValue::Unsigned(u) => u.min(i32::MAX as u64) as i32,
                    _ => value
                        .as_f64()
                        .clamp(i32::MIN as f64, i32::MAX as f64)
                        .round() as i32,
                };
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::U64 => {
                let v = match value {
                    ScalarValue::Unsigned(u) => u,
                    ScalarValue::Signed(i) => u64::try_from(i).map_err(|_| {
                        SwdScopeError::InvalidValue(format!(
                            "negative value {i} cannot be encoded as u64"
                        ))
                    })?,
                    ScalarValue::Bool(b) => u64::from(b),
                    ScalarValue::Float(f) => {
                        if !f.is_finite() || f < 0.0 || f >= 2_f64.powi(64) {
                            return Err(SwdScopeError::InvalidValue(format!(
                                "value {f} is outside the u64 range"
                            )));
                        }
                        f.round() as u64
                    }
                };
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::I64 => {
                let v = match value {
                    ScalarValue::Signed(i) => i,
                    ScalarValue::Unsigned(u) => i64::try_from(u).map_err(|_| {
                        SwdScopeError::InvalidValue(format!(
                            "unsigned value {u} is outside the i64 range"
                        ))
                    })?,
                    ScalarValue::Bool(b) => i64::from(b),
                    ScalarValue::Float(f) => {
                        if !f.is_finite() || f < i64::MIN as f64 || f >= 2_f64.powi(63) {
                            return Err(SwdScopeError::InvalidValue(format!(
                                "value {f} is outside the i64 range"
                            )));
                        }
                        f.round() as i64
                    }
                };
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::F32 => {
                let v = value.as_f64() as f32;
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::F64 => {
                let v = value.as_f64();
                match endian {
                    Endianness::Little => v.to_le_bytes().to_vec(),
                    Endianness::Big => v.to_be_bytes().to_vec(),
                }
            }
            ScalarSpec::Bitfield { .. } => {
                return Err(SwdScopeError::InvalidBitfield(
                    "Bitfields require Read-Modify-Write via apply_bitfield_rmw".to_string(),
                ));
            }
        };
        Ok(bytes)
    }

    /// Perform Read-Modify-Write on a bitfield container byte slice.
    pub fn apply_bitfield_rmw(
        self,
        existing_container: &[u8],
        new_val: ScalarValue,
        endian: Endianness,
    ) -> Result<Vec<u8>> {
        let ScalarSpec::Bitfield {
            container_bytes,
            bit_offset,
            bit_width,
            signed,
        } = self
        else {
            return self.encode_to_bytes(new_val, endian);
        };
        self.validate_bitfield()?;
        let mut container = decode_container_u64(existing_container, container_bytes, endian)?;
        let mask = if bit_width >= 64 {
            u64::MAX
        } else {
            (1_u64 << bit_width) - 1
        };
        // Reject out-of-range or wrong-sign values instead of silently masking the
        // low bits (e.g. writing 255 into a 2-bit field previously produced 3).
        let field_bits = if signed {
            let signed = match new_val {
                ScalarValue::Signed(i) => i,
                ScalarValue::Unsigned(u) => {
                    let max = if bit_width >= 64 {
                        i64::MAX as u64
                    } else {
                        (1_u64 << (bit_width - 1)) - 1
                    };
                    if u > max {
                        return Err(SwdScopeError::InvalidValue(format!(
                            "value {u} is outside the signed {bit_width}-bit bitfield range"
                        )));
                    }
                    u as i64
                }
                ScalarValue::Float(f) => match self.try_from_f64(f)? {
                    ScalarValue::Signed(i) => i,
                    _ => unreachable!("signed bitfield conversion returns Signed"),
                },
                ScalarValue::Bool(b) => i64::from(b),
            };
            let (min, max) = if bit_width >= 64 {
                (i64::MIN, i64::MAX)
            } else {
                (-(1_i64 << (bit_width - 1)), (1_i64 << (bit_width - 1)) - 1)
            };
            if signed < min || signed > max {
                return Err(SwdScopeError::InvalidValue(format!(
                    "value {signed} is outside the signed {bit_width}-bit bitfield range"
                )));
            }
            (signed as u64) & mask
        } else {
            match new_val {
                ScalarValue::Unsigned(u) => {
                    if u > mask {
                        return Err(SwdScopeError::InvalidValue(format!(
                            "value {u} is outside the unsigned {bit_width}-bit bitfield range"
                        )));
                    }
                    u
                }
                ScalarValue::Signed(i) => {
                    if i < 0 || (i as u64) > mask {
                        return Err(SwdScopeError::InvalidValue(format!(
                            "value {i} is outside the unsigned {bit_width}-bit bitfield range"
                        )));
                    }
                    i as u64
                }
                ScalarValue::Float(f) => match self.try_from_f64(f)? {
                    ScalarValue::Unsigned(u) => u,
                    _ => unreachable!("unsigned bitfield conversion returns Unsigned"),
                },
                ScalarValue::Bool(b) => u64::from(b),
            }
        };
        container &= !(mask << bit_offset);
        container |= field_bits << bit_offset;
        encode_container_u64(container, container_bytes, endian)
    }
}

fn decode_container_u64(bytes: &[u8], container_bytes: u8, endian: Endianness) -> Result<u64> {
    let n = container_bytes as usize;
    if bytes.len() < n {
        return Err(SwdScopeError::InvalidBufferLength {
            expected: n,
            actual: bytes.len(),
        });
    }
    match container_bytes {
        1 => Ok(bytes[0] as u64),
        2 => {
            let a = [bytes[0], bytes[1]];
            Ok(match endian {
                Endianness::Little => u16::from_le_bytes(a) as u64,
                Endianness::Big => u16::from_be_bytes(a) as u64,
            })
        }
        4 => {
            let a = [bytes[0], bytes[1], bytes[2], bytes[3]];
            Ok(match endian {
                Endianness::Little => u32::from_le_bytes(a) as u64,
                Endianness::Big => u32::from_be_bytes(a) as u64,
            })
        }
        8 => {
            let a: [u8; 8] = bytes[..8].try_into().unwrap();
            Ok(match endian {
                Endianness::Little => u64::from_le_bytes(a),
                Endianness::Big => u64::from_be_bytes(a),
            })
        }
        _ => Err(SwdScopeError::InvalidBitfield(format!(
            "unsupported container size {container_bytes} bytes"
        ))),
    }
}

fn encode_container_u64(val: u64, container_bytes: u8, endian: Endianness) -> Result<Vec<u8>> {
    match container_bytes {
        1 => Ok(vec![val as u8]),
        2 => {
            let v = val as u16;
            Ok(match endian {
                Endianness::Little => v.to_le_bytes().to_vec(),
                Endianness::Big => v.to_be_bytes().to_vec(),
            })
        }
        4 => {
            let v = val as u32;
            Ok(match endian {
                Endianness::Little => v.to_le_bytes().to_vec(),
                Endianness::Big => v.to_be_bytes().to_vec(),
            })
        }
        8 => Ok(match endian {
            Endianness::Little => val.to_le_bytes().to_vec(),
            Endianness::Big => val.to_be_bytes().to_vec(),
        }),
        _ => Err(SwdScopeError::InvalidBitfield(format!(
            "unsupported container size {container_bytes} bytes"
        ))),
    }
}

fn default_scale() -> f64 {
    1.0
}

/// Leaf node representing an observable and optionally tunable scalar variable in target memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchVariable {
    /// Logical canonical path used as stable identity across ELF rebuilds (e.g. `g_motor.foc[0].i_q`).
    pub canonical_path: String,
    /// Target MCU physical memory absolute address.
    pub address: u64,
    /// Target byte order.
    pub endian: Endianness,
    /// Scalar type / bitfield specification.
    pub value_type: ScalarSpec,
    /// True if variable is `const` or resides in read-only memory (e.g. Flash / `.rodata`).
    pub read_only: bool,
    /// Optional enum dictionary mapping integer value -> enumerator name.
    #[serde(default)]
    pub enum_variants: Option<Arc<Vec<(i64, String)>>>,
    /// Optional engineering unit (e.g. `"A"`, `"V"`, `"rpm"`).
    #[serde(default)]
    pub unit: Option<String>,
    /// Linear scaling factor (`engineering_value = raw * scale + offset`).
    #[serde(default = "default_scale")]
    pub scale: f64,
    /// Linear scaling offset.
    #[serde(default)]
    pub offset: f64,
}

impl WatchVariable {
    pub fn apply_scaling(&self, raw: f64) -> f64 {
        raw * self.scale + self.offset
    }

    pub fn unapply_scaling(&self, eng: f64) -> f64 {
        // Return NaN for an unusable scale so downstream strict conversion
        // (`try_from_f64`) rejects the value. The old branch returned `eng - offset`
        // as raw hardware bits, silently turning an engineering request into an
        // unrelated register write when scale was zero/near-zero.
        if self.scale == 0.0 || !self.scale.is_finite() {
            f64::NAN
        } else {
            (eng - self.offset) / self.scale
        }
    }
}

/// Element prototype stored for lazily paginated arrays so huge buffers (e.g. `u8[65536]`)
/// consume O(1) memory until expanded or indexed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LazyArrayDesc {
    pub canonical_path: String,
    pub element_type_name: String,
    pub base_address: u64,
    pub element_stride: u64,
    pub len: usize,
    pub element_template: Box<SymbolNode>,
    /// Optional per-index prototypes for arrays whose elements have metadata
    /// (for example read-only telemetry on axis 1) that differs from index 0.
    /// Templates use the same base coordinates as `element_template` and are
    /// shifted by `index * element_stride` during materialization.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub element_overrides: Vec<LazyArrayElementOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LazyArrayElementOverride {
    pub index: usize,
    pub template: Box<SymbolNode>,
}

impl LazyArrayDesc {
    /// Materializes a single element at `index` with shifted addresses and updated canonical paths.
    pub fn materialize_element(&self, index: usize) -> Option<SymbolNode> {
        if index >= self.len {
            return None;
        }
        let delta = (index as u64).checked_mul(self.element_stride)?;
        let elem_path = format!("{}[{}]", self.canonical_path, index);
        let template = self
            .element_overrides
            .iter()
            .find(|override_entry| override_entry.index == index)
            .map_or(&self.element_template, |override_entry| {
                &override_entry.template
            });
        Some(rebase_symbol_node(
            template,
            &format!("[{index}]"),
            &elem_path,
            delta,
        ))
    }

    /// Materializes a page `[start .. min(start + count, len)]` of array elements.
    pub fn materialize_page(&self, start: usize, count: usize) -> Vec<SymbolNode> {
        let end = start.saturating_add(count).min(self.len);
        (start..end)
            .filter_map(|i| self.materialize_element(i))
            .collect()
    }
}

fn rebase_symbol_node(
    template: &SymbolNode,
    new_name: &str,
    new_canonical_path: &str,
    addr_delta: u64,
) -> SymbolNode {
    match &template.kind {
        SymbolNodeKind::Scalar(var) => {
            let mut v = var.clone();
            v.canonical_path = new_canonical_path.to_string();
            v.address = v.address.saturating_add(addr_delta);
            SymbolNode {
                name: new_name.to_string(),
                canonical_path: new_canonical_path.to_string(),
                type_name: template.type_name.clone(),
                address: template.address.saturating_add(addr_delta),
                kind: SymbolNodeKind::Scalar(v),
            }
        }
        SymbolNodeKind::Struct { children } => {
            let rebased_children = children
                .iter()
                .map(|c| {
                    let child_path = format!("{new_canonical_path}.{}", c.name);
                    rebase_symbol_node(c, &c.name, &child_path, addr_delta)
                })
                .collect();
            SymbolNode {
                name: new_name.to_string(),
                canonical_path: new_canonical_path.to_string(),
                type_name: template.type_name.clone(),
                address: template.address.saturating_add(addr_delta),
                kind: SymbolNodeKind::Struct {
                    children: rebased_children,
                },
            }
        }
        SymbolNodeKind::Array(desc) => {
            let mut new_desc = desc.clone();
            new_desc.canonical_path = new_canonical_path.to_string();
            new_desc.base_address = new_desc.base_address.saturating_add(addr_delta);
            new_desc.element_template = Box::new(rebase_symbol_node(
                &desc.element_template,
                "[0]",
                &format!("{new_canonical_path}[0]"),
                addr_delta,
            ));
            for override_entry in &mut new_desc.element_overrides {
                *override_entry.template = rebase_symbol_node(
                    &override_entry.template,
                    "[0]",
                    &format!("{new_canonical_path}[0]"),
                    addr_delta,
                );
            }
            SymbolNode {
                name: new_name.to_string(),
                canonical_path: new_canonical_path.to_string(),
                type_name: template.type_name.clone(),
                address: template.address.saturating_add(addr_delta),
                kind: SymbolNodeKind::Array(new_desc),
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SymbolNodeKind {
    Scalar(WatchVariable),
    Struct { children: Vec<SymbolNode> },
    Array(LazyArrayDesc),
}

/// Tree node displayed in the Symbol Explorer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolNode {
    pub name: String,
    pub canonical_path: String,
    pub type_name: String,
    pub address: u64,
    pub kind: SymbolNodeKind,
}

impl SymbolNode {
    /// Resolves a relative suffix (e.g. `"[3].i_q"` or `".kp"`) beneath this node.
    pub fn resolve_suffix(&self, suffix: &str) -> Option<WatchVariable> {
        if suffix.is_empty() {
            return match &self.kind {
                SymbolNodeKind::Scalar(v) => Some(v.clone()),
                _ => None,
            };
        }
        if let Some(rest) = suffix.strip_prefix('.') {
            let (head, tail) = split_next_segment(rest);
            if let SymbolNodeKind::Struct { children } = &self.kind {
                let child = children.iter().find(|c| c.name == head)?;
                return child.resolve_suffix(tail);
            }
            return None;
        }
        if let Some(rest) = suffix.strip_prefix('[') {
            let close = rest.find(']')?;
            let idx: usize = rest[..close].parse().ok()?;
            let tail = &rest[close + 1..];
            if let SymbolNodeKind::Array(desc) = &self.kind {
                let elem = desc.materialize_element(idx)?;
                return elem.resolve_suffix(tail);
            }
            return None;
        }
        None
    }
}

fn split_next_segment(s: &str) -> (&str, &str) {
    for (i, ch) in s.char_indices() {
        if ch == '.' || ch == '[' {
            return (&s[..i], &s[i..]);
        }
    }
    (s, "")
}

/// Result of remapping watched canonical paths after an ELF hot-reload.
#[derive(Debug, Clone, Default)]
pub struct RemapReport {
    pub remapped: Vec<WatchVariable>,
    pub missing: Vec<String>,
    pub total_requested: usize,
}

impl RemapReport {
    pub fn summary_line(&self) -> String {
        format!(
            "ELF Reloaded ({}/{} symbols remapped)",
            self.remapped.len(),
            self.total_requested
        )
    }
}

/// Complete parsed symbol table for an ELF binary or simulated target.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SymbolTable {
    pub elf_path: Option<PathBuf>,
    pub endian: Endianness,
    pub roots: Vec<SymbolNode>,
    /// Pre-indexed eager scalars (excludes elements beyond the default eager threshold of huge arrays).
    pub flat_scalars: BTreeMap<String, WatchVariable>,
    pub memory_regions: Vec<MemoryRegion>,
}

impl SymbolTable {
    /// Builds `flat_scalars` index from `roots` (indexing up to `eager_array_limit` items per array).
    pub fn rebuild_index(&mut self, eager_array_limit: usize) {
        if self.try_rebuild_index(eager_array_limit).is_err() {
            self.flat_scalars.clear();
        }
    }

    /// Fallible index builder used by the ELF parser. Enforces one global entry and byte
    /// budget for the whole flat map and shares one eager-array budget across sibling
    /// array members so wide structs cannot multiply the per-array eager limit.
    pub fn try_rebuild_index(
        &mut self,
        eager_array_limit: usize,
    ) -> std::result::Result<(), String> {
        self.flat_scalars.clear();
        let mut budget = FlatIndexBudget::default();
        let mut new_index = BTreeMap::new();
        for root in &self.roots {
            let mut array_budget = eager_array_limit;
            try_index_symbol_node(root, &mut array_budget, &mut new_index, &mut budget)?;
        }
        self.flat_scalars = new_index;
        Ok(())
    }

    /// Resolves any canonical path, including lazy indices of huge arrays (e.g. `rx_buf[40000]`).
    pub fn resolve_path(&self, canonical_path: &str) -> Option<WatchVariable> {
        if let Some(var) = self.flat_scalars.get(canonical_path) {
            return Some(var.clone());
        }
        let (root_name, suffix) = split_next_segment(canonical_path);
        let root = self.roots.iter().find(|r| r.name == root_name)?;
        root.resolve_suffix(suffix)
    }

    /// Resolves the address of any symbol node, including nested structs and arrays
    /// that are intentionally absent from the scalar-only `flat_scalars` map.
    pub fn resolve_node_address(&self, canonical_path: &str) -> Option<u64> {
        if let Some(var) = self.flat_scalars.get(canonical_path) {
            return Some(var.address);
        }
        let (root_name, suffix) = split_next_segment(canonical_path);
        let root = self.roots.iter().find(|r| r.name == root_name)?;
        resolve_node_address_suffix(root, suffix)
    }

    /// Returns the base address for any symbol node, including nested structs/arrays.
    /// This is used for exact-address RTT control-block attachment.
    pub fn symbol_address(&self, canonical_path: &str) -> Option<u64> {
        self.resolve_node_address(canonical_path)
    }

    /// Case-insensitive substring search over indexed scalar symbols.
    pub fn filter_scalars(&self, query: &str, limit: usize) -> Vec<WatchVariable> {
        let q = query.trim().to_ascii_lowercase();
        self.flat_scalars
            .values()
            .filter(|v| q.is_empty() || v.canonical_path.to_ascii_lowercase().contains(&q))
            .take(limit)
            .cloned()
            .collect()
    }

    /// Remaps an existing list of canonical paths to their newly resolved addresses and types.
    pub fn remap_paths(&self, paths: &[String]) -> RemapReport {
        let mut report = RemapReport {
            total_requested: paths.len(),
            ..Default::default()
        };
        for path in paths {
            if let Some(v) = self.resolve_path(path) {
                report.remapped.push(v);
            } else {
                report.missing.push(path.clone());
            }
        }
        report
    }
}

/// Resolves an arbitrary suffix (`.field`, `[index]`) to the raw address of the
/// corresponding node, including intermediate struct/array nodes.
fn resolve_node_address_suffix(node: &SymbolNode, suffix: &str) -> Option<u64> {
    if suffix.is_empty() {
        return Some(node.address);
    }
    if let Some(rest) = suffix.strip_prefix('.') {
        let (head, tail) = split_next_segment(rest);
        if let SymbolNodeKind::Struct { children } = &node.kind {
            let child = children.iter().find(|c| c.name == head)?;
            return resolve_node_address_suffix(child, tail);
        }
        return None;
    }
    if let Some(rest) = suffix.strip_prefix('[') {
        let close = rest.find(']')?;
        let idx: usize = rest[..close].parse().ok()?;
        let tail = &rest[close + 1..];
        if let SymbolNodeKind::Array(desc) = &node.kind {
            let elem = desc.materialize_element(idx)?;
            return resolve_node_address_suffix(&elem, tail);
        }
        return None;
    }
    None
}

const MAX_FLAT_INDEX_ENTRIES: usize = 500_000;
const MAX_FLAT_INDEX_BYTES: usize = 32 * 1024 * 1024;
const FLAT_ENTRY_FIXED_OVERHEAD: usize = 64;

#[derive(Default)]
struct FlatIndexBudget {
    entries: usize,
    bytes: usize,
}

fn try_insert_flat_symbol(
    out: &mut BTreeMap<String, WatchVariable>,
    var: &WatchVariable,
    budget: &mut FlatIndexBudget,
) -> std::result::Result<(), String> {
    if out.contains_key(&var.canonical_path) {
        return Err(format!(
            "duplicate canonical_path '{}' in flat symbol index",
            var.canonical_path
        ));
    }
    let next_entries = budget
        .entries
        .checked_add(1)
        .ok_or_else(|| "flat symbol index entry counter overflow".to_string())?;
    if next_entries > MAX_FLAT_INDEX_ENTRIES {
        return Err(format!(
            "flat symbol index exceeds {MAX_FLAT_INDEX_ENTRIES} entries"
        ));
    }
    let entry_bytes = var
        .canonical_path
        .len()
        .saturating_mul(2)
        .saturating_add(std::mem::size_of::<WatchVariable>())
        .saturating_add(std::mem::size_of::<String>())
        .saturating_add(FLAT_ENTRY_FIXED_OVERHEAD);
    let next_bytes = budget
        .bytes
        .checked_add(entry_bytes)
        .ok_or_else(|| "flat symbol index byte counter overflow".to_string())?;
    if next_bytes > MAX_FLAT_INDEX_BYTES {
        return Err(format!(
            "flat symbol index exceeds its {MAX_FLAT_INDEX_BYTES}-byte safety budget"
        ));
    }
    out.insert(var.canonical_path.clone(), var.clone());
    budget.entries = next_entries;
    budget.bytes = next_bytes;
    Ok(())
}

/// Adds one root symbol to the eager index. Scalar members of structs are all indexed;
/// sibling arrays share one eager-array budget for the enclosing root so nested or wide
/// array layouts cannot expand to `array_count * limit` scalars.
fn try_index_symbol_node(
    node: &SymbolNode,
    array_budget: &mut usize,
    out: &mut BTreeMap<String, WatchVariable>,
    budget: &mut FlatIndexBudget,
) -> std::result::Result<(), String> {
    match &node.kind {
        SymbolNodeKind::Scalar(var) => try_insert_flat_symbol(out, var, budget),
        SymbolNodeKind::Struct { children } => {
            for child in children {
                try_index_symbol_node(child, array_budget, out, budget)?;
            }
            Ok(())
        }
        SymbolNodeKind::Array(desc) => try_index_array_with_budget(desc, array_budget, out, budget),
    }
}

fn try_index_array_with_budget(
    desc: &LazyArrayDesc,
    array_budget: &mut usize,
    out: &mut BTreeMap<String, WatchVariable>,
    budget: &mut FlatIndexBudget,
) -> std::result::Result<(), String> {
    for i in 0..desc.len {
        if *array_budget == 0 {
            break;
        }
        let Some(elem) = desc.materialize_element(i) else {
            break;
        };
        let budget_before = *array_budget;
        try_index_nested_element(&elem, array_budget, out, budget)?;
        // Scalars consume one unit each while they are inserted. An element that
        // yields no scalar (empty struct, unsupported __int128 member, nested empty
        // array, ...) must still consume one probe unit; otherwise the budget never
        // decreases and a legitimate ELF declaring `Empty arr[1<<32]` iterates
        // billions of times before parse_elf_bytes can return.
        if *array_budget == budget_before {
            *array_budget = budget_before.saturating_sub(1);
        }
    }
    Ok(())
}

fn try_index_nested_element(
    node: &SymbolNode,
    array_budget: &mut usize,
    out: &mut BTreeMap<String, WatchVariable>,
    budget: &mut FlatIndexBudget,
) -> std::result::Result<(), String> {
    if *array_budget == 0 {
        return Ok(());
    }
    match &node.kind {
        SymbolNodeKind::Scalar(var) => {
            try_insert_flat_symbol(out, var, budget)?;
            *array_budget = array_budget.saturating_sub(1);
            Ok(())
        }
        SymbolNodeKind::Struct { children } => {
            for child in children {
                if *array_budget == 0 {
                    break;
                }
                try_index_nested_element(child, array_budget, out, budget)?;
            }
            Ok(())
        }
        SymbolNodeKind::Array(desc) => try_index_array_with_budget(desc, array_budget, out, budget),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_decode_and_encode_roundtrip() {
        let cases = [
            (ScalarSpec::Bool, ScalarValue::Bool(true)),
            (ScalarSpec::U8, ScalarValue::Unsigned(200)),
            (ScalarSpec::I8, ScalarValue::Signed(-42)),
            (ScalarSpec::U16, ScalarValue::Unsigned(61234)),
            (ScalarSpec::I16, ScalarValue::Signed(-12345)),
            (ScalarSpec::U32, ScalarValue::Unsigned(0xDEADBEEF)),
            (ScalarSpec::I32, ScalarValue::Signed(-987654321)),
            (
                ScalarSpec::U64,
                ScalarValue::Unsigned(0x0123_4567_89AB_CDEF),
            ),
            (ScalarSpec::I64, ScalarValue::Signed(-123456789012345)),
            (ScalarSpec::F32, ScalarValue::Float(3.25)),
            (ScalarSpec::F64, ScalarValue::Float(-123.456789)),
        ];
        for endian in [Endianness::Little, Endianness::Big] {
            for (spec, val) in cases {
                let bytes = spec.encode_to_bytes(val, endian).unwrap();
                let decoded = spec.decode_from_bytes(&bytes, endian).unwrap();
                assert_eq!(decoded, val, "mismatch for {spec:?} ({endian:?})");
            }
        }
    }

    #[test]
    fn strict_scalar_conversion_rejects_non_finite_and_out_of_range() {
        assert!(ScalarSpec::U8.try_from_f64(256.0).is_err());
        assert!(ScalarSpec::U8.try_from_f64(-1.0).is_err());
        assert!(ScalarSpec::U8.try_from_f64(255.9).is_err());
        assert_eq!(
            ScalarSpec::U8.try_from_f64(200.0).unwrap(),
            ScalarValue::Unsigned(200)
        );
        assert!(ScalarSpec::I16.try_from_f64(f64::NAN).is_err());
        assert!(ScalarSpec::F32.try_from_f64(f64::INFINITY).is_err());
        assert!(ScalarSpec::F32.try_from_f64(1e300).is_err());
        assert!(ScalarSpec::Bool.try_from_f64(f64::NAN).is_err());
        assert_eq!(
            ScalarSpec::Bool.try_from_f64(-2.5).unwrap(),
            ScalarValue::Bool(true)
        );
        let bf = ScalarSpec::Bitfield {
            container_bytes: 2,
            bit_offset: 4,
            bit_width: 4,
            signed: false,
        };
        assert!(bf.try_from_f64(16.0).is_err());
        assert_eq!(bf.try_from_f64(15.0).unwrap(), ScalarValue::Unsigned(15));
        let sbf = ScalarSpec::Bitfield {
            container_bytes: 2,
            bit_offset: 4,
            bit_width: 4,
            signed: true,
        };
        assert!(sbf.try_from_f64(8.0).is_err());
        assert!(sbf.try_from_f64(-9.0).is_err());
        assert_eq!(sbf.try_from_f64(-8.0).unwrap(), ScalarValue::Signed(-8));

        // Power-of-two exclusive bounds must reject values that would saturate in `as` casts.
        assert!(
            ScalarSpec::U64
                .try_from_f64(18446744073709551616.0)
                .is_err()
        );
        assert!(ScalarSpec::I64.try_from_f64(9223372036854775808.0).is_err());
        assert!(ScalarSpec::I64.try_from_f64(-1.0e19).is_err());
        let sbf55 = ScalarSpec::Bitfield {
            container_bytes: 8,
            bit_offset: 0,
            bit_width: 55,
            signed: true,
        };
        assert!(sbf55.try_from_f64(18014398509481984.0).is_err());
        assert_eq!(
            sbf55.try_from_f64(9007199254740992.0).unwrap(),
            ScalarValue::Signed(9007199254740992)
        );
        let ubf63 = ScalarSpec::Bitfield {
            container_bytes: 8,
            bit_offset: 0,
            bit_width: 63,
            signed: false,
        };
        assert!(ubf63.try_from_f64(9223372036854775808.0).is_err());
    }

    #[test]
    fn malformed_bitfields_and_out_of_range_rmw_are_rejected() {
        let invalid_container = ScalarSpec::Bitfield {
            container_bytes: 7,
            bit_offset: 0,
            bit_width: 8,
            signed: false,
        };
        assert!(invalid_container.validate_bitfield().is_err());
        assert!(invalid_container.try_from_f64(1.0).is_err());
        assert!(
            invalid_container
                .decode_from_bytes(&[0; 8], Endianness::Little)
                .is_err()
        );
        let two_bit = ScalarSpec::Bitfield {
            container_bytes: 1,
            bit_offset: 0,
            bit_width: 2,
            signed: false,
        };
        for bad in [
            ScalarValue::Unsigned(4),
            ScalarValue::Signed(-1),
            ScalarValue::Unsigned(255),
        ] {
            assert!(
                two_bit
                    .apply_bitfield_rmw(&[0], bad, Endianness::Little)
                    .is_err(),
                "{bad:?} must not be masked into a 2-bit field"
            );
        }
        assert_eq!(
            two_bit
                .apply_bitfield_rmw(&[0], ScalarValue::Unsigned(3), Endianness::Little)
                .unwrap(),
            vec![3]
        );
    }

    #[test]
    fn unsigned_display_and_strict_encoding_do_not_alias_negative_values() {
        let variants = vec![(-1, "minus_one".to_string())];
        assert_eq!(
            ScalarValue::Unsigned(u64::MAX).format_display(Some(&variants)),
            u64::MAX.to_string()
        );
        assert_eq!(ScalarValue::Unsigned(u64::MAX).try_as_i64(), None);
        assert_eq!(ScalarValue::Unsigned(u64::MAX).as_i64(), i64::MAX);
        assert!(
            ScalarSpec::U64
                .encode_to_bytes(ScalarValue::Signed(-1), Endianness::Little)
                .is_err()
        );
        assert!(
            ScalarSpec::I64
                .encode_to_bytes(ScalarValue::Unsigned(u64::MAX), Endianness::Little)
                .is_err()
        );
        assert!(
            ScalarSpec::Bool
                .encode_to_bytes(ScalarValue::Float(f64::NAN), Endianness::Little)
                .is_err()
        );
        let mut var = WatchVariable {
            canonical_path: "x".into(),
            address: 0x2000_0000,
            endian: Endianness::Little,
            value_type: ScalarSpec::F32,
            read_only: false,
            enum_variants: None,
            unit: None,
            scale: 0.0,
            offset: 0.0,
        };
        assert!(var.unapply_scaling(12.0).is_nan());
        var.scale = 1e-320;
        assert!(!var.unapply_scaling(12.0).is_finite());
    }

    #[test]
    fn bitfield_signed_unsigned_and_rmw() {
        let unsigned_bf = ScalarSpec::Bitfield {
            container_bytes: 4,
            bit_offset: 3,
            bit_width: 5,
            signed: false,
        };
        let signed_bf = ScalarSpec::Bitfield {
            container_bytes: 4,
            bit_offset: 8,
            bit_width: 4,
            signed: true,
        };
        // Initial word: 0x0000_0F00 -> signed_bf = -1, unsigned_bf = 0
        let init = 0x0000_0F00u32.to_le_bytes();
        assert_eq!(
            unsigned_bf
                .decode_from_bytes(&init, Endianness::Little)
                .unwrap(),
            ScalarValue::Unsigned(0)
        );
        assert_eq!(
            signed_bf
                .decode_from_bytes(&init, Endianness::Little)
                .unwrap(),
            ScalarValue::Signed(-1)
        );

        // RMW unsigned_bf = 21 without clobbering signed_bf!
        let modified = unsigned_bf
            .apply_bitfield_rmw(&init, ScalarValue::Unsigned(21), Endianness::Little)
            .unwrap();
        assert_eq!(
            unsigned_bf
                .decode_from_bytes(&modified, Endianness::Little)
                .unwrap(),
            ScalarValue::Unsigned(21)
        );
        assert_eq!(
            signed_bf
                .decode_from_bytes(&modified, Endianness::Little)
                .unwrap(),
            ScalarValue::Signed(-1)
        );
    }

    #[test]
    fn lazy_array_resolves_arbitrary_high_index() {
        let elem = SymbolNode {
            name: "[0]".into(),
            canonical_path: "rx_buf[0]".into(),
            type_name: "u8".into(),
            address: 0x2000_1000,
            kind: SymbolNodeKind::Scalar(WatchVariable {
                canonical_path: "rx_buf[0]".into(),
                address: 0x2000_1000,
                endian: Endianness::Little,
                value_type: ScalarSpec::U8,
                read_only: false,
                enum_variants: None,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            }),
        };
        let root = SymbolNode {
            name: "rx_buf".into(),
            canonical_path: "rx_buf".into(),
            type_name: "u8[65536]".into(),
            address: 0x2000_1000,
            kind: SymbolNodeKind::Array(LazyArrayDesc {
                canonical_path: "rx_buf".into(),
                element_type_name: "u8".into(),
                base_address: 0x2000_1000,
                element_stride: 1,
                len: 65536,
                element_template: Box::new(elem),
                element_overrides: Vec::new(),
            }),
        };
        let mut table = SymbolTable {
            roots: vec![root],
            ..Default::default()
        };
        table.rebuild_index(64);
        assert_eq!(table.flat_scalars.len(), 64);

        let high = table.resolve_path("rx_buf[50000]").unwrap();
        assert_eq!(high.address, 0x2000_1000 + 50000);
        assert_eq!(high.canonical_path, "rx_buf[50000]");
        assert!(table.resolve_path("rx_buf[65536]").is_none());
        assert_eq!(table.symbol_address("rx_buf"), Some(0x2000_1000));
        assert_eq!(
            table.symbol_address("rx_buf[50000]"),
            Some(0x2000_1000 + 50000)
        );
    }

    fn scalar_node(path: &str, address: u64) -> SymbolNode {
        SymbolNode {
            name: path.rsplit(['.', '[']).next().unwrap_or(path).to_string(),
            canonical_path: path.to_string(),
            type_name: "u32".into(),
            address,
            kind: SymbolNodeKind::Scalar(WatchVariable {
                canonical_path: path.to_string(),
                address,
                endian: Endianness::Little,
                value_type: ScalarSpec::U32,
                read_only: false,
                enum_variants: None,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            }),
        }
    }

    #[test]
    fn symbol_address_resolves_nested_struct_and_array_nodes() {
        let inner_array = SymbolNode {
            name: "items".into(),
            canonical_path: "g.items".into(),
            type_name: "u32[4]".into(),
            address: 0x2000_0010,
            kind: SymbolNodeKind::Array(LazyArrayDesc {
                canonical_path: "g.items".into(),
                element_type_name: "u32".into(),
                base_address: 0x2000_0010,
                element_stride: 4,
                len: 4,
                element_template: Box::new(scalar_node("g.items[0]", 0x2000_0010)),
                element_overrides: Vec::new(),
            }),
        };
        let inner_struct = SymbolNode {
            name: "child".into(),
            canonical_path: "g.child".into(),
            type_name: "Child".into(),
            address: 0x2000_0004,
            kind: SymbolNodeKind::Struct {
                children: vec![scalar_node("g.child.value", 0x2000_0008)],
            },
        };
        let root = SymbolNode {
            name: "g".into(),
            canonical_path: "g".into(),
            type_name: "Root".into(),
            address: 0x2000_0000,
            kind: SymbolNodeKind::Struct {
                children: vec![inner_struct, inner_array],
            },
        };
        let mut table = SymbolTable {
            roots: vec![root],
            ..Default::default()
        };
        table.rebuild_index(64);
        assert_eq!(table.symbol_address("g"), Some(0x2000_0000));
        assert_eq!(table.symbol_address("g.child"), Some(0x2000_0004));
        assert_eq!(table.symbol_address("g.child.value"), Some(0x2000_0008));
        assert_eq!(table.symbol_address("g.items"), Some(0x2000_0010));
        assert_eq!(table.symbol_address("g.items[3]"), Some(0x2000_001c));
        assert_eq!(table.symbol_address("g.items[4]"), None);
        assert_eq!(table.resolve_node_address("g.child"), Some(0x2000_0004));
    }

    #[test]
    fn lazy_array_overrides_materialize_rebase_and_keep_serde_compatibility() {
        let mut read_only_template = scalar_node("g.arr[0]", 0x2000_0000);
        if let SymbolNodeKind::Scalar(var) = &mut read_only_template.kind {
            var.read_only = true;
        }
        let desc = LazyArrayDesc {
            canonical_path: "g.arr".into(),
            element_type_name: "u32".into(),
            base_address: 0x2000_0000,
            element_stride: 4,
            len: 4,
            element_template: Box::new(scalar_node("g.arr[0]", 0x2000_0000)),
            element_overrides: vec![LazyArrayElementOverride {
                index: 2,
                template: Box::new(read_only_template),
            }],
        };
        let ordinary = desc.materialize_element(1).unwrap();
        let overridden = desc.materialize_element(2).unwrap();
        assert_eq!(ordinary.canonical_path, "g.arr[1]");
        assert_eq!(ordinary.address, 0x2000_0004);
        assert!(!matches!(&ordinary.kind, SymbolNodeKind::Scalar(var) if var.read_only));
        assert_eq!(overridden.canonical_path, "g.arr[2]");
        assert_eq!(overridden.address, 0x2000_0008);
        assert!(matches!(&overridden.kind, SymbolNodeKind::Scalar(var) if var.read_only));
        assert!(desc.materialize_element(4).is_none());
        let mut overflow = desc.clone();
        overflow.element_stride = u64::MAX;
        assert!(overflow.materialize_element(2).is_none());

        let mut json = serde_json::to_value(&desc).unwrap();
        assert_eq!(json["element_overrides"][0]["index"], 2);
        assert!(
            json.as_object_mut()
                .unwrap()
                .remove("element_overrides")
                .is_some()
        );
        let old: LazyArrayDesc = serde_json::from_value(json).unwrap();
        assert!(old.element_overrides.is_empty());
        let empty_json = serde_json::to_value(LazyArrayDesc {
            element_overrides: Vec::new(),
            ..desc.clone()
        })
        .unwrap();
        assert!(empty_json.get("element_overrides").is_none());
    }

    #[test]
    fn sibling_array_members_share_one_eager_budget_and_duplicate_paths_are_rejected() {
        let array = |name: &str, address: u64| SymbolNode {
            name: name.into(),
            canonical_path: name.into(),
            type_name: "u32[100]".into(),
            address,
            kind: SymbolNodeKind::Array(LazyArrayDesc {
                canonical_path: name.into(),
                element_type_name: "u32".into(),
                base_address: address,
                element_stride: 4,
                len: 100,
                element_template: Box::new(scalar_node(&format!("{name}[0]"), address)),
                element_overrides: Vec::new(),
            }),
        };
        let root = SymbolNode {
            name: "g".into(),
            canonical_path: "g".into(),
            type_name: "Wide".into(),
            address: 0x2000_0000,
            kind: SymbolNodeKind::Struct {
                children: vec![
                    array("g.a", 0x2000_0000),
                    array("g.b", 0x2000_1000),
                    array("g.c", 0x2000_2000),
                ],
            },
        };
        let mut table = SymbolTable {
            roots: vec![root],
            ..Default::default()
        };
        table.rebuild_index(64);
        assert_eq!(
            table.flat_scalars.len(),
            64,
            "sibling array members must share the eager-array budget"
        );

        // A duplicate scalar path must fail the fallible builder instead of silently overwriting.
        let duplicate = SymbolNode {
            name: "g".into(),
            canonical_path: "g".into(),
            type_name: "Dup".into(),
            address: 0x2000_0000,
            kind: SymbolNodeKind::Struct {
                children: vec![
                    scalar_node("g.x", 0x2000_0000),
                    scalar_node("g.x", 0x2000_0004),
                ],
            },
        };
        let mut table = SymbolTable {
            roots: vec![duplicate],
            ..Default::default()
        };
        let err = table
            .try_rebuild_index(64)
            .expect_err("duplicate canonical paths must not overwrite silently");
        assert!(err.contains("duplicate canonical_path 'g.x'"), "{err}");
    }

    #[test]
    fn flat_index_enforces_global_byte_budget_without_partial_index() {
        let roots = vec![
            scalar_node("g0", 0x2000_0000),
            scalar_node("g1", 0x2000_0004),
        ];
        let mut table = SymbolTable {
            roots,
            ..Default::default()
        };
        assert!(table.try_rebuild_index(64).is_ok());
        let mut huge = SymbolTable::default();
        let long = "x".repeat(4096);
        huge.roots.push(SymbolNode {
            name: "big".into(),
            canonical_path: "big".into(),
            type_name: "Big".into(),
            address: 0,
            kind: SymbolNodeKind::Struct {
                children: (0..(MAX_FLAT_INDEX_BYTES / 4096 + 4))
                    .map(|i| scalar_node(&format!("big.{long}{i}"), i as u64))
                    .collect(),
            },
        });
        let err = huge
            .try_rebuild_index(64)
            .expect_err("flat index byte budget must reject oversized name/content index");
        assert!(err.contains("safety budget"), "{err}");
        assert!(
            huge.flat_scalars.is_empty(),
            "failed fallible index must leave no partial index"
        );
    }
}
