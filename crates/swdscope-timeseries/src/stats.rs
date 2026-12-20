use serde::{Deserialize, Serialize};

use crate::fft::{WindowFunction, check_fft_sampling, compute_fft_spectrum};

/// Comprehensive waveform and control-loop step-response statistics.
/// Used both in the UI telemetry readout and by the MCP AI PID tuning tool.
///
/// All numeric statistic fields are guaranteed finite for finite inputs, with
/// the documented exception of the sampling-quality advisory
/// [`Self::fft_sampling_spacing_ratio`]: it is finite for monotonic finite
/// timestamp intervals, but non-increasing/non-finite intervals produce
/// `Some(f64::INFINITY)` (which serializes to JSON `null`). A span that cannot
/// be represented in `f64` (for example `max - min` for `±1e308`) saturates to
/// [`f64::MAX`]; a derived step metric that overflows is returned as `None`
/// instead of leaking `inf`/`NaN` into JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WaveformStats {
    pub sample_count: usize,
    pub duration_s: f64,
    pub mean: f64,
    pub min: f64,
    pub max: f64,
    pub peak_to_peak: f64,
    pub rms: f64,
    pub std_dev: f64,
    pub initial_value: f64,
    pub steady_state_value: f64,
    pub rise_time_s: Option<f64>,
    pub overshoot_pct: Option<f64>,
    pub settling_time_s: Option<f64>,
    pub dominant_freq_hz: Option<f64>,
    pub dominant_freq_mag: Option<f64>,
    /// Sampling-uniformity advisory for the same suffix window used by the
    /// dominant-frequency FFT (see [`check_fft_sampling`]).
    ///
    /// This is `Some(true)` when timestamps have a non-uniform sampling pattern
    /// (trimmed spacing spread or pause excess above the advisory threshold),
    /// `Some(false)` for a uniform-enough window, and `None` when fewer than
    /// 16 finite timestamp pairs were available. It is exposed so MCP/PID
    /// consumers can see that `dominant_freq_hz` / `dominant_freq_mag` were
    /// computed from an irregular/advisory window instead of silently
    /// consuming them. `#[serde(default)]` keeps older serialized payloads
    /// without these fields deserializable.
    #[serde(default)]
    pub fft_sampling_non_uniform: Option<bool>,
    /// Robust outlier spacing ratio (max interval / central interval) for the
    /// FFT suffix window, matching [`check_fft_sampling`]. `None` means fewer
    /// than 16 finite timestamp pairs; severe non-uniformity can produce
    /// `f64::INFINITY` for non-increasing/non-finite intervals, while the
    /// `fft_sampling_non_uniform` boolean remains the verdict to check.
    ///
    /// JSON serialization note (serde compatibility is unchanged): serde_json
    /// encodes non-finite `f64` values such as `f64::INFINITY` as `null`, so a
    /// JSON `null` for this field is ambiguous between `None` and
    /// `Some(f64::INFINITY)` / non-finite values. Consumers that need to
    /// distinguish "too few samples" from "invalid intervals" must check
    /// [`Self::sample_count`] and `fft_sampling_non_uniform`; the Rust API
    /// still returns `Some(f64::INFINITY)` for invalid intervals.
    #[serde(default)]
    pub fft_sampling_spacing_ratio: Option<f64>,
}

/// Computes time-domain, step-response, and dominant FFT metrics over `(ts, ys)`.
pub fn compute_waveform_stats(ts: &[f64], ys: &[f64]) -> Option<WaveformStats> {
    let step_time = ts.first().copied();
    compute_waveform_stats_with_step(ts, ys, step_time)
}

