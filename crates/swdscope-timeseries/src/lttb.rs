use crate::ring_buffer::ChannelBuffer;

/// Overflow-safe mean for a finite slice range. Values are divided by the
/// largest magnitude before summation so a bucket of many ±f64::MAX samples
/// cannot overflow, then rescaled once. The normalized average is clamped to
/// [-1, 1] before rescaling so rounding can never overshoot to infinity.
fn scaled_range_mean(start: usize, end: usize, value: impl Fn(usize) -> f64) -> f64 {
    if start >= end {
        return 0.0;
    }
    let mut scale = 0.0_f64;
    for i in start..end {
        scale = scale.max(value(i).abs());
    }
    if scale == 0.0 || !scale.is_finite() {
        return 0.0;
    }
    let mut normalized_sum = 0.0_f64;
    for i in start..end {
        normalized_sum += value(i) / scale;
    }
    let normalized_mean = (normalized_sum / (end - start) as f64).clamp(-1.0, 1.0);
    normalized_mean * scale
}

/// Twice the triangle area in scale-normalized coordinates.
///
/// LTTB compares candidates B sharing the same anchors A and C and bucket
/// scales, so dividing x coordinates by max(|x|) and y coordinates by max(|y|)
/// preserves their ordering. The caller computes both scales once across A, C
/// and every candidate B: a per-candidate scale would itself change the area
/// ranking when candidates have different magnitudes. Normalized differences
/// lie in [-2, 2] and their products in [-4, 4], eliminating overflow and the
/// resulting `inf - inf = NaN` comparisons at finite values such as ±1e308.
fn normalized_triangle_area2(
    a: [f64; 2],
    b: [f64; 2],
    c: [f64; 2],
    t_scale: f64,
    y_scale: f64,
) -> f64 {
    if t_scale == 0.0 || y_scale == 0.0 {
        return 0.0;
    }
    let (na, nb, nc) = (a[0] / t_scale, b[0] / t_scale, c[0] / t_scale);
    let (ya, yb, yc) = (a[1] / y_scale, b[1] / y_scale, c[1] / y_scale);
    ((na - nc) * (yb - ya) - (na - nb) * (yc - ya)).abs()
}

