use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use parking_lot::RwLock;
use swdscope_core::{
    RawFrameRecord, SampleBatch, SamplePoint, ScalarValue, TerminalLine, TraceEvent, TriggerConfig,
    VariableId,
};
use swdscope_protocol::{
    BinaryFrameDecoder, TargetSdkDecoder, TargetSdkPacket, TextOutput, TextStreamDecoder,
};
use swdscope_timeseries::{
    DEFAULT_CHANNEL_CAPACITY, DYNAMIC_CHANNEL_CAPACITY, TimeSeriesStore, TriggerEngine,
    TriggerSnapshot, TriggerState, lttb_downsample_buffer,
};
use swdscope_transport::AuxEvent;

const MAX_LOG_LINES: usize = 2000;
const MAX_FRAME_RECORDS: usize = 500;
const MAX_TRACE_EVENTS: usize = 20_000;
const MAX_DYNAMIC_CHANNELS: usize = 32;
const MAX_DYNAMIC_NAME_LEN: usize = 128;

/// Commands sent from UI Thread -> Pipeline Worker Thread (Thread 2).
#[derive(Debug, Clone)]
pub enum PipelineCmd {
    UpdateTrigger {
        config: TriggerConfig,
        source_id: Option<VariableId>,
    },
    RearmTrigger,
    /// Drops a watched channel's buffers when it is removed from the watch list.
    RemoveChannel(VariableId),
    ClearBuffers,
    ClearLogs,
    ClearTraces,
    /// Inject text bytes (e.g. Teleplot/CSV from UART or interactive test box).
    InjectTextBytes {
        source: String,
        bytes: Vec<u8>,
    },
    /// Load a YAML binary protocol decoder and optionally feed test frame bytes.
    SetBinaryProtocol(Option<swdscope_protocol::ProtocolConfig>),
    InjectBinaryBytes(Vec<u8>),
}

/// Shared read-optimized state produced by Thread 2 (Pipeline Worker) and queried by Thread 1 (UI).
pub struct PipelineState {
    pub store: TimeSeriesStore,
    pub trigger_state: TriggerState,
    pub trigger_snapshot: Option<TriggerSnapshot>,
    pub logs: VecDeque<TerminalLine>,
    pub raw_frames: VecDeque<RawFrameRecord>,
    pub trace_events: VecDeque<TraceEvent>,
    /// Dynamic channels discovered via Teleplot/CSV/Binary YAML/RTT-Ch1 (name -> VariableId).
    pub dynamic_channels: HashMap<String, VariableId>,
    pub protocol_frames_ok: u64,
    pub protocol_crc_errors: u64,
}

impl Default for PipelineState {
    fn default() -> Self {
        Self {
            store: TimeSeriesStore::with_channel_capacity(DEFAULT_CHANNEL_CAPACITY),
            trigger_state: TriggerState::Armed,
            trigger_snapshot: None,
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            raw_frames: VecDeque::with_capacity(MAX_FRAME_RECORDS),
            trace_events: VecDeque::with_capacity(MAX_TRACE_EVENTS),
            dynamic_channels: HashMap::new(),
            protocol_frames_ok: 0,
            protocol_crc_errors: 0,
        }
    }
}

impl PipelineState {
    /// Fast LTTB viewport query called by the UI thread at 60–120 FPS.
    pub fn query_lttb(
        &self,
        var_id: VariableId,
        t_start: f64,
        t_end: f64,
        max_points: usize,
    ) -> Vec<[f64; 2]> {
        let Some(buf) = self.store.channel(var_id) else {
            return Vec::new();
        };
        lttb_downsample_buffer(buf, t_start, t_end, max_points)
    }
}

/// Handle to Thread 2 (Data Processing & Trigger Engine Worker).
pub struct PipelineWorkerHandle {
    cmd_tx: Sender<PipelineCmd>,
    state: Arc<RwLock<PipelineState>>,
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PipelineWorkerHandle {
    /// Spawns Thread 2 attached to an active `TransportWorkerHandle` (`SWD` or `Mock`).
    pub fn spawn(
        batch_rx: Receiver<SampleBatch>,
        aux_rx: Receiver<AuxEvent>,
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(
            Some(batch_rx),
            Some(aux_rx),
            initial_trigger,
            initial_trigger_source,
        )
    }

    /// Spawns Thread 2 in standalone mode (for UART / Teleplot / YAML Binary Protocol without SWD!).
    pub fn spawn_standalone(
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(None, None, initial_trigger, initial_trigger_source)
    }

    fn spawn_inner(
        batch_rx: Option<Receiver<SampleBatch>>,
        aux_rx: Option<Receiver<AuxEvent>>,
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
    ) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = unbounded::<PipelineCmd>();
        let state = Arc::new(RwLock::new(PipelineState::default()));
        let state_worker = Arc::clone(&state);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);

