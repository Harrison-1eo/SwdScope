use probe_rs::probe::DebugProbeSelector;
use probe_rs::probe::list::Lister;
use probe_rs::rtt::{Error as RttError, Rtt, ScanRegion};
use probe_rs::{Core, CoreInterface, MemoryInterface, Permissions, Session};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use swdscope_core::{
    ControlCmd, Endianness, MemoryRegion, Result, SwdScopeError, TerminalLine, TraceEvent,
    WriteCommand, is_safe_sram_region, is_write_permitted,
};

use crate::coalescer::PlannedReadChunk;
use crate::lease;

const MAX_RTT_LINE_BUF_BYTES: usize = 64 * 1024;
const RTT_CH0_POLL_INTERVAL_S: f64 = 0.005;
const RTT_CH1_MIN_POLL_INTERVAL_S: f64 = 0.001;
const RTT_CH1_LOW_RATE_ELAPSED_S: f64 = 0.010;
const RTT_CH1_HIGH_RATE_DRAIN_READS: usize = 4;
const RTT_CH1_LOW_RATE_DRAIN_READS: usize = 8;
const RTT_REATTACH_INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const RTT_REATTACH_MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RttAddressAttempt {
    ExactRegion(u64),
    FullScan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RttAttachSource {
    Exact,
    Hint,
    Scan,
}

/// Derives the ordered RTT lookup plan without touching the target.
///
/// An address supplied by the ELF is an exact safety boundary: never fall back to a
/// RAM-wide scan when it misses. By contrast an address merely discovered by an
/// earlier automatic scan is only a hint and must be retried with a fresh scan.
fn rtt_address_plan(exact: Option<u64>, hint: Option<u64>) -> Vec<RttAddressAttempt> {
    if let Some(addr) = exact {
        vec![RttAddressAttempt::ExactRegion(addr)]
    } else if let Some(addr) = hint {
        vec![
            RttAddressAttempt::ExactRegion(addr),
            RttAddressAttempt::FullScan,
        ]
    } else {
        vec![RttAddressAttempt::FullScan]
    }
}

fn rtt_attach_success_text(
    exact: Option<u64>,
    hint: Option<u64>,
    source: RttAttachSource,
    found_addr: u64,
) -> String {
    match (exact, hint, source) {
        (Some(exact), _, RttAttachSource::Exact) => format!("at exact address 0x{exact:08X}"),
        (None, Some(hint), RttAttachSource::Hint) => {
            format!(
                "via cached RTT hint 0x{hint:08X} (verified control block at 0x{found_addr:08X})"
            )
        }
        (None, Some(hint), _) => format!(
            "via refreshed automatic RAM scan at 0x{found_addr:08X} (previous hint 0x{hint:08X} missed)"
        ),
        (None, None, _) => format!("via automatic RAM scan at 0x{found_addr:08X}"),
        // A missing exact address must never take a non-exact lookup path.
        (Some(exact), _, _) => format!("at exact address 0x{exact:08X}"),
    }
}

/// Physical probe sessions are reserved inside `ProbeRsBackend` before `selected.open()`.
/// The OS-backed lease (shared via reference counting with the worker that drives this
/// backend) lives until the backend itself is dropped, including while an outstanding
/// blocking probe call outlives its worker handle. A separately launched MCP process is
/// excluded by the same OS kernel-backed lease (Windows named kernel object or Unix
/// owner-private advisory file lock).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RttRecoveryAction {
    KeepChannel,
    Reattach,
}

/// Classifies probe-rs UpChannel read failures. `ReadPointerChanged` is what probe-rs
/// returns after a target-only reset zeroes the target RTT indices (or another consumer
/// touched them); `ControlBlockCorrupted` can be observed transiently while firmware is
/// reinitializing its control block. Both require dropping the cached channel objects.
fn classify_rtt_read_error(err: &RttError) -> RttRecoveryAction {
    match err {
        RttError::ReadPointerChanged | RttError::ControlBlockCorrupted(_) => {
            RttRecoveryAction::Reattach
        }
        _ => RttRecoveryAction::KeepChannel,
    }
}

/// Monotonic RTT re-attach retry schedule.
///
/// Deadlines are absolute host `Instant`s anchored *after* a failed, possibly blocking
/// attach call returns. They never use the worker's session-relative `now_s` timestamp,
/// which may have been sampled before a slow tick/read and can already be older than the
/// backoff when `poll_auxiliary` is entered. An `Instant` also cannot be skewed by a
/// reconnect/reset of the session-relative clock.
#[derive(Debug, Clone, Copy)]
struct RttRetrySchedule {
    next_attach_at: Instant,
    backoff: Duration,
}

impl RttRetrySchedule {
    fn immediately(now: Instant) -> Self {
        Self {
            next_attach_at: now,
            backoff: RTT_REATTACH_INITIAL_BACKOFF,
        }
    }

    fn after_initial_failure(now: Instant) -> Self {
        Self {
            next_attach_at: now + RTT_REATTACH_INITIAL_BACKOFF,
            backoff: Self::next_backoff(RTT_REATTACH_INITIAL_BACKOFF),
        }
    }

    fn next_backoff(current: Duration) -> Duration {
        current
            .max(Duration::from_millis(1))
            .saturating_mul(2)
            .min(RTT_REATTACH_MAX_BACKOFF)
    }

    fn is_due(&self, now: Instant) -> bool {
        now >= self.next_attach_at
    }

    /// Schedules the next retry from the instant the failed attach actually returned.
    fn note_failure(&mut self, now_after_call: Instant) {
        let wait = self.backoff.max(Duration::from_millis(1));
        self.next_attach_at = now_after_call.checked_add(wait).unwrap_or(now_after_call);
        self.backoff = Self::next_backoff(wait);
    }

    #[cfg(test)]
    fn for_test_due(backoff: Duration) -> Self {
        Self {
            next_attach_at: Instant::now(),
            backoff,
        }
    }
}

fn should_log_new_rtt_attach_error(previous: Option<&str>, current: &str) -> bool {
    previous != Some(current)
}

fn should_poll_rtt_channel(now_s: f64, last_poll_s: f64, interval_s: f64) -> bool {
    now_s.is_finite() && (last_poll_s < 0.0 || now_s - last_poll_s >= interval_s)
}

/// Returns the bounded number of 2048-byte Ch1 reads allowed in this poll, or `None` when
/// the RTT metadata should be skipped to avoid burning SWD bandwidth at very high poll rates.
/// Low-rate polls (>=10 ms apart) drain up to 8x2048 bytes per call; normal/high-rate polls
/// are throttled to at most one RTT metadata pass per millisecond and up to 4x2048 bytes.
fn rtt_ch1_drain_budget(now_s: f64, last_poll_s: f64) -> Option<usize> {
    if !now_s.is_finite() {
        return None;
    }
    if last_poll_s < 0.0 {
        return Some(RTT_CH1_LOW_RATE_DRAIN_READS);
    }
    let elapsed = now_s - last_poll_s;
    if elapsed < RTT_CH1_MIN_POLL_INTERVAL_S {
        None
    } else if elapsed >= RTT_CH1_LOW_RATE_ELAPSED_S {
        Some(RTT_CH1_LOW_RATE_DRAIN_READS)
    } else {
        Some(RTT_CH1_HIGH_RATE_DRAIN_READS)
    }
}