/// Largest-Triangle-Three-Buckets (LTTB) dynamic viewport downsampling directly on a `ChannelBuffer`.
///
/// Guarantees:
/// - Returns at most `max_points` real, finite sample vertices (`[timestamp_s, value]`).
/// - Selects bucket representatives by triangle area inside `[t_start, t_end]`.
/// - Zero intermediate full-copy of the entire ring buffer for normal finite data.
///
/// LTTB is a visual approximation, **not** an extrema-preserving reducer: a
/// single-sample spike can be discarded when its bucket selects a different
/// point. Non-finite timestamps/values are omitted; use statistics or raw
/// samples when every anomaly must be retained.
pub fn lttb_downsample_buffer(
    buf: &ChannelBuffer,
    t_start: f64,
    t_end: f64,
    max_points: usize,
) -> Vec<[f64; 2]> {
    // Use the strict viewport range: `range_indices` deliberately expands by
    // one neighbor for UI line continuity, which would leak out-of-viewport
    // points into CSV/export and single-point downsampling results.
    let (lo, hi) = buf.strict_range_indices(t_start, t_end);
    let n = hi.saturating_sub(lo);
    if n == 0 || max_points == 0 {
        return Vec::new();
    }
    // Keep the zero-copy fast path for normal data, but never propagate NaN or
    // infinity into geometry comparisons (all comparisons with NaN are false
    // and would select an arbitrary/default vertex).
    let mut all_finite = true;
    for i in lo..hi {
        let (t, y) = buf.get_unchecked_logical(i);
        if !t.is_finite() || !y.is_finite() {
            all_finite = false;
            break;
        }
    }
    if !all_finite {
        let mut ts = Vec::with_capacity(n);
        let mut ys = Vec::with_capacity(n);
        for i in lo..hi {
            let (t, y) = buf.get_unchecked_logical(i);
            if t.is_finite() && y.is_finite() {
                ts.push(t);
                ys.push(y);
            }
        }
        return lttb_downsample_slices(&ts, &ys, max_points);
    }
    if max_points < 3 {
        if max_points == 1 || n == 1 {
            let last = buf.get_unchecked_logical(hi - 1);
            return vec![[last.0, last.1]];
        }
        let first = buf.get_unchecked_logical(lo);
        let last = buf.get_unchecked_logical(hi - 1);
        return vec![[first.0, first.1], [last.0, last.1]];
    }
    let threshold = max_points;
    if n <= threshold {
        let mut out = Vec::with_capacity(n);
        for i in lo..hi {
            let (t, y) = buf.get_unchecked_logical(i);
            out.push([t, y]);
        }
        return out;
    }

    let mut out = Vec::with_capacity(threshold);
    let (first_t, first_y) = buf.get_unchecked_logical(lo);
    out.push([first_t, first_y]);

    let bucket_size = (n - 2) as f64 / (threshold - 2) as f64;
    let mut prev_t = first_t;
    let mut prev_y = first_y;

    for bucket_idx in 0..(threshold - 2) {
        // Compute average point C of the NEXT bucket
        let next_start = (((bucket_idx + 1) as f64) * bucket_size).floor() as usize + 1;
        let next_end = ((((bucket_idx + 2) as f64) * bucket_size).floor() as usize + 1).min(n - 1);
        let next_stop = next_end.max(next_start + 1).min(n);

        let avg_t = scaled_range_mean(next_start, next_stop, |rel| {
            buf.get_unchecked_logical(lo + rel).0
        });
        let avg_y = scaled_range_mean(next_start, next_stop, |rel| {
            buf.get_unchecked_logical(lo + rel).1
        });

        // Find point B in the CURRENT bucket maximizing triangle area with A (prev) and C (next avg)
        let cur_start = ((bucket_idx as f64) * bucket_size).floor() as usize + 1;
        let cur_end = next_start.min(n - 1).max(cur_start + 1);

        let mut best_area = -1.0_f64;
        let mut best_pt = buf.get_unchecked_logical(lo + cur_start);
        let mut t_scale = prev_t.abs().max(avg_t.abs());
        let mut y_scale = prev_y.abs().max(avg_y.abs());
        for rel in cur_start..cur_end {
            let (t_b, y_b) = buf.get_unchecked_logical(lo + rel);
            t_scale = t_scale.max(t_b.abs());
            y_scale = y_scale.max(y_b.abs());
        }

        for rel in cur_start..cur_end {
            let (t_b, y_b) = buf.get_unchecked_logical(lo + rel);
            // 2 * Area = |(t_A - t_C)(y_B - y_A) - (t_A - t_B)(y_C - y_A)|
            let area2 = normalized_triangle_area2(
                [prev_t, prev_y],
                [t_b, y_b],
                [avg_t, avg_y],
                t_scale,
                y_scale,
            );
            if area2 > best_area {
                best_area = area2;
                best_pt = (t_b, y_b);
            }
        }

        out.push([best_pt.0, best_pt.1]);
        prev_t = best_pt.0;
        prev_y = best_pt.1;
    }

    let (last_t, last_y) = buf.get_unchecked_logical(hi - 1);
    out.push([last_t, last_y]);
    out
}

