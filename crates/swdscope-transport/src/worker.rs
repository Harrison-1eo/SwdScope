use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use swdscope_core::{
    ActiveVar, ControlCmd, MemoryRegion, SampleBatch, ScalarValue, TerminalLine, TraceEvent,
    TransportStats, WriteCommand, WriteFeedback, is_safe_sram_region, is_write_permitted,
};

use crate::coalescer::{PlannedReadChunk, build_read_plan, extract_samples_from_chunk};
use crate::lease;
use crate::probe_backend::TargetTransport;
use crate::write_guard::{PreparedWrite, prepare_write_value};

const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(500);
const AUX_QUEUE_CAPACITY: usize = 2048;
const MAX_PENDING_WRITES: usize = 256;
const MAX_ORDERED_CONTROLS: usize = 64;
const READ_FAILURE_THRESHOLD: u32 = 3;

/// Extended worker diagnostics not yet represented in `core::TransportStats`.
///
/// `TransportStats::total_samples` and `sample_rate_hz` now describe samples actually
/// delivered to the UI pipeline; the fields below additionally expose attempted and
/// dropped work. Auxiliary-event and write-queue drops used to be completely silent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportWorkerDiagnostics {
    pub attempted_batches: u64,
    pub attempted_samples: u64,
    pub delivered_samples: u64,
    pub dropped_samples: u64,
    pub aux_dropped_logs: u64,
    pub aux_dropped_traces: u64,
    pub aux_dropped_sdk_chunks: u64,
    pub aux_dropped_sdk_bytes: u64,
    pub write_superseded: u64,
    pub write_rejected_queue_full: u64,
    pub write_rejected_paused: u64,
    pub write_rejected_reconnecting: u64,
    /// Writes drained from the mailbox (or submitted after shutdown began) that never
    /// reached the target. Every one has an explicit failure receipt.
    #[serde(default)]
    pub write_rejected_stopped: u64,
    /// Writes whose transport execution panicked (caught at the worker boundary). The
    /// failure receipt reports that the write may or may not have reached the target and
    /// asks the caller to reconnect/read back before retrying.
    #[serde(default)]
    pub write_interrupted_panicked: u64,
    /// `TriggerStepResponse` baselines rejected by the transport's pre-step validation
    /// (for example a Mock operating point that is not physically steady-state).
    #[serde(default)]
    pub step_baseline_rejected: u64,
    pub control_dropped: u64,
}

#[derive(Default)]
struct WriteMailbox {
    pending: VecDeque<WriteCommand>,
    superseded: u64,
    rejected_full: u64,
    /// Linearizes Pause/Resume with submissions in `send_write`: while true every new
    /// write is rejected immediately at the API boundary instead of waiting in the queue
    /// and accidentally executing after a later Resume.
    pause_gate: bool,
    /// Set synchronously when a new session snapshot is submitted; all old
    /// queued writes are drained with receipts and new submissions are refused
    /// until the worker has installed the new variable/memory generation.
    reload_pending: bool,
    reload_generation: u64,
    /// Set under this mailbox lock when the worker exits. A submission racing with
    /// shutdown either enqueues before this flag (and is drained into failure receipts by
    /// `WorkerRunGuard`) or observes it here and receives an immediate failure receipt.
    closed: bool,
}

impl WriteMailbox {
    fn push(&mut self, command: WriteCommand, feedback: &Mutex<VecDeque<WriteFeedback>>) {
        // While the probe is stalled the user may drag a slider many times. Keep only
        // the newest desired value per watched variable rather than replaying every
        // stale intermediate write after recovery.
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|queued| queued.var_id == command.var_id)
        {
            *existing = command;
            self.superseded = self.superseded.saturating_add(1);
            return;
        }
        if self.pending.len() >= MAX_PENDING_WRITES
            && let Some(evicted) = self.pending.pop_front()
        {
            self.rejected_full = self.rejected_full.saturating_add(1);
            push_write_feedback(
                feedback,
                write_error_feedback(
                    &evicted,
                    format!(
                        "live-tuning write to '{}' was dropped before reaching the target: \
                         pending tuning queue exceeded {} entries; reissue it after the probe recovers",
                        evicted.var.canonical_path, MAX_PENDING_WRITES
                    ),
                ),
            );
        }
        self.pending.push_back(command);
    }

    fn drain(&mut self) -> VecDeque<WriteCommand> {
        std::mem::take(&mut self.pending)
    }
}

#[derive(Default)]
struct PendingControls {
    watched_vars: Option<Vec<ActiveVar>>,
    memory_regions: Option<Vec<MemoryRegion>>,
    session_snapshot: Option<SessionSnapshot>,
    poll_rate_hz: Option<u32>,
    pause: Option<bool>,
    shutdown: bool,
    ordered: VecDeque<ControlCmd>,
}

#[derive(Debug, Clone)]
struct SessionSnapshot {
    watched_vars: Vec<ActiveVar>,
    memory_regions: Vec<MemoryRegion>,
    rtt_address: Option<Option<u64>>,
}

#[derive(Default)]
struct ControlMailbox {
    pending: PendingControls,
    dropped_ordered: u64,
}

impl ControlMailbox {
    fn push(&mut self, command: ControlCmd) {
        match command {
            ControlCmd::SetWatchedVars(vars) => self.pending.watched_vars = Some(vars),
            ControlCmd::SetMemoryRegions(regions) => self.pending.memory_regions = Some(regions),
            ControlCmd::SetSessionSnapshot {
                watched_vars,
                memory_regions,
                rtt_address,
            } => {
                // A snapshot supersedes any older independent half-update that has
                // not been consumed yet. Newer independent updates after the snapshot
                // still override the corresponding field below.
                self.pending.watched_vars = None;
                self.pending.memory_regions = None;
                self.pending.session_snapshot = Some(SessionSnapshot {
                    watched_vars,
                    memory_regions,
                    rtt_address,
                });
            }
            ControlCmd::SetPollRateHz(hz) => self.pending.poll_rate_hz = Some(hz),
            ControlCmd::Pause => self.pending.pause = Some(true),
            ControlCmd::Resume => self.pending.pause = Some(false),
            ControlCmd::Shutdown => self.pending.shutdown = true,
            other => {
                if self.pending.ordered.len() >= MAX_ORDERED_CONTROLS {
                    self.pending.ordered.pop_front();
                    self.dropped_ordered = self.dropped_ordered.saturating_add(1);
                }
                self.pending.ordered.push_back(other);
            }
        }
    }

    fn take(&mut self) -> PendingControls {
        std::mem::take(&mut self.pending)
    }
}

/// Auxiliary telemetry events emitted by the I/O worker alongside sampled memory values.
#[derive(Debug, Clone)]
pub enum AuxEvent {
    Log(TerminalLine),
    Trace(TraceEvent),
    TargetSdkBytes(Vec<u8>),
    /// A lost physical session was re-established; target timestamps/sequence numbers
    /// (and RTT SDK decoders) must start a fresh timeline.
    SessionReset,
    /// A Tier-3 SDK telemetry chunk was dropped because the auxiliary queue was full.
    /// This is a discontinuity only for the SDK stream: it must reset the SDK decoder /
    /// clock timing without invalidating unrelated RTT/UART text decoders and CSV schemas.
    SdkChunkGap,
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
    control_mailbox: Arc<Mutex<ControlMailbox>>,
    write_mailbox: Arc<Mutex<WriteMailbox>>,
    batch_rx: Receiver<SampleBatch>,
    aux_rx: Receiver<AuxEvent>,
    stats: Arc<RwLock<TransportStats>>,
    diagnostics: Arc<Mutex<TransportWorkerDiagnostics>>,
    write_feedback: Arc<Mutex<VecDeque<WriteFeedback>>>,
    stop: Arc<AtomicBool>,
    terminated: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    worker_lease_id: Option<u64>,
}

/// Release the worker's OS-backed lease when its thread actually exits. A worker that
/// timed out during `Drop` keeps owning its slot until the blocking probe call returns.
struct WorkerRegistration {
    id: u64,
}

impl Drop for WorkerRegistration {
    fn drop(&mut self) {
        lease::release_worker_lease(self.id);
    }
}

/// Finalizes a worker on every exit path, including unintended early returns and panic.
/// The mailbox is closed under its own lock, then every residual write is converted to a
/// failure receipt before `terminated` becomes visible to callers. This is the single
/// linearization point shared with `send_write`/`send_cmd(Write)`.
struct WorkerRunGuard {
    terminated: Arc<AtomicBool>,
    stats: Arc<RwLock<TransportStats>>,
    write_mailbox: Arc<Mutex<WriteMailbox>>,
    write_feedback: Arc<Mutex<VecDeque<WriteFeedback>>>,
    diagnostics: Arc<Mutex<TransportWorkerDiagnostics>>,
}

impl Drop for WorkerRunGuard {
    fn drop(&mut self) {
        let pending = {
            let mut mailbox = self.write_mailbox.lock();
            mailbox.closed = true;
            mailbox.drain()
        };
        for command in pending {
            push_write_feedback(
                &self.write_feedback,
                write_error_feedback(
                    &command,
                    format!(
                        "live-tuning write to '{}' was not sent: the transport worker stopped \
                         before reaching the target; reconnect the probe and reissue it",
                        command.var.canonical_path
                    ),
                ),
            );
            bump_diagnostics(&self.diagnostics, |d| {
                d.write_rejected_stopped = d.write_rejected_stopped.saturating_add(1);
            });
        }
        // Normal exits already published final counters in `io_worker_loop`; this also
        // covers an unexpected panic so no consumer can keep displaying a stale live rate.
        let delivered = self.diagnostics.lock().delivered_samples;
        let mut stats = self.stats.write();
        stats.sample_rate_hz = 0.0;
        if delivered > stats.total_samples {
            stats.total_samples = delivered;
        }
        drop(stats);
        self.terminated.store(true, Ordering::Release);
    }
}

impl TransportWorkerHandle {
    /// True while a worker that timed out during Drop is still executing a
    /// synchronous probe/RTT call. Normal active workers are not counted here;
    /// `spawn` separately refuses any duplicate slot for the same exclusivity key.
    pub fn has_detached_worker() -> bool {
        lease::any_detached_worker()
    }
}

impl TransportWorkerHandle {
    pub fn spawn(
        transport: Box<dyn TargetTransport>,
        initial_vars: Vec<ActiveVar>,
        cfg: TransportWorkerConfig,
    ) -> std::io::Result<Self> {
        Self::spawn_with_initial_paused(transport, initial_vars, cfg, false)
    }

    /// Spawns the I/O worker with an explicit initial STOP state. A worker spawned
    /// paused publishes `paused = true` immediately, keeps the write gate closed
    /// before the thread starts polling, and never emits a sample that could slip
    /// in before an asynchronous `Pause` command is acknowledged.
    pub fn spawn_with_initial_paused(
        transport: Box<dyn TargetTransport>,
        initial_vars: Vec<ActiveVar>,
        cfg: TransportWorkerConfig,
        initial_paused: bool,
    ) -> std::io::Result<Self> {
        let exclusivity_key = transport.exclusivity_key();
        let exclusive = transport.requires_exclusive_session();
        let worker_lease_id = if exclusive {
            Some(lease::acquire_worker_lease(&exclusivity_key)?)
        } else {
            None
        };
        let registration = worker_lease_id.map(|id| WorkerRegistration { id });
        let control_mailbox = Arc::new(Mutex::new(ControlMailbox::default()));
        let control_mailbox_worker = Arc::clone(&control_mailbox);
        let write_mailbox = Arc::new(Mutex::new(WriteMailbox {
            pause_gate: initial_paused,
            ..WriteMailbox::default()
        }));
        let write_mailbox_worker = Arc::clone(&write_mailbox);
        let diagnostics = Arc::new(Mutex::new(TransportWorkerDiagnostics::default()));
        let diagnostics_worker = Arc::clone(&diagnostics);
        let (batch_tx, batch_rx) =
            bounded::<SampleBatch>(cfg.batch_channel_capacity.clamp(64, 65_536));
        let (aux_tx, aux_rx) = bounded::<AuxEvent>(AUX_QUEUE_CAPACITY);

        let initial_stats = TransportStats {
            connected: true,
            paused: initial_paused,
            probe_name: transport.probe_name(),
            target_name: transport.target_name(),
            swd_speed_khz: transport.swd_speed_khz(),
            watched_vars: initial_vars.len(),
            ..Default::default()
        };
        let stats = Arc::new(RwLock::new(initial_stats));
        let stats_worker = Arc::clone(&stats);
        let write_feedback = Arc::new(Mutex::new(VecDeque::new()));
        let write_feedback_worker = Arc::clone(&write_feedback);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let terminated = Arc::new(AtomicBool::new(false));
        let terminated_worker = Arc::clone(&terminated);

        let thread = thread::Builder::new()
            .name("swdscope-io-worker".into())
            .spawn(move || {
                let _registration = registration;
                let _run_guard = WorkerRunGuard {
                    terminated: Arc::clone(&terminated_worker),
                    stats: Arc::clone(&stats_worker),
                    write_mailbox: Arc::clone(&write_mailbox_worker),
                    write_feedback: Arc::clone(&write_feedback_worker),
                    diagnostics: Arc::clone(&diagnostics_worker),
                };
                let stats_for_panic = Arc::clone(&stats_worker);
                let mailbox_for_panic = Arc::clone(&write_mailbox_worker);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    io_worker_loop(
                        transport,
                        initial_vars,
                        cfg,
                        control_mailbox_worker,
                        write_mailbox_worker,
                        batch_tx,
                        aux_tx,
                        stats_worker,
                        diagnostics_worker,
                        write_feedback_worker,
                        stop_worker,
                        worker_lease_id,
                        initial_paused,
                    );
                }));
                if outcome.is_err() {
                    // A transport panic outside the already-guarded write path
                    // used to kill the thread while stats still claimed a live
                    // connection. Publish an explicit terminal error; the guard
                    // below then drains queued writes with failure receipts.
                    mailbox_for_panic.lock().closed = true;
                    let mut s = stats_for_panic.write();
                    s.connected = false;
                    s.reconnecting = false;
                    s.paused = false;
                    s.sample_rate_hz = 0.0;
                    s.last_error = Some(
                        "transport worker panicked during a device operation; disconnected — \
                         reconnect the probe before issuing more reads or writes"
                            .into(),
                    );
                }
            })?;

        Ok(Self {
            control_mailbox,
            write_mailbox,
            batch_rx,
            aux_rx,
            stats,
            diagnostics,
            write_feedback,
            stop,
            terminated,
            thread: Some(thread),
            worker_lease_id,
        })
    }

    pub fn send_cmd(&self, cmd: ControlCmd) {
        // Writes use the write mailbox even after termination so every submission receives
        // an explicit failure receipt. Never silently drop a `ControlCmd::Write`.
        if let ControlCmd::Write(command) = cmd {
            self.send_write(command);
            return;
        }
        if self.terminated.load(Ordering::Acquire) {
            return;
        }
        match cmd {
            ControlCmd::Shutdown => {
                self.stop.store(true, Ordering::Release);
                self.control_mailbox.lock().push(ControlCmd::Shutdown);
            }
            ControlCmd::Pause => {
                // Pause is a submission-time gate. Any queued writes are rejected now, and
                // every write submitted from this point until Resume receives an immediate
                // paused receipt. They can therefore never be replayed simply because a
                // later Resume reached the worker first.
                //
                // Publishing Pause to the control mailbox happens inside the same
                // write-mailbox critical section as closing the gate. Resume already uses
                // the same write -> control lock order when it publishes Resume before
                // reopening the gate, so the control mailbox can never receive Resume then
                // a late Pause from a preempted caller after the gate was reopened. That
                // old interleaving could leave the worker paused=true with gate=false.
                let rejected = {
                    let mut mailbox = self.write_mailbox.lock();
                    mailbox.pause_gate = true;
                    self.control_mailbox.lock().push(ControlCmd::Pause);
                    mailbox.drain()
                };
                let rejected_count = rejected.len() as u64;
                if rejected_count > 0 {
                    bump_diagnostics(&self.diagnostics, |d| {
                        d.write_rejected_paused =
                            d.write_rejected_paused.saturating_add(rejected_count);
                    });
                }
                for command in rejected {
                    push_write_feedback(
                        &self.write_feedback,
                        write_error_feedback(
                            &command,
                            format!(
                                "live-tuning write to '{}' was rejected: acquisition is paused \
                                 (STOP); press RUN before tuning",
                                command.var.canonical_path
                            ),
                        ),
                    );
                }
            }
            ControlCmd::Resume => {
                // Publish Resume to the control mailbox before opening the write gate.
                // Both operations hold the write-mailbox lock, giving send_write a total
                // order: pre-Pause and paused submissions were rejected; submissions after
                // this call are ordinary post-resume writes.
                let mut mailbox = self.write_mailbox.lock();
                self.control_mailbox.lock().push(ControlCmd::Resume);
                mailbox.pause_gate = false;
            }
            other => self.control_mailbox.lock().push(other),
        }
    }

    /// Enqueues a high-priority Live Tuning write. When the I/O thread is stalled, newer
    /// values for the same variable replace older pending ones (latest-wins); the pending
    /// queue is bounded and evicted writes receive an explicit error receipt.
    pub fn send_write(&self, write: WriteCommand) {
        let mut mailbox = self.write_mailbox.lock();
        let stopped = mailbox.closed
            || self.terminated.load(Ordering::Acquire)
            || self.stop.load(Ordering::Acquire);
        if stopped {
            drop(mailbox);
            push_write_feedback(
                &self.write_feedback,
                write_error_feedback(
                    &write,
                    format!(
                        "live-tuning write to '{}' failed: the transport worker is no longer \
                         running; reconnect the probe",
                        write.var.canonical_path
                    ),
                ),
            );
            bump_diagnostics(&self.diagnostics, |d| {
                d.write_rejected_stopped = d.write_rejected_stopped.saturating_add(1);
            });
            return;
        }
        if mailbox.reload_pending {
            drop(mailbox);
            push_write_feedback(
                &self.write_feedback,
                write_error_feedback(
                    &write,
                    format!(
                        "live-tuning write to '{}' was rejected: a session/ELF reload is pending; wait for the new symbol table to become active",
                        write.var.canonical_path
                    ),
                ),
            );
            bump_diagnostics(&self.diagnostics, |d| {
                d.write_superseded = d.write_superseded.saturating_add(1);
            });
            return;
        }
        if mailbox.pause_gate {
            drop(mailbox);
            push_write_feedback(
                &self.write_feedback,
                write_error_feedback(
                    &write,
                    format!(
                        "live-tuning write to '{}' was rejected: acquisition is paused (STOP); \
                         press RUN before tuning",
                        write.var.canonical_path
                    ),
                ),
            );
            bump_diagnostics(&self.diagnostics, |d| {
                d.write_rejected_paused = d.write_rejected_paused.saturating_add(1);
            });
            return;
        }
        mailbox.push(write, &self.write_feedback);
    }

    /// Atomically starts a new session generation: queued writes from the old
    /// symbol/memory map are cancelled before the replacement snapshot is made
    /// visible, and new writes are gated until that snapshot is installed.
    pub fn send_session_snapshot(
        &self,
        watched_vars: Vec<ActiveVar>,
        memory_regions: Vec<MemoryRegion>,
        rtt_address: Option<Option<u64>>,
    ) {
        // Hold the write mailbox lock across both the generation bump and the
        // control enqueue (same write -> control lock order as Pause/Resume).
        // The worker reads both under the same order, so a generation can never
        // be observed without its corresponding snapshot.
        let rejected = {
            let mut mailbox = self.write_mailbox.lock();
            mailbox.reload_generation = mailbox.reload_generation.wrapping_add(1);
            mailbox.reload_pending = true;
            let rejected = mailbox.drain();
            self.control_mailbox
                .lock()
                .push(ControlCmd::SetSessionSnapshot {
                    watched_vars,
                    memory_regions,
                    rtt_address,
                });
            rejected
        };
        let rejected_count = rejected.len() as u64;
        if rejected_count > 0 {
            bump_diagnostics(&self.diagnostics, |d| {
                d.write_superseded = d.write_superseded.saturating_add(rejected_count);
            });
        }
        for command in rejected {
            push_write_feedback(
                &self.write_feedback,
                write_error_feedback(
                    &command,
                    format!(
                        "live-tuning write to '{}' was cancelled before reaching the target: the ELF/session was reloaded and the old address/type may no longer be valid",
                        command.var.canonical_path
                    ),
                ),
            );
        }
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

    /// True until the I/O thread has actually exited (normal shutdown, fatal reconnect
    /// refusal, or an intentional `Shutdown` command). A detached worker still counts
    /// as running until its blocking probe call returns.
    pub fn is_running(&self) -> bool {
        !self.terminated.load(Ordering::Acquire)
    }

    /// Snapshot extended delivery/queue/drop counters. Counts kept inside the mailboxes
    /// are merged at read time so they remain monotonic without shared writes per call.
    pub fn diagnostics_snapshot(&self) -> TransportWorkerDiagnostics {
        let mut snapshot = self.diagnostics.lock().clone();
        {
            let control = self.control_mailbox.lock();
            snapshot.control_dropped = snapshot
                .control_dropped
                .saturating_add(control.dropped_ordered);
        }
        {
            let writes = self.write_mailbox.lock();
            snapshot.write_superseded = snapshot.write_superseded.saturating_add(writes.superseded);
            snapshot.write_rejected_queue_full = snapshot
                .write_rejected_queue_full
                .saturating_add(writes.rejected_full);
        }
        snapshot
    }

    /// Drain all live-tuning write receipts accumulated since the previous UI frame.
    pub fn take_write_feedback(&self) -> Vec<WriteFeedback> {
        self.write_feedback.lock().drain(..).collect()
    }
}