        let thread = thread::Builder::new()
            .name("swdscope-pipeline".into())
            .spawn(move || {
                pipeline_loop(
                    batch_rx,
                    aux_rx,
                    cmd_rx,
                    state_worker,
                    initial_trigger,
                    initial_trigger_source,
                    stop_worker,
                );
            })?;

        Ok(Self {
            cmd_tx,
            state,
            stop_flag,
            thread: Some(thread),
        })
    }

    pub fn send_cmd(&self, cmd: PipelineCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn state(&self) -> &Arc<RwLock<PipelineState>> {
        &self.state
    }

    pub fn state_handle(&self) -> Arc<RwLock<PipelineState>> {
        Arc::clone(&self.state)
    }
}

impl Drop for PipelineWorkerHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn pipeline_loop(
    mut batch_rx: Option<Receiver<SampleBatch>>,
    mut aux_rx: Option<Receiver<AuxEvent>>,
    cmd_rx: Receiver<PipelineCmd>,
    state: Arc<RwLock<PipelineState>>,
    initial_trigger: TriggerConfig,
    initial_trigger_source: Option<VariableId>,
    stop_flag: Arc<AtomicBool>,
) {
    let session_start = Instant::now();
    let mut trigger_engine = TriggerEngine::new(initial_trigger, initial_trigger_source);
    let mut text_decoder = TextStreamDecoder::new("RTT/UART");
    let mut binary_decoder: Option<BinaryFrameDecoder> = None;
    let mut target_sdk_decoder = TargetSdkDecoder::new();
    let mut next_dynamic_id: u32 = 10_000;
    let mut dynamic_clock_offsets: HashMap<VariableId, DeviceClock> = HashMap::new();
    let mut dynamic_limit_warned = false;

    let mut pending_batches: Vec<SampleBatch> = Vec::with_capacity(256);

    while !stop_flag.load(Ordering::Relaxed) {
        let host_now_s = session_start.elapsed().as_secs_f64();

        // 1. Handle control & UART injection commands from UI
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PipelineCmd::UpdateTrigger { config, source_id } => {
                    trigger_engine.update_config(config, source_id);
                    let mut st = state.write();
                    st.trigger_state = trigger_engine.state();
                    st.trigger_snapshot = None;
                }
                PipelineCmd::RearmTrigger => {
                    trigger_engine.rearm();
                    let mut st = state.write();
                    st.trigger_state = trigger_engine.state();
                    st.trigger_snapshot = None;
                }
                PipelineCmd::RemoveChannel(id) => {
                    trigger_engine.remove_channel(id);
                    let mut st = state.write();
                    st.store.remove_channel(id);
                    if let Some(snapshot) = st.trigger_snapshot.as_mut() {
                        snapshot.channels.remove(&id);
                    }
                    dynamic_clock_offsets.remove(&id);
                }
                PipelineCmd::ClearBuffers => {
                    let mut st = state.write();
                    st.store.clear_all();
                    st.trigger_snapshot = None;
                    trigger_engine.rearm();
                    st.trigger_state = trigger_engine.state();
                    dynamic_clock_offsets.clear();
                }
                PipelineCmd::ClearLogs => {
                    state.write().logs.clear();
                }
                PipelineCmd::ClearTraces => {
                    state.write().trace_events.clear();
                }
                PipelineCmd::InjectTextBytes { source, bytes } => {
                    let items = text_decoder.feed_bytes(&bytes, host_now_s);
                    let mut st = state.write();
                    for item in items {
                        match item {
                            TextOutput::Log(mut line) => {
                                line.source = source.clone();
                                push_bounded(&mut st.logs, line, MAX_LOG_LINES);
                            }
                            TextOutput::Samples(samples) => {
                                let dynamic_trigger_enabled =
                                    trigger_engine.source_id().is_some_and(|id| id.0 >= 10_000);
                                for s in samples {
                                    if let Some(var_id) = ensure_dynamic_channel(
                                        &mut st,
                                        &s.name,
                                        &mut next_dynamic_id,
                                        &mut dynamic_limit_warned,
                                        host_now_s,
                                    ) {
                                        let mapped = map_dynamic_timestamp(
                                            &mut dynamic_clock_offsets,
                                            var_id,
                                            s.timestamp_s,
                                            s.has_device_timestamp,
                                            host_now_s,
                                        );
                                        let stored_t = st.store.push_scalar_with_capacity(
                                            var_id,
                                            mapped,
                                            s.value,
                                            DYNAMIC_CHANNEL_CAPACITY,
                                        );
                                        feed_dynamic_sample_to_trigger(
                                            &mut trigger_engine,
                                            &mut st,
                                            dynamic_trigger_enabled,
                                            None,
                                            stored_t,
                                            SamplePoint {
                                                var_id,
                                                value: s.value,
                                                raw: ScalarValue::Float(s.value),
                                            },
                                        );
                                    }
                                }
                                st.trigger_state = trigger_engine.state();
                            }
                        }
                    }
                }
                PipelineCmd::SetBinaryProtocol(cfg_opt) => {
                    binary_decoder = match cfg_opt {
                        Some(c) => match BinaryFrameDecoder::new(c) {
                            Ok(d) => Some(d),
                            Err(e) => {
                                let mut st = state.write();
                                push_bounded(
                                    &mut st.logs,
                                    TerminalLine {
                                        timestamp_s: host_now_s,
                                        source: "Protocol".into(),
                                        text: format!("[WARN] Failed to load binary protocol: {e}"),
                                    },
                                    MAX_LOG_LINES,
                                );
                                None
                            }
                        },
                        None => None,
                    };
                    // A protocol switch invalidates previously discovered channels and
                    // their clock normalization offsets.
                    let mut st = state.write();
                    let old_dynamic_ids: Vec<VariableId> =
                        st.dynamic_channels.values().copied().collect();
                    for id in old_dynamic_ids {
                        st.store.remove_channel(id);
                    }
                    st.dynamic_channels.clear();
                    st.protocol_frames_ok = 0;
                    st.protocol_crc_errors = 0;
                    dynamic_clock_offsets.clear();
                    dynamic_limit_warned = false;
                }
                PipelineCmd::InjectBinaryBytes(bytes) => {
                    if let Some(dec) = binary_decoder.as_mut() {
                        let frames = dec.feed_bytes(&bytes, host_now_s);
                        let mut st = state.write();
                        st.protocol_frames_ok = dec.stats().frames_ok;
                        st.protocol_crc_errors = dec.stats().crc_errors;
                        for frame in frames {
                            let crc_ok = frame.raw_record.crc_ok;
                            push_bounded(&mut st.raw_frames, frame.raw_record, MAX_FRAME_RECORDS);
                            if !crc_ok || frame.signals.is_empty() {
                                continue;
                            }
                            let has_device_ts = frame.device_timestamp_us.is_some();
                            let dynamic_trigger_enabled =
                                trigger_engine.source_id().is_some_and(|id| id.0 >= 10_000);
                            let ts_s = if has_device_ts {
                                frame.timestamp_s
                            } else {
                                host_now_s
                            };
                            for (name, val, _) in frame.signals {
                                if let Some(var_id) = ensure_dynamic_channel(
                                    &mut st,
                                    &name,
                                    &mut next_dynamic_id,
                                    &mut dynamic_limit_warned,
                                    host_now_s,
                                ) {
                                    let mapped = map_dynamic_timestamp(
                                        &mut dynamic_clock_offsets,
                                        var_id,
                                        ts_s,
                                        has_device_ts,
                                        host_now_s,
                                    );
                                    let stored_t = st.store.push_scalar_with_capacity(
                                        var_id,
                                        mapped,
                                        val,
                                        DYNAMIC_CHANNEL_CAPACITY,
                                    );
                                    feed_dynamic_sample_to_trigger(
                                        &mut trigger_engine,
                                        &mut st,
                                        dynamic_trigger_enabled,
                                        frame.device_timestamp_us,
                                        stored_t,
                                        SamplePoint {
                                            var_id,
                                            value: val,
                                            raw: ScalarValue::Float(val),
                                        },
                                    );
                                }
                            }
                            st.trigger_state = trigger_engine.state();
                        }
                    }
                }
            }
        }

        // 2. Drain sample batches (or wait briefly on cmd_rx in standalone UART mode)
        pending_batches.clear();
        if let Some(rx) = &batch_rx {
            match rx.recv_timeout(Duration::from_millis(8)) {
                Ok(first) => {
                    pending_batches.push(first);
                    while pending_batches.len() < 256 {
                        match rx.try_recv() {
                            Ok(b) => pending_batches.push(b),
                            Err(_) => break,
                        }
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    // Transport stopped; stay alive in standalone mode for UART/protocol inspection
                    batch_rx = None;
                }
            }
        } else {
            thread::sleep(Duration::from_millis(5));
        }

        // 3. Process batches into SoA RingBuffers + Trigger Engine under one tight write lock
        if !pending_batches.is_empty() {
            let mut snapshot_updated = false;
            for batch in &pending_batches {
                if trigger_engine.process_batch(batch) {
                    snapshot_updated = true;
                }
            }
            let mut st = state.write();
            for batch in &pending_batches {
                st.store.ingest_batch(batch);
            }
            st.trigger_state = trigger_engine.state();
            if snapshot_updated {
                st.trigger_snapshot = trigger_engine.latest_snapshot().cloned();
            }
        }

        // 4. Drain auxiliary RTT/UART logs, RTOS trace events, and Tier-3 RTT Ch1 capture
        let mut aux_logs = Vec::new();
        let mut aux_traces = Vec::new();
        if let Some(rx) = &aux_rx {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(AuxEvent::Log(line)) => {
                        let mut raw = line.text.into_bytes();
                        raw.push(b'\n');
                        let parsed = text_decoder.feed_bytes(&raw, line.timestamp_s);
                        for item in parsed {
                            match item {
                                TextOutput::Log(mut l) => {
                                    l.source = line.source.clone();
                                    aux_logs.push(l);
                                }
                                TextOutput::Samples(samples) => {
                                    let mut st = state.write();
                                    let dynamic_trigger_enabled =
                                        trigger_engine.source_id().is_some_and(|id| id.0 >= 10_000);
                                    for s in samples {
                                        if let Some(var_id) = ensure_dynamic_channel(
                                            &mut st,
                                            &s.name,
                                            &mut next_dynamic_id,
                                            &mut dynamic_limit_warned,
                                            host_now_s,
                                        ) {
                                            let mapped = map_dynamic_timestamp(
                                                &mut dynamic_clock_offsets,
                                                var_id,
                                                s.timestamp_s,
                                                s.has_device_timestamp,
                                                host_now_s,
                                            );
                                            let stored_t = st.store.push_scalar_with_capacity(
                                                var_id,
                                                mapped,
                                                s.value,
                                                DYNAMIC_CHANNEL_CAPACITY,
                                            );
                                            feed_dynamic_sample_to_trigger(
                                                &mut trigger_engine,
                                                &mut st,
                                                dynamic_trigger_enabled,
                                                None,
                                                stored_t,
                                                SamplePoint {
                                                    var_id,
                                                    value: s.value,
                                                    raw: ScalarValue::Float(s.value),
                                                },
                                            );
                                        }
                                    }
                                    st.trigger_state = trigger_engine.state();
                                }
                            }
                        }
                    }
                    Ok(AuxEvent::Trace(t)) => aux_traces.push(t),
                    Ok(AuxEvent::TargetSdkBytes(bytes)) => {
                        let packets = target_sdk_decoder.feed_bytes(&bytes);
                        for pkt in packets {
                            match pkt {
                                TargetSdkPacket::Trace(ev) => aux_traces.push(ev),
                                TargetSdkPacket::Samples {
                                    timestamp_us,
                                    values,
                                    ..
                                } => {
                                    let ts_s = timestamp_us as f64 * 1e-6;
                                    let mut st = state.write();
                                    let dynamic_trigger_enabled =
                                        trigger_engine.source_id().is_some_and(|id| id.0 >= 10_000);
                                    for (ch_idx, val) in values.into_iter().enumerate() {
                                        let name = format!("rtt_ch1[{ch_idx}]");
                                        if let Some(var_id) = ensure_dynamic_channel(
                                            &mut st,
                                            &name,
                                            &mut next_dynamic_id,
                                            &mut dynamic_limit_warned,
                                            host_now_s,
                                        ) {
                                            let mapped = map_dynamic_timestamp(
                                                &mut dynamic_clock_offsets,
                                                var_id,
                                                ts_s,
                                                true,
                                                host_now_s,
                                            );
                                            let stored_t = st.store.push_scalar_with_capacity(
                                                var_id,
                                                mapped,
                                                val as f64,
                                                DYNAMIC_CHANNEL_CAPACITY,
                                            );
                                            feed_dynamic_sample_to_trigger(
                                                &mut trigger_engine,
                                                &mut st,
                                                dynamic_trigger_enabled,
                                                Some(timestamp_us),
                                                stored_t,
                                                SamplePoint {
                                                    var_id,
                                                    value: val as f64,
                                                    raw: ScalarValue::Float(val as f64),
                                                },
                                            );
                                        }
                                    }
                                    st.trigger_state = trigger_engine.state();
                                }
                            }
                        }
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                aux_rx = None;
            }
        }

        if !aux_logs.is_empty() || !aux_traces.is_empty() {
            let mut st = state.write();
            for log in aux_logs {
                push_bounded(&mut st.logs, log, MAX_LOG_LINES);
            }
            for tr in aux_traces {
                push_bounded(&mut st.trace_events, tr, MAX_TRACE_EVENTS);
            }
        }
    }
}