/// LTTB downsampling on plain slices `(ts, ys)`.
///
/// Input timestamps should be finite and nondecreasing, and values finite.
/// Non-finite points are dropped before downsampling; if timestamps are out of
/// order, the valid points are stable-sorted by timestamp first so the result
/// is always suitable for a time-ordered plot. The output contains only
/// original, finite samples (never interpolated points).
pub fn lttb_downsample_slices(ts: &[f64], ys: &[f64], max_points: usize) -> Vec<[f64; 2]> {
    let n = ts.len().min(ys.len());
    if n == 0 || max_points == 0 {
        return Vec::new();
    }
    let all_finite = ts[..n].iter().chain(ys[..n].iter()).all(|v| v.is_finite());
    let ordered = ts[..n].windows(2).all(|w| w[0] <= w[1]);
    if !all_finite || !ordered {
        let mut points: Vec<[f64; 2]> = (0..n)
            .filter(|&i| ts[i].is_finite() && ys[i].is_finite())
            .map(|i| [ts[i], ys[i]])
            .collect();
        if !ordered {
            points.sort_by(|a, b| a[0].total_cmp(&b[0]));
        }
        let clean_ts: Vec<f64> = points.iter().map(|p| p[0]).collect();
        let clean_ys: Vec<f64> = points.iter().map(|p| p[1]).collect();
        return lttb_downsample_slices(&clean_ts, &clean_ys, max_points);
    }
    if max_points < 3 {
        return if max_points == 1 || n == 1 {
            vec![[ts[n - 1], ys[n - 1]]]
        } else {
            vec![[ts[0], ys[0]], [ts[n - 1], ys[n - 1]]]
        };
    }
    let threshold = max_points;
    if n <= threshold {
        return (0..n).map(|i| [ts[i], ys[i]]).collect();
    }

    let mut out = Vec::with_capacity(threshold);
    out.push([ts[0], ys[0]]);

    let bucket_size = (n - 2) as f64 / (threshold - 2) as f64;
    let mut prev_t = ts[0];
    let mut prev_y = ys[0];

    for bucket_idx in 0..(threshold - 2) {
        let next_start = (((bucket_idx + 1) as f64) * bucket_size).floor() as usize + 1;
        let next_end = ((((bucket_idx + 2) as f64) * bucket_size).floor() as usize + 1).min(n - 1);
        let next_stop = next_end.max(next_start + 1).min(n);
        let avg_t = scaled_range_mean(next_start, next_stop, |i| ts[i]);
        let avg_y = scaled_range_mean(next_start, next_stop, |i| ys[i]);

        let cur_start = ((bucket_idx as f64) * bucket_size).floor() as usize + 1;
        let cur_end = next_start.min(n - 1).max(cur_start + 1);

        let mut best_area = -1.0_f64;
        let mut best_t = ts[cur_start];
        let mut best_y = ys[cur_start];
        let mut t_scale = prev_t.abs().max(avg_t.abs());
        let mut y_scale = prev_y.abs().max(avg_y.abs());
        for i in cur_start..cur_end {
            t_scale = t_scale.max(ts[i].abs());
            y_scale = y_scale.max(ys[i].abs());
        }
        for i in cur_start..cur_end {
            let area2 = normalized_triangle_area2(
                [prev_t, prev_y],
                [ts[i], ys[i]],
                [avg_t, avg_y],
                t_scale,
                y_scale,
            );
            if area2 > best_area {
                best_area = area2;
                best_t = ts[i];
                best_y = ys[i];
            }
        }
        out.push([best_t, best_y]);
        prev_t = best_t;
        prev_y = best_y;
    }

    out.push([ts[n - 1], ys[n - 1]]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lttb_preserves_single_sample_glitch_spike_in_100k_points() {
        let mut rb = ChannelBuffer::with_capacity(1 << 17);
        let spike_idx = 54_321usize;
        for i in 0..100_000usize {
            let t = i as f64 * 0.0001;
            let y = if i == spike_idx {
                12.75 // narrow 1-sample glitch spike!
            } else {
                (t * 20.0).sin()
            };
            rb.push(t, y);
        }

        let down = lttb_downsample_buffer(&rb, 0.0, 10.0, 2400);
        assert_eq!(down.len(), 2400);
        let max_y = down.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (max_y - 12.75).abs() < 1e-9,
            "LTTB must preserve single-sample glitch spike, got max={max_y}"
        );
    }

    #[test]
    fn lttb_never_exceeds_small_max_points() {
        let ts: Vec<f64> = (0..100).map(|i| i as f64 * 0.01).collect();
        let ys: Vec<f64> = ts.iter().map(|t| t.sin()).collect();
        assert!(lttb_downsample_slices(&ts, &ys, 0).is_empty());
        for max_points in 1..=8 {
            let out = lttb_downsample_slices(&ts, &ys, max_points);
            assert!(
                out.len() <= max_points,
                "max_points={max_points}, got {}",
                out.len()
            );
            assert!(!out.is_empty());
        }
        let two = lttb_downsample_slices(&ts, &ys, 2);
        assert_eq!(two.len(), 2);
        assert_eq!(two[0], [ts[0], ys[0]]);
        assert_eq!(two[1], [ts[99], ys[99]]);
    }

    #[test]
    fn lttb_downsample_buffer_respects_strict_viewport_bounds() {
        let mut rb = ChannelBuffer::with_capacity(128);
        for i in 0..100 {
            rb.push(i as f64, (i as f64 * 0.3).sin());
        }
        // Empty viewport between two samples must return empty, not neighbors.
        assert!(lttb_downsample_buffer(&rb, 10.2, 10.8, 10).is_empty());
        assert!(lttb_downsample_buffer(&rb, 10.8, 10.2, 10).is_empty());
        assert!(lttb_downsample_buffer(&rb, f64::NAN, 10.0, 10).is_empty());
        assert!(lttb_downsample_buffer(&rb, 0.0, f64::INFINITY, 10).is_empty());

        // max_points=1 must return a single point strictly inside the viewport
        // (the old expanded range returned the out-of-viewport right neighbor).
        for (t0, t1, expected) in [
            (20.0, 30.0, 30.0),
            (10.2, 25.7, 25.0),
            (10.2, 10.8, -1.0),
            (42.0, 42.0, 42.0),
            (20.5, 20.9, -1.0),
        ] {
            let out = lttb_downsample_buffer(&rb, t0, t1, 1);
            if expected < 0.0 {
                assert!(
                    out.is_empty(),
                    "empty viewport [{t0},{t1}] returned {out:?}"
                );
            } else {
                assert_eq!(out.len(), 1);
                assert_eq!(out[0][0], expected);
                assert!(out[0][0] >= t0 && out[0][0] <= t1);
            }
        }
        // Both small max_points and full LTTB bucketing stay inside the viewport.
        for max_points in 1..=12 {
            let out = lttb_downsample_buffer(&rb, 20.0, 30.0, max_points);
            assert!(!out.is_empty());
            assert!(out.len() <= max_points);
            assert!(
                out.iter().all(|p| p[0] >= 20.0 && p[0] <= 30.0),
                "max_points={max_points} leaked out-of-viewport points: {out:?}"
            );
            if max_points >= 2 {
                assert_eq!(out.first().unwrap()[0], 20.0);
                assert_eq!(out.last().unwrap()[0], 30.0);
            }
        }
        // Exact boundary viewport with only a single matching sample.
        let single = lttb_downsample_buffer(&rb, 42.0, 42.0, 0);
        assert!(single.is_empty());
        let single = lttb_downsample_buffer(&rb, 42.0, 42.0, 1);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0][0], 42.0);
    }

    #[test]
    fn lttb_slices_drop_non_finite_points_and_order_timestamps() {
        let ts = [2.0, 0.0, f64::NAN, 1.0, 3.0, 4.0];
        let ys = [20.0, 0.0, 999.0, 10.0, f64::INFINITY, 40.0];
        for max_points in [1usize, 2, 3, 10] {
            let out = lttb_downsample_slices(&ts, &ys, max_points);
            assert!(!out.is_empty());
            assert!(out.len() <= max_points);
            assert!(out.iter().all(|p| p[0].is_finite() && p[1].is_finite()));
            assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
            let originals = [(0.0, 0.0), (1.0, 10.0), (2.0, 20.0), (4.0, 40.0)];
            assert!(out.iter().all(|p| originals.contains(&(p[0], p[1]))));
        }
        assert_eq!(lttb_downsample_slices(&[f64::NAN], &[1.0], 4).len(), 0);
        let clean = lttb_downsample_slices(&ts, &ys, 10);
        assert_eq!(
            clean,
            vec![[0.0, 0.0], [1.0, 10.0], [2.0, 20.0], [4.0, 40.0]]
        );
    }

    #[test]
    fn lttb_buffer_never_returns_non_finite_values() {
        let mut rb = ChannelBuffer::with_capacity(16);
        for (t, y) in [
            (0.0, 1.0),
            (1.0, f64::NAN),
            (2.0, 3.0),
            (3.0, f64::INFINITY),
            (4.0, 5.0),
        ] {
            rb.push(t, y);
        }
        for max_points in [1usize, 2, 3, 5, 10] {
            let out = lttb_downsample_buffer(&rb, 0.0, 4.0, max_points);
            assert!(!out.is_empty());
            assert!(out.len() <= max_points);
            assert!(out.iter().all(|p| p[0].is_finite() && p[1].is_finite()));
        }
        let all = lttb_downsample_buffer(&rb, 0.0, 4.0, 10);
        assert_eq!(all, vec![[0.0, 1.0], [2.0, 3.0], [4.0, 5.0]]);
    }

    #[test]
    fn lttb_extreme_finite_areas_do_not_overflow_or_pick_by_nan() {
        // Regression for raw area arithmetic:
        //   (t_A - t_C)*(y_B - y_A) - (t_A - t_B)*(y_C - y_A)
        // previously produced +inf for the +1e308 candidate, so the larger
        // -1.7e308 candidate also evaluated to inf and failed `area2 > best`
        // (inf > inf is false), silently selecting the wrong vertex.
        let ts = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0];
        let ys = [0.0, 1.0e308, -1.7e308, 1.0e308, 0.0, 0.0];
        for max_points in 1..=5 {
            let out = lttb_downsample_slices(&ts, &ys, max_points);
            assert!(out.len() <= max_points);
            assert!(out.iter().all(|p| p[0].is_finite() && p[1].is_finite()));
            let mut rb = ChannelBuffer::with_capacity(16);
            for (&t, &y) in ts.iter().zip(&ys) {
                rb.push(t, y);
            }
            let from_buffer = lttb_downsample_buffer(&rb, 0.0, 5.0, max_points);
            assert_eq!(
                out, from_buffer,
                "slice and buffer LTTB diverged at extreme finite values"
            );
        }
        let reduced = lttb_downsample_slices(&ts, &ys, 3);
        assert_eq!(
            reduced,
            vec![[0.0, 0.0], [2.0, -1.7e308], [5.0, 0.0]],
            "largest-area vertex was not selected"
        );

        // The next-bucket average itself used to overflow when summing many
        // same-sign f64-scale values. Selection must still be finite and
        // deterministic, and pick the interior point farthest from the chord.
        let massive = [1.0e308, 1.0e308, -1.7e308, 1.0e308, 1.0e308, 1.0e308];
        let reduced = lttb_downsample_slices(&ts, &massive, 3);
        assert_eq!(
            reduced,
            vec![[0.0, 1.0e308], [2.0, -1.7e308], [5.0, 1.0e308]]
        );
        let mut rb = ChannelBuffer::with_capacity(16);
        for (&t, &y) in ts.iter().zip(&massive) {
            rb.push(t, y);
        }
        assert_eq!(lttb_downsample_buffer(&rb, 0.0, 5.0, 3), reduced);

        // Wider sweep with alternating ±f64::MAX values: every output must be
        // an original finite vertex, with no NaN, infinities, or panics.
        let mut rb = ChannelBuffer::with_capacity(1024);
        for i in 0..256usize {
            let y = match i % 5 {
                0 => f64::MAX,
                1 => -f64::MAX,
                2 => f64::MAX / 2.0,
                3 => 0.0,
                _ => -f64::MAX / 3.0,
            };
            rb.push(i as f64 * 0.1, y);
        }
        for max_points in [0usize, 1, 2, 3, 5, 17, 64, 200, 300] {
            let out = lttb_downsample_buffer(&rb, 0.0, 25.5, max_points);
            assert!(out.len() <= max_points);
            assert!(out.iter().all(|p| p[0].is_finite() && p[1].is_finite()));
        }
    }
}
