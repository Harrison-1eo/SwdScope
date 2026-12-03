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
    DEFAULT_CHANNEL_CAPACITY, TimeSeriesStore, TriggerEngine, TriggerSnapshot, TriggerState,
    lttb_downsample_buffer,
};
use swdscope_transport::AuxEvent;

const MAX_LOG_LINES: usize = 2000;
const MAX_FRAME_RECORDS: usize = 500;
const MAX_TRACE_EVENTS: usize = 20_000;

/// Commands sent from UI Thread -> Pipeline Worker Thread (Thread 2).
#[derive(Debug, Clone)]
pub enum PipelineCmd {
    UpdateTrigger {
        config: TriggerConfig,
        source_id: Option<VariableId>,
    },
    RearmTrigger,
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
                    st.trigger_snapshot = trigger_engine.latest_snapshot().cloned();
                }
                PipelineCmd::RearmTrigger => {
                    trigger_engine.rearm();
                    let mut st = state.write();
                    st.trigger_state = trigger_engine.state();
                }
                PipelineCmd::ClearBuffers => {
                    let mut st = state.write();
                    st.store.clear_all();
                    st.trigger_snapshot = None;
                    trigger_engine.rearm();
                    st.trigger_state = trigger_engine.state();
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
                                let mut dyn_batch = SampleBatch {
                                    timestamp_s: host_now_s,
                                    device_timestamp_us: None,
                                    samples: Vec::with_capacity(samples.len()),
                                };
                                for s in samples {
                                    let var_id =
                                        *st.dynamic_channels.entry(s.name).or_insert_with(|| {
                                            let id = VariableId(next_dynamic_id);
                                            next_dynamic_id += 1;
                                            id
                                        });
                                    st.store.push_scalar(var_id, s.timestamp_s, s.value);
                                    dyn_batch.timestamp_s = s.timestamp_s;
                                    dyn_batch.samples.push(SamplePoint {
                                        var_id,
                                        value: s.value,
                                        raw: ScalarValue::Float(s.value),
                                    });
                                }
                                if !dyn_batch.samples.is_empty()
                                    && trigger_engine.process_batch(&dyn_batch)
                                {
                                    st.trigger_snapshot = trigger_engine.latest_snapshot().cloned();
                                }
                                st.trigger_state = trigger_engine.state();
                            }
                        }
                    }
                }
                PipelineCmd::SetBinaryProtocol(cfg_opt) => {
                    binary_decoder = cfg_opt.and_then(|c| BinaryFrameDecoder::new(c).ok());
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
                            let mut dyn_batch = SampleBatch {
                                timestamp_s: frame.timestamp_s,
                                device_timestamp_us: frame.device_timestamp_us,
                                samples: Vec::with_capacity(frame.signals.len()),
                            };
                            for (name, val, _) in frame.signals {
                                let var_id =
                                    *st.dynamic_channels.entry(name).or_insert_with(|| {
                                        let id = VariableId(next_dynamic_id);
                                        next_dynamic_id += 1;
                                        id
                                    });
                                st.store.push_scalar(var_id, frame.timestamp_s, val);
                                dyn_batch.samples.push(SamplePoint {
                                    var_id,
                                    value: val,
                                    raw: ScalarValue::Float(val),
                                });
                            }
                            if trigger_engine.process_batch(&dyn_batch) {
                                st.trigger_snapshot = trigger_engine.latest_snapshot().cloned();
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
                                    for s in samples {
                                        let var_id = *st
                                            .dynamic_channels
                                            .entry(s.name)
                                            .or_insert_with(|| {
                                                let id = VariableId(next_dynamic_id);
                                                next_dynamic_id += 1;
                                                id
                                            });
                                        st.store.push_scalar(var_id, s.timestamp_s, s.value);
                                    }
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
                                    for (ch_idx, val) in values.into_iter().enumerate() {
                                        let name = format!("rtt_ch1[{ch_idx}]");
                                        let var_id =
                                            *st.dynamic_channels.entry(name).or_insert_with(|| {
                                                let id = VariableId(next_dynamic_id);
                                                next_dynamic_id += 1;
                                                id
                                            });
                                        st.store.push_scalar(var_id, ts_s, val as f64);
                                    }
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
