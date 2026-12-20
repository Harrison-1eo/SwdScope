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
    BinaryFrameDecoder, DecodedBinaryFrame, ProtocolStats, TargetSdkDecoder, TargetSdkPacket,
    TextOutput, TextStreamDecoder,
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
/// Ambiguous wrap-boundary frames are held by the protocol decoders for lookahead.
/// Release them only after a quiet period so a normal next frame can confirm them first.
const PENDING_FLUSH_GRACE_S: f64 = 1.25;

/// Commands sent from UI Thread -> Pipeline Worker Thread (Thread 2).
#[derive(Debug, Clone)]
pub enum PipelineCmd {
    UpdateTrigger {
        config: TriggerConfig,
        source_id: Option<VariableId>,
    },
    RearmTrigger,
    /// Stop accepting batches/UART bytes into buffers without tearing down workers.
    SetPaused(bool),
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
    pub paused: bool,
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
    pub protocol_framing_errors: u64,
    pub protocol_bytes_discarded: u64,
    pub sdk_packets_ok: u64,
    pub sdk_crc_errors: u64,
    pub sdk_seq_drops: u64,
    /// Number of oldest entries evicted from each bounded history since the last clear.
    pub logs_dropped_total: u64,
    /// Monotonic generation for the bounded log ring (push eviction or clear).
    /// UI filter caches can reuse derived previews without rescanning unchanged lines.
    pub logs_revision: u64,
    pub raw_frames_dropped_total: u64,
    pub trace_events_dropped_total: u64,
    /// New dynamic channel names rejected because the 32-channel cap was reached.
    pub dynamic_channels_rejected: u64,
    /// Monotonic count of completed ClearBuffers commands. The desktop uses
    /// this acknowledgement to delay restoring dynamic protocol selectors
    /// until the old variable ids have actually been released.
    pub clear_generation: u64,
    /// Unique identity for this PipelineState instance. Clear acknowledgements
    /// are scoped to it so a marker from a torn-down pipeline cannot block a
    /// replacement pipeline whose generation counter starts at zero.
    pub instance_id: u64,
}

impl Default for PipelineState {
    fn default() -> Self {
        Self {
            paused: false,
            store: TimeSeriesStore::with_channel_capacity(DEFAULT_CHANNEL_CAPACITY),
            trigger_state: TriggerState::Armed,
            trigger_snapshot: None,
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            raw_frames: VecDeque::with_capacity(MAX_FRAME_RECORDS),
            trace_events: VecDeque::with_capacity(MAX_TRACE_EVENTS),
            dynamic_channels: HashMap::new(),
            protocol_frames_ok: 0,
            protocol_crc_errors: 0,
            protocol_framing_errors: 0,
            protocol_bytes_discarded: 0,
            sdk_packets_ok: 0,
            sdk_crc_errors: 0,
            sdk_seq_drops: 0,
            logs_dropped_total: 0,
            logs_revision: 0,
            raw_frames_dropped_total: 0,
            trace_events_dropped_total: 0,
            dynamic_channels_rejected: 0,
            clear_generation: 0,
            instance_id: {
                static NEXT_PIPELINE_INSTANCE_ID: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                NEXT_PIPELINE_INSTANCE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
        }
    }
}

impl PipelineState {
    fn push_log(&mut self, line: TerminalLine) {
        self.logs_revision = self.logs_revision.wrapping_add(1);
        if push_bounded(&mut self.logs, line, MAX_LOG_LINES) {
            self.logs_dropped_total = self.logs_dropped_total.saturating_add(1);
        }
    }

    fn push_raw_frame(&mut self, frame: RawFrameRecord) {
        if push_bounded(&mut self.raw_frames, frame, MAX_FRAME_RECORDS) {
            self.raw_frames_dropped_total = self.raw_frames_dropped_total.saturating_add(1);
        }
    }

    fn push_trace(&mut self, event: TraceEvent) {
        if push_bounded(&mut self.trace_events, event, MAX_TRACE_EVENTS) {
            self.trace_events_dropped_total = self.trace_events_dropped_total.saturating_add(1);
        }
    }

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
        Self::spawn_with_initial_paused(
            batch_rx,
            aux_rx,
            initial_trigger,
            initial_trigger_source,
            false,
        )
    }

    /// Spawns Thread 2 already in the STOP state. The shared state publishes
    /// `paused = true` before the thread starts and the first loop iteration
    /// discards pre-pause batches/aux telemetry instead of ingesting them.
    pub fn spawn_with_initial_paused(
        batch_rx: Receiver<SampleBatch>,
        aux_rx: Receiver<AuxEvent>,
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
        initial_paused: bool,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(
            Some(batch_rx),
            Some(aux_rx),
            initial_trigger,
            initial_trigger_source,
            initial_paused,
        )
    }

    /// Spawns Thread 2 in standalone mode (for UART / Teleplot / YAML Binary Protocol without SWD!).
    pub fn spawn_standalone(
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
    ) -> std::io::Result<Self> {
        Self::spawn_standalone_with_initial_paused(initial_trigger, initial_trigger_source, false)
    }

    pub fn spawn_standalone_with_initial_paused(
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
        initial_paused: bool,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(
            None,
            None,
            initial_trigger,
            initial_trigger_source,
            initial_paused,
        )
    }

    fn spawn_inner(
        batch_rx: Option<Receiver<SampleBatch>>,
        aux_rx: Option<Receiver<AuxEvent>>,
        initial_trigger: TriggerConfig,
        initial_trigger_source: Option<VariableId>,
        initial_paused: bool,
    ) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = unbounded::<PipelineCmd>();
        let state = Arc::new(RwLock::new(PipelineState::default()));
        state.write().paused = initial_paused;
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
                    initial_paused,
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

