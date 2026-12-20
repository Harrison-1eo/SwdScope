use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, VecDeque};

use swdscope_core::{SampleBatch, TriggerCondition, TriggerConfig, TriggerMode, VariableId};

/// Hard safety ceiling per channel for a window whose timestamps stop moving.
/// Normal time-based trimming keeps captures far below this (20 kHz × 60 s =
/// 1.2M points); this is the final guard against an unbounded frozen clock.
const MAX_WINDOW_POINTS_PER_CHANNEL: usize = 2_000_000;
/// Global bound across all watched/channel IDs, not just one channel.
const MAX_WINDOW_POINTS_TOTAL: usize = 4_000_000;
const MAX_WINDOW_CHANNELS: usize = 256;
/// Samples appended between synchronous global-trim checks. Bounds peak
/// transient window size to MAX_WINDOW_POINTS_TOTAL + this many points.
const APPEND_TRIM_CHUNK: usize = 16_384;

/// One channel's front timestamp in the min-heap used for global oldest eviction.
#[derive(Debug, Clone, Copy)]
struct FrontEntry {
    ts: f64,
    id: VariableId,
}

impl PartialEq for FrontEntry {
    fn eq(&self, other: &Self) -> bool {
        self.ts.total_cmp(&other.ts) == Ordering::Equal && self.id == other.id
    }
}

impl Eq for FrontEntry {}

impl PartialOrd for FrontEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FrontEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.ts
            .total_cmp(&other.ts)
            .then_with(|| self.id.cmp(&other.id))
    }
}

/// Software digital oscilloscope trigger FSM state (matches Section 4.4 state diagram).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerState {
    Armed,
    PreFilling,
    WaitingTrigger,
    AutoRoll,
    Triggered,
    PostFilling,
    Frozen,
}

impl TriggerState {
    pub fn label(self) -> &'static str {
        match self {
            TriggerState::Armed => "ARMED",
            TriggerState::PreFilling => "PRE-FILL",
            TriggerState::WaitingTrigger => "WAIT TRIG",
            TriggerState::AutoRoll => "AUTO ROLL",
            TriggerState::Triggered => "TRIGGERED",
            TriggerState::PostFilling => "POST-FILL",
            TriggerState::Frozen => "FROZEN (SINGLE)",
        }
    }
}

/// Completed aligned multi-channel capture snapshot around `t = 0.0` (the trigger instant).
#[derive(Debug, Clone)]
pub struct TriggerSnapshot {
    pub trigger_time_s: f64,
    pub capture_seq: u64,
    /// True when the safety bound had to drop oldest window samples.
    pub truncated: bool,
    /// Per-channel `[relative_time_s, value]` points where `0.0` is the trigger point.
    pub channels: HashMap<VariableId, Vec<[f64; 2]>>,
}

/// Digital oscilloscope trigger state machine supporting Auto / Normal / Single modes
/// and Rising / Falling / Either / WindowEnter / WindowExit conditions with hysteresis.
pub struct TriggerEngine {
    config: TriggerConfig,
    source_id: Option<VariableId>,
    state: TriggerState,
    // Sliding pre-trigger & active capture window buffers (in absolute time, O(1) front trim)
    window_channels: HashMap<VariableId, VecDeque<(f64, f64)>>,
    window_start_s: Option<f64>,
    window_points: usize,
    window_truncated: bool,
    /// Timestamp of the most recent accepted batch that actually contains the
    /// trigger source variable (when no source is configured, any finite batch
    /// drives the FSM and updates this clock). Auxiliary-only batches never
    /// update it: auxiliary channels may live on independently mapped clocks
    /// (or arrive with a pacing timestamp), so pre-window trimming for the
    /// shared buffer is always driven by the primary/source clock, never by an
    /// auxiliary timestamp.
    last_batch_time_s: Option<f64>,
    wait_start_s: Option<f64>,
    trigger_time_s: Option<f64>,
    prev_source_val: Option<f64>,
    armed_edge_ready: bool,
    capture_seq: u64,
    latest_snapshot: Option<TriggerSnapshot>,
}

impl TriggerEngine {
    pub fn new(config: TriggerConfig, source_id: Option<VariableId>) -> Self {
        Self {
            config,
            source_id,
            state: TriggerState::Armed,
            window_channels: HashMap::new(),
            window_start_s: None,
            window_points: 0,
            window_truncated: false,
            last_batch_time_s: None,
            wait_start_s: None,
            trigger_time_s: None,
            prev_source_val: None,
            armed_edge_ready: false,
            capture_seq: 0,
            latest_snapshot: None,
        }
    }

    pub fn state(&self) -> TriggerState {
        self.state
    }

    pub fn config(&self) -> &TriggerConfig {
        &self.config
    }

    pub fn source_id(&self) -> Option<VariableId> {
        self.source_id
    }

    /// Purges one channel from the in-progress window and frozen snapshot, e.g. when a
    /// watched variable is removed, without disturbing other channels' capture state.
    pub fn remove_channel(&mut self, id: VariableId) {
        if let Some(removed) = self.window_channels.remove(&id) {
            self.window_points = self.window_points.saturating_sub(removed.len());
        }
        if let Some(snapshot) = self.latest_snapshot.as_mut() {
            snapshot.channels.remove(&id);
        }
    }

    pub fn latest_snapshot(&self) -> Option<&TriggerSnapshot> {
        self.latest_snapshot.as_ref()
    }

    pub fn update_config(&mut self, config: TriggerConfig, source_id: Option<VariableId>) {
        self.config = config;
        self.source_id = source_id;
        self.rearm();
    }

    /// Re-arms the trigger (e.g. clicking `Run` or `Single` from `Frozen`).
    pub fn rearm(&mut self) {
        self.state = TriggerState::Armed;
        self.window_channels.clear();
        self.window_start_s = None;
        self.window_points = 0;
        self.window_truncated = false;
        self.last_batch_time_s = None;
        self.wait_start_s = None;
        self.trigger_time_s = None;
        self.prev_source_val = None;
        self.armed_edge_ready = false;
        // A re-arm starts a new acquisition; the previous frozen capture must never be
        // reported as the current snapshot while ARMED/PRE-FILL/WAIT-TRIG.
        self.latest_snapshot = None;
    }

