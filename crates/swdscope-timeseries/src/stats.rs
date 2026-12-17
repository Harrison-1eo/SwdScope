use serde::{Deserialize, Serialize};

use crate::fft::{WindowFunction, compute_fft_spectrum};

/// Comprehensive waveform and control-loop step-response statistics.
/// Used both in the UI telemetry readout and by the MCP AI PID tuning tool.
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
    let ts = &clean_ts;
    let ys = &clean_ys;
    let n = ts.len();
    if n == 0 {
        return None;
    }

    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    let mut sum = 0.0;
    let mut sum_sq = 0.0;

    for &y in &ys[..n] {
        if y < min_v {
            min_v = y;
        }
        if y > max_v {
            max_v = y;
        }
        sum += y;
        sum_sq += y * y;
    }
    let nf = n as f64;
    let mean = sum / nf;
    let rms = (sum_sq / nf).sqrt();
    let var = (sum_sq / nf - mean * mean).max(0.0);
    let std_dev = var.sqrt();
    let duration_s = (ts[n - 1] - ts[0]).max(0.0);

    let step_time = step_time_s.filter(|t| t.is_finite());
    let first_on_or_after = step_time
        .map(|st| ts.partition_point(|&t| t < st))
        .unwrap_or(0)
        .min(n);
    let tail_n = (n / 10).max(1);
    let initial_value = if first_on_or_after > 0 {
        let start = first_on_or_after.saturating_sub(5);
        let count = first_on_or_after - start;
        ys[start..first_on_or_after].iter().sum::<f64>() / count as f64
    } else {
        let count = tail_n.min(5);
        ys[..count].iter().sum::<f64>() / count as f64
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
    let steady_state_value = ys[n - steady_tail..n].iter().sum::<f64>() / (steady_tail as f64);
    let step_delta = steady_state_value - initial_value;

    let (rise_time_s, overshoot_pct, settling_time_s) = if let Some(st) = step_time
        && step_delta.abs() > 1e-4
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
            (Some(a), Some(b)) if b >= a => Some(b - a),
            _ => None,
        };

        let peak_extreme = if dir > 0.0 {
            post_y.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        } else {
            post_y.iter().copied().fold(f64::INFINITY, f64::min)
        };
        let overshoot_raw = ((peak_extreme - steady_state_value) * dir / step_delta.abs()) * 100.0;
        let overshoot = Some(overshoot_raw.max(0.0));

        // Settling time (2% band): last time the signal exits `steady_state ± 0.02 * |step_delta|`
        // measured from the step/trigger instant `st`, not from the start of the pre-trigger window.
        let band = 0.02 * step_delta.abs();
        let last_outside = (0..post_y.len())
            .rev()
            .find(|&i| (post_y[i] - steady_state_value).abs() > band);
        let settling = match last_outside {
            Some(idx) if idx + 1 < post_y.len() => Some((post_t[idx + 1] - st).max(0.0)),
            Some(_) => None,
            None => Some(0.0),
        };
        (rise, overshoot, settling)
    } else {
        (None, None, None)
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
        peak_to_peak: max_v - min_v,
        rms,
        std_dev,
        initial_value,
        steady_state_value,
        rise_time_s,
        overshoot_pct,
        settling_time_s,
        dominant_freq_hz,
        dominant_freq_mag,
    })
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
}