    /// Current queued command/injection depth. The UI uses this as a cheap backpressure
    /// signal for serial input so a slow decoder cannot grow the command queue without bound.
    pub fn pending_len(&self) -> usize {
        self.cmd_tx.len()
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

#[allow(clippy::too_many_arguments)]
fn pipeline_loop(
    mut batch_rx: Option<Receiver<SampleBatch>>,
    mut aux_rx: Option<Receiver<AuxEvent>>,
    cmd_rx: Receiver<PipelineCmd>,
    state: Arc<RwLock<PipelineState>>,
    initial_trigger: TriggerConfig,
    initial_trigger_source: Option<VariableId>,
    stop_flag: Arc<AtomicBool>,
    initial_paused: bool,
) {
    let session_start = Instant::now();
    let mut trigger_engine = TriggerEngine::new(initial_trigger, initial_trigger_source);
    // Text decoders are kept per input source. Sharing one decoder let the
    // synthetic timestamp cursor of one source advance another source's clock
    // (and mixed partial lines/CSV schemas between unrelated streams).
    let mut text_sources: HashMap<String, TextSource> = HashMap::new();
    let mut binary_decoder: Option<BinaryFrameDecoder> = None;
    let mut target_sdk_decoder = TargetSdkDecoder::new();
    let mut next_dynamic_id: u32 = 10_000;
    let mut dynamic_clock_offsets = StreamDeviceClock::default();
    let mut binary_stats_base = ProtocolStats::default();
    let mut sdk_stats_base = (0u64, 0u64, 0u64);
    let mut dynamic_limit_warned = false;
    let mut last_binary_feed_s: Option<f64> = None;
    let mut last_binary_host_ts_s: f64 = 0.0;
    let mut binary_baudrate: u32 = 115_200;
    let mut last_sdk_feed_s: Option<f64> = None;

    let mut pending_batches: Vec<SampleBatch> = Vec::with_capacity(256);
    let mut paused = initial_paused;

    while !stop_flag.load(Ordering::Relaxed) {
        let host_now_s = session_start.elapsed().as_secs_f64();
        let mut aux_traces = Vec::new();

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
                PipelineCmd::SetPaused(value) => {
                    paused = value;
                    state.write().paused = paused;
                }
                PipelineCmd::RemoveChannel(id) => {
                    trigger_engine.remove_channel(id);
                    let mut st = state.write();
                    st.store.remove_channel(id);
                    st.dynamic_channels.retain(|_, v| *v != id);
                    if let Some(snapshot) = st.trigger_snapshot.as_mut() {
                        snapshot.channels.remove(&id);
                    }
                }
                PipelineCmd::ClearBuffers => {
                    let mut st = state.write();
                    st.clear_generation = st.clear_generation.wrapping_add(1);
                    let old_dynamic_ids: Vec<VariableId> =
                        st.dynamic_channels.values().copied().collect();
                    for id in old_dynamic_ids {
                        // `TimeSeriesStore::clear_all` only clears the ring contents; removing
                        // the channel itself frees its fixed-capacity allocation so repeated
                        // Clear + rediscovery cannot accumulate invisible buffers forever.
                        st.store.remove_channel(id);
                        trigger_engine.remove_channel(id);
                    }
                    st.store.clear_all();
                    st.raw_frames.clear();
                    st.raw_frames_dropped_total = 0;
                    // Dynamic channels are discovered from the stream, not configured by
                    // the user. Releasing them on Clear/STOP lets long-running UART sessions
                    // reuse the 32-channel budget after a device reset or protocol epoch.
                    st.dynamic_channels.clear();
                    st.dynamic_channels_rejected = 0;
                    st.trigger_snapshot = None;
                    if trigger_engine
                        .source_id()
                        .is_some_and(|id| id.0 >= DYNAMIC_ID_START)
                    {
                        let mut config = trigger_engine.config().clone();
                        config.source_path = None;
                        config.enabled = false;
                        trigger_engine.update_config(config, None);
                    }
                    trigger_engine.rearm();
                    st.trigger_state = trigger_engine.state();
                    dynamic_clock_offsets.reset();
                    // Drop bytes that were still waiting for a host window, but keep
                    // each decoder's synthetic watermark: the decoder itself keeps
                    // its last synthetic timestamp across Clear, and a fresh
                    // [now-0.25, now] window could otherwise make it step 1us/line
                    // into the future. `last_feed_end_s` stays the upper bound.
                    // Clear also drops any partial (not-yet-newline-terminated)
                    // line from every decoder so old half-lines can never be
                    // concatenated with new data after a clear. The CSV schema
                    // and synthetic watermark intentionally survive Clear.
                    for src in text_sources.values_mut() {
                        src.pending.clear();
                        src.decoder.discard_partial_line();
                    }
                    last_binary_feed_s = None;
                    last_sdk_feed_s = None;
                    last_binary_host_ts_s = 0.0;
                    dynamic_limit_warned = false;
                    if let Some(dec) = binary_decoder.as_mut() {
                        dec.reset_timing();
                        binary_stats_base = dec.stats().clone();
                    }
                    target_sdk_decoder.reset_timing();
                    sdk_stats_base = (
                        target_sdk_decoder.packets_ok,
                        target_sdk_decoder.crc_errors,
                        target_sdk_decoder.seq_drops,
                    );
                    st.protocol_frames_ok = 0;
                    st.protocol_crc_errors = 0;
                    st.protocol_framing_errors = 0;
                    st.protocol_bytes_discarded = 0;
                    st.sdk_packets_ok = 0;
                    st.sdk_crc_errors = 0;
                    st.sdk_seq_drops = 0;
                }
                PipelineCmd::ClearLogs => {
                    let mut st = state.write();
                    st.logs.clear();
                    st.logs_dropped_total = 0;
                    st.logs_revision = st.logs_revision.wrapping_add(1);
                }
                PipelineCmd::ClearTraces => {
                    let mut st = state.write();
                    st.trace_events.clear();
                    st.trace_events_dropped_total = 0;
                }
                PipelineCmd::InjectTextBytes { source, bytes } => {
                    if paused {
                        continue;
                    }
                    text_sources
                        .entry(source)
                        .or_insert_with(TextSource::new)
                        .pending
                        .extend_from_slice(&bytes);
                }
                PipelineCmd::SetBinaryProtocol(cfg_opt) => {
                    last_binary_feed_s = None;
                    last_binary_host_ts_s = 0.0;
                    // A protocol switch starts a fresh SDK decoder and counter
                    // baseline; previously cumulative decoder counters leaked
                    // into the next protocol/session and Clear was required.
                    target_sdk_decoder = TargetSdkDecoder::new();
                    last_sdk_feed_s = None;
                    binary_baudrate = cfg_opt
                        .as_ref()
                        .map(|c| c.transport.baudrate)
                        .unwrap_or(115_200);
                    binary_decoder = match cfg_opt {
                        Some(c) => match BinaryFrameDecoder::new(c) {
                            Ok(d) => Some(d),
                            Err(e) => {
                                let mut st = state.write();
                                st.push_log(TerminalLine {
                                    timestamp_s: host_now_s,
                                    source: "Protocol".into(),
                                    text: format!("[WARN] Failed to load binary protocol: {e}"),
                                });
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
                        trigger_engine.remove_channel(id);
                    }
                    st.dynamic_channels.clear();
                    // Raw frames and a frozen capture belong to the previous
                    // decoder/session; leaving them visible after switching is
                    // indistinguishable from data produced by the new protocol.
                    st.raw_frames.clear();
                    st.raw_frames_dropped_total = 0;
                    st.trigger_snapshot = None;
                    if trigger_engine
                        .source_id()
                        .is_some_and(|id| id.0 >= DYNAMIC_ID_START)
                    {
                        let mut config = trigger_engine.config().clone();
                        config.source_path = None;
                        config.enabled = false;
                        trigger_engine.update_config(config, None);
                    }
                    trigger_engine.rearm();
                    st.trigger_state = trigger_engine.state();
                    st.protocol_frames_ok = 0;
                    st.protocol_crc_errors = 0;
                    st.protocol_framing_errors = 0;
                    st.protocol_bytes_discarded = 0;
                    st.dynamic_channels_rejected = 0;
                    // Publish zeros immediately even if the new protocol never
                    // carries another SDK packet (or is plain text/UART).
                    st.sdk_packets_ok = 0;
                    st.sdk_crc_errors = 0;
                    st.sdk_seq_drops = 0;
                    dynamic_clock_offsets.reset();
                    // A protocol switch starts a new text schema; rows from the new
                    // protocol must not be parsed as the previous CSV header's columns.
                    // Fresh decoders also reset the per-source synthetic cursors.
                    text_sources.clear();
                    binary_stats_base = ProtocolStats::default();
                    sdk_stats_base = (0, 0, 0);
                    dynamic_limit_warned = false;
                }
                PipelineCmd::InjectBinaryBytes(bytes) => {
                    if paused {
                        continue;
                    }
                    if let Some(dec) = binary_decoder.as_mut() {
                        let frames = dec.feed_bytes(&bytes, host_now_s);
                        if !bytes.is_empty() {
                            last_binary_feed_s = Some(host_now_s);
                        }
                        let mut st = state.write();
                        publish_binary_stats(dec, &mut st, &binary_stats_base);
                        ingest_binary_frames(
                            frames,
                            host_now_s,
                            &mut st,
                            &mut trigger_engine,
                            &mut dynamic_clock_offsets,
                            &mut next_dynamic_id,
                            &mut dynamic_limit_warned,
                            &mut last_binary_host_ts_s,
                            binary_baudrate,
                        );
                    }
                }
            }
        }

        if paused {
            // Discard anything that accumulated while paused so resuming does not
            // replay stale samples/logs or trigger old UART bytes.
            if let Some(rx) = &batch_rx {
                while rx.try_recv().is_ok() {}
            }
            if let Some(rx) = &aux_rx {
                while let Ok(event) = rx.try_recv() {
                    // Session invalidation is not telemetry: it must still reset decoder
                    // timing even if the reconnect happened while acquisition was paused.
                    match event {
                        AuxEvent::SessionReset => reset_decoders_for_new_session(
                            &mut target_sdk_decoder,
                            &mut binary_decoder,
                            &mut dynamic_clock_offsets,
                            &mut text_sources,
                        ),
                        AuxEvent::SdkChunkGap => reset_stream_decoders_for_gap(
                            &mut target_sdk_decoder,
                            &mut binary_decoder,
                            &mut dynamic_clock_offsets,
                        ),
                        _ => {}
                    }
                }
            }
            // Pending wrap-boundary lookahead belongs to discarded data while paused.
            // `discard_pending` is side-effect free: unlike flush it must not commit
            // epochs, clock anchors or sequence watermarks for discarded frames.
            target_sdk_decoder.discard_pending();
            last_sdk_feed_s = None;
            if let Some(dec) = binary_decoder.as_mut() {
                dec.discard_pending();
            }
            // Never replay text bytes that were waiting for host time while paused,
            // and drop any half-line already inside a decoder's line buffer: STOP
            // followed by RUN must not concatenate pre-pause bytes with new UART/RTT
            // bytes into one phantom sample/log. The CSV schema and synthetic
            // watermark intentionally survive Pause.
            for src in text_sources.values_mut() {
                src.pending.clear();
                src.decoder.discard_partial_line();
            }
            last_binary_feed_s = None;
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        if host_now_s.is_finite()
            && let Some(dec) = binary_decoder.as_mut()
            && let Some(last) = last_binary_feed_s
            && host_now_s - last >= PENDING_FLUSH_GRACE_S
        {
            let frames = dec.flush_pending(host_now_s);
            last_binary_feed_s = None;
            if !frames.is_empty() {
                let mut st = state.write();
                publish_binary_stats(dec, &mut st, &binary_stats_base);
                ingest_binary_frames(
                    frames,
                    host_now_s,
                    &mut st,
                    &mut trigger_engine,
                    &mut dynamic_clock_offsets,
                    &mut next_dynamic_id,
                    &mut dynamic_limit_warned,
                    &mut last_binary_host_ts_s,
                    binary_baudrate,
                );
            }
        }
        // Idle-time continuation for a throttled CRC resync backlog: feed a
        // zero-byte time tick so retained candidates can consume bounded idle
        // work tokens and emit a valid frame even after the UART goes quiet.
        if host_now_s.is_finite()
            && let Some(dec) = binary_decoder.as_mut()
        {
            let frames = dec.poll_idle(host_now_s);
            if !frames.is_empty() {
                // Idle work recovered frames without new UART bytes. Re-arm the grace
                // timer so a deferred/ambiguous frame released from this path cannot
                // remain hidden forever waiting for a next byte that never arrives.
                last_binary_feed_s = Some(host_now_s);
                let mut st = state.write();
                publish_binary_stats(dec, &mut st, &binary_stats_base);
                ingest_binary_frames(
                    frames,
                    host_now_s,
                    &mut st,
                    &mut trigger_engine,
                    &mut dynamic_clock_offsets,
                    &mut next_dynamic_id,
                    &mut dynamic_limit_warned,
                    &mut last_binary_host_ts_s,
                    binary_baudrate,
                );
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
        if let Some(rx) = &aux_rx {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(AuxEvent::Log(line)) => {
                        let mut raw = line.text.into_bytes();
                        raw.push(b'\n');
                        text_sources
                            .entry(line.source)
                            .or_insert_with(TextSource::new)
                            .pending
                            .extend_from_slice(&raw);
                    }
                    Ok(AuxEvent::Trace(t)) => aux_traces.push(t),
                    Ok(AuxEvent::SessionReset) => {
                        // Probe/target reconnect means the device clock and C SDK sequence
                        // restarted. Reset unwrap state and dynamic-clock offsets together
                        // so delayed bytes from before the reconnect cannot poison the new
                        // epoch with phantom wraps/drops.
                        reset_decoders_for_new_session(
                            &mut target_sdk_decoder,
                            &mut binary_decoder,
                            &mut dynamic_clock_offsets,
                            &mut text_sources,
                        );
                    }
                    Ok(AuxEvent::SdkChunkGap) => {
                        // Only the SDK stream lost a chunk. Reset SDK/binary timing and
                        // dynamic clock offsets, but keep every RTT/UART text decoder's
                        // CSV schema, partial line and pending bytes intact.
                        reset_stream_decoders_for_gap(
                            &mut target_sdk_decoder,
                            &mut binary_decoder,
                            &mut dynamic_clock_offsets,
                        );
                    }
                    Ok(AuxEvent::TargetSdkBytes(bytes)) => {
                        let packets = target_sdk_decoder.feed_bytes_at(&bytes, Some(host_now_s));
                        if !bytes.is_empty() {
                            last_sdk_feed_s = Some(host_now_s);
                        }
                        {
                            let mut st = state.write();
                            publish_sdk_stats(&target_sdk_decoder, &mut st, sdk_stats_base);
                        }
                        ingest_sdk_packets(
                            packets,
                            host_now_s,
                            state.as_ref(),
                            &mut trigger_engine,
                            &mut dynamic_clock_offsets,
                            &mut next_dynamic_id,
                            &mut dynamic_limit_warned,
                            &mut aux_traces,
                        );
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
        if host_now_s.is_finite()
            && let Some(last) = last_sdk_feed_s
            && host_now_s - last >= PENDING_FLUSH_GRACE_S
        {
            // A wrap-boundary frame may be waiting for a following frame to decide its
            // epoch. Release it after a quiet period (or a single-event restart would
            // remain invisible forever).
            let packets = target_sdk_decoder.flush_pending(Some(host_now_s));
            last_sdk_feed_s = None;
            if !packets.is_empty() {
                {
                    let mut st = state.write();
                    publish_sdk_stats(&target_sdk_decoder, &mut st, sdk_stats_base);
                }
                ingest_sdk_packets(
                    packets,
                    host_now_s,
                    state.as_ref(),
                    &mut trigger_engine,
                    &mut dynamic_clock_offsets,
                    &mut next_dynamic_id,
                    &mut dynamic_limit_warned,
                    &mut aux_traces,
                );
            }
        }

        // Flush every source once per outer tick using this tick's real host
        // timestamp. Bytes from rapid injection pumps or RTT lines that share a
        // tick are coalesced behind the same source decoder, so the parser spreads
        // timestamp-less rows over the actual host window instead of falling back
        // to its uncapped 1us/line step. Sources that have not accumulated enough
        // host time for a dense batch keep their tail buffered for the next tick.
        let mut text_sources_order: Vec<String> = text_sources.keys().cloned().collect();
        text_sources_order.sort();
        let mut text_batches: Vec<(String, Vec<TextOutput>)> = Vec::new();
        for source in text_sources_order {
            if let Some(src) = text_sources.get_mut(&source) {
                let outputs = pump_text_source(src, host_now_s);
                if !outputs.is_empty() {
                    text_batches.push((source, outputs));
                }
            }
        }
        // Target SDK has the same bounded CRC resync budget as Binary. Retry a
        // retained tail only after the stream has been quiet long enough for
        // SessionReset/SdkChunkGap markers (already applied above) to win. This
        // avoids emitting an old-session tail into a freshly reset session.
        const SDK_IDLE_RETRY_AFTER_S: f64 = 0.010;
        if host_now_s.is_finite()
            && last_sdk_feed_s.is_some_and(|last| host_now_s - last >= SDK_IDLE_RETRY_AFTER_S)
        {
            let packets = target_sdk_decoder.poll_idle_at(Some(host_now_s));
            {
                let mut st = state.write();
                publish_sdk_stats(&target_sdk_decoder, &mut st, sdk_stats_base);
            }
            if !packets.is_empty() {
                last_sdk_feed_s = Some(host_now_s);
                ingest_sdk_packets(
                    packets,
                    host_now_s,
                    state.as_ref(),
                    &mut trigger_engine,
                    &mut dynamic_clock_offsets,
                    &mut next_dynamic_id,
                    &mut dynamic_limit_warned,
                    &mut aux_traces,
                );
            }
        }
        if !text_batches.is_empty() {
            let mut st = state.write();
            for (source, outputs) in text_batches {
                apply_text_outputs(
                    outputs,
                    &source,
                    host_now_s,
                    &mut st,
                    &mut trigger_engine,
                    &mut dynamic_clock_offsets,
                    &mut next_dynamic_id,
                    &mut dynamic_limit_warned,
                );
            }
        }
        if !aux_traces.is_empty() {
            let mut st = state.write();
            for tr in aux_traces {
                st.push_trace(tr);
            }
        }
    }
}

fn publish_binary_stats(dec: &BinaryFrameDecoder, st: &mut PipelineState, base: &ProtocolStats) {
    let stats = dec.stats();
    st.protocol_frames_ok = stats.frames_ok.saturating_sub(base.frames_ok);
    st.protocol_crc_errors = stats.crc_errors.saturating_sub(base.crc_errors);
    st.protocol_framing_errors = stats.framing_errors.saturating_sub(base.framing_errors);
    st.protocol_bytes_discarded = stats.bytes_discarded.saturating_sub(base.bytes_discarded);
}

fn publish_sdk_stats(dec: &TargetSdkDecoder, st: &mut PipelineState, base: (u64, u64, u64)) {
    st.sdk_packets_ok = dec.packets_ok.saturating_sub(base.0);
    st.sdk_crc_errors = dec.crc_errors.saturating_sub(base.1);
    st.sdk_seq_drops = dec.seq_drops.saturating_sub(base.2);
}

fn push_bounded<T>(deque: &mut VecDeque<T>, item: T, max_len: usize) -> bool {
    let mut dropped = false;
    if deque.len() >= max_len {
        deque.pop_front();
        dropped = true;
    }
    deque.push_back(item);
    dropped
}

/// Host arrival window for one decoded text pump, including the very first pump.
/// The previous *stored* timestamp (rather than the previous arrival wall time)
/// keeps the next pump strictly after the first one even when the parser had to
/// advance synthetic lines by a few microseconds. An idle source is capped so a
/// fresh burst is not stretched over seconds of silence.
fn text_feed_window_start(host_now_s: f64, last_feed_s: Option<f64>) -> f64 {
    let now = if host_now_s.is_finite() {
        host_now_s.max(0.0)
    } else {
        0.0
    };
    let previous = last_feed_s
        .filter(|last| last.is_finite())
        .map(|last| last.max(0.0))
        .unwrap_or(0.0);
    previous.max(now - MAX_TEXT_FEED_WINDOW_S).min(now)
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
    let normalized: String = raw_name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if normalized.is_empty() {
        return None;
    }
    // Truncating long names by prefix alone merges distinct signals. Preserve a stable
    // hash suffix so two long names sharing the same first 128 bytes remain separate.
    let clean = if normalized.chars().count() > MAX_DYNAMIC_NAME_LEN {
        let prefix: String = normalized.chars().take(MAX_DYNAMIC_NAME_LEN - 9).collect();
        let hash = fnv1a_64(normalized.as_bytes());
        format!("{prefix}#{:08x}", hash as u32)
    } else {
        normalized
    };
    if let Some(id) = st.dynamic_channels.get(&clean) {
        return Some(*id);
    }
    if st.dynamic_channels.len() >= MAX_DYNAMIC_CHANNELS {
        st.dynamic_channels_rejected = st.dynamic_channels_rejected.saturating_add(1);
        if !*warned {
            *warned = true;
            st.push_log(TerminalLine {
                    timestamp_s: host_now_s,
                    source: "Protocol".into(),
                    text: format!(
                        "[WARN] Dynamic channel limit ({MAX_DYNAMIC_CHANNELS}) reached; ignoring '{clean}' and further new names"
                    ),
                });
        }
        return None;
    }
    let id = VariableId(*next_id);
    *next_id = next_id.wrapping_add(1);
    if *next_id < DYNAMIC_ID_START {
        *next_id = DYNAMIC_ID_START;
    }
    st.dynamic_channels.insert(clean, id);
    Some(id)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Feeds one dynamically decoded sample to the trigger engine. The configured source
/// drives the trigger FSM; every other dynamic channel is ingested as an auxiliary
/// window channel so it appears in aligned pre/post-trigger snapshots without being
/// able to advance or time out the FSM.
fn feed_dynamic_sample_to_trigger(
    trigger_engine: &mut TriggerEngine,
    st: &mut PipelineState,
    _enabled: bool,
    device_timestamp_us: Option<u64>,
    stored_t: f64,
    sample: SamplePoint,
) {
    if trigger_engine.source_id() != Some(sample.var_id) {
        let _ = trigger_engine.ingest_aux_sample(sample.var_id, stored_t, sample.value);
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

const DYNAMIC_ID_START: u32 = 10_000;
/// Maximum host interval over which lines from a single UART pump are distributed.
/// A previously idle source must not stretch a fresh burst across seconds of silence.
const MAX_TEXT_FEED_WINDOW_S: f64 = 0.25;
/// `TextStreamDecoder::next_synthetic_ts` only uses the exact preferred timestamp
/// when it is more than 1ns after the previous synthetic stamp; otherwise it adds
/// its fixed 1us duplicate step. Keep both the window start and adjacent synthetic
/// line positions strictly above that tolerance so a dense batch can never push
/// synthetic timestamps past the real host end of the window.
const MIN_SYNTHETIC_SPACING_S: f64 = 4e-9;
/// Shortest non-empty line that can advance a text decoder's synthetic cursor
/// (for example a three-byte sparse CSV data row). Used to bound how many pending
/// bytes may be fed within one host window.
const MIN_SYNTHETIC_LINE_BYTES: usize = 3;

/// Per-source text decoder plus bytes waiting for enough real host time to be
/// distributed without exceeding the host clock.
struct TextSource {
    decoder: TextStreamDecoder,
    pending: Vec<u8>,
    /// Real host timestamp used as the end of the previous feed window. It is also
    /// a conservative upper bound for that decoder's last synthetic timestamp.
    last_feed_end_s: Option<f64>,
}

impl TextSource {
    fn new() -> Self {
        Self {
            decoder: TextStreamDecoder::new("RTT/UART"),
            pending: Vec::new(),
            last_feed_end_s: None,
        }
    }
}

fn synthetic_window_guard(last_feed_end_s: f64) -> f64 {
    // At large session times f64 spacing is coarser than 1ns, so scale the guard
    // with the magnitude of the timestamp as well.
    (last_feed_end_s.abs() * f64::EPSILON * 8.0).max(MIN_SYNTHETIC_SPACING_S)
}

/// Feeds a bounded prefix of one source's pending text over a strictly positive
/// host window ending at `host_now_s`. Returns empty output (and keeps pending
/// bytes untouched) until enough real host time has elapsed.
fn pump_text_source(src: &mut TextSource, host_now_s: f64) -> Vec<TextOutput> {
    if src.pending.is_empty() || !host_now_s.is_finite() {
        return Vec::new();
    }
    let now = host_now_s.max(0.0);
    let mut start = text_feed_window_start(now, src.last_feed_end_s);
    if let Some(last) = src.last_feed_end_s {
        start = start.max(last + synthetic_window_guard(last));
    }
    if start.is_nan() || start >= now {
        return Vec::new();
    }
    let span = now - start;
    // Adjacent newline positions in the fed chunk are separated by that line's
    // byte length relative to the chunk length. Limiting the chunk size by the
    // shortest possible synthetic line keeps every adjacent preferred timestamp
    // farther apart than the decoder's 1ns tolerance.
    let max_bytes_f = (span / MIN_SYNTHETIC_SPACING_S) * MIN_SYNTHETIC_LINE_BYTES as f64;
    let max_bytes = max_bytes_f.floor().clamp(1.0, src.pending.len() as f64) as usize;
    let search_end = max_bytes.min(src.pending.len());
    let take = match src.pending[..search_end]
        .iter()
        .rposition(|&byte| byte == b'\n')
    {
        Some(pos) => pos + 1,
        None if src.pending.len() <= max_bytes => src.pending.len(),
        None => return Vec::new(),
    };
    if take == 0 {
        return Vec::new();
    }
    let bytes: Vec<u8> = src.pending.drain(..take).collect();
    let outputs = src.decoder.feed_bytes_with_host_window(&bytes, start, now);
    // The decoder's synthetic cursor is now at or below `now`; conservatively
    // anchoring at the window end also covers sparse rows that advanced the
    // cursor without producing a finite sample.
    src.last_feed_end_s = Some(now);
    outputs
}

#[allow(clippy::too_many_arguments)]
fn apply_text_outputs(
    outputs: Vec<TextOutput>,
    source_name: &str,
    host_now_s: f64,
    st: &mut PipelineState,
    trigger_engine: &mut TriggerEngine,
    dynamic_clock_offsets: &mut StreamDeviceClock,
    next_dynamic_id: &mut u32,
    dynamic_limit_warned: &mut bool,
) {
    for item in outputs {
        match item {
            TextOutput::Log(mut line) => {
                line.source = source_name.to_string();
                st.push_log(line);
            }
            TextOutput::Samples(samples) => {
                let dynamic_trigger_enabled = trigger_engine
                    .source_id()
                    .is_some_and(|id| id.0 >= DYNAMIC_ID_START);
                // Resolve channels first so a rejected row (dynamic-channel cap)
                // does not advance the shared device clock without storing data.
                let mut resolved = Vec::with_capacity(samples.len());
                for sample in samples {
                    if let Some(var_id) = ensure_dynamic_channel(
                        st,
                        &sample.name,
                        next_dynamic_id,
                        dynamic_limit_warned,
                        host_now_s,
                    ) {
                        resolved.push((var_id, sample));
                    }
                }
                if let Some((_, first)) = resolved.first() {
                    // One logical event (CSV row / Teleplot XY line / scalar line)
                    // maps the device clock exactly once. Every channel in the
                    // event receives the bit-identical timestamp.
                    let mapped = dynamic_clock_offsets.map(
                        first.timestamp_s,
                        first.has_device_timestamp,
                        host_now_s,
                    );
                    for (var_id, sample) in resolved {
                        let stored_t = st.store.push_scalar_with_capacity(
                            var_id,
                            mapped,
                            sample.value,
                            DYNAMIC_CHANNEL_CAPACITY,
                        );
                        feed_dynamic_sample_to_trigger(
                            trigger_engine,
                            st,
                            dynamic_trigger_enabled,
                            None,
                            stored_t,
                            SamplePoint {
                                var_id,
                                value: sample.value,
                                raw: ScalarValue::Float(sample.value),
                            },
                        );
                    }
                }
                st.trigger_state = trigger_engine.state();
            }
        }
    }
}

#[derive(Default)]
struct DeviceClock {
    offset: f64,
    last_raw_s: f64,
    last_mapped_s: f64,
}

/// One device-time anchor shared by every channel in a decoder session. Per-channel
/// anchors made sparse channels (one appearing seconds after another) start at the
/// discovery instant instead of their actual position on the common device timeline.
#[derive(Default)]
struct StreamDeviceClock {
    anchor: Option<DeviceClock>,
}

impl StreamDeviceClock {
    fn reset(&mut self) {
        self.anchor = None;
    }

    fn map(&mut self, ts_s: f64, device_timestamp: bool, host_now_s: f64) -> f64 {
        let now = if host_now_s.is_finite() {
            host_now_s.max(0.0)
        } else {
            0.0
        };
        if device_timestamp && ts_s.is_finite() {
            if let Some(clock) = self.anchor.as_mut() {
                if ts_s < clock.last_raw_s {
                    // Device clock reset/restart: establish a new common anchor at arrival.
                    clock.offset = now - ts_s;
                    clock.last_raw_s = ts_s;
                    clock.last_mapped_s = now;
                    return now;
                }
                let mut mapped = ts_s + clock.offset;
                if !mapped.is_finite() || mapped <= clock.last_mapped_s {
                    mapped = clock.last_mapped_s + 1e-6;
                    // Keep the shared anchor consistent for later strictly larger raw times.
                    clock.offset = mapped - ts_s;
                }
                clock.last_raw_s = ts_s;
                clock.last_mapped_s = mapped;
                mapped
            } else {
                self.anchor = Some(DeviceClock {
                    offset: now - ts_s,
                    last_raw_s: ts_s,
                    last_mapped_s: now,
                });
                now
            }
        } else if ts_s.is_finite() && ts_s >= 0.0 {
            // Parser-synthesised arrival timestamps (including missing CSV time cells)
            // already live on the pipeline's host session timeline.
            ts_s
        } else {
            now
        }
    }
}

fn reset_decoders_for_new_session(
    target_sdk_decoder: &mut TargetSdkDecoder,
    binary_decoder: &mut Option<BinaryFrameDecoder>,
    dynamic_clock_offsets: &mut StreamDeviceClock,
    text_sources: &mut HashMap<String, TextSource>,
) {
    reset_stream_decoders_for_gap(target_sdk_decoder, binary_decoder, dynamic_clock_offsets);
    // A new device/probe session may reuse the same RTT/UART text stream with a
    // different firmware CSV schema. Per-source text decoders remember headers
    // and partial lines, so drop and rebuild them instead of letting the old
    // schema swallow rows from the new session.
    text_sources.clear();
}

/// Resets timing for streams that share the target's device clock after a lost
/// SDK telemetry chunk. Unrelated RTT/UART text decoders are intentionally kept:
/// their CSV schema and partial lines do not belong to the Tier-3 SDK stream.
fn reset_stream_decoders_for_gap(
    target_sdk_decoder: &mut TargetSdkDecoder,
    binary_decoder: &mut Option<BinaryFrameDecoder>,
    dynamic_clock_offsets: &mut StreamDeviceClock,
) {
    target_sdk_decoder.reset_timing();
    if let Some(decoder) = binary_decoder.as_mut() {
        decoder.reset_timing();
    }
    dynamic_clock_offsets.reset();
}

#[allow(clippy::too_many_arguments)]
fn ingest_binary_frames(
    frames: Vec<DecodedBinaryFrame>,
    host_now_s: f64,
    st: &mut PipelineState,
    trigger_engine: &mut TriggerEngine,
    dynamic_clock_offsets: &mut StreamDeviceClock,
    next_dynamic_id: &mut u32,
    dynamic_limit_warned: &mut bool,
    last_host_ts_s: &mut f64,
    baudrate: u32,
) {
    for frame in frames {
        let crc_ok = frame.raw_record.crc_ok;
        let raw_len = frame.raw_record.bytes.len().max(1);
        st.push_raw_frame(frame.raw_record);
        if !crc_ok || frame.signals.is_empty() {
            continue;
        }
        let has_device_ts = frame.device_timestamp_us.is_some();
        let dynamic_trigger_enabled = trigger_engine.source_id().is_some_and(|id| id.0 >= 10_000);
        let ts_s = if has_device_ts {
            frame.timestamp_s
        } else {
            // Several frames can arrive in one host poll. Without a device timestamp,
            // spreading them by their wire duration on the configured baud rate is a
            // much better sampling grid than collapsing every row onto host_now_s.
            let wire_s = raw_len as f64 * 10.0 / baudrate.max(300) as f64;
            let t = if *last_host_ts_s <= 0.0 {
                host_now_s.max(1e-9)
            } else {
                host_now_s.max(*last_host_ts_s + wire_s)
            };
            *last_host_ts_s = t;
            t
        };
        let mut resolved = Vec::with_capacity(frame.signals.len());
        for (name, val, _) in frame.signals {
            if let Some(var_id) =
                ensure_dynamic_channel(st, &name, next_dynamic_id, dynamic_limit_warned, host_now_s)
            {
                resolved.push((var_id, val));
            }
        }
        if !resolved.is_empty() {
            // One decoded frame is one logical event: iq/vbus/... must share the
            // exact same mapped timestamp (no second duplicate +1us or float drift).
            let mapped = dynamic_clock_offsets.map(ts_s, has_device_ts, host_now_s);
            for (var_id, val) in resolved {
                let stored_t = st.store.push_scalar_with_capacity(
                    var_id,
                    mapped,
                    val,
                    DYNAMIC_CHANNEL_CAPACITY,
                );
                feed_dynamic_sample_to_trigger(
                    trigger_engine,
                    st,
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

#[allow(clippy::too_many_arguments)]
fn ingest_sdk_packets(
    packets: Vec<TargetSdkPacket>,
    host_now_s: f64,
    state: &RwLock<PipelineState>,
    trigger_engine: &mut TriggerEngine,
    dynamic_clock_offsets: &mut StreamDeviceClock,
    next_dynamic_id: &mut u32,
    dynamic_limit_warned: &mut bool,
    aux_traces: &mut Vec<TraceEvent>,
) {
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
                let mut resolved = Vec::with_capacity(values.len());
                for (ch_idx, val) in values.into_iter().enumerate() {
                    let name = format!("rtt_ch1[{ch_idx}]");
                    if let Some(var_id) = ensure_dynamic_channel(
                        &mut st,
                        &name,
                        next_dynamic_id,
                        dynamic_limit_warned,
                        host_now_s,
                    ) {
                        resolved.push((var_id, val));
                    }
                }
                if !resolved.is_empty() {
                    // One SDK packet maps its device timestamp once; every channel
                    // packed in the same packet gets the bit-identical timestamp.
                    let mapped = dynamic_clock_offsets.map(ts_s, true, host_now_s);
                    for (var_id, val) in resolved {
                        let stored_t = st.store.push_scalar_with_capacity(
                            var_id,
                            mapped,
                            val as f64,
                            DYNAMIC_CHANNEL_CAPACITY,
                        );
                        feed_dynamic_sample_to_trigger(
                            trigger_engine,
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

/// Normalizes device-originated timestamps to the host session timeline on first sight,
/// keeping SWD host-time channels and UART/RTT device-time channels in one plot window.
/// Subsequent samples preserve spacing via the stored offset; a backwards device reset
/// re-anchors to host arrival time, and duplicates advance by only one microsecond.
/// Host-arrival timestamps are never clamped backwards (a chunk may contain many lines).
#[cfg(test)]
fn map_dynamic_timestamp(
    clocks: &mut StreamDeviceClock,
    _id: VariableId,
    ts_s: f64,
    device_timestamp: bool,
    host_now_s: f64,
) -> f64 {
    clocks.map(ts_s, device_timestamp, host_now_s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use swdscope_core::{TriggerCondition, TriggerMode};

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
    fn dynamic_channels_share_one_device_clock_anchor() {
        let mut offsets = StreamDeviceClock::default();
        let id = VariableId(10_000);
        let first = map_dynamic_timestamp(&mut offsets, id, 5.0, true, 100.0);
        assert!((first - 100.0).abs() < 1e-9);
        let second = map_dynamic_timestamp(&mut offsets, id, 6.25, true, 503.0);
        assert!((second - 101.25).abs() < 1e-9);
        assert!(offsets.anchor.is_some());

        let other = VariableId(10_001);
        let other_first = map_dynamic_timestamp(&mut offsets, other, 50.0, true, 200.0);
        // The sparse channel joins the SAME device timeline: raw 50s is 45s after raw 5s,
        // regardless of arriving 100s later on the host clock.
        assert!(
            (other_first - 145.0).abs() < 1e-9,
            "sparse channel mapped to {other_first}"
        );
        assert!(
            (map_dynamic_timestamp(&mut offsets, other, 50.5, true, 201.0) - 145.5).abs() < 1e-9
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

    #[test]
    fn first_and_second_text_pumps_share_a_monotonic_host_window() {
        use std::fmt::Write as _;

        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        // Give the first pump a real arrival window (it must not be treated as a
        // zero-window special case that leaves synthetic 1us stamps ahead of host).
        thread::sleep(Duration::from_millis(20));
        let mut first = String::new();
        for i in 0..1000 {
            writeln!(first, ">iq:{i}").unwrap();
        }
        let mut second = String::new();
        for i in 0..10 {
            writeln!(second, ">iq:{}", 1000 + i).unwrap();
        }
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "pump".into(),
            bytes: first.into_bytes(),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let id = loop {
            let st = pipe.state().read();
            if let Some(id) = st.dynamic_channels.get("iq").copied()
                && st.store.channel(id).is_some_and(|c| c.len() >= 1000)
            {
                break id;
            }
            drop(st);
            assert!(Instant::now() < deadline, "first pump not delivered");
            thread::sleep(Duration::from_millis(2));
        };
        let first_times = {
            let st = pipe.state().read();
            let buffer = st.store.channel(id).unwrap();
            (0..1000)
                .map(|i| buffer.get(i).unwrap().0)
                .collect::<Vec<_>>()
        };
        assert!(
            first_times.windows(2).all(|w| w[1] > w[0]),
            "first pump timestamps must be strictly increasing"
        );
        assert!(
            first_times[999] - first_times[0] > 0.005,
            "first pump was collapsed to 1us/line: span={}s",
            first_times[999] - first_times[0]
        );

        thread::sleep(Duration::from_millis(10));
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "pump".into(),
            bytes: second.into_bytes(),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let all_times = loop {
            let st = pipe.state().read();
            if let Some(buffer) = st.store.channel(id)
                && buffer.len() >= 1010
            {
                break (0..1010)
                    .map(|i| buffer.get(i).unwrap().0)
                    .collect::<Vec<_>>();
            }
            drop(st);
            assert!(Instant::now() < deadline, "second pump not delivered");
            thread::sleep(Duration::from_millis(2));
        };
        assert!(
            all_times.windows(2).all(|w| w[1] > w[0]),
            "second pump must continue after the first pump's last stored timestamp"
        );
        assert!(all_times[1000] > first_times[999]);
        assert!(all_times[1009] > all_times[1000]);
    }

    #[test]
    fn text_pump_window_is_bounded_after_idle_periods() {
        assert_eq!(text_feed_window_start(10.0, None), 9.75);
        assert_eq!(text_feed_window_start(0.02, None), 0.0);
        assert_eq!(text_feed_window_start(10.0, Some(9.99)), 9.99);
        assert_eq!(text_feed_window_start(10.0, Some(1.0)), 9.75);
        // A parser-forced 1us advance beyond host time falls back to the decoder's
        // monotonic synthetic step instead of producing an inverted window.
        assert_eq!(text_feed_window_start(10.0, Some(10.000_001)), 10.0);
    }

    #[test]
    fn sparse_csv_channels_keep_their_true_relative_device_times() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "sparse".into(),
            bytes: b"time_s,a,b\n0,1,\n1,2,\n2,,3\n".to_vec(),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let (mut a_id, mut b_id) = (None, None);
        while Instant::now() < deadline {
            let st = pipe.state().read();
            a_id = st.dynamic_channels.get("a").copied();
            b_id = st.dynamic_channels.get("b").copied();
            if a_id.is_some() && b_id.is_some() {
                break;
            }
            drop(st);
            thread::sleep(Duration::from_millis(5));
        }
        let a_id = a_id.expect("channel a discovered");
        let b_id = b_id.expect("channel b discovered");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = pipe.state().read();
            let a_times = st.store.channel(a_id).map(|c| c.extract_recent(c.len()).0);
            let b_times = st.store.channel(b_id).map(|c| c.extract_recent(c.len()).0);
            if let (Some(a_times), Some(b_times)) = (a_times, b_times)
                && a_times.len() >= 2
                && !b_times.is_empty()
            {
                assert!((a_times[1] - a_times[0] - 1.0).abs() < 1e-6);
                assert!(
                    (b_times[0] - a_times[0] - 2.0).abs() < 1e-6,
                    "sparse b={} vs a={}",
                    b_times[0],
                    a_times[0]
                );
                return;
            }
            drop(st);
            assert!(
                Instant::now() < deadline,
                "sparse samples not delivered in time"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn long_dynamic_names_with_common_prefix_do_not_merge() {
        let mut st = PipelineState::default();
        let mut next_id = 10_000u32;
        let mut warned = false;
        let prefix = "x".repeat(MAX_DYNAMIC_NAME_LEN);
        let first = ensure_dynamic_channel(
            &mut st,
            &format!("{prefix}a"),
            &mut next_id,
            &mut warned,
            1.0,
        )
        .unwrap();
        let second = ensure_dynamic_channel(
            &mut st,
            &format!("{prefix}b"),
            &mut next_id,
            &mut warned,
            1.0,
        )
        .unwrap();
        assert_ne!(first, second);
        assert_eq!(st.dynamic_channels.len(), 2);
        assert!(
            st.dynamic_channels
                .keys()
                .all(|name| name.chars().count() <= MAX_DYNAMIC_NAME_LEN)
        );
    }

    #[test]
    fn paused_pipeline_discards_injected_uart_until_resumed() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "test".into(),
            bytes: b">sig:1.0\n".to_vec(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while pipe.state().read().dynamic_channels.is_empty()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let id = *pipe
            .state()
            .read()
            .dynamic_channels
            .get("sig")
            .expect("sample channel");
        let before = pipe.state().read().store.channel(id).unwrap().len();

        pipe.send_cmd(PipelineCmd::SetPaused(true));
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !pipe.state().read().paused && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(pipe.state().read().paused);

        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "test".into(),
            bytes: b">sig:2.0\n".to_vec(),
        });
        thread::sleep(Duration::from_millis(40));
        assert_eq!(pipe.state().read().store.channel(id).unwrap().len(), before);

        pipe.send_cmd(PipelineCmd::SetPaused(false));
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "test".into(),
            bytes: b">sig:3.0\n".to_vec(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while pipe.state().read().store.channel(id).unwrap().len() == before
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let st = pipe.state().read();
        let buffer = st.store.channel(id).unwrap();
        assert!(buffer.len() > before);
        assert!(!st.paused);
        assert!((buffer.latest().unwrap().1 - 3.0).abs() < 1e-9);
    }

    #[test]
    fn clear_releases_dynamic_channel_budget_and_bounded_histories_report_evictions() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "test".into(),
            bytes: b">first:1.0\n".to_vec(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while pipe.state().read().dynamic_channels.is_empty()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let first_id = *pipe
            .state()
            .read()
            .dynamic_channels
            .get("first")
            .expect("first dynamic channel");

        let before_clear = pipe.state().read().clear_generation;
        let first_instance = pipe.state().read().instance_id;
        let replacement =
            PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        assert_ne!(first_instance, replacement.state().read().instance_id);
        pipe.send_cmd(PipelineCmd::ClearBuffers);
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !pipe.state().read().dynamic_channels.is_empty()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(pipe.state().read().dynamic_channels.is_empty());
        assert_eq!(
            pipe.state().read().clear_generation,
            before_clear.wrapping_add(1)
        );
        assert!(
            pipe.state().read().store.channel(first_id).is_none(),
            "Clear must release the old dynamic channel allocation, not only its name"
        );

        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "test".into(),
            bytes: b">second:2.0\n".to_vec(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !pipe.state().read().dynamic_channels.contains_key("second")
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let st = pipe.state().read();
        let second_id = *st
            .dynamic_channels
            .get("second")
            .expect("new-name channel after Clear");
        assert_ne!(first_id, second_id);
        assert!(!st.dynamic_channels.contains_key("first"));
        drop(st);

        let mut st = PipelineState::default();
        for i in 0..(MAX_LOG_LINES + 5) {
            st.push_log(TerminalLine {
                timestamp_s: i as f64,
                source: "test".into(),
                text: format!("line {i}"),
            });
        }
        assert_eq!(st.logs.len(), MAX_LOG_LINES);
        assert_eq!(st.logs_dropped_total, 5);
        assert_eq!(st.logs.front().unwrap().text, "line 5");
    }

    #[test]
    fn dynamic_aux_channels_reach_static_source_trigger_snapshots() {
        let cfg = TriggerConfig {
            enabled: true,
            mode: TriggerMode::Single,
            condition: TriggerCondition::Rising,
            source_path: Some("static_source".into()),
            level: 3.0,
            window_band: 0.5,
            hysteresis: 0.5,
            pre_trigger_ratio: 0.5,
            window_seconds: 0.02,
            auto_timeout_ms: 100,
        };
        let static_source = VariableId(0);
        let dynamic_aux = VariableId(DYNAMIC_ID_START);
        let mut engine = TriggerEngine::new(cfg, Some(static_source));
        let mut st = PipelineState::default();
        let source_point = |value: f64| SamplePoint {
            var_id: static_source,
            value,
            raw: ScalarValue::Float(value),
        };
        let aux_point = |value: f64| SamplePoint {
            var_id: dynamic_aux,
            value,
            raw: ScalarValue::Float(value),
        };
        let feed_source = |engine: &mut TriggerEngine, st: &mut PipelineState, t: f64, v: f64| {
            feed_dynamic_sample_to_trigger(engine, st, true, None, t, source_point(v));
        };
        let feed_aux = |engine: &mut TriggerEngine, st: &mut PipelineState, t: f64, v: f64| {
            feed_dynamic_sample_to_trigger(engine, st, true, None, t, aux_point(v));
        };

        // Armed/idle: auxiliary data must not enter a window or drive the FSM.
        feed_aux(&mut engine, &mut st, 0.001, 100.0);
        assert!(st.trigger_snapshot.is_none());
        assert_eq!(engine.state(), TriggerState::Armed);
        feed_source(&mut engine, &mut st, 0.0, 1.0);
        assert_eq!(engine.state(), TriggerState::PreFilling);
        feed_aux(&mut engine, &mut st, 0.001, 100.0);
        feed_source(&mut engine, &mut st, 0.011, 1.0);
        assert_eq!(engine.state(), TriggerState::WaitingTrigger);
        feed_aux(&mut engine, &mut st, 0.015, 102.0);
        assert_eq!(engine.state(), TriggerState::WaitingTrigger);
        assert!(st.trigger_snapshot.is_none());

        // The static source crosses the threshold; the next dynamic aux sample
        // must still join the active post-fill and be published in the snapshot.
        feed_source(&mut engine, &mut st, 0.020, 5.0);
        feed_aux(&mut engine, &mut st, 0.021, 103.0);
        feed_source(&mut engine, &mut st, 0.031, 5.0);
        assert_eq!(engine.state(), TriggerState::Frozen);
        let snapshot = st
            .trigger_snapshot
            .as_ref()
            .expect("completed trigger snapshot must be published to PipelineState");
        assert_eq!(snapshot.trigger_time_s, 0.020);
        let aux = snapshot
            .channels
            .get(&dynamic_aux)
            .expect("dynamic aux channel missing from static-source snapshot");
        assert_eq!(aux.len(), 2);
        assert!((aux[0][0] + 0.005).abs() < 1e-12);
        assert_eq!(aux[0][1], 102.0);
        assert_eq!(aux[1][1], 103.0);
    }

    #[test]
    fn binary_protocol_switch_resets_text_csv_schema() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"time_s,old\n0.0,1.0\n".to_vec(),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = pipe.state().read();
            if let Some(id) = st.dynamic_channels.get("old").copied()
                && st.store.channel(id).is_some_and(|c| !c.is_empty())
            {
                break;
            }
            drop(st);
            assert!(
                Instant::now() < deadline,
                "initial CSV schema was not parsed"
            );
            thread::sleep(Duration::from_millis(2));
        }
        // Unloading the binary protocol is also a text-schema boundary: the next
        // header row must be allowed to define fresh columns.
        pipe.send_cmd(PipelineCmd::SetBinaryProtocol(None));
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"time_s,new\n1.0,2.0\n2.0,3.0\n".to_vec(),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = pipe.state().read();
            if let Some(id) = st.dynamic_channels.get("new").copied()
                && let Some(buffer) = st.store.channel(id)
                && buffer.len() >= 2
            {
                let (t0, y0) = buffer.get(0).unwrap();
                let (t1, y1) = buffer.latest().unwrap();
                assert!((t1 - t0 - 1.0).abs() < 1e-6);
                assert_eq!(y0, 2.0);
                assert_eq!(y1, 3.0);
                assert!(!st.dynamic_channels.contains_key("old"));
                break;
            }
            drop(st);
            assert!(
                Instant::now() < deadline,
                "old CSV header survived SetBinaryProtocol and swallowed the new schema"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn csv_row_and_xy_line_channels_share_bit_identical_mapped_timestamps() {
        let mut dec = TextStreamDecoder::new("test");
        let outputs =
            dec.feed_bytes_with_host_window(b"time_s,a,b,c\n0,1,2,3\n0,4,5,6\n", 1.0, 1.5);
        let mut st = PipelineState::default();
        let mut engine = TriggerEngine::new(TriggerConfig::default(), None);
        let mut offsets = StreamDeviceClock::default();
        let mut next_id = DYNAMIC_ID_START;
        let mut warned = false;
        for output in outputs {
            apply_text_outputs(
                vec![output],
                "csv",
                1.5,
                &mut st,
                &mut engine,
                &mut offsets,
                &mut next_id,
                &mut warned,
            );
        }
        let ids: Vec<VariableId> = ["a", "b", "c"]
            .iter()
            .map(|name| st.dynamic_channels[*name])
            .collect();
        let first: Vec<(f64, f64)> = ids
            .iter()
            .map(|id| st.store.channel(*id).unwrap().get(0).unwrap())
            .collect();
        let second: Vec<(f64, f64)> = ids
            .iter()
            .map(|id| st.store.channel(*id).unwrap().get(1).unwrap())
            .collect();
        for i in 1..first.len() {
            assert_eq!(first[0].0.to_bits(), first[i].0.to_bits());
            assert_eq!(second[0].0.to_bits(), second[i].0.to_bits());
            assert!((second[i].0 - first[i].0 - 1e-6).abs() < 1e-12);
        }
        // First device timestamp is anchored at its host arrival (1.5s).
        assert!((first[0].0 - 1.5).abs() < 1e-9);
        assert_ne!(second[0].0.to_bits(), (first[0].0 + 1e-6 + 1e-6).to_bits());

        // Teleplot XY expands one line to .x/.y channels: same logical event.
        let mut xy_dec = TextStreamDecoder::new("test");
        let mut xy_st = PipelineState::default();
        let mut xy_engine = TriggerEngine::new(TriggerConfig::default(), None);
        let mut xy_offsets = StreamDeviceClock::default();
        let mut xy_next = DYNAMIC_ID_START;
        let mut xy_warned = false;
        let xy_outputs =
            xy_dec.feed_bytes_with_host_window(b">pos:1:2|xy\n>pos:3:4|xy\n", 2.0, 2.4);
        for output in xy_outputs {
            apply_text_outputs(
                vec![output],
                "xy",
                2.4,
                &mut xy_st,
                &mut xy_engine,
                &mut xy_offsets,
                &mut xy_next,
                &mut xy_warned,
            );
        }
        let x_id = xy_st.dynamic_channels["pos.x"];
        let y_id = xy_st.dynamic_channels["pos.y"];
        let x = xy_st.store.channel(x_id).unwrap();
        let y = xy_st.store.channel(y_id).unwrap();
        for row in 0..2 {
            let tx = x.get(row).unwrap().0;
            let ty = y.get(row).unwrap().0;
            assert_eq!(tx.to_bits(), ty.to_bits(), "XY row {row} diverged");
        }
        assert!(x.get(1).unwrap().0 > x.get(0).unwrap().0);
    }

    #[test]
    fn binary_frame_and_sdk_packet_channels_share_mapped_timestamps() {
        let mut st = PipelineState::default();
        let mut engine = TriggerEngine::new(TriggerConfig::default(), None);
        let mut offsets = StreamDeviceClock::default();
        let mut next_id = DYNAMIC_ID_START;
        let mut warned = false;
        let mut last_host_ts = 0.0;
        let make_frame = || DecodedBinaryFrame {
            timestamp_s: 5.0,
            device_timestamp_us: Some(5_000_000),
            signals: vec![
                ("iq".into(), 1.0, None),
                ("vbus".into(), 2.0, None),
                ("temp".into(), 3.0, None),
            ],
            raw_record: RawFrameRecord {
                timestamp_s: 10.0,
                protocol: "test".into(),
                crc_ok: true,
                bytes: vec![1, 2, 3],
                summary: String::new(),
            },
        };
        ingest_binary_frames(
            vec![make_frame(), make_frame()],
            10.0,
            &mut st,
            &mut engine,
            &mut offsets,
            &mut next_id,
            &mut warned,
            &mut last_host_ts,
            115_200,
        );
        let ids: Vec<VariableId> = ["iq", "vbus", "temp"]
            .iter()
            .map(|name| st.dynamic_channels[*name])
            .collect();
        for row in 0..2 {
            let first_t = st.store.channel(ids[0]).unwrap().get(row).unwrap().0;
            for id in &ids[1..] {
                let t = st.store.channel(*id).unwrap().get(row).unwrap().0;
                assert_eq!(
                    first_t.to_bits(),
                    t.to_bits(),
                    "binary frame row {row} channel diverged"
                );
            }
        }
        let first_t = st.store.channel(ids[0]).unwrap().get(0).unwrap().0;
        let second_t = st.store.channel(ids[0]).unwrap().get(1).unwrap().0;
        assert!((second_t - first_t - 1e-6).abs() < 1e-12);

        let state = RwLock::new(PipelineState::default());
        let mut sdk_engine = TriggerEngine::new(TriggerConfig::default(), None);
        let mut sdk_offsets = StreamDeviceClock::default();
        let mut sdk_next = DYNAMIC_ID_START;
        let mut sdk_warned = false;
        let mut aux_traces = Vec::new();
        ingest_sdk_packets(
            vec![
                TargetSdkPacket::Samples {
                    seq: 0,
                    timestamp_us: 2_000_000,
                    values: vec![1.0, 2.0, 3.0],
                },
                TargetSdkPacket::Samples {
                    seq: 1,
                    timestamp_us: 2_000_000,
                    values: vec![4.0, 5.0, 6.0],
                },
            ],
            20.0,
            &state,
            &mut sdk_engine,
            &mut sdk_offsets,
            &mut sdk_next,
            &mut sdk_warned,
            &mut aux_traces,
        );
        let st = state.read();
        let sdk_ids: Vec<VariableId> = ["rtt_ch1[0]", "rtt_ch1[1]", "rtt_ch1[2]"]
            .iter()
            .map(|name| st.dynamic_channels[*name])
            .collect();
        for row in 0..2 {
            let first_t = st.store.channel(sdk_ids[0]).unwrap().get(row).unwrap().0;
            for id in &sdk_ids[1..] {
                let t = st.store.channel(*id).unwrap().get(row).unwrap().0;
                assert_eq!(
                    first_t.to_bits(),
                    t.to_bits(),
                    "SDK packet row {row} channel diverged"
                );
            }
        }
        let first_t = st.store.channel(sdk_ids[0]).unwrap().get(0).unwrap().0;
        let second_t = st.store.channel(sdk_ids[0]).unwrap().get(1).unwrap().0;
        assert!((second_t - first_t - 1e-6).abs() < 1e-12);
    }

    #[test]
    fn rapid_120_pump_text_burst_never_synthesizes_beyond_real_host_time() {
        use std::fmt::Write as _;

        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        let session_real_start = Instant::now();
        for pump in 0..120u32 {
            let mut chunk = String::with_capacity(12_000);
            for i in 0..1000u32 {
                writeln!(chunk, ">pump:{}", pump * 1000 + i).unwrap();
            }
            pipe.send_cmd(PipelineCmd::InjectTextBytes {
                source: "stress".into(),
                bytes: chunk.into_bytes(),
            });
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let (latest_t, check_host_s) = loop {
            let st = pipe.state().read();
            if let Some(id) = st.dynamic_channels.get("pump").copied()
                && let Some(buffer) = st.store.channel(id)
                && buffer.latest().is_some_and(|(_, y)| y == 119_999.0)
            {
                break (
                    buffer.latest().unwrap().0,
                    session_real_start.elapsed().as_secs_f64(),
                );
            }
            drop(st);
            assert!(
                Instant::now() < deadline,
                "120-pump burst was not fully delivered"
            );
            thread::sleep(Duration::from_millis(2));
        };
        assert!(latest_t.is_finite());
        assert!(
            latest_t >= 0.0,
            "first/last synthetic must stay in session time"
        );
        assert!(
            latest_t <= check_host_s + 0.001,
            "synthetic timestamp {latest_t}s ran ahead of real host {check_host_s}s"
        );
        // Also check every retained sample is within the real session window.
        let st = pipe.state().read();
        let id = st.dynamic_channels["pump"];
        let buffer = st.store.channel(id).unwrap();
        for i in 0..buffer.len() {
            let t = buffer.get(i).unwrap().0;
            assert!(
                t >= 0.0 && t <= check_host_s + 0.001,
                "sample time {t}s out of session bounds"
            );
        }
    }

    #[test]
    fn multi_source_rapid_text_pumps_have_independent_bounded_clocks() {
        use std::fmt::Write as _;

        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        let session_real_start = Instant::now();
        let sources = ["s0", "s1", "s2", "s3"];
        let per_source_lines = 6000u32;
        for pump in 0..30u32 {
            for (idx, source) in sources.iter().enumerate() {
                let mut chunk = String::with_capacity(2_000);
                for i in 0..200u32 {
                    let value = (pump * 200 + i) as usize + idx * per_source_lines as usize;
                    writeln!(chunk, ">sig{idx}:{}", value % 6000).unwrap();
                }
                pipe.send_cmd(PipelineCmd::InjectTextBytes {
                    source: (*source).into(),
                    bytes: chunk.into_bytes(),
                });
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let check_host_s;
        loop {
            let st = pipe.state().read();
            let ready = (0..sources.len()).all(|idx| {
                st.dynamic_channels
                    .get(&format!("sig{idx}"))
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|b| b.len() >= 30 * 200)
            });
            if ready {
                check_host_s = session_real_start.elapsed().as_secs_f64();
                for idx in 0..sources.len() {
                    let id = st.dynamic_channels[&format!("sig{idx}")];
                    let buffer = st.store.channel(id).unwrap();
                    let first_t = buffer.get(0).unwrap().0;
                    let latest_t = buffer.latest().unwrap().0;
                    assert!(first_t >= 0.0, "multi-source first sample {first_t}s < 0");
                    assert!(
                        latest_t <= check_host_s + 0.001,
                        "source sig{idx} latest {latest_t}s ahead of host {check_host_s}s"
                    );
                    assert!(
                        buffer.latest().unwrap().1 == 5999.0,
                        "source sig{idx} did not deliver its final sample"
                    );
                }
                break;
            }
            drop(st);
            assert!(
                Instant::now() < deadline,
                "multi-source pumps not delivered"
            );
            thread::sleep(Duration::from_millis(2));
        }
        let _ = check_host_s;
    }

    fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn sdk_sample_frame(seq: u16, ts_us: u32, values: &[f32]) -> Vec<u8> {
        let mut frame = vec![0x53u8, 0x57, 0x01, values.len() as u8];
        frame.extend_from_slice(&seq.to_le_bytes());
        frame.extend_from_slice(&ts_us.to_le_bytes());
        for value in values {
            frame.extend_from_slice(&value.to_le_bytes());
        }
        let crc = swdscope_protocol::crc16_ccitt(&frame[2..]);
        frame.extend_from_slice(&crc.to_le_bytes());
        frame
    }

    fn spawn_aux_pipeline() -> (PipelineWorkerHandle, Sender<SampleBatch>, Sender<AuxEvent>) {
        let (batch_tx, batch_rx) = unbounded::<SampleBatch>();
        let (aux_tx, aux_rx) = unbounded::<AuxEvent>();
        let pipe =
            PipelineWorkerHandle::spawn(batch_rx, aux_rx, TriggerConfig::default(), None).unwrap();
        (pipe, batch_tx, aux_tx)
    }

    /// Sends a queued-text marker after earlier aux events and waits until the
    /// pipeline has processed everything up to and including it.
    fn flush_aux_with_marker(pipe: &PipelineWorkerHandle, aux_tx: &Sender<AuxEvent>, marker: &str) {
        aux_tx
            .send(AuxEvent::Log(TerminalLine {
                timestamp_s: 0.0,
                source: marker.to_string(),
                text: marker.to_string(),
            }))
            .unwrap();
        wait_until(
            || {
                pipe.state()
                    .read()
                    .logs
                    .iter()
                    .any(|line| line.text == marker)
            },
            marker,
        );
    }

    fn send_session_or_gap_reset(aux_tx: &Sender<AuxEvent>, session_reset: bool) {
        if session_reset {
            aux_tx.send(AuxEvent::SessionReset).unwrap();
        } else {
            aux_tx.send(AuxEvent::SdkChunkGap).unwrap();
        }
    }

    #[test]
    fn sdk_resets_discard_old_partial_frame_without_crc_errors() {
        let old_frame = sdk_sample_frame(700, 123_456, &[777.0]);
        // First 10 bytes include the old header/sequence/timestamp: without a
        // buffer clear the first new-session feed verifies them as a candidate
        // frame and counts one extra CRC error before recovering the new frame.
        let old_prefix = old_frame[..10].to_vec();
        let new_frame = sdk_sample_frame(1, 2_000, &[1.5]);
        for session_reset in [true, false] {
            let (pipe, _batch_keepalive, aux_tx) = spawn_aux_pipeline();
            aux_tx
                .send(AuxEvent::TargetSdkBytes(old_prefix.clone()))
                .unwrap();
            flush_aux_with_marker(&pipe, &aux_tx, "old-sdk-prefix-buffered");
            assert_eq!(pipe.state().read().sdk_packets_ok, 0);

            send_session_or_gap_reset(&aux_tx, session_reset);
            flush_aux_with_marker(&pipe, &aux_tx, "sdk-reset-processed");
            aux_tx
                .send(AuxEvent::TargetSdkBytes(new_frame.clone()))
                .unwrap();
            flush_aux_with_marker(&pipe, &aux_tx, "new-sdk-frame-fed");

            let st = pipe.state().read();
            assert_eq!(
                st.sdk_packets_ok, 1,
                "session_reset={session_reset}: stale SDK frame leaked across reset"
            );
            assert_eq!(
                st.sdk_crc_errors, 0,
                "session_reset={session_reset}: old half-frame must not add a CRC error"
            );
            assert_eq!(st.sdk_seq_drops, 0);
            let id = st
                .dynamic_channels
                .get("rtt_ch1[0]")
                .copied()
                .expect("new SDK sample channel");
            let buffer = st.store.channel(id).expect("SDK channel buffer");
            assert_eq!(buffer.len(), 1, "old sequence value must not be emitted");
            assert_eq!(buffer.get(0).unwrap().1, 1.5);
        }
    }

    #[test]
    fn sdk_resets_discard_budget_exhausted_old_tail_frame() {
        // 300k false headers exhaust the decoder's bounded CRC work budget while
        // the valid old-session tail frame (seq 777) remains buffered for a later
        // refill. Without clearing the buffer on reset, the first new-session feed
        // refills tokens and emits the old tail before/instead of seq 1.
        let mut wire = Vec::with_capacity(300_000 * 4 + 16);
        for _ in 0..300_000 {
            wire.extend_from_slice(&[0x53, 0x57, 0x01, 0xFF]);
        }
        wire.extend_from_slice(&sdk_sample_frame(777, 123_456, &[777.0]));
        let new_frame = sdk_sample_frame(1, 2_000, &[1.5]);
        for session_reset in [true, false] {
            let (pipe, _batch_keepalive, aux_tx) = spawn_aux_pipeline();
            aux_tx.send(AuxEvent::TargetSdkBytes(wire.clone())).unwrap();
            flush_aux_with_marker(&pipe, &aux_tx, "sdk-flood-processed");
            let after_flood = pipe.state().read();
            assert!(
                after_flood.sdk_crc_errors > 0,
                "flood must spend CRC work tokens"
            );
            assert_eq!(
                after_flood.sdk_packets_ok, 0,
                "budget exhaustion must keep the old tail frame buffered pre-reset"
            );
            let crc_before_reset = after_flood.sdk_crc_errors;
            drop(after_flood);

            send_session_or_gap_reset(&aux_tx, session_reset);
            flush_aux_with_marker(&pipe, &aux_tx, "sdk-flood-reset-processed");
            aux_tx
                .send(AuxEvent::TargetSdkBytes(new_frame.clone()))
                .unwrap();
            flush_aux_with_marker(&pipe, &aux_tx, "sdk-post-flood-new-frame");

            let st = pipe.state().read();
            assert_eq!(
                st.sdk_packets_ok, 1,
                "session_reset={session_reset}: old seq 777 tail frame leaked across reset"
            );
            assert_eq!(
                st.sdk_crc_errors, crc_before_reset,
                "session_reset={session_reset}: reset+new frame must not add CRC errors"
            );
            let id = st
                .dynamic_channels
                .get("rtt_ch1[0]")
                .copied()
                .expect("new SDK sample channel");
            let buffer = st.store.channel(id).expect("SDK channel buffer");
            assert_eq!(
                buffer.len(),
                1,
                "session_reset={session_reset}: old seq 777 sample was emitted"
            );
            assert_eq!(
                buffer.get(0).unwrap().1,
                1.5,
                "session_reset={session_reset}: only the new session sample may remain"
            );
        }
    }

    #[test]
    fn binary_resets_discard_old_partial_frame_before_new_session_frame() {
        const YAML: &str = r#"
transport:
  type: uart
  baudrate: 2000000
framing:
  mode: magic_header
  sync_bytes: [0xAA, 0x55]
  endian: little
  crc:
    algorithm: crc16_ccitt
fields:
  - name: value
    type: u16
"#;
        let cfg = swdscope_protocol::ProtocolConfig::from_yaml_str(YAML).unwrap();
        let encoder = BinaryFrameDecoder::new(cfg.clone()).unwrap();
        let old_frame = encoder.encode_frame(&[111.0]).unwrap();
        let new_frame = encoder.encode_frame(&[222.0]).unwrap();
        // Keep the sync header + payload of the old frame (drop its trailing CRC).
        let old_prefix = old_frame[..old_frame.len() - 2].to_vec();
        for session_reset in [true, false] {
            let (pipe, _batch_keepalive, aux_tx) = spawn_aux_pipeline();
            pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(cfg.clone())));
            pipe.send_cmd(PipelineCmd::InjectBinaryBytes(old_prefix.clone()));
            flush_aux_with_marker(&pipe, &aux_tx, "old-binary-prefix-buffered");
            let before = pipe.state().read();
            assert_eq!(before.protocol_frames_ok, 0);
            assert_eq!(before.protocol_crc_errors, 0);
            drop(before);

            send_session_or_gap_reset(&aux_tx, session_reset);
            flush_aux_with_marker(&pipe, &aux_tx, "binary-reset-processed");
            pipe.send_cmd(PipelineCmd::InjectBinaryBytes(new_frame.clone()));
            wait_until(
                || pipe.state().read().protocol_frames_ok >= 1,
                "new binary frame decoded",
            );
            // Let the worker finish the feed pass and publish any trailing record.
            thread::sleep(Duration::from_millis(30));

            let st = pipe.state().read();
            assert_eq!(
                st.protocol_frames_ok, 1,
                "session_reset={session_reset}: stale binary frame leaked across reset"
            );
            assert_eq!(
                st.protocol_crc_errors, 0,
                "session_reset={session_reset}: old prefix must not be CRC-checked with new bytes"
            );
            assert_eq!(
                st.raw_frames.len(),
                1,
                "session_reset={session_reset}: only the new valid raw frame may be recorded"
            );
            let raw = st.raw_frames.front().unwrap();
            assert!(raw.crc_ok);
            assert_eq!(raw.bytes, new_frame);
            let id = st
                .dynamic_channels
                .get("value")
                .copied()
                .expect("decoded binary channel");
            let buffer = st.store.channel(id).expect("binary channel buffer");
            assert_eq!(buffer.len(), 1);
            assert_eq!(buffer.get(0).unwrap().1, 222.0);
        }
    }

    #[test]
    fn sdk_chunk_gap_preserves_rtt_ch0_csv_schema_pending_and_partial_line() {
        let (batch_tx, batch_rx) = unbounded::<SampleBatch>();
        let (aux_tx, aux_rx) = unbounded::<AuxEvent>();
        let pipe =
            PipelineWorkerHandle::spawn(batch_rx, aux_rx, TriggerConfig::default(), None).unwrap();
        let _batch_keepalive = batch_tx;
        aux_tx
            .send(AuxEvent::Log(TerminalLine {
                timestamp_s: 0.0,
                source: "rtt-ch0".into(),
                text: "time_s,old\n0.0,1.0".into(),
            }))
            .unwrap();
        wait_until(
            || {
                let st = pipe.state().read();
                st.dynamic_channels
                    .get("old")
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|buffer| buffer.len() == 1)
            },
            "Ch0 old-schema row before SDK gap",
        );
        let old_id = pipe.state().read().dynamic_channels["old"];

        // Leave a headerless partial row inside the RTT Ch0 line decoder.
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "rtt-ch0".into(),
            bytes: b"2.0,".to_vec(),
        });
        thread::sleep(Duration::from_millis(40));

        aux_tx.send(AuxEvent::SdkChunkGap).unwrap();
        aux_tx
            .send(AuxEvent::Log(TerminalLine {
                timestamp_s: 0.0,
                source: "gap-marker".into(),
                text: "sdk-gap-marker".into(),
            }))
            .unwrap();
        wait_until(
            || {
                pipe.state()
                    .read()
                    .logs
                    .iter()
                    .any(|line| line.text == "sdk-gap-marker")
            },
            "SdkChunkGap to be processed",
        );

        // Completing the partial row must still use the old Ch0 schema.
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "rtt-ch0".into(),
            bytes: b"3.0\n".to_vec(),
        });
        wait_until(
            || {
                pipe.state()
                    .read()
                    .store
                    .channel(old_id)
                    .is_some_and(|buffer| buffer.len() >= 2)
            },
            "partial Ch0 row completed after SDK gap",
        );
        // A later headerless Ch0 row (delivered via the aux RTT log queue) must
        // continue feeding the established schema without a new header.
        aux_tx
            .send(AuxEvent::Log(TerminalLine {
                timestamp_s: 0.0,
                source: "rtt-ch0".into(),
                text: "4.0,5.0".into(),
            }))
            .unwrap();
        wait_until(
            || {
                pipe.state()
                    .read()
                    .store
                    .channel(old_id)
                    .is_some_and(|buffer| buffer.len() >= 3)
            },
            "headerless Ch0 row after SDK gap",
        );
        let st = pipe.state().read();
        let buffer = st.store.channel(old_id).expect("old Ch0 channel kept");
        assert_eq!(buffer.get(0).unwrap().1, 1.0);
        assert_eq!(buffer.get(1).unwrap().1, 3.0);
        assert_eq!(buffer.get(2).unwrap().1, 5.0);
        assert!(st.dynamic_channels.contains_key("old"));
        assert!(!st.dynamic_channels.contains_key("4.0"));
        assert!(!st.dynamic_channels.contains_key("2.0"));
    }

    #[test]
    fn spawn_initial_paused_rejects_and_discards_samples_until_resumed() {
        let (batch_tx, batch_rx) = unbounded::<SampleBatch>();
        let (aux_tx, aux_rx) = unbounded::<AuxEvent>();
        let pipe = PipelineWorkerHandle::spawn_with_initial_paused(
            batch_rx,
            aux_rx,
            TriggerConfig::default(),
            None,
            true,
        )
        .unwrap();
        assert!(
            pipe.state().read().paused,
            "paused state must be visible at spawn"
        );
        let id = VariableId(1);
        // Queue samples before the worker even runs its first loop iteration.
        batch_tx
            .send(SampleBatch {
                timestamp_s: 0.0,
                device_timestamp_us: None,
                samples: vec![SamplePoint {
                    var_id: id,
                    value: 42.0,
                    raw: ScalarValue::Float(42.0),
                }],
            })
            .unwrap();
        thread::sleep(Duration::from_millis(40));
        assert!(
            pipe.state()
                .read()
                .store
                .channel(id)
                .is_none_or(|buffer| buffer.is_empty()),
            "initially paused pipeline must not ingest queued batches"
        );
        pipe.send_cmd(PipelineCmd::SetPaused(false));
        batch_tx
            .send(SampleBatch {
                timestamp_s: 0.1,
                device_timestamp_us: None,
                samples: vec![SamplePoint {
                    var_id: id,
                    value: 7.0,
                    raw: ScalarValue::Float(7.0),
                }],
            })
            .unwrap();
        wait_until(
            || {
                pipe.state()
                    .read()
                    .store
                    .channel(id)
                    .is_some_and(|buffer| buffer.len() == 1)
            },
            "explicit resume to ingest new batch",
        );
        let _aux_keepalive = aux_tx;
    }

    #[test]
    fn session_reset_rebuilds_text_decoders_so_new_csv_schema_reaches_new_channel() {
        let (batch_tx, batch_rx) = unbounded::<SampleBatch>();
        let (aux_tx, aux_rx) = unbounded::<AuxEvent>();
        let pipe =
            PipelineWorkerHandle::spawn(batch_rx, aux_rx, TriggerConfig::default(), None).unwrap();
        let _batch_keepalive = batch_tx;
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"time_s,old\n0.0,1.0\n".to_vec(),
        });
        wait_until(
            || {
                let st = pipe.state().read();
                st.dynamic_channels
                    .get("old")
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|buffer| buffer.len() == 1)
            },
            "initial old-schema row",
        );
        let old_id = pipe.state().read().dynamic_channels["old"];

        // A reconnect / lost-SDK-chunk SessionReset must invalidate the per-source
        // text decoder, including its established CSV header schema.
        aux_tx.send(AuxEvent::SessionReset).unwrap();
        aux_tx
            .send(AuxEvent::Log(TerminalLine {
                timestamp_s: 0.0,
                source: "marker".into(),
                text: "reset-marker".into(),
            }))
            .unwrap();
        wait_until(
            || {
                pipe.state()
                    .read()
                    .logs
                    .iter()
                    .any(|line| line.text == "reset-marker")
            },
            "session reset to be processed",
        );

        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"time_s,new\n1.0,2.0\n2.0,3.0\n".to_vec(),
        });
        wait_until(
            || {
                let st = pipe.state().read();
                st.dynamic_channels
                    .get("new")
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|buffer| buffer.len() >= 2)
            },
            "new-schema rows after SessionReset",
        );
        let st = pipe.state().read();
        let old_buffer = st
            .store
            .channel(old_id)
            .expect("old channel history must remain visible");
        assert_eq!(
            old_buffer.len(),
            1,
            "the old schema channel must not swallow rows from the new session"
        );
        assert_eq!(old_buffer.latest().unwrap().1, 1.0);
        let new_id = st.dynamic_channels["new"];
        let new_buffer = st.store.channel(new_id).unwrap();
        assert_eq!(new_buffer.len(), 2);
        assert_eq!(new_buffer.get(0).unwrap().1, 2.0);
        assert_eq!(new_buffer.get(1).unwrap().1, 3.0);
        assert!(
            !st.logs
                .iter()
                .any(|line| line.text.contains("time_s,old") && line.source == "Protocol"),
            "unexpected protocol log"
        );
    }

    #[test]
    fn pause_resume_discards_half_line_and_keeps_csv_schema() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"time_s,old\n0.0,1.0\n".to_vec(),
        });
        wait_until(
            || {
                let st = pipe.state().read();
                st.dynamic_channels
                    .get("old")
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|buffer| buffer.len() == 1)
            },
            "initial old-schema row",
        );
        let old_id = pipe.state().read().dynamic_channels["old"];

        // Leave a half-line (no newline) inside the decoder's line buffer.
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"1.0,".to_vec(),
        });
        thread::sleep(Duration::from_millis(40));
        pipe.send_cmd(PipelineCmd::SetPaused(true));
        wait_until(
            || pipe.state().read().paused,
            "pipeline to acknowledge STOP",
        );
        pipe.send_cmd(PipelineCmd::SetPaused(false));
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"9.0\n2.0,3.0\n".to_vec(),
        });
        wait_until(
            || {
                let st = pipe.state().read();
                st.store
                    .channel(old_id)
                    .is_some_and(|buffer| buffer.len() >= 2)
            },
            "post-resume row parsed with the preserved schema",
        );
        thread::sleep(Duration::from_millis(30));
        let st = pipe.state().read();
        let buffer = st.store.channel(old_id).unwrap();
        assert_eq!(
            buffer.len(),
            2,
            "the pre-STOP half-line must not be completed by post-RUN bytes"
        );
        assert_eq!(buffer.get(0).unwrap().1, 1.0);
        assert_eq!(buffer.get(1).unwrap().1, 3.0);
        assert!(
            st.logs.iter().any(|line| line.text == "9.0"),
            "orphaned post-resume bytes must parse as their own log line: {:?}",
            st.logs
        );
    }

    #[test]
    fn clear_discards_half_line_and_keeps_csv_schema() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"time_s,old\n0.0,1.0\n".to_vec(),
        });
        wait_until(
            || {
                let st = pipe.state().read();
                st.dynamic_channels
                    .get("old")
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|buffer| buffer.len() == 1)
            },
            "initial old-schema row",
        );
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"1.0,".to_vec(),
        });
        thread::sleep(Duration::from_millis(40));
        pipe.send_cmd(PipelineCmd::ClearBuffers);
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "uart".into(),
            bytes: b"9.0\n2.0,3.0\n".to_vec(),
        });
        wait_until(
            || {
                let st = pipe.state().read();
                st.dynamic_channels
                    .get("old")
                    .and_then(|id| st.store.channel(*id))
                    .is_some_and(|buffer| !buffer.is_empty())
            },
            "post-Clear row parsed with the preserved schema",
        );
        thread::sleep(Duration::from_millis(30));
        let st = pipe.state().read();
        let new_old_id = st.dynamic_channels["old"];
        let buffer = st.store.channel(new_old_id).unwrap();
        assert_eq!(
            buffer.len(),
            1,
            "the pre-Clear half-line must not be completed by new bytes"
        );
        assert_eq!(buffer.get(0).unwrap().1, 3.0);
        assert!(st.logs.iter().any(|line| line.text == "9.0"));
    }

    #[test]
    fn pause_resume_does_not_reassemble_split_utf8_log_line() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        let bytes = "温度正常\n".as_bytes();
        let split = 4; // 3-byte '温' + the first byte of '度'
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "rtt".into(),
            bytes: bytes[..split].to_vec(),
        });
        thread::sleep(Duration::from_millis(40));
        pipe.send_cmd(PipelineCmd::SetPaused(true));
        wait_until(
            || pipe.state().read().paused,
            "pipeline to acknowledge STOP",
        );
        pipe.send_cmd(PipelineCmd::SetPaused(false));
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "rtt".into(),
            bytes: bytes[split..].to_vec(),
        });
        wait_until(
            || {
                pipe.state()
                    .read()
                    .logs
                    .iter()
                    .any(|line| line.text.contains("正常"))
            },
            "post-resume UTF-8 tail log",
        );
        let st = pipe.state().read();
        assert!(
            !st.logs.iter().any(|line| line.text == "温度正常"),
            "pre-STOP split UTF-8 bytes were reassembled after RUN: {:?}",
            st.logs.iter().map(|line| &line.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn clear_does_not_reassemble_split_utf8_log_line() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        let bytes = "温度正常\n".as_bytes();
        let split = 4; // 3-byte '温' + the first byte of '度'
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "rtt".into(),
            bytes: bytes[..split].to_vec(),
        });
        thread::sleep(Duration::from_millis(40));
        pipe.send_cmd(PipelineCmd::ClearBuffers);
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "rtt".into(),
            bytes: bytes[split..].to_vec(),
        });
        wait_until(
            || {
                pipe.state()
                    .read()
                    .logs
                    .iter()
                    .any(|line| line.text.contains("正常"))
            },
            "post-Clear UTF-8 tail log",
        );
        let st = pipe.state().read();
        assert!(
            !st.logs.iter().any(|line| line.text == "温度正常"),
            "pre-Clear split UTF-8 bytes were reassembled with new data: {:?}",
            st.logs.iter().map(|line| &line.text).collect::<Vec<_>>()
        );
    }
}