    /// Processes an incoming `SampleBatch` through the trigger FSM.
    /// Returns `true` if a new completed trigger snapshot was latched on this batch.
    pub fn process_batch(&mut self, batch: &SampleBatch) -> bool {
        if !self.config.enabled {
            return false;
        }
        if self.state == TriggerState::Frozen {
            return false;
        }

        let t = batch.timestamp_s;
        // Reject non-finite batch timestamps at the entry point: otherwise the
        // pre-fill delta, auto timeout and history trimming comparisons are all
        // false/NaN and the FSM can remain stuck in PRE-FILL or corrupt windows.
        if !t.is_finite() {
            return false;
        }
        // Reject non-finite / nonsensical trigger parameters deterministically
        // instead of silently never firing or corrupting threshold arithmetic.
        if !self.config.level.is_finite()
            || !self.config.hysteresis.is_finite()
            || !self.config.window_band.is_finite()
            || !self.config.window_seconds.is_finite()
            || self.config.window_seconds <= 0.0
            || !self.config.pre_trigger_ratio.is_finite()
        {
            return false;
        }
        // With a configured trigger source, a batch that does not contain that
        // source is auxiliary-only: safely ingest its finite aux samples through
        // the aux path and stop. It must not drive the primary FSM (pre-fill,
        // wait/auto timeout, post-fill completion, snapshot publication or
        // freeze), and it must not move the primary trim clock (`window_start_s`,
        // `wait_start_s`, `last_batch_time_s`) even at a far-future timestamp.
        if let Some(source) = self.source_id
            && !batch.samples.iter().any(|pt| pt.var_id == source)
        {
            for pt in &batch.samples {
                self.ingest_aux_sample(pt.var_id, t, pt.value);
            }
            return false;
        }
        // Non-monotonic primary batches would otherwise be appended as if they
        // occurred later than the window end. Apply this only after the
        // auxiliary-only branch: auxiliary channels may have independent clocks.
        if self.last_batch_time_s.is_some_and(|last| t < last) {
            return false;
        }
        // Only a trigger-source batch (or any batch when no source is
        // configured) advances the primary trim clock.
        self.last_batch_time_s = Some(t);
        let pre_duration =
            self.config.window_seconds.max(1e-3) * self.config.pre_trigger_ratio.clamp(0.05, 0.90);
        let post_duration = self.config.window_seconds.max(1e-3) - pre_duration;

        // Append all samples in this batch to the working capture buffer,
        // trimming synchronously in bounded chunks so a huge batch can never
        // balloon to GiB before the global limit is enforced.
        let mut processed = 0usize;
        while processed < batch.samples.len() {
            let end = (processed + APPEND_TRIM_CHUNK).min(batch.samples.len());
            for pt in &batch.samples[processed..end] {
                // Non-finite signal values carry no drawable information and
                // must never reach a frozen snapshot where they could poison
                // plotting/statistics. The FSM below already ignores NaN/inf
                // source values without updating prev/arm state.
                if !pt.value.is_finite() {
                    continue;
                }
                if !self.window_channels.contains_key(&pt.var_id) {
                    if self.window_channels.len() >= MAX_WINDOW_CHANNELS {
                        // Empty channels from earlier eviction must not keep
                        // occupying channel slots while live channels are rejected.
                        self.window_channels.retain(|_, points| !points.is_empty());
                    }
                    if self.window_channels.len() >= MAX_WINDOW_CHANNELS {
                        self.window_truncated = true;
                        continue;
                    }
                }
                let points = self.window_channels.entry(pt.var_id).or_default();
                points.push_back((t, pt.value));
                self.window_points += 1;
                if points.len() > MAX_WINDOW_POINTS_PER_CHANNEL {
                    points.pop_front();
                    self.window_points -= 1;
                    self.window_truncated = true;
                }
            }
            processed = end;
            self.trim_window_to_total_limit();
        }

        if self.state == TriggerState::Armed {
            self.window_start_s = Some(t);
            self.state = TriggerState::PreFilling;
        }

        // Trim pre-trigger history in O(1) amortized via VecDeque::pop_front
        if matches!(
            self.state,
            TriggerState::PreFilling | TriggerState::WaitingTrigger | TriggerState::AutoRoll
        ) {
            let keep_from = t - pre_duration * 1.1;
            self.trim_pre_window_and_reclaim(keep_from);
        }

        // Evaluate trigger source samples in their original order. A batch can
        // contain several samples of the source channel (e.g. [1.0, 5.0]);
        // checking only the first would miss an intra-batch threshold crossing.
        let source_id = self.source_id;
        match self.state {
            TriggerState::PreFilling => {
                let prefill_done = self
                    .window_start_s
                    .is_some_and(|ws| (t - ws) >= pre_duration);
                if prefill_done {
                    self.state = TriggerState::WaitingTrigger;
                    self.wait_start_s = Some(t);
                    // Evaluate the trigger condition on the transition batch too; otherwise
                    // a threshold crossing on these samples would only update `prev`
                    // and be lost forever in Normal/Single mode.
                    for pt in batch
                        .samples
                        .iter()
                        .filter(|p| Some(p.var_id) == source_id && p.value.is_finite())
                    {
                        let v = pt.value;
                        if self.check_trigger_condition(v) {
                            self.trigger_time_s = Some(t);
                            self.state = TriggerState::PostFilling;
                            self.prev_source_val = Some(v);
                            break;
                        }
                        self.update_hysteresis_state(v);
                        self.prev_source_val = Some(v);
                    }
                } else {
                    for pt in batch
                        .samples
                        .iter()
                        .filter(|p| Some(p.var_id) == source_id && p.value.is_finite())
                    {
                        self.update_hysteresis_state(pt.value);
                        self.prev_source_val = Some(pt.value);
                    }
                }
                false
            }
            TriggerState::WaitingTrigger | TriggerState::AutoRoll => {
                for pt in batch
                    .samples
                    .iter()
                    .filter(|p| Some(p.var_id) == source_id && p.value.is_finite())
                {
                    let v = pt.value;
                    if self.check_trigger_condition(v) {
                        self.trigger_time_s = Some(t);
                        self.state = TriggerState::PostFilling;
                        self.prev_source_val = Some(v);
                        return false;
                    }
                    self.update_hysteresis_state(v);
                    self.prev_source_val = Some(v);
                }

                // Auto mode timeout -> AutoRoll
                if self.config.mode == TriggerMode::Auto
                    && let Some(ws) = self.wait_start_s
                {
                    let timeout_s = self.config.auto_timeout_ms as f64 * 0.001;
                    if (t - ws) >= timeout_s {
                        self.state = TriggerState::AutoRoll;
                    }
                }
                false
            }
            TriggerState::Triggered | TriggerState::PostFilling => {
                if let Some(trig_t) = self.trigger_time_s
                    && (t - trig_t) >= post_duration
                {
                    self.publish_snapshot(trig_t, pre_duration, post_duration);
                    match self.config.mode {
                        TriggerMode::Single => {
                            self.state = TriggerState::Frozen;
                        }
                        TriggerMode::Auto | TriggerMode::Normal => {
                            // Preserve the completion batch as the first history
                            // of the next cycle. Clearing it here would make the
                            // new prefill start at `t` without the sample at `t`,
                            // shortening the next pre-trigger window by one
                            // interval (or more for sparse batches).
                            for points in self.window_channels.values_mut() {
                                points.retain(|&(ts, _)| ts >= t);
                            }
                            self.window_channels.retain(|_, points| !points.is_empty());
                            self.window_points = self
                                .window_channels
                                .values()
                                .map(VecDeque::len)
                                .sum::<usize>();
                            self.window_truncated = false;
                            self.wait_start_s = None;
                            self.trigger_time_s = None;
                            // Rebuild edge state from retained source samples of
                            // this batch instead of carrying stale pre-capture
                            // state from the completed snapshot.
                            self.armed_edge_ready = false;
                            self.prev_source_val = None;
                            for pt in batch
                                .samples
                                .iter()
                                .filter(|p| Some(p.var_id) == source_id && p.value.is_finite())
                            {
                                self.update_hysteresis_state(pt.value);
                                self.prev_source_val = Some(pt.value);
                            }
                            if self.window_points > 0 {
                                self.window_start_s = Some(t);
                                self.state = TriggerState::PreFilling;
                            } else {
                                // Empty/all-skipped completion batch: wait for
                                // the next actual sample to define the new
                                // prefill start rather than counting from an
                                // empty timestamp.
                                self.window_start_s = None;
                                self.state = TriggerState::Armed;
                            }
                        }
                    }
                    return true;
                }
                false
            }
            TriggerState::Armed | TriggerState::Frozen => false,
        }
    }

