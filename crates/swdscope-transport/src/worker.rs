use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use parking_lot::RwLock;
use swdscope_core::{
    ActiveVar, ControlCmd, MemoryRegion, SampleBatch, TerminalLine, TraceEvent, TransportStats,
    WriteCommand, is_write_permitted,
};

use crate::coalescer::{PlannedReadChunk, build_read_plan, extract_samples_from_chunk};
use crate::probe_backend::TargetTransport;

/// Auxiliary telemetry events emitted by the I/O worker alongside sampled memory values.
#[derive(Debug, Clone)]
pub enum AuxEvent {
    Log(TerminalLine),
    Trace(TraceEvent),
    TargetSdkBytes(Vec<u8>),
}

/// Configuration for spawning the dedicated hardware I/O worker thread.
#[derive(Debug, Clone)]
pub struct TransportWorkerConfig {
    pub poll_rate_hz: u32,
    pub max_coalesce_gap: u64,
    pub max_coalesce_chunk: usize,
    pub memory_regions: Vec<MemoryRegion>,
    pub batch_channel_capacity: usize,
}

impl Default for TransportWorkerConfig {
    fn default() -> Self {
        Self {
            poll_rate_hz: 2000,
            max_coalesce_gap: 64,
            max_coalesce_chunk: 1024,
            memory_regions: Vec::new(),
            batch_channel_capacity: 4096,
        }
    }
}

/// Handle to the isolated high-priority hardware I/O thread (Thread 3 in the 3-thread model).
pub struct TransportWorkerHandle {
    cmd_tx: Sender<ControlCmd>,
    write_tx: Sender<WriteCommand>,
    batch_rx: Receiver<SampleBatch>,
    aux_rx: Receiver<AuxEvent>,
    stats: Arc<RwLock<TransportStats>>,
    thread: Option<JoinHandle<()>>,
}

impl TransportWorkerHandle {
    pub fn spawn(
        transport: Box<dyn TargetTransport>,
        initial_vars: Vec<ActiveVar>,
        cfg: TransportWorkerConfig,
    ) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = unbounded::<ControlCmd>();
        let (write_tx, write_rx) = unbounded::<WriteCommand>();
        let (batch_tx, batch_rx) =
            bounded::<SampleBatch>(cfg.batch_channel_capacity.clamp(64, 65_536));
        let (aux_tx, aux_rx) = bounded::<AuxEvent>(2048);

        let initial_stats = TransportStats {
            connected: true,
            paused: false,
            probe_name: transport.probe_name(),
            target_name: transport.target_name(),
            swd_speed_khz: transport.swd_speed_khz(),
            watched_vars: initial_vars.len(),
            ..Default::default()
        };
        let stats = Arc::new(RwLock::new(initial_stats));
        let stats_worker = Arc::clone(&stats);

        let thread = thread::Builder::new()
            .name("swdscope-io-worker".into())
            .spawn(move || {
                io_worker_loop(
                    transport,
                    initial_vars,
                    cfg,
                    cmd_rx,
                    write_rx,
                    batch_tx,
                    aux_tx,
                    stats_worker,
                );
            })?;

        Ok(Self {
            cmd_tx,
            write_tx,
            batch_rx,
            aux_rx,
            stats,
            thread: Some(thread),
        })
    }

    pub fn send_cmd(&self, cmd: ControlCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Enqueues a high-priority Live Tuning write (drained before every read cycle).
    pub fn send_write(&self, write: WriteCommand) {
        let _ = self.write_tx.send(write);
    }

    pub fn batch_receiver(&self) -> &Receiver<SampleBatch> {
        &self.batch_rx
    }

    pub fn aux_receiver(&self) -> &Receiver<AuxEvent> {
        &self.aux_rx
    }

    pub fn stats_snapshot(&self) -> TransportStats {
        self.stats.read().clone()
    }
}

