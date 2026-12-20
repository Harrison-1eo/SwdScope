use std::cell::RefCell;
use std::f64::consts::PI;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

thread_local! {
    static CACHED_FFT_PLANNER: RefCell<FftPlanner<f64>> = RefCell::new(FftPlanner::new());
}

/// Robust trimmed spacing ratio (`p90_dt / p10_dt`) above which an accepted
/// spectrum is flagged as non-uniform advisory.
pub const FFT_UNIFORM_SPACING_WARN_RATIO: f64 = 1.25;
/// Robust trimmed spacing ratio (`p90_dt / p10_dt`) above which
/// `compute_fft_spectrum` rejects the input instead of silently treating
/// irregular samples as uniformly spaced. Low-rate streams get a bounded
/// absolute-jitter allowance (see [`FFT_MAX_ABSOLUTE_JITTER_S`]) because a
/// 1 ms Windows timer tick is a large fraction of a 1–2 ms sampling period.
pub const FFT_MAX_SPACING_RATIO: f64 = 1.50;
/// Maximum `p90_dt - p10_dt` absolute jitter tolerated before the trimmed
/// spacing ratio becomes a hard rejection. Applies to low-rate streams whose
/// robust central interval is at least 0.5 ms (≤2 kHz), where millisecond OS timer
/// jitter naturally produces large ratios. A real dropout pattern still fails
/// the average-interval excess guard and sparse stalls still fail the pause
/// budget.
pub const FFT_MAX_ABSOLUTE_JITTER_S: f64 = 0.002;
/// Below this central step the normal ratio-only rule applies; higher-rate
/// sampling has enough resolution that a millisecond-scale spread would be
/// far too irregular for reliable spectral analysis.
const FFT_ABSOLUTE_JITTER_MIN_MEDIAN_STEP_S: f64 = 0.0005;
/// Bilateral mean-vs-central deviation limit, independent of the trimmed ratio.
/// Legitimate timer jitter keeps the mean near the nominal cadence (the 1 ms
/// pattern has mean 1 ms, median 0.933 ms, about +7.1%). Alternating bimodal
/// intervals such as 2/1 ms have a mean 25–50% away from either median
/// candidate and are rejected even when p90−p10 is only 1 ms or when their
/// trimmed ratio happens to be ≤1.5. This check is applied to every stream,
/// never only to the bounded-jitter branch.
const FFT_MAX_MEAN_STEP_DEVIATION: f64 = 0.08;
/// Independent raw hard ceiling for the single largest interval relative to
/// the robust central interval. The calibrated trimmed/pause rules allow an isolated scheduler
/// hiccup (2 kHz demo: ratio ≈11), but a truly extreme spacing spike cannot pass
/// just because robust trimming hides it. This is deliberately separate from
/// `FFT_MAX_SPACING_RATIO` (p90/p10) and from the pause-excess budget.
const FFT_MAX_INDIVIDUAL_SPACING_RATIO: f64 = 16.0;
/// An interval at or above this multiple of the robust central interval is
/// treated as a pause/gap outlier. 1.9 catches recurrent almost-double gaps
/// (1.9 / 1.95 / 1.99 ms replacing 1 ms every 15 samples) that a strict 2×
/// threshold misses entirely, while ordinary bounded low-rate OS jitter
/// (max 1.7 ms vs center 0.933 ms, ratio ≈1.82) stays below it.
pub const FFT_PAUSE_SPACING_MULTIPLIER: f64 = 1.9;
/// We reject when the total "extra" time contributed by pause outliers exceeds
/// this fraction of the analyzed span. Four percent catches recurrent
/// missing-sample patterns (for example one 2 ms gap every 19–20 intervals at
/// a 1 ms cadence, whose pause excess is about 4.8–5%), while a single tiny OS
/// jitter/hiccup is far below it and a 0.5 s sampling stall is far above it.
pub const FFT_MAX_PAUSE_EXCESS_FRACTION: f64 = 0.04;
/// Below the hard rejection limit, pause excess above this fraction of the span
/// is reported as `non_uniform=true` advisory while still computing.
const FFT_ADVISORY_PAUSE_EXCESS_FRACTION: f64 = 0.02;
/// Small-N single-sinusoid purity threshold (fraction of centered energy that
/// must be explained). Also used to decide whether an unwindowed best-fit
/// sinusoid below Nyquist already explains the signal as an off-bin tone.
const SMALL_N_SINUSOID_PURITY: f64 = 0.998;
/// Frequencies within this many bins of Nyquist are not used to refute
/// Nyquist dominance: a tone that close to Fs/2 is indistinguishable from
/// Nyquist over a finite window, and fitting there is numerically ill
/// conditioned because the sine column vanishes at Nyquist.
const NYQUIST_OFF_TONE_GUARD_BINS: f64 = 0.25;
/// Required relative dominance of the jointly fitted alternating component
/// over a jointly fitted sub-Nyquist sinusoid before the Nyquist override (or
/// the small-N Nyquist tone path) is allowed to replace the ordinary windowed
/// peak. This is deliberately a strict, same-basis amplitude comparison: a
/// near-equal lower/alternating mixture and every lower-dominant mixture stay
/// on the ordinary non-Nyquist path.
const NYQUIST_DOMINANCE_MARGIN: f64 = 0.01;
/// When the raw windowed argmax is already Nyquist but the reliable joint fit
/// shows a meaningful alternating component that is still clearly dominated by
/// a lower sinusoid, the windowed Nyquist peak is a scalloping/window artifact.
/// The largest sub-Nyquist windowed bin is then used instead. Requiring the
/// alternating amplitude to be at least half of the lower amplitude keeps this
/// fallback away from pure off-Nyquist tones (whose fitted alternating leakage
/// is tiny) and from noise that does not pass the joint R² gate.
const NYQUIST_REFUTED_MIN_ALTERNATING_RATIO: f64 = 0.5;
/// A pure two-level alternating cadence with no steps near its robust center
/// and this much absolute trimmed spread is treated as systematic bimodal
/// sampling rather than ordinary OS jitter. The bounded 1 kHz jitter pattern
/// has most intervals near its center and is exempt; healthy symmetric
/// sub-millisecond jitter (0.8/1.2 ms or 0.9/1.1 ms) has far smaller spread.
const FFT_MAX_BIMODAL_ABSOLUTE_SPREAD_S: f64 = 0.00125;

/// Sampling uniformity of the suffix window used for the FFT.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FftSamplingQuality {
    /// True when robust trimmed spacing or significant pause excess indicates
    /// non-uniform sampling, or timestamps are non-finite/non-increasing.
    /// Severe cases make `compute_fft_spectrum` return `None`.
    pub non_uniform: bool,
    /// Robust outlier ratio: maximum sample interval divided by the trimmed
    /// central sample interval (`>= 1.0`). A single moderate OS scheduling jitter can
    /// make this large without marking the spectrum non-uniform; use
    /// `non_uniform` and the trimmed/pause logic for the actual verdict.
    /// Non-finite or non-positive intervals yield `f64::INFINITY`.
    pub spacing_ratio: f64,
}

fn fft_suffix_len(total: usize) -> Option<usize> {
    if total < 16 {
        return None;
    }
    let mut n = 1usize;
    let max_n = total.min(16_384);
    while n * 2 <= max_n {
        n *= 2;
    }
    Some(n)
}

#[derive(Debug, Clone, Copy)]
struct SamplingAssessment {
    quality: FftSamplingQuality,
    severe: bool,
}

fn invalid_sampling_assessment() -> SamplingAssessment {
    SamplingAssessment {
        quality: FftSamplingQuality {
            non_uniform: true,
            spacing_ratio: f64::INFINITY,
        },
        severe: true,
    }
}

fn assess_sampling(t_slice: &[f64]) -> SamplingAssessment {
    if t_slice.iter().any(|t| !t.is_finite()) {
        return invalid_sampling_assessment();
    }
    let mut steps = Vec::with_capacity(t_slice.len().saturating_sub(1));
    for pair in t_slice.windows(2) {
        let dt = pair[1] - pair[0];
        if !dt.is_finite() || dt <= 0.0 {
            return invalid_sampling_assessment();
        }
        steps.push(dt);
    }
    if steps.is_empty() {
        return invalid_sampling_assessment();
    }
    steps.sort_by(f64::total_cmp);
    let count = steps.len();
    // Robust central step: mean of the middle half of the sorted intervals
    // (25% trimmed on each tail). Unlike a single middle element, this is not
    // biased toward one mode when a symmetric two-level jitter pattern has an
    // odd number of intervals (FFT suffix N is a power of two, so N-1 steps is
    // always odd), and it still ignores isolated outliers. Alternating
    // 0.8/1.2 ms and 0.9/1.1 ms jitter therefore presents its true 1 ms mean
    // cadence to the bilateral mean-vs-central check.
    let trim = count / 4;
    let middle = &steps[trim..count - trim];
    let median_step = middle.iter().sum::<f64>() / middle.len() as f64;
    let max_step = steps[count - 1];
    if !median_step.is_finite() || median_step <= 0.0 || !max_step.is_finite() {
        return invalid_sampling_assessment();
    }
    // Trim the extreme 10% on both tails: a single OS scheduling jitter or a
    // single short interval must not reject an otherwise regular stream.
    let p10_step = steps[(count - 1) / 10];
    let p90_step = steps[(count * 9 / 10).min(count - 1)];
    let trimmed_ratio = p90_step / p10_step;
    let span = t_slice[t_slice.len() - 1] - t_slice[0];
    let mean_step = span / count as f64;
    let mean_excess = (mean_step - median_step) / median_step;
    let mean_within_bound =
        mean_excess.is_finite() && mean_excess.abs() <= FFT_MAX_MEAN_STEP_DEVIATION;
    let bounded_low_rate_jitter = trimmed_ratio.is_finite()
        && trimmed_ratio > FFT_MAX_SPACING_RATIO
        && median_step >= FFT_ABSOLUTE_JITTER_MIN_MEDIAN_STEP_S
        && (p90_step - p10_step) <= FFT_MAX_ABSOLUTE_JITTER_S
        && mean_within_bound;
    // Outlier pause excess is measured relative to the median interval and
    // normalized by the total analyzed span. A moderate lone jitter contributes
    // well under 1% here; a 0.5 s stall contributes tens of percent.
    let pause_threshold = median_step * FFT_PAUSE_SPACING_MULTIPLIER;
    // Timestamps arrive from cumulative floating-point additions, so a gap
    // that is mathematically 2× the cadence can be a few ULPs below the
    // threshold. Use a tiny relative tolerance so periodic 2 ms gaps count.
    let pause_epsilon = median_step * 1e-9;
    let pause_excess: f64 = steps
        .iter()
        // Include equality: a 4 ms gap in a 1 ms stream is exactly the
        // documented 4× pause and must count, not fall through a strict `>`.
        .filter(|&&dt| dt + pause_epsilon >= pause_threshold)
        .map(|&dt| dt - median_step)
        .sum();
    let pause_excess_fraction = if span > 0.0 && span.is_finite() {
        pause_excess / span
    } else {
        f64::INFINITY
    };
    let spacing_ratio = max_step / median_step;
    // Pure two-level wide alternation (no meaningful mass near the center)
    // is a systematic bimodal/dropout cadence, not healthy timer jitter. The
    // bounded 1 kHz OS-jitter pattern has six intervals near its center per
    // eight and is not affected; 0.8/1.2 ms healthy jitter is at the hard
    // ratio boundary and has tiny absolute spread, so it stays advisory.
    let central_count = steps
        .iter()
        .filter(|&&dt| (dt - median_step).abs() <= median_step * 0.05)
        .count();
    let central_mass_fraction = central_count as f64 / count as f64;
    // A genuine two-level/bimodal cadence has two separate clusters with an
    // empty valley between them. Continuous multi-level jitter (uniform ±30%,
    // a 0.7–1.3 ms ramp or a 0.7–1.3 ms sinusoid) can have little mass within
    // ±5% of its center yet fills the mid-band between p10 and p90; it must
    // not be mistaken for a pure two-level pattern. Only when both the center
    // and the valley around the p10/p90 midpoint are nearly empty does the
    // wide-spread bimodal hard rejection apply.
    let valley_midpoint = 0.5 * (p10_step + p90_step);
    let valley_half_width = 0.15 * (p90_step - p10_step);
    let valley_count = steps
        .iter()
        .filter(|&&dt| (dt - valley_midpoint).abs() <= valley_half_width)
        .count();
    let valley_mass_fraction = valley_count as f64 / count as f64;
    let pure_two_level_wide = central_mass_fraction < 0.20
        && valley_mass_fraction < 0.10
        && (trimmed_ratio > FFT_MAX_SPACING_RATIO * 1.01
            || (p90_step - p10_step) > FFT_MAX_BIMODAL_ABSOLUTE_SPREAD_S);
    let severe = !trimmed_ratio.is_finite()
        || !mean_within_bound
        || spacing_ratio > FFT_MAX_INDIVIDUAL_SPACING_RATIO
        || (trimmed_ratio > FFT_MAX_SPACING_RATIO && !bounded_low_rate_jitter)
        || pause_excess_fraction > FFT_MAX_PAUSE_EXCESS_FRACTION
        || pure_two_level_wide;
    let non_uniform = severe
        || trimmed_ratio > FFT_UNIFORM_SPACING_WARN_RATIO
        || pause_excess_fraction > FFT_ADVISORY_PAUSE_EXCESS_FRACTION;
    SamplingAssessment {
        quality: FftSamplingQuality {
            non_uniform,
            spacing_ratio,
        },
        severe,
    }
}