    /// Adds an auxiliary (non-trigger-source) sample to the currently collecting
    /// capture window without evaluating trigger conditions, changing FSM state,
    /// or advancing auto-roll timing.
    ///
    /// Returns `true` when the sample was retained. Idle (`Armed`) and `Frozen`
    /// states ignore auxiliary input so a stream of dynamic channels cannot grow
    /// memory before a capture starts or after a snapshot has frozen.
    pub fn ingest_aux_sample(&mut self, var_id: VariableId, timestamp_s: f64, value: f64) -> bool {
        if !self.config.enabled
            || self.state == TriggerState::Frozen
            || self.state == TriggerState::Armed
            || !timestamp_s.is_finite()
            || !value.is_finite()
        {
            return false;
        }
        if !self.window_channels.contains_key(&var_id) {
            if self.window_channels.len() >= MAX_WINDOW_CHANNELS {
                self.window_channels.retain(|_, points| !points.is_empty());
            }
            if self.window_channels.len() >= MAX_WINDOW_CHANNELS {
                self.window_truncated = true;
                return false;
            }
        }

        let points = self.window_channels.entry(var_id).or_default();
        // Keep each auxiliary channel ordered even if its samples arrive slightly
        // out of order relative to the trigger-source batch clock.
        if let Some(&(last_t, _)) = points.back() {
            if timestamp_s < last_t {
                return false;
            }
            if timestamp_s == last_t {
                // Duplicate dynamic sample at the same instant: keep one value
                // rather than duplicating the timestamp inside a snapshot.
                return false;
            }
        }
        points.push_back((timestamp_s, value));
        self.window_points += 1;
        if points.len() > MAX_WINDOW_POINTS_PER_CHANNEL {
            points.pop_front();
            self.window_points -= 1;
            self.window_truncated = true;
        }

        if matches!(
            self.state,
            TriggerState::PreFilling | TriggerState::WaitingTrigger | TriggerState::AutoRoll
        ) && let Some(primary_t) = self.last_batch_time_s
        {
            let pre_duration = self.config.window_seconds.max(1e-3)
                * self.config.pre_trigger_ratio.clamp(0.05, 0.90);
            let keep_from = primary_t - pre_duration * 1.1;
            self.trim_pre_window_and_reclaim(keep_from);
        }
        self.trim_window_to_total_limit();
        true
    }

    /// Updates the hysteresis arm state from a source sample. Besides arming
    /// on the arming side, a crossing that occurs while the FSM is not yet
    /// allowed to trigger (e.g. during PreFilling) consumes the old arm so it
    /// cannot be reused to bypass hysteresis on a later shallow dip.
    fn update_hysteresis_state(&mut self, val: f64) {
        let lvl = self.config.level;
        let hyst = self.config.hysteresis.abs();
        let band = self.config.window_band.abs();
        match self.config.condition {
            TriggerCondition::Rising => {
                if val <= lvl - hyst {
                    self.armed_edge_ready = true;
                } else if val >= lvl {
                    self.armed_edge_ready = false;
                }
            }
            TriggerCondition::Falling => {
                if val >= lvl + hyst {
                    self.armed_edge_ready = true;
                } else if val <= lvl {
                    self.armed_edge_ready = false;
                }
            }
            TriggerCondition::Either => {
                let crossed = self.prev_source_val.is_some_and(|prev| {
                    (prev < lvl && val >= lvl)
                        || (prev > lvl && val <= lvl)
                        || (hyst == 0.0 && prev == lvl && val != lvl)
                });
                if crossed {
                    // A crossing while armed consumes the arm (check_trigger
                    // runs before this update). If the crossing happened while
                    // not armed (prefill / just after a trigger), an excursion
                    // outside the band rearms for the next opposite crossing;
                    // unconditionally disarming here made Either permanently
                    // dead on alternating full-swing square waves.
                    if self.armed_edge_ready {
                        self.armed_edge_ready = false;
                    } else if (val - lvl).abs() >= hyst {
                        self.armed_edge_ready = true;
                    }
                } else if (val - lvl).abs() >= hyst {
                    // Arm only after moving outside the hysteresis band on
                    // either side; entering the band on the same side keeps
                    // an existing arm so the following true crossing fires.
                    self.armed_edge_ready = true;
                }
            }
            TriggerCondition::WindowEnter => {
                let dist = (val - lvl).abs();
                if dist <= band {
                    // The missed entry is consumed while not yet triggerable.
                    self.armed_edge_ready = false;
                } else if dist > band + hyst {
                    self.armed_edge_ready = true;
                }
            }
            TriggerCondition::WindowExit => {
                // If hysteresis is configured >= window_band, fall back to half the band so
                // the state machine can still arm instead of staying dead forever.
                let arm_band = (band - hyst).max(0.0);
                let arm_band = if arm_band == 0.0 && band > 0.0 {
                    band * 0.5
                } else {
                    arm_band
                };
                let dist = (val - lvl).abs();
                if dist <= arm_band {
                    self.armed_edge_ready = true;
                } else if dist > band {
                    // The missed exit is consumed while not yet triggerable.
                    self.armed_edge_ready = false;
                }
            }
        }
    }

    fn check_trigger_condition(&self, val: f64) -> bool {
        let Some(prev) = self.prev_source_val else {
            return false;
        };
        if !self.armed_edge_ready {
            return false;
        }
        let lvl = self.config.level;
        let band = self.config.window_band.abs();
        match self.config.condition {
            // With zero hysteresis a sample sitting exactly on the threshold
            // arms the edge and the next sample leaving it is itself the
            // crossing. Requiring strict `prev < level` / `prev > level` here
            // missed 0 -> +1 (Rising) and 0 -> -1 (Falling/Either) after an
            // exact-level sample. With hysteresis > 0 the extra `<=` forms
            // do not fire spuriously: an above/below on-band sample disarms
            // the corresponding edge in update_hysteresis_state.
            TriggerCondition::Rising => (prev < lvl && val >= lvl) || (prev <= lvl && val > lvl),
            TriggerCondition::Falling => (prev > lvl && val <= lvl) || (prev >= lvl && val < lvl),
            TriggerCondition::Either => {
                (prev < lvl && val >= lvl)
                    || (prev > lvl && val <= lvl)
                    || (prev <= lvl && val > lvl)
                    || (prev >= lvl && val < lvl)
            }
            TriggerCondition::WindowEnter => (val - lvl).abs() <= band,
            TriggerCondition::WindowExit => (val - lvl).abs() > band,
        }
    }