fn push_bounded<T>(deque: &mut VecDeque<T>, item: T, max_len: usize) {
    if deque.len() >= max_len {
        deque.pop_front();
    }
    deque.push_back(item);
}

/// Returns a stable dynamic VariableId for a parsed channel name, enforcing a global
/// channel-count and name-length budget so noisy UART/RTT data cannot OOM the app.
fn ensure_dynamic_channel(
    st: &mut PipelineState,
    raw_name: &str,
    next_id: &mut u32,
    warned: &mut bool,
    host_now_s: f64,
) -> Option<VariableId> {
    let clean: String = raw_name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DYNAMIC_NAME_LEN)
        .collect();
    if clean.is_empty() {
        return None;
    }
    if let Some(id) = st.dynamic_channels.get(&clean) {
        return Some(*id);
    }
    if st.dynamic_channels.len() >= MAX_DYNAMIC_CHANNELS {
        if !*warned {
            *warned = true;
            push_bounded(
                &mut st.logs,
                TerminalLine {
                    timestamp_s: host_now_s,
                    source: "Protocol".into(),
                    text: format!(
                        "[WARN] Dynamic channel limit ({MAX_DYNAMIC_CHANNELS}) reached; ignoring '{clean}' and further new names"
                    ),
                },
                MAX_LOG_LINES,
            );
        }
        return None;
    }
    let id = VariableId(*next_id);
    *next_id = next_id.wrapping_add(1);
    if *next_id < 10_000 {
        *next_id = 10_000;
    }
    st.dynamic_channels.insert(clean, id);
    Some(id)
}