impl Drop for TransportWorkerHandle {
    fn drop(&mut self) {
        // Signal cooperative stop before the queued Shutdown so even a worker blocked on a
        // full aux queue / between commands exits promptly. Never wait unboundedly for a
        // probe-rs call that is stuck in the OS/USB stack: detach after a bounded grace.
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                // The worker's RAII registration keeps the exclusivity slot
                // reserved until the blocking call returns and the thread exits.
                if let Some(id) = self.worker_lease_id {
                    lease::mark_worker_detached(id);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn io_worker_loop(
    mut transport: Box<dyn TargetTransport>,
    mut active_vars: Vec<ActiveVar>,
    mut cfg: TransportWorkerConfig,
    control_mailbox: Arc<Mutex<ControlMailbox>>,
    write_mailbox: Arc<Mutex<WriteMailbox>>,
    batch_tx: Sender<SampleBatch>,
    aux_tx: Sender<AuxEvent>,
    stats: Arc<RwLock<TransportStats>>,
    diagnostics: Arc<Mutex<TransportWorkerDiagnostics>>,
    write_feedback: Arc<Mutex<VecDeque<WriteFeedback>>>,
    stop: Arc<AtomicBool>,
    worker_lease_id: Option<u64>,
    initial_paused: bool,
) {
    // Defensive clamps even if a caller bypasses project-config validation (tests/API use).
    cfg.max_coalesce_gap = cfg.max_coalesce_gap.min(4096);
    cfg.max_coalesce_chunk = cfg.max_coalesce_chunk.clamp(8, 65_536);
    cfg.poll_rate_hz = cfg.poll_rate_hz.clamp(50, 20_000);
    let mut read_buf = vec![0u8; cfg.max_coalesce_chunk.clamp(1024, 65_536)];
    let (mut plan, mut blocked_vars) = rebuild_read_plan(&active_vars, &cfg, &mut read_buf);
    let mut poll_rate_hz = cfg.poll_rate_hz;
    let mut paused = initial_paused;
    let mut last_command_error: Option<String> = None;
    let mut consecutive_errors: u32 = 0;
    let mut reconnect_at: Option<Instant> = None;
    let mut reconnect_backoff = Duration::from_secs(2);
    let mut session_reset_pending = false;
    let mut sdk_gap_pending = false;
    // False means the old session was declared lost and reconnect must succeed before
    // reads/writes may touch the target again. True includes "reattached, waiting for the
    // first successful memory read" (where stats.reconnecting remains true).
    let mut transport_attached = true;

    {
        let mut s = stats.write();
        s.watched_vars = active_vars.len();
        s.coalesced_chunks = plan.len();
        if let Some(warning) = blocked_vars_warning(blocked_vars) {
            s.last_error = Some(warning);
        }
    }

    let session_start = Instant::now();
    let mut last_tick = session_start;
    let mut next_deadline = session_start;
    let mut rate_window_start = session_start;
    let mut rate_window_samples: u64 = 0;
    let mut total_samples: u64 = 0;
    let mut dropped_packets: u64 = 0;
    let mut write_count: u64 = 0;

    let mut logs_scratch = Vec::with_capacity(16);
    let mut traces_scratch = Vec::with_capacity(32);
    let mut sdk_bytes_scratch = Vec::with_capacity(512);

    'io: loop {
        if stop.load(Ordering::Acquire) {
            break 'io;
        }
        // A SessionReset / SDK chunk-gap marker must not block the real-time I/O thread
        // when telemetry is full. Retry opportunistically here; later telemetry is held
        // back until the marker lands so the pipeline never sees post-reset bytes first.
        try_flush_pending_marker(&mut session_reset_pending, &mut sdk_gap_pending, &aux_tx);

        // 1. Drain coalesced control snapshots and bounded ordered commands.
        let (controls, snapshot_generation) = {
            // Same write -> control lock order as send_session_snapshot/Pause:
            // generation and its snapshot are observed as one atomic pair.
            let mailbox = write_mailbox.lock();
            (control_mailbox.lock().take(), mailbox.reload_generation)
        };
        if controls.shutdown || stop.load(Ordering::Acquire) {
            break 'io;
        }
        let mut plan_changed = false;
        let mut snapshot_installed = false;
        if let Some(snapshot) = controls.session_snapshot {
            if validate_memory_regions(&snapshot.memory_regions) {
                cfg.memory_regions = snapshot.memory_regions;
                active_vars = snapshot.watched_vars;
                (plan, blocked_vars) = rebuild_read_plan(&active_vars, &cfg, &mut read_buf);
                plan_changed = true;
                snapshot_installed = true;
                if let Some(addr) = snapshot.rtt_address {
                    match transport.set_rtt_address(addr) {
                        Ok(()) => last_command_error = None,
                        Err(e) => {
                            let message =
                                format!("failed to update RTT control-block address: {e}");
                            last_command_error = Some(message.clone());
                            stats.write().last_error = Some(message);
                        }
                    }
                }
            } else {
                let message = "refusing invalid memory regions in session snapshot; previous session map kept; write gate remains closed until a valid snapshot is installed";
                last_command_error = Some(message.into());
                stats.write().last_error = last_command_error.clone();
            }
            // Only reopen writes if no newer reload generation was submitted
            // while this snapshot was being applied.
            let mut mailbox = write_mailbox.lock();
            if snapshot_installed && mailbox.reload_generation == snapshot_generation {
                mailbox.reload_pending = false;
            }
        }
        if let Some(new_vars) = controls.watched_vars {
            active_vars = new_vars;
            (plan, blocked_vars) = rebuild_read_plan(&active_vars, &cfg, &mut read_buf);
            plan_changed = true;
        }
        if let Some(new_regions) = controls.memory_regions {
            if validate_memory_regions(&new_regions) {
                cfg.memory_regions = new_regions;
                (plan, blocked_vars) = rebuild_read_plan(&active_vars, &cfg, &mut read_buf);
                plan_changed = true;
            } else {
                stats.write().last_error =
                    Some("refusing invalid memory regions; previous session map kept".into());
            }
        }
        if plan_changed {
            let mut s = stats.write();
            s.watched_vars = active_vars.len();
            s.coalesced_chunks = plan.len();
            // Always recompute this warning. Previously clearing all blocked vars while
            // paused left the stale "not being read" warning on screen until Resume.
            s.last_error = if last_command_error.is_some() {
                last_command_error.clone()
            } else {
                blocked_vars_warning(blocked_vars)
            };
        }
        if let Some(hz) = controls.poll_rate_hz {
            poll_rate_hz = hz.clamp(50, 20_000);
        }
        if let Some(pause) = controls.pause {
            let was_paused = paused;
            paused = pause;
            if !paused {
                let resumed_at = Instant::now();
                last_tick = resumed_at;
                // A new resume window must not inherit the pre-pause elapsed time or
                // delivered-sample count.
                rate_window_start = resumed_at;
                rate_window_samples = 0;
            }
            let mut s = stats.write();
            s.paused = paused;
            if paused && !was_paused {
                // Publish the final counters immediately when acquisition stops; the
                // paused loop no longer reaches the rolling metrics block.
                s.sample_rate_hz = 0.0;
                s.total_samples = total_samples;
                s.dropped_packets = dropped_packets;
                s.write_count = write_count;
                rate_window_samples = 0;
                rate_window_start = Instant::now();
            }
        }
        for command in controls.ordered {
            if stop.load(Ordering::Acquire) {
                break 'io;
            }
            match command {
                ControlCmd::SetRttAddress(addr) => match transport.set_rtt_address(addr) {
                    Ok(()) => last_command_error = None,
                    Err(e) => {
                        let message = format!("failed to update RTT control-block address: {e}");
                        last_command_error = Some(message.clone());
                        stats.write().last_error = Some(message);
                    }
                },
                ControlCmd::TriggerStepResponse { target_iq } => {
                    // Validate before letting the transport mutate its simulated plant.
                    // Backends without a simulated steady-state plant accept the baseline
                    // by default; MockFocMotorTarget rejects baselines it cannot hold at
                    // equilibrium instead of pretending the plant is steady-state.
                    match transport.validate_step_baseline(target_iq) {
                        Ok(()) => {
                            last_command_error = None;
                            transport
                                .handle_special_cmd(&ControlCmd::TriggerStepResponse { target_iq });
                        }
                        Err(error) => {
                            let reason = format!("step baseline {target_iq} A rejected: {error}");
                            stats.write().last_error = Some(reason.clone());
                            last_command_error = Some(reason.clone());
                            bump_diagnostics(&diagnostics, |d| {
                                d.step_baseline_rejected =
                                    d.step_baseline_rejected.saturating_add(1);
                            });
                            // Also emit a terminal-visible warning; stats.last_error alone is
                            // cleared/replaced by rolling read diagnostics.
                            // Never let this best-effort warning overtake a queued
                            // SessionReset/SdkChunkGap marker that is still waiting for
                            // aux-queue space; the rejection is already counted and
                            // published through stats.last_error above.
                            if !session_reset_pending && !sdk_gap_pending {
                                let _ = aux_tx.try_send(AuxEvent::Log(TerminalLine {
                                    timestamp_s: now_s_since(&session_start, Instant::now()),
                                    source: "Mock".into(),
                                    text: format!("[WARN] {reason}"),
                                }));
                            }
                        }
                    }
                }
                ControlCmd::ResetSimulation => {
                    last_command_error = None;
                    transport.handle_special_cmd(&ControlCmd::ResetSimulation);
                }
                other => transport.handle_special_cmd(&other),
            }
        }

        // Removing all watched variables must not strand the UI in Reconnecting forever.
        // If reattach already succeeded there is nothing left to prove with a read; if the
        // transport is genuinely detached, the reconnect attempt below still runs.
        if plan.is_empty() && transport_attached && stats.read().reconnecting {
            consecutive_errors = 0;
            reconnect_at = None;
            reconnect_backoff = Duration::from_secs(2);
            let mut s = stats.write();
            s.connected = true;
            s.reconnecting = false;
            s.sample_rate_hz = 0.0;
            s.last_error = blocked_vars_warning(blocked_vars);
        }

        // 2. Priority Live Tuning mailbox: bounded, latest-wins per variable.
        //
        // Commands are removed one at a time rather than taking the whole queue into an
        // unguarded local. If transport execution panics, the in-flight command gets a
        // failure receipt and every still-queued command is drained with a failure receipt
        // before the worker exits; nothing is silently dropped with the unwinding stack.
        const MAX_WRITES_PER_CYCLE: usize = 8;
        let mut writes_this_cycle = 0usize;
        loop {
            if writes_this_cycle >= MAX_WRITES_PER_CYCLE {
                // Keep sampling/tick/RTT/reconnect responsive while a slider
                // drag or automation continuously refills the write mailbox.
                // Remaining writes stay queued in their original order.
                break;
            }
            let mut rejected_paused = Vec::new();
            let command = {
                let mut mailbox = write_mailbox.lock();
                if mailbox.reload_pending {
                    None
                } else if mailbox.pause_gate {
                    // Pause already drained the queue under this lock; this also covers a
                    // command that raced into the mailbox just before the gate closed.
                    // While paused, nothing may be handed to the transport.
                    while let Some(stale) = mailbox.pending.pop_front() {
                        rejected_paused.push(stale);
                    }
                    None
                } else if paused {
                    // Resume has already published Resume and opened the gate, but this
                    // worker iteration has not consumed that control yet. Leave queued
                    // writes in the mailbox until the next iteration applies Resume, so a
                    // write can never execute while the published paused state is true.
                    None
                } else {
                    mailbox.pending.pop_front()
                }
            };
            for stale in rejected_paused {
                reject_paused_write(&stale, &write_feedback, &stats, &diagnostics);
            }
            let Some(command) = command else {
                break;
            };
            if stop.load(Ordering::Acquire) {
                // This command was already removed from the shared mailbox; the thread
                // guard can no longer see it. Convert it into an explicit stopped receipt
                // before leaving; the guard drains the remaining still-queued commands.
                reject_write_command(
                    &command,
                    format!(
                        "live-tuning write to '{}' was not sent: the transport worker stopped \
                         before reaching the target; reconnect the probe and reissue it",
                        command.var.canonical_path
                    ),
                    &write_feedback,
                    &stats,
                );
                bump_diagnostics(&diagnostics, |d| {
                    d.write_rejected_stopped = d.write_rejected_stopped.saturating_add(1);
                });
                break 'io;
            }
            // Defensive authoritative gate checks immediately before touching
            // the target: reload cancellation linearizes before this lock, and
            // Pause may have arrived between popping and executing the command.
            if write_mailbox.lock().reload_pending {
                reject_write_command(
                    &command,
                    format!(
                        "live-tuning write to '{}' was cancelled before reaching the target: the ELF/session was reloaded and the old address/type may no longer be valid",
                        command.var.canonical_path
                    ),
                    &write_feedback,
                    &stats,
                );
                bump_diagnostics(&diagnostics, |d| {
                    d.write_superseded = d.write_superseded.saturating_add(1);
                });
                continue;
            }
            if write_mailbox.lock().pause_gate {
                reject_paused_write(&command, &write_feedback, &stats, &diagnostics);
                continue;
            }
            let reconnecting = !transport_attached || stats.read().reconnecting;
            if reconnecting {
                reject_write_command(
                    &command,
                    format!(
                        "live-tuning write to '{}' was rejected: the probe session is reconnecting; \
                         wait until it is connected again",
                        command.var.canonical_path
                    ),
                    &write_feedback,
                    &stats,
                );
                bump_diagnostics(&diagnostics, |d| {
                    d.write_rejected_reconnecting = d.write_rejected_reconnecting.saturating_add(1);
                });
            } else {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute_write_command(
                        transport.as_mut(),
                        &cfg,
                        &active_vars,
                        &write_feedback,
                        &command,
                        &mut write_count,
                        &stats,
                    );
                }));
                writes_this_cycle += 1;
                if outcome.is_err() {
                    // The transport panicked partway through the write/readback. We cannot
                    // know whether the target accepted the memory transfer before unwinding,
                    // so report that explicit uncertainty instead of losing the receipt.
                    reject_write_command(
                        &command,
                        format!(
                            "live-tuning write to '{}' was interrupted: the transport panicked \
                             while executing it; the write may or may not have reached the \
                             target; reconnect and read back the value before retrying",
                            command.var.canonical_path
                        ),
                        &write_feedback,
                        &stats,
                    );
                    bump_diagnostics(&diagnostics, |d| {
                        d.write_interrupted_panicked =
                            d.write_interrupted_panicked.saturating_add(1);
                    });
                    // Close the mailbox under its lock so no new write can enter, then drain
                    // every remaining queued command one by one with a failure receipt.
                    write_mailbox.lock().closed = true;
                    loop {
                        let next = write_mailbox.lock().pending.pop_front();
                        let Some(unsent) = next else {
                            break;
                        };
                        push_write_feedback(
                            &write_feedback,
                            write_error_feedback(
                                &unsent,
                                format!(
                                    "live-tuning write to '{}' was not sent: the transport worker \
                                     stopped after another write panicked; reconnect the probe \
                                     and reissue it",
                                    unsent.var.canonical_path
                                ),
                            ),
                        );
                        bump_diagnostics(&diagnostics, |d| {
                            d.write_rejected_stopped = d.write_rejected_stopped.saturating_add(1);
                        });
                    }
                    break 'io;
                }
            }
        }