    fn publish_snapshot(&mut self, trig_t: f64, pre_duration: f64, post_duration: f64) {
        self.capture_seq += 1;
        let t_min = trig_t - pre_duration;
        let t_max = trig_t + post_duration;
        let mut channels = HashMap::with_capacity(self.window_channels.len());
        for (&id, pts) in &self.window_channels {
            let aligned: Vec<[f64; 2]> = pts
                .iter()
                .filter(|&&(ts, y)| ts >= t_min && ts <= t_max && y.is_finite())
                .map(|&(ts, y)| [ts - trig_t, y])
                .collect();
            channels.insert(id, aligned);
        }
        self.latest_snapshot = Some(TriggerSnapshot {
            trigger_time_s: trig_t,
            capture_seq: self.capture_seq,
            truncated: self.window_truncated,
            channels,
        });
    }

    fn trim_window_to_total_limit(&mut self) {
        if self.window_points <= MAX_WINDOW_POINTS_TOTAL {
            return;
        }
        // K-way merge over per-channel front timestamps: O((channels + evicted) log channels)
        // instead of rescanning all channels for every evicted point.
        let mut heap: BinaryHeap<Reverse<FrontEntry>> = self
            .window_channels
            .iter()
            .filter_map(|(&id, points)| {
                points
                    .front()
                    .map(|&(ts, _)| Reverse(FrontEntry { ts, id }))
            })
            .collect();
        while self.window_points > MAX_WINDOW_POINTS_TOTAL {
            let Some(Reverse(entry)) = heap.pop() else {
                self.window_points = 0;
                break;
            };
            let Some(points) = self.window_channels.get_mut(&entry.id) else {
                continue;
            };
            let Some(&(front_ts, _)) = points.front() else {
                continue;
            };
            if front_ts.total_cmp(&entry.ts) != Ordering::Equal {
                // Defensive: entries are kept in sync with the channel front.
                continue;
            }
            points.pop_front();
            self.window_points = self.window_points.saturating_sub(1);
            self.window_truncated = true;
            if let Some(&(next_ts, _)) = points.front() {
                heap.push(Reverse(FrontEntry {
                    ts: next_ts,
                    id: entry.id,
                }));
            }
        }
        self.reclaim_unused_window_capacity();
    }

    /// Drops empty channel entries and releases grossly oversized VecDeque
    /// allocations left behind by pop_front/retain. Reclamation is repeated
    /// after pre-trigger trimming as well as global trimming so rotating traffic
    /// cannot keep multi-million-element buffers resident with only a handful
    /// of live points.
    fn reclaim_unused_window_capacity(&mut self) {
        self.window_channels.retain(|_, points| !points.is_empty());
        for points in self.window_channels.values_mut() {
            if points.capacity() > points.len().saturating_mul(2).saturating_add(1024) {
                points.shrink_to_fit();
            }
        }
    }

    fn trim_pre_window_and_reclaim(&mut self, keep_from: f64) {
        for points in self.window_channels.values_mut() {
            while points.len() > 4 && points.front().is_some_and(|&(ts, _)| ts < keep_from) {
                points.pop_front();
                self.window_points = self.window_points.saturating_sub(1);
            }
            // VecDeque::pop_front never releases allocation. Shrink only when
            // capacity is grossly disproportionate to the remaining samples.
            if points.capacity() > points.len().saturating_mul(2).saturating_add(1024) {
                points.shrink_to_fit();
            }
        }
        self.window_channels.retain(|_, points| !points.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swdscope_core::{SamplePoint, ScalarValue};

    fn batch(t: f64, v: f64) -> SampleBatch {
        SampleBatch {
            timestamp_s: t,
            device_timestamp_us: None,
            samples: vec![SamplePoint {
                var_id: VariableId(0),
                value: v,
                raw: ScalarValue::Float(v),
            }],
        }
    }

    fn source_batch(t: f64, values: &[f64]) -> SampleBatch {
        SampleBatch {
            timestamp_s: t,
            device_timestamp_us: None,
            samples: values
                .iter()
                .map(|&v| SamplePoint {
                    var_id: VariableId(0),
                    value: v,
                    raw: ScalarValue::Float(v),
                })
                .collect(),
        }
    }

    #[test]
    fn single_mode_rising_trigger_captures_and_freezes() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.2,
            window_seconds: 0.1, // 20ms pre, 80ms post
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert_eq!(eng.state(), TriggerState::Armed);

        let mut latched = false;
        for i in 0..300 {
            let t = i as f64 * 0.001;
            // Step from 1.0 to 5.0 at t = 0.050s
            let y = if t < 0.050 { 1.0 } else { 5.0 };
            if eng.process_batch(&batch(t, y)) {
                latched = true;
            }
        }
        assert!(latched, "expected rising trigger to latch");
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng.latest_snapshot().unwrap();
        assert!((snap.trigger_time_s - 0.050).abs() < 0.002);
        let pts = snap.channels.get(&VariableId(0)).unwrap();
        // Pre-trigger points have negative relative time, post-trigger positive
        assert!(pts.first().unwrap()[0] < 0.0);
        assert!(pts.last().unwrap()[0] > 0.0);

        // Re-arming resets Frozen -> Armed
        eng.rearm();
        assert_eq!(eng.state(), TriggerState::Armed);
        assert!(
            eng.latest_snapshot().is_none(),
            "re-arm must clear the previous snapshot"
        );
    }

    #[test]
    fn auto_mode_enters_autoroll_on_timeout() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Auto,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 99.0, // unreachable threshold
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.2,
            window_seconds: 0.05,
            auto_timeout_ms: 40,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        for i in 0..100 {
            let t = i as f64 * 0.001;
            eng.process_batch(&batch(t, 1.0));
        }
        assert_eq!(eng.state(), TriggerState::AutoRoll);
    }

