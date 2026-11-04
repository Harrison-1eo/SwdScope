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

    // Estimate initial and steady-state values from first & last 10% (min 1 sample)
    let tail_n = (n / 10).max(1);
    let initial_value = ys[..tail_n.min(5)].iter().sum::<f64>() / (tail_n.min(5) as f64);
    let steady_state_value = ys[n - tail_n..n].iter().sum::<f64>() / (tail_n as f64);
    let step_delta = steady_state_value - initial_value;

    let (rise_time_s, overshoot_pct, settling_time_s) = if step_delta.abs() > 1e-4 {
        let dir = step_delta.signum();
        let y10 = initial_value + 0.10 * step_delta;
        let y90 = initial_value + 0.90 * step_delta;

        let t10 = (0..n).find(|&i| (ys[i] - y10) * dir >= 0.0).map(|i| ts[i]);
        let t90 = (0..n).find(|&i| (ys[i] - y90) * dir >= 0.0).map(|i| ts[i]);
        let rise = match (t10, t90) {
            (Some(a), Some(b)) if b >= a => Some(b - a),
            _ => None,
        };

        let peak_extreme = if dir > 0.0 { max_v } else { min_v };
        let overshoot_raw = ((peak_extreme - steady_state_value) * dir / step_delta.abs()) * 100.0;
        let overshoot = Some(overshoot_raw.max(0.0));

        // Settling time (2% band): last time the signal exits `steady_state ± 0.02 * |step_delta|`
        let band = 0.02 * step_delta.abs();
        let last_outside = (0..n)
            .rev()
            .find(|&i| (ys[i] - steady_state_value).abs() > band);
        let settling = match last_outside {
            Some(idx) if idx + 1 < n => Some((ts[idx + 1] - ts[0]).max(0.0)),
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
}