        // 3. Reconnect independently of whether any variables are currently watched.
        // Backoff deadlines are anchored AFTER the potentially blocking reconnect call.
        let mut now = Instant::now();
        if !transport_attached && reconnect_at.is_none_or(|at| now >= at) {
            match transport.reconnect() {
                Ok(()) => {
                    if let Some(id) = worker_lease_id {
                        let new_key = transport.exclusivity_key();
                        if let Err(reason) = lease::rekey_worker_lease(id, &new_key) {
                            let mut s = stats.write();
                            s.connected = false;
                            s.reconnecting = false;
                            s.sample_rate_hz = 0.0;
                            s.last_error = Some(format!(
                                "transport reconnect refused: {reason}; worker stopped to avoid \
                                 dual ownership"
                            ));
                            drop(s);
                            // Returning drops the transport and releases the old slot. No
                            // second worker on the new endpoint is displaced or duplicated.
                            break 'io;
                        }
                    }
                    // Measure host time again: a slow reconnect must consume its own backoff
                    // interval, not the interval preceding the blocking call.
                    let now_after = Instant::now();
                    transport_attached = true;
                    consecutive_errors = 0;
                    last_tick = now_after;
                    rate_window_start = now_after;
                    rate_window_samples = 0;
                    session_reset_pending = true;
                    // A physical SessionReset supersedes a pending SDK-only gap:
                    // resetting the whole session resets the SDK decoder as well.
                    sdk_gap_pending = false;
                    try_flush_pending_marker(
                        &mut session_reset_pending,
                        &mut sdk_gap_pending,
                        &aux_tx,
                    );
                    let mut s = stats.write();
                    s.probe_name = transport.probe_name();
                    s.target_name = transport.target_name();
                    s.swd_speed_khz = transport.swd_speed_khz();
                    if plan.is_empty() {
                        reconnect_at = None;
                        reconnect_backoff = Duration::from_secs(2);
                        s.connected = true;
                        s.reconnecting = false;
                        s.sample_rate_hz = 0.0;
                        s.last_error = blocked_vars_warning(blocked_vars);
                    } else {
                        // A successful attach alone does not prove that reads work (the target
                        // may still be held in reset or bus-faulting). Stay in the reconnecting
                        // state and keep the exponential retry schedule until a read succeeds.
                        s.connected = false;
                        s.reconnecting = true;
                        s.sample_rate_hz = 0.0;
                        s.last_error = Some(
                            "transport reconnected; waiting for the first successful memory read"
                                .into(),
                        );
                        reconnect_at = Some(now_after + reconnect_backoff);
                        reconnect_backoff = reconnect_backoff
                            .saturating_mul(2)
                            .min(Duration::from_secs(30));
                    }
                    drop(s);
                    now = now_after;
                }
                Err(e) => {
                    let now_after = Instant::now();
                    reconnect_at = Some(now_after + reconnect_backoff);
                    reconnect_backoff = reconnect_backoff
                        .saturating_mul(2)
                        .min(Duration::from_secs(30));
                    let mut s = stats.write();
                    s.connected = false;
                    s.reconnecting = true;
                    s.sample_rate_hz = 0.0;
                    s.last_error =
                        Some(format!("connection lost; automatic reconnect failed: {e}"));
                    drop(s);
                    now = now_after;
                }
            }
        }

        // 4. Advance transport tick and execute coalesced memory reads.
        if transport_attached && !paused {
            now = Instant::now();
            let dt_s = now.duration_since(last_tick).as_secs_f64();
            last_tick = now;
            transport.tick(dt_s);
            let now_s = now.duration_since(session_start).as_secs_f64();

            if !plan.is_empty() {
                let mut batch_samples = Vec::with_capacity(active_vars.len());
                let mut chunk_errors: Vec<String> = Vec::new();
                let mut successful_chunks = 0usize;
                let mut read_errors = 0usize;
                for chunk in &plan {
                    match transport.read_memory_chunk(chunk, &mut read_buf[..chunk.byte_len]) {
                        Ok(()) => {
                            match extract_samples_from_chunk(chunk, &read_buf[..chunk.byte_len]) {
                                Ok(pts) => {
                                    successful_chunks += 1;
                                    batch_samples.extend(pts);
                                }
                                Err(e) => {
                                    // Deterministic decode/schema failure: count it as a failed
                                    // chunk but NEVER as evidence that the probe disconnected.
                                    chunk_errors.push(e.to_string());
                                }
                            }
                        }
                        Err(e) => {
                            read_errors += 1;
                            chunk_errors.push(e.to_string());
                        }
                    }
                }

                if successful_chunks > 0 {
                    consecutive_errors = 0;
                    reconnect_at = None;
                    reconnect_backoff = Duration::from_secs(2);
                    {
                        let mut s = stats.write();
                        s.connected = true;
                        s.reconnecting = false;
                        s.last_error = if !chunk_errors.is_empty() {
                            Some(format!(
                                "{} of {} read chunks failed: {}",
                                chunk_errors.len(),
                                plan.len(),
                                chunk_errors[0]
                            ))
                        } else if last_command_error.is_some() {
                            // Keep a rejected command error visible until a later command or
                            // read error supersedes it; don't erase it on the next good read.
                            last_command_error.clone()
                        } else {
                            blocked_vars_warning(blocked_vars)
                        };
                    }
                    if !batch_samples.is_empty() {
                        let attempted = batch_samples.len() as u64;
                        bump_diagnostics(&diagnostics, |d| {
                            d.attempted_batches = d.attempted_batches.saturating_add(1);
                            d.attempted_samples = d.attempted_samples.saturating_add(attempted);
                        });
                        let batch = SampleBatch {
                            timestamp_s: now_s,
                            device_timestamp_us: None,
                            samples: batch_samples,
                        };
                        match batch_tx.try_send(batch) {
                            Ok(()) => {
                                total_samples = total_samples.saturating_add(attempted);
                                if rate_window_samples == 0 {
                                    // Start the rate window at the first delivered sample after
                                    // a resume, reconnect or backpressure period.
                                    rate_window_start = now;
                                }
                                rate_window_samples = rate_window_samples.saturating_add(attempted);
                                bump_diagnostics(&diagnostics, |d| {
                                    d.delivered_samples =
                                        d.delivered_samples.saturating_add(attempted);
                                });
                            }
                            Err(error) => {
                                let dropped = error.into_inner();
                                let dropped_samples = dropped.samples.len() as u64;
                                dropped_packets = dropped_packets.saturating_add(1);
                                bump_diagnostics(&diagnostics, |d| {
                                    d.dropped_samples =
                                        d.dropped_samples.saturating_add(dropped_samples);
                                });
                            }
                        }
                    }
                } else if read_errors == plan.len() {
                    // Only when *every* planned chunk failed at the read boundary may this
                    // cycle contribute to the disconnect heuristic.
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let now_after = Instant::now();
                    let lost = consecutive_errors >= READ_FAILURE_THRESHOLD;
                    let mut s = stats.write();
                    if let Some(err) = chunk_errors.last() {
                        s.last_error = Some(err.clone());
                    } else if let Some(warning) = blocked_vars_warning(blocked_vars) {
                        s.last_error = Some(warning);
                    }
                    if lost {
                        s.connected = false;
                        s.reconnecting = true;
                        s.sample_rate_hz = 0.0;
                        transport_attached = false;
                        if reconnect_at.is_none() {
                            // First loss: attempt reconnect on the next loop immediately.
                            reconnect_at = Some(now_after);
                        }
                    }
                    drop(s);
                } else {
                    // Mix of decode failures and successful reads, or reads succeeded but no
                    // sample could be decoded. Keep connection state unchanged and surface
                    // the decode/data error instead of bouncing the probe session.
                    if !chunk_errors.is_empty() {
                        stats.write().last_error = Some(format!(
                            "{} of {} read chunks failed: {} (decode/data errors do not trigger reconnect)",
                            chunk_errors.len(),
                            plan.len(),
                            chunk_errors[0]
                        ));
                    }
                }
            }
        }

        // 5. Poll auxiliary RTT logs, RTOS traces, and Tier-3 RTT Ch1 capture bytes.
        // Pausing acquisition also pauses device polling; reconnect attempts above still
        // run in the background so a STOPped UI is already attached when the user resumes.
        if !paused {
            logs_scratch.clear();
            traces_scratch.clear();
            sdk_bytes_scratch.clear();
            // `tick` / coalesced memory reads above can block for seconds on a slow or
            // recovering probe. Take a fresh monotonic timestamp immediately before the
            // auxiliary poll so RTT attach retry logs/scheduling never observe the cycle
            // start time captured before those blocking calls.
            now = Instant::now();
            transport.poll_auxiliary(
                now_s_since(&session_start, now),
                &mut logs_scratch,
                &mut traces_scratch,
                &mut sdk_bytes_scratch,
            );
            try_flush_pending_marker(&mut session_reset_pending, &mut sdk_gap_pending, &aux_tx);
            if session_reset_pending || sdk_gap_pending {
                // No post-reset telemetry may overtake the reset marker.
                bump_diagnostics(&diagnostics, |d| {
                    d.aux_dropped_logs =
                        d.aux_dropped_logs.saturating_add(logs_scratch.len() as u64);
                    d.aux_dropped_traces = d
                        .aux_dropped_traces
                        .saturating_add(traces_scratch.len() as u64);
                    if !sdk_bytes_scratch.is_empty() {
                        d.aux_dropped_sdk_chunks = d.aux_dropped_sdk_chunks.saturating_add(1);
                        d.aux_dropped_sdk_bytes = d
                            .aux_dropped_sdk_bytes
                            .saturating_add(sdk_bytes_scratch.len() as u64);
                    }
                });
            } else {
                let mut sdk_gap = false;
                if !sdk_bytes_scratch.is_empty() {
                    let bytes = std::mem::take(&mut sdk_bytes_scratch);
                    let byte_count = bytes.len() as u64;
                    match aux_tx.try_send(AuxEvent::TargetSdkBytes(bytes)) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            // A lost SDK chunk is a stream discontinuity. Queue an SDK-only
                            // SdkChunkGap marker before any later bytes so the SDK decoder does
                            // not treat missing bytes as normal sequence gaps or corrupt a
                            // partial frame, without clearing unrelated RTT/UART text schemas.
                            sdk_gap = true;
                            sdk_gap_pending = true;
                            try_flush_pending_marker(
                                &mut session_reset_pending,
                                &mut sdk_gap_pending,
                                &aux_tx,
                            );
                            bump_diagnostics(&diagnostics, |d| {
                                d.aux_dropped_sdk_chunks =
                                    d.aux_dropped_sdk_chunks.saturating_add(1);
                                d.aux_dropped_sdk_bytes =
                                    d.aux_dropped_sdk_bytes.saturating_add(byte_count);
                            });
                        }
                        Err(TrySendError::Disconnected(_)) => {
                            bump_diagnostics(&diagnostics, |d| {
                                d.aux_dropped_sdk_chunks =
                                    d.aux_dropped_sdk_chunks.saturating_add(1);
                                d.aux_dropped_sdk_bytes =
                                    d.aux_dropped_sdk_bytes.saturating_add(byte_count);
                            });
                        }
                    }
                }
                if sdk_gap {
                    bump_diagnostics(&diagnostics, |d| {
                        d.aux_dropped_logs =
                            d.aux_dropped_logs.saturating_add(logs_scratch.len() as u64);
                        d.aux_dropped_traces = d
                            .aux_dropped_traces
                            .saturating_add(traces_scratch.len() as u64);
                    });
                } else {
                    // Trace/log telemetry is best-effort under backpressure, but every dropped
                    // item is counted and selectable in the diagnostics snapshot.
                    for trace in traces_scratch.drain(..) {
                        if aux_tx.try_send(AuxEvent::Trace(trace)).is_err() {
                            bump_diagnostics(&diagnostics, |d| {
                                d.aux_dropped_traces = d.aux_dropped_traces.saturating_add(1);
                            });
                        }
                    }
                    for log in logs_scratch.drain(..) {
                        if aux_tx.try_send(AuxEvent::Log(log)).is_err() {
                            bump_diagnostics(&diagnostics, |d| {
                                d.aux_dropped_logs = d.aux_dropped_logs.saturating_add(1);
                            });
                        }
                    }
                }
            }
        }

        // 6. Update rolling delivered-sample metrics every 250ms. `total_samples` and
        // `sample_rate_hz` describe actual sample points accepted by the consumer channel
        // (batch count is not sample count). While paused publish final counters and zero
        // rate immediately so dashboards never show stale live throughput.
        if paused {
            let mut s = stats.write();
            s.sample_rate_hz = 0.0;
            s.total_samples = total_samples;
            s.dropped_packets = dropped_packets;
            s.write_count = write_count;
        } else {
            let rate_elapsed = now.duration_since(rate_window_start).as_secs_f64();
            if rate_elapsed >= 0.25 {
                let hz = rate_window_samples as f64 / rate_elapsed;
                let mut s = stats.write();
                s.sample_rate_hz = hz;
                s.total_samples = total_samples;
                s.dropped_packets = dropped_packets;
                s.write_count = write_count;
                rate_window_start = now;
                rate_window_samples = 0;
            }
        }

        // 7. Pace polling interval accurately to target `poll_rate_hz` without burning CPU.
        let target_period = if paused {
            // While stopped only control/write mailbox changes matter. Polling
            // at 20 kHz used to spin nearly a full core and thrash the stats lock.
            Duration::from_millis(20)
        } else {
            Duration::from_secs_f64(1.0 / poll_rate_hz as f64)
        };
        next_deadline += target_period;
        let now_end = Instant::now();
        if next_deadline + Duration::from_millis(50) < now_end {
            // Fell far behind (e.g. after pause or OS sleep); resync the deadline.
            next_deadline = now_end;
        }
        loop {
            let cur = Instant::now();
            if cur >= next_deadline {
                break;
            }
            let rem = next_deadline - cur;
            if stop.load(Ordering::Acquire) {
                break 'io;
            }
            if rem > Duration::from_millis(2) {
                thread::sleep(rem - Duration::from_millis(1));
            } else if rem > Duration::from_micros(60) {
                thread::sleep(Duration::from_micros(50));
            } else {
                std::hint::spin_loop();
            }
        }
    }

    // Publish final counters on every cooperative/fatal exit path. The enclosing
    // `WorkerRunGuard` then closes the write mailbox, emits failure receipts for residual
    // writes and only finally makes `terminated` observable.
    let mut s = stats.write();
    s.sample_rate_hz = 0.0;
    s.total_samples = total_samples;
    s.dropped_packets = dropped_packets;
    s.write_count = write_count;
}