/// Hardware-only helper. When the ELF supplied an exact `_SEGGER_RTT` address, only that
/// block is accepted: a RAM-wide scan could attach to a stale control block left behind by
/// previous firmware while the new block is still being initialized. An automatically
/// discovered address is a hint only: if it moves, re-scan instead of keeping a stale exact
/// address forever. Kept small/pure for reuse by attach and recovery.
fn attach_rtt_with_fallback(
    core: &mut Core<'_>,
    exact_addr: Option<u64>,
    hint_addr: Option<u64>,
) -> std::result::Result<(Rtt, RttAttachSource), RttError> {
    let attempts = rtt_address_plan(exact_addr, hint_addr);
    let mut last_error = None;
    for (index, attempt) in attempts.iter().copied().enumerate() {
        let result = match attempt {
            RttAddressAttempt::ExactRegion(addr) => {
                Rtt::attach_region(core, &ScanRegion::Exact(addr))
            }
            RttAddressAttempt::FullScan => Rtt::attach(core),
        };
        match result {
            Ok(rtt) => {
                let source = if exact_addr.is_some() {
                    RttAttachSource::Exact
                } else if hint_addr.is_some() && index == 0 {
                    RttAttachSource::Hint
                } else {
                    RttAttachSource::Scan
                };
                return Ok((rtt, source));
            }
            Err(err) => last_error = Some(err),
        }
    }
    Err(last_error.expect("RTT lookup plan always contains at least one attempt"))
}

fn rtt_attach_failure_text(
    exact_addr: Option<u64>,
    hint_addr: Option<u64>,
    err: &RttError,
) -> String {
    match (exact_addr, hint_addr) {
        (Some(addr), _) => {
            format!(
                "exact control block at 0x{addr:08X} failed: {err} (automatic RAM scan was not \
                 attempted because a stale block could be mistaken for this firmware)"
            )
        }
        (None, Some(hint)) => format!(
            "automatic RAM scan failed (previous hint 0x{hint:08X} missed and refreshed scan \
             found no control block): {err}"
        ),
        (None, None) => format!("automatic RAM scan failed: {err}"),
    }
}

fn append_rtt_log(logs: &mut Vec<TerminalLine>, now_s: f64, text: String) {
    logs.push(TerminalLine {
        timestamp_s: now_s,
        source: "RTT".into(),
        text,
    });
}

/// Summary of an attached physical debug probe (ST-Link, J-Link, CMSIS-DAP, ESP USB-JTAG).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeInfoSummary {
    pub identifier: String,
    pub vendor_id: u16,
    pub product_id: u16,
    #[serde(default)]
    pub interface: Option<u8>,
    pub serial_number: Option<String>,
    pub selector: String,
}

/// Formats a canonical `probe-rs` selector string
/// (`VID:PID[-INTERFACE][:SERIAL]`).
pub fn format_probe_selector(
    vid: u16,
    pid: u16,
    interface: Option<u8>,
    serial: Option<&str>,
) -> String {
    let mut selector = format!("{vid:04x}:{pid:04x}");
    if let Some(interface) = interface {
        selector.push_str(&format!("-{interface}"));
    }
    if let Some(serial) = serial.filter(|serial| !serial.is_empty()) {
        selector.push(':');
        selector.push_str(serial);
    }
    selector
}

/// Formats a candidate that can actually be passed back as a disambiguating selector.
/// `format_probe_selector` intentionally omits identifiers for probe summaries without a
/// serial number; for ambiguity errors that would show identical candidates that still
/// match multiple probes. Use the unique probe-rs identifier in that case.
fn format_exact_probe_candidate(
    vid: u16,
    pid: u16,
    interface: Option<u8>,
    serial: Option<&str>,
    identifier: &str,
) -> String {
    match serial.filter(|serial| !serial.is_empty()) {
        Some(serial) => format_probe_selector(vid, pid, interface, Some(serial)),
        None => identifier.to_string(),
    }
}