/// Computes waveform metrics, optionally treating `step_time_s` as the step/trigger instant.
///
/// When `step_time_s` is `None`, step-specific fields (`rise_time_s`, `overshoot_pct`,
/// `settling_time_s`) stay `None` instead of reporting misleading metrics for arbitrary
/// periodic/non-step waveforms. When it is `Some(t)`, initial value, crossings, overshoot,
/// and settling time are all evaluated relative to `t` (pre-trigger samples are only used
/// for the initial baseline).
pub fn compute_waveform_stats_with_step(
    ts: &[f64],
    ys: &[f64],
    step_time_s: Option<f64>,
) -> Option<WaveformStats> {
    let raw_n = ts.len().min(ys.len());
    if raw_n == 0 {
        return None;
    }
    let mut clean_ts = Vec::with_capacity(raw_n);
    let mut clean_ys = Vec::with_capacity(raw_n);
    for i in 0..raw_n {
        if ts[i].is_finite() && ys[i].is_finite() {
            clean_ts.push(ts[i]);
            clean_ys.push(ys[i]);
        }
    }
    if clean_ts.windows(2).any(|w| w[1] < w[0]) {
        let mut pairs: Vec<(f64, f64)> = clean_ts
            .iter()
            .copied()
            .zip(clean_ys.iter().copied())
            .collect();
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        clean_ts.clear();
        clean_ys.clear();
        clean_ts.extend(pairs.iter().map(|p| p.0));
        clean_ys.extend(pairs.iter().map(|p| p.1));
    }
    let ts = &clean_ts;
    let ys = &clean_ys;
    let n = ts.len();
    if n == 0 {
        return None;
    }

    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut scale = 0.0_f64;

    for &y in &ys[..n] {
        if y < min_v {
            min_v = y;
        }
        if y > max_v {
            max_v = y;
        }
        scale = scale.max(y.abs());
    }
    let nf = n as f64;
    // Normalize by the largest magnitude before summing/squaring. Without
    // this, perfectly finite values such as 1e308 overflow `sum` and `y*y`,
    // turning mean/RMS/std into inf. Dividing first also preserves the
    // high-offset case where `E[y^2] - E[y]^2` would catastrophically cancel.
    let (mean, rms, std_dev) = if scale == 0.0 {
        (0.0, 0.0, 0.0)
    } else {
        // Normalized absolute moments: used for RMS and as a fallback for
        // mean/std when values have opposite signs and their deltas overflow.
        let mut sum = 0.0;
        let mut sum_comp = 0.0;
        let mut sum_sq = 0.0;
        let mut sum_sq_comp = 0.0;
        for &y in &ys[..n] {
            let v = y / scale;
            compensated_add(&mut sum, &mut sum_comp, v);
            compensated_add(&mut sum_sq, &mut sum_sq_comp, v * v);
        }
        // The normalized moments are bounded by one mathematically. Clamp the
        // final rounding before multiplying by `scale` so a value just above
        // 1.0 cannot turn a finite input such as ±1e308 into infinity.
        let abs_mean_norm = ((sum + sum_comp) / nf).clamp(-1.0, 1.0);
        let mean_sq_norm = ((sum_sq + sum_sq_comp) / nf).clamp(0.0, 1.0);
        let rms = mean_sq_norm.sqrt() * scale;
        let fallback_std = || {
            let mut var_sum = 0.0;
            let mut var_comp = 0.0;
            for &y in &ys[..n] {
                let delta = y / scale - abs_mean_norm;
                compensated_add(&mut var_sum, &mut var_comp, delta * delta);
            }
            let var_norm = ((var_sum + var_comp) / nf).clamp(0.0, 1.0);
            var_norm.sqrt() * scale
        };
        // Center around the first sample before squaring when those deltas are
        // finite. This preserves full precision for large DC offsets (e.g.
        // 1e12 + alternating 0/1) without ever squaring large raw values.
        let origin = ys[0];
        let deltas_finite = ys[..n].iter().all(|&y| (y - origin).is_finite());
        let delta_scale = if deltas_finite {
            ys[..n]
                .iter()
                .fold(0.0_f64, |m, &y| m.max((y - origin).abs()))
        } else {
            f64::INFINITY
        };
        let (mean, std_dev) = if deltas_finite && delta_scale.is_finite() {
            if delta_scale == 0.0 {
                (origin, 0.0)
            } else {
                let mut delta_sum = 0.0;
                let mut delta_comp = 0.0;
                for &y in &ys[..n] {
                    compensated_add(&mut delta_sum, &mut delta_comp, (y - origin) / delta_scale);
                }
                let mean_delta_norm = ((delta_sum + delta_comp) / nf).clamp(-1.0, 1.0);
                let mean = origin + mean_delta_norm * delta_scale;
                if mean.is_finite() {
                    let mut var_sum = 0.0;
                    let mut var_comp = 0.0;
                    for &y in &ys[..n] {
                        let d = (y - origin) / delta_scale - mean_delta_norm;
                        compensated_add(&mut var_sum, &mut var_comp, d * d);
                    }
                    let var_norm = ((var_sum + var_comp) / nf).clamp(0.0, 1.0);
                    (mean, var_norm.sqrt() * delta_scale)
                } else {
                    (abs_mean_norm * scale, fallback_std())
                }
            }
        } else {
            (abs_mean_norm * scale, fallback_std())
        };
        (mean, rms, std_dev)
    };
    let duration_raw = (ts[n - 1] - ts[0]).max(0.0);
    let duration_s = if duration_raw.is_finite() {
        duration_raw
    } else {
        f64::MAX
    };

    let step_time = step_time_s.filter(|t| t.is_finite());
    let first_on_or_after = step_time
        .map(|st| ts.partition_point(|&t| t < st))
        .unwrap_or(0)
        .min(n);
    let tail_n = (n / 10).max(1);
    let initial_value = if first_on_or_after > 0 {
        let start = first_on_or_after.saturating_sub(5);
        stable_mean(&ys[start..first_on_or_after])
    } else {
        let count = tail_n.min(5);
        stable_mean(&ys[..count])
    };
    // Steady state must be measured from the tail of the post-step samples only; including
    // pre-trigger data (up to 90% of the capture) would bias steady state/overshoot badly.
    let post_start = if step_time.is_some() && first_on_or_after < n {
        first_on_or_after
    } else {
        0
    };
    let steady_n = n - post_start;
    let steady_tail = (steady_n / 10).max(1);
    let steady_state_value = stable_mean(&ys[n - steady_tail..n]);
    let step_delta = steady_state_value - initial_value;

    let (rise_time_s, overshoot_pct, settling_time_s) = if let Some(st) = step_time
        && step_delta.is_finite()
        // Use a scale-independent nonzero test. An absolute 1e-4 floor made
        // perfectly shaped microvolt/microamp/normalized steps lose every
        // step-response metric even though their relative shape was valid.
        && step_delta.abs() > 0.0
        && first_on_or_after < n
    {
        let dir = step_delta.signum();
        let y10 = initial_value + 0.10 * step_delta;
        let y90 = initial_value + 0.90 * step_delta;
        let post_t = &ts[first_on_or_after..];
        let post_y = &ys[first_on_or_after..];

        let t10 = post_y
            .iter()
            .position(|&y| (y - y10) * dir >= 0.0)
            .map(|i| post_t[i]);
        let t90 = post_y
            .iter()
            .position(|&y| (y - y90) * dir >= 0.0)
            .map(|i| post_t[i]);
        let rise = match (t10, t90) {
            (Some(a), Some(b)) if b >= a => (b - a).is_finite().then_some(b - a),
            _ => None,
        };

        let peak_extreme = if dir > 0.0 {
            post_y.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        } else {
            post_y.iter().copied().fold(f64::INFINITY, f64::min)
        };
        let overshoot_raw = ((peak_extreme - steady_state_value) * dir / step_delta.abs()) * 100.0;
        // Overshoot is an optional derived metric: when the finite operands
        // still overflow (e.g. peak and steady state have opposite signs at
        // magnitude ~1e308), report "not available" rather than inf/null.
        let overshoot = overshoot_raw.is_finite().then(|| overshoot_raw.max(0.0));

        // Settling time (2% band): last time the signal exits `steady_state ± 0.02 * |step_delta|`
        // measured from the step/trigger instant `st`, not from the start of the pre-trigger window.
        let band = 0.02 * step_delta.abs();
        let last_outside = (0..post_y.len())
            .rev()
            .find(|&i| (post_y[i] - steady_state_value).abs() > band);
        let settling = match last_outside {
            Some(idx) if idx + 1 < post_y.len() => {
                let elapsed = post_t[idx + 1] - st;
                elapsed.is_finite().then_some(elapsed.max(0.0))
            }
            Some(_) => None,
            None => Some(0.0),
        };
        (rise, overshoot, settling)
    } else {
        (None, None, None)
    };

    let sampling_quality = check_fft_sampling(ts);
    let (fft_sampling_non_uniform, fft_sampling_spacing_ratio) = match sampling_quality {
        Some(quality) => (Some(quality.non_uniform), Some(quality.spacing_ratio)),
        None => (None, None),
    };
    let (dominant_freq_hz, dominant_freq_mag) =
        if let Some(fft) = compute_fft_spectrum(ts, ys, WindowFunction::Hann, true) {
            (Some(fft.peak_freq_hz), Some(fft.peak_magnitude))
        } else {
            (None, None)
        };

    Some(WaveformStats {
        sample_count: n,
        duration_s,
        mean,
        min: min_v,
        max: max_v,
        peak_to_peak: finite_nonnegative_span(max_v - min_v),
        rms,
        std_dev,
        initial_value,
        steady_state_value,
        rise_time_s,
        overshoot_pct,
        settling_time_s,
        dominant_freq_hz,
        dominant_freq_mag,
        fft_sampling_non_uniform,
        fft_sampling_spacing_ratio,
    })
}