fn now_s_since(session_start: &Instant, now: Instant) -> f64 {
    now.saturating_duration_since(*session_start).as_secs_f64()
}

fn rebuild_read_plan(
    active_vars: &[ActiveVar],
    cfg: &TransportWorkerConfig,
    read_buf: &mut Vec<u8>,
) -> (Vec<PlannedReadChunk>, usize) {
    let plan = build_read_plan(
        active_vars,
        cfg.max_coalesce_gap,
        cfg.max_coalesce_chunk,
        &cfg.memory_regions,
    );
    let blocked = active_vars.len().saturating_sub(planned_var_count(&plan));
    let max_needed = plan.iter().map(|chunk| chunk.byte_len).max().unwrap_or(64);
    if read_buf.len() < max_needed {
        read_buf.resize(max_needed, 0);
    }
    (plan, blocked)
}

/// Direct control messages and public transport APIs can bypass ProjectConfig's
/// YAML validation. Reject malformed spans before installing them as a memory map.
fn validate_memory_regions(regions: &[MemoryRegion]) -> bool {
    regions
        .iter()
        .all(|r| !r.name.trim().is_empty() && r.start < r.end)
}

fn bump_diagnostics(
    diagnostics: &Mutex<TransportWorkerDiagnostics>,
    update: impl FnOnce(&mut TransportWorkerDiagnostics),
) {
    update(&mut diagnostics.lock());
}

fn reject_write_command(
    command: &WriteCommand,
    reason: String,
    write_feedback: &Mutex<VecDeque<WriteFeedback>>,
    stats: &RwLock<TransportStats>,
) {
    stats.write().last_error = Some(reason.clone());
    push_write_feedback(write_feedback, write_error_feedback(command, reason));
}

fn reject_paused_write(
    command: &WriteCommand,
    write_feedback: &Mutex<VecDeque<WriteFeedback>>,
    stats: &RwLock<TransportStats>,
    diagnostics: &Mutex<TransportWorkerDiagnostics>,
) {
    reject_write_command(
        command,
        format!(
            "live-tuning write to '{}' was rejected: acquisition is paused (STOP); \
             press RUN before tuning",
            command.var.canonical_path
        ),
        write_feedback,
        stats,
    );
    bump_diagnostics(diagnostics, |d| {
        d.write_rejected_paused = d.write_rejected_paused.saturating_add(1);
    });
}

