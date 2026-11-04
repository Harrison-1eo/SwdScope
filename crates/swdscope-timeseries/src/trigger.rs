use std::collections::{HashMap, VecDeque};

use swdscope_core::{SampleBatch, TriggerCondition, TriggerConfig, TriggerMode, VariableId};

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
        self.wait_start_s = None;
        self.trigger_time_s = None;
        self.prev_source_val = None;
        self.armed_edge_ready = false;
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
        let pre_duration =
            self.config.window_seconds.max(1e-3) * self.config.pre_trigger_ratio.clamp(0.05, 0.90);
        let post_duration = self.config.window_seconds.max(1e-3) - pre_duration;

        // Append all channels in this batch to our working capture buffer
        for pt in &batch.samples {
            self.window_channels
                .entry(pt.var_id)
                .or_default()
                .push_back((t, pt.value));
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
            for pts in self.window_channels.values_mut() {
                while pts.len() > 4 && pts.front().is_some_and(|&(ts, _)| ts < keep_from) {
                    pts.pop_front();
                }
            }
        }

        // Extract trigger source value if present in this batch
        let src_val = self.source_id.and_then(|sid| {
            batch
                .samples
                .iter()
                .find(|p| p.var_id == sid)
                .map(|p| p.value)
        });

        match self.state {
            TriggerState::PreFilling => {
                if let Some(v) = src_val {
                    self.update_hysteresis_arm(v);
                    self.prev_source_val = Some(v);
                }
                if let Some(ws) = self.window_start_s
                    && (t - ws) >= pre_duration
                {
                    self.state = TriggerState::WaitingTrigger;
                    self.wait_start_s = Some(t);
                }
                false
            }
            TriggerState::WaitingTrigger | TriggerState::AutoRoll => {
                if let Some(v) = src_val {
                    if self.check_trigger_condition(v) {
                        self.trigger_time_s = Some(t);
                        self.state = TriggerState::Triggered;
                        // Transition directly into PostFilling
                        self.state = TriggerState::PostFilling;
                        self.prev_source_val = Some(v);
                        return false;
                    }
                    self.update_hysteresis_arm(v);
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
                            // Clear capture buffer and re-arm for next trigger cycle
                            self.window_channels.clear();
                            self.window_start_s = Some(t);
                            self.wait_start_s = None;
                            self.trigger_time_s = None;
                            self.armed_edge_ready = false;
                            self.state = TriggerState::PreFilling;
                        }
                    }
                    return true;
                }
                false
            }
            TriggerState::Armed | TriggerState::Frozen => false,
        }
    }

    fn update_hysteresis_arm(&mut self, val: f64) {
        let lvl = self.config.level;
        let hyst = self.config.hysteresis.abs();
        let band = self.config.window_band.abs();
        match self.config.condition {
            TriggerCondition::Rising => {
                if val <= lvl - hyst {
                    self.armed_edge_ready = true;
                }
            }
            TriggerCondition::Falling => {
                if val >= lvl + hyst {
                    self.armed_edge_ready = true;
                }
            }
            TriggerCondition::Either => {
                if (val - lvl).abs() >= hyst {
                    self.armed_edge_ready = true;
                }
            }
            TriggerCondition::WindowEnter => {
                if (val - lvl).abs() > band + hyst {
                    self.armed_edge_ready = true;
                }
            }
            TriggerCondition::WindowExit => {
                if (val - lvl).abs() < (band - hyst).max(0.0) {
                    self.armed_edge_ready = true;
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
            TriggerCondition::Rising => prev < lvl && val >= lvl,
            TriggerCondition::Falling => prev > lvl && val <= lvl,
            TriggerCondition::Either => (prev < lvl && val >= lvl) || (prev > lvl && val <= lvl),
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
                .filter(|&&(ts, _)| ts >= t_min && ts <= t_max)
                .map(|&(ts, y)| [ts - trig_t, y])
                .collect();
            channels.insert(id, aligned);
        }
        self.latest_snapshot = Some(TriggerSnapshot {
            trigger_time_s: trig_t,
            capture_seq: self.capture_seq,
            channels,
        });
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
}
