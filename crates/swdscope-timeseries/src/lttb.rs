use crate::ring_buffer::ChannelBuffer;

/// Largest-Triangle-Three-Buckets (LTTB) dynamic viewport downsampling directly on a `ChannelBuffer`.
///
/// Guarantees:
/// - Returns at most `max_points` real sample vertices (`[timestamp_s, value]`).
/// - Preserves transient glitches, spikes, and overshoot peaks inside `[t_start, t_end]`.
/// - Zero intermediate full-copy of the entire ring buffer.
pub fn lttb_downsample_buffer(
    buf: &ChannelBuffer,
    t_start: f64,
    t_end: f64,
    max_points: usize,
) -> Vec<[f64; 2]> {
    let (lo, hi) = buf.range_indices(t_start, t_end);
    let n = hi.saturating_sub(lo);
    if n == 0 || max_points == 0 {
        return Vec::new();
    }
    if max_points < 3 {
        let first = buf.get_unchecked_logical(lo);
        let last = buf.get_unchecked_logical(hi - 1);
        return if max_points == 1 || n == 1 {
            vec![[last.0, last.1]]
        } else {
            vec![[first.0, first.1], [last.0, last.1]]
        };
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
        let next_len = next_end.saturating_sub(next_start).max(1);

        let mut avg_t = 0.0;
        let mut avg_y = 0.0;
        for rel in next_start..next_end.max(next_start + 1).min(n) {
            let (t, y) = buf.get_unchecked_logical(lo + rel);
            avg_t += t;
            avg_y += y;
        }
        avg_t /= next_len as f64;
        avg_y /= next_len as f64;

        // Find point B in the CURRENT bucket maximizing triangle area with A (prev) and C (next avg)
        let cur_start = ((bucket_idx as f64) * bucket_size).floor() as usize + 1;
        let cur_end = next_start.min(n - 1).max(cur_start + 1);

        let mut best_area = -1.0_f64;
        let mut best_pt = buf.get_unchecked_logical(lo + cur_start);

        let t_a_minus_c = prev_t - avg_t;
        let y_c_minus_a = avg_y - prev_y;

        for rel in cur_start..cur_end {
            let (t_b, y_b) = buf.get_unchecked_logical(lo + rel);
            // 2 * Area = |(t_A - t_C)(y_B - y_A) - (t_A - t_B)(y_C - y_A)|
            let area2 = (t_a_minus_c * (y_b - prev_y) - (prev_t - t_b) * y_c_minus_a).abs();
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
pub fn lttb_downsample_slices(ts: &[f64], ys: &[f64], max_points: usize) -> Vec<[f64; 2]> {
    let n = ts.len().min(ys.len());
    if n == 0 || max_points == 0 {
        return Vec::new();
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
        let next_len = next_end.saturating_sub(next_start).max(1);

        let mut avg_t = 0.0;
        let mut avg_y = 0.0;
        for i in next_start..next_end.max(next_start + 1).min(n) {
            avg_t += ts[i];
            avg_y += ys[i];
        }
        avg_t /= next_len as f64;
        avg_y /= next_len as f64;

        let cur_start = ((bucket_idx as f64) * bucket_size).floor() as usize + 1;
        let cur_end = next_start.min(n - 1).max(cur_start + 1);

        let mut best_area = -1.0_f64;
        let mut best_t = ts[cur_start];
        let mut best_y = ys[cur_start];
        let t_a_minus_c = prev_t - avg_t;
        let y_c_minus_a = avg_y - prev_y;

        for i in cur_start..cur_end {
            let area2 = (t_a_minus_c * (ys[i] - prev_y) - (prev_t - ts[i]) * y_c_minus_a).abs();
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
}