    #[test]
    fn trigger_on_prefill_completion_batch_is_not_lost() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02, // 10ms pre, 10ms post
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        // t=0 arms the rising edge; t=11ms is the exact batch that leaves PreFilling.
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert!(!eng.process_batch(&batch(0.011, 5.0)));
        let mut latched = false;
        for i in 12..40 {
            latched |= eng.process_batch(&batch(i as f64 * 0.001, 5.0));
        }
        assert!(latched, "trigger crossing on boundary batch must latch");
        let snap = eng.latest_snapshot().unwrap();
        assert!((snap.trigger_time_s - 0.011).abs() < 1e-9);
    }

    #[test]
    fn window_exit_arms_and_latches_even_when_hysteresis_exceeds_band() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::WindowExit,
            source_path: Some("iq".into()),
            level: 5.0,
            window_band: 0.2,
            hysteresis: 1.0, // intentionally larger than band
            pre_trigger_ratio: 0.2,
            window_seconds: 0.05,
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        let mut latched = false;
        for i in 0..100 {
            let t = i as f64 * 0.001;
            let y = if i < 12 { 5.0 } else { 5.5 };
            latched |= eng.process_batch(&batch(t, y));
        }
        assert!(
            latched,
            "WindowExit should latch after arming inside the band"
        );
    }

    #[test]
    fn remove_channel_purges_window_and_latest_snapshot() {
        let mut eng = TriggerEngine::new(TriggerConfig::default(), Some(VariableId(0)));
        let id = VariableId(1);
        eng.window_channels.insert(id, VecDeque::from([(0.0, 1.0)]));
        let mut channels = HashMap::new();
        channels.insert(id, vec![[0.0, 1.0]]);
        eng.latest_snapshot = Some(TriggerSnapshot {
            trigger_time_s: 0.0,
            capture_seq: 1,
            truncated: false,
            channels,
        });
        eng.remove_channel(id);
        assert!(!eng.window_channels.contains_key(&id));
        assert!(
            !eng.latest_snapshot
                .as_ref()
                .unwrap()
                .channels
                .contains_key(&id)
        );
    }

    #[test]
    fn frozen_timestamp_window_is_bounded() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            source_path: Some("frozen".into()),
            ..Default::default()
        };
        let mut engine = TriggerEngine::new(cfg, Some(VariableId(0)));
        let sample = SamplePoint {
            var_id: VariableId(0),
            value: 1.0,
            raw: swdscope_core::ScalarValue::Float(1.0),
        };
        let batch = SampleBatch {
            timestamp_s: 0.0,
            device_timestamp_us: None,
            samples: vec![sample; MAX_WINDOW_POINTS_PER_CHANNEL + 17],
        };
        assert!(!engine.process_batch(&batch));
        assert_eq!(
            engine.window_channels.get(&VariableId(0)).unwrap().len(),
            MAX_WINDOW_POINTS_PER_CHANNEL
        );
    }

    #[test]
    fn intra_batch_rising_crossing_triggers_and_keeps_all_samples() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.2,
            window_seconds: 0.1, // 20ms pre, 80ms post
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert_eq!(eng.state(), TriggerState::PreFilling);
        assert!(!eng.process_batch(&batch(0.01, 1.0)));
        assert_eq!(eng.state(), TriggerState::PreFilling);

        // Both samples of the source channel arrive in one batch: 1.0 arms the
        // edge and 5.0 crosses the level within the same batch.
        assert!(!eng.process_batch(&source_batch(0.03, &[1.0, 5.0])));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.03));
        let window = eng.window_channels.get(&VariableId(0)).unwrap();
        assert_eq!(
            window.len(),
            4,
            "all samples including both in the crossing batch must enter the window"
        );
        let tail: Vec<f64> = window.iter().rev().take(2).map(|&(_, v)| v).collect();
        assert_eq!(tail, vec![5.0, 1.0]);

        let latched = eng.process_batch(&batch(0.12, 5.0));
        assert!(latched, "post-fill should complete and latch the capture");
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng.latest_snapshot().unwrap();
        assert_eq!(snap.trigger_time_s, 0.03);
        let pts = snap.channels.get(&VariableId(0)).unwrap();
        assert!(pts.iter().any(|p| p[0] == 0.0 && p[1] == 5.0));
        assert!(pts.iter().any(|p| p[0] == 0.0 && p[1] == 1.0));
    }

    #[test]
    fn intra_batch_crossing_on_prefill_completion_batch_triggers() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02, // 10ms pre, 10ms post
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert!(!eng.process_batch(&source_batch(0.011, &[1.0, 5.0])));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.011));
        let latched = eng.process_batch(&batch(0.03, 5.0));
        assert!(latched);
        assert_eq!(eng.latest_snapshot().unwrap().trigger_time_s, 0.011);
    }

    #[test]
    fn non_finite_batch_timestamps_are_rejected_without_stalling_fsm() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02, // 10ms pre, 10ms post
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        // Non-finite batches while Armed are ignored completely.
        for bad_t in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!eng.process_batch(&batch(bad_t, 5.0)));
        }
        assert_eq!(eng.state(), TriggerState::Armed);
        assert!(eng.window_channels.is_empty());

        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert_eq!(eng.state(), TriggerState::PreFilling);
        for bad_t in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!eng.process_batch(&batch(bad_t, 5.0)));
            assert_eq!(eng.state(), TriggerState::PreFilling);
        }
        // Window contents remain finite and bounded after rejected batches.
        assert_eq!(eng.window_channels.get(&VariableId(0)).unwrap().len(), 1);
        assert!(
            eng.window_channels
                .values()
                .flat_map(|pts| pts.iter())
                .all(|&(t, _)| t.is_finite())
        );

        // A finite batch still completes pre-fill and triggers normally.
        assert!(!eng.process_batch(&source_batch(0.011, &[1.0, 5.0])));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.011));
        assert!(eng.process_batch(&batch(0.03, 5.0)));
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng.latest_snapshot().unwrap();
        assert!(
            snap.channels
                .values()
                .flat_map(|pts| pts.iter())
                .all(|p| p[0].is_finite())
        );
    }

    #[test]
    fn global_window_limit_is_enforced_during_large_multi_channel_batch() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            source_path: Some("frozen".into()),
            ..Default::default()
        };
        let mut engine = TriggerEngine::new(cfg, Some(VariableId(0)));
        let mut samples = Vec::new();
        for (id, count) in [(0u32, 1_400_000usize), (1, 1_400_000), (2, 1_300_000)] {
            let sample = SamplePoint {
                var_id: VariableId(id),
                value: id as f64,
                raw: ScalarValue::Float(id as f64),
            };
            samples.extend(vec![sample; count]);
        }
        assert!(samples.len() > MAX_WINDOW_POINTS_TOTAL);
        let batch = SampleBatch {
            timestamp_s: 0.0,
            device_timestamp_us: None,
            samples,
        };
        assert!(!engine.process_batch(&batch));
        assert_eq!(engine.window_points, MAX_WINDOW_POINTS_TOTAL);
        assert!(engine.window_truncated);
        let total: usize = engine.window_channels.values().map(VecDeque::len).sum();
        assert_eq!(total, MAX_WINDOW_POINTS_TOTAL);
        for (id, points) in &engine.window_channels {
            assert!(
                points.len() <= MAX_WINDOW_POINTS_PER_CHANNEL,
                "channel {id:?} exceeded per-channel cap"
            );
            assert!(!points.is_empty());
        }
    }

    #[test]
    fn prefill_crossing_consumes_stale_hysteresis_arm() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 1.0,
            pre_trigger_ratio: 0.5,
            window_seconds: 100.0,
            auto_timeout_ms: 1000,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        // Arms while low at t=0, then crosses above threshold during prefill.
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert!(!eng.process_batch(&batch(10.0, 5.0)));
        assert!(!eng.process_batch(&batch(50.0, 5.0)));
        assert_eq!(eng.state(), TriggerState::WaitingTrigger);
        // Dip to 2.5 is below level but above lvl-hyst=2.0: it must NOT re-arm,
        // and the old arm from t=0 must not survive the prefill crossing.
        assert!(!eng.process_batch(&batch(60.0, 2.5)));
        assert!(!eng.process_batch(&batch(70.0, 3.5)));
        assert_eq!(eng.state(), TriggerState::WaitingTrigger);
        // A genuine re-arm below 2.0 followed by a rise is still accepted.
        assert!(!eng.process_batch(&batch(80.0, 1.5)));
        assert!(!eng.process_batch(&batch(90.0, 3.5)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
    }

    #[test]
    fn normal_rearm_keeps_completion_batch_for_next_prefill() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Normal,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.5,
            window_seconds: 100.0, // 50 s pre, 50 s post
            auto_timeout_ms: 1000,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        let mut snapshots = Vec::new();
        for i in 0..=20 {
            let t = i as f64 * 10.0;
            let v = if (50.0..100.0).contains(&t) || t >= 150.0 {
                5.0
            } else {
                1.0
            };
            if eng.process_batch(&batch(t, v)) {
                snapshots.push(eng.latest_snapshot().unwrap().clone());
            }
        }
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].trigger_time_s, 50.0);
        assert_eq!(snapshots[1].trigger_time_s, 150.0);
        for snap in &snapshots {
            let pts = snap.channels.get(&VariableId(0)).unwrap();
            assert_eq!(pts.first().unwrap()[0], -50.0, "snapshot {snap:?}");
            assert_eq!(pts.last().unwrap()[0], 50.0, "snapshot {snap:?}");
            assert_eq!(pts.len(), 11, "snapshot {snap:?}");
        }
    }

    #[test]
    fn either_hysteresis_keeps_arm_until_actual_crossing() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Either,
            source_path: Some("iq".into()),
            level: 0.0,
            window_band: 0.0,
            hysteresis: 1.0,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        // +2 arms, +0.5 enters the hysteresis band on the same side and must
        // keep the arm, then the real crossing into -0.5 must fire.
        for (t, v) in [(0.0, 2.0), (0.005, 2.0), (0.010, 2.0), (0.011, 0.5)] {
            assert!(!eng.process_batch(&batch(t, v)));
            assert!(
                matches!(
                    eng.state(),
                    TriggerState::PreFilling | TriggerState::WaitingTrigger
                ),
                "t={t}: unexpected state {:?}",
                eng.state()
            );
        }
        assert_eq!(eng.state(), TriggerState::WaitingTrigger);
        assert!(!eng.process_batch(&batch(0.012, -0.5)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.012));
        assert!(eng.process_batch(&batch(0.025, -0.5)));
        let snap = eng.latest_snapshot().unwrap();
        assert_eq!(snap.trigger_time_s, 0.012);
        assert_eq!(eng.state(), TriggerState::Frozen);
    }

    #[test]
    fn either_rearms_on_alternating_full_swing_auto_waveform() {
        for hysteresis in [0.0, 0.1, 0.5] {
            for mode in [TriggerMode::Auto, TriggerMode::Normal, TriggerMode::Single] {
                let cfg = TriggerConfig {
                    enabled: true,
                    mode,
                    condition: TriggerCondition::Either,
                    source_path: Some("iq".into()),
                    level: 0.0,
                    window_band: 0.0,
                    hysteresis,
                    pre_trigger_ratio: 0.5,
                    window_seconds: 0.01,
                    auto_timeout_ms: 10_000,
                };
                let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
                let mut distinct_triggers = std::collections::HashSet::new();
                for i in 0..30 {
                    let value = if i % 2 == 0 { -1.0 } else { 1.0 };
                    let _ = eng.process_batch(&batch(i as f64 * 0.001, value));
                    if let Some(snap) = eng.latest_snapshot() {
                        distinct_triggers.insert(snap.trigger_time_s.to_bits());
                    }
                }
                let expected_at_least = if mode == TriggerMode::Single { 1 } else { 2 };
                assert!(
                    distinct_triggers.len() >= expected_at_least,
                    "mode={mode:?} hyst={hysteresis}: Either failed to retrigger; triggers={distinct_triggers:?}"
                );
            }
        }
    }

    #[test]
    fn trigger_rejects_nonfinite_config_and_backward_batches() {
        let mut cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Auto,
            condition: TriggerCondition::Either,
            source_path: None,
            level: 0.0,
            window_band: 0.0,
            hysteresis: 0.1,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.01,
            auto_timeout_ms: 10,
        };
        let mut eng = TriggerEngine::new(cfg.clone(), None);
        assert!(!eng.process_batch(&batch(1.0, 2.0)));
        let points_before = eng.window_points;
        assert!(!eng.process_batch(&batch(0.5, -2.0)));
        assert_eq!(eng.window_points, points_before);
        cfg.level = f64::NAN;
        let mut bad = TriggerEngine::new(cfg, None);
        assert!(!bad.process_batch(&batch(1.0, 2.0)));
        assert_eq!(bad.window_points, 0);
    }

    #[test]
    fn non_finite_source_sample_does_not_consume_rising_arm() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert!(!eng.process_batch(&batch(0.0, -1.0)));
        assert!(!eng.process_batch(&batch(0.011, -1.0)));
        assert_eq!(eng.state(), TriggerState::WaitingTrigger);
        // The NaN between 1.0 and 5.0 must be ignored for both prev and arm;
        // otherwise the real -1 -> 5 rising crossing is silently lost.
        assert!(!eng.process_batch(&source_batch(0.012, &[1.0, f64::NAN, 5.0])));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.012));
    }

    #[test]
    fn auxiliary_samples_enter_active_snapshot_without_driving_fsm() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let aux = VariableId(9);
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        // Armed/idle must not retain auxiliary data before a capture exists.
        assert!(!eng.ingest_aux_sample(aux, 0.001, 100.0));
        assert!(eng.window_channels.is_empty());
        assert_eq!(eng.state(), TriggerState::Armed);

        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert_eq!(eng.state(), TriggerState::PreFilling);
        assert!(eng.ingest_aux_sample(aux, 0.001, 100.0));
        assert_eq!(eng.state(), TriggerState::PreFilling);
        assert_eq!(eng.trigger_time_s, None);
        assert!(!eng.process_batch(&batch(0.005, 1.0)));
        assert!(eng.ingest_aux_sample(aux, 0.006, 101.0));
        // Prefill completes, source stays at 1.0; aux values near 100 must not
        // be evaluated as trigger candidates or alter state/timeouts.
        assert!(!eng.process_batch(&batch(0.011, 1.0)));
        assert_eq!(eng.state(), TriggerState::WaitingTrigger);
        assert_eq!(eng.trigger_time_s, None);
        assert!(eng.ingest_aux_sample(aux, 0.015, 102.0));
        assert_eq!(eng.state(), TriggerState::WaitingTrigger);
        assert_eq!(eng.trigger_time_s, None);

        // Actual source crossing starts PostFilling; aux samples keep flowing
        // alongside it and both pre/post samples appear in the final snapshot.
        assert!(!eng.process_batch(&batch(0.020, 5.0)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert!(eng.ingest_aux_sample(aux, 0.021, 103.0));
        assert!(eng.process_batch(&batch(0.031, 5.0)));
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng.latest_snapshot().unwrap();
        assert_eq!(snap.trigger_time_s, 0.020);
        let pts = snap
            .channels
            .get(&aux)
            .expect("aux channel missing from snapshot");
        assert_eq!(pts.len(), 2, "unexpected aux snapshot points: {pts:?}");
        assert!((pts[0][0] + 0.005).abs() < 1e-12 && pts[0][1] == 102.0);
        assert!((pts[1][0] - 0.001).abs() < 1e-12 && pts[1][1] == 103.0);
        assert!(!eng.ingest_aux_sample(aux, 0.032, 104.0));
    }

    #[test]
    fn far_future_auxiliary_timestamp_does_not_trim_source_prehistory() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let aux = VariableId(9);
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        for i in 1..=9u32 {
            assert!(!eng.process_batch(&batch(i as f64 * 0.001, 1.0)));
        }
        assert_eq!(eng.state(), TriggerState::PreFilling);
        // A dynamic/auxiliary channel on a much later clock (or with a pacing
        // timestamp far in the future) must not be used as the trim horizon for
        // the shared pre-trigger buffer. Previously this deleted all but four
        // source samples before the 0.011 crossing.
        assert!(eng.ingest_aux_sample(aux, 1000.0, 123.0));
        assert!(!eng.process_batch(&batch(0.011, 5.0)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert!(eng.process_batch(&batch(0.022, 5.0)));
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng.latest_snapshot().unwrap();
        let source = snap
            .channels
            .get(&VariableId(0))
            .expect("trigger source missing from snapshot");
        let actual_times: Vec<f64> = source.iter().map(|p| p[0] + snap.trigger_time_s).collect();
        let expected_times: Vec<f64> = (1..=9)
            .map(|i| i as f64 * 0.001)
            .chain(std::iter::once(0.011))
            .collect();
        assert_eq!(
            actual_times.len(),
            expected_times.len(),
            "source prehistory lost: {actual_times:?}"
        );
        for (actual, expected) in actual_times.iter().zip(&expected_times) {
            assert!(
                (actual - expected).abs() < 1e-12,
                "source history mismatch: got {actual_times:?}, expected {expected_times:?}"
            );
        }
        // The far-future auxiliary sample is outside the trigger's post window
        // and is correctly absent from the frozen snapshot.
        let aux_points = snap
            .channels
            .get(&aux)
            .map_or(&[][..], |points| points.as_slice());
        assert!(
            aux_points.is_empty(),
            "far-future aux leaked into snapshot: {aux_points:?}"
        );

        // A later auxiliary sample on the primary clock is still accepted and
        // the shared buffer keeps its source timeline intact.
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        for i in 1..=10u32 {
            assert!(!eng.process_batch(&batch(i as f64 * 0.001, 1.0)));
        }
        assert!(eng.ingest_aux_sample(aux, 0.0095, 50.0));
        assert!(!eng.process_batch(&batch(0.011, 5.0)));
        assert!(eng.process_batch(&batch(0.022, 5.0)));
        let snap = eng.latest_snapshot().unwrap();
        assert_eq!(snap.channels[&VariableId(0)].len(), 11);
        assert_eq!(snap.channels[&aux].len(), 1);
        assert_eq!(snap.channels[&aux][0][1], 50.0);
    }

    #[test]
    fn auxiliary_only_batch_does_not_advance_primary_batch_clock() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let aux = VariableId(9);
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert!(!eng.process_batch(&batch(0.001, 1.0)));
        assert_eq!(eng.last_batch_time_s, Some(0.001));

        // A batch that only carries an auxiliary channel must not move the
        // primary/source trim clock, even at a far-future timestamp.
        let aux_only = SampleBatch {
            timestamp_s: 1000.0,
            device_timestamp_us: None,
            samples: vec![SamplePoint {
                var_id: aux,
                value: 123.0,
                raw: ScalarValue::Float(123.0),
            }],
        };
        assert!(!eng.process_batch(&aux_only));
        assert_eq!(
            eng.last_batch_time_s,
            Some(0.001),
            "auxiliary-only batch advanced the primary trigger clock"
        );

        // The next actual source batch advances the primary clock again.
        assert!(!eng.process_batch(&batch(0.002, 1.0)));
        assert_eq!(eng.last_batch_time_s, Some(0.002));
    }

    #[test]
    fn auxiliary_only_batch_does_not_drive_prefill_postfill_or_publish_snapshot() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02, // 10 ms pre, 10 ms post
            auto_timeout_ms: 100,
        };
        let source = VariableId(0);
        let aux = VariableId(9);
        let aux_only = |t: f64, v: f64| SampleBatch {
            timestamp_s: t,
            device_timestamp_us: None,
            samples: vec![SamplePoint {
                var_id: aux,
                value: v,
                raw: ScalarValue::Float(v),
            }],
        };
        let mut eng = TriggerEngine::new(cfg, Some(source));
        assert!(!eng.process_batch(&batch(0.0, 1.0)));
        assert!(!eng.process_batch(&batch(0.005, 1.0)));
        assert_eq!(eng.state(), TriggerState::PreFilling);
        assert_eq!(eng.window_start_s, Some(0.0));
        assert_eq!(eng.wait_start_s, None);
        assert_eq!(eng.last_batch_time_s, Some(0.005));
        let source_history_before: Vec<(f64, f64)> =
            eng.window_channels[&source].iter().copied().collect();

        // Far-future auxiliary-only batch during PRE-FILL: must not complete
        // prefill, set wait_start, advance the trim clock, or drop source history.
        assert!(!eng.process_batch(&aux_only(1_000.0, 123.0)));
        assert_eq!(eng.state(), TriggerState::PreFilling);
        assert_eq!(eng.window_start_s, Some(0.0));
        assert_eq!(eng.wait_start_s, None);
        assert_eq!(eng.last_batch_time_s, Some(0.005));
        let source_history_after: Vec<(f64, f64)> =
            eng.window_channels[&source].iter().copied().collect();
        assert_eq!(
            source_history_after, source_history_before,
            "auxiliary-only batch trimmed or modified source prefill history"
        );

        // The real source batch completes prefill and crosses the threshold.
        assert!(!eng.process_batch(&batch(0.011, 5.0)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.011));
        assert_eq!(eng.wait_start_s, Some(0.011));
        assert_eq!(eng.last_batch_time_s, Some(0.011));
        assert!(eng.latest_snapshot().is_none());

        // Far-future auxiliary-only batch during POST-FILL: must not complete
        // postfill, publish a snapshot, freeze, or move any primary clock.
        assert!(!eng.process_batch(&aux_only(2_000.0, 124.0)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert_eq!(eng.trigger_time_s, Some(0.011));
        assert_eq!(eng.wait_start_s, Some(0.011));
        assert_eq!(eng.window_start_s, Some(0.0));
        assert_eq!(eng.last_batch_time_s, Some(0.011));
        assert!(
            eng.latest_snapshot().is_none(),
            "auxiliary-only batch must not publish a trigger snapshot"
        );

        // Only the next real source batch past post-duration completes postfill
        // and latches the Single-mode snapshot.
        assert!(eng.process_batch(&batch(0.022, 5.0)));
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng
            .latest_snapshot()
            .expect("source postfill should publish");
        assert_eq!(snap.trigger_time_s, 0.011);
        assert!(
            snap.channels
                .get(&aux)
                .is_none_or(|points| points.is_empty()),
            "far-future aux-only samples leaked into snapshot: {:?}",
            snap.channels.get(&aux)
        );
        assert!(
            snap.channels
                .get(&source)
                .is_some_and(|points| points.len() >= 2),
            "source channel missing from snapshot: {:?}",
            snap.channels
        );
        assert!(!eng.process_batch(&aux_only(3_000.0, 125.0)));
        assert_eq!(eng.state(), TriggerState::Frozen);
    }

    #[test]
    fn zero_hysteresis_edge_from_exact_level_triggers_in_all_modes() {
        let cases = [
            (TriggerCondition::Rising, 1.0),
            (TriggerCondition::Falling, -1.0),
            (TriggerCondition::Either, 1.0),
            (TriggerCondition::Either, -1.0),
        ];
        for mode in [TriggerMode::Single, TriggerMode::Normal, TriggerMode::Auto] {
            for &(condition, leaving_value) in &cases {
                let cfg = TriggerConfig {
                    enabled: true,
                    mode,
                    condition,
                    source_path: Some("iq".into()),
                    level: 0.0,
                    window_band: 0.0,
                    hysteresis: 0.0,
                    pre_trigger_ratio: 0.5,
                    window_seconds: 0.001,
                    auto_timeout_ms: 100_000,
                };
                let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
                // First sample sits exactly at level (prev == level). With zero
                // hysteresis the very next move away must be treated as an
                // edge for Rising (+), Falling (-) and Either (both).
                assert!(
                    !eng.process_batch(&batch(0.0, 0.0)),
                    "unexpected trigger on first sample"
                );
                assert!(
                    eng.armed_edge_ready,
                    "mode={mode:?} condition={condition:?}: exact-level sample must arm the zero-hysteresis edge"
                );
                assert!(!eng.process_batch(&batch(0.001, leaving_value)));
                assert_eq!(
                    eng.state(),
                    TriggerState::PostFilling,
                    "mode={mode:?} condition={condition:?} leave={leaving_value}: exact-level edge was missed"
                );
                assert_eq!(eng.trigger_time_s, Some(0.001));
            }
        }
    }

    #[test]
    fn trigger_snapshot_filters_non_finite_samples() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("iq".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let source = VariableId(0);
        let bad = VariableId(9);
        let mixed_batch = |t: f64, source_value: f64, bad_value: f64| SampleBatch {
            timestamp_s: t,
            device_timestamp_us: None,
            samples: vec![
                SamplePoint {
                    var_id: source,
                    value: source_value,
                    raw: ScalarValue::Float(source_value),
                },
                SamplePoint {
                    var_id: bad,
                    value: bad_value,
                    raw: ScalarValue::Float(bad_value),
                },
            ],
        };
        let mut eng = TriggerEngine::new(cfg, Some(source));
        assert!(!eng.process_batch(&mixed_batch(0.0, 1.0, f64::NAN)));
        assert!(!eng.process_batch(&mixed_batch(0.005, 1.0, f64::INFINITY)));
        assert!(!eng.process_batch(&mixed_batch(0.011, 5.0, f64::NEG_INFINITY)));
        assert_eq!(eng.state(), TriggerState::PostFilling);
        assert!(eng.process_batch(&mixed_batch(0.022, 5.0, f64::NAN)));
        assert_eq!(eng.state(), TriggerState::Frozen);
        let snap = eng.latest_snapshot().unwrap();
        for (&id, points) in &snap.channels {
            assert!(
                points.iter().all(|p| p[0].is_finite() && p[1].is_finite()),
                "snapshot channel {id:?} contains non-finite values: {points:?}"
            );
        }
        assert!(
            snap.channels
                .get(&bad)
                .is_none_or(|points| points.is_empty()),
            "non-finite-only channel leaked into snapshot: {:?}",
            snap.channels.get(&bad)
        );
        let source_points = snap.channels.get(&source).unwrap();
        assert_eq!(source_points.len(), 2);
        assert!(source_points.iter().any(|p| p[1] == 5.0));
    }

    #[test]
    fn empty_trigger_channels_do_not_waste_slots_or_capacity() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            source_path: Some("iq".into()),
            ..Default::default()
        };
        let mut eng = TriggerEngine::new(cfg.clone(), Some(VariableId(0)));
        for id in 1..=MAX_WINDOW_CHANNELS as u32 {
            eng.window_channels.insert(VariableId(id), VecDeque::new());
        }
        // Must match the configured trigger source so this batch is a primary
        // source batch (an auxiliary-only batch is now ignored while Armed).
        let source = VariableId(0);
        let one = SampleBatch {
            timestamp_s: 0.1,
            device_timestamp_us: None,
            samples: vec![SamplePoint {
                var_id: source,
                value: 1.0,
                raw: ScalarValue::Float(1.0),
            }],
        };
        assert!(!eng.process_batch(&one));
        assert!(
            eng.window_channels.contains_key(&source),
            "empty channels must be reclaimed before rejecting a live channel"
        );
        assert!(eng.window_channels.len() <= MAX_WINDOW_CHANNELS);

        // A large VecDeque allocation left mostly empty by eviction is shrunk
        // once the global bound trims it; empty channels are removed.
        let mut eng = TriggerEngine::new(cfg.clone(), Some(VariableId(0)));
        let mut points: VecDeque<(f64, f64)> = (0..10_000).map(|i| (i as f64, i as f64)).collect();
        points.drain(0..9_900);
        assert!(points.capacity() > 8_000);
        eng.window_channels.insert(VariableId(1), points);
        eng.window_channels.insert(VariableId(2), VecDeque::new());
        eng.window_points = MAX_WINDOW_POINTS_TOTAL + 1;
        eng.trim_window_to_total_limit();
        assert_eq!(eng.window_points, MAX_WINDOW_POINTS_TOTAL);
        assert!(!eng.window_channels.contains_key(&VariableId(2)));
        let retained = &eng.window_channels[&VariableId(1)];
        assert_eq!(retained.len(), 99);
        assert!(
            retained.capacity() <= retained.len() * 2 + 1024,
            "evicted deque retained capacity {} for {} points",
            retained.capacity(),
            retained.len()
        );

        // The ordinary pre-trigger time trim must also reclaim grossly
        // oversized allocations, not only the global-count eviction path.
        let mut eng = TriggerEngine::new(cfg, Some(VariableId(0)));
        let mut old_points: VecDeque<(f64, f64)> =
            (0..10_000).map(|i| (i as f64 * 0.001, i as f64)).collect();
        old_points.drain(0..9_900); // 100 live points, capacity > 8000
        eng.window_points = old_points.len();
        eng.window_channels.insert(VariableId(3), old_points);
        assert!(!eng.process_batch(&batch(1_000.0, 1.0)));
        let trimmed = &eng.window_channels[&VariableId(3)];
        assert_eq!(trimmed.len(), 4);
        assert!(trimmed.capacity() <= 4 * 2 + 1024);
        assert_eq!(
            eng.window_points,
            eng.window_channels
                .values()
                .map(VecDeque::len)
                .sum::<usize>()
        );
    }
}