fn compensated_add(sum: &mut f64, comp: &mut f64, term: f64) {
    let updated = *sum + term;
    if sum.abs() >= term.abs() {
        *comp += (*sum - updated) + term;
    } else {
        *comp += (term - updated) + *sum;
    }
    *sum = updated;
}

fn finite_nonnegative_span(span: f64) -> f64 {
    if span.is_finite() {
        span.max(0.0)
    } else {
        f64::MAX
    }
}

fn stable_mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let scale = values.iter().fold(0.0_f64, |m, &v| m.max(v.abs()));
    if scale == 0.0 {
        return 0.0;
    }
    let mut sum = 0.0;
    let mut comp = 0.0;
    for &v in values {
        compensated_add(&mut sum, &mut comp, v / scale);
    }
    ((sum + comp) / values.len() as f64).clamp(-1.0, 1.0) * scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_step_response_rise_time_and_overshoot() {
        // Underdamped step from 0 -> 1.0 with peak 1.25 (25% overshoot)
        let n = 500usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 * 0.001).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&t| {
                // Classic damped cosine step response
                1.0 - (-12.0 * t).exp() * (35.0 * t).cos()
            })
            .collect();
        let stats = compute_waveform_stats(&ts, &ys).unwrap();
        assert!(stats.rise_time_s.unwrap() > 0.01 && stats.rise_time_s.unwrap() < 0.08);
        assert!(
            stats.overshoot_pct.unwrap() > 20.0 && stats.overshoot_pct.unwrap() < 50.0,
            "unexpected overshoot {:?}",
            stats.overshoot_pct
        );
        assert!(stats.settling_time_s.is_some());
    }

    #[test]
    fn no_step_time_reports_no_step_metrics() {
        let ts: Vec<f64> = (0..200).map(|i| i as f64 * 0.001).collect();
        let ys: Vec<f64> = ts.iter().map(|t| (t * 25.0).sin()).collect();
        let stats = compute_waveform_stats_with_step(&ts, &ys, None).unwrap();
        assert!(stats.rise_time_s.is_none());
        assert!(stats.overshoot_pct.is_none());
        assert!(stats.settling_time_s.is_none());
        assert!(stats.rms > 0.0);
    }

    #[test]
    fn trigger_relative_step_metrics_use_pre_and_post_window() {
        // Trigger at 0.0 with 0.2s of pre-trigger baseline followed by a 1st-order step.
        let ts: Vec<f64> = (0..500).map(|i| i as f64 * 0.001 - 0.2).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&t| {
                if t < 0.0 {
                    0.0
                } else {
                    1.0 - (-20.0 * t).exp()
                }
            })
            .collect();
        let stats = compute_waveform_stats_with_step(&ts, &ys, Some(0.0)).unwrap();
        let rise = stats.rise_time_s.unwrap();
        let settling = stats.settling_time_s.unwrap();
        assert!((rise - 0.11).abs() < 0.025, "rise={rise}");
        assert!(
            settling > 0.12 && settling < 0.35,
            "settling should be measured from trigger 0.0, got {settling}"
        );
        let overshoot = stats.overshoot_pct.unwrap();
        assert!((0.0..1.0).contains(&overshoot), "overshoot={overshoot}");
    }

    #[test]
    fn steady_state_ignores_pre_trigger_samples_with_90_percent_prefill() {
        let ts: Vec<f64> = (0..1000).map(|i| i as f64 * 0.001 - 0.9).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&t| {
                if t < 0.0 {
                    0.0
                } else {
                    1.0 - (-20.0 * t).exp()
                }
            })
            .collect();
        let stats = compute_waveform_stats_with_step(&ts, &ys, Some(0.0)).unwrap();
        let overshoot = stats.overshoot_pct.unwrap();
        assert!(
            overshoot < 10.0,
            "pre-trigger data polluted steady state/overshoot: {overshoot}"
        );
        let rise = stats.rise_time_s.unwrap();
        assert!(rise > 0.05 && rise < 0.12, "unexpected rise {rise}");
    }

    #[test]
    fn std_dev_remains_accurate_with_large_dc_offset() {
        for base in [0.0, 1e6, 1e8, 1e12] {
            let ts: Vec<f64> = (0..1000).map(|i| i as f64 * 0.001).collect();
            let ys: Vec<f64> = (0..1000).map(|i| base + (i % 2) as f64).collect();
            let stats = compute_waveform_stats_with_step(&ts, &ys, None).unwrap();
            assert!(
                (stats.std_dev - 0.5).abs() < 1e-6,
                "base={base} reported std_dev={}",
                stats.std_dev
            );
        }
    }

    #[test]
    fn large_finite_values_keep_mean_rms_std_finite_and_accurate() {
        let ts: Vec<f64> = (0..20).map(|i| i as f64 * 0.001).collect();
        let constant = vec![1e308_f64; 20];
        let stats = compute_waveform_stats_with_step(&ts, &constant, None).unwrap();
        assert!(stats.mean.is_finite() && (stats.mean - 1e308).abs() < 1e300);
        assert!(stats.rms.is_finite() && (stats.rms - 1e308).abs() < 1e300);
        assert!(stats.std_dev.is_finite() && stats.std_dev < 1e295);
        assert!(stats.initial_value.is_finite() && stats.steady_state_value.is_finite());

        let alternating: Vec<f64> = (0..20)
            .map(|i| if i % 2 == 0 { 1e308 } else { -1e308 })
            .collect();
        let stats = compute_waveform_stats_with_step(&ts, &alternating, None).unwrap();
        assert!(stats.mean.abs() < 1e296, "mean={}", stats.mean);
        assert!(
            stats.rms.is_finite() && (stats.rms - 1e308).abs() < 1e300,
            "rms={}",
            stats.rms
        );
        assert!(
            stats.std_dev.is_finite() && (stats.std_dev - 1e308).abs() < 1e300,
            "std={}",
            stats.std_dev
        );
        assert_eq!(
            stats.peak_to_peak,
            f64::MAX,
            "unrepresentable span must saturate to a finite value, not inf"
        );
        assert_numeric_fields_finite(&stats);
    }

    #[test]
    fn oversized_overshoot_is_unavailable_instead_of_infinite() {
        let ts: Vec<f64> = (0..100).map(|i| i as f64 * 0.001).collect();
        let mut ys: Vec<f64> = (0..100)
            .map(|i| if i < 10 { -1.6e308 } else { -1.5e308 })
            .collect();
        // Positive peak whose difference from the negative steady state
        // exceeds f64::MAX, while initial->steady step_delta remains finite.
        ys[50] = 1.7e308;
        let stats = compute_waveform_stats_with_step(&ts, &ys, Some(0.0)).unwrap();
        assert!(
            stats.overshoot_pct.is_none(),
            "unrepresentable overshoot must be None, got {:?}",
            stats.overshoot_pct
        );
        assert_numeric_fields_finite(&stats);
    }

    #[test]
    fn waveform_stats_exposes_fft_sampling_quality_for_advisory_and_rejected_windows() {
        let make_ts = |n: usize, step: &dyn Fn(usize) -> f64| -> Vec<f64> {
            let mut t = 0.0_f64;
            let mut ts = Vec::with_capacity(n);
            for i in 0..n {
                ts.push(t);
                t += step(i);
            }
            ts
        };
        let make_ys = |ts: &[f64]| -> Vec<f64> {
            ts.iter()
                .map(|&t| (2.0 * std::f64::consts::PI * 50.0 * t).sin())
                .collect()
        };

        // Regular sampling: explicit negative advisory.
        let regular = make_ts(2048, &|_| 0.001);
        let regular_stats = compute_waveform_stats(&regular, &make_ys(&regular)).unwrap();
        assert_eq!(regular_stats.fft_sampling_non_uniform, Some(false));
        let ratio = regular_stats.fft_sampling_spacing_ratio.unwrap();
        assert!((ratio - 1.0).abs() < 1e-9, "ratio={ratio}");
        assert!(regular_stats.dominant_freq_hz.is_some());

        // Symmetric 0.8/1.2 ms jitter passes through as advisory non-uniform
        // (trimmed ratio 1.5) and still exposes the FFT sampling verdict.
        let jitter = make_ts(2048, &|i| if i % 2 == 0 { 0.0008 } else { 0.0012 });
        let jitter_stats = compute_waveform_stats(&jitter, &make_ys(&jitter)).unwrap();
        assert_eq!(jitter_stats.fft_sampling_non_uniform, Some(true));
        assert!(jitter_stats.fft_sampling_spacing_ratio.is_some());
        assert!(
            jitter_stats.dominant_freq_hz.is_some(),
            "bounded symmetric jitter should still produce an FFT advisory result"
        );

        // Severe periodic 2 ms gaps are rejected by the FFT itself, but the
        // sampling verdict must remain visible in stats/MCP JSON rather than
        // degrading to None together with the dominant frequency.
        let gapped = make_ts(2048, &|i| if i % 20 == 19 { 0.002 } else { 0.001 });
        let gapped_stats = compute_waveform_stats(&gapped, &make_ys(&gapped)).unwrap();
        assert_eq!(gapped_stats.fft_sampling_non_uniform, Some(true));
        assert!(gapped_stats.fft_sampling_spacing_ratio.is_some());
        assert!(gapped_stats.dominant_freq_hz.is_none());
        assert!(gapped_stats.dominant_freq_mag.is_none());

        // Too few samples for the FFT window: quality fields are absent.
        let short_ts: Vec<f64> = (0..8).map(|i| i as f64 * 0.001).collect();
        let short_stats = compute_waveform_stats(&short_ts, &make_ys(&short_ts)).unwrap();
        assert_eq!(short_stats.fft_sampling_non_uniform, None);
        assert_eq!(short_stats.fft_sampling_spacing_ratio, None);
        assert!(short_stats.dominant_freq_hz.is_none());
        // Default-constructed legacy payloads remain valid with absent fields.
        let legacy = WaveformStats::default();
        assert_eq!(legacy.fft_sampling_non_uniform, None);
        assert_eq!(legacy.fft_sampling_spacing_ratio, None);
    }

    fn assert_numeric_fields_finite(stats: &WaveformStats) {
        for (name, value) in [
            ("duration_s", stats.duration_s),
            ("mean", stats.mean),
            ("min", stats.min),
            ("max", stats.max),
            ("peak_to_peak", stats.peak_to_peak),
            ("rms", stats.rms),
            ("std_dev", stats.std_dev),
            ("initial_value", stats.initial_value),
            ("steady_state_value", stats.steady_state_value),
        ] {
            assert!(value.is_finite(), "{name} is not finite: {value}");
        }
        for (name, value) in [
            ("rise_time_s", stats.rise_time_s),
            ("overshoot_pct", stats.overshoot_pct),
            ("settling_time_s", stats.settling_time_s),
            ("dominant_freq_hz", stats.dominant_freq_hz),
            ("dominant_freq_mag", stats.dominant_freq_mag),
        ] {
            if let Some(value) = value {
                assert!(value.is_finite(), "{name} is Some(non-finite {value})");
            }
        }
    }
}