/// Checks whether a probe matches an exact user selector (`VID:PID`, `VID:PID:SERIAL`,
/// exact serial, or exact identifier). Substring matching is deliberately rejected:
/// `SERIAL123` must never silently select `SERIAL1234` on a multi-probe bench.
pub fn probe_matches_selector(
    vid: u16,
    pid: u16,
    interface: Option<u8>,
    serial: Option<&str>,
    identifier: &str,
    selector_str: &str,
) -> bool {
    let sel = selector_str.trim();
    if sel.is_empty() {
        return true;
    }
    let canonical = format_probe_selector(vid, pid, interface, serial);
    if canonical.eq_ignore_ascii_case(sel) {
        return true;
    }
    if let Ok(parsed) = sel.parse::<DebugProbeSelector>() {
        let vid_pid_ok = parsed.vendor_id == vid && parsed.product_id == pid;
        let interface_ok = parsed
            .interface
            .map(|wanted| interface == Some(wanted))
            .unwrap_or(true);
        let serial_ok = match (&parsed.serial_number, serial) {
            (Some(want), Some(actual)) => want == actual,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if vid_pid_ok && interface_ok && serial_ok {
            return true;
        }
    }
    let vid_pid = format!("{vid:04x}:{pid:04x}");
    vid_pid.eq_ignore_ascii_case(sel)
        || identifier.eq_ignore_ascii_case(sel)
        || serial.is_some_and(|s| s == sel)
}

/// Enumerates connected hardware debug probes via `probe-rs`.
pub fn list_available_probes() -> Vec<ProbeInfoSummary> {
    let lister = Lister::new();
    lister
        .list_all()
        .into_iter()
        .map(|p| {
            let selector = format_probe_selector(
                p.vendor_id,
                p.product_id,
                p.interface,
                p.serial_number.as_deref(),
            );
            ProbeInfoSummary {
                identifier: p.identifier,
                vendor_id: p.vendor_id,
                product_id: p.product_id,
                interface: p.interface,
                serial_number: p.serial_number,
                selector,
            }
        })
        .collect()
}

/// Unified hardware/mock memory transport trait executed inside the dedicated I/O worker thread.
pub trait TargetTransport: Send {
    fn probe_name(&self) -> String;
    fn target_name(&self) -> String;
    fn swd_speed_khz(&self) -> u32;
    /// Identity used by the worker lifecycle to prevent a detached worker that
    /// is still blocked in a probe call from overlapping a reconnect to the same
    /// physical target. Backends with an exclusive handle may override this.
    fn exclusivity_key(&self) -> String {
        format!("{}|{}", self.probe_name(), self.target_name())
    }
    /// Hardware sessions must be exclusive per physical probe; in-memory/
    /// simulated transports may opt out so independent tests/sessions can run.
    fn requires_exclusive_session(&self) -> bool {
        true
    }
    fn tick(&mut self, _dt_s: f64) {}
    fn read_memory_chunk(&mut self, chunk: &PlannedReadChunk, buf: &mut [u8]) -> Result<()>;
    fn write_variable(&mut self, cmd: &WriteCommand, regions: &[MemoryRegion]) -> Result<()>;
    fn poll_auxiliary(
        &mut self,
        _now_s: f64,
        _logs: &mut Vec<TerminalLine>,
        _traces: &mut Vec<TraceEvent>,
        _sdk_bytes: &mut Vec<u8>,
    ) {
    }
    fn handle_special_cmd(&mut self, _cmd: &ControlCmd) {}
    /// Validates a `ControlCmd::TriggerStepResponse` pre-step baseline before a
    /// simulated plant initializes to it. Hardware transports accept any baseline
    /// (the baseline is a real target write validated elsewhere); `MockFocMotorTarget`
    /// rejects non-finite/out-of-range baselines and operating points its PID/plant
    /// model cannot hold at physical equilibrium.
    fn validate_step_baseline(&self, _baseline_iq: f32) -> Result<()> {
        Ok(())
    }
    /// Updates the RTT control-block address after an ELF reload (or `None` for automatic scan).
    /// Backends without RTT support treat this as a no-op.
    fn set_rtt_address(&mut self, _addr: Option<u64>) -> Result<()> {
        Ok(())
    }
    /// Re-establishes a lost physical session after a USB unplug or target reset.
    /// In-memory transports are already healthy and treat this as a no-op.
    fn reconnect(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Real `probe-rs` non-halting SWD/JTAG + optional RTT backend.
pub struct ProbeRsBackend {
    /// `None` only after `reconnect()` released the old probe/session and opening a new
    /// one failed. Reads then return a clear error until a later reconnect succeeds.
    session: Option<Session>,
    probe_name: String,
    /// Physical identity (VID/PID/interface/serial) used to refuse overlapping
    /// sessions on the same probe even when the configured chip target differs.
    exclusivity_key: String,
    target_name: String,
    /// Exact selector pinned to the physical probe selected by the first connection.
    /// Reconnect must never silently switch to another probe with the same VID/PID.
    pinned_selector: String,
    requested_speed_khz: u32,
    enable_rtt: bool,
    /// Address supplied by the ELF (or explicit user configuration). Exact-only.
    rtt_exact_addr: Option<u64>,
    /// Address found by our own automatic scan. A hint that is allowed to go stale.
    rtt_discovered_addr: Option<u64>,
    /// Kept alive for the whole backend lifetime (including failed reconnects and
    /// blocking calls whose worker handle has already returned).
    lease: Arc<lease::ProbeLease>,
    swd_speed_khz: u32,
    rtt: Option<probe_rs::rtt::Rtt>,
    rtt_init_notice: Option<String>,
    rtt_line_buf: Vec<u8>,
    rtt_buf: [u8; 2048],
    last_rtt_ch0_poll_s: f64,
    last_rtt_ch1_poll_s: f64,
    rtt_retry: RttRetrySchedule,
    rtt_outage_reason: Option<String>,
    rtt_last_attach_error: Option<String>,
    rtt_ch0_read_error: Option<String>,
    rtt_ch1_read_error: Option<String>,
    rtt_poll_error: Option<String>,
    read_words_scratch: Vec<u32>,
    /// CPU/bus byte order of the attached target. Raw memory byte reconstruction for
    /// 16/32-bit probe-rs word reads/writes must use this, not a variable's declared type
    /// endianness (which may intentionally differ or be mixed in a coalesced chunk).
    target_endian: Endianness,
}

impl ProbeRsBackend {
    /// Connects to a real debug probe in **non-halting** mode (does NOT stop the running MCU CPU).
    pub fn connect(
        probe_selector: Option<&str>,
        chip: &str,
        speed_khz: u32,
        enable_rtt: bool,
    ) -> Result<Self> {
        Self::connect_with_rtt_addr(probe_selector, chip, speed_khz, enable_rtt, None)
    }

    /// Connects with an optional exact `_SEGGER_RTT` control block address (parsed from ELF)
    /// to avoid slow full-RAM RTT scanning.
    pub fn connect_with_rtt_addr(
        probe_selector: Option<&str>,
        chip: &str,
        speed_khz: u32,
        enable_rtt: bool,
        rtt_cb_addr: Option<u64>,
    ) -> Result<Self> {
        Self::connect_inner(
            probe_selector,
            chip,
            speed_khz,
            enable_rtt,
            rtt_cb_addr,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_inner(
        probe_selector: Option<&str>,
        chip: &str,
        speed_khz: u32,
        enable_rtt: bool,
        rtt_exact_addr: Option<u64>,
        rtt_discovered_addr: Option<u64>,
        preacquired_lease: Option<Arc<lease::ProbeLease>>,
        expected_exclusivity_key: Option<&str>,
    ) -> Result<Self> {
        let lister = Lister::new();
        let probes = lister.list_all();
        if probes.is_empty() {
            return Err(SwdScopeError::Transport(
                "No SWD/JTAG debug probe detected. Connect ST-Link / J-Link / CMSIS-DAP or switch to Mock FOC Motor mode.".into(),
            ));
        }

        let selector_trimmed = probe_selector.map(str::trim).unwrap_or("");
        let mut matching: Vec<_> = probes
            .into_iter()
            .filter(|p| {
                probe_matches_selector(
                    p.vendor_id,
                    p.product_id,
                    p.interface,
                    p.serial_number.as_deref(),
                    &p.identifier,
                    selector_trimmed,
                )
            })
            .collect();
        if matching.is_empty() {
            return Err(SwdScopeError::Transport(if selector_trimmed.is_empty() {
                "No SWD/JTAG debug probe detected. Connect ST-Link / J-Link / CMSIS-DAP or switch to Mock FOC Motor mode.".into()
            } else {
                format!("No probe matched selector '{selector_trimmed}'")
            }));
        }
        if matching.len() > 1 {
            let candidates = matching
                .iter()
                .map(|p| {
                    format_exact_probe_candidate(
                        p.vendor_id,
                        p.product_id,
                        p.interface,
                        p.serial_number.as_deref(),
                        &p.identifier,
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Err(SwdScopeError::Transport(format!(
                "Probe selector '{selector_trimmed}' is ambiguous; specify an exact candidate \
                 (VID:PID-INTERFACE:SERIAL, or the identifier for probes without a serial). \
                 Candidates: {candidates}"
            )));
        }
        let selected = matching.pop().expect("one probe matched");

        let probe_name = selected.identifier.clone();
        let pinned_selector = format_exact_probe_candidate(
            selected.vendor_id,
            selected.product_id,
            selected.interface,
            selected.serial_number.as_deref(),
            &selected.identifier,
        );
        let exclusivity_key = match selected
            .serial_number
            .as_deref()
            .filter(|serial| !serial.is_empty())
        {
            Some(serial) => format!(
                "probe:{:04x}:{:04x}:{:?}:serial:{}",
                selected.vendor_id, selected.product_id, selected.interface, serial
            ),
            None => format!(
                "probe:{:04x}:{:04x}:{:?}:identifier:{}",
                selected.vendor_id, selected.product_id, selected.interface, selected.identifier
            ),
        };
        if let Some(expected) = expected_exclusivity_key
            && expected != exclusivity_key
        {
            return Err(SwdScopeError::Transport(format!(
                "reconnect refused: pinned physical probe '{expected}' resolved to a different \
                 probe '{exclusivity_key}'; the original session's lease remains reserved"
            )));
        }
        // Reserve BEFORE selected.open(): every backend (desktop or MCP) acquires this
        // physical lease, and a reconnect carries its existing lease across the gap.
        let lease = match preacquired_lease {
            Some(lease) => lease,
            None => Arc::new(
                lease::ProbeLease::acquire(&exclusivity_key).map_err(|error| {
                    SwdScopeError::Transport(format!(
                        "a hardware session for '{exclusivity_key}' is already active in SwdScope \
                     (desktop or MCP), or its OS lease cannot be reserved: {error}"
                    ))
                })?,
            ),
        };
        let mut probe = selected.open().map_err(|e| {
            let extra = if cfg!(target_os = "linux") {
                " (Linux hint: install 69-probe-rs.rules udev permissions — see README)"
            } else {
                ""
            };
            SwdScopeError::Transport(format!("Failed to open probe: {e}{extra}"))
        })?;

        let actual_speed = probe.set_speed(speed_khz).map_err(|e| {
            SwdScopeError::Transport(format!(
                "The selected probe rejected SWD speed {speed_khz} kHz: {e}. Choose a supported speed, then reconnect."
            ))
        })?;
        let mut session = probe
            .attach(chip, Permissions::default())
            .map_err(|e| SwdScopeError::Transport(format!("Failed to attach to '{chip}': {e}")))?;
        let target_endian = match session.core(0) {
            Ok(mut core) => match core.endianness() {
                Ok(probe_rs::Endian::Big) => Endianness::Big,
                _ => Endianness::Little,
            },
            Err(_) => Endianness::Little,
        };

        let mut rtt_retry = RttRetrySchedule::immediately(Instant::now());
        let mut rtt_last_attach_error = None;
        let mut rtt_discovered_after_attach = rtt_discovered_addr;
        let (rtt, rtt_init_notice) = if enable_rtt {
            match session.core(0) {
                Ok(mut core) => {
                    match attach_rtt_with_fallback(&mut core, rtt_exact_addr, rtt_discovered_addr) {
                        Ok((rtt, source)) => {
                            let found_addr = rtt.ptr();
                            let where_text = rtt_attach_success_text(
                                rtt_exact_addr,
                                rtt_discovered_addr,
                                source,
                                found_addr,
                            );
                            // Remember only as a hint. `rtt_exact_addr` stays untouched so a
                            // discovered block can never silence automatic re-discovery.
                            rtt_discovered_after_attach = Some(found_addr);
                            (
                                Some(rtt),
                                Some(format!(
                                    "RTT attached successfully {where_text} (Up-Ch0 logs / Up-Ch1 capture)"
                                )),
                            )
                        }
                        Err(e) => {
                            let reason =
                                rtt_attach_failure_text(rtt_exact_addr, rtt_discovered_addr, &e);
                            // Anchor the initial backoff to the fresh monotonic time *after*
                            // this attach (which may itself have blocked) failed, not to any
                            // caller-supplied session timestamp.
                            rtt_retry = RttRetrySchedule::after_initial_failure(Instant::now());
                            rtt_last_attach_error = Some(reason.clone());
                            (
                                None,
                                Some(format!(
                                    "RTT attach skipped (no control block found): {reason}; retrying with backoff"
                                )),
                            )
                        }
                    }
                }
                Err(e) => {
                    let reason = format!("core(0) error: {e}");
                    rtt_retry = RttRetrySchedule::after_initial_failure(Instant::now());
                    rtt_last_attach_error = Some(reason.clone());
                    (
                        None,
                        Some(format!(
                            "RTT attach failed: {reason}; retrying with backoff"
                        )),
                    )
                }
            }
        } else {
            (None, None)
        };

        Ok(Self {
            session: Some(session),
            probe_name,
            exclusivity_key,
            target_name: chip.to_string(),
            pinned_selector,
            requested_speed_khz: speed_khz,
            enable_rtt,
            rtt_exact_addr,
            rtt_discovered_addr: rtt_discovered_after_attach,
            lease,
            swd_speed_khz: actual_speed,
            rtt,
            rtt_init_notice,
            rtt_line_buf: Vec::new(),
            rtt_buf: [0u8; 2048],
            last_rtt_ch0_poll_s: -1.0,
            last_rtt_ch1_poll_s: -1.0,
            rtt_retry,
            rtt_outage_reason: None,
            rtt_last_attach_error,
            rtt_ch0_read_error: None,
            rtt_ch1_read_error: None,
            rtt_poll_error: None,
            read_words_scratch: Vec::with_capacity(256),
            target_endian,
        })
    }

    fn try_attach_rtt(&mut self, log_now_s: f64, logs: &mut Vec<TerminalLine>) -> bool {
        let exact_before = self.rtt_exact_addr;
        let hint_before = self.rtt_discovered_addr;
        let result = {
            let Some(session) = self.session.as_mut() else {
                return false;
            };
            match session.core(0) {
                Ok(mut core) => attach_rtt_with_fallback(&mut core, exact_before, hint_before)
                    .map_err(|e| rtt_attach_failure_text(exact_before, hint_before, &e)),
                Err(e) => Err(format!("core(0) error: {e}")),
            }
        };

        match result {
            Ok((rtt, source)) => {
                let found_addr = rtt.ptr();
                let where_text =
                    rtt_attach_success_text(exact_before, hint_before, source, found_addr);
                self.rtt = Some(rtt);
                // Preserve a discovered address only as a hint. `rtt_exact_addr` is never
                // mutated here, so a moved block triggers the full scan fallback again.
                self.rtt_discovered_addr = Some(found_addr);
                self.rtt_line_buf.clear();
                self.rtt_ch0_read_error = None;
                self.rtt_ch1_read_error = None;
                self.rtt_poll_error = None;
                self.rtt_retry = RttRetrySchedule::immediately(Instant::now());
                self.rtt_last_attach_error = None;
                let text = if let Some(reason) = self.rtt_outage_reason.take() {
                    format!(
                        "[INFO] RTT reattached after {reason}: recovered control block at \
                         {where_text}; old RTT channel caches cleared"
                    )
                } else {
                    format!(
                        "[INFO] RTT attached on retry at {where_text} \
                         (Up-Ch0 logs / Up-Ch1 capture)"
                    )
                };
                append_rtt_log(logs, log_now_s, text);
                true
            }
            Err(err_text) => {
                if should_log_new_rtt_attach_error(self.rtt_last_attach_error.as_deref(), &err_text)
                {
                    let text = if let Some(reason) = self.rtt_outage_reason.as_deref() {
                        format!(
                            "[WARN] RTT reattach after {reason} failed: {err_text}; \
                             retrying with exponential backoff"
                        )
                    } else {
                        format!(
                            "[WARN] RTT attach retry failed: {err_text}; \
                             retrying with exponential backoff"
                        )
                    };
                    append_rtt_log(logs, log_now_s, text);
                    self.rtt_last_attach_error = Some(err_text);
                }
                // The attach just blocked for an unknown duration. Schedule from the
                // monotonic instant *after* it returned; never from the stale poll
                // timestamp or the time the call started.
                self.rtt_retry.note_failure(Instant::now());
                false
            }
        }
    }

    fn note_rtt_read_error(
        &mut self,
        channel: &str,
        err: &RttError,
        now_s: f64,
        logs: &mut Vec<TerminalLine>,
    ) {
        let text =
            format!("[WARN] RTT {channel} read failed: {err}; keeping current RTT attachment");
        let slot = if channel == "Up-Ch0" {
            &mut self.rtt_ch0_read_error
        } else {
            &mut self.rtt_ch1_read_error
        };
        if slot.as_deref() != Some(text.as_str()) {
            append_rtt_log(logs, now_s, text.clone());
            *slot = Some(text);
        }
    }

    fn clear_rtt_read_error(&mut self, channel: &str, now_s: f64, logs: &mut Vec<TerminalLine>) {
        let slot = if channel == "Up-Ch0" {
            &mut self.rtt_ch0_read_error
        } else {
            &mut self.rtt_ch1_read_error
        };
        if slot.take().is_some() {
            append_rtt_log(logs, now_s, format!("[INFO] RTT {channel} reads recovered"));
        }
    }
}

impl TargetTransport for ProbeRsBackend {
    fn probe_name(&self) -> String {
        self.probe_name.clone()
    }

    fn target_name(&self) -> String {
        self.target_name.clone()
    }
    fn exclusivity_key(&self) -> String {
        self.exclusivity_key.clone()
    }
    fn requires_exclusive_session(&self) -> bool {
        true
    }

    fn swd_speed_khz(&self) -> u32 {
        self.swd_speed_khz
    }

    fn set_rtt_address(&mut self, addr: Option<u64>) -> Result<()> {
        self.rtt_exact_addr = addr;
        // A firmware/ELF address update invalidates any previous automatic discovery.
        self.rtt_discovered_addr = None;
        if !self.enable_rtt {
            return Ok(());
        }
        // Drop the old RTT attachment/channel caches. The next poll reattaches immediately
        // against the new address (or automatic scan), including while the session is live.
        self.rtt = None;
        self.rtt_init_notice = None;
        self.rtt_line_buf.clear();
        self.rtt_ch0_read_error = None;
        self.rtt_ch1_read_error = None;
        self.rtt_poll_error = None;
        self.rtt_last_attach_error = None;
        self.rtt_retry = RttRetrySchedule::immediately(Instant::now());
        self.rtt_outage_reason = self.session.is_some().then(|| match addr {
            Some(addr) => format!("control-block address update to 0x{addr:08X}"),
            None => "control-block address cleared (automatic scan)".into(),
        });
        Ok(())
    }

    fn reconnect(&mut self) -> Result<()> {
        // Pin to the physical probe selected by the original connection. A fresh
        // automatic VID:PID lookup could choose another probe and leave the worker's
        // exclusivity slot pointing at the old one.
        let selector = self.pinned_selector.clone();
        let target_name = self.target_name.clone();
        let speed_khz = self.requested_speed_khz;
        let enable_rtt = self.enable_rtt;
        let rtt_exact_addr = self.rtt_exact_addr;
        let rtt_discovered_addr = self.rtt_discovered_addr;
        // Release our old probe/session *before* enumerating/attaching again. nusb/IOKit
        // interfaces are exclusive; holding the old Session while opening a fresh one
        // makes reconnect fail on Linux/macOS when only the target was reset.
        // The physical lease stays held across this gap.
        self.session = None;
        self.rtt = None;
        let fresh = Self::connect_inner(
            Some(selector.as_str()),
            &target_name,
            speed_khz,
            enable_rtt,
            rtt_exact_addr,
            rtt_discovered_addr,
            Some(Arc::clone(&self.lease)),
            Some(&self.exclusivity_key),
        )?;
        *self = fresh;
        Ok(())
    }

    fn read_memory_chunk(&mut self, chunk: &PlannedReadChunk, buf: &mut [u8]) -> Result<()> {
        ensure_read_buffer(chunk, buf)?;
        let target_endian = self.target_endian;
        let session = self.session.as_mut().ok_or_else(|| {
            SwdScopeError::Transport(
                "probe session is disconnected; waiting for reconnect to succeed".into(),
            )
        })?;
        let mut core = session
            .core(0)
            .map_err(|e| SwdScopeError::Transport(format!("core(0) error: {e}")))?;

        // Fast path: 4-byte aligned coalesced SRAM chunk uses 32-bit MEM-AP auto-increment bursts
        // with zero per-tick heap allocation!
        if chunk.aligned_32 && chunk.base_addr.is_multiple_of(4) && chunk.byte_len.is_multiple_of(4)
        {
            let word_count = chunk.byte_len / 4;
            if self.read_words_scratch.len() < word_count {
                self.read_words_scratch.resize(word_count, 0);
            }
            let words = &mut self.read_words_scratch[..word_count];
            core.read_32(chunk.base_addr, words)
                .map_err(|e| SwdScopeError::Transport(format!("SWD read_32 failed: {e}")))?;
            for (i, w) in words.iter().enumerate() {
                let bytes = match target_endian {
                    Endianness::Little => w.to_le_bytes(),
                    Endianness::Big => w.to_be_bytes(),
                };
                buf[i * 4..(i + 1) * 4].copy_from_slice(&bytes);
            }
            return Ok(());
        }

        // Exact-width path for non-coalesced peripheral registers or unaligned reads.
        match chunk.byte_len {
            1 => {
                let v = core.read_word_8(chunk.base_addr).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD read_word_8 failed: {e}"))
                })?;
                buf[0] = v;
            }
            2 if chunk.base_addr.is_multiple_of(2) => {
                let v = core.read_word_16(chunk.base_addr).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD read_word_16 failed: {e}"))
                })?;
                let bytes = match target_endian {
                    Endianness::Little => v.to_le_bytes(),
                    Endianness::Big => v.to_be_bytes(),
                };
                buf[0..2].copy_from_slice(&bytes);
            }
            4 if chunk.base_addr.is_multiple_of(4) => {
                let v = core.read_word_32(chunk.base_addr).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD read_word_32 failed: {e}"))
                })?;
                let bytes = match target_endian {
                    Endianness::Little => v.to_le_bytes(),
                    Endianness::Big => v.to_be_bytes(),
                };
                buf[0..4].copy_from_slice(&bytes);
            }
            n => {
                core.read_8(chunk.base_addr, &mut buf[..n])
                    .map_err(|e| SwdScopeError::Transport(format!("SWD read_8 failed: {e}")))?;
            }
        }
        Ok(())
    }

    fn write_variable(&mut self, cmd: &WriteCommand, regions: &[MemoryRegion]) -> Result<()> {
        if cmd.var.read_only {
            return Err(SwdScopeError::ReadOnlyVariable(
                cmd.var.canonical_path.clone(),
            ));
        }
        if !is_write_permitted(cmd.var.address, cmd.var.value_type.byte_size(), regions) {
            return Err(SwdScopeError::Transport(format!(
                "refusing write to '{}': address overlaps a read-only memory region",
                cmd.var.canonical_path
            )));
        }
        if !is_safe_sram_region(cmd.var.address, cmd.var.value_type.byte_size(), regions) {
            return Err(SwdScopeError::Transport(format!(
                "refusing live write to '{}' at 0x{:08X}: online tuning is restricted to verified safe SRAM",
                cmd.var.canonical_path, cmd.var.address
            )));
        }
        let target_endian = self.target_endian;
        let session = self.session.as_mut().ok_or_else(|| {
            SwdScopeError::Transport(
                "probe session is disconnected; waiting for reconnect to succeed".into(),
            )
        })?;
        let mut core = session
            .core(0)
            .map_err(|e| SwdScopeError::Transport(format!("core(0) error: {e}")))?;

        let raw_val = crate::write_guard::prepare_write_value(cmd)?.typed;

        let bytes = if cmd.var.value_type.is_bitfield() {
            // Read-Modify-Write using aligned word reads where possible (safe on 32-bit registers too!)
            let sz = cmd.var.value_type.byte_size();
            let mut existing = vec![0u8; sz];
            match sz {
                1 => {
                    existing[0] = core.read_word_8(cmd.var.address).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_word_8 failed: {e}"))
                    })?;
                }
                2 if cmd.var.address.is_multiple_of(2) => {
                    let v = core.read_word_16(cmd.var.address).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_word_16 failed: {e}"))
                    })?;
                    let bytes = match target_endian {
                        Endianness::Little => v.to_le_bytes(),
                        Endianness::Big => v.to_be_bytes(),
                    };
                    existing.copy_from_slice(&bytes);
                }
                4 if cmd.var.address.is_multiple_of(4) => {
                    let v = core.read_word_32(cmd.var.address).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_word_32 failed: {e}"))
                    })?;
                    let bytes = match target_endian {
                        Endianness::Little => v.to_le_bytes(),
                        Endianness::Big => v.to_be_bytes(),
                    };
                    existing.copy_from_slice(&bytes);
                }
                _ => {
                    core.read_8(cmd.var.address, &mut existing).map_err(|e| {
                        SwdScopeError::Transport(format!("SWD RMW read_8 failed: {e}"))
                    })?;
                }
            }
            cmd.var
                .value_type
                .apply_bitfield_rmw(&existing, raw_val, cmd.var.endian)?
        } else {
            cmd.var
                .value_type
                .encode_to_bytes(raw_val, cmd.var.endian)?
        };

        // Use exact aligned bus width when possible so 32-bit PID parameter writes are bus-atomic!
        match bytes.len() {
            1 => core
                .write_word_8(cmd.var.address, bytes[0])
                .map_err(|e| SwdScopeError::Transport(format!("SWD write_word_8 failed: {e}")))?,
            2 if cmd.var.address.is_multiple_of(2) => {
                let v = match target_endian {
                    Endianness::Little => u16::from_le_bytes([bytes[0], bytes[1]]),
                    Endianness::Big => u16::from_be_bytes([bytes[0], bytes[1]]),
                };
                core.write_word_16(cmd.var.address, v).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD write_word_16 failed: {e}"))
                })?;
            }
            4 if cmd.var.address.is_multiple_of(4) => {
                let v = match target_endian {
                    Endianness::Little => {
                        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                    }
                    Endianness::Big => u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                };
                core.write_word_32(cmd.var.address, v).map_err(|e| {
                    SwdScopeError::Transport(format!("SWD write_word_32 failed: {e}"))
                })?;
            }
            _ => core
                .write_8(cmd.var.address, &bytes)
                .map_err(|e| SwdScopeError::Transport(format!("SWD write_8 failed: {e}")))?,
        }
        Ok(())
    }

    fn poll_auxiliary(
        &mut self,
        now_s: f64,
        logs: &mut Vec<TerminalLine>,
        _traces: &mut Vec<TraceEvent>,
        sdk_bytes: &mut Vec<u8>,
    ) {
        if let Some(notice) = self.rtt_init_notice.take() {
            append_rtt_log(logs, now_s, notice);
        }
        if !self.enable_rtt || self.session.is_none() {
            return;
        }

        // Initial attach may have failed while firmware had not yet initialized RTT; retries
        // also serve recovery after the control block disappears temporarily.
        if self.rtt.is_none() {
            // Due checks use the internal monotonic Instant schedule, not the caller's
            // session-relative timestamp (which may be stale after slow tick/read).
            if self.rtt_retry.is_due(Instant::now()) {
                self.try_attach_rtt(now_s, logs);
            }
        }
        if self.rtt.is_none() {
            return;
        }

        let ch0_due =
            should_poll_rtt_channel(now_s, self.last_rtt_ch0_poll_s, RTT_CH0_POLL_INTERVAL_S);
        let ch1_budget = rtt_ch1_drain_budget(now_s, self.last_rtt_ch1_poll_s);
        if !ch0_due && ch1_budget.is_none() {
            return;
        }

        // Take the RTT handle out of `self` so channel borrows and our own error/log state
        // mutations stay disjoint, then put it back (or replace it after a recovery attach).
        let Some(mut rtt) = self.rtt.take() else {
            return;
        };
        // Temporarily move the Session out so the Core borrow inside the RTT block does not
        // conflict with mutating our own RTT bookkeeping fields on `self`.
        let Some(mut session) = self.session.take() else {
            self.rtt = Some(rtt);
            return;
        };
        let mut reattach_reason: Option<String> = None;
        let mut core_unavailable = false;
        match session.core(0) {
            Ok(mut core) => {
                // Throttle RTT Up-Channel 0 text log polling (~200 Hz) so it never bottlenecks kHz SWD sampling.
                if ch0_due {
                    self.last_rtt_ch0_poll_s = now_s;
                    if let Some(ch0) = rtt.up_channels().iter_mut().find(|c| c.number() == 0) {
                        match ch0.read(&mut core, &mut self.rtt_buf) {
                            Ok(count) => {
                                self.clear_rtt_read_error("Up-Ch0", now_s, logs);
                                if count > 0 {
                                    self.rtt_line_buf.extend_from_slice(&self.rtt_buf[..count]);
                                    while let Some(pos) =
                                        self.rtt_line_buf.iter().position(|&b| b == b'\n')
                                    {
                                        let mut line_bytes: Vec<u8> =
                                            self.rtt_line_buf.drain(..=pos).collect();
                                        if line_bytes.last() == Some(&b'\n') {
                                            line_bytes.pop();
                                        }
                                        if line_bytes.last() == Some(&b'\r') {
                                            line_bytes.pop();
                                        }
                                        let line =
                                            String::from_utf8_lossy(&line_bytes).into_owned();
                                        if !line.trim().is_empty() {
                                            logs.push(TerminalLine {
                                                timestamp_s: now_s,
                                                source: "RTT Ch0".into(),
                                                text: line,
                                            });
                                        }
                                    }
                                    // Guard against unbounded growth if binary noise without `\n` arrives on RTT Ch0
                                    if self.rtt_line_buf.len() > MAX_RTT_LINE_BUF_BYTES {
                                        self.rtt_line_buf.clear();
                                        logs.push(TerminalLine {
                                            timestamp_s: now_s,
                                            source: "RTT Ch0".into(),
                                            text:
                                                "[WARN] Discarded >64KB non-newline data on RTT Ch0"
                                                    .into(),
                                        });
                                    }
                                }
                            }
                            Err(err) => match classify_rtt_read_error(&err) {
                                RttRecoveryAction::Reattach => {
                                    reattach_reason = Some(format!("Up-Ch0 {err}"));
                                }
                                RttRecoveryAction::KeepChannel => {
                                    self.note_rtt_read_error("Up-Ch0", &err, now_s, logs);
                                }
                            },
                        }
                    }
                }

                // RTT Up-Channel 1: Tier 3 high-speed binary stream from `swdscope_target.h`.
                // One poll performs a bounded drain (up to 8x2048 at low poll rates, 4x2048 at
                // normal/high rates) and RTT metadata is skipped entirely when called faster than
                // once per millisecond (e.g. 20 kHz worker polling).
                if reattach_reason.is_none()
                    && let Some(budget) = ch1_budget
                {
                    self.last_rtt_ch1_poll_s = now_s;
                    if let Some(ch1) = rtt.up_channels().iter_mut().find(|c| c.number() == 1) {
                        for _ in 0..budget {
                            match ch1.read(&mut core, &mut self.rtt_buf) {
                                Ok(0) => {
                                    self.clear_rtt_read_error("Up-Ch1", now_s, logs);
                                    break;
                                }
                                Ok(count) => {
                                    self.clear_rtt_read_error("Up-Ch1", now_s, logs);
                                    sdk_bytes.extend_from_slice(&self.rtt_buf[..count]);
                                    if count < self.rtt_buf.len() {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    match classify_rtt_read_error(&err) {
                                        RttRecoveryAction::Reattach => {
                                            reattach_reason = Some(format!("Up-Ch1 {err}"));
                                        }
                                        RttRecoveryAction::KeepChannel => {
                                            self.note_rtt_read_error("Up-Ch1", &err, now_s, logs);
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Err(_) => {
                core_unavailable = true;
            }
        }
        self.session = Some(session);
        self.rtt = Some(rtt);
        if core_unavailable {
            let text =
                "[WARN] RTT poll skipped: core(0) unavailable; keeping current RTT attachment"
                    .to_string();
            if self.rtt_poll_error.as_deref() != Some(text.as_str()) {
                append_rtt_log(logs, now_s, text.clone());
                self.rtt_poll_error = Some(text);
            }
            return;
        }
        self.rtt_poll_error = None;

        if let Some(reason) = reattach_reason {
            // Drop all cached channel state and rebuild RTT from the current control block
            // (exact address first, automatic scan fallback).
            self.rtt = None;
            self.rtt_line_buf.clear();
            self.rtt_ch0_read_error = None;
            self.rtt_ch1_read_error = None;
            self.rtt_poll_error = None;
            self.rtt_last_attach_error = None;
            self.rtt_retry = RttRetrySchedule::immediately(Instant::now());
            self.rtt_outage_reason = Some(reason);
            let _ = self.try_attach_rtt(now_s, logs);
        }
    }
}

/// Guard the public transport boundary before any caller-supplied slice is indexed.
/// `PlannedReadChunk::byte_len` normally matches `buf`, but direct trait callers can
/// violate that contract without going through the worker.
fn ensure_read_buffer(chunk: &PlannedReadChunk, buf: &[u8]) -> Result<()> {
    if buf.len() < chunk.byte_len {
        return Err(SwdScopeError::Transport(format!(
            "read buffer too small for chunk at 0x{:08X}: need {} bytes, got {}",
            chunk.base_addr,
            chunk.byte_len,
            buf.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_selector_requires_exact_match_and_rejects_substrings() {
        let sel = format_probe_selector(0x0483, 0x374e, None, Some("002A001B3231510935323834"));
        assert_eq!(sel, "0483:374e:002A001B3231510935323834");
        assert!(probe_matches_selector(
            0x0483,
            0x374e,
            None,
            Some("002A001B3231510935323834"),
            "STLink V3",
            &sel
        ));
        assert!(probe_matches_selector(
            0x0483,
            0x374e,
            None,
            Some("002A001B3231510935323834"),
            "STLink V3",
            "0483:374e"
        ));
        assert!(!probe_matches_selector(
            0x0483,
            0x374e,
            None,
            Some("DIFFERENT_SN"),
            "STLink V3",
            &sel
        ));
        assert!(probe_matches_selector(
            0x0483,
            0x374e,
            None,
            Some("002A001B3231510935323834"),
            "STLink V3",
            "002A001B3231510935323834"
        ));
        assert!(!probe_matches_selector(
            0x0483,
            0x374e,
            None,
            Some("SERIAL1234"),
            "STLink V3",
            "SERIAL123"
        ));
        assert!(!probe_matches_selector(
            0x0483,
            0x374e,
            None,
            Some("SERIAL1234"),
            "STLink V3",
            "Link V"
        ));
        let with_interface = format_probe_selector(0x0403, 0x6010, Some(1), Some("SERIAL"));
        assert_eq!(with_interface, "0403:6010-1:SERIAL");
        assert!(probe_matches_selector(
            0x0403,
            0x6010,
            Some(1),
            Some("SERIAL"),
            "FTDI",
            &with_interface
        ));
        assert!(!probe_matches_selector(
            0x0403,
            0x6010,
            Some(0),
            Some("SERIAL"),
            "FTDI",
            &with_interface
        ));
    }

    #[test]
    fn rtt_read_pointer_change_and_control_block_corruption_request_reattach() {
        assert_eq!(
            classify_rtt_read_error(&RttError::ReadPointerChanged),
            RttRecoveryAction::Reattach
        );
        assert_eq!(
            classify_rtt_read_error(&RttError::ControlBlockCorrupted("reset".into())),
            RttRecoveryAction::Reattach
        );
        assert_eq!(
            classify_rtt_read_error(&RttError::ControlBlockNotFound),
            RttRecoveryAction::KeepChannel
        );
        let text =
            rtt_attach_failure_text(Some(0x2000_0100), None, &RttError::ControlBlockNotFound);
        assert!(text.contains("0x20000100") && text.contains("automatic RAM scan"));
    }

    #[test]
    fn rtt_ch1_budget_is_throttled_at_high_rate_and_bounded_when_draining_low_rate() {
        assert_eq!(rtt_ch1_drain_budget(0.0, -1.0), Some(8));
        // 20 kHz polling: no RTT metadata read on most iterations.
        assert_eq!(rtt_ch1_drain_budget(0.0005, 0.0), None);
        assert_eq!(rtt_ch1_drain_budget(0.001, 0.0), Some(4));
        // Normal-rate drain is bounded to 4x2048; >=10ms (<=100 Hz) expands to 8x2048.
        assert_eq!(rtt_ch1_drain_budget(0.0099, 0.0), Some(4));
        assert_eq!(rtt_ch1_drain_budget(0.010, 0.0), Some(8));
        assert_eq!(rtt_ch1_drain_budget(0.200, 0.0), Some(8));
        assert_eq!(rtt_ch1_drain_budget(f64::NAN, 0.0), None);

        assert!(should_poll_rtt_channel(0.005, 0.0, RTT_CH0_POLL_INTERVAL_S));
        assert!(!should_poll_rtt_channel(
            0.0049,
            0.0,
            RTT_CH0_POLL_INTERVAL_S
        ));
    }

    #[test]
    fn rtt_reattach_backoff_grows_to_cap_and_duplicate_errors_are_suppressed() {
        let mut backoff = RTT_REATTACH_INITIAL_BACKOFF;
        for expected_secs in [4, 8, 16, 30, 30] {
            backoff = RttRetrySchedule::next_backoff(backoff);
            assert_eq!(backoff, Duration::from_secs(expected_secs));
        }
        assert_eq!(
            RttRetrySchedule::next_backoff(Duration::ZERO),
            Duration::from_millis(2)
        );
        assert!(should_log_new_rtt_attach_error(None, "no control block"));
        assert!(!should_log_new_rtt_attach_error(
            Some("no control block"),
            "no control block"
        ));
        assert!(should_log_new_rtt_attach_error(
            Some("no control block"),
            "probe busy"
        ));
    }

    #[test]
    fn rtt_retry_deadline_is_anchored_after_a_slow_failed_attach_call() {
        // Simulate a poll whose attach/RAM scan started at `started`, blocked for 5s
        // (> backoff), and failed at `returned`. The retry slot must begin at the instant
        // the blocking call returned, never at the stale poll timestamp.
        let started = Instant::now();
        let mut schedule = RttRetrySchedule::for_test_due(Duration::from_millis(200));
        let returned = started + Duration::from_secs(5);
        schedule.note_failure(returned);
        assert!(!schedule.is_due(returned));
        assert!(!schedule.is_due(returned + Duration::from_millis(199)));
        assert!(schedule.is_due(returned + Duration::from_millis(200)));
        assert_eq!(schedule.backoff, Duration::from_millis(400));

        // A second slow failure anchors again after its own return instant and uses the
        // doubled backoff (not the elapsed time of the attach).
        let returned_again = returned + Duration::from_secs(10);
        schedule.note_failure(returned_again);
        assert!(!schedule.is_due(returned_again + Duration::from_millis(399)));
        assert!(schedule.is_due(returned_again + Duration::from_millis(400)));

        // Initial connect-failure backoff is anchored to the monotonic instant after the
        // failed attach and later failures grow to the 30s cap.
        let mut initial = RttRetrySchedule::after_initial_failure(started);
        assert!(!initial.is_due(started + Duration::from_millis(1999)));
        assert!(initial.is_due(started + Duration::from_secs(2)));
        for _ in 0..8 {
            initial.note_failure(started);
        }
        assert_eq!(initial.backoff, RTT_REATTACH_MAX_BACKOFF);
    }

    #[test]
    fn discovered_rtt_address_is_only_a_hint_while_elf_address_stays_exact() {
        assert_eq!(
            rtt_address_plan(None, None),
            vec![RttAddressAttempt::FullScan]
        );
        assert_eq!(
            rtt_address_plan(None, Some(0x2000_1000)),
            vec![
                RttAddressAttempt::ExactRegion(0x2000_1000),
                RttAddressAttempt::FullScan,
            ],
            "a discovered block may move; missing it must fall back to a fresh scan"
        );
        assert_eq!(
            rtt_address_plan(Some(0x2000_2000), Some(0x2000_1000)),
            vec![RttAddressAttempt::ExactRegion(0x2000_2000)],
            "an ELF-supplied address is a safety boundary and must never scan all RAM"
        );
        let exact_text =
            rtt_attach_success_text(Some(0x2000_2000), None, RttAttachSource::Exact, 0x2000_2000);
        assert!(exact_text.contains("exact address 0x20002000"));
        let refreshed_text =
            rtt_attach_success_text(None, Some(0x2000_1000), RttAttachSource::Scan, 0x2000_3000);
        assert!(
            refreshed_text.contains("previous hint 0x20001000 missed")
                && refreshed_text.contains("0x20003000"),
            "{refreshed_text}"
        );
        let failure =
            rtt_attach_failure_text(None, Some(0x2000_1000), &RttError::ControlBlockNotFound);
        assert!(
            failure.contains("previous hint 0x20001000 missed"),
            "{failure}"
        );
        let exact_failure =
            rtt_attach_failure_text(Some(0x2000_2000), None, &RttError::ControlBlockNotFound);
        assert!(
            exact_failure.contains("automatic RAM scan was not attempted"),
            "{exact_failure}"
        );
    }

    #[test]
    fn ambiguous_probe_candidates_include_interface_or_unique_identifier() {
        let with_serial =
            format_exact_probe_candidate(0x0403, 0x6010, Some(1), Some("SER123"), "FTDI A");
        assert_eq!(with_serial, "0403:6010-1:SER123");
        assert!(
            probe_matches_selector(
                0x0403,
                0x6010,
                Some(1),
                Some("SER123"),
                "FTDI A",
                &with_serial
            ),
            "candidate with interface must select exactly the matching interface"
        );
        let without_serial =
            format_exact_probe_candidate(0x0483, 0x374e, Some(0), None, "CMSIS-DAP:001");
        assert_eq!(without_serial, "CMSIS-DAP:001");
        assert!(probe_matches_selector(
            0x0483,
            0x374e,
            Some(0),
            None,
            "CMSIS-DAP:001",
            &without_serial
        ));
        assert!(!probe_matches_selector(
            0x0483,
            0x374e,
            Some(1),
            None,
            "CMSIS-DAP:002",
            &without_serial
        ));
    }

    #[test]
    fn probe_session_lease_is_acquired_before_open_and_released_on_drop() {
        let key = "probe:test-lease:unique-reservation";
        let first = lease::ProbeLease::acquire(key).expect("first lease");
        let err = lease::ProbeLease::acquire(key)
            .err()
            .expect("second concurrent session for one physical probe must be refused");
        assert!(err.to_string().contains("already active"), "{err}");
        drop(first);
        let third =
            lease::ProbeLease::acquire(key).expect("dropping the backend must release its lease");
        drop(third);
        let fourth = lease::ProbeLease::acquire(key).expect("released lease can be reacquired");
        drop(fourth);
    }

    #[test]
    fn read_buffer_guard_rejects_short_slices_without_indexing() {
        let chunk = PlannedReadChunk {
            base_addr: 0x2000_0000,
            byte_len: 4,
            aligned_32: true,
            coalesced: true,
            extractions: Vec::new(),
        };
        let err = ensure_read_buffer(&chunk, &[0u8; 3]).unwrap_err();
        assert!(err.to_string().contains("read buffer too small"), "{err}");
        assert!(ensure_read_buffer(&chunk, &[0u8; 4]).is_ok());
    }
}