fn try_flush_pending_marker(
    session_reset_pending: &mut bool,
    sdk_gap_pending: &mut bool,
    aux_tx: &Sender<AuxEvent>,
) {
    if *session_reset_pending {
        match aux_tx.try_send(AuxEvent::SessionReset) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {
                *session_reset_pending = false;
                // The physical reset already covered any SDK-only discontinuity.
                *sdk_gap_pending = false;
            }
            Err(TrySendError::Full(_)) => return,
        }
    }
    if *sdk_gap_pending {
        match aux_tx.try_send(AuxEvent::SdkChunkGap) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => *sdk_gap_pending = false,
            Err(TrySendError::Full(_)) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_write_command(
    transport: &mut dyn TargetTransport,
    cfg: &TransportWorkerConfig,
    active_vars: &[ActiveVar],
    write_feedback: &Mutex<VecDeque<WriteFeedback>>,
    cmd: &WriteCommand,
    write_count: &mut u64,
    stats: &RwLock<TransportStats>,
) {
    match execute_write_command_inner(transport, cfg, active_vars, cmd) {
        Ok(prepared) => {
            *write_count = write_count.saturating_add(1);
            let mut stats = stats.write();
            // Publish the write counter immediately. The old 250 ms metrics window only
            // ran when not paused and left confirmed writes invisible while STOP was active.
            stats.write_count = *write_count;
            // A successful tuning write only resolves a prior write-related error.
            // Keep independent read/blocked-variable warnings visible (notably while
            // paused, when the read loop is not around to recompute them).
            if stats.last_error.as_deref().is_some_and(|error| {
                error.starts_with("write ")
                    || error.starts_with("live-tuning write")
                    || error.starts_with("refusing live write")
                    || error.starts_with("Invalid value:")
                    || error.starts_with("non-invertible")
                    || error.starts_with("variable '")
                    || error.starts_with("value ")
            }) {
                stats.last_error = None;
            }
            push_write_feedback(write_feedback, write_ok_feedback(cmd, &prepared));
        }
        Err(message) => {
            let mut s = stats.write();
            s.write_count = *write_count;
            s.last_error = Some(message.clone());
            drop(s);
            push_write_feedback(write_feedback, write_error_feedback(cmd, message));
        }
    }
}

fn execute_write_command_inner(
    transport: &mut dyn TargetTransport,
    cfg: &TransportWorkerConfig,
    active_vars: &[ActiveVar],
    cmd: &WriteCommand,
) -> Result<PreparedWrite, String> {
    let (checked, prepared) = validate_write_command(cmd, &cfg.memory_regions, active_vars)?;
    let path = checked.var.canonical_path.clone();

    transport
        .write_variable(&checked, &cfg.memory_regions)
        .map_err(|e| format!("write to '{path}' failed: {e}"))?;

    // The transport returning Ok only proves the probe accepted the transfer. Verify the
    // exact typed value by reading the same safe singleton chunk back immediately.
    let active = ActiveVar {
        id: checked.var_id,
        var: checked.var.clone(),
    };
    let plan = build_read_plan(&[active], 0, 1024, &cfg.memory_regions);
    let Some(chunk) = plan.first() else {
        return Err(format!(
            "write was issued to '{path}', but readback verification could not plan a safe read; \
             target may have been written or overwritten"
        ));
    };
    let mut buf = vec![0u8; chunk.byte_len];
    transport.read_memory_chunk(chunk, &mut buf).map_err(|e| {
        format!(
            "write was issued to '{path}', but readback failed: {e}; \
             target may have been written or overwritten"
        )
    })?;
    let samples = extract_samples_from_chunk(chunk, &buf).map_err(|e| {
        format!(
            "write was issued to '{path}', but readback decode failed: {e}; \
             target may have been written or overwritten"
        )
    })?;
    let Some(sample) = samples
        .iter()
        .find(|sample| sample.var_id == checked.var_id)
        .or_else(|| samples.first())
    else {
        return Err(format!(
            "write was issued to '{path}', but readback produced no sample; \
             target may have been written or overwritten"
        ));
    };
    if sample.raw != prepared.typed {
        return Err(format!(
            "write was issued to '{path}', but readback verification failed: \
             expected {:?} (typed, engineering {:.6}), read {:?} (engineering {:.6}); \
             target may have overwritten or ignored the value",
            prepared.typed, prepared.applied, sample.raw, sample.value
        ));
    }
    Ok(prepared)
}

/// Validates a live write against variable type, read-only metadata, and memory region
/// permissions before it reaches the transport. Returns the exact engineering value that
/// represents the validated typed scalar (so integer rounding is visible to callers).
fn validate_write_command(
    cmd: &WriteCommand,
    regions: &[MemoryRegion],
    active_vars: &[ActiveVar],
) -> Result<(WriteCommand, PreparedWrite), String> {
    // A queued write is a complete snapshot from the UI. It is only valid while
    // that exact watched variable is still active: removal and ELF hot-reload
    // can both change what used to live at the old address.
    let still_active = active_vars
        .iter()
        .find(|active| active.id == cmd.var_id)
        .is_some_and(|active| active.var == cmd.var);
    if !still_active {
        return Err(format!(
            "live-tuning write to '{}' was cancelled: the watched variable changed or was removed",
            cmd.var.canonical_path
        ));
    }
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
    if !is_safe_sram_region(cmd.var.address, cmd.var.value_type.byte_size(), regions) {
        return Err(format!(
            "refusing live write to '{}' at 0x{:08X}: online tuning is restricted to verified safe SRAM",
            cmd.var.canonical_path, cmd.var.address
        ));
    }
    let prepared = prepare_write_value(cmd).map_err(|e| e.to_string())?;
    // Forward the original engineering value so the transport repeats the same single
    // unscale -> strict conversion without an apply/unapply round-trip at scaled bounds.
    Ok((cmd.clone(), prepared))
}

fn planned_var_count(plan: &[PlannedReadChunk]) -> usize {
    plan.iter().map(|chunk| chunk.extractions.len()).sum()
}

fn blocked_vars_warning(blocked: usize) -> Option<String> {
    (blocked > 0).then(|| {
        format!(
            "{blocked} watched variable(s) are not being read: address is not verified safe SRAM or read-only Flash. For non-Cortex-M/custom memory, declare trusted memory_regions in swdscope.yaml."
        )
    })
}

fn push_write_feedback(queue: &Mutex<VecDeque<WriteFeedback>>, feedback: WriteFeedback) {
    // UI drains this every frame. Keep a bounded backlog for long stalls without
    // allowing programmatic callers to grow memory forever.
    const MAX_FEEDBACK: usize = 256;
    let mut queue = queue.lock();
    if queue.len() >= MAX_FEEDBACK {
        queue.pop_front();
    }
    queue.push_back(feedback);
}

fn write_ok_feedback(cmd: &WriteCommand, prepared: &PreparedWrite) -> WriteFeedback {
    let applied_value = prepared.applied;
    let message = match prepared.typed {
        ScalarValue::Unsigned(value) if value > 9_007_199_254_740_992 => format!(
            "wrote {} = {value} (exact typed U64; legacy numeric feedback is rounded)",
            cmd.var.canonical_path
        ),
        ScalarValue::Signed(value) if value.unsigned_abs() > 9_007_199_254_740_992 => format!(
            "wrote {} = {value} (exact typed I64; legacy numeric feedback is rounded)",
            cmd.var.canonical_path
        ),
        _ => format!("wrote {} = {applied_value:.6}", cmd.var.canonical_path),
    };
    WriteFeedback {
        var_id: cmd.var_id,
        canonical_path: cmd.var.canonical_path.clone(),
        ok: true,
        applied_value: Some(applied_value),
        message,
    }
}

fn write_error_feedback(cmd: &WriteCommand, message: String) -> WriteFeedback {
    WriteFeedback {
        var_id: cmd.var_id,
        canonical_path: cmd.var.canonical_path.clone(),
        ok: false,
        applied_value: None,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::sync::atomic::AtomicU64;
    use swdscope_core::{
        Endianness, MemoryRegionKind, ScalarSpec, ScalarValue, VariableId, WatchVariable,
    };

    fn bitfield_var(address: u64) -> WatchVariable {
        WatchVariable {
            canonical_path: "mmio.flags".into(),
            address,
            endian: Endianness::Little,
            value_type: ScalarSpec::Bitfield {
                container_bytes: 4,
                bit_offset: 0,
                bit_width: 1,
                signed: false,
            },
            read_only: false,
            enum_variants: None,
            unit: None,
            scale: 1.0,
            offset: 0.0,
        }
    }

    #[test]
    fn custom_peripheral_bitfield_is_rejected_before_rmw() {
        let var = bitfield_var(0x3FF0_0000);
        let active = vec![ActiveVar {
            id: VariableId(1),
            var: var.clone(),
        }];
        let regions = vec![MemoryRegion {
            name: "CUSTOM_MMIO".into(),
            start: 0x3FF0_0000,
            end: 0x3FF0_1000,
            kind: MemoryRegionKind::Peripheral,
            writable: true,
        }];
        let cmd = WriteCommand {
            var_id: VariableId(1),
            var,
            value: ScalarValue::Unsigned(1),
            allowed_range: None,
        };
        let error = validate_write_command(&cmd, &regions, &active).unwrap_err();
        assert!(error.contains("verified safe SRAM"));
    }

    #[test]
    fn explicit_custom_sram_is_allowed_but_stale_identity_is_not() {
        let var = bitfield_var(0x3000_0000);
        let active = vec![ActiveVar {
            id: VariableId(1),
            var: var.clone(),
        }];
        let regions = vec![MemoryRegion {
            name: "CUSTOM_SRAM".into(),
            start: 0x3000_0000,
            end: 0x3000_1000,
            kind: MemoryRegionKind::Sram,
            writable: true,
        }];
        let cmd = WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Unsigned(1),
            allowed_range: None,
        };
        assert!(validate_write_command(&cmd, &regions, &active).is_ok());

        let mut changed = var;
        changed.address += 4;
        let stale = WriteCommand {
            var_id: VariableId(1),
            var: changed,
            value: ScalarValue::Unsigned(1),
            allowed_range: None,
        };
        let error = validate_write_command(&stale, &regions, &active).unwrap_err();
        assert!(error.contains("changed or was removed"));
    }

    struct FlakyTransport {
        healthy: bool,
        reconnects: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TargetTransport for FlakyTransport {
        fn probe_name(&self) -> String {
            "FlakyProbe".into()
        }
        fn target_name(&self) -> String {
            "FlakyTarget".into()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn swd_speed_khz(&self) -> u32 {
            4_000
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &PlannedReadChunk,
            buf: &mut [u8],
        ) -> swdscope_core::Result<()> {
            if !self.healthy {
                return Err(swdscope_core::SwdScopeError::Transport(
                    "USB probe unplugged".into(),
                ));
            }
            buf[..chunk.byte_len].fill(0);
            Ok(())
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
        fn reconnect(&mut self) -> swdscope_core::Result<()> {
            self.reconnects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.healthy = true;
            Ok(())
        }
    }

    #[test]
    fn worker_automatically_reconnects_after_all_reads_fail() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = Box::new(FlakyTransport {
            healthy: false,
            reconnects: Arc::clone(&reconnects),
        });
        let var = WatchVariable {
            canonical_path: "ram.value".into(),
            address: 0x2000_0000,
            endian: Endianness::Little,
            value_type: ScalarSpec::U32,
            read_only: false,
            enum_variants: None,
            unit: None,
            scale: 1.0,
            offset: 0.0,
        };
        let handle = TransportWorkerHandle::spawn(
            transport,
            vec![ActiveVar {
                id: VariableId(1),
                var,
            }],
            TransportWorkerConfig {
                poll_rate_hz: 200,
                ..Default::default()
            },
        )
        .unwrap();
        let batch = handle
            .batch_receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("worker should reconnect and resume sending samples");
        assert_eq!(batch.samples.len(), 1);
        assert!(reconnects.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        let stats = handle.stats_snapshot();
        assert!(stats.connected);
        assert!(!stats.reconnecting);
        assert!(stats.last_error.is_none());
        let event = handle
            .aux_receiver()
            .recv_timeout(Duration::from_secs(1))
            .expect("reconnect must notify decoders to reset their timing session");
        assert!(matches!(event, AuxEvent::SessionReset));
    }

    #[test]
    fn blocked_variable_count_is_reported() {
        let var = bitfield_var(0x4000_4404);
        let active = vec![ActiveVar {
            id: VariableId(1),
            var,
        }];
        let plan = build_read_plan(&active, 64, 1024, &[]);
        let blocked = active.len().saturating_sub(planned_var_count(&plan));
        assert_eq!(blocked, 1);
        assert!(
            blocked_vars_warning(blocked)
                .unwrap()
                .contains("memory_regions")
        );
    }

    struct HardDownTransport {
        reconnects: Arc<std::sync::atomic::AtomicUsize>,
        reconnect_succeeds: bool,
    }

    impl TargetTransport for HardDownTransport {
        fn probe_name(&self) -> String {
            "HardDownProbe".into()
        }
        fn target_name(&self) -> String {
            "HardDownTarget".into()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn swd_speed_khz(&self) -> u32 {
            4_000
        }
        fn read_memory_chunk(
            &mut self,
            _: &PlannedReadChunk,
            _: &mut [u8],
        ) -> swdscope_core::Result<()> {
            Err(swdscope_core::SwdScopeError::Transport(
                "bus still faulted".into(),
            ))
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
        fn reconnect(&mut self) -> swdscope_core::Result<()> {
            self.reconnects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.reconnect_succeeds {
                Ok(())
            } else {
                Err(swdscope_core::SwdScopeError::Transport(
                    "probe still busy".into(),
                ))
            }
        }
    }

    fn hard_down_handle(
        reconnects: &Arc<std::sync::atomic::AtomicUsize>,
        ok: bool,
    ) -> TransportWorkerHandle {
        let transport = Box::new(HardDownTransport {
            reconnects: Arc::clone(reconnects),
            reconnect_succeeds: ok,
        });
        let var = WatchVariable {
            canonical_path: "ram.value".into(),
            address: 0x2000_0000,
            endian: Endianness::Little,
            value_type: ScalarSpec::U32,
            read_only: false,
            enum_variants: None,
            unit: None,
            scale: 1.0,
            offset: 0.0,
        };
        TransportWorkerHandle::spawn(
            transport,
            vec![ActiveVar {
                id: VariableId(1),
                var,
            }],
            TransportWorkerConfig {
                poll_rate_hz: 1_000,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn reconnect_ok_with_persistent_read_failures_keeps_backoff_and_disconnected_state() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = hard_down_handle(&reconnects, true);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            reconnects.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "successful attach without a successful read must not trigger a reconnect storm"
        );
        let stats = handle.stats_snapshot();
        assert!(!stats.connected);
        assert!(stats.reconnecting);
        assert_eq!(stats.sample_rate_hz, 0.0);
    }

    #[test]
    fn failed_reconnect_uses_backoff_instead_of_retrying_every_cycle() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = hard_down_handle(&reconnects, false);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            reconnects.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "failed reconnect should back off for 2s rather than retry every poll"
        );
        let stats = handle.stats_snapshot();
        assert!(!stats.connected);
        assert!(stats.reconnecting);
    }

    fn ram_f32_var() -> WatchVariable {
        WatchVariable {
            canonical_path: "ram.gain".into(),
            address: 0x2000_0000,
            endian: Endianness::Little,
            value_type: ScalarSpec::F32,
            read_only: false,
            enum_variants: None,
            unit: None,
            scale: 1.0,
            offset: 0.0,
        }
    }

    #[test]
    fn validate_write_command_rejects_out_of_range_and_non_invertible_scale() {
        let var = ram_f32_var();
        let active = vec![ActiveVar {
            id: VariableId(1),
            var: var.clone(),
        }];
        let out_of_range = WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(2.0),
            allowed_range: Some((-1.0, 1.0)),
        };
        let error = validate_write_command(&out_of_range, &[], &active).unwrap_err();
        assert!(error.contains("outside allowed tuning range"), "{error}");

        let mut bad_scale = var;
        bad_scale.scale = 0.0;
        let bad_active = vec![ActiveVar {
            id: VariableId(1),
            var: bad_scale.clone(),
        }];
        let cmd = WriteCommand {
            var_id: VariableId(1),
            var: bad_scale,
            value: ScalarValue::Float(0.5),
            allowed_range: Some((0.0, 1.0)),
        };
        let error = validate_write_command(&cmd, &[], &bad_active).unwrap_err();
        assert!(error.contains("non-invertible scale"), "{error}");
    }

    struct NoOpWriteTransport;

    impl TargetTransport for NoOpWriteTransport {
        fn probe_name(&self) -> String {
            "NoOpWrite".into()
        }
        fn target_name(&self) -> String {
            "NoOpTarget".into()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn swd_speed_khz(&self) -> u32 {
            4_000
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &PlannedReadChunk,
            buf: &mut [u8],
        ) -> swdscope_core::Result<()> {
            buf[..chunk.byte_len].fill(0);
            Ok(())
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            // Probe ACKs the transfer but simulated target memory is never changed.
            Ok(())
        }
    }

    #[test]
    fn write_ack_without_landing_value_fails_readback_feedback() {
        let var = ram_f32_var();
        let handle = TransportWorkerHandle::spawn(
            Box::new(NoOpWriteTransport),
            vec![ActiveVar {
                id: VariableId(1),
                var: var.clone(),
            }],
            TransportWorkerConfig {
                poll_rate_hz: 1_000,
                ..Default::default()
            },
        )
        .unwrap();
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var,
            value: ScalarValue::Float(2.5),
            allowed_range: Some((0.0, 10.0)),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut feedback = Vec::new();
        while Instant::now() < deadline {
            feedback = handle.take_write_feedback();
            if !feedback.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let feedback = feedback.first().expect("write feedback must be published");
        assert!(!feedback.ok, "readback mismatch must not report success");
        assert_eq!(feedback.applied_value, None);
        assert!(
            feedback.message.contains("readback verification failed"),
            "{feedback:?}"
        );
        assert!(
            feedback.message.contains("target may have overwritten"),
            "{feedback:?}"
        );
    }

    struct AuxFloodThenDownTransport {
        reconnects: Arc<std::sync::atomic::AtomicUsize>,
        flood_pending: bool,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for AuxFloodThenDownTransport {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl TargetTransport for AuxFloodThenDownTransport {
        fn probe_name(&self) -> String {
            "AuxFlood".into()
        }
        fn target_name(&self) -> String {
            "AuxFloodTarget".into()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn swd_speed_khz(&self) -> u32 {
            4_000
        }
        fn read_memory_chunk(
            &mut self,
            _: &PlannedReadChunk,
            _: &mut [u8],
        ) -> swdscope_core::Result<()> {
            Err(swdscope_core::SwdScopeError::Transport(
                "bus still faulted".into(),
            ))
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
        fn reconnect(&mut self) -> swdscope_core::Result<()> {
            self.reconnects
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn poll_auxiliary(
            &mut self,
            _: f64,
            _: &mut Vec<TerminalLine>,
            traces: &mut Vec<TraceEvent>,
            _: &mut Vec<u8>,
        ) {
            if self.flood_pending {
                self.flood_pending = false;
                for i in 0..4096u64 {
                    traces.push(TraceEvent {
                        timestamp_ns: i,
                        track_id: 1,
                        track_name: "fill".into(),
                        name: "fill".into(),
                        kind: swdscope_core::TraceEventKind::Instant,
                        value: None,
                    });
                }
            }
        }
    }

    fn aux_flood_handle(
        reconnects: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> (TransportWorkerHandle, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let handle = TransportWorkerHandle::spawn(
            Box::new(AuxFloodThenDownTransport {
                reconnects: Arc::clone(reconnects),
                flood_pending: true,
                dropped: Arc::clone(&dropped),
            }),
            vec![ActiveVar {
                id: VariableId(1),
                var: ram_f32_var(),
            }],
            TransportWorkerConfig {
                poll_rate_hz: 1_000,
                ..Default::default()
            },
        )
        .unwrap();
        (handle, dropped)
    }

    #[test]
    fn drop_finishes_when_aux_queue_full_and_session_reset_pending() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (handle, transport_dropped) = aux_flood_handle(&reconnects);
        let deadline = Instant::now() + Duration::from_secs(2);
        while reconnects.load(std::sync::atomic::Ordering::SeqCst) == 0 && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            reconnects.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "worker should have reconnected while aux queue was full"
        );
        thread::sleep(Duration::from_millis(60));

        // Deliberately never drain aux_receiver(). Drop must still finish promptly.
        let (done_tx, done_rx) = unbounded::<()>();
        let started = Instant::now();
        thread::spawn(move || {
            drop(handle);
            let _ = done_tx.send(());
        });
        match done_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(()) => {
                assert!(
                    started.elapsed() < Duration::from_millis(300),
                    "Drop should join the worker promptly, not wait for detach timeout"
                );
                assert!(
                    transport_dropped.load(Ordering::SeqCst),
                    "worker must actually exit and release its transport in the normal path"
                );
            }
            Err(_) => panic!("DROP_HUNG: worker shutdown blocked on full aux queue"),
        }
        println!("DROP_FINISHED");
    }

    #[test]
    fn pending_session_reset_is_delivered_after_aux_space_frees() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (handle, _) = aux_flood_handle(&reconnects);
        let deadline = Instant::now() + Duration::from_secs(2);
        while reconnects.load(std::sync::atomic::Ordering::SeqCst) == 0 && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(reconnects.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        // Drain the flooded queue, then verify the pending reset marker arrives.
        let mut saw_reset = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_reset {
            while let Ok(event) = handle.aux_receiver().try_recv() {
                if matches!(event, AuxEvent::SessionReset) {
                    saw_reset = true;
                    break;
                }
            }
            if !saw_reset {
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(
            saw_reset,
            "pending SessionReset must be retried and delivered"
        );
    }

    struct RttRecordingTransport {
        addresses: Arc<Mutex<Vec<Option<u64>>>>,
    }

    impl TargetTransport for RttRecordingTransport {
        fn probe_name(&self) -> String {
            "RttRecording".into()
        }
        fn target_name(&self) -> String {
            "RttRecordingTarget".into()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn swd_speed_khz(&self) -> u32 {
            4_000
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &PlannedReadChunk,
            buf: &mut [u8],
        ) -> swdscope_core::Result<()> {
            buf[..chunk.byte_len].fill(0);
            Ok(())
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
        fn set_rtt_address(&mut self, addr: Option<u64>) -> swdscope_core::Result<()> {
            self.addresses.lock().push(addr);
            Ok(())
        }
    }

    #[test]
    fn worker_forwards_set_rtt_address_commands() {
        let addresses = Arc::new(Mutex::new(Vec::new()));
        let handle = TransportWorkerHandle::spawn(
            Box::new(RttRecordingTransport {
                addresses: Arc::clone(&addresses),
            }),
            vec![],
            TransportWorkerConfig {
                poll_rate_hz: 200,
                ..Default::default()
            },
        )
        .unwrap();
        handle.send_cmd(ControlCmd::SetRttAddress(Some(0x2000_0100)));
        handle.send_cmd(ControlCmd::SetRttAddress(None));
        let deadline = Instant::now() + Duration::from_secs(1);
        while addresses.lock().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            *addresses.lock(),
            vec![Some(0x2000_0100), None],
            "worker must forward RTT address updates in order"
        );
    }

    struct SlowDetachedTransport {
        dropped: Arc<AtomicBool>,
        block_once: bool,
    }

    impl Drop for SlowDetachedTransport {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl TargetTransport for SlowDetachedTransport {
        fn probe_name(&self) -> String {
            "SlowDetachedUnique".into()
        }
        fn target_name(&self) -> String {
            "SlowDetachedTarget".into()
        }
        fn swd_speed_khz(&self) -> u32 {
            1_000
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &PlannedReadChunk,
            buf: &mut [u8],
        ) -> swdscope_core::Result<()> {
            if self.block_once {
                self.block_once = false;
                thread::sleep(Duration::from_millis(700));
            }
            buf[..chunk.byte_len].fill(0);
            Ok(())
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn detached_worker_blocks_same_probe_reconnect_until_blocking_call_returns() {
        let dropped = Arc::new(AtomicBool::new(false));
        let vars = vec![ActiveVar {
            id: VariableId(1),
            var: ram_f32_var(),
        }];
        let cfg = TransportWorkerConfig {
            poll_rate_hz: 1_000,
            ..Default::default()
        };
        let handle = TransportWorkerHandle::spawn(
            Box::new(SlowDetachedTransport {
                dropped: Arc::clone(&dropped),
                block_once: true,
            }),
            vars.clone(),
            cfg.clone(),
        )
        .unwrap();
        let active_err = TransportWorkerHandle::spawn(
            Box::new(SlowDetachedTransport {
                dropped: Arc::new(AtomicBool::new(false)),
                block_once: false,
            }),
            vars.clone(),
            cfg.clone(),
        )
        .err()
        .expect("an overlapping active session for the same exclusive key must be refused");
        assert_eq!(active_err.kind(), std::io::ErrorKind::WouldBlock);
        // Let the worker enter the blocking transport read.
        thread::sleep(Duration::from_millis(80));
        let started = Instant::now();
        drop(handle);
        let drop_elapsed = started.elapsed();
        assert!(
            (Duration::from_millis(450)..Duration::from_millis(1_200)).contains(&drop_elapsed),
            "Drop should wait the bounded grace then return: {drop_elapsed:?}"
        );
        assert!(TransportWorkerHandle::has_detached_worker());
        assert!(
            !dropped.load(Ordering::SeqCst),
            "the stale worker must still own the transport when Drop returns"
        );
        let err = TransportWorkerHandle::spawn(
            Box::new(SlowDetachedTransport {
                dropped: Arc::new(AtomicBool::new(false)),
                block_once: false,
            }),
            vars,
            cfg,
        )
        .err()
        .expect("a concurrent reconnect to the same probe/target must be refused");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        let deadline = Instant::now() + Duration::from_secs(2);
        while TransportWorkerHandle::has_detached_worker() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !TransportWorkerHandle::has_detached_worker(),
            "the stale worker must be reaped once its blocking call returns"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "the stale worker releases its transport after the blocking call"
        );
    }

    fn test_sram_regions() -> Vec<MemoryRegion> {
        vec![MemoryRegion {
            name: "TEST_SRAM".into(),
            start: 0x2000_0000,
            end: 0x2000_1000,
            kind: swdscope_core::MemoryRegionKind::Sram,
            writable: true,
        }]
    }

    /// In-memory target used to exercise worker lifecycle behavior without hardware.
    struct MemoryTransport {
        memory: Vec<u8>,
        writes: Arc<Mutex<Vec<(u32, f64)>>>,
        read_calls: Arc<AtomicU64>,
        reconnect_calls: Arc<AtomicU64>,
        key: String,
        exclusive: bool,
        rekey_on_reconnect: Option<String>,
        reads_healthy: Arc<AtomicBool>,
        reconnect_makes_healthy: bool,
        reconnect_ok: bool,
        reconnect_delay: Option<Duration>,
        block_started: Option<Arc<AtomicBool>>,
        block_release: Option<Arc<AtomicBool>>,
        reconnect_block_started: Option<Arc<AtomicBool>>,
        reconnect_block_release: Option<Arc<AtomicBool>>,
        panic_on_write: bool,
    }

    impl MemoryTransport {
        fn new(key: &str) -> Self {
            Self {
                memory: vec![0u8; 0x1000],
                writes: Arc::new(Mutex::new(Vec::new())),
                read_calls: Arc::new(AtomicU64::new(0)),
                reconnect_calls: Arc::new(AtomicU64::new(0)),
                key: key.to_string(),
                exclusive: false,
                rekey_on_reconnect: None,
                reads_healthy: Arc::new(AtomicBool::new(true)),
                reconnect_makes_healthy: false,
                reconnect_ok: true,
                reconnect_delay: None,
                block_started: None,
                block_release: None,
                reconnect_block_started: None,
                reconnect_block_release: None,
                panic_on_write: false,
            }
        }
    }

    impl TargetTransport for MemoryTransport {
        fn probe_name(&self) -> String {
            format!("MemoryProbe:{}", self.key)
        }

        fn target_name(&self) -> String {
            "MemoryTarget".into()
        }

        fn swd_speed_khz(&self) -> u32 {
            4_000
        }

        fn requires_exclusive_session(&self) -> bool {
            self.exclusive
        }

        fn exclusivity_key(&self) -> String {
            self.key.clone()
        }

        fn read_memory_chunk(
            &mut self,
            chunk: &PlannedReadChunk,
            buf: &mut [u8],
        ) -> swdscope_core::Result<()> {
            self.read_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(started) = &self.block_started {
                started.store(true, Ordering::SeqCst);
            }
            if let Some(release) = &self.block_release {
                while !release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            if !self.reads_healthy.load(Ordering::Acquire) {
                return Err(swdscope_core::SwdScopeError::Transport(
                    "test USB link down".into(),
                ));
            }
            let start = chunk
                .base_addr
                .checked_sub(0x2000_0000)
                .ok_or_else(|| swdscope_core::SwdScopeError::Transport("test address".into()))?
                as usize;
            let end = start + chunk.byte_len;
            if end > self.memory.len() || chunk.byte_len > buf.len() {
                return Err(swdscope_core::SwdScopeError::Transport(
                    "test read out of range".into(),
                ));
            }
            buf[..chunk.byte_len].copy_from_slice(&self.memory[start..end]);
            Ok(())
        }

        fn write_variable(
            &mut self,
            cmd: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            if self.panic_on_write {
                panic!("injected transport panic during live write");
            }
            let prepared = crate::write_guard::prepare_write_value(cmd)?;
            let bytes = cmd
                .var
                .value_type
                .encode_to_bytes(prepared.typed, cmd.var.endian)?;
            let start = cmd
                .var
                .address
                .checked_sub(0x2000_0000)
                .ok_or_else(|| swdscope_core::SwdScopeError::Transport("test address".into()))?
                as usize;
            let end = start + bytes.len();
            if end > self.memory.len() {
                return Err(swdscope_core::SwdScopeError::Transport(
                    "test write out of range".into(),
                ));
            }
            self.memory[start..end].copy_from_slice(&bytes);
            self.writes.lock().push((cmd.var_id.0, prepared.applied));
            Ok(())
        }

        fn reconnect(&mut self) -> swdscope_core::Result<()> {
            self.reconnect_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = &self.reconnect_block_started {
                started.store(true, Ordering::SeqCst);
            }
            if let Some(release) = &self.reconnect_block_release {
                while !release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            if let Some(delay) = self.reconnect_delay {
                thread::sleep(delay);
            }
            if !self.reconnect_ok {
                return Err(swdscope_core::SwdScopeError::Transport(
                    "test reconnect still failing".into(),
                ));
            }
            if let Some(new_key) = self.rekey_on_reconnect.take() {
                self.key = new_key;
            }
            if self.reconnect_makes_healthy {
                self.reads_healthy.store(true, Ordering::Release);
            }
            Ok(())
        }
    }

    fn test_worker_cfg() -> TransportWorkerConfig {
        TransportWorkerConfig {
            poll_rate_hz: 1_000,
            memory_regions: test_sram_regions(),
            ..Default::default()
        }
    }

    fn active_gain(id: u32) -> ActiveVar {
        ActiveVar {
            id: VariableId(id),
            var: ram_f32_var(),
        }
    }

    fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration, what: &str) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn pause_rejects_writes_without_touching_target_and_resume_reports_write_immediately() {
        let transport = MemoryTransport::new("pause-test");
        let writes = Arc::clone(&transport.writes);
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        let var = ram_f32_var();
        wait_for(
            || handle.batch_receiver().try_recv().is_ok(),
            Duration::from_secs(1),
            "initial sample",
        );
        handle.send_cmd(ControlCmd::Pause);
        wait_for(
            || handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "pause acknowledgement",
        );
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(3.5),
            allowed_range: None,
        });
        wait_for(
            || !handle.take_write_feedback().is_empty(),
            Duration::from_secs(1),
            "paused write rejection",
        );
        // Take any receipt produced just before the helper's own take; the queue should
        // normally have been drained by the predicate, so produce a second write only if
        // needed to inspect the message deterministically.
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(3.75),
            allowed_range: None,
        });
        let mut rejected = Vec::new();
        wait_for(
            || {
                rejected.extend(handle.take_write_feedback());
                !rejected.is_empty()
            },
            Duration::from_secs(1),
            "second paused write rejection",
        );
        assert!(
            writes.lock().is_empty(),
            "paused writes must never reach transport"
        );
        assert_eq!(handle.stats_snapshot().write_count, 0);
        assert!(
            rejected
                .iter()
                .all(|receipt| !receipt.ok && receipt.message.contains("paused (STOP)")),
            "{rejected:?}"
        );
        assert!(handle.diagnostics_snapshot().write_rejected_paused >= 1);

        handle.send_cmd(ControlCmd::Resume);
        wait_for(
            || !handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "resume acknowledgement",
        );
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(2.5),
            allowed_range: None,
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut accepted = Vec::new();
        while Instant::now() < deadline {
            accepted.extend(handle.take_write_feedback());
            if accepted.iter().any(|receipt| receipt.ok) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            accepted.iter().any(|receipt| receipt.ok),
            "resumed write must succeed: {accepted:?}"
        );
        assert_eq!(writes.lock().len(), 1);
        assert!((writes.lock()[0].1 - 2.5).abs() < 1e-6);
        assert_eq!(
            handle.stats_snapshot().write_count,
            1,
            "write count must be visible immediately, not only from the next metrics window"
        );
    }

    #[test]
    fn stalled_probe_coalesces_writes_latest_wins_per_variable() {
        let mut transport = MemoryTransport::new("write-coalesce-test");
        let writes = Arc::clone(&transport.writes);
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        transport.block_started = Some(Arc::clone(&started));
        transport.block_release = Some(Arc::clone(&release));
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || started.load(Ordering::SeqCst),
            Duration::from_secs(1),
            "worker to block inside the target read",
        );
        let var = ram_f32_var();
        for i in 1..=10 {
            handle.send_write(WriteCommand {
                var_id: VariableId(1),
                var: var.clone(),
                value: ScalarValue::Float(i as f64),
                allowed_range: None,
            });
        }
        let diag = handle.diagnostics_snapshot();
        assert_eq!(diag.write_superseded, 9);
        assert_eq!(diag.write_rejected_queue_full, 0);
        assert!(writes.lock().is_empty());
        release.store(true, Ordering::SeqCst);
        wait_for(
            || handle.stats_snapshot().write_count == 1,
            Duration::from_secs(1),
            "coalesced final write",
        );
        let write_log = writes.lock().clone();
        assert_eq!(
            write_log.len(),
            1,
            "intermediate values must not replay: {write_log:?}"
        );
        assert_eq!(write_log[0].1, 10.0);
    }

    #[test]
    fn write_and_control_mailboxes_are_bounded() {
        let mut writes = WriteMailbox::default();
        let feedback = Mutex::new(VecDeque::new());
        let var = ram_f32_var();
        for i in 0..10 {
            writes.push(
                WriteCommand {
                    var_id: VariableId(1),
                    var: var.clone(),
                    value: ScalarValue::Float(i as f64),
                    allowed_range: None,
                },
                &feedback,
            );
        }
        assert_eq!(writes.pending.len(), 1);
        assert_eq!(writes.superseded, 9);
        assert_eq!(
            writes.pending.front().unwrap().value,
            ScalarValue::Float(9.0)
        );
        for id in 2..=300 {
            writes.push(
                WriteCommand {
                    var_id: VariableId(id),
                    var: var.clone(),
                    value: ScalarValue::Float(id as f64),
                    allowed_range: None,
                },
                &feedback,
            );
        }
        assert_eq!(writes.pending.len(), MAX_PENDING_WRITES);
        assert_eq!(writes.rejected_full, 44);
        let receipts = feedback.into_inner();
        assert_eq!(receipts.len(), 44);
        assert!(receipts.iter().all(|receipt| {
            !receipt.ok
                && receipt
                    .message
                    .contains("dropped before reaching the target")
        }));

        let mut controls = ControlMailbox::default();
        controls.push(ControlCmd::SetWatchedVars(vec![active_gain(1)]));
        controls.push(ControlCmd::SetWatchedVars(vec![active_gain(2)]));
        controls.push(ControlCmd::Pause);
        controls.push(ControlCmd::Resume);
        for i in 0..(MAX_ORDERED_CONTROLS + 5) as u64 {
            controls.push(ControlCmd::SetRttAddress(Some(0x2000_0000 + i * 4)));
        }
        let dropped = controls.dropped_ordered;
        let taken = controls.take();
        assert_eq!(dropped, 5);
        assert_eq!(taken.watched_vars.unwrap()[0].id, VariableId(2));
        assert_eq!(taken.pause, Some(false));
        assert_eq!(taken.ordered.len(), MAX_ORDERED_CONTROLS);
        assert!(matches!(
            taken.ordered.front(),
            Some(ControlCmd::SetRttAddress(Some(0x2000_0014)))
        ));
    }

    #[test]
    fn backpressure_stats_count_delivered_not_attempted_samples() {
        let transport = MemoryTransport::new("stats-backpressure-test");
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            TransportWorkerConfig {
                batch_channel_capacity: 64,
                ..test_worker_cfg()
            },
        )
        .unwrap();
        // Deliberately never consume `batch_receiver`: capacity is 64, then all sends drop.
        thread::sleep(Duration::from_millis(650));
        let stats = handle.stats_snapshot();
        let diagnostics = handle.diagnostics_snapshot();
        assert!(
            diagnostics.dropped_samples > 0,
            "test must actually hit backpressure: {diagnostics:?}"
        );
        assert_eq!(stats.total_samples, diagnostics.delivered_samples);
        assert_eq!(
            diagnostics.attempted_samples,
            diagnostics.delivered_samples + diagnostics.dropped_samples,
            "every attempted sample is either delivered or explicitly accounted as dropped"
        );
        assert!(
            stats.total_samples <= 64,
            "no more than channel capacity was delivered during the stall: {}",
            stats.total_samples
        );
        assert!(stats.dropped_packets > 0);
        assert!(
            stats.sample_rate_hz < 1.0,
            "delivered sample rate must fall to zero once the queue is full, got {}",
            stats.sample_rate_hz
        );
    }

    #[test]
    fn removing_all_watched_variables_clears_reconnecting_when_attach_succeeded() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = Box::new(HardDownTransport {
            reconnects: Arc::clone(&reconnects),
            reconnect_succeeds: true,
        });
        let handle = TransportWorkerHandle::spawn(
            transport,
            vec![active_gain(1)],
            TransportWorkerConfig {
                poll_rate_hz: 50,
                ..Default::default()
            },
        )
        .unwrap();
        wait_for(
            || reconnects.load(Ordering::SeqCst) >= 1,
            Duration::from_secs(2),
            "first reconnect",
        );
        handle.send_cmd(ControlCmd::SetWatchedVars(Vec::new()));
        wait_for(
            || {
                let stats = handle.stats_snapshot();
                stats.connected && !stats.reconnecting && stats.watched_vars == 0
            },
            Duration::from_secs(3),
            "reconnecting state to clear after the watch plan becomes empty",
        );
    }

    #[test]
    fn reconnect_key_migration_moves_worker_lease_atomically() {
        let mut transport = MemoryTransport::new("rekey:source");
        transport.exclusive = true;
        transport.rekey_on_reconnect = Some("rekey:target".into());
        transport.reads_healthy.store(false, Ordering::Release);
        transport.reconnect_makes_healthy = true;
        let reconnect_calls = Arc::clone(&transport.reconnect_calls);
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || reconnect_calls.load(Ordering::SeqCst) >= 1 && handle.stats_snapshot().connected,
            Duration::from_secs(2),
            "worker to reconnect under its new physical key",
        );
        let mut duplicate = MemoryTransport::new("rekey:target");
        duplicate.exclusive = true;
        let err = TransportWorkerHandle::spawn(Box::new(duplicate), Vec::new(), test_worker_cfg())
            .err()
            .expect("new physical key must still be owned by the original worker");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(handle);
        wait_for(
            || {
                let mut replacement = MemoryTransport::new("rekey:target");
                replacement.exclusive = true;
                match TransportWorkerHandle::spawn(
                    Box::new(replacement),
                    Vec::new(),
                    test_worker_cfg(),
                ) {
                    Ok(handle) => {
                        drop(handle);
                        true
                    }
                    Err(_) => false,
                }
            },
            Duration::from_secs(2),
            "new physical key lease to release after worker drop",
        );
    }

    #[test]
    fn reconnect_into_an_already_owned_key_stops_worker_without_displacing_owner() {
        let mut owner = MemoryTransport::new("rekey-conflict:occupied");
        owner.exclusive = true;
        let owner_handle =
            TransportWorkerHandle::spawn(Box::new(owner), Vec::new(), test_worker_cfg())
                .expect("owner worker");
        let mut migrant = MemoryTransport::new("rekey-conflict:source");
        migrant.exclusive = true;
        migrant.rekey_on_reconnect = Some("rekey-conflict:occupied".into());
        migrant.reads_healthy.store(false, Ordering::Release);
        migrant.reconnect_makes_healthy = true;
        let migrant_handle = TransportWorkerHandle::spawn(
            Box::new(migrant),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || {
                migrant_handle
                    .stats_snapshot()
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("already-owned endpoint"))
            },
            Duration::from_secs(2),
            "conflicting reconnect to be refused",
        );
        wait_for(
            || !migrant_handle.is_running(),
            Duration::from_secs(1),
            "conflicting worker to exit",
        );
        assert!(!migrant_handle.stats_snapshot().connected);
        assert!(!migrant_handle.stats_snapshot().reconnecting);
        // The worker exited, so writes receive an immediate failure instead of sitting in
        // a mailbox nobody will ever drain.
        migrant_handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: ram_f32_var(),
            value: ScalarValue::Float(1.0),
            allowed_range: None,
        });
        let feedback = migrant_handle
            .take_write_feedback()
            .into_iter()
            .find(|receipt| !receipt.ok)
            .expect("exited worker must fail closed on writes");
        assert!(
            feedback.message.contains("no longer running"),
            "{feedback:?}"
        );
        // The pre-existing owner remains alive and exclusive; the old source slot was freed.
        let mut duplicate = MemoryTransport::new("rekey-conflict:occupied");
        duplicate.exclusive = true;
        let err = TransportWorkerHandle::spawn(Box::new(duplicate), Vec::new(), test_worker_cfg())
            .err()
            .expect("occupied endpoint remains owned");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(migrant_handle);
        let mut freed = MemoryTransport::new("rekey-conflict:source");
        freed.exclusive = true;
        let replacement =
            TransportWorkerHandle::spawn(Box::new(freed), Vec::new(), test_worker_cfg())
                .expect("old source key must have been released when the worker exited");
        drop(replacement);
        drop(owner_handle);
    }

    #[test]
    fn slow_failed_reconnect_backoff_is_measured_after_the_blocking_call_returns() {
        let mut transport = MemoryTransport::new("slow-reconnect-test");
        transport.reads_healthy.store(false, Ordering::Release);
        transport.reconnect_ok = false;
        transport.reconnect_delay = Some(Duration::from_millis(2_100));
        let calls = Arc::clone(&transport.reconnect_calls);
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || calls.load(Ordering::SeqCst) >= 1,
            Duration::from_secs(3),
            "slow reconnect attempt to return",
        );
        let after_first = calls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            after_first,
            "a reconnect that itself blocked for 2.1s must still receive a fresh full backoff"
        );
        drop(handle);
    }

    #[test]
    fn decode_errors_do_not_trigger_transport_reconnect() {
        let transport = MemoryTransport::new("decode-error-test");
        let reconnects = Arc::clone(&transport.reconnect_calls);
        let mut bad = ram_f32_var();
        bad.canonical_path = "ram.impossible_bitfield".into();
        bad.value_type = ScalarSpec::Bitfield {
            container_bytes: 4,
            bit_offset: 30,
            bit_width: 8,
            signed: false,
        };
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![ActiveVar {
                id: VariableId(1),
                var: bad,
            }],
            test_worker_cfg(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(120));
        let stats = handle.stats_snapshot();
        assert_eq!(reconnects.load(Ordering::SeqCst), 0);
        assert!(stats.connected);
        assert!(!stats.reconnecting);
        assert_eq!(handle.diagnostics_snapshot().dropped_samples, 0);
        let error = stats.last_error.expect("decode error must be reported");
        assert!(
            error.contains("decode/data errors do not trigger reconnect"),
            "{error}"
        );
    }

    struct SdkGapTransport {
        calls: u32,
    }

    impl TargetTransport for SdkGapTransport {
        fn probe_name(&self) -> String {
            "SdkGapProbe".into()
        }
        fn target_name(&self) -> String {
            "SdkGapTarget".into()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn swd_speed_khz(&self) -> u32 {
            4_000
        }
        fn read_memory_chunk(
            &mut self,
            _: &PlannedReadChunk,
            _: &mut [u8],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
        fn write_variable(
            &mut self,
            _: &WriteCommand,
            _: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }
        fn poll_auxiliary(
            &mut self,
            _: f64,
            _: &mut Vec<TerminalLine>,
            traces: &mut Vec<TraceEvent>,
            sdk: &mut Vec<u8>,
        ) {
            self.calls += 1;
            match self.calls {
                1 => {
                    for i in 0..AUX_QUEUE_CAPACITY as u64 {
                        traces.push(TraceEvent {
                            timestamp_ns: i,
                            track_id: 1,
                            track_name: "fill".into(),
                            name: "fill".into(),
                            kind: swdscope_core::TraceEventKind::Instant,
                            value: None,
                        });
                    }
                }
                2 => sdk.extend_from_slice(b"DROP"),
                _ => sdk.extend_from_slice(b"AFTER"),
            }
        }
    }

    #[test]
    fn dropped_sdk_chunk_is_counted_and_gap_marker_precedes_later_sdk_bytes() {
        let handle = TransportWorkerHandle::spawn(
            Box::new(SdkGapTransport { calls: 0 }),
            Vec::new(),
            TransportWorkerConfig {
                poll_rate_hz: 200,
                ..Default::default()
            },
        )
        .unwrap();
        wait_for(
            || handle.diagnostics_snapshot().aux_dropped_sdk_chunks >= 1,
            Duration::from_secs(2),
            "SDK chunk drop under full aux queue",
        );
        let diagnostics = handle.diagnostics_snapshot();
        assert!(
            diagnostics.aux_dropped_sdk_bytes >= b"DROP".len() as u64,
            "{diagnostics:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_gap = false;
        let mut after_reset_bytes = false;
        while Instant::now() < deadline && !after_reset_bytes {
            while let Ok(event) = handle.aux_receiver().try_recv() {
                match event {
                    AuxEvent::Trace(_) => {}
                    AuxEvent::SdkChunkGap => saw_gap = true,
                    AuxEvent::SessionReset => {
                        panic!("an SDK aux-queue drop must not emit a physical SessionReset")
                    }
                    AuxEvent::TargetSdkBytes(bytes) => {
                        assert!(
                            saw_gap,
                            "post-gap SDK bytes must not overtake the gap marker: {bytes:?}"
                        );
                        after_reset_bytes |= bytes == b"AFTER";
                    }
                    AuxEvent::Log(_) => {}
                }
            }
            if !after_reset_bytes {
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(
            saw_gap,
            "a dropped SDK chunk must synthesize an SDK-only SdkChunkGap marker"
        );
        assert!(
            after_reset_bytes,
            "later SDK bytes must resume after the reset"
        );
    }

    #[test]
    fn delivered_rate_counts_samples_not_batches_and_pause_or_exit_publishes_final_counts() {
        let transport = MemoryTransport::new("fix2-stats-sample-rate");
        let mut second = ram_f32_var();
        second.canonical_path = "ram.gain2".into();
        second.address += 4;
        let vars = vec![
            active_gain(1),
            ActiveVar {
                id: VariableId(2),
                var: second.clone(),
            },
        ];
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vars,
            TransportWorkerConfig {
                poll_rate_hz: 200,
                ..test_worker_cfg()
            },
        )
        .unwrap();

        wait_for(
            || {
                let stats = handle.stats_snapshot();
                stats.total_samples >= 120 && stats.sample_rate_hz > 0.0
            },
            Duration::from_secs(3),
            "two-variable delivered-sample metrics",
        );
        let live = handle.stats_snapshot();
        // 200 Hz × 2 variables/batch = ~400 sample points per second, not ~200 batches/s.
        assert!(
            (300.0..500.0).contains(&live.sample_rate_hz),
            "sample_rate_hz must count delivered sample points, got {:.2} (stats={live:?})",
            live.sample_rate_hz
        );
        let diagnostics = handle.diagnostics_snapshot();
        assert_eq!(live.total_samples, diagnostics.delivered_samples);
        assert_eq!(
            diagnostics.attempted_samples,
            diagnostics.delivered_samples + diagnostics.dropped_samples
        );

        // A write is published immediately; final termination must retain it.
        let var = ram_f32_var();
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(2.25),
            allowed_range: None,
        });
        wait_for(
            || handle.stats_snapshot().write_count == 1,
            Duration::from_secs(1),
            "first confirmed write",
        );

        handle.send_cmd(ControlCmd::Pause);
        wait_for(
            || handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "worker pause acknowledgement",
        );
        let paused = handle.stats_snapshot();
        assert_eq!(paused.sample_rate_hz, 0.0);
        assert!(paused.total_samples >= 120);
        assert_eq!(paused.write_count, 1);
        assert_eq!(
            paused.total_samples,
            handle.diagnostics_snapshot().delivered_samples
        );
        thread::sleep(Duration::from_millis(350));
        let still_paused = handle.stats_snapshot();
        assert_eq!(still_paused.sample_rate_hz, 0.0);
        assert_eq!(still_paused.total_samples, paused.total_samples);
        assert_eq!(still_paused.dropped_packets, paused.dropped_packets);
        assert_eq!(still_paused.write_count, paused.write_count);

        handle.send_cmd(ControlCmd::Resume);
        wait_for(
            || {
                let stats = handle.stats_snapshot();
                !stats.paused
                    && stats.total_samples > paused.total_samples + 20
                    && stats.sample_rate_hz > 0.0
            },
            Duration::from_secs(3),
            "resumed sample rate after a clean window reset",
        );
        let resumed = handle.stats_snapshot();
        assert!(
            (250.0..500.0).contains(&resumed.sample_rate_hz),
            "resume must not inherit paused elapsed time: {resumed:?}"
        );

        handle.send_cmd(ControlCmd::Shutdown);
        wait_for(
            || !handle.is_running(),
            Duration::from_secs(2),
            "worker termination",
        );
        let final_stats = handle.stats_snapshot();
        let final_diag = handle.diagnostics_snapshot();
        assert_eq!(final_stats.sample_rate_hz, 0.0);
        assert_eq!(final_stats.total_samples, final_diag.delivered_samples);
        assert!(final_stats.total_samples >= resumed.total_samples);
        assert!(final_stats.dropped_packets <= final_diag.dropped_samples);
        assert_eq!(final_stats.write_count, 1);
    }

    #[test]
    fn shutdown_drains_pending_writes_and_terminated_entries_both_return_failure_receipts() {
        let mut transport = MemoryTransport::new("fix2-shutdown-receipts");
        let writes = Arc::clone(&transport.writes);
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        transport.block_started = Some(Arc::clone(&started));
        transport.block_release = Some(Arc::clone(&release));
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || started.load(Ordering::SeqCst),
            Duration::from_secs(1),
            "worker blocked inside a probe read",
        );
        let var = ram_f32_var();
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(7.0),
            allowed_range: None,
        });
        handle.send_cmd(ControlCmd::Shutdown);
        release.store(true, Ordering::SeqCst);
        wait_for(
            || !handle.is_running(),
            Duration::from_secs(2),
            "worker exit after blocked read is released",
        );
        let drained = handle.take_write_feedback();
        assert!(
            drained.iter().any(|receipt| {
                !receipt.ok
                    && receipt.applied_value.is_none()
                    && receipt.message.contains("not sent")
                    && receipt.message.contains("worker stopped")
            }),
            "queued write must receive a stopped/no-send receipt: {drained:?}"
        );
        assert!(writes.lock().is_empty());
        assert_eq!(handle.stats_snapshot().write_count, 0);
        assert!(handle.diagnostics_snapshot().write_rejected_stopped >= 1);

        let after_terminal = || WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(8.0),
            allowed_range: None,
        };
        handle.send_cmd(ControlCmd::Write(after_terminal()));
        handle.send_write(after_terminal());
        let immediate = handle.take_write_feedback();
        assert_eq!(
            immediate.len(),
            2,
            "both entries must produce a receipt: {immediate:?}"
        );
        assert!(
            immediate
                .iter()
                .all(|receipt| { !receipt.ok && receipt.message.contains("no longer running") })
        );
        assert!(writes.lock().is_empty());
        assert!(handle.diagnostics_snapshot().write_rejected_stopped >= 3);
    }

    #[test]
    fn rekey_failure_drains_pending_write_with_receipt_and_keeps_owner_lease() {
        let occupied = "fix2-rekey-drain:occupied";
        let source = "fix2-rekey-drain:source";
        let mut owner_transport = MemoryTransport::new(occupied);
        owner_transport.exclusive = true;
        let owner =
            TransportWorkerHandle::spawn(Box::new(owner_transport), Vec::new(), test_worker_cfg())
                .expect("owner worker");

        let mut migrant_transport = MemoryTransport::new(source);
        migrant_transport.exclusive = true;
        migrant_transport.rekey_on_reconnect = Some(occupied.to_string());
        migrant_transport
            .reads_healthy
            .store(false, Ordering::Release);
        migrant_transport.reconnect_makes_healthy = true;
        let writes = Arc::clone(&migrant_transport.writes);
        let reconnect_started = Arc::new(AtomicBool::new(false));
        let reconnect_release = Arc::new(AtomicBool::new(false));
        migrant_transport.reconnect_block_started = Some(Arc::clone(&reconnect_started));
        migrant_transport.reconnect_block_release = Some(Arc::clone(&reconnect_release));
        let migrant = TransportWorkerHandle::spawn(
            Box::new(migrant_transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || reconnect_started.load(Ordering::SeqCst),
            Duration::from_secs(2),
            "migrant worker blocked inside reconnect",
        );
        let var = ram_f32_var();
        migrant.send_write(WriteCommand {
            var_id: VariableId(1),
            var,
            value: ScalarValue::Float(4.25),
            allowed_range: None,
        });
        reconnect_release.store(true, Ordering::SeqCst);
        wait_for(
            || !migrant.is_running(),
            Duration::from_secs(2),
            "worker stop on refused rekey",
        );
        let receipts = migrant.take_write_feedback();
        assert!(
            receipts
                .iter()
                .any(|receipt| { !receipt.ok && receipt.message.contains("not sent") }),
            "rekey-failure exit must drain pending writes with receipts: {receipts:?}"
        );
        assert!(writes.lock().is_empty());
        assert_eq!(migrant.stats_snapshot().write_count, 0);
        assert!(migrant.diagnostics_snapshot().write_rejected_stopped >= 1);
        assert!(
            migrant
                .stats_snapshot()
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("already-owned") || error.contains("refused")),
            "{:?}",
            migrant.stats_snapshot().last_error
        );
        drop(migrant);
        drop(owner);
    }

    #[test]
    fn paused_worker_still_runs_background_reconnect_schedule() {
        let reconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = hard_down_handle(&reconnects, false);
        wait_for(
            || reconnects.load(Ordering::SeqCst) >= 1,
            Duration::from_secs(2),
            "initial failed reconnect",
        );
        handle.send_cmd(ControlCmd::Pause);
        wait_for(
            || handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "paused acknowledgement before backoff retry",
        );
        let before = reconnects.load(Ordering::SeqCst);
        wait_for(
            || reconnects.load(Ordering::SeqCst) > before,
            Duration::from_millis(2800),
            "background reconnect retry while acquisition is paused",
        );
        let stats = handle.stats_snapshot();
        assert!(stats.paused, "retry must not resume acquisition");
        assert!(stats.reconnecting, "transport remains in reconnect state");
        assert_eq!(stats.sample_rate_hz, 0.0);
    }

    #[test]
    fn paused_write_is_rejected_before_an_immediate_resume_can_replay_it() {
        let transport = MemoryTransport::new("fix2-pause-gate-linearization");
        let writes = Arc::clone(&transport.writes);
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || handle.batch_receiver().try_recv().is_ok(),
            Duration::from_secs(1),
            "initial live sample",
        );
        let var = ram_f32_var();
        handle.send_cmd(ControlCmd::Pause);
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(9.0),
            allowed_range: None,
        });
        // The rejected receipt is available immediately, before any resume is processed.
        let rejected = handle.take_write_feedback();
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert!(!rejected[0].ok);
        assert!(
            rejected[0].message.contains("paused (STOP)"),
            "{rejected:?}"
        );
        assert!(rejected[0].applied_value.is_none());

        handle.send_cmd(ControlCmd::Resume);
        assert!(writes.lock().is_empty());
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(2.5),
            allowed_range: None,
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut receipts = Vec::new();
        while Instant::now() < deadline
            && !receipts.iter().any(|receipt: &WriteFeedback| receipt.ok)
        {
            receipts.extend(handle.take_write_feedback());
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            receipts.iter().any(|receipt| receipt.ok),
            "post-resume write must succeed: {receipts:?}"
        );
        let log = writes.lock().clone();
        assert_eq!(log.len(), 1, "paused value must never be replayed: {log:?}");
        assert!((log[0].1 - 2.5).abs() < 1e-6, "{log:?}");
        assert_eq!(handle.stats_snapshot().write_count, 1);
    }

    #[test]
    fn pause_rejects_already_queued_writes_even_if_resume_follows_immediately() {
        let mut transport = MemoryTransport::new("fix2-pause-drains-queued");
        let writes = Arc::clone(&transport.writes);
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        transport.block_started = Some(Arc::clone(&started));
        transport.block_release = Some(Arc::clone(&release));
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || started.load(Ordering::SeqCst),
            Duration::from_secs(1),
            "worker blocked in read before queued write",
        );
        let var = ram_f32_var();
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(7.5),
            allowed_range: None,
        });
        assert!(handle.take_write_feedback().is_empty());
        handle.send_cmd(ControlCmd::Pause);
        let rejected = handle.take_write_feedback();
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert!(
            !rejected[0].ok && rejected[0].message.contains("paused (STOP)"),
            "{rejected:?}"
        );
        handle.send_cmd(ControlCmd::Resume);
        release.store(true, Ordering::SeqCst);
        wait_for(
            || !handle.stats_snapshot().paused && handle.stats_snapshot().total_samples > 0,
            Duration::from_secs(2),
            "worker to resume after releasing the blocked read",
        );
        thread::sleep(Duration::from_millis(30));
        assert!(
            writes.lock().is_empty(),
            "pre-pause queued write must not execute after immediate pause+resume: {:?}",
            writes.lock()
        );
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var,
            value: ScalarValue::Float(3.25),
            allowed_range: None,
        });
        wait_for(
            || handle.stats_snapshot().write_count == 1,
            Duration::from_secs(1),
            "fresh post-resume write",
        );
        let log = writes.lock().clone();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!((log[0].1 - 3.25).abs() < 1e-6, "{log:?}");
    }

    #[test]
    fn concurrent_pause_resume_stress_never_executes_writes_while_paused() {
        let transport = MemoryTransport::new("fix3-concurrent-pause-resume");
        let writes = Arc::clone(&transport.writes);
        let handle = Arc::new(
            TransportWorkerHandle::spawn(
                Box::new(transport),
                vec![active_gain(1), active_gain(2), active_gain(3)],
                TransportWorkerConfig {
                    poll_rate_hz: 500,
                    memory_regions: test_sram_regions(),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let var = ram_f32_var();
        wait_for(
            || handle.batch_receiver().try_recv().is_ok(),
            Duration::from_secs(1),
            "initial sample before pause/resume stress",
        );

        let mut observed_final_paused_rounds = 0u32;
        for round in 0..80u32 {
            // Start each round resumed and wait for the worker to acknowledge it.
            handle.send_cmd(ControlCmd::Resume);
            wait_for(
                || !handle.stats_snapshot().paused,
                Duration::from_secs(1),
                "resume acknowledgement between stress rounds",
            );
            let _ = handle.take_write_feedback();
            // Preload writes so a Pause racing with Resume has queued work to drain and
            // receipts to emit (the old code released the write lock before publishing
            // Pause, opening a window for Resume to overtake it).
            for id in 1..=3u32 {
                handle.send_write(WriteCommand {
                    var_id: VariableId(id),
                    var: var.clone(),
                    value: ScalarValue::Float(round as f64 + id as f64),
                    allowed_range: None,
                });
            }
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let pause_handle = Arc::clone(&handle);
            let pause_barrier = Arc::clone(&barrier);
            let pause_thread = thread::spawn(move || {
                pause_barrier.wait();
                pause_handle.send_cmd(ControlCmd::Pause);
            });
            let resume_handle = Arc::clone(&handle);
            let resume_barrier = Arc::clone(&barrier);
            let resume_thread = thread::spawn(move || {
                resume_barrier.wait();
                thread::yield_now();
                resume_handle.send_cmd(ControlCmd::Resume);
            });
            let writer_handle = Arc::clone(&handle);
            let writer_barrier = Arc::clone(&barrier);
            let writer_var = var.clone();
            let writer_thread = thread::spawn(move || {
                writer_barrier.wait();
                for n in 0..8u32 {
                    writer_handle.send_write(WriteCommand {
                        var_id: VariableId(1 + (n % 3)),
                        var: writer_var.clone(),
                        value: ScalarValue::Float(n as f64),
                        allowed_range: None,
                    });
                    thread::yield_now();
                }
            });
            pause_thread.join().unwrap();
            resume_thread.join().unwrap();
            writer_thread.join().unwrap();

            // Let the worker consume the final coalesced Pause/Resume state.
            thread::sleep(Duration::from_millis(4));
            if handle.stats_snapshot().paused {
                observed_final_paused_rounds += 1;
                // `paused` is published asynchronously and can still be true after
                // the racing Resume thread already reopened the submission gate.
                // Close that gate explicitly before asserting submission-time
                // receipts; otherwise a slow worker turns these writes into
                // ordinary queued writes and this stress test becomes scheduler
                // dependent.
                handle.send_cmd(ControlCmd::Pause);
                wait_for(
                    || handle.stats_snapshot().paused,
                    Duration::from_secs(1),
                    "explicit pause acknowledgement before paused-write assertions",
                );
                let _ = handle.take_write_feedback();
                let attempts_before = writes.lock().len();
                let confirmed_before = handle.stats_snapshot().write_count;
                for n in 0..10u32 {
                    handle.send_write(WriteCommand {
                        var_id: VariableId(1),
                        var: var.clone(),
                        value: ScalarValue::Float(100.0 + n as f64),
                        allowed_range: None,
                    });
                }
                let rejected = handle.take_write_feedback();
                assert_eq!(
                    rejected.len(),
                    10,
                    "round {round}: every write submitted while paused must get an immediate receipt: {rejected:?}"
                );
                assert!(
                    rejected
                        .iter()
                        .all(|receipt| !receipt.ok && receipt.message.contains("paused (STOP)")),
                    "round {round}: paused writes must be rejected: {rejected:?}"
                );
                thread::sleep(Duration::from_millis(8));
                assert_eq!(
                    writes.lock().len(),
                    attempts_before,
                    "round {round}: transport write attempts increased while worker was paused"
                );
                assert_eq!(
                    handle.stats_snapshot().write_count,
                    confirmed_before,
                    "round {round}: write_count increased while paused"
                );
            }
        }
        assert!(
            observed_final_paused_rounds > 0,
            "concurrent stress should end in at least one acknowledged paused state"
        );

        // Deterministic paused-window assertion independent of the race outcome.
        handle.send_cmd(ControlCmd::Resume);
        wait_for(
            || !handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "resume after stress",
        );
        handle.send_cmd(ControlCmd::Pause);
        wait_for(
            || handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "final pause acknowledgement",
        );
        let _ = handle.take_write_feedback();
        let attempts_before = writes.lock().len();
        let confirmed_before = handle.stats_snapshot().write_count;
        for n in 0..10u32 {
            handle.send_write(WriteCommand {
                var_id: VariableId(1),
                var: var.clone(),
                value: ScalarValue::Float(200.0 + n as f64),
                allowed_range: None,
            });
        }
        let rejected = handle.take_write_feedback();
        assert_eq!(rejected.len(), 10, "{rejected:?}");
        assert!(
            rejected
                .iter()
                .all(|receipt| !receipt.ok && receipt.message.contains("paused (STOP)")),
            "{rejected:?}"
        );
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            writes.lock().len(),
            attempts_before,
            "paused worker must not attempt transport writes"
        );
        assert_eq!(handle.stats_snapshot().write_count, confirmed_before);

        handle.send_cmd(ControlCmd::Resume);
        wait_for(
            || !handle.stats_snapshot().paused,
            Duration::from_secs(1),
            "resume after final paused assertions",
        );
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(3.25),
            allowed_range: None,
        });
        wait_for(
            || handle.stats_snapshot().write_count == confirmed_before + 1,
            Duration::from_secs(1),
            "post-stress resumed write",
        );
        let feedback = handle.take_write_feedback();
        assert!(
            feedback.iter().any(|receipt| receipt.ok),
            "resumed write must succeed: {feedback:?}"
        );
        drop(handle);
    }

    struct SlowRttBackoffTransport {
        next_attach_s: f64,
        backoff_s: f64,
        slow_tick_once: bool,
        slow_read_once: bool,
        attach_calls: Arc<Mutex<Vec<(Instant, Instant)>>>,
        poll_timestamps_s: Arc<Mutex<Vec<f64>>>,
    }

    impl TargetTransport for SlowRttBackoffTransport {
        fn probe_name(&self) -> String {
            "SlowRttProbe".into()
        }

        fn target_name(&self) -> String {
            "SlowRttTarget".into()
        }

        fn requires_exclusive_session(&self) -> bool {
            false
        }

        fn swd_speed_khz(&self) -> u32 {
            4_000
        }

        fn tick(&mut self, _dt_s: f64) {
            if self.slow_tick_once {
                self.slow_tick_once = false;
                thread::sleep(Duration::from_millis(70));
            }
        }

        fn read_memory_chunk(
            &mut self,
            chunk: &PlannedReadChunk,
            buf: &mut [u8],
        ) -> swdscope_core::Result<()> {
            if self.slow_read_once {
                self.slow_read_once = false;
                thread::sleep(Duration::from_millis(80));
            }
            if buf.len() < chunk.byte_len {
                return Err(swdscope_core::SwdScopeError::Transport(
                    "test read buffer too small".into(),
                ));
            }
            buf[..chunk.byte_len].fill(0);
            Ok(())
        }

        fn write_variable(
            &mut self,
            _cmd: &WriteCommand,
            _regions: &[MemoryRegion],
        ) -> swdscope_core::Result<()> {
            Ok(())
        }

        fn poll_auxiliary(
            &mut self,
            now_s: f64,
            _logs: &mut Vec<TerminalLine>,
            _traces: &mut Vec<TraceEvent>,
            _sdk_bytes: &mut Vec<u8>,
        ) {
            self.poll_timestamps_s.lock().push(now_s);
            // Emulate a backend that measures only the attach call itself and uses the
            // poll timestamp supplied by the worker. The initial 50ms backoff is shorter
            // than the 150ms slow tick+read and longer than the 30ms failed attach, so a
            // stale cycle-start timestamp leaves the computed deadline in the past as
            // soon as the attach returns.
            if now_s >= self.next_attach_s {
                let started = Instant::now();
                thread::sleep(Duration::from_millis(30));
                let returned = Instant::now();
                let elapsed_s = returned.duration_since(started).as_secs_f64();
                self.next_attach_s = now_s + elapsed_s + self.backoff_s;
                self.backoff_s = (self.backoff_s * 2.0).min(30.0);
                self.attach_calls.lock().push((started, returned));
            }
        }
    }

    #[test]
    fn worker_refreshes_poll_time_so_slow_tick_read_plus_failed_attach_keeps_full_backoff() {
        let attach_calls = Arc::new(Mutex::new(Vec::new()));
        let poll_timestamps_s = Arc::new(Mutex::new(Vec::new()));
        let transport = SlowRttBackoffTransport {
            next_attach_s: 0.0,
            backoff_s: 0.05,
            slow_tick_once: true,
            slow_read_once: true,
            attach_calls: Arc::clone(&attach_calls),
            poll_timestamps_s: Arc::clone(&poll_timestamps_s),
        };
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while attach_calls.lock().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        let calls = attach_calls.lock().clone();
        let polls = poll_timestamps_s.lock().clone();
        assert!(
            calls.len() >= 2,
            "expected at least two failed RTT attach attempts; calls={calls:?} polls={polls:?}"
        );
        let first_poll_s = *polls.first().expect("poll timestamp");
        assert!(
            first_poll_s >= 0.12,
            "worker passed a stale poll timestamp {first_poll_s}s after a 150ms blocking \
             tick+read; polls={polls:?}"
        );
        let retry_gap = calls[1].0.saturating_duration_since(calls[0].1);
        assert!(
            retry_gap >= Duration::from_millis(35),
            "second failed attach began only {:?} after the first returned; the full 50ms \
             backoff must be anchored after the slow tick/read + failed attach return \
             (calls={calls:?}, polls={polls:?})",
            retry_gap
        );
        drop(handle);
    }

    #[test]
    fn transport_panic_during_write_returns_failure_for_current_and_queued_writes() {
        let mut transport = MemoryTransport::new("fix3-transport-write-panic");
        transport.panic_on_write = true;
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        transport.block_started = Some(Arc::clone(&started));
        transport.block_release = Some(Arc::clone(&release));
        let writes = Arc::clone(&transport.writes);
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1), active_gain(2), active_gain(3)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || started.load(Ordering::SeqCst),
            Duration::from_secs(1),
            "worker blocked in read before panic test writes",
        );
        let var = ram_f32_var();
        for id in 1..=3u32 {
            handle.send_write(WriteCommand {
                var_id: VariableId(id),
                var: var.clone(),
                value: ScalarValue::Float(10.0 + id as f64),
                allowed_range: None,
            });
        }
        release.store(true, Ordering::SeqCst);
        wait_for(
            || !handle.is_running(),
            Duration::from_secs(2),
            "worker exit after catching transport write panic",
        );
        let mut receipts = handle.take_write_feedback();
        receipts.sort_by_key(|receipt| receipt.var_id.0);
        assert_eq!(
            receipts.len(),
            3,
            "current + all queued writes must receive failure receipts: {receipts:?}"
        );
        assert_eq!(
            receipts
                .iter()
                .map(|receipt| receipt.var_id.0)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(
            receipts
                .iter()
                .all(|receipt| !receipt.ok && receipt.applied_value.is_none()),
            "{receipts:?}"
        );
        assert!(
            receipts[0].message.contains("panicked")
                && receipts[0]
                    .message
                    .contains("may or may not have reached the target")
                && receipts[0].message.contains("read back"),
            "in-flight write must report completion uncertainty: {receipts:?}"
        );
        assert!(
            receipts[1..]
                .iter()
                .all(|receipt| receipt.message.contains("not sent")
                    && receipt.message.contains("worker stopped")),
            "remaining queued writes must be drained with explicit no-send failures: {receipts:?}"
        );
        let diagnostics = handle.diagnostics_snapshot();
        assert_eq!(diagnostics.write_interrupted_panicked, 1, "{diagnostics:?}");
        assert_eq!(diagnostics.write_rejected_stopped, 2, "{diagnostics:?}");
        let stats = handle.stats_snapshot();
        assert_eq!(stats.write_count, 0);
        assert!(
            stats
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("panicked")),
            "{:?}",
            stats.last_error
        );
        assert!(writes.lock().is_empty());
        drop(handle);
    }

    #[test]
    fn session_snapshot_cancels_old_generation_writes_before_target_and_reopens_gate() {
        let mut transport = MemoryTransport::new("reload-generation-gate");
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        transport.block_started = Some(Arc::clone(&started));
        transport.block_release = Some(Arc::clone(&release));
        let writes = Arc::clone(&transport.writes);
        let read_calls = Arc::clone(&transport.read_calls);
        let handle = TransportWorkerHandle::spawn(
            Box::new(transport),
            vec![active_gain(1)],
            test_worker_cfg(),
        )
        .unwrap();
        wait_for(
            || started.load(Ordering::SeqCst),
            Duration::from_secs(1),
            "worker blocked in old-generation read",
        );
        let var = ram_f32_var();
        for id in 1..=3u32 {
            handle.send_write(WriteCommand {
                var_id: VariableId(id),
                var: var.clone(),
                value: ScalarValue::Float(10.0 + id as f64),
                allowed_range: None,
            });
        }
        // Replace the session while the worker is still inside a read. All
        // queued old-generation writes are drained under the reload gate.
        handle.send_session_snapshot(vec![active_gain(1)], Vec::new(), None);
        let mut receipts = handle.take_write_feedback();
        receipts.sort_by_key(|receipt| receipt.var_id.0);
        assert_eq!(receipts.len(), 3, "{receipts:?}");
        assert!(
            receipts.iter().all(|receipt| !receipt.ok
                && receipt.applied_value.is_none()
                && receipt
                    .message
                    .contains("cancelled before reaching the target")),
            "{receipts:?}"
        );
        assert!(writes.lock().is_empty());
        assert_eq!(handle.diagnostics_snapshot().write_superseded, 3);

        let reads_before = read_calls.load(Ordering::Relaxed);
        release.store(true, Ordering::SeqCst);
        wait_for(
            || read_calls.load(Ordering::Relaxed) > reads_before,
            Duration::from_secs(2),
            "new-generation read after snapshot install",
        );
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(21.5),
            allowed_range: None,
        });
        let mut accepted = Vec::new();
        wait_for(
            || {
                accepted.extend(handle.take_write_feedback());
                !accepted.is_empty()
            },
            Duration::from_secs(2),
            "new-generation write after reload gate reopens",
        );
        assert!(
            accepted.iter().any(|receipt| receipt.ok
                && receipt.var_id == VariableId(1)
                && receipt.applied_value == Some(21.5)),
            "{accepted:?}"
        );
        assert_eq!(writes.lock().len(), 1);
        assert_eq!(writes.lock()[0].1, 21.5);

        // An invalid replacement snapshot is rejected without opening the write
        // gate against the old memory map: new writes are still denied.
        handle.send_session_snapshot(
            vec![active_gain(1)],
            vec![MemoryRegion {
                name: "INVERTED".into(),
                start: 0x2000_1000,
                end: 0x2000_0000,
                kind: MemoryRegionKind::Sram,
                writable: true,
            }],
            None,
        );
        wait_for(
            || {
                handle
                    .stats_snapshot()
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("write gate remains closed"))
            },
            Duration::from_secs(2),
            "invalid snapshot rejection",
        );
        let _ = handle.take_write_feedback();
        handle.send_write(WriteCommand {
            var_id: VariableId(1),
            var: var.clone(),
            value: ScalarValue::Float(22.5),
            allowed_range: None,
        });
        let mut denied = Vec::new();
        wait_for(
            || {
                denied.extend(handle.take_write_feedback());
                !denied.is_empty()
            },
            Duration::from_secs(2),
            "write rejection while invalid snapshot keeps gate closed",
        );
        assert!(
            denied.iter().all(|receipt| !receipt.ok
                && (receipt.message.contains("reload is pending")
                    || receipt
                        .message
                        .contains("cancelled before reaching the target"))),
            "{denied:?}"
        );
        assert_eq!(writes.lock().len(), 1);
    }

    #[test]
    fn worker_rejects_unsteady_mock_step_baseline_and_surfaces_observable_error() {
        use crate::mock_foc::MockFocMotorTarget;

        let table = MockFocMotorTarget::build_symbol_table();
        let mut mock = MockFocMotorTarget::new();
        let ki_var = table.resolve_path("g_motor_ctrl.iq_pid.ki").unwrap();
        mock.write_variable(
            &WriteCommand {
                var_id: VariableId(0),
                var: ki_var,
                value: ScalarValue::Float(0.0),
                allowed_range: None,
            },
            &table.memory_regions,
        )
        .unwrap();
        let target_var = table.resolve_path("g_motor_ctrl.foc[0].target_iq").unwrap();
        let handle = TransportWorkerHandle::spawn(
            Box::new(mock),
            vec![ActiveVar {
                id: VariableId(1),
                var: target_var,
            }],
            TransportWorkerConfig {
                poll_rate_hz: 1_000,
                memory_regions: table.memory_regions.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        wait_for(
            || handle.batch_receiver().try_recv().is_ok(),
            Duration::from_secs(1),
            "initial Mock target_iq sample",
        );
        handle.send_cmd(ControlCmd::TriggerStepResponse { target_iq: 4.0 });
        wait_for(
            || {
                handle
                    .stats_snapshot()
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains("step baseline 4 A rejected"))
            },
            Duration::from_secs(1),
            "worker to report rejected unsteady Mock baseline",
        );
        let error = handle.stats_snapshot().last_error.unwrap();
        assert!(
            error.contains("ki == 0") || error.contains("ki > 0"),
            "{error}"
        );
        assert_eq!(handle.diagnostics_snapshot().step_baseline_rejected, 1);
        assert!(
            std::iter::from_fn(|| handle.aux_receiver().try_recv().ok()).any(|event| {
                matches!(event, AuxEvent::Log(line) if line.text.contains("step baseline 4 A rejected"))
            }),
            "rejected baseline should also be visible as a terminal warning"
        );
        // The rejected command must not have moved the simulated target to 4 A.
        thread::sleep(Duration::from_millis(10));
        while let Ok(batch) = handle.batch_receiver().try_recv() {
            for sample in batch.samples {
                if sample.var_id == VariableId(1) {
                    assert!(
                        (sample.value - 3.0).abs() < 1e-6,
                        "rejected baseline changed Mock target to {}",
                        sample.value
                    );
                }
            }
        }
        drop(handle);
    }
}
