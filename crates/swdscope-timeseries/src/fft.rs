use std::cell::RefCell;
use std::f64::consts::PI;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

thread_local! {
    static CACHED_FFT_PLANNER: RefCell<FftPlanner<f64>> = RefCell::new(FftPlanner::new());
}

/// FFT windowing function for spectral leakage reduction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowFunction {
    #[default]
    Hann,
    Hamming,
    Blackman,
    Rectangular,
}

impl WindowFunction {
    pub fn label(self) -> &'static str {
        match self {
            WindowFunction::Hann => "Hann",
            WindowFunction::Hamming => "Hamming",
            WindowFunction::Blackman => "Blackman",
            WindowFunction::Rectangular => "Rectangular",
        }
    }

    fn coeff(self, i: usize, n: usize) -> f64 {
        if n <= 1 {
            return 1.0;
        }
        let x = 2.0 * PI * (i as f64) / ((n - 1) as f64);
        match self {
            WindowFunction::Hann => 0.5 * (1.0 - x.cos()),
            WindowFunction::Hamming => 0.54 - 0.46 * x.cos(),
            WindowFunction::Blackman => 0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos(),
            WindowFunction::Rectangular => 1.0,
        }
    }
}

/// One-sided real-signal FFT spectrum result.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FftSpectrum {
    pub freqs_hz: Vec<f64>,
    pub magnitudes: Vec<f64>,
    pub magnitudes_db: Vec<f64>,
    pub sample_rate_hz: f64,
    pub peak_freq_hz: f64,
    pub peak_magnitude: f64,
}

/// Computes the one-sided FFT magnitude spectrum of `(ts, ys)`.
///
/// Uses the largest power-of-two suffix (up to 16,384 points) for fast real-time UI updates,
/// optionally strips DC offset, applies the selected window with coherent gain compensation,
/// and returns linear & dB magnitudes plus the dominant AC peak frequency.
pub fn compute_fft_spectrum(
    ts: &[f64],
    ys: &[f64],
    window: WindowFunction,
    remove_dc: bool,
) -> Option<FftSpectrum> {
    let total = ts.len().min(ys.len());
    if total < 16 {
        return None;
    }

    // Pick largest power-of-2 <= min(total, 16384)
    let mut n = 1usize;
    let max_n = total.min(16_384);
    while n * 2 <= max_n {
        n *= 2;
    }
    let start = total - n;
    let t_slice = &ts[start..start + n];
    let y_slice = &ys[start..start + n];

    let span = t_slice[n - 1] - t_slice[0];
    if span <= 1e-9 || !span.is_finite() {
        return None;
    }
    if t_slice.iter().any(|t| !t.is_finite()) || y_slice.iter().any(|y| !y.is_finite()) {
        return None;
    }
    let sample_rate_hz = ((n - 1) as f64) / span;

    let mean = if remove_dc {
        y_slice.iter().sum::<f64>() / (n as f64)
    } else {
        0.0
    };

    let mut buffer: Vec<Complex<f64>> = Vec::with_capacity(n);
    let mut win_sum = 0.0;
    for (i, &y) in y_slice.iter().enumerate() {
        let w = window.coeff(i, n);
        win_sum += w;
        buffer.push(Complex::new((y - mean) * w, 0.0));
    }
    let norm = if win_sum > 1e-9 {
        2.0 / win_sum
    } else {
        2.0 / (n as f64)
    };

    let fft = CACHED_FFT_PLANNER.with(|planner| planner.borrow_mut().plan_fft_forward(n));
    fft.process(&mut buffer);

    // Real-signal one-sided spectrum: include DC and the Nyquist bin (0..=n/2).
    let half = n / 2;
    let bin_hz = sample_rate_hz / (n as f64);
    let mut freqs_hz = Vec::with_capacity(half + 1);
    let mut magnitudes = Vec::with_capacity(half + 1);
    let mut magnitudes_db = Vec::with_capacity(half + 1);

    let mut peak_freq_hz = 0.0;
    let mut peak_magnitude = 0.0;

    for (k, c) in buffer.iter().take(half + 1).enumerate() {
        let f = k as f64 * bin_hz;
        let mag = if k == 0 || (n.is_multiple_of(2) && k == half) {
            c.norm() * (norm * 0.5)
        } else {
            c.norm() * norm
        };
        let db = 20.0 * mag.max(1e-12).log10();
        if k > 0 && mag > peak_magnitude {
            peak_magnitude = mag;
            peak_freq_hz = f;
        }
        freqs_hz.push(f);
        magnitudes.push(mag);
        magnitudes_db.push(db);
    }

    Some(FftSpectrum {
        freqs_hz,
        magnitudes,
        magnitudes_db,
        sample_rate_hz,
        peak_freq_hz,
        peak_magnitude,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_accurately_detects_320hz_sine_component() {
        let fs = 2048.0;
        let n = 1024usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&t| 2.5 + 1.2 * (2.0 * PI * 320.0 * t).sin() + 0.3 * (2.0 * PI * 640.0 * t).sin())
            .collect();

        let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
        assert!(
            (spec.peak_freq_hz - 320.0).abs() <= 4.0,
            "expected peak near 320Hz, got {}Hz",
            spec.peak_freq_hz
        );
        assert!(
            (spec.peak_magnitude - 1.2).abs() < 0.15,
            "expected amplitude ~1.2, got {}",
            spec.peak_magnitude
        );
    }

    #[test]
    fn fft_rejects_non_finite_samples_and_keeps_nyquist_bin() {
        let fs = 16.0;
        let ts: Vec<f64> = (0..16).map(|i| i as f64 / fs).collect();
        let mut ys: Vec<f64> = (0..16)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Rectangular, false).unwrap();
        assert_eq!(spec.freqs_hz.len(), 9, "DC..=Nyquist bins must be present");
        assert!((spec.freqs_hz[8] - 8.0).abs() < 1e-9);
        assert!((spec.peak_freq_hz - 8.0).abs() < 1e-9);
        assert!(
            (spec.magnitudes[8] - 1.0).abs() < 1e-9,
            "Nyquist bin must not be doubled: {}",
            spec.magnitudes[8]
        );
        ys[3] = f64::NAN;
        assert!(
            compute_fft_spectrum(&ts, &ys, WindowFunction::Rectangular, false).is_none(),
            "non-finite input must not produce a NaN spectrum"
        );
    }
}