/// Checks the same largest-power-of-two suffix window used by
/// [`compute_fft_spectrum`] for uniform sampling.
///
/// Returns `None` when fewer than 16 timestamps are available. Callers can use
/// this before or after `compute_fft_spectrum` returns `None` to distinguish
/// irregular sampling from insufficient data / non-finite samples.
pub fn check_fft_sampling(timestamps: &[f64]) -> Option<FftSamplingQuality> {
    let n = fft_suffix_len(timestamps.len())?;
    let start = timestamps.len() - n;
    Some(assess_sampling(&timestamps[start..start + n]).quality)
}

/// Narrowband purity: goodness of fit (`R²`) for the best single sinusoid near
/// FFT bin `k`, evaluated directly on the centered samples with a least-squares
/// intercept.
///
/// Used only by the small-N tone gate. With the 64-step frequency grid a clean
/// sinusoid at any inter-bin position explains more than 99.97% of centered
/// energy. White noise explains far less, while AR(1) colored noise with
/// rho≈0.5–0.999 can explain up to ~99.5% by chance but not this close to 1.
/// Requiring ≥99.8% purity prevents correlated low-frequency noise from being
/// promoted to a tone merely because the tiny-N median/MAD threshold is
/// unreliable.
fn sinusoid_fit_r_squared(
    y_slice: &[f64],
    scale: f64,
    mean_norm: f64,
    centered_sum_sq: f64,
    k: usize,
) -> f64 {
    let n = y_slice.len();
    let half = n / 2;
    if n < 8 || centered_sum_sq <= 0.0 || k == 0 || k >= half {
        return 0.0;
    }
    let nf = n as f64;
    let center = k as f64;
    let lo = (center - 0.75).max(0.25);
    let hi = (center + 0.75).min(half as f64 - 0.25);
    if hi < lo {
        return 0.0;
    }
    let mut best = 0.0_f64;
    // A fine coarse grid is needed for the narrowband purity gate below:
    // the best grid point for a pure tone must explain almost all centered
    // energy, not merely 99.55% as with the former 16-step grid.
    const GRID_STEPS: usize = 64;
    for step in 0..=GRID_STEPS {
        let bins = lo + (hi - lo) * step as f64 / GRID_STEPS as f64;
        let omega = 2.0 * PI * bins / nf;
        let (mut sc, mut ss, mut sz) = (0.0, 0.0, 0.0);
        let (mut scc, mut sss, mut scs) = (0.0, 0.0, 0.0);
        let (mut scz, mut ssz) = (0.0, 0.0);
        for (i, &y) in y_slice.iter().enumerate() {
            let z = y / scale - mean_norm;
            let angle = omega * i as f64;
            let (sin_a, cos_a) = angle.sin_cos();
            sc += cos_a;
            ss += sin_a;
            sz += z;
            scc += cos_a * cos_a;
            sss += sin_a * sin_a;
            scs += cos_a * sin_a;
            scz += cos_a * z;
            ssz += sin_a * z;
        }
        // Center the trig columns too so the fitted constant absorbs any
        // non-orthogonality at off-bin frequencies.
        let cc = scc - sc * sc / nf;
        let ssd = sss - ss * ss / nf;
        let cs = scs - sc * ss / nf;
        let cz = scz - sc * sz / nf;
        let szc = ssz - ss * sz / nf;
        let det = cc * ssd - cs * cs;
        if det <= f64::EPSILON * cc.max(ssd).powi(2).max(1.0) {
            continue;
        }
        let a = (cz * ssd - szc * cs) / det;
        let b = (szc * cc - cz * cs) / det;
        let explained = a * cz + b * szc;
        if explained.is_finite() {
            best = best.max((explained / centered_sum_sq).clamp(0.0, 1.0));
        }
    }
    best
}

/// Best goodness-of-fit (`R²`) for a single sinusoid at any frequency below
/// Nyquist near the windowed peak bin (`observed_k ± 1` bin, leaving
/// [`NYQUIST_OFF_TONE_GUARD_BINS`] as a no-fit guard at Fs/2). A near-Nyquist
/// off-bin tone is fitted almost perfectly by this off-Nyquist model even when
/// its alias interferes with the raw Nyquist projection; a pure Nyquist tone
/// or a Nyquist-dominant mixture cannot be explained that closely by one
/// sub-Nyquist sinusoid.
fn best_off_nyquist_sinusoid_r_squared(
    y_slice: &[f64],
    scale: f64,
    mean_norm: f64,
    centered_sum_sq: f64,
    observed_k: usize,
    half: usize,
) -> f64 {
    let n = y_slice.len();
    if n < 8 || centered_sum_sq <= 0.0 || half < 3 {
        return 0.0;
    }
    let lo = (observed_k as f64 - 1.0).max(1.0);
    let hi = ((half as f64 - NYQUIST_OFF_TONE_GUARD_BINS).min(observed_k as f64 + 1.0))
        .min(half as f64 - NYQUIST_OFF_TONE_GUARD_BINS);
    if hi < lo {
        return 0.0;
    }
    let nf = n as f64;
    let mut best = 0.0_f64;
    const GRID_STEPS: usize = 64;
    for step in 0..=GRID_STEPS {
        let bins = lo + (hi - lo) * step as f64 / GRID_STEPS as f64;
        let omega = 2.0 * PI * bins / nf;
        let (mut sc, mut ss, mut sz) = (0.0, 0.0, 0.0);
        let (mut scc, mut sss, mut scs) = (0.0, 0.0, 0.0);
        let (mut scz, mut ssz) = (0.0, 0.0);
        for (i, &y) in y_slice.iter().enumerate() {
            let z = y / scale - mean_norm;
            let (sin_a, cos_a) = (omega * i as f64).sin_cos();
            sc += cos_a;
            ss += sin_a;
            sz += z;
            scc += cos_a * cos_a;
            sss += sin_a * sin_a;
            scs += cos_a * sin_a;
            scz += cos_a * z;
            ssz += sin_a * z;
        }
        let cc = scc - sc * sc / nf;
        let ssd = sss - ss * ss / nf;
        let cs = scs - sc * ss / nf;
        let cz = scz - sc * sz / nf;
        let szc = ssz - ss * sz / nf;
        let det = cc * ssd - cs * cs;
        if det <= f64::EPSILON * cc.max(ssd).powi(2).max(1.0) {
            continue;
        }
        let a = (cz * ssd - szc * cs) / det;
        let b = (szc * cc - cz * cs) / det;
        let explained = a * cz + b * szc;
        if explained.is_finite() {
            best = best.max((explained / centered_sum_sq).clamp(0.0, 1.0));
        }
    }
    best
}

/// Best goodness-of-fit (`R²`) for the joint model
/// `constant + a * alternating + b * cos(ω i) + c * sin(ω i)` at any frequency
/// below Nyquist near one of `centers` (each searched over `center ± 0.75`
/// bins, keeping [`NYQUIST_OFF_TONE_GUARD_BINS`] away from Fs/2).
///
/// The alternating (Nyquist) coefficient is solved **jointly** with the lower
/// sinusoid, so a Nyquist-dominant tone plus a non-integer-bin lower companion
/// is explained almost perfectly even though the Nyquist projection slightly
/// contaminates the residual. Broadband colored noise (negative-rho AR(1)) still
/// leaves too much unexplained energy to pass the small-N purity threshold.
#[derive(Debug, Clone, Copy)]
struct JointNyquistFit {
    /// Centered-energy fraction explained by the joint model.
    r_squared: f64,
    /// Magnitude of the jointly fitted alternating coefficient in the
    /// normalized `y / scale` units (the true Nyquist amplitude).
    nyquist_amplitude_norm: f64,
    /// Amplitude `sqrt(b² + c²)` of the jointly fitted sub-Nyquist sinusoid
    /// `b*cos(ω i) + c*sin(ω i)`, in the same normalized units as
    /// `nyquist_amplitude_norm`. Unlike an integer-bin DFT magnitude, this is
    /// the coherent amplitude at the fitted off-bin frequency.
    lower_sinusoid_amplitude_norm: f64,
}

fn joint_nyquist_plus_sinusoid_r_squared(
    y_slice: &[f64],
    scale: f64,
    mean_norm: f64,
    centered_sum_sq: f64,
    centers: &[usize],
    half: usize,
) -> JointNyquistFit {
    let mut result = JointNyquistFit {
        r_squared: 0.0,
        nyquist_amplitude_norm: 0.0,
        lower_sinusoid_amplitude_norm: 0.0,
    };
    let n = y_slice.len();
    if n < 8 || centered_sum_sq <= 0.0 || half < 3 {
        return result;
    }
    let nf = n as f64;
    let mut best = 0.0_f64;
    const GRID_STEPS: usize = 64;
    for &center in centers {
        if center == 0 || center >= half {
            continue;
        }
        let lo = (center as f64 - 0.75).max(0.25);
        let hi = ((center as f64 + 0.75).min(half as f64 - 0.25))
            .min(half as f64 - NYQUIST_OFF_TONE_GUARD_BINS);
        if hi < lo {
            continue;
        }
        for step in 0..=GRID_STEPS {
            let bins = lo + (hi - lo) * step as f64 / GRID_STEPS as f64;
            let omega = 2.0 * PI * bins / nf;
            let (mut sc, mut ss, mut sa) = (0.0, 0.0, 0.0);
            let (mut scc, mut sss, mut scs, mut sca, mut ssa) = (0.0, 0.0, 0.0, 0.0, 0.0);
            let (mut sz, mut scz, mut ssz, mut saz) = (0.0, 0.0, 0.0, 0.0);
            for (i, &y) in y_slice.iter().enumerate() {
                let z = y / scale - mean_norm;
                let angle = omega * i as f64;
                let (sin_a, cos_a) = angle.sin_cos();
                let alt = if i % 2 == 0 { 1.0 } else { -1.0 };
                sc += cos_a;
                ss += sin_a;
                sa += alt;
                scc += cos_a * cos_a;
                sss += sin_a * sin_a;
                scs += cos_a * sin_a;
                sca += cos_a * alt;
                ssa += sin_a * alt;
                sz += z;
                scz += cos_a * z;
                ssz += sin_a * z;
                saz += alt * z;
            }
            // Center every column against the fitted intercept.
            let cc = scc - sc * sc / nf;
            let ssd = sss - ss * ss / nf;
            let aa = nf - sa * sa / nf;
            let cs = scs - sc * ss / nf;
            let ca = sca - sc * sa / nf;
            let sea = ssa - ss * sa / nf;
            let cz = scz - sc * sz / nf;
            let szc = ssz - ss * sz / nf;
            let az = saz - sa * sz / nf;
            // Symmetric 3x3 normal matrix for (cos, sin, alternating).
            let det = cc * (ssd * aa - sea * sea) - cs * (cs * aa - sea * ca)
                + ca * (cs * sea - ssd * ca);
            let largest = cc.max(ssd).max(aa);
            if !det.is_finite() || det <= f64::EPSILON * largest.powi(3).max(1.0) {
                continue;
            }
            let c11 = ssd * aa - sea * sea;
            let c12 = ca * sea - cs * aa;
            let c13 = cs * sea - ssd * ca;
            let c22 = cc * aa - ca * ca;
            let c23 = cs * ca - cc * sea;
            let c33 = cc * ssd - cs * cs;
            let explained = (cz * (c11 * cz + c12 * szc + c13 * az)
                + szc * (c12 * cz + c22 * szc + c23 * az)
                + az * (c13 * cz + c23 * szc + c33 * az))
                / det;
            if explained.is_finite() {
                let r_squared = (explained / centered_sum_sq).clamp(0.0, 1.0);
                if r_squared > best {
                    let cos_coefficient = (c11 * cz + c12 * szc + c13 * az) / det;
                    let sin_coefficient = (c12 * cz + c22 * szc + c23 * az) / det;
                    let alternating_coefficient = (c13 * cz + c23 * szc + c33 * az) / det;
                    let lower_amplitude = cos_coefficient.hypot(sin_coefficient);
                    if alternating_coefficient.is_finite() && lower_amplitude.is_finite() {
                        best = r_squared;
                        result = JointNyquistFit {
                            r_squared,
                            nyquist_amplitude_norm: alternating_coefficient.abs(),
                            lower_sinusoid_amplitude_norm: lower_amplitude,
                        };
                    }
                }
            }
        }
    }
    result
}

fn magnitude_db(magnitude: f64, peak_reference: f64) -> f64 {
    // Keep the floor relative to the spectrum peak so tiny signals retain
    // meaningful dB values, while exact zero bins stay finite. The floor is
    // ~313 dB below the peak (about one f64 epsilon in relative terms).
    let floor = if peak_reference.is_finite() && peak_reference > 0.0 {
        (peak_reference * f64::EPSILON).max(f64::MIN_POSITIVE)
    } else {
        1e-12
    };
    20.0 * magnitude.abs().max(floor).log10()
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
    /// Dominant AC peak frequency reported by the heuristic bin detector,
    /// snapped to the nearest FFT bin (no sub-bin interpolation is performed).
    /// DC (`freq == 0`) is excluded.
    ///
    /// This field is **not** a promise that the signal is a pure tone. For
    /// `N > 32` it is the largest bin that passes a median/MAD statistical
    /// threshold, so strongly colored noise (for example positive-rho AR(1)
    /// or pink noise) can be reported as a dominant peak. Consumers such as
    /// MCP/PID must treat it as a heuristic spectral peak, not as a validated
    /// single-tone measurement.
    pub peak_freq_hz: f64,
    /// Coherent-gain-compensated amplitude of the dominant AC peak. Constant
    /// signals have no AC peak, so both peak fields remain `0.0`; their DC
    /// magnitude is still available in `magnitudes[0]` when `remove_dc` is false.
    pub peak_magnitude: f64,
    /// True when robust spacing/pause checks mark the input as non-uniform.
    /// Severely non-uniform inputs are rejected with `None` instead of
    /// producing an unreliable spectrum.
    pub non_uniform: bool,
    /// Robust outlier ratio: max sample interval / central (25% trimmed mean)
    /// sample interval.
    pub spacing_ratio: f64,
}