impl Drop for TransportWorkerHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(ControlCmd::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn io_worker_loop(
    mut transport: Box<dyn TargetTransport>,
    mut active_vars: Vec<ActiveVar>,
    mut cfg: TransportWorkerConfig,
    cmd_rx: Receiver<ControlCmd>,
    write_rx: Receiver<WriteCommand>,
    batch_tx: Sender<SampleBatch>,
    aux_tx: Sender<AuxEvent>,
    stats: Arc<RwLock<TransportStats>>,
) {
    // Defensive clamps even if a caller bypasses project-config validation (e.g. tests/API use).
    cfg.max_coalesce_gap = cfg.max_coalesce_gap.min(4096);
    cfg.max_coalesce_chunk = cfg.max_coalesce_chunk.clamp(8, 65_536);
    cfg.poll_rate_hz = cfg.poll_rate_hz.clamp(50, 20_000);
    let mut plan: Vec<PlannedReadChunk> = build_read_plan(
        &active_vars,
        cfg.max_coalesce_gap,
        cfg.max_coalesce_chunk,
        &cfg.memory_regions,
    );
    let mut read_buf = vec![0u8; cfg.max_coalesce_chunk.clamp(1024, 65_536)];
    let mut poll_rate_hz = cfg.poll_rate_hz;
    let mut paused = false;
    let mut consecutive_errors: u32 = 0;

    {
        let mut s = stats.write();
        s.watched_vars = active_vars.len();
        s.coalesced_chunks = plan.len();
    }

    let session_start = Instant::now();
    let mut last_tick = session_start;
    let mut next_deadline = session_start;
    let mut rate_window_start = session_start;
    let mut rate_window_batches: u64 = 0;
    let mut total_samples: u64 = 0;
    let mut dropped_packets: u64 = 0;
    let mut write_count: u64 = 0;

    let mut logs_scratch = Vec::with_capacity(16);
    let mut traces_scratch = Vec::with_capacity(32);
    let mut sdk_bytes_scratch = Vec::with_capacity(512);

    loop {
        // 1. Drain control commands
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ControlCmd::SetWatchedVars(new_vars) => {
                    active_vars = new_vars;
                    plan = build_read_plan(
                        &active_vars,
                        cfg.max_coalesce_gap,
                        cfg.max_coalesce_chunk,
                        &cfg.memory_regions,
                    );
                    let max_needed = plan.iter().map(|c| c.byte_len).max().unwrap_or(64);
                    if read_buf.len() < max_needed {
                        read_buf.resize(max_needed, 0);
                    }
                    let mut s = stats.write();
                    s.watched_vars = active_vars.len();
                    s.coalesced_chunks = plan.len();
                }
                ControlCmd::SetMemoryRegions(new_regions) => {
                    cfg.memory_regions = new_regions;
                    plan = build_read_plan(
                        &active_vars,
                        cfg.max_coalesce_gap,
                        cfg.max_coalesce_chunk,
                        &cfg.memory_regions,
                    );
                    let max_needed = plan.iter().map(|c| c.byte_len).max().unwrap_or(64);
                    if read_buf.len() < max_needed {
                        read_buf.resize(max_needed, 0);
                    }
                    stats.write().coalesced_chunks = plan.len();
                }
                ControlCmd::Write(w) => match validate_write_command(&w, &cfg.memory_regions) {
                    Ok(checked) => match transport.write_variable(&checked) {
                        Ok(()) => {
                            write_count += 1;
                            stats.write().last_error = None;
                        }
                        Err(e) => stats.write().last_error = Some(e.to_string()),
                    },
                    Err(e) => stats.write().last_error = Some(e),
                },
                ControlCmd::SetPollRateHz(hz) => {
                    poll_rate_hz = hz.clamp(50, 20_000);
                }
                ControlCmd::Pause => {
                    paused = true;
                    stats.write().paused = true;
                }
                ControlCmd::Resume => {
                    paused = false;
                    last_tick = Instant::now();
                    stats.write().paused = false;
                }
                ControlCmd::Shutdown => return,
                other => transport.handle_special_cmd(&other),
            }
        }

        // 2. Priority Live Tuning write queue: ALWAYS drain before sampling cycle!
        while let Ok(write_cmd) = write_rx.try_recv() {
            match validate_write_command(&write_cmd, &cfg.memory_regions) {
                Ok(checked) => match transport.write_variable(&checked) {
                    Ok(()) => {
                        write_count += 1;
                        stats.write().last_error = None;
                    }
                    Err(e) => stats.write().last_error = Some(e.to_string()),
                },
                Err(e) => {
                    stats.write().last_error = Some(e);
                }
            }
        }

        if paused {
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        // 3. Advance transport tick (no-op on real hardware; advances physics on Mock FOC Motor)
        let now = Instant::now();
        let dt_s = now.duration_since(last_tick).as_secs_f64();
        last_tick = now;
        transport.tick(dt_s);

        let now_s = now.duration_since(session_start).as_secs_f64();

        // 4. Execute coalesced memory reads
        if !plan.is_empty() {
            let mut batch_samples = Vec::with_capacity(active_vars.len());
            let mut chunk_errors: Vec<String> = Vec::new();
            let mut successful_chunks = 0usize;
            for chunk in &plan {
                match transport.read_memory_chunk(chunk, &mut read_buf[..chunk.byte_len]) {
                    Ok(()) => {
                        match extract_samples_from_chunk(chunk, &read_buf[..chunk.byte_len]) {
                            Ok(pts) => {
                                successful_chunks += 1;
                                batch_samples.extend(pts);
                            }
                            Err(e) => {
                                chunk_errors.push(e.to_string());
                            }
                        }
                    }
                    Err(e) => {
                        chunk_errors.push(e.to_string());
                    }
                }
            }

            // Only declare the transport disconnected when *every* planned chunk fails.
            // A single unmapped/stale variable must not freeze all other healthy channels.
            if successful_chunks == 0 {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let mut s = stats.write();
                if let Some(err) = chunk_errors.last() {
                    s.last_error = Some(err.clone());
                }
                if consecutive_errors >= 3 {
                    s.connected = false;
                    s.sample_rate_hz = 0.0;
                }
                drop(s);
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            consecutive_errors = 0;
            {
                let mut s = stats.write();
                s.connected = true;
                s.last_error = if chunk_errors.is_empty() {
                    None
                } else {
                    Some(format!(
                        "{} of {} read chunks failed: {}",
                        chunk_errors.len(),
                        plan.len(),
                        chunk_errors[0]
                    ))
                };
            }

            if !batch_samples.is_empty() {
                total_samples += batch_samples.len() as u64;
                rate_window_batches += 1;
                let batch = SampleBatch {
                    timestamp_s: now_s,
                    device_timestamp_us: None,
                    samples: batch_samples,
                };
                if batch_tx.try_send(batch).is_err() {
                    dropped_packets += 1;
                }
            }
        }

        // 5. Poll auxiliary RTT logs, RTOS traces, and Tier-3 RTT Ch1 capture bytes
        logs_scratch.clear();
        traces_scratch.clear();
        sdk_bytes_scratch.clear();
        transport.poll_auxiliary(
            now_s,
            &mut logs_scratch,
            &mut traces_scratch,
            &mut sdk_bytes_scratch,
        );
        for log in logs_scratch.drain(..) {
            let _ = aux_tx.try_send(AuxEvent::Log(log));
        }
        for trace in traces_scratch.drain(..) {
            let _ = aux_tx.try_send(AuxEvent::Trace(trace));
        }
        if !sdk_bytes_scratch.is_empty() {
            let _ = aux_tx.try_send(AuxEvent::TargetSdkBytes(sdk_bytes_scratch.clone()));
        }

        // 6. Update rolling stats every 250ms
        let rate_elapsed = now.duration_since(rate_window_start).as_secs_f64();
        if rate_elapsed >= 0.25 {
            let hz = rate_window_batches as f64 / rate_elapsed;
            let mut s = stats.write();
            s.sample_rate_hz = hz;
            s.total_samples = total_samples;
            s.dropped_packets = dropped_packets;
            s.write_count = write_count;
            rate_window_start = now;
            rate_window_batches = 0;
        }

        // 7. Pace polling interval accurately to target `poll_rate_hz` without burning CPU
        let target_period = Duration::from_secs_f64(1.0 / poll_rate_hz as f64);
        next_deadline += target_period;
        let now_end = Instant::now();
        if next_deadline + Duration::from_millis(50) < now_end {
            // Fell far behind (e.g. after pause or OS sleep); resync deadline.
            next_deadline = now_end;
        }
        loop {
            let cur = Instant::now();
            if cur >= next_deadline {
                break;
            }
            let rem = next_deadline - cur;
            if rem > Duration::from_millis(2) {
                thread::sleep(rem - Duration::from_millis(1));
            } else if rem > Duration::from_micros(60) {
                thread::sleep(Duration::from_micros(50));
            } else {
                std::hint::spin_loop();
            }
        }
    }
}

/// Validates a live write against variable type, read-only metadata, and memory region
/// permissions before it reaches the transport. Returns the exact engineering value that
/// represents the validated typed scalar (so integer rounding is visible to callers).
fn validate_write_command(
    cmd: &WriteCommand,
    regions: &[MemoryRegion],
) -> Result<WriteCommand, String> {
    if cmd.var.read_only {
        return Err(format!(
            "variable '{}' is read-only",
            cmd.var.canonical_path
        ));
    }
    if !is_write_permitted(cmd.var.address, cmd.var.value_type.byte_size(), regions) {
        return Err(format!(
            "variable '{}' overlaps a declared read-only memory region",
            cmd.var.canonical_path
        ));
    }
    let raw = cmd.var.unapply_scaling(cmd.value.as_f64());
    cmd.var
        .value_type
        .try_from_f64(raw)
        .map_err(|e| format!("invalid value for '{}': {e}", cmd.var.canonical_path))?;
    // Forward the original engineering value so the transport repeats the same single
    // unscale -> strict conversion without an apply/unapply round-trip at scaled bounds.
    Ok(cmd.clone())
}