/// Feeds one dynamically decoded sample to the trigger engine only when a dynamic channel
/// is explicitly its source. Each sample carries its own stored timestamp (never a batch-wide
/// last timestamp), so multi-sample text lines / binary frames cannot collapse trigger timing.
fn feed_dynamic_sample_to_trigger(
    trigger_engine: &mut TriggerEngine,
    st: &mut PipelineState,
    enabled: bool,
    device_timestamp_us: Option<u64>,
    stored_t: f64,
    sample: SamplePoint,
) {
    if !enabled {
        return;
    }
    let batch = SampleBatch {
        timestamp_s: stored_t,
        device_timestamp_us,
        samples: vec![sample],
    };
    if trigger_engine.process_batch(&batch) {
        st.trigger_snapshot = trigger_engine.latest_snapshot().cloned();
    }
}

#[derive(Default)]
struct DeviceClock {
    offset: f64,
    last_raw_s: f64,
    last_mapped_s: f64,
}

/// Normalizes device-originated timestamps to the host session timeline on first sight,
/// keeping SWD host-time channels and UART/RTT device-time channels in one plot window.
/// Subsequent samples preserve spacing via the stored offset; a backwards device reset
/// re-anchors to host arrival time, and duplicates advance by only one microsecond.
/// Host-arrival timestamps are never clamped backwards (a chunk may contain many lines).
fn map_dynamic_timestamp(
    clocks: &mut HashMap<VariableId, DeviceClock>,
    id: VariableId,
    ts_s: f64,
    device_timestamp: bool,
    host_now_s: f64,
) -> f64 {
    let now = if host_now_s.is_finite() {
        host_now_s.max(0.0)
    } else {
        0.0
    };
    if device_timestamp && ts_s.is_finite() {
        if let Some(clock) = clocks.get_mut(&id) {
            if ts_s < clock.last_raw_s {
                clock.offset = now - ts_s;
            }
            let mut mapped = ts_s + clock.offset;
            if !mapped.is_finite() || mapped <= clock.last_mapped_s {
                let base = if mapped.is_finite() {
                    mapped
                } else {
                    clock.last_mapped_s
                };
                clock.offset += (clock.last_mapped_s + 1e-6) - base;
                mapped = clock.last_mapped_s + 1e-6;
            }
            clock.last_raw_s = ts_s;
            clock.last_mapped_s = mapped;
            mapped
        } else {
            clocks.insert(
                id,
                DeviceClock {
                    offset: now - ts_s,
                    last_raw_s: ts_s,
                    last_mapped_s: now,
                },
            );
            now
        }
    } else if ts_s.is_finite() && ts_s >= 0.0 {
        ts_s
    } else {
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_channels_are_bounded_and_long_names_are_clamped() {
        let mut st = PipelineState::default();
        let mut next_id = 10_000u32;
        let mut warned = false;
        for i in 0..MAX_DYNAMIC_CHANNELS {
            let name = format!("sig_{i}");
            assert!(
                ensure_dynamic_channel(&mut st, &name, &mut next_id, &mut warned, 1.0).is_some()
            );
        }
        assert_eq!(st.dynamic_channels.len(), MAX_DYNAMIC_CHANNELS);
        assert!(
            ensure_dynamic_channel(&mut st, "overflow_sig", &mut next_id, &mut warned, 1.0)
                .is_none()
        );
        assert!(warned);
        assert_eq!(
            st.logs
                .iter()
                .filter(|l| l.text.contains("Dynamic channel limit"))
                .count(),
            1
        );
        // Existing channels remain addressable even after the cap is reached.
        assert_eq!(
            ensure_dynamic_channel(&mut st, "sig_0", &mut next_id, &mut warned, 1.0),
            Some(VariableId(10_000))
        );

        let mut st2 = PipelineState::default();
        let mut next2 = 10_000u32;
        let mut warned2 = false;
        let long = "x".repeat(MAX_DYNAMIC_NAME_LEN + 50);
        let id1 = ensure_dynamic_channel(&mut st2, &long, &mut next2, &mut warned2, 1.0).unwrap();
        let id2 = ensure_dynamic_channel(&mut st2, &long, &mut next2, &mut warned2, 1.0).unwrap();
        assert_eq!(id1, id2);
        assert_eq!(st2.dynamic_channels.len(), 1);
        assert!(
            st2.dynamic_channels.keys().next().unwrap().chars().count() == MAX_DYNAMIC_NAME_LEN
        );
    }

    #[test]
    fn device_timestamps_are_mapped_once_to_host_timeline() {
        let mut offsets = HashMap::new();
        let id = VariableId(10_000);
        let first = map_dynamic_timestamp(&mut offsets, id, 5.0, true, 100.0);
        assert!((first - 100.0).abs() < 1e-9);
        let second = map_dynamic_timestamp(&mut offsets, id, 6.25, true, 503.0);
        assert!((second - 101.25).abs() < 1e-9);
        assert_eq!(offsets.len(), 1);

        let other = VariableId(10_001);
        let other_first = map_dynamic_timestamp(&mut offsets, other, 50.0, true, 200.0);
        assert!((other_first - 200.0).abs() < 1e-9);
        assert!(
            (map_dynamic_timestamp(&mut offsets, other, 50.5, true, 201.0) - 200.5).abs() < 1e-9
        );

        // Arrival-time samples are kept on the host timeline without backwards clamping.
        assert_eq!(
            map_dynamic_timestamp(&mut offsets, id, 90.0, false, 105.0),
            90.0
        );
        assert_eq!(
            map_dynamic_timestamp(&mut offsets, id, 500.0, false, 105.0),
            500.0
        );

        // Device timer reset re-anchors to host arrival time and preserves post-reset spacing.
        let reset = map_dynamic_timestamp(&mut offsets, id, 0.0, true, 504.0);
        assert!((reset - 504.0).abs() < 1e-9, "reset mapped to {reset}");
        let after = map_dynamic_timestamp(&mut offsets, id, 0.25, true, 504.2);
        assert!(
            (after - 504.25).abs() < 1e-9,
            "post-reset mapped to {after}"
        );
        // Duplicate raw timestamps advance by only one microsecond.
        let dup = map_dynamic_timestamp(&mut offsets, id, 0.25, true, 504.21);
        assert!(
            (dup - after - 1e-6).abs() < 1e-9,
            "duplicate mapped to {dup}"
        );
    }
}
