use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::path::Path;

use swdscope_core::{Result, SampleBatch, ScalarValue, VariableId};

/// Default per-channel SoA ring buffer capacity (2^17 = 131,072 samples ≈ 2 MB/channel).
pub const DEFAULT_CHANNEL_CAPACITY: usize = 1 << 17;

/// Per-channel ring buffer capacity for dynamically discovered text/binary channels.
pub const DYNAMIC_CHANNEL_CAPACITY: usize = 1 << 16;

/// Maximum standard per-channel capacity matching design manual (2^21 = 2,097,152 samples = 32 MB/channel).
pub const MAX_CHANNEL_CAPACITY: usize = 1 << 21;

/// Columnar Structure-of-Arrays (SoA) fixed-capacity ring buffer with zero dynamic allocation on push.
pub struct ChannelBuffer {
    timestamps: Box<[f64]>,
    values: Box<[f64]>,
    capacity: usize,
    mask: usize,
    write_pos: usize,
    len: usize,
    /// Constant offset added to incoming timestamps after a backwards jump/device reset,
    /// preserving the true relative spacing of all subsequent samples.
    time_bias: f64,
}

impl ChannelBuffer {
    /// Creates a new SoA ring buffer. `capacity` is rounded up to the next power of two (min 64).
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(64).next_power_of_two();
        Self {
            timestamps: vec![0.0; cap].into_boxed_slice(),
            values: vec![0.0; cap].into_boxed_slice(),
            capacity: cap,
            mask: cap - 1,
            write_pos: 0,
            len: 0,
            time_bias: 0.0,
        }
    }

    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CHANNEL_CAPACITY)
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        self.write_pos = 0;
        self.len = 0;
        self.time_bias = 0.0;
    }

    /// O(1) allocation-free sample append.
    #[inline]
    pub fn push(&mut self, timestamp_s: f64, value: f64) {
        // Binary search, LTTB buckets, interpolation and FFT all require a non-decreasing
        // time axis. A backwards jump (device timer reset / host clock step) is rebased by
        // a constant per-channel bias so subsequent real-time spacing is preserved; only
        // exact duplicates receive a tiny epsilon bump.
        let last = self.latest().map(|(t, _)| t);
        let mut mapped = if timestamp_s.is_finite() {
            timestamp_s + self.time_bias
        } else {
            f64::NAN
        };
        if !mapped.is_finite() {
            mapped = last.map(|t| t + 1e-6).unwrap_or(0.0);
        } else if let Some(last_t) = last
            && mapped <= last_t
        {
            let shift = last_t + 1e-6 - mapped;
            self.time_bias += shift;
            mapped += shift;
        }
        let idx = self.write_pos & self.mask;
        self.timestamps[idx] = mapped;
        self.values[idx] = value;
        self.write_pos = self.write_pos.wrapping_add(1);
        if self.len < self.capacity {
            self.len += 1;
        }
    }

    #[inline]
    fn physical_index(&self, logical_idx: usize) -> usize {
        let start = self.write_pos.wrapping_sub(self.len);
        start.wrapping_add(logical_idx) & self.mask
    }

    #[inline]
    pub fn get(&self, logical_idx: usize) -> Option<(f64, f64)> {
        if logical_idx >= self.len {
            return None;
        }
        let p = self.physical_index(logical_idx);
        Some((self.timestamps[p], self.values[p]))
    }

    #[inline]
    pub fn get_unchecked_logical(&self, logical_idx: usize) -> (f64, f64) {
        let p = self.physical_index(logical_idx);
        (self.timestamps[p], self.values[p])
    }

    pub fn latest(&self) -> Option<(f64, f64)> {
        if self.len == 0 {
            None
        } else {
            self.get(self.len - 1)
        }
    }

    pub fn time_bounds(&self) -> Option<(f64, f64)> {
        if self.len == 0 {
            return None;
        }
        let (t0, _) = self.get_unchecked_logical(0);
        let (t1, _) = self.get_unchecked_logical(self.len - 1);
        Some((t0, t1))
    }

    /// O(log N) binary search returning logical index range `[start..end)` covering `[t_start, t_end]`.
    pub fn range_indices(&self, t_start: f64, t_end: f64) -> (usize, usize) {
        if self.len == 0 || t_end < t_start {
            return (0, 0);
        }
        // Lower bound for t_start
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_unchecked_logical(mid).0 < t_start {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // Include 1 sample just before viewport start for clean edge line continuity
        let start_idx = lo.saturating_sub(1);

        // Upper bound for t_end
        let mut lo2 = start_idx;
        let mut hi2 = self.len;
        while lo2 < hi2 {
            let mid = lo2 + (hi2 - lo2) / 2;
            if self.get_unchecked_logical(mid).0 <= t_end {
                lo2 = mid + 1;
            } else {
                hi2 = mid;
            }
        }
        // Include 1 sample just past viewport end for clean edge continuity
        let end_idx = (lo2 + 1).min(self.len);
        (start_idx, end_idx)
    }

    /// Extracts `(timestamps, values)` inside `[t_start, t_end]`.
    pub fn extract_window(&self, t_start: f64, t_end: f64) -> (Vec<f64>, Vec<f64>) {
        let (lo, hi) = self.range_indices(t_start, t_end);
        let count = hi.saturating_sub(lo);
        let mut ts = Vec::with_capacity(count);
        let mut ys = Vec::with_capacity(count);
        for i in lo..hi {
            let (t, y) = self.get_unchecked_logical(i);
            ts.push(t);
            ys.push(y);
        }
        (ts, ys)
    }

    /// Extracts the most recent `max_samples` points.
    pub fn extract_recent(&self, max_samples: usize) -> (Vec<f64>, Vec<f64>) {
        let count = self.len.min(max_samples);
        let start = self.len - count;
        let mut ts = Vec::with_capacity(count);
        let mut ys = Vec::with_capacity(count);
        for i in start..self.len {
            let (t, y) = self.get_unchecked_logical(i);
            ts.push(t);
            ys.push(y);
        }
        (ts, ys)
    }

    /// Linearly interpolates or returns nearest value at `target_t` (for dual-cursor readout).
    pub fn sample_at_time(&self, target_t: f64) -> Option<f64> {
        if self.len == 0 {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = self.len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_unchecked_logical(mid).0 < target_t {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return Some(self.get_unchecked_logical(0).1);
        }
        if lo >= self.len {
            return Some(self.get_unchecked_logical(self.len - 1).1);
        }
        let (t0, y0) = self.get_unchecked_logical(lo - 1);
        let (t1, y1) = self.get_unchecked_logical(lo);
        let dt = t1 - t0;
        if dt.abs() < 1e-12 {
            Some(y1)
        } else {
            let alpha = ((target_t - t0) / dt).clamp(0.0, 1.0);
            Some(y0 + alpha * (y1 - y0))
        }
    }
}

impl Default for ChannelBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Multi-channel columnar time-series store holding per-channel `ChannelBuffer`s and latest raw values.
pub struct TimeSeriesStore {
    channel_capacity: usize,
    buffers: HashMap<VariableId, ChannelBuffer>,
    latest_raw: HashMap<VariableId, ScalarValue>,
    latest_time_s: f64,
}

impl TimeSeriesStore {
    pub fn with_channel_capacity(channel_capacity: usize) -> Self {
        Self {
            channel_capacity,
            buffers: HashMap::new(),
            latest_raw: HashMap::new(),
            latest_time_s: 0.0,
        }
    }

    pub fn new() -> Self {
        Self::with_channel_capacity(DEFAULT_CHANNEL_CAPACITY)
    }

    pub fn ingest_batch(&mut self, batch: &SampleBatch) {
        let mut actual_latest = batch.timestamp_s;
        for pt in &batch.samples {
            let cap = self.channel_capacity;
            let buf = self
                .buffers
                .entry(pt.var_id)
                .or_insert_with(|| ChannelBuffer::with_capacity(cap));
            buf.push(batch.timestamp_s, pt.value);
            actual_latest =
                actual_latest.max(buf.latest().map(|(t, _)| t).unwrap_or(batch.timestamp_s));
            self.latest_raw.insert(pt.var_id, pt.raw);
        }
        self.latest_time_s = self.latest_time_s.max(actual_latest);
    }

    pub fn push_scalar(&mut self, id: VariableId, timestamp_s: f64, value: f64) {
        let _ = self.push_scalar_with_capacity(id, timestamp_s, value, self.channel_capacity);
    }

    pub fn push_scalar_with_capacity(
        &mut self,
        id: VariableId,
        timestamp_s: f64,
        value: f64,
        capacity: usize,
    ) -> f64 {
        let cap = capacity.max(64);
        let buf = self
            .buffers
            .entry(id)
            .or_insert_with(|| ChannelBuffer::with_capacity(cap));
        buf.push(timestamp_s, value);
        let actual_t = buf.latest().map(|(t, _)| t).unwrap_or(timestamp_s);
        self.latest_time_s = self.latest_time_s.max(actual_t);
        self.latest_raw.insert(id, ScalarValue::Float(value));
        actual_t
    }

    pub fn channel(&self, id: VariableId) -> Option<&ChannelBuffer> {
        self.buffers.get(&id)
    }

    pub fn latest_raw(&self, id: VariableId) -> Option<ScalarValue> {
        self.latest_raw.get(&id).copied()
    }

    pub fn remove_channel(&mut self, id: VariableId) {
        self.buffers.remove(&id);
        self.latest_raw.remove(&id);
    }

    pub fn latest_time_s(&self) -> f64 {
        self.latest_time_s
    }

    pub fn clear_all(&mut self) {
        for buf in self.buffers.values_mut() {
            buf.clear();
        }
        self.latest_raw.clear();
        self.latest_time_s = 0.0;
    }

    /// Exports selected channels inside `[t_start, t_end]` (or all data if `None`) to CSV using buffered I/O.
    pub fn export_csv(
        &self,
        channels: &[(VariableId, String)],
        time_range: Option<(f64, f64)>,
        path: &Path,
    ) -> Result<usize> {
        let mut file = BufWriter::with_capacity(64 * 1024, std::fs::File::create(path)?);
        write!(file, "timestamp_s")?;
        for (_, name) in channels {
            write!(file, ",{}", csv_escape_field(name))?;
        }
        writeln!(file)?;

        let Some((first_id, _)) = channels
            .iter()
            .find(|(id, _)| self.buffers.get(id).is_some_and(|b| !b.is_empty()))
        else {
            file.flush()?;
            return Ok(0);
        };
        let ref_buf = &self.buffers[first_id];
        let (lo, hi) = match time_range {
            Some((t0, t1)) => ref_buf.range_indices(t0, t1),
            None => (0, ref_buf.len()),
        };

        let mut rows = 0usize;
        for i in lo..hi {
            let (t, _) = ref_buf.get_unchecked_logical(i);
            if let Some((t0, t1)) = time_range
                && (t < t0 || t > t1)
            {
                continue;
            }
            write!(file, "{t:.9}")?;
            for (cid, _) in channels {
                if let Some(cb) = self.buffers.get(cid) {
                    if let Some(val) = cb.sample_at_time(t) {
                        write!(file, ",{val:.6}")?;
                    } else {
                        write!(file, ",")?;
                    }
                } else {
                    write!(file, ",")?;
                }
            }
            writeln!(file)?;
            rows += 1;
        }
        file.flush()?;
        Ok(rows)
    }
}

fn csv_escape_field(field: &str) -> String {
    let mut s = field.to_string();
    if ['=', '+', '-', '@', '\t', '\r']
        .iter()
        .any(|c| s.starts_with(*c))
    {
        s.insert(0, '\'');
    }
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

impl Default for TimeSeriesStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_wraps_cleanly_and_binary_searches() {
        let mut rb = ChannelBuffer::with_capacity(64);
        for i in 0..200 {
            rb.push(i as f64 * 0.01, (i as f64).sin());
        }
        assert_eq!(rb.len(), 64);
        let (t0, t1) = rb.time_bounds().unwrap();
        assert!((t0 - 1.36).abs() < 1e-9);
        assert!((t1 - 1.99).abs() < 1e-9);

        let (ts, _) = rb.extract_window(1.50, 1.60);
        assert!(ts.first().copied().unwrap() <= 1.50);
        assert!(ts.last().copied().unwrap() >= 1.60);

        let interp = rb.sample_at_time(1.505).unwrap();
        assert!(interp.is_finite());
    }

    #[test]
    fn backward_timestamp_jump_is_rebased_preserving_spacing() {
        let mut rb = ChannelBuffer::with_capacity(64);
        rb.push(100.0, 1.0);
        rb.push(100.001, 2.0);
        // Device timer reset / host clock step back by ~100 s.
        rb.push(0.0, 3.0);
        rb.push(0.001, 4.0);
        rb.push(0.002, 5.0);
        let (ts, _) = rb.extract_recent(rb.len());
        assert_eq!(ts.len(), 5);
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        for pair in ts.windows(2).skip(2) {
            assert!(
                ((pair[1] - pair[0]) - 0.001).abs() < 1e-6,
                "post-jump spacing collapsed: {ts:?}"
            );
        }
        // Exact duplicates still advance by only a tiny epsilon.
        rb.push(0.002, 6.0);
        let (ts2, _) = rb.extract_recent(rb.len());
        let last_gap = ts2[ts2.len() - 1] - ts2[ts2.len() - 2];
        assert!((last_gap - 1e-6).abs() < 1e-9, "duplicate gap={last_gap}");
    }
}