/// Computes the one-sided FFT magnitude spectrum of `(ts, ys)`.
///
/// Uses the largest power-of-two suffix (up to 16,384 points) for fast real-time UI updates,
/// optionally strips DC offset, applies the selected window with coherent gain compensation,
/// and returns linear & dB magnitudes plus the dominant AC peak frequency.
///
/// Peak selection is a heuristic bin-peak detector, not a pure-tone classifier.
/// White noise below the robust statistical threshold reports no peak, and for
/// `N ≤ 32` a strict single-sinusoid narrowband-purity gate rejects positive- or
/// negative-rho AR(1), pink and brown noise (while intentionally suppressing
/// noisy small-N tones that are not almost pure, and accepting a Nyquist-
/// dominant tone only when it is pure Nyquist or fits the joint model
/// `alternating + constant + one sub-Nyquist sinusoid` at the small-N purity
/// threshold with the alternating amplitude dominant). For `N > 32`, however,
/// the median/MAD threshold is used directly, so strongly colored/low-frequency
/// noise (positive-rho AR(1), pink or brown noise) can exceed the threshold and
/// be reported as a dominant peak. That limitation is **not** fixed by the
/// Nyquist override: for every N the override additionally requires Nyquist
/// purity and dominance—either the residual after removing the alternating
/// projection is ~0 (pure alternating signal), or the joint
/// `constant + alternating + cos + sin` model explains R² ≥ 0.998 and its
/// jointly fitted alternating amplitude exceeds the jointly fitted sub-Nyquist
/// amplitude by a strict 1% margin (both amplitudes are coherent amplitudes in
/// the same normalized basis). Integer-bin DFT magnitudes are **not** used for
/// this comparison because an off-bin lower tone suffers scalloping loss there.
/// Hence a lower-dominant mixture (for example low amplitude 1.0 with Nyquist
/// 0.75 or 0.9) never qualifies, even when the alternating projection beats
/// every attenuated integer DFT bin. Negative-rho AR(1) noise fails the joint
/// R² gate and is never moved from a non-Nyquist windowed argmax to Nyquist;
/// if its ordinary windowed argmax is already Nyquist and the gate fails, its
/// frequency and windowed-spectrum magnitude are kept unchanged. When the raw
/// windowed argmax is Nyquist but a reliable joint fit instead shows a
/// substantial lower-dominant mixture on the N > 32 path, the peak falls back
/// to the strongest sub-Nyquist windowed bin with that bin's unchanged
/// windowed magnitude. `N > 32` peak output remains heuristic and must not be
/// treated as proof of a pure tone.
///
/// Because bins are not interpolated, a tone between bins can show amplitude
/// below its true amplitude (scalloping loss, up to ~15% for Hann and ~32% for
/// Blackman; symmetric-window Blackman also suppresses a low-frequency bin
/// between bins by roughly 10%, so use Rectangular when an exact off-bin
/// low-frequency amplitude is required). At exact Nyquist a symmetric window
/// leaks into the adjacent bin; the jointly fitted alternating amplitude
/// corrects frequency/amplitude only when the ordinary peak-acceptance gate
/// passes and either the residual is essentially pure alternating or the joint
/// Nyquist/lower-sinusoid fit passes both the all-N R² ≥ 0.998 purity gate and
/// the strict joint-amplitude dominance gate above. A pure off-bin tone at
/// least 0.25 bins below Nyquist, a lower-frequency-dominant mixture, and
/// negative-rho noise are therefore not overridden to Nyquist. A pure tone
/// within 0.25 bins of Nyquist lies inside the deliberate no-fit guard: it is
/// numerically indistinguishable from Nyquist over a finite window and **may**
/// be reported as Nyquist (with its ordinary alternating projection amplitude)
/// instead of at the windowed lower bin. The joint model deliberately fits
/// only one sub-Nyquist companion; multiple lower components, or a
/// near-Nyquist companion whose amplitude approaches or exceeds the alternating
/// amplitude, can fail the joint R²/dominance gate (especially at N ≤ 32,
/// where the fixed frequency grid is coarse), in which case the override is
/// conservatively withheld rather than reporting an unvalidated Nyquist
/// amplitude.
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
    let n = fft_suffix_len(total).expect("total >= 16 checked above");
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
    let sampling = assess_sampling(t_slice);
    let sampling_quality = sampling.quality;
    if sampling.severe {
        // FFT bins are indexed in sample order. Treating irregular samples as
        // uniformly spaced silently reports the wrong frequency/magnitude.
        return None;
    }
    let sample_rate_hz = ((n - 1) as f64) / span;
    let half = n / 2;
    let bin_hz = sample_rate_hz / (n as f64);
    let mut freqs_hz = Vec::with_capacity(half + 1);
    let mut magnitudes = Vec::with_capacity(half + 1);

    // Exact constant (including all zeros): no AC content exists. Bypass the
    // FFT so window leakage / rounding residuals can never be reported as a
    // spurious nonzero dominant frequency.
    let first_y = y_slice[0];
    if y_slice.iter().all(|&y| y == first_y) {
        for k in 0..=half {
            let f = k as f64 * bin_hz;
            let mag = if k == 0 && !remove_dc {
                first_y.abs()
            } else {
                0.0
            };
            freqs_hz.push(f);
            magnitudes.push(mag);
        }
        let peak_reference = magnitudes.iter().fold(0.0_f64, |m, &v| m.max(v));
        let magnitudes_db = magnitudes
            .iter()
            .map(|&m| magnitude_db(m, peak_reference))
            .collect();
        return Some(FftSpectrum {
            freqs_hz,
            magnitudes,
            magnitudes_db,
            sample_rate_hz,
            peak_freq_hz: 0.0,
            peak_magnitude: 0.0,
            non_uniform: sampling_quality.non_uniform,
            spacing_ratio: sampling_quality.spacing_ratio,
        });
    }

    // Normalize by the peak magnitude before any arithmetic. This keeps the
    // mean, DC removal and FFT butterflies finite for extreme finite inputs
    // (e.g. ±1e308) and then the spectrum is scaled back afterwards.
    let scale = y_slice.iter().fold(0.0_f64, |m, &y| m.max(y.abs()));
    if !scale.is_finite() || scale == 0.0 {
        return None;
    }
    let n_f = n as f64;
    // Always compute the mean: even with `remove_dc=false`, the AC bins must
    // be computed from a DC-free copy. Otherwise Hann/Hamming/Blackman window
    // main-lobe leakage turns a pure DC offset into a huge false low-frequency
    // peak (e.g. ~2 Hz instead of the real AC tone). The true DC bin is
    // restored separately below to preserve `remove_dc=false` semantics.
    // Neumaier-compensated sum of y/scale/n: dividing each term by n first
    // prevents overflow when summing huge finite values.
    let mut sum = 0.0_f64;
    let mut comp = 0.0_f64;
    for &y in y_slice {
        let term = (y / scale) / n_f;
        let t = sum + term;
        if sum.abs() >= term.abs() {
            comp += (sum - t) + term;
        } else {
            comp += (term - t) + sum;
        }
        sum = t;
    }
    let mean_norm = sum + comp;

    let mut buffer: Vec<Complex<f64>> = Vec::with_capacity(n);
    let mut win_sum = 0.0;
    let mut centered_sum_sq = 0.0_f64;
    let mut alternating_sum = 0.0_f64;
    for (i, &y) in y_slice.iter().enumerate() {
        let w = window.coeff(i, n);
        win_sum += w;
        let centered = y / scale - mean_norm;
        centered_sum_sq += centered * centered;
        alternating_sum += if i % 2 == 0 { centered } else { -centered };
        buffer.push(Complex::new(centered * w, 0.0));
    }
    let norm = if win_sum > 1e-9 {
        2.0 / win_sum
    } else {
        2.0 / n_f
    };

    let fft = CACHED_FFT_PLANNER.with(|planner| planner.borrow_mut().plan_fft_forward(n));
    fft.process(&mut buffer);

    // Real-signal one-sided spectrum: include DC and the Nyquist bin (0..=n/2).
    let mut normalized_magnitudes = Vec::with_capacity(half + 1);
    for (k, c) in buffer.iter().take(half + 1).enumerate() {
        let f = k as f64 * bin_hz;
        let mag_norm = if k == 0 {
            if remove_dc { 0.0 } else { mean_norm.abs() }
        } else if n.is_multiple_of(2) && k == half {
            c.norm() * (norm * 0.5)
        } else {
            c.norm() * norm
        };
        let mag = mag_norm * scale;
        if !f.is_finite() || !mag_norm.is_finite() || !mag.is_finite() {
            return None;
        }
        freqs_hz.push(f);
        magnitudes.push(mag);
        normalized_magnitudes.push(mag_norm);
    }
    let peak_reference = magnitudes.iter().fold(0.0_f64, |m, &v| m.max(v));
    let magnitudes_db: Vec<f64> = magnitudes
        .iter()
        .map(|&m| magnitude_db(m, peak_reference))
        .collect();
    if magnitudes_db.iter().any(|db| !db.is_finite()) {
        return None;
    }

    // Direct alternating projection. It is the exact pure-Nyquist amplitude
    // fallback below, but it is *not* compared with integer-bin DFT maxima:
    // an off-bin lower tone suffers scalloping loss in every unwindowed DFT
    // bin (for example 1.37 bins reads well below its coherent amplitude 1),
    // which can make a lower-dominant mixture appear Nyquist-dominant. The
    // joint time-domain model below compares coherent amplitudes instead.
    let nyquist_amp_norm = (alternating_sum / n_f).abs().min(1.0);
    // The unwindowed transform is used only to propose a centre bin for the
    // lower-companion frequency search; its peak magnitude is not a gate.
    let mut unwindowed: Vec<Complex<f64>> = y_slice
        .iter()
        .map(|&y| Complex::new(y / scale - mean_norm, 0.0))
        .collect();
    fft.process(&mut unwindowed);
    let mut best_other_amp = 0.0_f64;
    let mut best_other_k = 0usize;
    for (k, c) in unwindowed.iter().enumerate().take(half).skip(1) {
        let amp = c.norm() * (2.0 / n_f);
        if amp.is_finite() && amp > best_other_amp {
            best_other_amp = amp;
            best_other_k = k;
        }
    }

    // Pick the dominant AC peak with a statistically calibrated threshold:
    // median + z(bin_count) * scaled_MAD of the non-DC bins. For Rayleigh-
    // distributed white-noise magnitudes this sits several sigma above the
    // typical noise maximum (about 4.4x median), so white noise is not reported
    // as a tone, while a moderate sine buried in N(0,1) noise remains detectable.
    // The absolute floor rejects rounding residuals of near-constant signals.
    let mut ac_bins: Vec<f64> = normalized_magnitudes[1..=half].to_vec();
    ac_bins.sort_by(|a, b| a.total_cmp(b));
    let median = ac_bins[ac_bins.len() / 2];
    let mut deviations: Vec<f64> = ac_bins.iter().map(|&m| (m - median).abs()).collect();
    deviations.sort_by(|a, b| a.total_cmp(b));
    let mad = deviations[deviations.len() / 2];
    let bin_count = ac_bins.len() as f64;
    let z = 2.8 + 0.4 * bin_count.ln();
    let calibrated = median + z * 1.4826 * mad;
    // Absolute floor in normalized units: a few ULPs relative to the input's
    // peak magnitude. Low enough to keep a 0.001 ripple on a 1e12 DC bias
    // (1e-15 relative) detectable, high enough to reject mean-rounding residuals.
    let peak_threshold = calibrated.max(median * 4.4).max(f64::EPSILON * 2.0);

    let mut observed_max = 0.0_f64;
    let mut observed_k = 0usize;
    for (k, &mag_norm) in normalized_magnitudes.iter().enumerate().skip(1) {
        if mag_norm > observed_max {
            observed_max = mag_norm;
            observed_k = k;
        }
    }
    // A pure off-Nyquist tone must remain on the ordinary windowed path even
    // when its windowed argmax is the Nyquist bin (for example Rectangular
    // alias cancellation close to Fs/2). A single sub-Nyquist sinusoid near
    // the windowed peak explains almost all centered energy in that case; a
    // Nyquist-dominant mixture cannot be explained that closely by one lower
    // sinusoid alone.
    let lower_single_tone_explains_signal = best_off_nyquist_sinusoid_r_squared(
        y_slice,
        scale,
        mean_norm,
        centered_sum_sq,
        observed_k,
        half,
    ) >= SMALL_N_SINUSOID_PURITY;

    // A sinusoid concentrated in one peak should be detectable even when N is
    // tiny (16 points) and the median/MAD estimator is itself unreliable.
    // For white noise the maximum normalized bin is far below 0.85× the
    // centered RMS (~0.5 for N=16 and smaller for larger N), while even the
    // worst scalloped windowed tone stays above this ratio.
    let centered_rms_norm = (centered_sum_sq / n_f).sqrt();
    let statistical_peak = observed_max > peak_threshold;
    // The median/MAD estimator is unreliable with only 8–16 AC bins. For a
    // plausible concentrated peak, confirm it with a direct time-domain
    // single-sinusoid least-squares fit. This is a narrowband purity gate:
    // a pure tone at any inter-bin frequency explains >99.97% of centered
    // energy with the 64-step grid, white noise explains far less, and AR(1)
    // colored noise (including rho≈0.9–0.999) can fit one sinusoid surprisingly
    // well at N=16–32 (R² up to ~0.99) while still retaining a random residual.
    // Requiring 99.8% explained energy plus the peak/RMS concentration below
    // removes those colored-noise false positives without losing true tones.
    // Only small-N transforms need/use this fallback; for N>32 the median/MAD
    // threshold is reliable and colored low-frequency noise must not be
    // promoted to a tone by single-sinusoid goodness-of-fit alone.
    let concentrated_candidate = n <= 32
        && centered_rms_norm > 0.0
        && observed_max >= 0.60 * centered_rms_norm
        && observed_k > 0
        && observed_k < half;
    let pure_tone = concentrated_candidate
        && sinusoid_fit_r_squared(y_slice, scale, mean_norm, centered_sum_sq, observed_k)
            >= SMALL_N_SINUSOID_PURITY;
    // Nyquist purity and dominance, required for every N before the override
    // may replace the ordinary windowed peak with the alternating projection
    // (and before the small-N Nyquist tone path may accept it). A pure
    // alternating signal has essentially zero residual after its projection.
    // Otherwise a single lower sinusoid must not already explain the signal,
    // and the joint `constant + alternating + cos + sin` model must explain
    // ≥99.8% of centered energy with an alternating amplitude that clearly
    // dominates the jointly fitted sub-Nyquist amplitude. Comparing coherent
    // amplitudes from the same joint basis avoids the scalloping-loss bug:
    // a non-integer-bin lower tone can lose amplitude in every integer DFT
    // bin, but not in its jointly fitted sinusoid column. Lower-dominant
    // mixtures (for example low=1.0 with Nyquist 0.75/0.9) therefore never
    // pass this gate even though their alternating projection beats the
    // attenuated single-bin DFT maxima. Broadband negative-rho AR(1) noise
    // fails the joint R² gate and is never moved to Nyquist.
    let mut nyquist_joint_amplitude: Option<f64> = None;
    let mut lower_companion_refutes_window_nyquist = false;
    let nyquist_pure_tone =
        if centered_sum_sq > 0.0 && nyquist_amp_norm > 0.0 && !lower_single_tone_explains_signal {
            let signed_alternating = alternating_sum / n_f;
            let alternating_energy = signed_alternating * signed_alternating * n_f;
            let residual_energy = (centered_sum_sq - alternating_energy).max(0.0);
            if residual_energy <= centered_sum_sq * 1e-12 {
                true
            } else if best_other_k > 0 {
                let joint_fit = joint_nyquist_plus_sinusoid_r_squared(
                    y_slice,
                    scale,
                    mean_norm,
                    centered_sum_sq,
                    &[observed_k, best_other_k],
                    half,
                );
                let joint_fit_reliable = joint_fit.r_squared >= SMALL_N_SINUSOID_PURITY;
                let nyquist_joint_dominant = joint_fit_reliable
                    && joint_fit.nyquist_amplitude_norm > 0.0
                    && joint_fit.nyquist_amplitude_norm
                        > joint_fit.lower_sinusoid_amplitude_norm
                            * (1.0 + NYQUIST_DOMINANCE_MARGIN);
                let lower_joint_dominant = joint_fit_reliable
                    && joint_fit.nyquist_amplitude_norm > 0.0
                    && joint_fit.lower_sinusoid_amplitude_norm
                        > joint_fit.nyquist_amplitude_norm * (1.0 + NYQUIST_DOMINANCE_MARGIN)
                    && joint_fit.nyquist_amplitude_norm
                        >= joint_fit.lower_sinusoid_amplitude_norm
                            * NYQUIST_REFUTED_MIN_ALTERNATING_RATIO
                    && joint_fit.lower_sinusoid_amplitude_norm >= 0.5 * centered_rms_norm;
                // A reliable lower-dominant joint fit can also refute an ordinary
                // windowed Nyquist argmax caused by symmetric-window scalloping or
                // leakage. This applies only on the N>32 statistical path, only
                // when the raw argmax really is Nyquist, and only for a substantial
                // lower tone with a non-negligible alternating component. Pure
                // off-Nyquist tones were already excluded above.
                lower_companion_refutes_window_nyquist =
                    n > 32 && observed_k == half && lower_joint_dominant;
                if nyquist_joint_dominant {
                    nyquist_joint_amplitude = Some(joint_fit.nyquist_amplitude_norm);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
    // Small-N Nyquist acceptance: the ordinary single-sinusoid fit above
    // excludes observed_k == half, so a pure alternating tone needs its own
    // purity check (now shared with the all-N override gate above).
    let nyquist_small_n_tone = n <= 32
        && centered_sum_sq > 0.0
        && centered_rms_norm > 0.0
        && nyquist_pure_tone
        && (observed_max >= 0.60 * centered_rms_norm || nyquist_joint_amplitude.is_some());
    // For small N the median/MAD estimator is not trustworthy and AR(1)
    // colored noise frequently crosses the statistical threshold. Ignore that
    // threshold there and require near-total single-frequency purity instead,
    // so narrowband colored noise cannot become a false tone. Larger N keeps
    // the calibrated median/MAD path (including multi-tone/harmonic signals,
    // which legitimately have lower single-sinusoid purity).
    let peak_accepted = if n <= 32 {
        pure_tone || nyquist_small_n_tone
    } else {
        statistical_peak
    };
    let mut peak_freq_hz = 0.0;
    let mut peak_magnitude = 0.0;
    if observed_max > 0.0 && peak_accepted {
        peak_freq_hz = observed_k as f64 * bin_hz;
        peak_magnitude = observed_max * scale;
    }

    // At exactly Fs/2 a symmetric window has a main lobe cut in half by the
    // one-sided boundary, so its leakage bin can exceed the Nyquist bin even
    // for a pure alternating tone or a Nyquist-dominant mixture. Only after
    // the ordinary peak-acceptance gate has passed *and* the joint time-domain
    // fit proves the alternating component clearly dominates a lower sinusoid
    // do we replace the windowed bin choice with the jointly fitted alternating
    // amplitude/frequency. If the ordinary windowed argmax is already Nyquist
    // but the joint fit fails (e.g. broadband negative-rho noise), the ordinary
    // branch above keeps its frequency and windowed-spectrum magnitude intact.
    // If instead the reliable joint fit shows the opposite (a substantial lower
    // sinusoid dominating a meaningful alternating component on the N>32 path),
    // the raw windowed Nyquist peak is window leakage/scalloping and we fall
    // back to the strongest sub-Nyquist windowed bin with its unchanged
    // windowed magnitude.
    if peak_accepted && nyquist_pure_tone {
        peak_freq_hz = sample_rate_hz * 0.5;
        peak_magnitude = nyquist_joint_amplitude.unwrap_or(nyquist_amp_norm) * scale;
    } else if peak_accepted && lower_companion_refutes_window_nyquist {
        let mut fallback_k = 1usize;
        for k in 2..half {
            if normalized_magnitudes[k] > normalized_magnitudes[fallback_k] {
                fallback_k = k;
            }
        }
        peak_freq_hz = fallback_k as f64 * bin_hz;
        peak_magnitude = magnitudes[fallback_k];
    }
    if !peak_magnitude.is_finite() || !peak_freq_hz.is_finite() {
        return None;
    }

    Some(FftSpectrum {
        freqs_hz,
        magnitudes,
        magnitudes_db,
        sample_rate_hz,
        peak_freq_hz,
        peak_magnitude,
        non_uniform: sampling_quality.non_uniform,
        spacing_ratio: sampling_quality.spacing_ratio,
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

    #[test]
    fn fft_constant_0_1_has_no_spurious_peak() {
        let fs = 1024.0;
        let n = 1024usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        let ys = vec![0.1; n];
        for window in [
            WindowFunction::Hann,
            WindowFunction::Hamming,
            WindowFunction::Blackman,
            WindowFunction::Rectangular,
        ] {
            for remove_dc in [true, false] {
                let spec = compute_fft_spectrum(&ts, &ys, window, remove_dc).unwrap();
                assert!(
                    spec.magnitudes.iter().all(|m| m.is_finite()),
                    "{window:?} remove_dc={remove_dc} produced non-finite magnitudes"
                );
                assert!(spec.magnitudes_db.iter().all(|m| m.is_finite()));
                assert_eq!(
                    spec.peak_freq_hz, 0.0,
                    "{window:?} remove_dc={remove_dc} reported spurious peak at {}Hz",
                    spec.peak_freq_hz
                );
                assert_eq!(
                    spec.peak_magnitude, 0.0,
                    "{window:?} remove_dc={remove_dc} reported spurious peak magnitude {}",
                    spec.peak_magnitude
                );
                if remove_dc {
                    assert!(spec.magnitudes.iter().all(|&m| m == 0.0));
                } else {
                    assert!((spec.magnitudes[0] - 0.1).abs() < 1e-12);
                    assert!(spec.magnitudes[1..].iter().all(|&m| m == 0.0));
                }
            }
        }
    }

    #[test]
    fn fft_extreme_finite_values_stay_finite() {
        let n = 64usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / 64.0).collect();
        // Constant 1e308 with and without DC removal.
        let constant = vec![1e308_f64; n];
        for remove_dc in [true, false] {
            let spec =
                compute_fft_spectrum(&ts, &constant, WindowFunction::Hann, remove_dc).unwrap();
            assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
            assert!(spec.magnitudes_db.iter().all(|m| m.is_finite()));
            assert_eq!(spec.peak_freq_hz, 0.0);
            assert_eq!(spec.peak_magnitude, 0.0);
            if !remove_dc {
                assert!(spec.magnitudes[0].is_finite());
                assert!((spec.magnitudes[0] / 1e308 - 1.0).abs() < 1e-12);
            }
        }
        // Alternating ±1e308: a full-scale Nyquist component must remain finite.
        let alternating: Vec<f64> = (0..n)
            .map(|i| if i % 2 == 0 { 1e308 } else { -1e308 })
            .collect();
        let spec = compute_fft_spectrum(&ts, &alternating, WindowFunction::Rectangular, true)
            .expect("alternating ±1e308 should produce a finite spectrum");
        assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
        assert!(spec.magnitudes_db.iter().all(|m| m.is_finite()));
        assert!(spec.peak_magnitude.is_finite());
        assert_eq!(spec.peak_freq_hz, 32.0);
        assert!(spec.peak_magnitude.is_finite() && spec.peak_magnitude > 0.0);
        assert!((spec.peak_magnitude / 1e308 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn fft_detects_small_ac_ripple_on_large_dc_bias() {
        let fs = 2048.0;
        let n = 2048usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        for &(offset, amplitude) in &[
            (1.0e6_f64, 0.5_f64),
            (1.0e9, 0.5),
            (1.0e12, 0.5),
            (1.0e12, 0.001),
        ] {
            let ys: Vec<f64> = ts
                .iter()
                .map(|&t| offset + amplitude * (2.0 * PI * 125.0 * t).sin())
                .collect();
            let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
            assert!(
                (spec.peak_freq_hz - 125.0).abs() <= 4.0,
                "offset={offset:e} amp={amplitude}: expected ~125Hz peak, got {}Hz",
                spec.peak_freq_hz
            );
            assert!(
                (spec.peak_magnitude - amplitude).abs() < amplitude * 0.25 + 1e-4,
                "offset={offset:e}: expected amplitude ~{amplitude}, got {}",
                spec.peak_magnitude
            );
            assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
        }
    }

    #[test]
    fn fft_detects_tone_with_dc_offset_for_all_windows_without_remove_dc() {
        let fs = 2048.0;
        let n = 1024usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&t| 2.5 + 1.2 * (2.0 * PI * 320.0 * t).sin() + 0.3 * (2.0 * PI * 640.0 * t).sin())
            .collect();
        for window in [
            WindowFunction::Hann,
            WindowFunction::Hamming,
            WindowFunction::Blackman,
            WindowFunction::Rectangular,
        ] {
            for remove_dc in [true, false] {
                let spec = compute_fft_spectrum(&ts, &ys, window, remove_dc).unwrap();
                assert!(
                    (spec.peak_freq_hz - 320.0).abs() <= 4.0,
                    "{window:?} remove_dc={remove_dc}: DC leakage won; peak={}Hz",
                    spec.peak_freq_hz
                );
                assert!(
                    (spec.peak_magnitude - 1.2).abs() < 0.15,
                    "{window:?} remove_dc={remove_dc}: expected ~1.2 AC amplitude, got {}",
                    spec.peak_magnitude
                );
                assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
                assert!(spec.magnitudes_db.iter().all(|m| m.is_finite()));
                if remove_dc {
                    assert!(spec.magnitudes[0].abs() < 1e-9);
                } else {
                    // `remove_dc=false` must still report the true DC component.
                    assert!(
                        (spec.magnitudes[0] - 2.5).abs() < 0.05,
                        "{window:?}: DC bin={} expected ~2.5",
                        spec.magnitudes[0]
                    );
                }
            }
        }
    }

    #[test]
    fn fft_near_constant_with_lsb_jitter_does_not_report_dc_leakage_peak() {
        let fs = 2048.0;
        let n = 1024usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        let lsb = 3.3 / 4095.0;
        // Deterministic pseudo-random 12-bit LSB dither around 3.3 V.
        let mut state = 0x9E37_79B9u32;
        let ys: Vec<f64> = (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let frac = (state as f64 / u32::MAX as f64) - 0.5;
                3.3 + frac * lsb
            })
            .collect();
        for remove_dc in [true, false] {
            let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, remove_dc).unwrap();
            assert!(
                spec.peak_magnitude < 0.01,
                "remove_dc={remove_dc}: LSB jitter/DC leakage reported as peak {}Hz x {}",
                spec.peak_freq_hz,
                spec.peak_magnitude
            );
            if spec.peak_freq_hz > 0.0 {
                assert!(
                    spec.peak_magnitude <= lsb,
                    "remove_dc={remove_dc}: jitter peak magnitude {} exceeds one LSB ({lsb})",
                    spec.peak_magnitude
                );
            }
            assert_eq!(spec.peak_freq_hz, 0.0);
            assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
            if remove_dc {
                assert!(spec.magnitudes[0].abs() < 1e-12);
            } else {
                // Mean of the dithered samples is 3.3 within a fraction of LSB.
                assert!((spec.magnitudes[0] - 3.3).abs() < 1e-3);
            }
        }

        // A genuinely tiny AC ripple on the same near-constant bias must still
        // be detected when remove_dc=false (Hann window).
        let ripple: Vec<f64> = ts
            .iter()
            .map(|&t| 3.3 + 0.001 * (2.0 * PI * 100.0 * t).sin())
            .collect();
        let spec = compute_fft_spectrum(&ts, &ripple, WindowFunction::Hann, false).unwrap();
        assert!(
            (spec.peak_freq_hz - 100.0).abs() <= 4.0,
            "expected ~100Hz ripple peak, got {}Hz",
            spec.peak_freq_hz
        );
        assert!(
            (spec.peak_magnitude - 0.001).abs() < 0.0005,
            "expected ~0.001 ripple amplitude, got {}",
            spec.peak_magnitude
        );
    }

    fn gaussian_noise(n: usize, seed: u32) -> Vec<f64> {
        let mut state = seed;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let u1 = ((state as f64) + 1.0) / (u32::MAX as f64 + 2.0);
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let u2 = (state as f64) / (u32::MAX as f64);
            let r = (-2.0 * u1.ln()).sqrt();
            out.push(r * (2.0 * PI * u2).cos());
            if out.len() < n {
                out.push(r * (2.0 * PI * u2).sin());
            }
        }
        out
    }

    #[test]
    fn fft_detects_moderate_sine_in_white_noise() {
        // n=1024, fs=4096, Hann, y = 0.5*sin(2π500t) + N(0,1)
        let n = 1024usize;
        let fs = 4096.0_f64;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        for seed in [1u32, 42, 12345] {
            let noise = gaussian_noise(n, seed);
            let ys: Vec<f64> = ts
                .iter()
                .zip(noise.iter())
                .map(|(&t, &x)| 0.5 * (2.0 * PI * 500.0 * t).sin() + x)
                .collect();
            let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
            assert!(
                (spec.peak_freq_hz - 500.0).abs() <= 8.0,
                "seed={seed}: expected ~500Hz peak in noise, got {}Hz (mag {})",
                spec.peak_freq_hz,
                spec.peak_magnitude
            );
            assert!(
                (spec.peak_magnitude - 0.5).abs() < 0.2,
                "seed={seed}: expected ~0.5 amplitude, got {}",
                spec.peak_magnitude
            );
        }

        // n=4096, fs=4096, Hann, y = 0.2*sin(2π500t) + N(0,1)
        let n = 4096usize;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        for seed in [1u32, 42, 12345] {
            let noise = gaussian_noise(n, seed);
            let ys: Vec<f64> = ts
                .iter()
                .zip(noise.iter())
                .map(|(&t, &x)| 0.2 * (2.0 * PI * 500.0 * t).sin() + x)
                .collect();
            let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
            assert!(
                (spec.peak_freq_hz - 500.0).abs() <= 4.0,
                "seed={seed}: expected ~500Hz peak for amp=0.2, got {}Hz (mag {})",
                spec.peak_freq_hz,
                spec.peak_magnitude
            );
            assert!(
                (spec.peak_magnitude - 0.2).abs() < 0.12,
                "seed={seed}: expected ~0.2 amplitude, got {}",
                spec.peak_magnitude
            );
        }
    }

    #[test]
    fn fft_pure_white_noise_is_not_reported_as_a_tone() {
        for &(n, fs) in &[(1024usize, 4096.0_f64), (4096, 4096.0)] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            for seed in [1u32, 42, 12345] {
                let ys = gaussian_noise(n, seed);
                let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
                assert_eq!(
                    spec.peak_freq_hz, 0.0,
                    "n={n} seed={seed}: pure white noise reported tone at {}Hz",
                    spec.peak_freq_hz
                );
                assert_eq!(
                    spec.peak_magnitude, 0.0,
                    "n={n} seed={seed}: pure white noise reported magnitude {}",
                    spec.peak_magnitude
                );
                assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
            }
        }
    }

    #[test]
    fn fft_rejects_severely_non_uniform_sampling_and_exposes_quality() {
        // 256 samples at 200 Hz, with one 0.5 s stall after sample 127.
        let mut ts = Vec::new();
        let mut t = 0.0_f64;
        for i in 0..256 {
            ts.push(t);
            t += if i == 127 { 0.505 } else { 0.005 };
        }
        let ys: Vec<f64> = ts
            .iter()
            .map(|&x| 0.7 * (2.0 * PI * 25.0 * x).sin())
            .collect();
        let quality = check_fft_sampling(&ts).unwrap();
        assert!(quality.non_uniform);
        assert!(
            quality.spacing_ratio > 100.0,
            "ratio={}",
            quality.spacing_ratio
        );
        assert!(
            compute_fft_spectrum(&ts, &ys, WindowFunction::Hamming, true).is_none(),
            "severely non-uniform timestamps must not silently produce a wrong 17.4 Hz tone"
        );

        // Regular 200 Hz sampling passes with no warning.
        let regular_ts: Vec<f64> = (0..256).map(|i| i as f64 / 200.0).collect();
        let regular_quality = check_fft_sampling(&regular_ts).unwrap();
        assert!(!regular_quality.non_uniform);
        assert!((regular_quality.spacing_ratio - 1.0).abs() < 1e-9);
        let regular_ys: Vec<f64> = regular_ts
            .iter()
            .map(|&x| 0.7 * (2.0 * PI * 25.0 * x).sin())
            .collect();
        let regular =
            compute_fft_spectrum(&regular_ts, &regular_ys, WindowFunction::Hamming, true).unwrap();
        assert!(!regular.non_uniform);
        assert!((regular.peak_freq_hz - 25.0).abs() < 0.2);

        // Systematically bimodal timestamps (trimmed p90/p10 ratio 1.375) are
        // symmetric around the robust center, so the bilateral mean check no
        // longer rejects them; their wide pure two-level spread (1.5 ms)
        // must still be rejected as systematic bimodal sampling.
        let mut jittered_ts = vec![0.0_f64];
        let mut cur = 0.0_f64;
        for i in 0..63 {
            cur += if i % 2 == 0 { 0.004 } else { 0.0055 };
            jittered_ts.push(cur);
        }
        let jittered_ys: Vec<f64> = jittered_ts
            .iter()
            .map(|&x| (2.0 * PI * 10.0 * x).sin())
            .collect();
        let jittered_quality = check_fft_sampling(&jittered_ts).unwrap();
        assert!(jittered_quality.non_uniform);
        assert!(jittered_quality.spacing_ratio > 1.1);
        assert!(jittered_quality.spacing_ratio <= FFT_MAX_SPACING_RATIO);
        assert!(
            compute_fft_spectrum(&jittered_ts, &jittered_ys, WindowFunction::Hann, true).is_none(),
            "systematic 4/5.5 ms pure two-level bimodal sampling must still be rejected"
        );

        // Normal Windows demo-like sampling at 2 kHz with one isolated ~5 ms
        // OS scheduling hiccup: old max/min was >10x, but this must still
        // compute and not be flagged non-uniform.
        let mut demo_ts = Vec::with_capacity(1024);
        let mut cur = 0.0_f64;
        for i in 0..1024 {
            demo_ts.push(cur);
            let mut dt = if i == 500 { 0.0055 } else { 0.0005 };
            // Add small ordinary jitter to every interval while staying far
            // away from a real sampling pause.
            dt *= 1.0 + (((i * 37) % 11) as f64 - 5.0) * 0.004;
            cur += dt;
        }
        let demo_ys: Vec<f64> = demo_ts
            .iter()
            .map(|&x| (2.0 * PI * 100.0 * x).sin())
            .collect();
        let demo_quality = check_fft_sampling(&demo_ts).unwrap();
        assert!(
            !demo_quality.non_uniform,
            "single isolated scheduling jitter must not flag normal 2 kHz sampling: {demo_quality:?}"
        );
        let demo = compute_fft_spectrum(&demo_ts, &demo_ys, WindowFunction::Hann, true).unwrap();
        assert!(!demo.non_uniform);
        assert!((demo.peak_freq_hz - 100.0).abs() < 5.0);
    }

    #[test]
    fn fft_accepts_bounded_1khz_os_jitter_but_rejects_missing_samples() {
        // 1 kHz Mock-like stream: one ~0.7 ms and one ~1.7 ms interval per
        // 8-sample cycle, with the other intervals adjusted so the mean stays
        // at exactly 1 ms (timer jitter, not lost samples). p90/p10 ≈ 2.43.
        let mid = (0.008 - 0.0007 - 0.0017) / 6.0;
        let pattern = [0.0007_f64, mid, mid, mid, mid, mid, mid, 0.0017];
        let mut ts = Vec::with_capacity(2048);
        let mut cur = 0.0_f64;
        for i in 0..2048usize {
            ts.push(cur);
            cur += pattern[i % pattern.len()];
        }
        let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * 50.0 * t).sin()).collect();
        let quality = check_fft_sampling(&ts).unwrap();
        assert!(
            quality.spacing_ratio > FFT_MAX_SPACING_RATIO,
            "test stream should exceed the raw ratio limit: {quality:?}"
        );
        assert!(
            quality.non_uniform,
            "large jitter is still advisory: {quality:?}"
        );
        let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true)
            .expect("bounded low-rate timer jitter must not disable FFT");
        assert!((spec.peak_freq_hz - 50.0).abs() <= 2.0);
        assert!(spec.peak_magnitude > 0.7);

        // Real dropouts: skip every eighth sample at 1 kHz. Intervals alternate
        // 1 ms/2 ms, so p90/p10=2, but the mean interval is 12.5% larger than
        // the median. That systematic missing-sample signature must be rejected.
        let mut dropout_ts = Vec::with_capacity(2048);
        let mut cur = 0.0_f64;
        for i in 0..2048usize {
            dropout_ts.push(cur);
            cur += if i % 8 == 7 { 0.002 } else { 0.001 };
        }
        let dropout_ys: Vec<f64> = dropout_ts
            .iter()
            .map(|&t| (2.0 * PI * 50.0 * t).sin())
            .collect();
        let dropout_quality = check_fft_sampling(&dropout_ts).unwrap();
        assert!(dropout_quality.non_uniform, "{dropout_quality:?}");
        assert!(
            compute_fft_spectrum(&dropout_ts, &dropout_ys, WindowFunction::Hann, true).is_none(),
            "systematic dropped samples must remain a hard rejection"
        );
    }

    #[test]
    fn fft_db_floor_is_relative_to_peak_and_preserves_tiny_signals() {
        let ts: Vec<f64> = (0..64).map(|i| i as f64 / 64.0).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&x| 1e-13 * (2.0 * PI * 8.0 * x).sin())
            .collect();
        let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Rectangular, true).unwrap();
        let tone = spec
            .freqs_hz
            .iter()
            .position(|&f| (f - 8.0).abs() < 1e-9)
            .unwrap();
        let quiet = spec
            .freqs_hz
            .iter()
            .position(|&f| (f - 20.0).abs() < 1e-9)
            .unwrap();
        assert!((spec.magnitudes[tone] - 1e-13).abs() < 1e-20);
        assert!(
            (spec.magnitudes_db[tone] + 260.0).abs() < 0.5,
            "tone db={} (absolute 1e-12 floor would produce -240)",
            spec.magnitudes_db[tone]
        );
        assert!(
            spec.magnitudes_db[quiet] < spec.magnitudes_db[tone] - 200.0,
            "quiet bin {} should remain ~300 dB below the peak bin {}",
            spec.magnitudes_db[quiet],
            spec.magnitudes_db[tone]
        );

        // A 0.5-amplitude tone superimposed on a huge DC offset must retain its
        // real ~-6 dB value rather than being clamped to a relative floor.
        let ts: Vec<f64> = (0..1024).map(|i| i as f64 / 1024.0).collect();
        let ys: Vec<f64> = ts
            .iter()
            .map(|&x| 1e12 + 0.5 * (2.0 * PI * 125.0 * x).sin())
            .collect();
        let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Rectangular, false).unwrap();
        let tone = spec
            .freqs_hz
            .iter()
            .position(|&f| (f - 125.0).abs() < 1e-9)
            .unwrap();
        let expected_db = 20.0 * 0.5_f64.log10();
        assert!(
            (spec.magnitudes_db[tone] - expected_db).abs() < 0.2,
            "tone db={} expected={expected_db}",
            spec.magnitudes_db[tone]
        );
    }

    #[test]
    fn fft_nyquist_tone_has_exact_peak_frequency_and_amplitude_for_all_windows() {
        let fs = 2048.0;
        for n in [16usize, 64, 1024, 2048] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let ys: Vec<f64> = (0..n)
                .map(|i| 0.25 + if i % 2 == 0 { 1.0 } else { -1.0 })
                .collect();
            for window in [
                WindowFunction::Hann,
                WindowFunction::Hamming,
                WindowFunction::Blackman,
                WindowFunction::Rectangular,
            ] {
                let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                assert!(
                    (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                    "n={n} {window:?}: expected Nyquist {}Hz, got {}Hz",
                    fs / 2.0,
                    spec.peak_freq_hz
                );
                assert!(
                    (spec.peak_magnitude - 1.0).abs() < 1e-9,
                    "n={n} {window:?}: expected amplitude 1.0, got {}",
                    spec.peak_magnitude
                );
            }
        }
    }

    #[test]
    fn fft_small_n_pure_tones_are_detected_across_windows_and_positions() {
        let fs = 2048.0;
        for n in [16usize, 32] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let bin_hz = fs / n as f64;
            for window in [
                WindowFunction::Hann,
                WindowFunction::Hamming,
                WindowFunction::Blackman,
                WindowFunction::Rectangular,
            ] {
                for k in 1..(n / 2) {
                    let freq = k as f64 * bin_hz;
                    let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * freq * t).sin()).collect();
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    assert!(
                        (spec.peak_freq_hz - freq).abs() <= 1e-9,
                        "n={n} {window:?} k={k}: peak {}Hz, expected {freq}Hz",
                        spec.peak_freq_hz
                    );
                    assert!(
                        (spec.peak_magnitude - 1.0).abs() < 0.16,
                        "n={n} {window:?} k={k}: peak magnitude {}",
                        spec.peak_magnitude
                    );
                }
                // Worst-case scalloping positions between two bins.
                for half_bins in [1.5_f64, 2.5, 3.5, 5.5] {
                    if half_bins >= (n / 2 - 1) as f64 {
                        continue;
                    }
                    let freq = half_bins * bin_hz;
                    let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * freq * t).cos()).collect();
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    let low_bin = (freq / bin_hz).floor() * bin_hz;
                    let high_bin = low_bin + bin_hz;
                    assert!(
                        (spec.peak_freq_hz - low_bin).abs() < 1e-9
                            || (spec.peak_freq_hz - high_bin).abs() < 1e-9,
                        "n={n} {window:?} freq={freq}: peak {}Hz, expected one of {low_bin}/{high_bin}Hz",
                        spec.peak_freq_hz
                    );
                    assert!(
                        spec.peak_magnitude > 0.55,
                        "n={n} {window:?} freq={freq}: missed pure tone (peak_magnitude={})",
                        spec.peak_magnitude
                    );
                }
            }
        }
    }

    fn small_n_gaussian(seed: &mut u64) -> f64 {
        let mut uniform = || {
            *seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((*seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        let u1 = uniform().max(f64::MIN_POSITIVE);
        let u2 = uniform();
        (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
    }

    #[test]
    fn fft_small_n_white_noise_is_rarely_reported_as_tone() {
        let mut reported = 0usize;
        let mut total = 0usize;
        for n in [16usize, 32] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / 2048.0).collect();
            for window in [
                WindowFunction::Hann,
                WindowFunction::Hamming,
                WindowFunction::Blackman,
                WindowFunction::Rectangular,
            ] {
                for seed in 0..200u64 {
                    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(17);
                    let ys: Vec<f64> = (0..n).map(|_| small_n_gaussian(&mut state)).collect();
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    total += 1;
                    if spec.peak_magnitude > 0.0 {
                        reported += 1;
                    }
                }
            }
        }
        // A tone detector cannot be perfect with 16 samples, but random white
        // noise must not be routinely labelled as a pure tone.
        assert!(
            reported * 100 <= total * 2,
            "small-N white noise reported as tone in {reported}/{total} cases"
        );
    }

    #[test]
    fn fft_small_n_colored_ar1_noise_is_not_reported_as_tone() {
        // Regression: AR(1) low-pass colored noise has power concentrated in
        // a few low-frequency bins. The old small-N fallback accepted any
        // single-sinusoid fit explaining ≥85% of centered energy, which fired
        // on 17–92% of colored-noise windows. The narrowband purity gate now
        // requires ≥99.8% explained energy at small N, and the untrustworthy
        // median/MAD threshold is no longer allowed to bypass that gate.
        let mut reported = 0usize;
        let mut total = 0usize;
        for n in [16usize, 32] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / 2048.0).collect();
            for rho in [0.5_f64, 0.8, 0.9, 0.95, 0.98, 0.995, 0.999] {
                let innovation_scale = (1.0 - rho * rho).sqrt();
                for window in [
                    WindowFunction::Hann,
                    WindowFunction::Hamming,
                    WindowFunction::Blackman,
                    WindowFunction::Rectangular,
                ] {
                    for seed in 0..80u64 {
                        let mut state = seed
                            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            .wrapping_add(17)
                            .wrapping_add((rho.to_bits() ^ n as u64) << 1);
                        let mut x = 0.0_f64;
                        let mut ys = Vec::with_capacity(n);
                        for _ in 0..n {
                            x = rho * x + innovation_scale * small_n_gaussian(&mut state);
                            ys.push(x);
                        }
                        let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                        total += 1;
                        if spec.peak_magnitude > 0.0 {
                            reported += 1;
                        }
                        assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
                    }
                }
            }
        }
        assert_eq!(
            reported, 0,
            "small-N AR(1) colored noise reported as tone in {reported}/{total} cases"
        );
    }

    #[test]
    fn fft_small_n_pink_and_brown_noise_are_not_reported_as_tone() {
        // Pink (Paul Kellet 1/f approximation) and brown/red (leaky random
        // walk) noise both have concentrated low-frequency power and two-sided
        // spectral skirts rather than a single isolated coherent line. They
        // must also fail the small-N narrowband purity gate.
        let pink_step = |state: &mut u64, b: &mut [f64; 7]| -> f64 {
            let white = small_n_gaussian(state);
            b[0] = 0.99886 * b[0] + white * 0.0555179;
            b[1] = 0.99332 * b[1] + white * 0.0750759;
            b[2] = 0.96900 * b[2] + white * 0.1538520;
            b[3] = 0.86650 * b[3] + white * 0.3104856;
            b[4] = 0.55000 * b[4] + white * 0.5329522;
            b[5] = -0.7616 * b[5] - white * 0.0168980;
            let value = b[0] + b[1] + b[2] + b[3] + b[4] + b[5] + b[6] + white * 0.5362;
            b[6] = white * 0.115926;
            value * 0.11
        };
        let mut reported = 0usize;
        let mut total = 0usize;
        for n in [16usize, 32] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / 2048.0).collect();
            for window in [
                WindowFunction::Hann,
                WindowFunction::Hamming,
                WindowFunction::Blackman,
                WindowFunction::Rectangular,
            ] {
                for seed in 0..100u64 {
                    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(23);
                    let mut filters = [0.0_f64; 7];
                    let pink: Vec<f64> = (0..n)
                        .map(|_| pink_step(&mut state, &mut filters))
                        .collect();
                    let mut walk = 0.0_f64;
                    let brown: Vec<f64> = (0..n)
                        .map(|_| {
                            walk = 0.995 * walk + small_n_gaussian(&mut state);
                            walk
                        })
                        .collect();
                    for ys in [pink, brown] {
                        let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                        total += 1;
                        if spec.peak_magnitude > 0.0 {
                            reported += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(
            reported, 0,
            "small-N pink/brown noise reported as tone in {reported}/{total} cases"
        );
    }

    #[test]
    fn fft_rejects_systematic_bimodal_spacing_and_recurrent_gaps() {
        let fs = 2048.0_f64;
        let make_timestamps = |step: &dyn Fn(usize) -> f64, n: usize| -> Vec<f64> {
            let mut t = 0.0_f64;
            let mut ts = Vec::with_capacity(n);
            for i in 0..n {
                ts.push(t);
                t += step(i);
            }
            ts
        };
        let cases: [(&str, &dyn Fn(usize) -> f64); 6] = [
            // 2 ms / 1 ms alternating: p90−p10 is only 1 ms, but the mean is
            // far from either median candidate.
            ("alternating 2ms/1ms", &|i| {
                if i % 2 == 0 { 0.002 } else { 0.001 }
            }),
            // Extreme bimodal jitter: 0.1 ms intervals are far too short and
            // 1.9 ms far too long to be ordinary 1 kHz timer jitter.
            ("alternating 1.9ms/0.1ms", &|i| {
                if i % 2 == 0 { 0.0019 } else { 0.0001 }
            }),
            // Recurrent dropped samples: gaps exceed 2×median even though
            // fewer than 10% of intervals are long, so trimmed p90/p10 can
            // still look ≈1. These must be rejected by outlier-excess fraction.
            ("one 4ms gap every 20", &|i| {
                if i % 20 == 19 { 0.004 } else { 0.001 }
            }),
            ("one 3.9ms gap every 30", &|i| {
                if i % 30 == 29 { 0.0039 } else { 0.001 }
            }),
            ("one 4ms gap every 10", &|i| {
                if i % 10 == 9 { 0.004 } else { 0.001 }
            }),
            // Isolates the inclusive pause rule: the robust center stays at
            // ~1 ms, all trimmed ratios are ≈1, and 4×median is far below the
            // independent 16× raw cap. Only the >=2×median pause budget
            // catches these repeated 4 ms gaps.
            ("one 4ms gap every 40", &|i| {
                if i % 40 == 39 { 0.004 } else { 0.001 }
            }),
        ];
        for (name, step) in cases {
            for n in [64usize, 1024, 2048] {
                let ts = make_timestamps(step, n);
                let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * 73.0 * t).sin()).collect();
                let quality = check_fft_sampling(&ts).unwrap();
                assert!(
                    quality.non_uniform,
                    "{name}, n={n}: sampling must be flagged non-uniform: {quality:?}"
                );
                assert!(
                    compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).is_none(),
                    "{name}, n={n}: irregular sampling must not produce a spectrum"
                );
            }
        }
        // Sanity: ordinary uniform sampling at the same rate remains accepted.
        let regular: Vec<f64> = (0..2048).map(|i| i as f64 / fs).collect();
        let quality = check_fft_sampling(&regular).unwrap();
        assert!(!quality.non_uniform);
        assert!((quality.spacing_ratio - 1.0).abs() < 1e-12);

        // A single extreme max interval must fail the independent raw ratio
        // ceiling even though a lone outlier contributes <1% to the pause
        // budget (<4%), leaves the trimmed ratio and bilateral mean near 1,
        // and is therefore invisible to both those other checks.
        let mut extreme = vec![0.0_f64];
        let mut t = 0.0_f64;
        for i in 0..2048usize {
            t += if i == 700 { 0.018 } else { 0.001 };
            extreme.push(t);
        }
        let extreme_quality = check_fft_sampling(&extreme).unwrap();
        assert!(
            extreme_quality.spacing_ratio > FFT_MAX_INDIVIDUAL_SPACING_RATIO,
            "single 18 ms interval in a 1 kHz stream must exceed the 16× cap: {extreme_quality:?}"
        );
        assert!(extreme_quality.non_uniform);
        let extreme_ys: Vec<f64> = extreme
            .iter()
            .map(|&x| (2.0 * PI * 50.0 * x).sin())
            .collect();
        assert!(
            compute_fft_spectrum(&extreme, &extreme_ys, WindowFunction::Hann, true).is_none(),
            "extreme individual spacing spike must be rejected even below pause-excess budget"
        );
    }

    #[test]
    fn fft_nyquist_dominant_mixed_with_lower_tone_reports_nyquist() {
        // Regression: Hann/Blackman leak the true Nyquist tone into its
        // adjacent lower bin, and adding a 0.5-amplitude 50 Hz tone pushed that
        // leakage bin above the actual Nyquist bin. The old energy-share gate
        // required 90% while this mixture carries 1/(1+0.125)≈88.9%
        // (Nyquist variance is A², lower real tones average A²/2).
        let fs = 2048.0;
        for n in [16usize, 64, 1024, 2048] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let lower_bin_hz = fs / n as f64;
            for window in [
                WindowFunction::Hann,
                WindowFunction::Hamming,
                WindowFunction::Blackman,
                WindowFunction::Rectangular,
            ] {
                for phase in [0.0_f64, 0.7] {
                    let ys: Vec<f64> = ts
                        .iter()
                        .enumerate()
                        .map(|(i, &t)| {
                            let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                            alternation + 0.5 * (2.0 * PI * lower_bin_hz * t + phase).sin()
                        })
                        .collect();
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    assert!(
                        (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                        "n={n} {window:?} phase={phase}: expected Nyquist {}, got {}",
                        fs / 2.0,
                        spec.peak_freq_hz
                    );
                    assert!(
                        (spec.peak_magnitude - 1.0).abs() < 1e-6,
                        "n={n} {window:?} phase={phase}: Nyquist amplitude distorted: {}",
                        spec.peak_magnitude
                    );
                }
            }
        }
    }

    fn max_ac_bin(spec: &FftSpectrum) -> usize {
        (1..spec.magnitudes.len())
            .max_by(|&a, &b| spec.magnitudes[a].total_cmp(&spec.magnitudes[b]))
            .expect("spectrum has AC bins")
    }

    #[test]
    fn fft_near_nyquist_off_bin_tones_stay_at_windowed_peak_bin_not_nyquist() {
        let cases = [(1024usize, 1024.0_f64, 511.45_f64), (1024, 1024.0, 511.40)];
        for (n, fs, freq) in cases {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            for phase in [0.0_f64, 0.3, 0.7, 1.1] {
                let ys: Vec<f64> = ts
                    .iter()
                    .map(|&t| (2.0 * PI * freq * t + phase).sin())
                    .collect();
                for window in [
                    WindowFunction::Hann,
                    WindowFunction::Hamming,
                    WindowFunction::Blackman,
                    WindowFunction::Rectangular,
                ] {
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    let max_k = max_ac_bin(&spec);
                    assert!(
                        (spec.peak_freq_hz - spec.freqs_hz[max_k]).abs() < 1e-9,
                        "n={n} {window:?} freq={freq} phase={phase}: reported {}Hz, windowed max is {}Hz",
                        spec.peak_freq_hz,
                        spec.freqs_hz[max_k]
                    );
                    // Rectangular at 511.45 can have its own windowed max at
                    // the Nyquist bin because the mirrored alias cancels bin
                    // 511's DFT; that is an ordinary windowed-bin result, not
                    // an override. Whenever the windowed max is below Nyquist
                    // (the reviewer-reported cases), the override must not
                    // move it.
                    if max_k < n / 2 {
                        assert!(
                            (spec.peak_freq_hz - fs / 2.0).abs() > 1e-9,
                            "n={n} {window:?} freq={freq} phase={phase}: off-bin tone was moved to Nyquist (windowed max bin {max_k})"
                        );
                    }
                    assert!(
                        (spec.peak_magnitude - spec.magnitudes[max_k]).abs() < 1e-9,
                        "n={n} {window:?} freq={freq} phase={phase}: peak magnitude {} != max bin {}",
                        spec.peak_magnitude,
                        spec.magnitudes[max_k]
                    );
                }
            }
        }
        // Small N near-Nyquist off-bin case: Hann max is bin 31 (496 Hz),
        // not the Nyquist bin 32 (512 Hz).
        let n = 64usize;
        let fs = 1024.0_f64;
        let freq = 503.68_f64;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * freq * t).sin()).collect();
        let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
        let max_k = max_ac_bin(&spec);
        assert_eq!(max_k, 31, "Hann windowed max should be bin 31/496 Hz");
        assert!(
            (spec.peak_freq_hz - 496.0).abs() < 1e-9,
            "expected 496 Hz, got {} Hz",
            spec.peak_freq_hz
        );
        assert!(
            (spec.peak_magnitude - spec.magnitudes[31]).abs() < 1e-9,
            "peak magnitude {} must equal windowed max {}",
            spec.peak_magnitude,
            spec.magnitudes[31]
        );
        assert!(spec.magnitudes[31] > spec.magnitudes[32]);
    }

    #[test]
    fn fft_lower_tone_dominant_with_nyquist_mixture_does_not_override_to_nyquist() {
        for &(n, fs) in &[(1024usize, 1024.0_f64), (64, 1024.0)] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let bin1_hz = fs / n as f64;
            for nyq_amp in [0.75_f64, 0.8] {
                for window in [
                    WindowFunction::Hann,
                    WindowFunction::Hamming,
                    WindowFunction::Blackman,
                    WindowFunction::Rectangular,
                ] {
                    let ys: Vec<f64> = ts
                        .iter()
                        .enumerate()
                        .map(|(i, &t)| {
                            let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                            (2.0 * PI * bin1_hz * t).sin() + nyq_amp * alternation
                        })
                        .collect();
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    let max_k = max_ac_bin(&spec);
                    assert!(
                        (spec.peak_freq_hz - fs / 2.0).abs() > 1e-9,
                        "n={n} {window:?} nyq={nyq_amp}: low-dominant mixture reported Nyquist"
                    );
                    assert!(
                        (spec.peak_freq_hz - spec.freqs_hz[max_k]).abs() < 1e-9,
                        "n={n} {window:?} nyq={nyq_amp}: peak {}Hz != max bin {}Hz",
                        spec.peak_freq_hz,
                        spec.freqs_hz[max_k]
                    );
                    // Hann/Hamming/Rectangular peak squarely at the low bin.
                    // Blackman's half-bin-at-Nyquist leakage lobe can exceed
                    // the low bin in the raw windowed spectrum, but it must
                    // never be overridden to the Nyquist frequency itself.
                    if !matches!(window, WindowFunction::Blackman) {
                        assert!(
                            (spec.peak_freq_hz - bin1_hz).abs() < 1e-9,
                            "n={n} {window:?} nyq={nyq_amp}: expected low bin1 {}Hz, got {}Hz",
                            bin1_hz,
                            spec.peak_freq_hz
                        );
                    }
                    assert!(
                        (spec.peak_magnitude - spec.magnitudes[max_k]).abs() < 1e-9,
                        "n={n} {window:?} nyq={nyq_amp}: low-dominant peak magnitude {} != max bin {}",
                        spec.peak_magnitude,
                        spec.magnitudes[max_k]
                    );
                }
            }
        }
    }

    #[test]
    fn fft_nyquist_dominant_with_off_bin_lower_companion_matrix() {
        // Regression matrix: a dominant alternating (Nyquist) component plus
        // one sub-Nyquist companion at a non-integer bin, across small and
        // larger N, multiple frequencies/amplitudes/phases and all windows.
        // For N=16/32 the old residual-only purity gate dropped the peak.
        let fs = 2048.0_f64;
        for &n in &[16usize, 32, 64, 256] {
            let half = n / 2;
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let bin_hz = fs / n as f64;
            let companion_bins = [1.37_f64, half as f64 * 0.37 + 0.63, half as f64 - 1.63];
            for &companion_bin in &companion_bins {
                assert!(
                    companion_bin > 0.25 && companion_bin < half as f64 - 0.25,
                    "test frequency must stay below the Nyquist guard"
                );
                let companion_hz = companion_bin * bin_hz;
                for amplitude in [0.1_f64, 0.5] {
                    for phase in [0.0_f64, 0.9, 2.3] {
                        let ys: Vec<f64> = (0..n)
                            .map(|i| {
                                let t = i as f64 / fs;
                                let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                                alternation
                                    + amplitude * (2.0 * PI * companion_hz * t + phase).sin()
                            })
                            .collect();
                        for window in [
                            WindowFunction::Hann,
                            WindowFunction::Hamming,
                            WindowFunction::Blackman,
                            WindowFunction::Rectangular,
                        ] {
                            let spec = compute_fft_spectrum(&ts, &ys, window, true)
                                .expect("spectrum must exist");
                            assert!(
                                (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                                "n={n} bin={companion_bin} amp={amplitude} phase={phase} {window:?}: expected Nyquist {}, got {}",
                                fs / 2.0,
                                spec.peak_freq_hz
                            );
                            assert!(
                                (spec.peak_magnitude - 1.0).abs() < 5e-3,
                                "n={n} bin={companion_bin} amp={amplitude} phase={phase} {window:?}: Nyquist amplitude {} deviates from 1.0",
                                spec.peak_magnitude
                            );
                            assert!(
                                spec.magnitudes.iter().all(|m| m.is_finite())
                                    && spec.magnitudes_db.iter().all(|db| db.is_finite())
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fft_negative_rho_ar1_n32_stays_unreported_and_never_moved_to_nyquist() {
        let fs = 2048.0_f64;
        for &n in &[16usize, 32] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let mut reported = 0usize;
            let mut moved = 0usize;
            let mut total = 0usize;
            for rho in [-0.5_f64, -0.8, -0.9, -0.95, -0.99] {
                let innovation_scale = (1.0 - rho * rho).sqrt();
                for window in [
                    WindowFunction::Hann,
                    WindowFunction::Hamming,
                    WindowFunction::Blackman,
                    WindowFunction::Rectangular,
                ] {
                    for seed in 0..80u64 {
                        let mut state = seed
                            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            .wrapping_add(37)
                            .wrapping_add((rho.to_bits() ^ n as u64) << 1);
                        let mut x = 0.0_f64;
                        let mut ys = Vec::with_capacity(n);
                        for _ in 0..n {
                            x = rho * x + innovation_scale * small_n_gaussian(&mut state);
                            ys.push(x);
                        }
                        let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                        total += 1;
                        if spec.peak_magnitude > 0.0 {
                            reported += 1;
                            if (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9 {
                                moved += 1;
                            }
                        }
                    }
                }
            }
            assert_eq!(
                moved, 0,
                "n={n}: negative-rho AR(1) noise was moved/reported at Nyquist in {moved}/{total} cases"
            );
            assert_eq!(
                reported, 0,
                "n={n}: negative-rho AR(1) noise was falsely reported as a tone in {reported}/{total} cases"
            );
        }
    }

    #[test]
    fn fft_negative_rho_ar1_noise_is_not_reported_at_nyquist_small_n() {
        let n = 16usize;
        let fs = 2048.0_f64;
        let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
        let mut reported = 0usize;
        let mut nyquist_reported = 0usize;
        let mut total = 0usize;
        for rho in [-0.5_f64, -0.8, -0.9, -0.95, -0.99] {
            let innovation_scale = (1.0 - rho * rho).sqrt();
            for window in [
                WindowFunction::Hann,
                WindowFunction::Hamming,
                WindowFunction::Blackman,
                WindowFunction::Rectangular,
            ] {
                for seed in 0..200u64 {
                    let mut state = seed
                        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                        .wrapping_add(17)
                        .wrapping_add((rho.to_bits() ^ n as u64) << 1);
                    let mut x = 0.0_f64;
                    let mut ys = Vec::with_capacity(n);
                    for _ in 0..n {
                        x = rho * x + innovation_scale * small_n_gaussian(&mut state);
                        ys.push(x);
                    }
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    total += 1;
                    if spec.peak_magnitude > 0.0 {
                        reported += 1;
                    }
                    if (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9 {
                        nyquist_reported += 1;
                    }
                }
            }
        }
        assert_eq!(
            nyquist_reported, 0,
            "negative-rho AR(1) n=16 reported Nyquist in {nyquist_reported}/{total} cases"
        );
        assert!(
            reported * 100 <= total,
            "negative-rho AR(1) n=16 reported as tone in {reported}/{total} cases"
        );
    }

    #[test]
    fn fft_pure_nyquist_tone_all_windows_n_and_phases() {
        let fs = 2048.0_f64;
        for n in [16usize, 32, 64, 128, 256, 1024, 2048, 4096] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            for phase in [0.0_f64, 0.35, 0.8, 1.2, 2.4] {
                let amplitude = phase.cos();
                let ys: Vec<f64> = (0..n)
                    .map(|i| {
                        let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                        0.25 + amplitude * alternation
                    })
                    .collect();
                for window in [
                    WindowFunction::Hann,
                    WindowFunction::Hamming,
                    WindowFunction::Blackman,
                    WindowFunction::Rectangular,
                ] {
                    let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                    assert!(
                        (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                        "n={n} {window:?} phase={phase}: expected Nyquist {}, got {}",
                        fs / 2.0,
                        spec.peak_freq_hz
                    );
                    assert!(
                        (spec.peak_magnitude - amplitude.abs()).abs() < 1e-6,
                        "n={n} {window:?} phase={phase}: expected amplitude {}, got {}",
                        amplitude.abs(),
                        spec.peak_magnitude
                    );
                }
            }
        }
    }

    #[test]
    fn fft_symmetric_jitter_is_accepted_and_periodic_2ms_gaps_are_rejected() {
        let make_ts = |n: usize, pattern: &dyn Fn(usize) -> f64| -> Vec<f64> {
            let mut cur = 0.0_f64;
            let mut ts = Vec::with_capacity(n);
            for i in 0..n {
                ts.push(cur);
                cur += pattern(i);
            }
            ts
        };
        for (name, low_ms, high_ms, expect_advisory) in [
            ("alternating 0.9/1.1 ms", 0.9_f64, 1.1, false),
            ("alternating 0.8/1.2 ms", 0.8, 1.2, true),
        ] {
            let pattern = |i: usize| {
                if i.is_multiple_of(2) {
                    low_ms * 0.001
                } else {
                    high_ms * 0.001
                }
            };
            let n = 2048usize;
            let ts = make_ts(n, &pattern);
            let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * 50.0 * t).sin()).collect();
            let quality = check_fft_sampling(&ts).unwrap();
            assert_eq!(
                quality.non_uniform, expect_advisory,
                "{name}: unexpected quality {quality:?}"
            );
            let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true)
                .unwrap_or_else(|| panic!("{name}: healthy symmetric jitter was rejected"));
            assert!(
                (spec.peak_freq_hz - 50.0).abs() <= 4.0,
                "{name}: expected ~50 Hz, got {} Hz",
                spec.peak_freq_hz
            );
            assert!(spec.peak_magnitude > 0.7);
        }
        // Periodic missing samples: one 2 ms gap every 19 or 20 intervals
        // (~5% pause excess) must now be a hard rejection, not advisory.
        for period in [19usize, 20] {
            for n in [64usize, 1024, 2048] {
                let ts = make_ts(n, &|i| {
                    if i % period == period - 1 {
                        0.002
                    } else {
                        0.001
                    }
                });
                let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * 50.0 * t).sin()).collect();
                let quality = check_fft_sampling(&ts).unwrap();
                assert!(
                    quality.non_uniform,
                    "period={period} n={n}: periodic 2ms gap must be flagged: {quality:?}"
                );
                assert!(
                    compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).is_none(),
                    "period={period} n={n}: periodic 2ms gap must be rejected"
                );
            }
        }
    }

    #[test]
    fn fft_healthy_continuous_multilevel_jitter_is_accepted() {
        let n = 2048usize;
        let mut patterns: Vec<(&str, Vec<f64>)> = Vec::new();
        let mut ramp = Vec::with_capacity(n);
        let mut t = 0.0_f64;
        for i in 0..n {
            ramp.push(t);
            let phase = (i % 64) as f64 / 64.0;
            t += 0.0007 + 0.0006 * phase;
        }
        patterns.push(("ramp 0.7..1.3 ms", ramp));
        let mut sine = Vec::with_capacity(n);
        let mut t = 0.0_f64;
        for i in 0..n {
            sine.push(t);
            let phase = 2.0 * PI * (i % 64) as f64 / 64.0;
            t += 0.001 + 0.0003 * phase.sin();
        }
        patterns.push(("sine 0.7..1.3 ms", sine));
        let mut uniform = Vec::with_capacity(n);
        let mut t = 0.0_f64;
        let mut state = 0x1234_5678_9ABC_DEF1u64;
        for _ in 0..n {
            uniform.push(t);
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let u = ((state >> 11) as f64) / ((1u64 << 53) as f64);
            t += 0.001 * (1.0 + (-0.3 + 0.6 * u));
        }
        patterns.push(("uniform ±30%", uniform));
        for (name, ts) in patterns {
            let ys: Vec<f64> = ts.iter().map(|&x| (2.0 * PI * 50.0 * x).sin()).collect();
            let quality = check_fft_sampling(&ts).unwrap();
            assert!(
                quality.non_uniform,
                "{name}: wide but bounded multi-level jitter should be advisory: {quality:?}"
            );
            let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true)
                .unwrap_or_else(|| panic!("{name}: healthy continuous jitter was rejected"));
            assert!(
                (spec.peak_freq_hz - 50.0).abs() <= 4.0,
                "{name}: expected ~50 Hz, got {} Hz",
                spec.peak_freq_hz
            );
            assert!(
                spec.peak_magnitude > 0.5,
                "{name}: peak magnitude {}",
                spec.peak_magnitude
            );
        }
    }

    #[test]
    fn fft_rejects_periodic_near_2x_gaps() {
        let make_ts = |n: usize, gap_ms: f64| -> Vec<f64> {
            let mut cur = 0.0_f64;
            let mut ts = Vec::with_capacity(n);
            for i in 0..n {
                ts.push(cur);
                cur += if i % 15 == 14 { gap_ms * 0.001 } else { 0.001 };
            }
            ts
        };
        for gap_ms in [1.9_f64, 1.95, 1.99] {
            for n in [64usize, 1024, 2048] {
                let ts = make_ts(n, gap_ms);
                let ys: Vec<f64> = ts.iter().map(|&t| (2.0 * PI * 73.0 * t).sin()).collect();
                let quality = check_fft_sampling(&ts).unwrap();
                assert!(
                    quality.non_uniform,
                    "gap={gap_ms}ms n={n}: near-2x periodic gap must be flagged: {quality:?}"
                );
                assert!(
                    compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).is_none(),
                    "gap={gap_ms}ms n={n}: near-2x periodic gap must be rejected"
                );
            }
        }
    }

    #[test]
    fn fft_negative_rho_ar1_noise_not_moved_to_nyquist_large_n() {
        let mut total = 0usize;
        let mut moved_from_non_nyquist = 0usize;
        let mut nyquist_windowed = 0usize;
        for &(n, fs, seeds) in &[
            (64usize, 2048.0_f64, 60u64),
            (128, 2048.0, 50),
            (1024, 2048.0, 24),
        ] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            for rho in [-0.5_f64, -0.8, -0.9, -0.95, -0.99] {
                let innovation_scale = (1.0 - rho * rho).sqrt();
                for window in [
                    WindowFunction::Hann,
                    WindowFunction::Hamming,
                    WindowFunction::Blackman,
                    WindowFunction::Rectangular,
                ] {
                    for seed in 0..seeds {
                        let mut state = seed
                            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            .wrapping_add(17)
                            .wrapping_add((rho.to_bits() ^ n as u64) << 1);
                        let mut x = 0.0_f64;
                        let mut ys = Vec::with_capacity(n);
                        for _ in 0..n {
                            x = rho * x + innovation_scale * small_n_gaussian(&mut state);
                            ys.push(x);
                        }
                        let spec = compute_fft_spectrum(&ts, &ys, window, true).unwrap();
                        let max_k = max_ac_bin(&spec);
                        total += 1;
                        if max_k == n / 2 && spec.peak_magnitude > 0.0 {
                            nyquist_windowed += 1;
                            assert!(
                                (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                                "n={n} rho={rho} {window:?} seed={seed}: negative-rho noise with a raw Nyquist windowed max was reported at {} Hz",
                                spec.peak_freq_hz
                            );
                            let expected = spec.magnitudes[max_k];
                            assert!(
                                (spec.peak_magnitude - expected).abs()
                                    <= expected.abs().max(1.0) * 1e-9,
                                "n={n} rho={rho} {window:?} seed={seed}: ordinary Nyquist windowed peak magnitude {} != spectrum bin {expected}",
                                spec.peak_magnitude
                            );
                        }
                        if (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9 && max_k != n / 2 {
                            moved_from_non_nyquist += 1;
                        }
                        assert!(spec.magnitudes.iter().all(|m| m.is_finite()));
                    }
                }
            }
        }
        assert!(
            total > 0 && nyquist_windowed <= total,
            "unexpected negative-rho totals: total={total} nyquist_windowed={nyquist_windowed}"
        );
        assert_eq!(
            moved_from_non_nyquist, 0,
            "negative-rho AR(1) noise was moved from a non-Nyquist windowed max to Nyquist in {moved_from_non_nyquist}/{total} cases"
        );
    }

    #[test]
    fn fft_lower_dominant_noninteger_companion_matrix_never_reports_nyquist() {
        // Regression matrix for the fix-7 release blocker: a non-integer-bin
        // lower tone is attenuated in every integer DFT bin, so comparing the
        // alternating projection with single-bin DFT maxima promoted a
        // lower-dominant mixture to Nyquist (and rewrote its amplitude).
        // Requiring joint-fit Nyquist dominance fixes the moved peaks and the
        // raw-windowed-Nyquist cases; N <= 32 may report no peak, but no case
        // may report a false Nyquist frequency.
        let fs = 2048.0_f64;
        let windows = [
            WindowFunction::Hann,
            WindowFunction::Hamming,
            WindowFunction::Blackman,
            WindowFunction::Rectangular,
        ];
        let phases = [0.0_f64, 0.7, 1.9];
        for &n in &[16usize, 32, 64, 256] {
            let half = n / 2;
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let bin_hz = fs / n as f64;
            let bins = [
                1.37_f64,
                2.63,
                half as f64 * 0.37 + 0.63,
                half as f64 - 1.37,
                half as f64 - 1.63,
            ];
            for &bin in &bins {
                assert!(
                    bin > 0.25 && bin < half as f64 - 0.25,
                    "test frequency must stay away from the Nyquist guard"
                );
                let freq = bin * bin_hz;
                for &low_amp in &[1.0_f64, 1.5, 3.0] {
                    for &nyq_amp in &[0.05_f64, 0.3, 0.75, 0.9] {
                        for &phase in &phases {
                            let ys: Vec<f64> = (0..n)
                                .map(|i| {
                                    let t = i as f64 / fs;
                                    let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                                    nyq_amp * alternation
                                        + low_amp * (2.0 * PI * freq * t + phase).sin()
                                })
                                .collect();
                            for &window in &windows {
                                let spec = compute_fft_spectrum(&ts, &ys, window, true)
                                    .expect("clean mixed tones must produce a spectrum");
                                assert!(
                                    (spec.peak_freq_hz - fs / 2.0).abs() > 1e-9,
                                    "n={n} bin={bin} low={low_amp} nyq={nyq_amp} phase={phase} {window:?}: lower-dominant mixture reported Nyquist {}",
                                    spec.peak_freq_hz
                                );
                                if n > 32 {
                                    let best_subnyq = (1..half)
                                        .max_by(|&a, &b| {
                                            spec.magnitudes[a].total_cmp(&spec.magnitudes[b])
                                        })
                                        .expect("non-empty sub-Nyquist bins");
                                    assert!(
                                        spec.peak_magnitude > 0.0,
                                        "n={n} bin={bin} low={low_amp} nyq={nyq_amp} phase={phase} {window:?}: deterministic mixture lost its peak"
                                    );
                                    assert_eq!(
                                        spec.peak_freq_hz,
                                        best_subnyq as f64 * bin_hz,
                                        "n={n} bin={bin} low={low_amp} nyq={nyq_amp} phase={phase} {window:?}: expected strongest sub-Nyquist windowed bin"
                                    );
                                    let expected = spec.magnitudes[best_subnyq];
                                    assert!(
                                        (spec.peak_magnitude - expected).abs()
                                            <= expected.abs().max(1.0) * 1e-9,
                                        "n={n} bin={bin} low={low_amp} nyq={nyq_amp} phase={phase} {window:?}: peak magnitude {} != unchanged windowed bin {expected}",
                                        spec.peak_magnitude
                                    );
                                } else if spec.peak_magnitude > 0.0 {
                                    let best_subnyq = (1..half)
                                        .max_by(|&a, &b| {
                                            spec.magnitudes[a].total_cmp(&spec.magnitudes[b])
                                        })
                                        .expect("non-empty sub-Nyquist bins");
                                    assert_eq!(
                                        spec.peak_freq_hz,
                                        best_subnyq as f64 * bin_hz,
                                        "n={n} bin={bin} low={low_amp} nyq={nyq_amp} phase={phase} {window:?}: small-N accepted peak must be the lower windowed bin"
                                    );
                                    let expected = spec.magnitudes[best_subnyq];
                                    assert!(
                                        (spec.peak_magnitude - expected).abs()
                                            <= expected.abs().max(1.0) * 1e-9,
                                        "n={n} bin={bin} low={low_amp} nyq={nyq_amp} phase={phase} {window:?}: small-N peak magnitude {} != windowed bin {expected}",
                                        spec.peak_magnitude
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fft_equal_amplitude_nyquist_and_lower_tone_is_not_overridden() {
        // Joint-basis boundary: equal coherent amplitudes are not strict
        // Nyquist dominance. The raw windowed peak must stay untouched—it may
        // already be the Nyquist bin as an ordinary windowed result, but its
        // magnitude must be the windowed-spectrum value rather than the
        // alternating projection / joint amplitude.
        let fs = 2048.0_f64;
        for &n in &[64usize, 256] {
            let half = n / 2;
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let bin_hz = fs / n as f64;
            for &bin in &[1.37_f64, half as f64 - 1.37] {
                let freq = bin * bin_hz;
                for &phase in &[0.0_f64, 0.7, 1.9] {
                    let ys: Vec<f64> = (0..n)
                        .map(|i| {
                            let t = i as f64 / fs;
                            let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                            alternation + (2.0 * PI * freq * t + phase).sin()
                        })
                        .collect();
                    for window in [
                        WindowFunction::Hann,
                        WindowFunction::Hamming,
                        WindowFunction::Blackman,
                        WindowFunction::Rectangular,
                    ] {
                        let spec = compute_fft_spectrum(&ts, &ys, window, true)
                            .expect("equal-amplitude mixture must produce a spectrum");
                        let max_k = max_ac_bin(&spec);
                        assert!(
                            (spec.peak_freq_hz - spec.freqs_hz[max_k]).abs() < 1e-9,
                            "n={n} bin={bin} phase={phase} {window:?}: equal-amplitude mixture moved from ordinary max bin {} to {}",
                            spec.freqs_hz[max_k],
                            spec.peak_freq_hz
                        );
                        let expected = spec.magnitudes[max_k];
                        assert!(
                            (spec.peak_magnitude - expected).abs()
                                <= expected.abs().max(1.0) * 1e-9,
                            "n={n} bin={bin} phase={phase} {window:?}: equal-amplitude mixture changed ordinary peak magnitude {} to {}",
                            expected,
                            spec.peak_magnitude
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn fft_nyquist_dominant_noninteger_companion_r4_poc_extended() {
        // Original Nyquist-dominant + non-integer lower companion shape
        // y = (-1)^i + a*sin(2π*1.37*i/N + phase), across the full requested
        // N range. The joint amplitude comparison must preserve the Nyquist
        // frequency and coherent Nyquist amplitude without the old IF-gate
        // false negatives at N=128/1024/2048 or with the large companion.
        let fs = 2048.0_f64;
        for &n in &[16usize, 32, 64, 128, 256, 1024, 2048] {
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let freq = 1.37 * fs / n as f64;
            for &amp_low in &[0.1_f64, 0.5] {
                for &phase in &[0.0_f64, 1.9] {
                    let ys: Vec<f64> = (0..n)
                        .map(|i| {
                            let t = i as f64 / fs;
                            let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                            alternation + amp_low * (2.0 * PI * freq * t + phase).sin()
                        })
                        .collect();
                    for window in [
                        WindowFunction::Hann,
                        WindowFunction::Hamming,
                        WindowFunction::Blackman,
                        WindowFunction::Rectangular,
                    ] {
                        let spec = compute_fft_spectrum(&ts, &ys, window, true)
                            .expect("Nyquist-dominant mixture must produce a spectrum");
                        assert!(
                            (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                            "n={n} amp={amp_low} phase={phase} {window:?}: expected Nyquist {}, got {}",
                            fs / 2.0,
                            spec.peak_freq_hz
                        );
                        assert!(
                            (spec.peak_magnitude - 1.0).abs() < 5e-3,
                            "n={n} amp={amp_low} phase={phase} {window:?}: Nyquist amplitude {} deviates from 1.0",
                            spec.peak_magnitude
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn fft_nyquist_dominant_strong_near_nyquist_companion_matrix() {
        // Known-limit boundary that the joint gate also improves: a strong
        // near-Nyquist companion (0.8/0.95) can make raw-windowed and
        // single-bin DFT maxima misleading even though Nyquist is dominant.
        // The joint fit must still report Nyquist with at most 5e-3 amplitude
        // error at all four windows for N=16/32/64/256.
        let fs = 2048.0_f64;
        let phases = [0.0_f64, 0.7, 1.9];
        for &n in &[16usize, 32, 64, 256] {
            let half = n / 2;
            let ts: Vec<f64> = (0..n).map(|i| i as f64 / fs).collect();
            let freq = (half as f64 - 1.37) * fs / n as f64;
            for &amp_low in &[0.8_f64, 0.95] {
                for &phase in &phases {
                    let ys: Vec<f64> = (0..n)
                        .map(|i| {
                            let t = i as f64 / fs;
                            let alternation = if i % 2 == 0 { 1.0 } else { -1.0 };
                            alternation + amp_low * (2.0 * PI * freq * t + phase).sin()
                        })
                        .collect();
                    for window in [
                        WindowFunction::Hann,
                        WindowFunction::Hamming,
                        WindowFunction::Blackman,
                        WindowFunction::Rectangular,
                    ] {
                        let spec = compute_fft_spectrum(&ts, &ys, window, true).expect(
                            "Nyquist-dominant near-Nyquist mixture must produce a spectrum",
                        );
                        assert!(
                            (spec.peak_freq_hz - fs / 2.0).abs() < 1e-9,
                            "n={n} amp={amp_low} phase={phase} {window:?}: expected Nyquist {}, got {}",
                            fs / 2.0,
                            spec.peak_freq_hz
                        );
                        assert!(
                            (spec.peak_magnitude - 1.0).abs() < 5e-3,
                            "n={n} amp={amp_low} phase={phase} {window:?}: Nyquist amplitude {} deviates from 1.0",
                            spec.peak_magnitude
                        );
                    }
                }
            }
        }
    }
}
