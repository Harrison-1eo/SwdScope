use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use egui::{Color32, RichText, Ui};
use egui_plot::{HLine, Legend, Line, Plot, PlotPoints, VLine};
use serde::{Deserialize, Serialize};
use swdscope_core::{
    ActiveVar, ChannelConfig, ControlCmd, MemoryRegion, ProjectConfig, ScalarSpec, ScalarValue,
    SymbolNode, SymbolNodeKind, SymbolTable, TerminalLine, TransportKindConfig, TriggerCondition,
    TriggerConfig, TriggerMode, VariableId, WatchVariable, WriteCommand, is_safe_sram_region,
    is_write_permitted,
};
use swdscope_elf::{ElfHotReloader, ElfReloadEvent, parse_elf_file};
use swdscope_protocol::{BinaryFrameDecoder, ProtocolConfig};
use swdscope_timeseries::{TriggerState, WindowFunction, check_fft_sampling, compute_fft_spectrum};
use swdscope_trace::{
    DEFAULT_PERFETTO_PORT, PerfettoHttpBridge, encode_pftrace, open_url_in_browser,
    write_pftrace_file,
};
use swdscope_transport::{
    MockFocMotorTarget, ProbeInfoSummary, ProbeRsBackend, SerialReaderWorker, TargetTransport,
    TransportWorkerConfig, TransportWorkerHandle, list_available_probes, try_list_serial_ports,
};

use crate::panels::{WorkbenchPane, create_default_tile_tree};
use crate::pipeline::{PipelineCmd, PipelineWorkerHandle};
use crate::theme::{apply_industrial_dark_theme, color32_from_rgb, trace_color};

const MAX_WATCHED_VARS: usize = 128;
const ACCESSIBILITY_PREFS_KEY: &str = "swdscope_accessibility_v1";

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct AccessibilityPrefs {
    #[serde(default = "default_ui_scale")]
    ui_scale: f32,
    #[serde(default)]
    high_contrast: bool,
}

fn default_ui_scale() -> f32 {
    1.0
}

/// One exported record per retained terminal line. Embedded control newlines
/// are visibly escaped so timestamps/sources remain parseable.
fn format_log_export(lines: &[TerminalLine]) -> String {
    let mut out = String::new();
    for line in lines {
        let escaped = escape_log_field(&line.text);
        out.push_str(&format!(
            "[{:012.6}] [{}] {}\n",
            line.timestamp_s,
            escape_log_field(&line.source),
            escaped
        ));
    }
    out
}

fn escape_log_field(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                let _ = write!(out, "\\u{{{:04x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn format_log_export_document(lines: &[TerminalLine], ring_evicted: u64) -> String {
    format!(
        "# SwdScope log export v1\n# exported_lines={}\n# ring_evicted_before_export={ring_evicted}\n# Integrity note: counts cover the bounded in-memory log ring only; upstream transport backpressure losses are reported separately in worker diagnostics.\n{}",
        lines.len(),
        format_log_export(lines)
    )
}

fn write_log_export_atomic(path: &Path, document: &str) -> std::io::Result<usize> {
    use std::io::Write as _;
    let (temp_path, file) = create_csv_temp_file(path)?;
    let mut temp_guard = CleanupCsvTemp {
        path: temp_path.clone(),
        committed: false,
    };
    let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
    writer.write_all(document.as_bytes())?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    std::fs::rename(&temp_path, path)?;
    temp_guard.committed = true;
    Ok(document.len())
}

/// Wrapping-safe acknowledgement test for a monotonic ClearBuffers generation.
fn clear_generation_completed(current: u64, target: u64) -> bool {
    current.wrapping_sub(target) < (1u64 << 63)
}

/// A pending Clear acknowledgement blocks binding resolution only for the
/// pipeline instance that accepted the Clear command.
fn pending_clear_blocks_resolution(
    pending_owner: u64,
    target: u64,
    current_owner: u64,
    current_generation: u64,
) -> bool {
    pending_owner == current_owner && !clear_generation_completed(current_generation, target)
}

#[derive(Debug, Clone)]
enum PendingProjectAction {
    Exit,
    LoadProject(PathBuf),
    LoadProtocol(PathBuf),
    UnloadProtocol,
    StartDemo,
    SwitchProbe(ProbeSelection),
    LoadElf(PathBuf),
}

impl PendingProjectAction {
    fn discard_label(&self) -> &'static str {
        match self {
            Self::Exit => "Discard changes and exit",
            Self::LoadProject(_) => "Discard changes and open project",
            Self::LoadProtocol(_) => "Discard changes and load protocol",
            Self::UnloadProtocol => "Discard changes and unload protocol",
            Self::StartDemo => "Discard changes and start demo",
            Self::SwitchProbe(_) => "Discard changes and switch probe",
            Self::LoadElf(_) => "Discard changes and load ELF",
        }
    }
}

#[derive(Debug, Default)]
struct ProjectDirtyTracker {
    saved_fingerprint: Option<String>,
    confirmation_open: bool,
    allow_exit: bool,
    allow_exit_for_fingerprint: Option<String>,
    pending_action: Option<PendingProjectAction>,
}

impl ProjectDirtyTracker {
    fn mark_clean(&mut self, fingerprint: String) {
        self.saved_fingerprint = Some(fingerprint);
        self.confirmation_open = false;
        self.pending_action = None;
        // Any successful save/load invalidates an earlier confirmed-exit
        // authorization. A Save inside the Exit dialog re-grants it afterwards
        // through confirm_exit for the newly saved fingerprint.
        self.allow_exit = false;
        self.allow_exit_for_fingerprint = None;
    }

    fn is_dirty(&self, current_fingerprint: &str) -> bool {
        self.saved_fingerprint
            .as_deref()
            .is_some_and(|saved| saved != current_fingerprint)
    }

    /// Returns true when the window-close request must be cancelled for the
    /// unsaved-changes confirmation. A deliberate post-confirm close passes.
    fn gate_close(&mut self, dirty: bool, current_fingerprint: &str) -> bool {
        if self.allow_exit {
            // One-shot: the next close request is the deliberate one emitted
            // by the Exit action. It only matches the exact project state the
            // user chose to discard; later edits require a fresh confirmation.
            let confirmed = self.allow_exit_for_fingerprint.as_deref() == Some(current_fingerprint);
            self.allow_exit = false;
            self.allow_exit_for_fingerprint = None;
            if confirmed {
                return false;
            }
        }
        if self.confirmation_open {
            // Keep the first captured action; another OS close/drop must not
            // overwrite it while the user is deciding.
            return true;
        }
        if dirty {
            self.confirmation_open = true;
            self.pending_action = Some(PendingProjectAction::Exit);
            true
        } else {
            false
        }
    }

    fn confirm_exit(&mut self, fingerprint: String) {
        self.confirmation_open = false;
        self.pending_action = None;
        self.allow_exit = true;
        self.allow_exit_for_fingerprint = Some(fingerprint);
    }

    fn cancel_exit(&mut self) {
        self.confirmation_open = false;
        self.pending_action = None;
        self.allow_exit = false;
        self.allow_exit_for_fingerprint = None;
    }

    /// Opens the shared confirmation before a destructive replacement.
    /// Returns true when the caller must defer the action until the user
    /// explicitly saves or discards, or false when it may run immediately.
    fn request_action(&mut self, dirty: bool, action: PendingProjectAction) -> bool {
        if self.confirmation_open {
            return true;
        }
        if dirty {
            self.confirmation_open = true;
            self.pending_action = Some(action);
            true
        } else {
            false
        }
    }

    fn take_confirmed_action(&mut self) -> Option<PendingProjectAction> {
        self.confirmation_open = false;
        self.pending_action.take()
    }
}

impl Default for AccessibilityPrefs {
    fn default() -> Self {
        Self {
            ui_scale: default_ui_scale(),
            high_contrast: false,
        }
    }
}

impl AccessibilityPrefs {
    fn sanitized(self) -> Self {
        Self {
            ui_scale: if self.ui_scale.is_finite() {
                self.ui_scale.clamp(0.75, 1.75)
            } else {
                1.0
            },
            high_contrast: self.high_contrast,
        }
    }
}
type CsvExportResult = Result<(String, usize), String>;
type SharedExportStatus = Arc<parking_lot::Mutex<VecDeque<CsvExportResult>>>;
type SharedLogExportStatus = Arc<parking_lot::Mutex<VecDeque<Result<String, String>>>>;
/// `(capture_seq, trigger_time_bits, max_points, reduced_points)`.
/// Both the session generation and the exact trigger instant are part of the key; the
/// cache is also cleared at every transport/pipeline boundary.
type TriggerDownsampleCache = Option<(u64, u64, usize, HashMap<VariableId, Vec<[f64; 2]>>)>;
type PendingLiveWrite = (VariableId, WatchVariable, ScalarValue, Option<(f64, f64)>);
type HardwareConnectResult = Result<Box<dyn TargetTransport>, String>;

/// Acquisition STOP state captured before an observational automatic reconnect
/// (ELF hot reload / Mock symbol-layout rebuild) tears down the I/O + pipeline
/// worker pair. Re-adopting a transport must carry this state into the fresh
/// workers instead of silently resuming acquisition and live writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct AcquisitionFreeze {
    paused: bool,
    scope_frozen: bool,
}

impl AcquisitionFreeze {
    /// Captures the user's STOP state. Manual view-freeze belongs to an active
    /// STOP; while running, a reconnect keeps the normal auto-follow view.
    fn capture(acquisition_paused: bool, scope_frozen_manual: bool) -> Self {
        Self {
            paused: acquisition_paused,
            scope_frozen: acquisition_paused && scope_frozen_manual,
        }
    }

    /// Restores the captured state onto the UI fields and the freshly spawned
    /// workers. App adoption spawns both workers with `initial_paused = paused`
    /// so there is no window before Pause acknowledgement; the explicit
    /// `Pause` / `SetPaused(true)` commands are kept as an idempotent guard for
    /// callers that used the legacy default (unpaused) spawn constructors.
    fn restore_to_fresh_workers(
        self,
        io: Option<&TransportWorkerHandle>,
        pipe: Option<&PipelineWorkerHandle>,
        scope_frozen_manual: &mut bool,
        acquisition_paused: &mut bool,
    ) {
        *acquisition_paused = self.paused;
        *scope_frozen_manual = self.scope_frozen;
        if self.paused {
            if let Some(io) = io {
                io.send_cmd(ControlCmd::Pause);
            }
            if let Some(pipe) = pipe {
                pipe.send_cmd(PipelineCmd::SetPaused(true));
            }
        }
    }
}

/// Submission order matters: `TriggerStepResponse{0}` is a baseline/precondition
/// command processed before the priority write mailbox, then the normal strict
/// write drives the target to 5A and creates the observable closed-loop transient.
fn enqueue_mock_five_amp_step(
    io: &TransportWorkerHandle,
    target_iq_id: VariableId,
    target_iq: &WatchVariable,
    allowed_range: Option<(f64, f64)>,
) {
    io.send_cmd(ControlCmd::TriggerStepResponse { target_iq: 0.0 });
    io.send_write(WriteCommand {
        var_id: target_iq_id,
        var: target_iq.clone(),
        value: ScalarValue::Float(5.0),
        allowed_range,
    });
}

/// Safety-notice ownership for one asynchronous hardware attach.
///
/// `previous` is the notice visible when the attach starts; `next` is the startup
/// notice derived from the new ELF (`Some` only when RTT is disabled for an unsafe
/// `_SEGGER_RTT` address). While the probe thread is in flight the previous notice
/// must stay visible so a reconnect cannot erase the reason the current session
/// runs without RTT before the replacement session is actually adopted. Only a
/// successfully adopted transport commits `next` (which clears the old notice for
/// an RTT-enabled session); attach/adoption errors and cancellation restore
/// `previous`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct HardwareNoticePlan {
    previous: Option<String>,
    next: Option<String>,
}

impl HardwareNoticePlan {
    fn new(previous: Option<String>, next: Option<String>) -> Self {
        Self { previous, next }
    }

    /// Notice shown while the background attach is still pending.
    fn pending_notice(&self) -> Option<String> {
        self.next.clone().or_else(|| self.previous.clone())
    }

    /// Notice committed once the transport has been adopted successfully.
    fn adopted_notice(&self) -> Option<String> {
        self.next.clone()
    }

    /// Notice restored when the attach fails, is cancelled, or cannot be adopted.
    fn aborted_notice(&self) -> Option<String> {
        self.previous.clone()
    }
}

/// A probe attach/RTT scan running off the UI thread. Cancellation is cooperative at
/// the boundary: the receiver marks the job cancelled and drops any transport the
/// blocking call eventually returns instead of adopting it into the workbench.
struct HardwareConnectJob {
    receiver: std::sync::mpsc::Receiver<HardwareConnectResult>,
    cancelled: bool,
    label: String,
    /// STOP state to carry into the new worker pair when this attach completes.
    preserve: AcquisitionFreeze,
    /// Actual `enable_rtt` argument the backend session was created with. Used
    /// to avoid reconnecting on every ELF reload when the session already runs
    /// without RTT (`enable_rtt=false`) and the new ELF is still unsafe.
    rtt_enabled: bool,
    /// RTT safety notice that must survive until this attach is actually adopted.
    notice: HardwareNoticePlan,
}

impl HardwareConnectJob {
    fn cancel(&mut self) {
        self.cancelled = true;
    }

    /// Applies the attach outcome to the live notice slot. `adopted` must only be
    /// true after both the probe attach succeeded and `adopt_transport` installed
    /// the fresh workers.
    fn settle_notice(&self, slot: &mut Option<String>, adopted: bool) {
        *slot = if adopted {
            self.notice.adopted_notice()
        } else {
            self.notice.aborted_notice()
        };
    }

    /// Refreshes the preserved STOP state from the current UI acquisition flags.
    /// STOP/RUN/SINGLE remain interactive while a background probe attach is in
    /// flight; adoption must reflect the user's latest intent, not the snapshot
    /// captured when the attach was launched.
    fn sync_preserve(
        &mut self,
        acquisition_paused: bool,
        scope_frozen_manual: bool,
    ) -> AcquisitionFreeze {
        self.preserve = AcquisitionFreeze::capture(acquisition_paused, scope_frozen_manual);
        self.preserve
    }
}

struct LogViewSnapshot {
    revision: u64,
    filter: String,
    previews: Vec<String>,
    matched: usize,
    total: usize,
    dropped: u64,
    search_truncated: bool,
}

type ElfParseResult = Result<(SymbolTable, PathBuf, PathBuf, Duration), String>;

struct PendingElfLoad {
    receiver: std::sync::mpsc::Receiver<ElfParseResult>,
    label: String,
    generation: u64,
}

type DiscoveryResult = (Vec<ProbeInfoSummary>, Result<Vec<String>, String>);

struct DiscoveryJob {
    receiver: std::sync::mpsc::Receiver<DiscoveryResult>,
}

/// Enumerates USB debug probes and serial ports on a short-lived worker. Both
/// Windows device enumeration and USB hotplug scans may block for seconds, so
/// neither application startup nor the toolbar refresh runs them on the UI thread.
fn spawn_device_discovery() -> Result<DiscoveryJob, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("swdscope-device-discovery".into())
        .spawn(move || {
            let probes = list_available_probes();
            let serial = try_list_serial_ports()
                .map(|ports| ports.into_iter().map(|port| port.port_name).collect())
                .map_err(|e| e.to_string());
            let _ = sender.send((probes, serial));
        })
        .map(|_| DiscoveryJob { receiver })
        .map_err(|e| format!("failed to start device discovery worker: {e}"))
}

type PreparedChannelEntry = (
    WatchVariable,
    Option<String>,
    bool,
    Option<(f64, f64)>,
    Option<f64>,
    [u8; 3],
    Option<String>,
);

/// A single active watched channel tracked in the UI & I/O workers.
#[derive(Debug, Clone)]
struct WatchedEntry {
    id: VariableId,
    var: WatchVariable,
    alias: Option<String>,
    /// Project-level unit override survives ELF hot reloads when the symbol is remapped.
    unit_override: Option<String>,
    visible: bool,
    /// True if an ELF hot-reload removed this symbol — excluded from polling & live writes for safety!
    stale: bool,
    color: [u8; 3],
    tune_min: f64,
    tune_max: f64,
    tune_step: Option<f64>,
    /// True only when bounds came from a project or were edited by the user. Guessed
    /// slider bounds are never sent as write restrictions nor persisted as limits.
    tune_range_explicit: bool,
    tune_draft: f64,
    /// Exact decimal editor for identity-scaled U64/I64 variables. f64 cannot
    /// represent every 64-bit integer, so these types never round-trip through
    /// `tune_draft` before being sent to the worker.
    tune_exact_text: String,
    tune_exact_dirty: bool,
    /// Inline validation error for the exact-integer editor. Kept until the user
    /// edits the text or a subsequent Apply succeeds.
    tune_exact_error: Option<String>,
    last_tune_sent_at: Option<Instant>,
    last_tune_sent_value: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeSelection {
    MockFocMotor,
    /// Stores canonical `VID:PID:SERIAL` selector string so USB refresh never shifts targets.
    HardwareProbe(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectRoute {
    AlreadySerialConnected,
    ReopenSerial,
    SelectedProbe,
}

/// RUN/SINGLE/Connect act on the loaded project's transport intent first. A
/// Serial project must never silently spawn the Mock FOC transport just because
/// `probe_selection` is the default Mock enum value.
fn connect_route(project_is_serial: bool, serial_active: bool) -> ConnectRoute {
    if project_is_serial {
        if serial_active {
            ConnectRoute::AlreadySerialConnected
        } else {
            ConnectRoute::ReopenSerial
        }
    } else {
        ConnectRoute::SelectedProbe
    }
}

fn next_repaint_delay(
    actively_streaming: bool,
    hardware_connect_pending: bool,
    idle_session_polling: bool,
) -> Option<Duration> {
    if hardware_connect_pending {
        // A background attach produces no continuous input events. Without an
        // explicit timer the UI would stay on "Connecting…" until the user moved
        // the mouse, so poll/cancel completion must drive repaints itself.
        Some(Duration::from_millis(50))
    } else if actively_streaming {
        Some(Duration::from_millis(16))
    } else if idle_session_polling {
        Some(Duration::from_millis(75))
    } else {
        None
    }
}

/// Plot navigation keys must not steal application shortcuts such as Ctrl+Plus,
/// Alt+Arrow, Cmd/Command+Home. Shift stays allowed because `+` commonly needs it.
fn plot_keyboard_nav_allowed(modifiers: &egui::Modifiers) -> bool {
    !modifiers.ctrl && !modifiers.alt && !modifiers.mac_cmd && !modifiers.command
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeViewMode {
    TimeDomain,
    XyLissajous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BottomTab {
    Logs,
    HexFrames,
    RtosTrace,
}

/// Startup options passed from CLI flags to the desktop GUI.
#[derive(Debug, Clone, Default)]
pub struct AppLaunchOptions {
    pub start_demo: bool,
    pub elf_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
}

/// Drops a saved pending binding when the user explicitly edits or cancels the
/// corresponding trigger/FFT/XY control.
fn clear_pending_on_user_change<T>(pending: &mut Option<T>, changed: bool) {
    if changed {
        *pending = None;
    }
}

/// Applies an actual user click on a selector's `<none>` entry: the explicit
/// cancel clears both the pending saved selector and any active binding, even
/// when the displayed value was already `None`. egui's `changed()` is false for
/// `None -> None`, so relying on it left the remembered pending selector to be
/// restored on the next reconnect/reload. A response that was not clicked
/// (automatic refresh/sync) must never clear the pending intent.
fn clear_pending_on_selector_none_click(
    clicked: bool,
    active: &mut Option<VariableId>,
    pending: &mut Option<String>,
) -> bool {
    if clicked {
        *active = None;
        *pending = None;
    }
    clicked
}

/// Renders the `<none>` entry shared by the FFT / XY X / XY Y selectors.
fn selector_none_option(
    ui: &mut Ui,
    active: &mut Option<VariableId>,
    pending: &mut Option<String>,
) -> egui::Response {
    let response = ui.selectable_value(active, None, "<none>");
    let clicked = response.clicked();
    clear_pending_on_selector_none_click(clicked, active, pending);
    response
}

/// Records an active `proto:<name>` selector as pending and reports whether the
/// caller must clear the old dynamic VariableId. Static selectors never replace
/// an existing pending dynamic intent.
fn remember_pending_selector(active_key: Option<String>, pending: &mut Option<String>) -> bool {
    if let Some(key) = active_key
        && key.starts_with("proto:")
    {
        *pending = Some(key);
        return true;
    }
    false
}

/// Restores a pending FFT/XY selector only when its channel name resolved in the
/// current pipeline. A pending selector is removed once consumed.
fn restore_pending_selector_binding(
    pending: &mut Option<String>,
    active: &mut Option<VariableId>,
    resolved: Option<VariableId>,
) -> bool {
    if pending.is_some()
        && let Some(id) = resolved
    {
        *pending = None;
        *active = Some(id);
        return true;
    }
    false
}

/// Restores a pending dynamic trigger once its path resolved. Returns whether
/// the caller should push the restored trigger config to the pipeline.
fn restore_pending_trigger_binding(
    pending: &mut Option<(String, bool)>,
    trigger_cfg: &mut TriggerConfig,
    resolved: Option<VariableId>,
) -> bool {
    if let Some((path, enabled)) = pending.clone()
        && resolved.is_some()
    {
        *pending = None;
        trigger_cfg.source_path = Some(path);
        trigger_cfg.enabled = enabled;
        return true;
    }
    false
}

/// Remembers an active *static* trigger source when an ELF reload failure marks
/// every watched symbol stale. Without this the stale-source cleanup in
/// `push_trigger_to_pipeline` permanently erased the chosen channel and its
/// enabled state. The intent is stored in the same pending tuple used for
/// dynamic protocol channels and project saves; it is restored only after the
/// path resolves in the new symbol table, so a still-missing symbol remains
/// disabled instead of arming an absent source.
fn remember_static_trigger_before_elf_error(
    trigger_cfg: &mut TriggerConfig,
    pending: &mut Option<(String, bool)>,
    static_watched_paths: &[String],
) -> bool {
    let Some(path) = trigger_cfg.source_path.clone() else {
        return false;
    };
    if !static_watched_paths.iter().any(|p| p == &path) {
        return false;
    }
    *pending = Some((path, trigger_cfg.enabled));
    trigger_cfg.source_path = None;
    trigger_cfg.enabled = false;
    true
}

/// Persisted FFT/XY selector: an un-overridden pending dynamic choice wins over
/// any temporary static placeholder currently displayed in the combo box.
fn selector_for_save(active_key: Option<String>, pending: &Option<String>) -> Option<String> {
    pending.clone().or(active_key)
}

/// Persisted trigger config: pending dynamic source (if the user has not edited
/// it since it was remembered) wins over the cleared/placeholder active config.
fn trigger_for_save(
    trigger_cfg: &TriggerConfig,
    pending: &Option<(String, bool)>,
) -> TriggerConfig {
    let mut cfg = trigger_cfg.clone();
    if let Some((path, enabled)) = pending {
        cfg.source_path = Some(path.clone());
        cfg.enabled = *enabled;
    }
    cfg
}

/// Desktop RTT startup decision derived from the loaded ELF and configured RTT intent.
/// A symbol present at an unsafe address is distinct from "no symbol": the former
/// disables RTT with an explicit safety notice and never turns into `None`/FullScan.
/// Worst-case legal size of a complete SEGGER RTT control block as read by
/// probe-rs (`Rtt::attach_region`). The common default of 3 down + 3 up channel
/// descriptors is 24 + 6 * 32 = 216 bytes on 64-bit targets, but probe-rs
/// counts each direction are independently bounded at 255, so a non-default or
/// malicious header can legally describe up to 24 + 510 * 32 = 16_344 bytes.
/// Validate that worst-case upper bound: checking only the default size (or the
/// 4-byte symbol start) could let the control-block read cross out of the
/// verified safe SRAM region on a crafted/non-default header.
/// Keep this value aligned with `MIN_RTT_CB_BYTES` in the MCP server.
const RTT_CB_SAFETY_BYTES: usize = 16_344;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopRttStartup {
    EnabledExact(u64),
    /// Desktop-only documented fallback when the ELF has no `_SEGGER_RTT` at all.
    EnabledAutoScan,
    DisabledByUser,
    DisabledUnsafe(u64),
}

impl DesktopRttStartup {
    fn from_elf(table: &SymbolTable, regions: &[MemoryRegion], requested_enabled: bool) -> Self {
        if !requested_enabled {
            return Self::DisabledByUser;
        }
        match table.symbol_address("_SEGGER_RTT") {
            Some(addr) if is_safe_sram_region(addr, RTT_CB_SAFETY_BYTES, regions) => {
                Self::EnabledExact(addr)
            }
            Some(addr) => Self::DisabledUnsafe(addr),
            None => Self::EnabledAutoScan,
        }
    }

    /// Arguments handed to `ProbeRsBackend::connect_with_rtt_addr`.
    fn probe_args(self) -> (bool, Option<u64>) {
        match self {
            Self::EnabledExact(addr) => (true, Some(addr)),
            Self::EnabledAutoScan => (true, None),
            Self::DisabledByUser | Self::DisabledUnsafe(_) => (false, None),
        }
    }

    fn notice(self) -> Option<String> {
        match self {
            Self::DisabledUnsafe(addr) => Some(format!(
                "RTT disabled: ELF declares _SEGGER_RTT at 0x{addr:08X}, outside verified safe SRAM; refusing an unsafe automatic RTT scan. Capture/tuning remain available without RTT."
            )),
            Self::DisabledByUser => Some("RTT is disabled by configuration.".into()),
            Self::EnabledExact(_) | Self::EnabledAutoScan => None,
        }
    }
}

/// Action for updating an already-created hardware backend after an ELF reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RttReloadAction {
    /// Send `ControlCmd::SetRttAddress(Some(addr))` or `(None)` when the ELF truly
    /// has no symbol (or RTT is explicitly disabled).
    SetAddress(Option<u64>),
    /// The live backend was created with RTT enabled and cannot disable it through
    /// `SetRttAddress`; reconnect with `enable_rtt=false` instead of clearing the
    /// exact address to `None` (which would trigger a full RAM scan).
    ReconnectWithoutRtt,
    /// The live backend was created with `enable_rtt=false` (e.g. an unsafe earlier
    /// ELF) and `SetRttAddress` is a no-op there. The new ELF now allows RTT, so
    /// reconnect with the new startup decision (`enable_rtt=true`, exact address or
    /// auto-scan). Reuse `AcquisitionFreeze` so an in-flight STOP survives the
    /// reattach.
    ReconnectWithRtt(Option<u64>),
    /// No live hardware I/O worker to update.
    None,
}

fn rtt_reload_action(
    decision: DesktopRttStartup,
    hardware_connected: bool,
    session_rtt_enabled: Option<bool>,
) -> RttReloadAction {
    match decision {
        DesktopRttStartup::EnabledExact(addr)
            if hardware_connected && session_rtt_enabled == Some(false) =>
        {
            RttReloadAction::ReconnectWithRtt(Some(addr))
        }
        DesktopRttStartup::EnabledAutoScan
            if hardware_connected && session_rtt_enabled == Some(false) =>
        {
            RttReloadAction::ReconnectWithRtt(None)
        }
        DesktopRttStartup::EnabledExact(addr) => RttReloadAction::SetAddress(Some(addr)),
        // Explicitly disabled configuration never enables RTT and must not reconnect
        // a session that was created with enable_rtt=false.
        DesktopRttStartup::EnabledAutoScan | DesktopRttStartup::DisabledByUser => {
            RttReloadAction::SetAddress(None)
        }
        // Only a session that was actually created with RTT enabled needs a
        // reconnect to drop RTT. A session already created with
        // `enable_rtt=false` (for example a previous unsafe ELF) stays
        // connected on every subsequent reload of an equally unsafe ELF.
        DesktopRttStartup::DisabledUnsafe(_)
            if hardware_connected && session_rtt_enabled == Some(true) =>
        {
            RttReloadAction::ReconnectWithoutRtt
        }
        DesktopRttStartup::DisabledUnsafe(_) => RttReloadAction::None,
    }
}

/// Main SwdScope Desktop Workbench Application (`eframe::App`).
pub struct SwdScopeApp {
    // Dockable layout tree (`Option` avoids per-frame dummy allocation during `tree.ui`)
    tile_tree: Option<egui_tiles::Tree<WorkbenchPane>>,

    // Active project / transport state
    symbol_table: Arc<SymbolTable>,
    project_memory_regions: Vec<MemoryRegion>,
    elf_path: Option<PathBuf>,
    /// Original (not canonicalized) ELF path used by the hot-reload watcher so
    /// build systems can atomically retarget a symlink to a new firmware version.
    elf_watch_path: Option<PathBuf>,
    elf_auto_reload: bool,
    elf_reloader: Option<ElfHotReloader>,
    elf_status_banner: String,
    pending_elf_load: Option<PendingElfLoad>,
    elf_load_generation: u64,
    pending_discovery: Option<DiscoveryJob>,

    available_probes: Vec<ProbeInfoSummary>,
    available_serial: Vec<String>,
    probe_selection: ProbeSelection,
    target_chip: String,
    swd_speed_khz: u32,
    enable_rtt: bool,
    /// Actual `enable_rtt` value the currently connected hardware backend was
    /// created with (`None` when disconnected / non-hardware transport). ELF
    /// reload uses this to decide whether dropping RTT really needs a reconnect.
    session_rtt_enabled: Option<bool>,
    poll_rate_hz: u32,
    max_coalesce_gap: u64,
    max_coalesce_chunk: usize,

    // Isolated worker threads (Thread 3: I/O, Thread 2: Pipeline, Optional UART reader)
    io_worker: Option<TransportWorkerHandle>,
    pipeline_worker: Option<PipelineWorkerHandle>,
    serial_worker: Option<SerialReaderWorker>,
    pending_hardware_connect: Option<HardwareConnectJob>,
    selected_serial_port: String,
    serial_baudrate: u32,
    perfetto_bridge: Option<PerfettoHttpBridge>,

    // Watched channels & symbol explorer UI state
    watched: Vec<WatchedEntry>,
    next_var_id: u32,
    symbol_filter: String,
    array_pages: HashMap<String, usize>,
    array_jump_inputs: HashMap<String, String>,

    // Oscilloscope & Trigger UI state
    scope_mode: ScopeViewMode,
    timebase_s: f64,
    scope_frozen_manual: bool,
    acquisition_paused: bool,
    plot_auto_follow: bool,
    plot_view_range: Option<(f64, f64)>,
    xy_x_var: Option<VariableId>,
    xy_y_var: Option<VariableId>,
    cursors_enabled: bool,
    cursor_a_offset_s: f64,
    cursor_b_offset_s: f64,
    cursor_a_trig_s: f64,
    cursor_b_trig_s: f64,
    trigger_cfg: TriggerConfig,
    /// Per-capture LTTB cache for trigger snapshots: (capture_seq, max_points, per-channel points).
    trigger_downsample_cache: parking_lot::Mutex<TriggerDownsampleCache>,

    // FFT UI state
    fft_source_var: Option<VariableId>,
    fft_window: WindowFunction,
    fft_db_scale: bool,
    fft_remove_dc: bool,

    // Bottom Terminal / Protocol / Trace UI state
    bottom_tab: BottomTab,
    log_filter: String,
    log_view_cache: Option<LogViewSnapshot>,
    teleplot_test_input: String,
    loaded_protocol: Option<ProtocolConfig>,
    protocol_status: String,
    protocol_path: Option<PathBuf>,
    project_name: String,
    transport_is_serial: bool,
    /// Persistent project transport intent. Closing or losing UART clears only the
    /// live connection marker (`transport_is_serial`) and never downgrades a Serial
    /// project to Mock on save.
    project_is_serial: bool,
    /// Trigger source intent waiting for its channel name to resolve: a dynamic
    /// protocol source loaded from a Serial project, or a static watched symbol
    /// remembered across an ELF reload failure. Bound once the channel is
    /// discovered / the symbol remaps instead of being discarded.
    pending_dynamic_trigger: Option<(String, bool)>,
    /// Saved dynamic FFT/XY selectors (`proto:<name>`) waiting for channel discovery.
    pending_fft_source: Option<String>,
    pending_xy_x_source: Option<String>,
    pending_xy_y_source: Option<String>,
    last_serial_dropped: u64,
    manual_inject_latest_s: f64,
    /// Persistent safety/status notice when an ELF `_SEGGER_RTT` address was
    /// rejected and RTT was disabled fail-closed for the hardware session.
    rtt_safety_notice: Option<String>,
    export_status: SharedExportStatus,
    log_export_status: SharedLogExportStatus,

    // General UI telemetry & FPS
    status_toast: Option<(String, Instant)>,
    notices: VecDeque<(String, Instant)>,
    ui_scale: f32,
    ui_scale_applied: f32,
    high_contrast: bool,
    high_contrast_applied: bool,
    last_frame_instant: Instant,
    smoothed_fps: f64,
    show_welcome_banner: bool,
    project_dirty: ProjectDirtyTracker,
    /// ClearBuffers generation the desktop is waiting for before resolving
    /// pending dynamic selectors against freshly discovered channel ids.
    pending_clear_generation: Option<(u64, u64)>,
}

impl SwdScopeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, opts: AppLaunchOptions) -> Self {
        apply_industrial_dark_theme(&cc.egui_ctx);
        let saved_accessibility = cc
            .storage
            .and_then(|storage| {
                eframe::get_value::<AccessibilityPrefs>(storage, ACCESSIBILITY_PREFS_KEY)
            })
            .unwrap_or_default()
            .sanitized();

        let (pending_discovery, serial_discovery_error) = match spawn_device_discovery() {
            Ok(job) => (Some(job), None),
            Err(e) => (None, Some(e)),
        };
        let available_probes = Vec::new();
        let available_serial: Vec<String> = Vec::new();
        let selected_serial_port = available_serial.first().cloned().unwrap_or_default();

        let mut app = Self {
            tile_tree: Some(create_default_tile_tree()),
            symbol_table: Arc::new(SymbolTable::default()),
            project_memory_regions: Vec::new(),
            elf_path: None,
            elf_watch_path: None,
            elf_auto_reload: true,
            elf_reloader: None,
            elf_status_banner: "No ELF loaded".into(),
            pending_elf_load: None,
            elf_load_generation: 0,
            pending_discovery,
            available_probes,
            available_serial,
            probe_selection: ProbeSelection::MockFocMotor,
            target_chip: "STM32G474RETx".into(),
            swd_speed_khz: 4000,
            enable_rtt: true,
            session_rtt_enabled: None,
            poll_rate_hz: 2000,
            max_coalesce_gap: 64,
            max_coalesce_chunk: 1024,
            io_worker: None,
            pipeline_worker: None,
            serial_worker: None,
            pending_hardware_connect: None,
            selected_serial_port,
            serial_baudrate: 115_200,
            perfetto_bridge: None,
            watched: Vec::new(),
            next_var_id: 1,
            symbol_filter: String::new(),
            array_pages: HashMap::new(),
            array_jump_inputs: HashMap::new(),
            scope_mode: ScopeViewMode::TimeDomain,
            timebase_s: 2.0,
            scope_frozen_manual: false,
            acquisition_paused: false,
            plot_auto_follow: true,
            plot_view_range: None,
            xy_x_var: None,
            xy_y_var: None,
            cursors_enabled: false,
            cursor_a_offset_s: -0.6,
            cursor_b_offset_s: -0.2,
            cursor_a_trig_s: 0.0,
            cursor_b_trig_s: 0.05,
            trigger_cfg: TriggerConfig::default(),
            trigger_downsample_cache: parking_lot::Mutex::new(None),
            fft_source_var: None,
            fft_window: WindowFunction::Hann,
            fft_db_scale: false,
            fft_remove_dc: true,
            bottom_tab: BottomTab::Logs,
            log_filter: String::new(),
            log_view_cache: None,
            teleplot_test_input: ">custom_sig:3.14".into(),
            loaded_protocol: None,
            protocol_status: "No protocol.yaml loaded".into(),
            protocol_path: None,
            project_name: "SwdScope Workbench".into(),
            transport_is_serial: false,
            project_is_serial: false,
            pending_dynamic_trigger: None,
            pending_fft_source: None,
            pending_xy_x_source: None,
            pending_xy_y_source: None,
            last_serial_dropped: 0,
            manual_inject_latest_s: 0.0,
            rtt_safety_notice: None,
            export_status: Arc::new(parking_lot::Mutex::new(VecDeque::new())),
            log_export_status: Arc::new(parking_lot::Mutex::new(VecDeque::new())),
            status_toast: None,
            notices: VecDeque::new(),
            ui_scale: saved_accessibility.ui_scale,
            ui_scale_applied: 1.0,
            high_contrast: saved_accessibility.high_contrast,
            high_contrast_applied: false,
            last_frame_instant: Instant::now(),
            smoothed_fps: 60.0,
            show_welcome_banner: true,
            project_dirty: ProjectDirtyTracker::default(),
            pending_clear_generation: None,
        };

        if let Some(cfg_path) = opts.config_path {
            app.load_project_config(&cfg_path);
        }
        if let Some(err) = serial_discovery_error {
            app.set_toast(format!("Serial port enumeration failed: {err}"));
        }
        if let Some(elf_path) = opts.elf_path {
            app.load_elf_path(elf_path);
        }
        if opts.start_demo {
            app.start_demo_foc_motor();
        }
        app.mark_project_clean();
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        let now = Instant::now();
        self.notices.push_back((msg.clone(), now));
        while self.notices.len() > 20 {
            self.notices.pop_front();
        }
        self.status_toast = Some((msg, now));
    }

    fn start_device_discovery(&mut self) {
        if self.pending_discovery.is_some() {
            self.set_toast("Device discovery is already in progress…");
            return;
        }
        match spawn_device_discovery() {
            Ok(job) => {
                self.pending_discovery = Some(job);
                self.set_toast("Refreshing USB probes and serial ports in background…");
            }
            Err(e) => self.set_toast(e),
        }
    }

    fn poll_device_discovery(&mut self) {
        let Some(job) = self.pending_discovery.as_ref() else {
            return;
        };
        let outcome = match job.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some((
                self.available_probes.clone(),
                Err("discovery worker stopped unexpectedly".into()),
            )),
        };
        let Some((probes, serial)) = outcome else {
            return;
        };
        self.pending_discovery = None;
        self.available_probes = probes;
        match serial {
            Ok(ports) => {
                self.available_serial = ports;
                if self.selected_serial_port.is_empty()
                    && let Some(first) = self.available_serial.first()
                {
                    self.selected_serial_port = first.clone();
                }
            }
            Err(e) => self.set_toast(format!("Serial port enumeration failed: {e}")),
        }
    }

    fn apply_accessibility_preferences(&mut self, ctx: &egui::Context) {
        let scale = self.ui_scale.clamp(0.75, 1.75);
        if (self.ui_scale_applied - scale).abs() > f32::EPSILON {
            ctx.set_zoom_factor(scale);
            self.ui_scale_applied = scale;
        }
        if self.high_contrast != self.high_contrast_applied {
            apply_industrial_dark_theme(ctx);
            if self.high_contrast {
                ctx.all_styles_mut(|style| {
                    style.visuals.weak_text_color = Some(Color32::from_rgb(226, 232, 240));
                    style.visuals.window_fill = Color32::from_rgb(8, 12, 18);
                    style.visuals.panel_fill = Color32::from_rgb(10, 14, 22);
                    style.visuals.extreme_bg_color = Color32::from_rgb(2, 6, 12);
                    style.visuals.widgets.noninteractive.bg_stroke.color =
                        Color32::from_rgb(148, 163, 184);
                    style.visuals.widgets.inactive.fg_stroke.color =
                        Color32::from_rgb(241, 245, 249);
                    style.visuals.widgets.hovered.fg_stroke.color = Color32::WHITE;
                });
            }
            self.high_contrast_applied = self.high_contrast;
        }
    }

    /// Returns the authoritative memory map for all access policy decisions.
    /// A non-empty project map replaces ELF-derived regions completely; ELF inference
    /// is only a fallback when no explicit project map was supplied.
    fn effective_memory_regions(&self) -> Vec<MemoryRegion> {
        if !self.project_memory_regions.is_empty() {
            return self.project_memory_regions.clone();
        }
        self.symbol_table.memory_regions.clone()
    }

    /// Ensures Thread 2 (`PipelineWorkerHandle`) is running so standalone UART / Teleplot /
    /// Binary Protocol modes work immediately even without an SWD or Mock probe connected.
    fn ensure_standalone_pipeline(&mut self) -> bool {
        if self.pipeline_worker.is_some() {
            return true;
        }
        let trig_src = self
            .trigger_cfg
            .source_path
            .as_deref()
            .and_then(|p| self.find_var_id_by_path(p));
        let pipe_result = if self.acquisition_paused {
            PipelineWorkerHandle::spawn_standalone_with_initial_paused(
                self.trigger_cfg.clone(),
                trig_src,
                true,
            )
        } else {
            PipelineWorkerHandle::spawn_standalone(self.trigger_cfg.clone(), trig_src)
        };
        match pipe_result {
            Ok(pipe) => {
                if let Some(proto) = &self.loaded_protocol {
                    pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(proto.clone())));
                }
                // The standalone pipeline is spawned already paused when STOP is active,
                // so it cannot ingest bytes before an asynchronous command is acknowledged.
                self.trigger_downsample_cache.lock().take();
                self.manual_inject_latest_s = 0.0;
                self.log_view_cache = None;
                self.pipeline_worker = Some(pipe);
                self.show_welcome_banner = false;
                true
            }
            Err(e) => {
                self.set_toast(format!("Failed to start pipeline: {e}"));
                false
            }
        }
    }

    /// Applies a loaded binary protocol. If UART is already open, reopens the port at the
    /// protocol's configured baud rate before switching the pipeline decoder, so the
    /// displayed baud rate always matches the active SerialReaderWorker.
    fn apply_loaded_protocol(
        &mut self,
        proto: ProtocolConfig,
        path: Option<PathBuf>,
        status: String,
    ) -> bool {
        // Loading/replacing a protocol clears dynamic decoder channels; never leave
        // trigger/FFT/XY pointing at removed dynamic VariableIds.
        self.remember_dynamic_bindings();
        self.reset_dynamic_only_bindings();
        let uart_was_open = self.serial_worker.is_some();
        self.protocol_status = status;
        self.protocol_path = path.map(|p| std::fs::canonicalize(&p).unwrap_or(p));
        self.loaded_protocol = Some(proto.clone());
        self.serial_baudrate = proto.transport.baudrate;
        self.manual_inject_latest_s = 0.0;
        self.restore_pending_trigger();
        let mut reopen_failed = false;
        if uart_was_open {
            let port = self.selected_serial_port.clone();
            let baud = self.serial_baudrate;
            self.disconnect();
            if !self.open_uart_port(&port, baud) {
                self.set_toast(format!(
                    "Protocol loaded, but reopening UART {port} at {baud} baud failed; select the port and Open UART."
                ));
                reopen_failed = true;
            }
        } else {
            if !self.ensure_standalone_pipeline() {
                reopen_failed = true;
            } else if let Some(pipe) = &self.pipeline_worker {
                pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(proto)));
                self.push_trigger_to_pipeline();
            }
        }
        !reopen_failed
    }

    /// One-click Zero-Hardware 5-Second Experience: Virtual FOC Motor & PID Simulator!
    fn start_demo_foc_motor(&mut self) {
        self.disconnect();
        self.cancel_pending_elf_load();
        self.show_welcome_banner = false;
        self.probe_selection = ProbeSelection::MockFocMotor;
        self.transport_is_serial = false;
        self.project_is_serial = false;
        self.pending_dynamic_trigger = None;
        self.poll_rate_hz = 2000;
        self.loaded_protocol = None;
        self.protocol_path = None;
        self.protocol_status = "No protocol.yaml loaded".into();
        self.trigger_cfg = TriggerConfig::default();
        self.trigger_cfg.enabled = false;
        self.reset_project_ui_state();
        self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
        self.project_memory_regions.clear();
        self.elf_path = None;
        self.elf_watch_path = None;
        self.elf_reloader = None;
        self.elf_status_banner = "Built-in Virtual FOC Motor Symbols".into();

        // Pre-populate iconic FOC motor waveforms + live-tunable PID gains + enum + bitfields
        self.watched.clear();
        type DemoChannelSpec<'a> = (&'a str, &'a str, bool, Option<(f64, f64)>);
        let demo_channels: &[DemoChannelSpec<'_>] = &[
            ("g_motor_ctrl.foc[0].i_q", "Iq (Torque A)", true, None),
            (
                "g_motor_ctrl.foc[0].target_iq",
                "Iq Target (A)",
                true,
                Some((0.0, 8.0)),
            ),
            ("g_motor_ctrl.foc[0].i_d", "Id (Flux A)", true, None),
            ("g_motor_ctrl.iq_pid.kp", "PID Kp", false, Some((0.05, 6.0))),
            (
                "g_motor_ctrl.iq_pid.ki",
                "PID Ki",
                false,
                Some((0.0, 100.0)),
            ),
            ("g_motor_ctrl.iq_pid.kd", "PID Kd", false, Some((0.0, 0.25))),
            ("g_motor_ctrl.state", "Motor State", false, None),
            (
                "g_motor_ctrl.flags.pwm_enabled",
                "PWM Enable (Bitfield)",
                false,
                Some((0.0, 1.0)),
            ),
            ("g_motor_ctrl.foc[1].i_q", "Axis1 Sine X", false, None),
            ("g_motor_ctrl.foc[1].i_d", "Axis1 Sine Y", false, None),
        ];

        for (path, alias, visible, range) in demo_channels {
            if let Some(var) = self.symbol_table.resolve_path(path) {
                self.add_watched_var(var, Some((*alias).to_string()), *visible, *range, None);
            }
        }

        // Default FFT on Iq, XY Lissajous on Axis1 sine/cosine, Trigger source on Iq
        self.fft_source_var = self.watched.first().map(|w| w.id);
        self.xy_x_var = self.find_var_id_by_path("g_motor_ctrl.foc[1].i_q");
        self.xy_y_var = self.find_var_id_by_path("g_motor_ctrl.foc[1].i_d");
        self.trigger_cfg.source_path = Some("g_motor_ctrl.foc[0].i_q".into());
        self.trigger_cfg.level = 3.5;

        let connected = self.connect_selected_transport();
        self.push_trigger_to_pipeline();
        if connected {
            self.set_toast(
                "Demo started: Virtual FOC Motor running @ 2 kHz! Drag PID sliders to tune step response.",
            );
        }
    }

    fn reset_view_bindings(&mut self) {
        self.fft_source_var = None;
        self.xy_x_var = None;
        self.xy_y_var = None;
        self.scope_frozen_manual = false;
        self.plot_auto_follow = true;
        self.plot_view_range = None;
        self.cursor_a_offset_s = -0.6;
        self.cursor_b_offset_s = -0.2;
        self.cursor_a_trig_s = 0.0;
        self.cursor_b_trig_s = 0.05;
    }

    fn reset_project_ui_state(&mut self) {
        self.scope_mode = ScopeViewMode::TimeDomain;
        self.bottom_tab = BottomTab::Logs;
        self.log_filter.clear();
        self.log_view_cache = None;
        self.symbol_filter.clear();
        self.cursors_enabled = false;
        self.clear_pending_dynamic_bindings();
        self.trigger_downsample_cache.lock().take();
        self.reset_view_bindings();
    }

    /// New project/probe/Demo sessions start without saved-selector carry-over.
    /// Normal disconnects remember dynamic selectors instead of calling this.
    fn clear_pending_dynamic_bindings(&mut self) {
        self.pending_dynamic_trigger = None;
        self.pending_fft_source = None;
        self.pending_xy_x_source = None;
        self.pending_xy_y_source = None;
    }

    /// Clears trigger/FFT/XY bindings that referred to protocol/UART dynamic channels
    /// when those channels are invalidated (protocol switch/unload, Clear).
    fn reset_dynamic_only_bindings(&mut self) {
        let watched_ids: Vec<VariableId> = self
            .watched
            .iter()
            .filter(|w| !w.stale)
            .map(|w| w.id)
            .collect();
        if self
            .fft_source_var
            .is_some_and(|id| !watched_ids.contains(&id))
        {
            self.fft_source_var = self.watched.iter().find(|w| !w.stale).map(|w| w.id);
        }
        if self.xy_x_var.is_some_and(|id| !watched_ids.contains(&id)) {
            self.xy_x_var = self
                .watched
                .iter()
                .find(|w| w.visible && !w.stale)
                .or_else(|| self.watched.iter().find(|w| !w.stale))
                .map(|w| w.id);
        }
        if self.xy_y_var.is_some_and(|id| !watched_ids.contains(&id)) {
            self.xy_y_var = self
                .watched
                .iter()
                .find(|w| !w.stale && Some(w.id) != self.xy_x_var && w.visible)
                .or_else(|| {
                    self.watched
                        .iter()
                        .find(|w| !w.stale && Some(w.id) != self.xy_x_var)
                })
                .map(|w| w.id);
        }
        if self.trigger_cfg.source_path.as_deref().is_some_and(|src| {
            !self
                .watched
                .iter()
                .any(|w| !w.stale && w.var.canonical_path == src)
        }) {
            self.trigger_cfg.source_path = None;
            self.trigger_cfg.enabled = false;
        }
        self.push_trigger_to_pipeline();
    }

    /// Before a decoder/session reset, turn active dynamic selectors into pending
    /// bindings so reopening a Serial project/port can restore them by channel name.
    fn remember_dynamic_bindings(&mut self) {
        if let Some(src) = self.trigger_cfg.source_path.as_deref()
            && !self
                .watched
                .iter()
                .any(|w| !w.stale && w.var.canonical_path == src)
        {
            self.pending_dynamic_trigger = Some((src.to_string(), self.trigger_cfg.enabled));
            // The old dynamic VariableId is about to disappear. Keep the saved
            // intent pending and clear the temporary active binding so the UI
            // cannot point at a stale ID (or a new pipeline's reused ID 10000).
            self.trigger_cfg.source_path = None;
            self.trigger_cfg.enabled = false;
        }
        if let Some(key) = self.binding_source_key(self.fft_source_var)
            && remember_pending_selector(Some(key), &mut self.pending_fft_source)
        {
            self.fft_source_var = None;
        }
        if let Some(key) = self.binding_source_key(self.xy_x_var)
            && remember_pending_selector(Some(key), &mut self.pending_xy_x_source)
        {
            self.xy_x_var = None;
        }
        if let Some(key) = self.binding_source_key(self.xy_y_var)
            && remember_pending_selector(Some(key), &mut self.pending_xy_y_source)
        {
            self.xy_y_var = None;
        }
    }

    fn restore_pending_trigger(&mut self) {
        if let Some((path, enabled)) = self.pending_dynamic_trigger.clone() {
            // Pending is only present while the user has not made a newer
            // selection or cancelled the trigger (those actions clear it).
            self.trigger_cfg.source_path = Some(path);
            self.trigger_cfg.enabled = enabled;
        }
    }

    fn connect_selected_transport(&mut self) -> bool {
        self.connect_selected_transport_with_freeze(AcquisitionFreeze::default())
    }

    /// Starts the selected transport. Manual Connect/RUN/SINGLE use the default
    /// Running state; automatic observational reconnects (ELF reload / Mock
    /// rebuild) pass the captured STOP state so `adopt_transport` re-applies it
    /// to the fresh I/O + pipeline worker pair.
    fn connect_selected_transport_with_freeze(&mut self, preserve: AcquisitionFreeze) -> bool {
        match connect_route(self.project_is_serial, self.serial_worker.is_some()) {
            ConnectRoute::AlreadySerialConnected => return true,
            ConnectRoute::ReopenSerial => {
                if self.selected_serial_port.trim().is_empty() {
                    self.transport_is_serial = false;
                    self.set_toast(
                        "串口工程未配置端口；请填写 Serial Port 后打开 UART（不会回退到 Mock 探针）。",
                    );
                    return false;
                }
                let port = self.selected_serial_port.clone();
                let baud = self.serial_baudrate;
                return self.open_uart_port(&port, baud);
            }
            ConnectRoute::SelectedProbe => {}
        }
        if matches!(self.probe_selection, ProbeSelection::HardwareProbe(_))
            && self.pending_hardware_connect.is_some()
        {
            self.set_toast(
                "A previous probe connection attempt is still finishing; wait for it to complete or be cancelled.",
            );
            return false;
        }
        self.disconnect();
        if matches!(self.probe_selection, ProbeSelection::HardwareProbe(_))
            && (self.elf_path.is_none() || self.symbol_table.roots.is_empty())
        {
            self.set_toast(
                "硬件模式需要先加载与目标固件匹配的 .elf 文件；已禁止用空/旧符号表连接真实 MCU。",
            );
            return false;
        }
        match &self.probe_selection {
            ProbeSelection::MockFocMotor => {
                // Mock is synchronous: a successful adoption clears any notice
                // immediately, but a spawn failure still restores the old one.
                let previous_notice = self.rtt_safety_notice.take();
                if self.symbol_table.roots.is_empty() {
                    self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
                    self.elf_status_banner = "Built-in Virtual FOC Motor Symbols".into();
                }
                let transport = Box::new(MockFocMotorTarget::from_symbol_table(&self.symbol_table));
                let adopted = self.adopt_transport(transport, preserve, None, None);
                self.rtt_safety_notice = if adopted { None } else { previous_notice };
                adopted
            }
            ProbeSelection::HardwareProbe(selector) => {
                let regions = self.effective_memory_regions();
                let rtt_decision =
                    DesktopRttStartup::from_elf(&self.symbol_table, &regions, self.enable_rtt);
                let (enable_rtt, rtt_addr) = rtt_decision.probe_args();
                let next_notice = if matches!(rtt_decision, DesktopRttStartup::DisabledUnsafe(_)) {
                    rtt_decision.notice()
                } else {
                    None
                };
                // Capture the old notice rather than clearing it before the attach
                // finishes. `ReconnectWithRtt` must keep the old unsafe-RTT notice
                // visible while the replacement session is still pending.
                let notice = HardwareNoticePlan::new(self.rtt_safety_notice.clone(), next_notice);
                self.rtt_safety_notice = notice.pending_notice();
                let selector = selector.clone();
                let chip = self.target_chip.clone();
                let speed_khz = self.swd_speed_khz;
                let label = format!(
                    "{} ({chip})",
                    if selector.is_empty() {
                        "auto probe"
                    } else {
                        selector.as_str()
                    }
                );
                let (sender, receiver) = std::sync::mpsc::channel();
                let thread_name = "swdscope-probe-connect".to_string();
                match std::thread::Builder::new()
                    .name(thread_name)
                    .spawn(move || {
                        let result = ProbeRsBackend::connect_with_rtt_addr(
                            Some(selector.as_str()),
                            &chip,
                            speed_khz,
                            enable_rtt,
                            rtt_addr,
                        )
                        .map(|backend| Box::new(backend) as Box<dyn TargetTransport>)
                        .map_err(|e| e.to_string());
                        // If the UI cancelled/dropped the receiver, SendError drops
                        // `result` here, immediately closing the probe handle.
                        let _ = sender.send(result);
                    }) {
                    Ok(_) => {
                        self.pending_hardware_connect = Some(HardwareConnectJob {
                            receiver,
                            cancelled: false,
                            label: label.clone(),
                            preserve,
                            rtt_enabled: enable_rtt,
                            notice,
                        });
                        // Keep the STOP indicator visible while the background
                        // attach is in flight; poll_hardware_connect carries the
                        // same state into adopt_transport.
                        self.acquisition_paused = preserve.paused;
                        self.scope_frozen_manual = preserve.scope_frozen;
                        self.set_toast(format!("Connecting to {label} in the background…"));
                        true
                    }
                    Err(e) => {
                        // The thread never started, so the replacement session is
                        // not pending: restore exactly the notice that was showing.
                        self.rtt_safety_notice = notice.aborted_notice();
                        self.set_toast(format!("Failed to start probe connect thread: {e}"));
                        false
                    }
                }
            }
        }
    }

    /// Starts the I/O and pipeline workers for an already-attached transport.
    fn adopt_transport(
        &mut self,
        transport: Box<dyn TargetTransport>,
        preserve: AcquisitionFreeze,
        session_rtt_enabled: Option<bool>,
        session_notice: Option<&str>,
    ) -> bool {
        // A new pipeline starts with a fresh dynamic-channel namespace (`10000+`).
        // Invalidate old active dynamic bindings through the same remember/reset
        // path as serial reconnect so ID 10000 from the new pipeline can never be
        // displayed under the previous session's channel selection.
        self.remember_dynamic_bindings();
        self.reset_dynamic_only_bindings();
        let active_vars = self.build_active_vars();
        let io_cfg = TransportWorkerConfig {
            poll_rate_hz: self.poll_rate_hz,
            max_coalesce_gap: self.max_coalesce_gap,
            max_coalesce_chunk: self.max_coalesce_chunk,
            memory_regions: self.effective_memory_regions(),
            batch_channel_capacity: 4096,
        };
        // Spawn both fresh workers with the preserved initial STOP state. The transport
        // write gate and pipeline paused flag are therefore closed before either thread
        // polls or drains a single batch; RUN remains the default for manual connects.
        match TransportWorkerHandle::spawn_with_initial_paused(
            transport,
            active_vars,
            io_cfg,
            preserve.paused,
        ) {
            Ok(io_handle) => {
                let trig_src = self
                    .trigger_cfg
                    .source_path
                    .as_deref()
                    .and_then(|p| self.find_var_id_by_path(p));
                match PipelineWorkerHandle::spawn_with_initial_paused(
                    io_handle.batch_receiver().clone(),
                    io_handle.aux_receiver().clone(),
                    self.trigger_cfg.clone(),
                    trig_src,
                    preserve.paused,
                ) {
                    Ok(pipe_handle) => {
                        self.trigger_downsample_cache.lock().take();
                        self.log_view_cache = None;
                        self.io_worker = Some(io_handle);
                        self.pipeline_worker = Some(pipe_handle);
                        self.session_rtt_enabled = session_rtt_enabled;
                        self.transport_is_serial = false;
                        // A fresh worker pair starts Running for user-initiated
                        // connects, but an observational reconnect must retain
                        // STOP: restore the UI freeze and explicitly pause both
                        // new workers before anything is armed or polled.
                        preserve.restore_to_fresh_workers(
                            self.io_worker.as_ref(),
                            self.pipeline_worker.as_ref(),
                            &mut self.scope_frozen_manual,
                            &mut self.acquisition_paused,
                        );
                        self.restore_pending_trigger();
                        self.push_trigger_to_pipeline();
                        self.show_welcome_banner = false;
                        if let Some(notice) = session_notice {
                            self.set_toast(format!("Connected to target. {notice}"));
                        } else {
                            self.set_toast("Connected to target.");
                        }
                        true
                    }
                    Err(e) => {
                        self.set_toast(format!("Pipeline spawn error: {e}"));
                        false
                    }
                }
            }
            Err(e) => {
                self.set_toast(format!("I/O worker spawn error: {e}"));
                false
            }
        }
    }

    /// Keeps the pending hardware attach's preserved STOP snapshot in sync with
    /// STOP/RUN/SINGLE actions taken while the attach runs in the background.
    fn sync_inflight_connect_preserve(&mut self) {
        if let Some(job) = self.pending_hardware_connect.as_mut() {
            job.sync_preserve(self.acquisition_paused, self.scope_frozen_manual);
        }
    }

    /// Non-blocking poll for a background probe attach/RTT scan result.
    fn poll_hardware_connect(&mut self) {
        let Some(job) = self.pending_hardware_connect.as_ref() else {
            return;
        };
        let outcome = match job.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("probe connect worker stopped unexpectedly".into()))
            }
        };
        let Some(result) = outcome else {
            return;
        };
        let Some(mut job) = self.pending_hardware_connect.take() else {
            return;
        };
        if job.cancelled {
            drop(result);
            job.settle_notice(&mut self.rtt_safety_notice, false);
            if self.io_worker.is_none() && self.serial_worker.is_none() {
                self.set_toast(format!(
                    "Connection attempt to {} was cancelled.",
                    job.label
                ));
            }
            return;
        }
        match result {
            Ok(transport) => {
                // Capture the latest UI intent at adoption time: STOP/RUN clicks during
                // the background attach update acquisition_paused/scope_frozen_manual
                // and the synced job snapshot, so a stale launch-time snapshot can
                // never override the user's most recent choice.
                let preserve = job.sync_preserve(self.acquisition_paused, self.scope_frozen_manual);
                let adopted_notice = job.notice.adopted_notice();
                let adopted = self.adopt_transport(
                    transport,
                    preserve,
                    Some(job.rtt_enabled),
                    adopted_notice.as_deref(),
                );
                // Clear the previous unsafe-RTT notice only after both the probe
                // attach and worker adoption succeeded; restore it otherwise.
                job.settle_notice(&mut self.rtt_safety_notice, adopted);
            }
            Err(e) => {
                job.settle_notice(&mut self.rtt_safety_notice, false);
                self.set_toast(format!("Connect failed: {e}"));
            }
        }
    }

    /// Any ELF load/reload invalidates the RTT address and symbol assumptions the
    /// background attach captured. Detach its result rather than adopting it later.
    fn cancel_inflight_hardware_connect(&mut self) {
        // Detach immediately: keeping a cancelled receiver blocked new probes,
        // throttled Demo to 20 FPS, and let its late notice leak into another session.
        if let Some(mut job) = self.pending_hardware_connect.take() {
            job.cancel();
            job.settle_notice(&mut self.rtt_safety_notice, false);
            drop(job);
        }
    }

    fn disconnect(&mut self) {
        // Explicit disconnect always closes UART and the I/O/pipeline pair. The old
        // "keep pipeline if UART exists" behavior leaked old ports/decoders across
        // hardware/project switches and made UART reopen fail.
        // Preserve dynamic FFT/XY/trigger selections by name before the pipeline
        // (and its VariableIds) is torn down.
        self.remember_dynamic_bindings();
        // Both SerialReaderWorker and TransportWorkerHandle bound their UI-side
        // detach grace in Drop; a wedged OS/USB call is detached with its exclusive
        // lease retained by the blocked thread, so teardown cannot hang forever.
        self.serial_worker = None;
        self.cancel_inflight_hardware_connect();
        // A new worker pair always starts with empty buffers and fresh capture sequence
        // numbers; never let a frozen trigger snapshot reuse the previous session's LTTB.
        self.trigger_downsample_cache.lock().take();
        if let Some(io) = self.io_worker.take() {
            io.send_cmd(ControlCmd::Shutdown);
        }
        self.pipeline_worker = None;
        self.transport_is_serial = false;
        self.acquisition_paused = false;
        self.session_rtt_enabled = None;
    }

    /// Selecting a different probe is a project/symbol-table boundary. Clear all old
    /// variables, bindings and project regions so a real MCU can never inherit the
    /// Demo/mock symbol layout (or a previous firmware layout) silently.
    fn on_probe_selection_changed(&mut self) {
        self.disconnect();
        self.rtt_safety_notice = None;
        self.cancel_pending_elf_load();
        self.project_is_serial = false;
        self.loaded_protocol = None;
        self.protocol_path = None;
        self.protocol_status = "No protocol.yaml loaded".into();
        self.elf_reloader = None;
        self.elf_path = None;
        self.elf_watch_path = None;
        self.project_memory_regions.clear();
        self.watched.clear();
        self.next_var_id = 1;
        self.array_pages.clear();
        self.array_jump_inputs.clear();
        self.fft_source_var = None;
        self.xy_x_var = None;
        self.xy_y_var = None;
        self.trigger_cfg.source_path = None;
        self.trigger_cfg.enabled = false;
        self.trigger_cfg = TriggerConfig::default();
        self.reset_project_ui_state();
        match &self.probe_selection {
            ProbeSelection::MockFocMotor => {
                self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
                self.elf_status_banner =
                    "Built-in Virtual FOC Motor Symbols (not watching yet)".into();
                self.set_toast(
                    "已切换到 Mock 探针。点击 Try Demo 可载入示例通道，或在 Symbols 中自行勾选。",
                );
            }
            ProbeSelection::HardwareProbe(_) => {
                self.symbol_table = Arc::new(SymbolTable::default());
                self.elf_status_banner =
                    "Hardware probe selected — load the matching firmware .elf before Connect"
                        .into();
                self.set_toast(
                    "已清空 Mock/旧符号表。请加载与真实固件匹配的 .elf 后再点击 Connect。",
                );
            }
        }
    }

    fn open_uart_port(&mut self, port: &str, baudrate: u32) -> bool {
        if self.io_worker.is_some() {
            self.disconnect();
        }
        // A loaded binary protocol owns both the decoder wire speed and the physical
        // port speed. Using a different toolbar value would garble frames or stretch
        // synthetic timestamps by the baud ratio.
        let baudrate = self
            .loaded_protocol
            .as_ref()
            .map(|p| p.transport.baudrate)
            .unwrap_or(baudrate);
        match SerialReaderWorker::open(port, baudrate) {
            Ok(worker) => {
                self.serial_worker = Some(worker);
                self.acquisition_paused = false;
                self.scope_frozen_manual = false;
                self.plot_auto_follow = true;
                self.plot_view_range = None;
                self.selected_serial_port = port.to_string();
                self.serial_baudrate = baudrate;
                self.transport_is_serial = true;
                self.project_is_serial = true;
                self.last_serial_dropped = 0;
                self.rtt_safety_notice = None;
                self.ensure_standalone_pipeline();
                if self.pipeline_worker.is_none() {
                    self.serial_worker = None;
                    self.transport_is_serial = false;
                    self.set_toast(
                        "UART opened but the processing pipeline failed to start; port closed.",
                    );
                    return false;
                }
                // Re-opening a port replaces the standalone pipeline's dynamic channel
                // namespace (SetBinaryProtocol clears it and assigns new IDs). Drop any
                // FFT/XY/trigger binding to those old IDs before the namespace is replaced.
                self.remember_dynamic_bindings();
                self.reset_dynamic_only_bindings();
                self.restore_pending_trigger();
                if let Some(pipe) = &self.pipeline_worker {
                    pipe.send_cmd(PipelineCmd::SetBinaryProtocol(self.loaded_protocol.clone()));
                    pipe.send_cmd(PipelineCmd::SetPaused(false));
                }
                self.push_trigger_to_pipeline();
                self.set_toast(format!("Opened UART {port} @ {baudrate} baud"));
                true
            }
            Err(e) => {
                // Opening failed, but the Serial project's saved transport intent
                // remains serial so Save As never downgrades it to Mock.
                self.transport_is_serial = false;
                self.set_toast(format!("UART open error: {e}"));
                false
            }
        }
    }

    fn cancel_pending_elf_load(&mut self) {
        self.elf_load_generation = self.elf_load_generation.wrapping_add(1);
        self.pending_elf_load = None;
    }

    /// Parses an ELF entirely on a worker thread for interactive GUI loads. The
    /// currently loaded table remains usable until the new one parses successfully.
    fn start_parse_elf_async(&mut self, path: PathBuf) {
        let watch_path = if path.is_absolute() {
            path.clone()
        } else {
            std::env::current_dir().unwrap_or_default().join(&path)
        };
        let canonical = std::fs::canonicalize(&watch_path).unwrap_or(watch_path.clone());
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        self.elf_load_generation = self.elf_load_generation.wrapping_add(1);
        let generation = self.elf_load_generation;
        let (sender, receiver) = std::sync::mpsc::channel();
        let spawn_result = std::thread::Builder::new()
            .name("swdscope-elf-parse".into())
            .spawn(move || {
                let start = Instant::now();
                let result = parse_elf_file(&canonical)
                    .map(|table| (table, canonical, watch_path, start.elapsed()))
                    .map_err(|e| e.to_string());
                let _ = sender.send(result);
            });
        match spawn_result {
            Ok(_) => {
                self.pending_elf_load = Some(PendingElfLoad {
                    receiver,
                    label: label.clone(),
                    generation,
                });
                self.set_toast(format!(
                    "Parsing ELF {label} in background; current symbols remain active until it succeeds…"
                ));
            }
            Err(e) => self.set_toast(format!("Failed to start ELF parser thread: {e}")),
        }
    }

    fn poll_pending_elf_load(&mut self) {
        let Some(job) = self.pending_elf_load.as_ref() else {
            return;
        };
        let outcome = match job.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("ELF parser worker stopped unexpectedly".into()))
            }
        };
        let Some(result) = outcome else {
            return;
        };
        let Some(job) = self.pending_elf_load.take() else {
            return;
        };
        if job.generation != self.elf_load_generation {
            return;
        }
        match result {
            Ok((table, path, watch_path, elapsed)) => {
                self.apply_loaded_elf_table(table, path, watch_path, elapsed);
            }
            Err(e) => self.set_toast(format!("ELF parse error ({}): {e}", job.label)),
        }
    }

    /// Commits an already parsed table, replacing watcher and watched bindings.
    fn apply_loaded_elf_table(
        &mut self,
        table: SymbolTable,
        path: PathBuf,
        watch_path: PathBuf,
        elapsed: Duration,
    ) -> bool {
        self.cancel_pending_elf_load();
        // Only replace the previous watcher after the new ELF parsed successfully;
        // a failed load must leave the old working watcher/symbols intact.
        let mut watcher_error = None;
        let new_reloader = if self.elf_auto_reload {
            match ElfHotReloader::watch(watch_path.clone(), Duration::from_millis(250)) {
                Ok(r) => Some(r),
                Err(e) => {
                    watcher_error = Some(e.to_string());
                    self.elf_auto_reload = false;
                    None
                }
            }
        } else {
            None
        };
        let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
        let count = table.flat_scalars.len();
        // The in-flight attach captured RTT/address assumptions from the
        // previous ELF; drop its result and require a fresh Connect.
        self.cancel_inflight_hardware_connect();
        self.symbol_table = Arc::new(table);
        self.elf_path = Some(path.clone());
        self.elf_watch_path = Some(watch_path);
        self.elf_reloader = new_reloader;
        self.remap_watched_after_elf_update();
        self.elf_status_banner = format!(
            "{} ({count} symbols, {elapsed_ms:.1}ms)",
            path.file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        );
        let msg = match watcher_error {
            Some(e) => format!(
                "Loaded ELF ({count} symbols in {elapsed_ms:.1}ms), but hot-reload watcher failed: {e}"
            ),
            None => format!("Loaded ELF ({count} symbols in {elapsed_ms:.1}ms)"),
        };
        self.set_toast(msg);
        true
    }

    fn load_elf_path(&mut self, path: PathBuf) -> bool {
        self.cancel_pending_elf_load();
        let start = Instant::now();
        let watch_path = if path.is_absolute() {
            path.clone()
        } else {
            std::env::current_dir().unwrap_or_default().join(&path)
        };
        let path = std::fs::canonicalize(&watch_path).unwrap_or(watch_path.clone());
        match parse_elf_file(&path) {
            Ok(table) => self.apply_loaded_elf_table(table, path, watch_path, start.elapsed()),
            Err(e) => {
                self.set_toast(format!("ELF parse error: {e}"));
                false
            }
        }
    }

    fn poll_serial_worker(&mut self) {
        const MAX_UART_CHUNKS_PER_FRAME: usize = 64;
        const MAX_UART_BYTES_PER_FRAME: usize = 256 * 1024;
        const PIPELINE_BACKLOG_LIMIT: usize = 256;
        let mut chunks = Vec::new();
        let mut disconnected = false;
        let mut dropped = 0u64;
        let mut read_error: Option<String> = None;
        if let Some(serial) = &self.serial_worker {
            // Backpressure: when the decoder is behind, leave bytes in the serial
            // reader's bounded queue (where overflow is counted per byte) instead of
            // moving the entire queue into the pipeline's command channel each frame.
            let pipeline_backlogged = !self.acquisition_paused
                && self
                    .pipeline_worker
                    .as_ref()
                    .is_some_and(|pipe| pipe.pending_len() >= PIPELINE_BACKLOG_LIMIT);
            // While STOP is active leave bytes in the bounded serial reader
            // queue. Draining the entire queue into a temporary Vec only to
            // discard it bypassed the per-frame budget and could freeze the UI.
            if !self.acquisition_paused && !pipeline_backlogged {
                let mut frame_bytes = 0usize;
                loop {
                    match serial.receiver().try_recv() {
                        Ok(bytes) => {
                            frame_bytes = frame_bytes.saturating_add(bytes.len());
                            chunks.push(bytes);
                            if !self.acquisition_paused
                                && (chunks.len() >= MAX_UART_CHUNKS_PER_FRAME
                                    || frame_bytes >= MAX_UART_BYTES_PER_FRAME)
                            {
                                break;
                            }
                        }
                        Err(crossbeam_channel::TryRecvError::Empty) => break,
                        Err(crossbeam_channel::TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }
            dropped = serial.dropped_bytes();
            if !serial.is_running() {
                disconnected = true;
                read_error = serial.last_error();
            }
        }
        if dropped > self.last_serial_dropped {
            let delta = dropped - self.last_serial_dropped;
            self.last_serial_dropped = dropped;
            self.set_toast(format!(
                "UART 输入拥塞：已丢弃 {delta} 字节（检查波特率或降低输出速率）"
            ));
        }
        if !self.acquisition_paused
            && !chunks.is_empty()
            && let Some(pipe) = &self.pipeline_worker
        {
            // Coalesce the chunks pumped in this frame into one decoder feed. The
            // pipeline can then distribute host-only timestamps across the whole
            // arrival window instead of falling back to 1µs steps for later chunks.
            let mut combined = Vec::new();
            for bytes in chunks {
                combined.extend_from_slice(&bytes);
            }
            if !combined.is_empty() {
                if self.loaded_protocol.is_some() {
                    pipe.send_cmd(PipelineCmd::InjectBinaryBytes(combined));
                } else {
                    pipe.send_cmd(PipelineCmd::InjectTextBytes {
                        source: format!("UART {}", self.selected_serial_port),
                        bytes: combined,
                    });
                }
            }
        }
        if disconnected {
            // A USB/UART read failure tears down the standalone pipeline below;
            // preserve dynamic FFT/XY/trigger prompts by channel name so reopening
            // the port restores them when those channels are rediscovered.
            self.remember_dynamic_bindings();
            self.serial_worker = None;
            if self.io_worker.is_none() && self.pipeline_worker.is_some() {
                self.pipeline_worker = None;
            }
            // Active connection is gone, but the project remains a Serial project so
            // Save As preserves port/baud/protocol_yaml for the next reconnect.
            self.transport_is_serial = false;
            self.reset_dynamic_only_bindings();
            self.set_toast(match read_error {
                Some(err) => {
                    format!("UART 已断开或读取失败：{err}；请检查端口后点击 Open UART 重新连接。")
                }
                None => "UART 已断开或读取失败；请点击 Open UART 重新连接。".into(),
            });
        }
    }

    fn poll_elf_hot_reload(&mut self) {
        let events: Vec<ElfReloadEvent> = self
            .elf_reloader
            .as_ref()
            .map(|reloader| std::iter::from_fn(|| reloader.try_recv()).collect())
            .unwrap_or_default();
        // Process every notification in order. A valid Reloaded followed by an Error
        // for a subsequent broken rebuild must still apply the valid table and then
        // surface the error, rather than dropping one of the events.
        for ev in events {
            match ev {
                ElfReloadEvent::Reloaded { table, elapsed_ms } => {
                    let unchanged = symbol_table_fingerprint(&self.symbol_table)
                        == symbol_table_fingerprint(&table);
                    let needs_recovery = self.watched.iter().any(|w| w.stale)
                        || self.elf_status_banner.starts_with("ELF hot-reload failed");
                    if unchanged && !needs_recovery {
                        continue;
                    }
                    // An accepted reload invalidates any in-flight hardware attach
                    // that captured the old RTT address; duplicate unchanged
                    // notifications above must not abort a normal Connect.
                    self.cancel_inflight_hardware_connect();
                    self.symbol_table = table;
                    let summary = self.remap_watched_after_elf_update();
                    self.elf_status_banner = format!("{summary} ({elapsed_ms:.1}ms)");
                    self.set_toast(summary);
                }
                ElfReloadEvent::Error(err) => {
                    // A failure or watched-file removal also makes the in-flight
                    // attach's old RTT/symbol assumptions untrustworthy.
                    self.cancel_inflight_hardware_connect();
                    // A parse failure or watched-file removal means the running table
                    // may describe firmware that is no longer on disk. Mark every
                    // watched symbol stale BEFORE notifying the worker so polling and
                    // queued writes cannot continue against a stale layout. A later
                    // successful Reloaded (even with identical content) clears stale.
                    let static_watched_paths: Vec<String> = self
                        .watched
                        .iter()
                        .filter(|w| !w.stale)
                        .map(|w| w.var.canonical_path.clone())
                        .collect();
                    remember_static_trigger_before_elf_error(
                        &mut self.trigger_cfg,
                        &mut self.pending_dynamic_trigger,
                        &static_watched_paths,
                    );
                    let fft_key = self.binding_source_key(self.fft_source_var);
                    let xy_x_key = self.binding_source_key(self.xy_x_var);
                    let xy_y_key = self.binding_source_key(self.xy_y_var);
                    let fft_was_static = self
                        .fft_source_var
                        .is_some_and(|id| self.watched.iter().any(|w| w.id == id));
                    let xy_x_was_static = self
                        .xy_x_var
                        .is_some_and(|id| self.watched.iter().any(|w| w.id == id));
                    let xy_y_was_static = self
                        .xy_y_var
                        .is_some_and(|id| self.watched.iter().any(|w| w.id == id));
                    let disabled = self.watched.iter().filter(|w| !w.stale).count();
                    for entry in &mut self.watched {
                        entry.stale = true;
                    }
                    // Only a selected *static* watched symbol lost its address. Keep
                    // dynamic protocol/UART IDs live and remember the static selection
                    // by name so a successful reload re-attaches it instead of
                    // permanently dropping it to None/first static channel.
                    if fft_was_static {
                        if let Some(key) = fft_key {
                            self.pending_fft_source = Some(key);
                        }
                        self.fft_source_var = None;
                    }
                    if xy_x_was_static {
                        if let Some(key) = xy_x_key {
                            self.pending_xy_x_source = Some(key);
                        }
                        self.xy_x_var = None;
                    }
                    if xy_y_was_static {
                        if let Some(key) = xy_y_key {
                            self.pending_xy_y_source = Some(key);
                        }
                        self.xy_y_var = None;
                    }
                    self.trigger_downsample_cache.lock().take();
                    self.push_watched_to_io();
                    self.push_trigger_to_pipeline();
                    self.elf_status_banner = format!(
                        "ELF hot-reload failed — {disabled} watched variable(s) disabled until a valid ELF reloads"
                    );
                    self.set_toast(format!(
                        "ELF hot-reload failed: {err}. Polling and live writes are suspended for watched symbols until the ELF reloads successfully."
                    ));
                }
            }
        }
    }

    fn remap_watched_after_elf_update(&mut self) -> String {
        self.array_pages.clear();
        self.array_jump_inputs.clear();
        let paths: Vec<String> = self
            .watched
            .iter()
            .map(|w| w.var.canonical_path.clone())
            .collect();
        let report = self.symbol_table.remap_paths(&paths);
        for entry in &mut self.watched {
            if let Some(mut updated) = self.symbol_table.resolve_path(&entry.var.canonical_path) {
                if entry.unit_override.is_some() {
                    updated.unit = entry.unit_override.clone();
                }
                let type_changed = entry.var.value_type != updated.value_type;
                entry.var = updated;
                entry.stale = false;
                if type_changed {
                    entry.tune_exact_text = "0".into();
                    entry.tune_exact_dirty = false;
                    entry.tune_exact_error = None;
                    entry.last_tune_sent_at = None;
                    entry.last_tune_sent_value = None;
                }
                if !entry.tune_range_explicit {
                    let (lo, hi) = default_tune_slider_range(entry.var.value_type);
                    entry.tune_min = lo;
                    entry.tune_max = hi;
                }
            } else {
                // CRITICAL safety fence: mark missing symbol stale so old RAM addresses are NEVER read/written!
                entry.stale = true;
            }
        }
        self.trigger_downsample_cache.lock().take();
        if self
            .fft_source_var
            .is_some_and(|id| self.watched.iter().any(|w| w.id == id && w.stale))
        {
            self.fft_source_var = self.watched.iter().find(|w| !w.stale).map(|w| w.id);
        }
        if self
            .xy_x_var
            .is_some_and(|id| self.watched.iter().any(|w| w.id == id && w.stale))
        {
            self.xy_x_var = self
                .watched
                .iter()
                .find(|w| !w.stale && w.visible)
                .or_else(|| self.watched.iter().find(|w| !w.stale))
                .map(|w| w.id);
        }
        if self
            .xy_y_var
            .is_some_and(|id| self.watched.iter().any(|w| w.id == id && w.stale))
        {
            self.xy_y_var = self
                .watched
                .iter()
                .find(|w| {
                    w.id != self.xy_x_var.unwrap_or(VariableId(u32::MAX)) && !w.stale && w.visible
                })
                .or_else(|| {
                    self.watched
                        .iter()
                        .find(|w| w.id != self.xy_x_var.unwrap_or(VariableId(u32::MAX)) && !w.stale)
                })
                .map(|w| w.id);
        }
        if let Some(path) = self.trigger_cfg.source_path.as_deref()
            && self.find_var_id_by_path(path).is_none()
        {
            // Never leave Trigger checked with source_id=None after the old
            // source disappeared during an ELF rebuild.
            self.trigger_cfg.source_path = None;
            self.trigger_cfg.enabled = false;
        }
        if matches!(self.probe_selection, ProbeSelection::MockFocMotor) && self.io_worker.is_some()
        {
            // A Mock target owns address offsets selected at construction time.
            // Rebuild it from the new symbol layout instead of moving only the
            // watched-address list on top of stale simulated physics offsets.
            let preserve =
                AcquisitionFreeze::capture(self.acquisition_paused, self.scope_frozen_manual);
            self.disconnect();
            if !self.connect_selected_transport_with_freeze(preserve) {
                return format!(
                    "{}; Mock reconnect with the updated ELF layout failed",
                    report.summary_line()
                );
            }
        } else {
            let memory_regions = self.effective_memory_regions();
            let rtt_decision =
                DesktopRttStartup::from_elf(&self.symbol_table, &memory_regions, self.enable_rtt);
            let hardware_connected =
                matches!(self.probe_selection, ProbeSelection::HardwareProbe(_))
                    && self.io_worker.is_some();
            match rtt_reload_action(rtt_decision, hardware_connected, self.session_rtt_enabled) {
                RttReloadAction::SetAddress(rtt_addr) => {
                    if let Some(io) = &self.io_worker {
                        // Atomic snapshot: worker can never observe new regions with
                        // old watched identities and accept an old queued write.
                        io.send_session_snapshot(
                            self.build_active_vars(),
                            memory_regions,
                            Some(rtt_addr),
                        );
                    }
                    self.rtt_safety_notice = None;
                    self.push_trigger_to_pipeline();
                }
                RttReloadAction::ReconnectWithRtt(expected_rtt_addr) => {
                    // The previous backend was created with enable_rtt=false (unsafe
                    // ELF), so SetRttAddress would be a no-op. Reconnect using the new
                    // ELF's computed startup decision (enable_rtt=true with the exact
                    // address, or auto-scan when the symbol is absent).
                    debug_assert_eq!(
                        rtt_decision.probe_args(),
                        (true, expected_rtt_addr),
                        "ReconnectWithRtt must carry the new ELF startup address"
                    );
                    let preserve = AcquisitionFreeze::capture(
                        self.acquisition_paused,
                        self.scope_frozen_manual,
                    );
                    self.disconnect();
                    // The hardware attach runs in the background: the previous
                    // unsafe-RTT notice stays visible in the pending job and is
                    // cleared only once a poll adopts the new transport. Attach or
                    // worker failure (including a synchronous launch failure) and
                    // cancellation restore that previous notice.
                    let _ = self.connect_selected_transport_with_freeze(preserve);
                    return report.summary_line();
                }
                RttReloadAction::ReconnectWithoutRtt => {
                    let notice = rtt_decision.notice().unwrap_or_else(|| {
                        "RTT disabled after ELF reload because _SEGGER_RTT is unsafe".into()
                    });
                    // The live backend was created with RTT enabled and has no
                    // runtime disable command. Clearing its exact address to None
                    // would trigger a full RAM scan, so tear it down and reconnect
                    // with enable_rtt=false derived from the same decision helper.
                    // An observational reconnect must never undo the user's STOP:
                    // carry the acquisition freeze into the fresh worker pair so
                    // STOP state, view freeze, polling and live writes stay paused.
                    let preserve = AcquisitionFreeze::capture(
                        self.acquisition_paused,
                        self.scope_frozen_manual,
                    );
                    self.disconnect();
                    // Install the new unsafe-RTT notice after teardown (which may
                    // restore a cancelled attach's notice) and before starting the
                    // reconnect, so the pending job keeps it on success and failure.
                    self.rtt_safety_notice = Some(notice.clone());
                    self.set_toast(notice.clone());
                    if !self.connect_selected_transport_with_freeze(preserve) {
                        self.set_toast(format!(
                            "ELF reloaded, but reconnecting without RTT failed: {notice}"
                        ));
                    }
                    return format!("{}; {notice}", report.summary_line());
                }
                RttReloadAction::None => {
                    if let Some(io) = &self.io_worker {
                        io.send_session_snapshot(self.build_active_vars(), memory_regions, None);
                    }
                    self.rtt_safety_notice = rtt_decision.notice();
                    self.push_trigger_to_pipeline();
                }
            }
        }
        report.summary_line()
    }

    /// Static watched channels always live below `DYNAMIC_ID_START`. Reuse freed IDs
    /// instead of letting a long UI session grow into the dynamic-channel namespace.
    fn allocate_static_var_id(&mut self) -> VariableId {
        let start = self.next_var_id.clamp(1, DYNAMIC_ID_START - 1);
        let mut candidate = start;
        loop {
            if !self.watched.iter().any(|w| w.id.0 == candidate) {
                self.next_var_id = if candidate >= DYNAMIC_ID_START - 1 {
                    1
                } else {
                    candidate + 1
                };
                return VariableId(candidate);
            }
            candidate = if candidate >= DYNAMIC_ID_START - 1 {
                1
            } else {
                candidate + 1
            };
            debug_assert_ne!(candidate, start, "fewer than 128 static IDs are in use");
        }
    }

    fn add_watched_var(
        &mut self,
        var: WatchVariable,
        alias: Option<String>,
        visible: bool,
        tune_range: Option<(f64, f64)>,
        tune_step: Option<f64>,
    ) {
        if let Some(existing) = self
            .watched
            .iter_mut()
            .find(|w| w.var.canonical_path == var.canonical_path)
        {
            let type_changed = existing.var.value_type != var.value_type;
            existing.var = var;
            existing.stale = false;
            if type_changed {
                existing.tune_exact_text = "0".into();
                existing.tune_exact_dirty = false;
                existing.tune_exact_error = None;
                existing.last_tune_sent_at = None;
                existing.last_tune_sent_value = None;
            }
            if !existing.tune_range_explicit {
                let (lo, hi) = default_tune_slider_range(existing.var.value_type);
                existing.tune_min = lo;
                existing.tune_max = hi;
            }
            self.push_watched_to_io();
            return;
        }
        if self.watched.len() >= MAX_WATCHED_VARS {
            self.set_toast(format!(
                "已达到同时监视上限（{MAX_WATCHED_VARS} 个变量）；请先移除不需要的通道。"
            ));
            return;
        }
        let idx = self.watched.len();
        let id = self.allocate_static_var_id();
        let (tmin, tmax) = tune_range.unwrap_or_else(|| default_tune_slider_range(var.value_type));
        self.watched.push(WatchedEntry {
            id,
            var,
            alias,
            unit_override: None,
            visible,
            stale: false,
            color: trace_color(idx),
            tune_min: tmin,
            tune_max: tmax,
            tune_step,
            tune_range_explicit: tune_range.is_some(),
            tune_draft: 0.0,
            tune_exact_text: "0".into(),
            tune_exact_dirty: false,
            tune_exact_error: None,
            last_tune_sent_at: None,
            last_tune_sent_value: None,
        });
        if self.fft_source_var.is_none() {
            self.fft_source_var = Some(id);
        }
        self.push_watched_to_io();
    }

    fn toggle_watched_var(&mut self, var: WatchVariable) {
        if let Some(pos) = self
            .watched
            .iter()
            .position(|w| w.var.canonical_path == var.canonical_path)
        {
            if self.watched[pos].stale {
                // The checkbox appears unchecked for a stale entry. Clicking it must
                // re-attach the symbol from the current ELF, not delete the row.
                self.watched[pos].var = var;
                self.watched[pos].stale = false;
                if !self.watched[pos].tune_range_explicit {
                    let (lo, hi) = default_tune_slider_range(self.watched[pos].var.value_type);
                    self.watched[pos].tune_min = lo;
                    self.watched[pos].tune_max = hi;
                }
                self.push_watched_to_io();
            } else {
                self.remove_watched_at(pos);
            }
        } else {
            self.add_watched_var(var, None, true, None, None);
        }
    }

    fn is_watched(&self, canonical_path: &str) -> bool {
        self.watched
            .iter()
            .any(|w| w.var.canonical_path == canonical_path && !w.stale)
    }

    fn remove_watched_at(&mut self, idx: usize) {
        if idx >= self.watched.len() {
            return;
        }
        let removed = self.watched.remove(idx);
        if self.fft_source_var == Some(removed.id) {
            self.fft_source_var = self.watched.first().map(|w| w.id);
        }
        if self.xy_x_var == Some(removed.id) {
            self.xy_x_var = self
                .watched
                .iter()
                .find(|w| w.visible)
                .or_else(|| self.watched.first())
                .map(|w| w.id);
        }
        if self.xy_y_var == Some(removed.id) {
            self.xy_y_var = self
                .watched
                .iter()
                .filter(|w| Some(w.id) != self.xy_x_var)
                .find(|w| w.visible)
                .or_else(|| self.watched.iter().find(|w| Some(w.id) != self.xy_x_var))
                .map(|w| w.id);
        }
        if self.xy_y_var.is_some() && self.xy_y_var == self.xy_x_var {
            self.xy_y_var = None;
        }
        let trigger_changed =
            self.trigger_cfg.source_path.as_deref() == Some(removed.var.canonical_path.as_str());
        if trigger_changed {
            self.trigger_cfg.source_path = None;
            self.trigger_cfg.enabled = false;
        }
        if let Some(pipe) = &self.pipeline_worker {
            pipe.send_cmd(PipelineCmd::RemoveChannel(removed.id));
        }
        // Only watch-list membership changed: do not rearm/cancel an unrelated trigger capture.
        self.push_watched_to_io();
        if trigger_changed {
            self.push_trigger_to_pipeline();
        }
    }

    fn find_var_id_by_path(&self, path: &str) -> Option<VariableId> {
        if let Some(id) = self
            .watched
            .iter()
            .find(|w| !w.stale && w.var.canonical_path == path)
            .map(|w| w.id)
        {
            return Some(id);
        }
        // Protocol/UART dynamic channels live in the pipeline store and are valid
        // trigger and XY sources even though they are not in the static watch list.
        self.pipeline_worker.as_ref().and_then(|pipe| {
            let st = pipe.state().read();
            st.dynamic_channels.get(path).copied()
        })
    }

    /// Stable project selector for an FFT/XY binding: canonical path for watched
    /// variables and `proto:<name>` for dynamic protocol/UART channels.
    fn binding_source_key(&self, id: Option<VariableId>) -> Option<String> {
        let id = id?;
        if let Some(w) = self.watched.iter().find(|w| w.id == id && !w.stale) {
            return Some(w.var.canonical_path.clone());
        }
        let pipe = self.pipeline_worker.as_ref()?;
        let st = pipe.state().read();
        let mut names: Vec<&String> = st
            .dynamic_channels
            .iter()
            .filter_map(|(name, &vid)| (vid == id).then_some(name))
            .collect();
        names.sort();
        names.first().map(|name| format!("proto:{name}"))
    }

    fn resolve_static_binding_source(&self, key: &str) -> Option<VariableId> {
        if key.starts_with("proto:") {
            return None;
        }
        self.watched
            .iter()
            .find(|w| !w.stale && w.var.canonical_path == key)
            .map(|w| w.id)
    }

    fn resolve_binding_source(&self, key: &str) -> Option<VariableId> {
        if let Some(name) = key.strip_prefix("proto:") {
            let pipe = self.pipeline_worker.as_ref()?;
            let st = pipe.state().read();
            st.dynamic_channels.get(name).copied()
        } else {
            self.resolve_static_binding_source(key)
        }
    }

    /// Re-attaches saved dynamic trigger/FFT/XY bindings once the protocol decoder has
    /// actually seen those channel names. Called once per UI frame.
    fn sync_pending_bindings(&mut self) {
        if let Some((owner_instance, target_generation)) = self.pending_clear_generation {
            let Some(pipe) = self.pipeline_worker.as_ref() else {
                self.pending_clear_generation = None;
                return;
            };
            let (current_owner, current_generation) = {
                let st = pipe.state().read();
                (st.instance_id, st.clear_generation)
            };
            if owner_instance != current_owner {
                // Pipeline was torn down/replaced (reconnect, hot reload,
                // serial teardown). The marker belongs to the dead instance.
                self.pending_clear_generation = None;
            } else if pending_clear_blocks_resolution(
                owner_instance,
                target_generation,
                current_owner,
                current_generation,
            ) {
                // ClearBuffers is still queued/in-flight. Old dynamic ids must
                // not be resolved into the pending proto:<name> selectors.
                return;
            } else {
                self.pending_clear_generation = None;
            }
        }
        let resolved_trigger_id = self
            .pending_dynamic_trigger
            .as_ref()
            .and_then(|(path, _)| self.find_var_id_by_path(path));
        if restore_pending_trigger_binding(
            &mut self.pending_dynamic_trigger,
            &mut self.trigger_cfg,
            resolved_trigger_id,
        ) && let Some(pipe) = &self.pipeline_worker
        {
            pipe.send_cmd(PipelineCmd::UpdateTrigger {
                config: self.trigger_cfg.clone(),
                source_id: resolved_trigger_id,
            });
        }
        let fft_resolved = self
            .pending_fft_source
            .as_deref()
            .and_then(|key| self.resolve_binding_source(key));
        restore_pending_selector_binding(
            &mut self.pending_fft_source,
            &mut self.fft_source_var,
            fft_resolved,
        );
        let xy_x_resolved = self
            .pending_xy_x_source
            .as_deref()
            .and_then(|key| self.resolve_binding_source(key));
        restore_pending_selector_binding(
            &mut self.pending_xy_x_source,
            &mut self.xy_x_var,
            xy_x_resolved,
        );
        let xy_y_resolved = self
            .pending_xy_y_source
            .as_deref()
            .and_then(|key| self.resolve_binding_source(key));
        restore_pending_selector_binding(
            &mut self.pending_xy_y_source,
            &mut self.xy_y_var,
            xy_y_resolved,
        );
    }

    fn build_active_vars(&self) -> Vec<ActiveVar> {
        self.watched
            .iter()
            .filter(|w| !w.stale)
            .map(|w| ActiveVar {
                id: w.id,
                var: w.var.clone(),
            })
            .collect()
    }

    fn push_watched_to_io(&self) {
        if let Some(io) = &self.io_worker {
            io.send_cmd(ControlCmd::SetWatchedVars(self.build_active_vars()));
        }
    }

    fn push_trigger_to_pipeline(&mut self) {
        let mut cleared_stale_source = false;
        if let Some(pipe) = &self.pipeline_worker {
            let source_path = self.trigger_cfg.source_path.clone();
            let src_id = source_path
                .as_deref()
                .and_then(|p| self.find_var_id_by_path(p));
            let waiting_for_dynamic = src_id.is_none()
                && source_path.as_ref().is_some_and(|path| {
                    self.pending_dynamic_trigger
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == path)
                });
            let mut config = self.trigger_cfg.clone();
            if config.source_path.is_some() && src_id.is_none() && !waiting_for_dynamic {
                config.source_path = None;
                config.enabled = false;
                cleared_stale_source = true;
            }
            if waiting_for_dynamic {
                // Keep the saved config in the UI, but do not arm acquisition until the
                // dynamic source has a real VariableId in the pipeline store.
                config.enabled = false;
            }
            pipe.send_cmd(PipelineCmd::UpdateTrigger {
                config: config.clone(),
                source_id: src_id,
            });
            if cleared_stale_source {
                self.trigger_cfg = config;
            } else if config.enabled != self.trigger_cfg.enabled {
                // Waiting for a pending dynamic/static source to resolve: keep
                // the saved selector in the UI but never show Trigger as armed
                // while the pipeline was sent `enabled=false` / `source_id=None`.
                // `sync_pending_bindings` re-enables and pushes once it resolves.
                self.trigger_cfg.enabled = config.enabled;
            }
        }
    }

    fn send_live_write(
        &mut self,
        var_id: VariableId,
        var: &WatchVariable,
        value: ScalarValue,
        allowed_range: Option<(f64, f64)>,
    ) {
        if let Some(io) = &self.io_worker {
            io.send_write(WriteCommand {
                var_id,
                var: var.clone(),
                value,
                allowed_range,
            });
        } else {
            self.set_toast("Not connected: tuning value was not written to any target.");
        }
    }

    /// Mock `TriggerStepResponse` now *settles* the model at the supplied target;
    /// it is a preconditioning command, not the step itself. Produce a real
    /// 0A -> 5A response by settling at 0A and then submitting an ordinary,
    /// strictly validated live write to the watched `target_iq` channel.
    fn start_mock_five_amp_step(&mut self) {
        const TARGET_PATH: &str = "g_motor_ctrl.foc[0].target_iq";
        if !matches!(self.probe_selection, ProbeSelection::MockFocMotor) || self.io_worker.is_none()
        {
            self.set_toast("Step 5A requires an active Mock FOC session.");
            return;
        }
        if !self
            .watched
            .iter()
            .any(|w| !w.stale && w.var.canonical_path == TARGET_PATH)
        {
            if let Some(var) = self.symbol_table.resolve_path(TARGET_PATH) {
                self.add_watched_var(var, None, true, None, None);
            } else {
                self.set_toast(
                    "Step 5A unavailable: the loaded Mock symbol table has no g_motor_ctrl.foc[0].target_iq.",
                );
                return;
            }
        }
        let Some(entry) = self
            .watched
            .iter()
            .find(|w| !w.stale && w.var.canonical_path == TARGET_PATH)
            .cloned()
        else {
            return;
        };
        let allowed_range = entry
            .tune_range_explicit
            .then_some((entry.tune_min, entry.tune_max));
        if let Some((lo, hi)) = allowed_range
            && !(lo <= 5.0 && 5.0 <= hi)
        {
            self.set_toast(format!(
                "Step 5A target 5.0 A is outside the project tuning range {lo}..={hi}; no write was issued."
            ));
            return;
        }
        if let Some(io) = &self.io_worker {
            enqueue_mock_five_amp_step(io, entry.id, &entry.var, allowed_range);
        }
    }

    fn open_in_perfetto(&mut self) {
        let Some(pipe) = &self.pipeline_worker else {
            self.set_toast("No active session — start Demo or connect a probe first.");
            return;
        };
        let events: Vec<_> = pipe.state().read().trace_events.iter().cloned().collect();
        if events.is_empty() {
            self.set_toast("No RTOS trace events collected yet.");
            return;
        }
        let pftrace = encode_pftrace(&events);
        match PerfettoHttpBridge::start(pftrace, DEFAULT_PERFETTO_PORT) {
            Ok(bridge) => {
                let url = bridge.perfetto_ui_url();
                let open_res = open_url_in_browser(&url);
                self.perfetto_bridge = Some(bridge);
                match open_res {
                    Ok(()) => self.set_toast(format!(
                        "Opened Perfetto UI ({} events served on local bridge)",
                        events.len()
                    )),
                    Err(e) => {
                        self.set_toast(format!("Bridge ready at {url} (browser launch: {e})"))
                    }
                }
            }
            Err(e) => self.set_toast(format!("Perfetto bridge error: {e}")),
        }
    }

    fn save_pftrace_dialog(&mut self) {
        let Some(pipe) = &self.pipeline_worker else {
            self.set_toast("No active session — no trace events to save.");
            return;
        };
        let (events, evicted): (Vec<_>, u64) = {
            let st = pipe.state().read();
            (
                st.trace_events.iter().cloned().collect(),
                st.trace_events_dropped_total,
            )
        };
        if events.is_empty() {
            self.set_toast("No RTOS trace events collected yet; nothing was saved.");
            return;
        }
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name("swdscope_trace.pftrace")
            .add_filter("Perfetto Trace", &["pftrace"])
            .save_file()
        {
            match write_pftrace_file(&events, &path) {
                Ok(n) => self.set_toast(if evicted > 0 {
                    format!(
                        "Saved {n} bytes ({} retained events; {evicted} older events had been evicted by the bounded trace ring) to {}",
                        events.len(),
                        path.display()
                    )
                } else {
                    format!(
                        "Saved {n} bytes ({} events) to {}",
                        events.len(),
                        path.display()
                    )
                }),
                Err(e) => self.set_toast(format!("Trace save error: {e}")),
            }
        }
    }

    /// Exports all currently retained RTT/UART/protocol log lines as UTF-8 text.
    /// Logs evicted by the bounded in-memory ring cannot be recovered and are
    /// reported explicitly in the toast instead of silently omitting history.
    fn export_logs_dialog(&mut self) {
        let Some(pipe) = &self.pipeline_worker else {
            self.set_toast("No active session - no log lines to export.");
            return;
        };
        if pipe.state().read().logs.is_empty() {
            self.set_toast("No retained log lines to export.");
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("swdscope_logs.txt")
            .add_filter("Text log", &["txt", "log"])
            .save_file()
        else {
            return;
        };
        let state = pipe.state_handle();
        let status_slot = Arc::clone(&self.log_export_status);
        let path_for_thread = path.clone();
        let display = path.display().to_string();
        let spawn = std::thread::Builder::new()
            .name("swdscope-log-export".into())
            .spawn(move || {
                let (lines, dropped): (Vec<TerminalLine>, u64) = {
                    let st = state.read();
                    (st.logs.iter().cloned().collect(), st.logs_dropped_total)
                };
                let result = if lines.is_empty() {
                    Err("no retained log lines remained when the export snapshot was taken".into())
                } else {
                    let document = format_log_export_document(&lines, dropped);
                    write_log_export_atomic(&path_for_thread, &document)
                        .map(|bytes| {
                            let note = if dropped > 0 {
                                format!("; {dropped} older lines had already been evicted from the bounded log ring and are not in this export")
                            } else {
                                String::new()
                            };
                            format!(
                                "Exported {} retained log line(s), {bytes} UTF-8 bytes, atomically to {display}{note}",
                                lines.len()
                            )
                        })
                        .map_err(|error| error.to_string())
                };
                status_slot
                    .lock()
                    .push_back(result);
            });
        if let Err(error) = spawn {
            self.set_toast(format!("Log export error: {error}"));
        }
    }

    /// Exports visible channels to CSV on a background thread so UI and I/O threads never stall.
    fn export_csv_dialog(&mut self) {
        let Some(pipe) = &self.pipeline_worker else {
            self.set_toast("No active waveform data to export.");
            return;
        };
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name("swdscope_capture.csv")
            .add_filter("CSV", &["csv"])
            .save_file()
        {
            // Move the buffer copy itself off the UI thread. The read lock is released
            // between channels so a large export cannot stall live ingestion for the
            // entire copy phase; formatting and writing happen fully unlocked.
            let watched_channels: Vec<(VariableId, String)> = self
                .watched
                .iter()
                .filter(|w| w.visible && !w.stale)
                .map(|w| (w.id, w.var.canonical_path.clone()))
                .collect();
            let state = pipe.state_handle();
            let path_display = path.display().to_string();
            let status_slot = Arc::clone(&self.export_status);
            let path_for_thread = path.clone();
            let display_for_thread = path_display.clone();
            match std::thread::Builder::new()
                .name("swdscope-csv-export".into())
                .spawn(move || {
                    let mut list = watched_channels;
                    let mut dynamic: Vec<(VariableId, String)> = {
                        let st = state.read();
                        st.dynamic_channels
                            .iter()
                            // Persist the bare dynamic name: CSV import recreates that
                            // name and the UI adds its `proto:` display prefix once.
                            .map(|(name, &id)| (id, name.clone()))
                            .collect()
                    };
                    dynamic.sort_by(|a, b| a.1.cmp(&b.1));
                    list.extend(dynamic);
                    let result = match write_csv_stream_from_store(
                        &state,
                        &list,
                        &path_for_thread,
                    ) {
                        Ok(0) => Err(format!(
                            "CSV export to {display_for_thread} failed: no recorded samples to export"
                        )),
                        Ok(rows) => Ok((display_for_thread.clone(), rows)),
                        Err(e) => Err(format!(
                            "CSV export to {display_for_thread} failed: {e}"
                        )),
                    };
                    status_slot.lock().push_back(result);
                }) {
                Ok(_) => self.set_toast(format!(
                    "Exporting visible channels to {path_display} in background (best-effort snapshot; samples evicted during export may be omitted)..."
                )),
                Err(e) => self.set_toast(format!("Failed to start CSV export thread: {e}")),
            }
        }
    }

    /// Builds the exact persisted project document for `path` without writing it.
    /// Used both for Save As (relative paths anchored at the destination) and
    /// for stable dirty-state fingerprints anchored at a fixed pseudo path.
    fn project_config_snapshot(&self, path: &Path) -> ProjectConfig {
        // Preserve the un-resolved build-system symlink for hot reload.
        let configured_elf = self
            .elf_watch_path
            .as_deref()
            .or(self.elf_path.as_deref())
            .map(|p| portable_config_path(path, p));
        let configured_protocol = self
            .protocol_path
            .as_deref()
            .map(|p| portable_config_path(path, p));
        let transport =
            if self.project_is_serial || self.transport_is_serial || self.serial_worker.is_some() {
                TransportKindConfig::Serial {
                    port: self.selected_serial_port.clone(),
                    baudrate: self.serial_baudrate,
                    protocol_yaml: configured_protocol,
                }
            } else {
                match &self.probe_selection {
                    ProbeSelection::MockFocMotor => TransportKindConfig::MockFocMotor,
                    ProbeSelection::HardwareProbe(sel) => TransportKindConfig::ProbeRs {
                        probe_selector: Some(sel.clone()),
                        chip: self.target_chip.clone(),
                        speed_khz: self.swd_speed_khz,
                        enable_rtt: self.enable_rtt,
                    },
                }
            };
        let ui_layout = self
            .tile_tree
            .as_ref()
            .and_then(|t| serde_json::to_string(t).ok());
        let fft_source = selector_for_save(
            self.binding_source_key(self.fft_source_var),
            &self.pending_fft_source,
        );
        let xy_x_source = selector_for_save(
            self.binding_source_key(self.xy_x_var),
            &self.pending_xy_x_source,
        );
        let xy_y_source = selector_for_save(
            self.binding_source_key(self.xy_y_var),
            &self.pending_xy_y_source,
        );
        let saved_trigger = trigger_for_save(&self.trigger_cfg, &self.pending_dynamic_trigger);
        ProjectConfig {
            name: self.project_name.clone(),
            transport,
            elf_path: configured_elf,
            elf_auto_reload: self.elf_auto_reload,
            poll_rate_hz: self.poll_rate_hz,
            max_coalesce_gap_bytes: self.max_coalesce_gap,
            max_coalesce_chunk_bytes: self.max_coalesce_chunk,
            channels: self
                .watched
                .iter()
                .map(|w| ChannelConfig {
                    canonical_path: w.var.canonical_path.clone(),
                    alias: w.alias.clone(),
                    visible: w.visible,
                    color: w.color,
                    unit: w.var.unit.clone(),
                    tune_min: w.tune_range_explicit.then_some(w.tune_min),
                    tune_max: w.tune_range_explicit.then_some(w.tune_max),
                    tune_step: w.tune_step,
                })
                .collect(),
            trigger: saved_trigger,
            fft_source,
            xy_x_source,
            xy_y_source,
            // Persist only explicit project regions; ELF-derived regions are rebuilt
            // on load and must not be baked into the saved YAML.
            memory_regions: self.project_memory_regions.clone(),
            ui_layout,
        }
    }

    /// Deterministic serialization of editable project state. Runtime-only
    /// fields (live values, connection status, logs, viewport range) are not
    /// part of ProjectConfig, so they do not spuriously mark the project dirty.
    fn project_edit_fingerprint(&self) -> String {
        let cfg = self.project_config_snapshot(Path::new("__swdscope_dirty_baseline__.yaml"));
        serde_json::to_string(&cfg).unwrap_or_default()
    }

    fn mark_project_clean(&mut self) {
        let fingerprint = self.project_edit_fingerprint();
        self.project_dirty.mark_clean(fingerprint);
    }

    fn has_unsaved_project_changes(&self) -> bool {
        self.project_dirty
            .is_dirty(&self.project_edit_fingerprint())
    }

    /// Runs in `eframe::App::logic` as well as visible frames, so minimized or
    /// occluded windows cannot bypass the unsaved-project close guard.
    fn intercept_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|input| input.viewport().close_requested()) {
            let fingerprint = self.project_edit_fingerprint();
            let dirty = self.project_dirty.is_dirty(&fingerprint);
            if self.project_dirty.gate_close(dirty, &fingerprint) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }
    }

    fn guard_project_action(&mut self, action: PendingProjectAction) -> bool {
        let dirty = self.has_unsaved_project_changes();
        self.project_dirty.request_action(dirty, action)
    }

    fn execute_confirmed_project_action(
        &mut self,
        ctx: &egui::Context,
        action: PendingProjectAction,
    ) {
        match action {
            PendingProjectAction::Exit => {
                let fingerprint = self.project_edit_fingerprint();
                self.project_dirty.confirm_exit(fingerprint);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            PendingProjectAction::LoadProject(path) => {
                self.project_dirty.cancel_exit();
                self.load_project_config(&path);
            }
            PendingProjectAction::LoadProtocol(path) => {
                self.project_dirty.cancel_exit();
                self.load_protocol_from_path(&path);
            }
            PendingProjectAction::UnloadProtocol => {
                self.project_dirty.cancel_exit();
                self.unload_loaded_protocol();
            }
            PendingProjectAction::StartDemo => {
                self.project_dirty.cancel_exit();
                self.start_demo_foc_motor();
            }
            PendingProjectAction::SwitchProbe(selection) => {
                self.project_dirty.cancel_exit();
                if self.probe_selection != selection {
                    self.probe_selection = selection;
                    self.on_probe_selection_changed();
                }
            }
            PendingProjectAction::LoadElf(path) => {
                self.project_dirty.cancel_exit();
                self.start_parse_elf_async(path);
            }
        }
    }

    fn load_protocol_from_path(&mut self, path: &Path) {
        match ProtocolConfig::load_from_path(path) {
            Ok(proto) => {
                let status = format!(
                    "{} ({:?}, {} fields)",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    proto.framing.mode,
                    proto.fields.len()
                );
                if self.apply_loaded_protocol(proto, Some(path.to_path_buf()), status) {
                    self.set_toast("Loaded binary protocol.yaml");
                }
            }
            Err(error) => {
                self.protocol_status = format!("Error: {error}");
                self.set_toast(format!("Protocol load error: {error}"));
            }
        }
    }

    fn unload_loaded_protocol(&mut self) {
        self.remember_dynamic_bindings();
        self.loaded_protocol = None;
        self.protocol_path = None;
        self.protocol_status = "No protocol.yaml loaded (Text mode)".into();
        if let Some(pipe) = &self.pipeline_worker {
            pipe.send_cmd(PipelineCmd::SetBinaryProtocol(None));
        }
        self.reset_dynamic_only_bindings();
        self.restore_pending_trigger();
        self.push_trigger_to_pipeline();
        self.set_toast("Unloaded binary protocol; UART is now in Text/Teleplot mode.");
    }

    fn render_exit_confirmation(&mut self, ctx: &egui::Context) {
        if !self.project_dirty.confirmation_open {
            return;
        }
        let pending = self
            .project_dirty
            .pending_action
            .clone()
            .unwrap_or(PendingProjectAction::Exit);
        let discard_label = pending.discard_label();
        egui::Modal::new(egui::Id::unique("swdscope_unsaved_project_confirmation")).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading("Unsaved project changes");
                ui.label(
                    "The current project configuration has unsaved changes (channels, tuning ranges, trigger, transport, layout, or other saved settings).",
                );
                ui.label("Save before continuing, discard these changes, or cancel.");
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Save project...").clicked() {
                        self.save_project_config_dialog();
                        if !self.has_unsaved_project_changes() {
                            let ctx = ui.ctx().clone();
                            self.execute_confirmed_project_action(&ctx, pending.clone());
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        self.project_dirty.cancel_exit();
                    }
                    if ui.button(discard_label).clicked()
                        && let Some(action) = self.project_dirty.take_confirmed_action()
                    {
                        let ctx = ui.ctx().clone();
                        self.execute_confirmed_project_action(&ctx, action);
                    }
                });
        });
    }

    fn save_project_config_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name("swdscope.yaml")
            .add_filter("SwdScope Project", &["yaml", "yml"])
            .save_file()
        {
            let cfg = self.project_config_snapshot(&path);
            match cfg.save_to_path(&path) {
                Ok(()) => {
                    self.mark_project_clean();
                    self.set_toast(format!("Saved project config to {}", path.display()));
                }
                Err(e) => self.set_toast(format!("Save config error: {e}")),
            }
        }
    }

    fn load_project_config(&mut self, path: &Path) {
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let cfg = match ProjectConfig::load_from_path(path) {
            Ok(cfg) => cfg,
            Err(e) => {
                self.set_toast(format!("Failed to load project YAML: {e}"));
                return;
            }
        };

        let is_serial = matches!(&cfg.transport, TransportKindConfig::Serial { .. });
        let is_hardware = matches!(&cfg.transport, TransportKindConfig::ProbeRs { .. });
        let is_mock = matches!(&cfg.transport, TransportKindConfig::MockFocMotor);
        let mut warnings: Vec<String> = Vec::new();

        // 1. Parse/resolve everything first. A broken project must leave the existing
        //    session, symbol table and watched list untouched.
        let mut prepared_elf_watch_path: Option<PathBuf> = None;
        let prepared_elf_path = match &cfg.elf_path {
            Some(elf) => {
                let resolved = resolve_relative_to_config(base_dir, elf);
                if !resolved.is_file() {
                    self.set_toast(format!(
                        "Project references missing ELF '{}' (resolved to {})",
                        elf.display(),
                        resolved.display()
                    ));
                    return;
                }
                // Store an absolute path so "Save As" into another directory does not persist
                // a path relative to this project's original directory.
                let watch_path = if resolved.is_absolute() {
                    resolved.clone()
                } else {
                    std::env::current_dir().unwrap_or_default().join(&resolved)
                };
                prepared_elf_watch_path = Some(watch_path.clone());
                Some(std::fs::canonicalize(&watch_path).unwrap_or(watch_path))
            }
            None => None,
        };
        if is_hardware && prepared_elf_path.is_none() {
            self.set_toast(
                "Hardware project has no elf_path; refusing to connect with an empty/mock symbol table.",
            );
            return;
        }
        let symbol_table: SymbolTable = if let Some(elf) = &prepared_elf_path {
            match parse_elf_file(elf) {
                Ok(table) => table,
                Err(e) => {
                    self.set_toast(format!("Project ELF parse failed ({}): {e}", elf.display()));
                    return;
                }
            }
        } else if is_mock {
            MockFocMotorTarget::build_symbol_table()
        } else {
            SymbolTable::default()
        };

        let prepared_protocol: Option<(ProtocolConfig, PathBuf, String)> = match &cfg.transport {
            TransportKindConfig::Serial {
                protocol_yaml: Some(p),
                ..
            } => {
                let resolved = resolve_relative_to_config(base_dir, p);
                match ProtocolConfig::load_from_path(&resolved) {
                    Ok(proto) => {
                        let resolved = std::fs::canonicalize(&resolved).unwrap_or(resolved);
                        Some((
                            proto,
                            resolved.clone(),
                            format!(
                                "Loaded protocol: {}",
                                resolved.file_name().unwrap_or_default().to_string_lossy()
                            ),
                        ))
                    }
                    Err(e) => {
                        self.set_toast(format!(
                            "Project protocol.yaml load failed ({}): {e}",
                            resolved.display()
                        ));
                        return;
                    }
                }
            }
            _ => None,
        };

        let new_probe_selection = match &cfg.transport {
            TransportKindConfig::MockFocMotor => ProbeSelection::MockFocMotor,
            TransportKindConfig::ProbeRs { probe_selector, .. } => {
                // Preserve "auto" (empty selector) instead of silently pinning the first
                // detected probe. ProbeRsBackend accepts exactly one matching probe and
                // rejects ambiguous multi-probe rigs at connect time.
                ProbeSelection::HardwareProbe(probe_selector.clone().unwrap_or_default())
            }
            TransportKindConfig::Serial { .. } => ProbeSelection::MockFocMotor,
        };

        let new_tree = match cfg.ui_layout.as_deref() {
            Some(layout_json) if layout_json.len() > 1024 * 1024 => {
                warnings.push("saved ui_layout ignored: larger than 1 MiB safety limit".into());
                None
            }
            Some(layout_json) => match serde_json::from_str::<serde_json::Value>(layout_json) {
                Ok(value) if !json_within_node_budget(&value, 4096) => {
                    warnings.push(
                        "saved ui_layout ignored: more than 4096 JSON nodes in layout tree".into(),
                    );
                    None
                }
                Ok(value) => match serde_json::from_value::<egui_tiles::Tree<WorkbenchPane>>(value)
                {
                    Ok(tree) if valid_workbench_tree(&tree) => Some(tree),
                    Ok(_) => {
                        warnings.push(
                            "saved ui_layout ignored: root/cycle or missing workbench panes".into(),
                        );
                        None
                    }
                    Err(e) => {
                        warnings.push(format!("saved ui_layout ignored: {e}"));
                        None
                    }
                },
                Err(e) => {
                    warnings.push(format!("saved ui_layout ignored: {e}"));
                    None
                }
            },
            None => None,
        };

        let selected_channel_indices =
            unique_channel_indices(&cfg.channels, MAX_WATCHED_VARS, &mut warnings);
        let mut prepared_channels = Vec::with_capacity(selected_channel_indices.len());
        let mut unresolved = Vec::new();
        for index in selected_channel_indices {
            let ch = &cfg.channels[index];
            if let Some(mut var) = symbol_table.resolve_path(&ch.canonical_path) {
                if ch.unit.is_some() {
                    var.unit = ch.unit.clone();
                }
                let range = match ch.tune_min.zip(ch.tune_max) {
                    Some((lo, hi)) if lo.is_finite() && hi.is_finite() && lo < hi => Some((lo, hi)),
                    Some(_) => {
                        warnings.push(format!(
                            "channel '{}' has invalid tuning bounds (need finite min < max); ignored",
                            ch.canonical_path
                        ));
                        None
                    }
                    None => None,
                };
                let tune_step = match ch.tune_step {
                    Some(step) if step.is_finite() && step > 0.0 => Some(step),
                    Some(_) => {
                        warnings.push(format!(
                            "channel '{}' has invalid tune_step; ignored",
                            ch.canonical_path
                        ));
                        None
                    }
                    None => None,
                };
                prepared_channels.push((
                    var,
                    ch.alias.clone(),
                    ch.visible,
                    range,
                    tune_step,
                    ch.color,
                    ch.unit.clone(),
                ));
            } else {
                unresolved.push(ch.canonical_path.clone());
            }
        }
        if !unresolved.is_empty() {
            let preview = unresolved
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            warnings.push(format!(
                "{} channel(s) not found in symbols: {preview}{}",
                unresolved.len(),
                if unresolved.len() > 4 { ", ..." } else { "" }
            ));
        }
        // Different raw spellings can resolve to the same symbol (foc[0] vs
        // foc[00]). Keep the first explicit entry and reject the aliases before
        // they allocate distinct VariableIds, conflicting tune envelopes, or
        // save back as duplicate canonical channels.
        let mut canonical_positions: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut merged_channels: Vec<PreparedChannelEntry> =
            Vec::with_capacity(prepared_channels.len());
        let mut canonical_conflict: Option<String> = None;
        for entry in prepared_channels {
            let canonical = entry.0.canonical_path.clone();
            if let Some(&position) = canonical_positions.get(&canonical) {
                let existing_entry = &mut merged_channels[position];
                let incoming = entry;
                match (existing_entry.3, incoming.3) {
                    (None, Some(range)) => existing_entry.3 = Some(range),
                    (Some(old), Some(new)) if old != new => {
                        canonical_conflict = Some(format!(
                            "duplicate aliases for '{canonical}' declare conflicting tuning ranges {old:?} and {new:?}"
                        ));
                        break;
                    }
                    _ => {}
                }
                if existing_entry.4.is_none() {
                    existing_entry.4 = incoming.4;
                }
                warnings.push(format!(
                    "duplicate channel alias resolves to '{canonical}'; merged into one canonical channel"
                ));
            } else {
                canonical_positions.insert(canonical, merged_channels.len());
                merged_channels.push(entry);
            }
        }
        if let Some(reason) = canonical_conflict {
            self.set_toast(format!("Project rejected: {reason}"));
            return;
        }
        let prepared_channels = merged_channels;

        // 2. Commit: close the old session completely and clear per-project UI bindings.
        self.disconnect();
        self.rtt_safety_notice = None;
        self.cancel_pending_elf_load();
        self.pending_dynamic_trigger = None;
        self.pending_fft_source = None;
        self.pending_xy_x_source = None;
        self.pending_xy_y_source = None;
        self.elf_reloader = None;
        self.project_name = cfg.name.clone();
        self.poll_rate_hz = cfg.poll_rate_hz;
        self.max_coalesce_gap = cfg.max_coalesce_gap_bytes;
        self.max_coalesce_chunk = cfg.max_coalesce_chunk_bytes;
        self.project_memory_regions = cfg.memory_regions.clone();
        self.elf_auto_reload = cfg.elf_auto_reload;
        self.probe_selection = new_probe_selection;
        self.transport_is_serial = is_serial;
        self.project_is_serial = is_serial;
        self.last_serial_dropped = 0;
        match &cfg.transport {
            TransportKindConfig::ProbeRs {
                chip,
                speed_khz,
                enable_rtt,
                ..
            } => {
                self.target_chip = chip.clone();
                self.swd_speed_khz = *speed_khz;
                self.enable_rtt = *enable_rtt;
            }
            TransportKindConfig::Serial { port, baudrate, .. } => {
                self.selected_serial_port = port.clone();
                self.serial_baudrate = *baudrate;
                if !self.available_serial.iter().any(|p| p == port) {
                    self.available_serial.push(port.clone());
                }
            }
            TransportKindConfig::MockFocMotor => {}
        }
        // A loaded binary protocol is the single authority for the physical UART
        // baudrate and the decoder's wire-speed assumptions.
        if is_serial && let Some((proto, _, _)) = &prepared_protocol {
            let protocol_baud = proto.transport.baudrate;
            if protocol_baud != self.serial_baudrate {
                warnings.push(format!(
                    "serial baudrate {} overridden by protocol transport.baudrate {}",
                    self.serial_baudrate, protocol_baud
                ));
            }
            self.serial_baudrate = protocol_baud;
        }

        self.symbol_table = Arc::new(symbol_table);
        self.elf_path = prepared_elf_path.clone();
        self.elf_watch_path = prepared_elf_watch_path.clone();
        self.elf_status_banner = match &prepared_elf_path {
            Some(p) if is_mock => format!(
                "Mock target • ELF symbols: {}",
                p.file_name().unwrap_or_default().to_string_lossy()
            ),
            Some(p) => format!(
                "Loaded ELF: {}",
                p.file_name().unwrap_or_default().to_string_lossy()
            ),
            None => "Built-in Virtual FOC Motor Symbols".into(),
        };
        if let Some(elf) = prepared_elf_watch_path
            .as_ref()
            .or(prepared_elf_path.as_ref())
            && self.elf_auto_reload
        {
            match ElfHotReloader::watch(elf.clone(), Duration::from_millis(250)) {
                Ok(reloader) => self.elf_reloader = Some(reloader),
                Err(e) => {
                    self.elf_auto_reload = false;
                    warnings.push(format!("ELF hot-reload watcher unavailable: {e}"));
                }
            }
        }

        if let Some((proto, resolved_path, status)) = prepared_protocol {
            self.loaded_protocol = Some(proto);
            self.protocol_path = Some(resolved_path);
            self.protocol_status = status;
        } else {
            self.loaded_protocol = None;
            self.protocol_path = None;
            self.protocol_status = "No protocol.yaml loaded".into();
        }
        if !is_serial {
            self.protocol_path = None;
        }

        self.tile_tree = Some(new_tree.unwrap_or_else(create_default_tile_tree));
        self.watched.clear();
        self.next_var_id = 1;
        self.array_pages.clear();
        self.array_jump_inputs.clear();
        self.reset_project_ui_state();
        self.fft_source_var = None;
        for (idx, (var, alias, visible, range, tune_step, color, unit_override)) in
            prepared_channels.into_iter().enumerate()
        {
            let id = self.allocate_static_var_id();
            let (tune_min, tune_max) =
                range.unwrap_or_else(|| default_tune_slider_range(var.value_type));
            self.watched.push(WatchedEntry {
                id,
                unit_override,
                var,
                alias,
                visible,
                stale: false,
                color,
                tune_min,
                tune_max,
                tune_step,
                tune_range_explicit: range.is_some(),
                tune_draft: 0.0,
                tune_exact_text: "0".into(),
                tune_exact_dirty: false,
                tune_exact_error: None,
                last_tune_sent_at: None,
                last_tune_sent_value: None,
            });
            if idx == 0 {
                self.fft_source_var = Some(id);
            }
        }
        let visible_ids: Vec<VariableId> = self
            .watched
            .iter()
            .filter(|w| w.visible)
            .map(|w| w.id)
            .collect();
        self.xy_x_var = visible_ids
            .first()
            .copied()
            .or_else(|| self.watched.first().map(|w| w.id));
        self.xy_y_var = visible_ids.get(1).copied().or_else(|| {
            if self.xy_x_var.is_some() {
                self.watched
                    .iter()
                    .find(|w| Some(w.id) != self.xy_x_var)
                    .map(|w| w.id)
            } else {
                None
            }
        });
        self.trigger_cfg = cfg.trigger.clone();
        if let Some(src) = self.trigger_cfg.source_path.clone()
            && !self.watched.iter().any(|w| w.var.canonical_path == src)
        {
            if is_serial {
                // Protocol/UART dynamic channels are discovered only after opening the
                // port. Keep the saved binding pending instead of deleting it on load.
                self.pending_dynamic_trigger = Some((src, self.trigger_cfg.enabled));
            } else {
                warnings.push(format!(
                    "trigger source '{src}' is not a watched channel; trigger disabled"
                ));
                self.trigger_cfg.source_path = None;
                self.trigger_cfg.enabled = false;
            }
        }
        // Restore saved FFT/XY selections by canonical path now, or remember a
        // `proto:<name>` selector until the serial protocol discovers that channel.
        self.pending_fft_source = cfg
            .fft_source
            .clone()
            .filter(|key| key.starts_with("proto:"));
        self.pending_xy_x_source = cfg
            .xy_x_source
            .clone()
            .filter(|key| key.starts_with("proto:"));
        self.pending_xy_y_source = cfg
            .xy_y_source
            .clone()
            .filter(|key| key.starts_with("proto:"));
        self.fft_source_var = cfg
            .fft_source
            .as_deref()
            .and_then(|key| self.resolve_static_binding_source(key));
        if let Some(key) = cfg.fft_source.as_deref()
            && !key.starts_with("proto:")
            && self.fft_source_var.is_none()
        {
            warnings.push(format!("saved FFT source '{key}' is not a watched channel"));
        }
        self.xy_x_var = cfg
            .xy_x_source
            .as_deref()
            .and_then(|key| self.resolve_static_binding_source(key));
        if let Some(key) = cfg.xy_x_source.as_deref()
            && !key.starts_with("proto:")
            && self.xy_x_var.is_none()
        {
            warnings.push(format!(
                "saved XY X source '{key}' is not a watched channel"
            ));
        }
        self.xy_y_var = cfg
            .xy_y_source
            .as_deref()
            .and_then(|key| self.resolve_static_binding_source(key));
        if let Some(key) = cfg.xy_y_source.as_deref()
            && !key.starts_with("proto:")
            && self.xy_y_var.is_none()
        {
            warnings.push(format!(
                "saved XY Y source '{key}' is not a watched channel"
            ));
        }

        // 3. Start the project's transport. Failures are reported without overwriting
        //    the project-loaded state or claiming the transport is connected.
        if is_serial {
            let port = self.selected_serial_port.clone();
            let baud = self.serial_baudrate;
            if !self.open_uart_port(&port, baud) {
                let detail = self
                    .status_toast
                    .as_ref()
                    .map(|(m, _)| m.clone())
                    .unwrap_or_default();
                warnings.push(format!(
                    "UART {port} @ {baud} could not be opened: {detail}"
                ));
            }
        } else if !self.connect_selected_transport() {
            let detail = self
                .status_toast
                .as_ref()
                .map(|(m, _)| m.clone())
                .unwrap_or_else(|| "connection failed".into());
            warnings.push(format!(
                "target connection failed ({detail}); project loaded but offline"
            ));
        }

        self.mark_project_clean();
        if warnings.is_empty() {
            self.set_toast(format!(
                "Loaded project '{}' ({} channels)",
                cfg.name,
                self.watched.len()
            ));
        } else {
            self.set_toast(format!(
                "Loaded project '{}' with {} warning(s): {}",
                cfg.name,
                warnings.len(),
                warnings.join(" | ")
            ));
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        for path in dropped {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "yaml" || ext == "yml" {
                let proto_result = ProtocolConfig::load_from_path(&path);
                let project_result = ProjectConfig::load_from_path(&path);
                match (proto_result, project_result) {
                    (Ok(proto), Err(_)) => {
                        if !self
                            .guard_project_action(PendingProjectAction::LoadProtocol(path.clone()))
                        {
                            let status = format!(
                                "Loaded protocol: {}",
                                path.file_name().unwrap_or_default().to_string_lossy()
                            );
                            if self.apply_loaded_protocol(proto, Some(path.clone()), status) {
                                self.set_toast("Loaded binary protocol.yaml");
                            }
                        }
                    }
                    (Err(_), Ok(_)) => {
                        if !self
                            .guard_project_action(PendingProjectAction::LoadProject(path.clone()))
                        {
                            self.load_project_config(&path);
                        }
                    }
                    (Ok(_), Ok(_)) => {
                        self.set_toast(
                            "Ambiguous YAML: it parses as both a project and a binary protocol. Load it through the explicit Project button instead of drag-and-drop.",
                        );
                    }
                    (Err(proto_err), Err(project_err)) => {
                        self.set_toast(format!(
                            "YAML not loaded ({}). Protocol parse: {proto_err}; Project parse: {project_err}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                }
            } else {
                if !self.guard_project_action(PendingProjectAction::LoadElf(path.clone())) {
                    self.start_parse_elf_async(path);
                }
            }
        }
    }

    fn render_top_toolbar(&mut self, ui: &mut Ui) {
        // Row 1: Demo button, Probe / Target / SWD Speed / RTT / Poll Rate / ELF / Config / Export / Perfetto
        ui.horizontal_wrapped(|ui| {
            let demo_btn = egui::Button::new(
                RichText::new("▶ Try Demo: Virtual FOC Motor")
                    .strong()
                    .color(Color32::from_rgb(12, 18, 24)),
            )
            .fill(Color32::from_rgb(0, 224, 150));
            if ui.add(demo_btn).clicked()
                && !self.guard_project_action(PendingProjectAction::StartDemo)
            {
                self.start_demo_foc_motor();
            }

            ui.separator();

            // Probe selector (stores canonical selector string)
            let probe_label = match &self.probe_selection {
                ProbeSelection::MockFocMotor => "Mock FOC Motor".to_string(),
                ProbeSelection::HardwareProbe(sel) => self
                    .available_probes
                    .iter()
                    .find(|p| p.selector == *sel)
                    .map(|p| p.identifier.clone())
                    .unwrap_or_else(|| {
                        if sel.is_empty() {
                            "Auto Hardware Probe".into()
                        } else {
                            sel.clone()
                        }
                    }),
            };
            let previous_probe_selection = self.probe_selection.clone();
            egui::ComboBox::from_id_salt("probe_selector")
                .selected_text(format!("Probe: {probe_label}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.probe_selection,
                        ProbeSelection::MockFocMotor,
                        "Mock Probe (Virtual FOC Motor)",
                    );
                    for p in &self.available_probes {
                        ui.selectable_value(
                            &mut self.probe_selection,
                            ProbeSelection::HardwareProbe(p.selector.clone()),
                            format!("{} ({})", p.identifier, p.selector),
                        );
                    }
                });
            if self.probe_selection != previous_probe_selection {
                let desired = self.probe_selection.clone();
                if self.guard_project_action(PendingProjectAction::SwitchProbe(desired)) {
                    self.probe_selection = previous_probe_selection;
                } else {
                    self.on_probe_selection_changed();
                }
            }

            if self.pending_discovery.is_some() {
                ui.spinner();
                ui.weak("Scanning…")
                    .on_hover_text("Refreshing USB probes and serial ports in background");
            } else if ui
                .small_button("↻")
                .on_hover_text("Refresh USB Probes & Serial Ports (runs in background)")
                .clicked()
            {
                self.start_device_discovery();
            }

            if matches!(self.probe_selection, ProbeSelection::HardwareProbe(_)) {
                let hardware_connected =
                    matches!(self.probe_selection, ProbeSelection::HardwareProbe(_))
                        && self.io_worker.is_some();
                ui.add_enabled_ui(!hardware_connected, |ui| {
                    ui.label("Chip:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.target_chip).desired_width(115.0),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.swd_speed_khz)
                            .range(100..=24_000)
                            .speed(100)
                            .suffix(" kHz"),
                    )
                    .on_hover_text("SWD clock frequency");
                    ui.checkbox(&mut self.enable_rtt, "RTT")
                        .on_hover_text("Attach SEGGER RTT (Ch0 logs + Ch1 high-speed capture)");
                })
                .response
                .on_disabled_hover_text(
                    "Disconnect before changing the chip, SWD speed, or RTT setting so it can be applied on reconnect.",
                );
                if hardware_connected {
                    ui.weak("(disconnect to change target settings; auto-reconnect is active)");
                }
            }

            if ui
                .add(
                    egui::DragValue::new(&mut self.poll_rate_hz)
                        .range(50..=20_000)
                        .speed(50)
                        .suffix(" Hz"),
                )
                .on_hover_text("Target SWD polling frequency")
                .changed()
                && let Some(io) = &self.io_worker
            {
                io.send_cmd(ControlCmd::SetPollRateHz(self.poll_rate_hz));
            }

            let io_connected = self
                .io_worker
                .as_ref()
                .is_some_and(|worker| worker.stats_snapshot().connected);
            let is_connected = io_connected || self.serial_worker.is_some();
            if is_connected {
                if ui.button("⏹ Disconnect").clicked() {
                    self.disconnect();
                }
            } else if self.io_worker.is_some() {
                if ui
                    .button("⟳ Reconnect")
                    .on_hover_text("Retry the lost probe/target session now")
                    .clicked()
                {
                    self.connect_selected_transport();
                }
                if ui.button("⏹ Disconnect").clicked() {
                    self.disconnect();
                }
            } else if let Some(job) = &self.pending_hardware_connect {
                let label = job.label.clone();
                let cancelled = job.cancelled;
                ui.spinner();
                if cancelled {
                    ui.add_enabled(false, egui::Button::new("Connecting… cancelling"));
                } else if ui
                    .button("✖ Cancel connect")
                    .on_hover_text(format!("Connecting to {label} in the background"))
                    .clicked()
                {
                    self.cancel_inflight_hardware_connect();
                    self.set_toast("Cancelling connection attempt; probe will detach when the call returns…");
                }
            } else if ui.button("⚡ Connect").clicked() {
                self.connect_selected_transport();
            }

            ui.separator();

            if ui.button("📂 Load ELF").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("ELF Firmware", &["elf", "axf", "out"])
                    .pick_file()
                && !self.guard_project_action(PendingProjectAction::LoadElf(path.clone()))
            {
                self.start_parse_elf_async(path);
            }
            if let Some(job) = &self.pending_elf_load {
                ui.spinner();
                ui.weak(format!("Parsing {}…", job.label));
            }
            if ui
                .checkbox(&mut self.elf_auto_reload, "Auto-Reload")
                .on_hover_text(
                    "Watch .elf for rebuilds (250ms debounce) and remap addresses automatically",
                )
                .changed()
            {
                if self.elf_auto_reload {
                    let watch_path = self
                        .elf_watch_path
                        .clone()
                        .or_else(|| self.elf_path.clone());
                    if let Some(p) = watch_path {
                        match ElfHotReloader::watch(p, Duration::from_millis(250)) {
                            Ok(r) => self.elf_reloader = Some(r),
                            Err(e) => {
                                self.elf_reloader = None;
                                self.elf_auto_reload = false;
                                self.set_toast(format!("ELF hot-reload watcher error: {e}"));
                            }
                        }
                    } else {
                        self.set_toast("Load an ELF before enabling Auto-Reload.");
                    }
                } else {
                    self.elf_reloader = None;
                }
            }

            ui.separator();

            ui.menu_button("View", |ui| {
                ui.label("Text / UI scale");
                ui.horizontal(|ui| {
                    if ui.button("A−").on_hover_text("Decrease UI scale").clicked() {
                        self.ui_scale = (self.ui_scale - 0.1).clamp(0.75, 1.75);
                    }
                    ui.label(format!("{:.0}%", self.ui_scale * 100.0));
                    if ui.button("A+").on_hover_text("Increase UI scale").clicked() {
                        self.ui_scale = (self.ui_scale + 0.1).clamp(0.75, 1.75);
                    }
                    if ui.button("Reset").clicked() {
                        self.ui_scale = 1.0;
                    }
                });
                ui.checkbox(&mut self.high_contrast, "High contrast")
                    .on_hover_text("Brighter secondary text, borders and darker panels");
                if ui
                    .button("Reset layout")
                    .on_hover_text("Restore the default five-pane workbench")
                    .clicked()
                {
                    self.tile_tree = Some(create_default_tile_tree());
                }
                ui.separator();
                ui.weak("Plot navigation when hovered: ←/→ pan, +/− zoom, Home = Follow Live");
            });

            if ui
                .button("💾 Project")
                .on_hover_text("Save swdscope.yaml")
                .clicked()
            {
                self.save_project_config_dialog();
            }
            if ui
                .button("📁 Open")
                .on_hover_text("Load swdscope.yaml")
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("SwdScope Project", &["yaml", "yml"])
                    .pick_file()
            {
                let guarded = self
                    .guard_project_action(PendingProjectAction::LoadProject(path.clone()));
                if !guarded {
                    self.load_project_config(&path);
                }
            }
            if ui.button("⬇ CSV").clicked() {
                self.export_csv_dialog();
            }
            if ui
                .button(RichText::new("Open Perfetto ↗").color(Color32::from_rgb(56, 189, 248)))
                .clicked()
            {
                self.open_in_perfetto();
            }
        });

        ui.add_space(3.0);

        // Row 2: Run/Stop/Single + Step Test + Trigger Bar
        ui.horizontal_wrapped(|ui| {
            let paused = self.acquisition_paused;
            let has_active_acquisition = self
                .io_worker
                .as_ref()
                .is_some_and(|io| io.stats_snapshot().connected)
                || self.serial_worker.is_some();

            if ui
                .selectable_label(!paused && has_active_acquisition, "▶ RUN")
                .clicked()
            {
                self.scope_frozen_manual = false;
                self.acquisition_paused = false;
                self.sync_inflight_connect_preserve();
                let io_lost = self
                    .io_worker
                    .as_ref()
                    .is_some_and(|io| !io.stats_snapshot().connected);
                if io_lost {
                    self.connect_selected_transport();
                    self.acquisition_paused = false;
                } else if let Some(io) = &self.io_worker {
                    io.send_cmd(ControlCmd::Resume);
                } else if self.serial_worker.is_none() {
                    self.connect_selected_transport();
                }
                if let Some(pipe) = &self.pipeline_worker {
                    pipe.send_cmd(PipelineCmd::SetPaused(false));
                    pipe.send_cmd(PipelineCmd::RearmTrigger);
                }
            }
            if ui.selectable_label(paused, "⏸ STOP").clicked() {
                self.scope_frozen_manual = true;
                self.acquisition_paused = true;
                self.sync_inflight_connect_preserve();
                if let Some(io) = &self.io_worker {
                    io.send_cmd(ControlCmd::Pause);
                }
                if let Some(pipe) = &self.pipeline_worker {
                    pipe.send_cmd(PipelineCmd::SetPaused(true));
                }
            }
            if ui.button("⚡ SINGLE").clicked() {
                if self.trigger_cfg.source_path.is_none() {
                    self.trigger_cfg.source_path = self
                        .watched
                        .iter()
                        .find(|w| w.visible && !w.stale)
                        .or_else(|| self.watched.iter().find(|w| !w.stale))
                        .map(|w| w.var.canonical_path.clone())
                        .or_else(|| {
                            self.pipeline_worker.as_ref().and_then(|pipe| {
                                let st = pipe.state().read();
                                let mut names: Vec<&String> = st.dynamic_channels.keys().collect();
                                names.sort();
                                names.first().map(|n| (*n).clone())
                            })
                        });
                }
                if self.trigger_cfg.source_path.is_none() {
                    self.set_toast(
                        "SINGLE needs a trigger source: watch/connect a channel or load a protocol first.",
                    );
                } else {
                    // Explicit SINGLE is a fresh user trigger choice; never let a
                    // previously saved pending enabled/path overwrite it later.
                    self.pending_dynamic_trigger = None;
                    self.trigger_cfg.enabled = true;
                    self.trigger_cfg.mode = TriggerMode::Single;
                    self.scope_frozen_manual = false;
                    self.acquisition_paused = false;
                    self.sync_inflight_connect_preserve();
                    let io_lost = self
                        .io_worker
                        .as_ref()
                        .is_some_and(|io| !io.stats_snapshot().connected);
                    if io_lost {
                        self.connect_selected_transport();
                    } else if let Some(io) = &self.io_worker {
                        io.send_cmd(ControlCmd::Resume);
                    } else if self.serial_worker.is_none() {
                        self.connect_selected_transport();
                    }
                    if let Some(pipe) = &self.pipeline_worker {
                        pipe.send_cmd(PipelineCmd::SetPaused(false));
                    }
                    self.push_trigger_to_pipeline();
                }
            }
            let mock_session = matches!(self.probe_selection, ProbeSelection::MockFocMotor)
                && self.io_worker.is_some();
            if mock_session {
                if ui
                    .button("📈 Step 5A")
                    .on_hover_text(
                        "Trigger a 0A -> 5A torque current step response on Virtual FOC Motor",
                    )
                    .clicked()
                {
                    self.start_mock_five_amp_step();
                }
            } else if matches!(self.probe_selection, ProbeSelection::HardwareProbe(_)) {
                ui.add_enabled(false, egui::Button::new("📈 Step 5A"))
                    .on_disabled_hover_text(
                        "Demo-only shortcut. On hardware use MCP capture_waveform_stats(step_target_iq, step_variable) or write the target register via a matched ELF.",
                    );
            }
            if ui.button("🗑 Clear").clicked() {
                // Preserve dynamic trigger/FFT/XY selections before the
                // pipeline releases its dynamically discovered channels.
                self.remember_dynamic_bindings();
                if let Some(pipe) = &self.pipeline_worker {
                    let state = pipe.state();
                    let (owner_instance, current) = {
                        let st = state.read();
                        (st.instance_id, st.clear_generation)
                    };
                    let target = match self.pending_clear_generation {
                        Some((pending_owner, pending_target))
                            if pending_owner == owner_instance =>
                        {
                            pending_target.wrapping_add(1)
                        }
                        _ => current.wrapping_add(1),
                    };
                    self.pending_clear_generation = Some((owner_instance, target));
                    pipe.send_cmd(PipelineCmd::ClearBuffers);
                }
                self.trigger_downsample_cache.lock().take();
                self.reset_dynamic_only_bindings();
            }

            ui.separator();

            // Trigger controls
            let mut trig_changed = false;
            let mut trigger_choice_changed = false;
            let enabled_response = ui.checkbox(&mut self.trigger_cfg.enabled, "Trigger");
            // A checkbox toggle is always an explicit user choice; clicking it
            // cancels any pending trigger intent just like choosing a source.
            let enabled_changed = enabled_response.clicked() || enabled_response.changed();
            if enabled_changed {
                trig_changed = true;
                trigger_choice_changed = true;
            }

            egui::ComboBox::from_id_salt("trig_mode")
                .width(74.0)
                .selected_text(format!("{:?}", self.trigger_cfg.mode))
                .show_ui(ui, |ui| {
                    trig_changed |= ui
                        .selectable_value(&mut self.trigger_cfg.mode, TriggerMode::Auto, "Auto")
                        .changed();
                    trig_changed |= ui
                        .selectable_value(&mut self.trigger_cfg.mode, TriggerMode::Normal, "Normal")
                        .changed();
                    trig_changed |= ui
                        .selectable_value(&mut self.trigger_cfg.mode, TriggerMode::Single, "Single")
                        .changed();
                });

            let dynamic_trigger_opts: Vec<(String, VariableId)> = self
                .pipeline_worker
                .as_ref()
                .map(|pipe| {
                    let st = pipe.state().read();
                    let mut list: Vec<(String, VariableId)> = st
                        .dynamic_channels
                        .iter()
                        .map(|(name, id)| (name.clone(), *id))
                        .collect();
                    list.sort_by(|a, b| a.0.cmp(&b.0));
                    list
                })
                .unwrap_or_default();
            let cur_src_label = self
                .trigger_cfg
                .source_path
                .clone()
                .unwrap_or_else(|| "<source>".into());
            egui::ComboBox::from_id_salt("trig_source")
                .width(150.0)
                .selected_text(short_name(&cur_src_label))
                .show_ui(ui, |ui| {
                    for w in &self.watched {
                        let p = w.var.canonical_path.clone();
                        let label = w.alias.as_deref().unwrap_or(&p);
                        if ui
                            .selectable_label(
                                self.trigger_cfg.source_path.as_deref() == Some(p.as_str()),
                                label,
                            )
                            .clicked()
                        {
                            self.trigger_cfg.source_path = Some(p);
                            trig_changed = true;
                            trigger_choice_changed = true;
                        }
                    }
                    if !dynamic_trigger_opts.is_empty() {
                        ui.separator();
                        ui.weak("UART / Protocol channels");
                        for (name, _) in &dynamic_trigger_opts {
                            let label = format!("proto:{name}");
                            if ui
                                .selectable_label(
                                    self.trigger_cfg.source_path.as_deref() == Some(name.as_str()),
                                    label,
                                )
                                .clicked()
                            {
                                self.trigger_cfg.source_path = Some(name.clone());
                                trig_changed = true;
                                trigger_choice_changed = true;
                            }
                        }
                    }
                });
            if trigger_choice_changed {
                self.pending_dynamic_trigger = None;
            }

            egui::ComboBox::from_id_salt("trig_cond")
                .width(86.0)
                .selected_text(condition_label(self.trigger_cfg.condition))
                .show_ui(ui, |ui| {
                    for cond in [
                        TriggerCondition::Rising,
                        TriggerCondition::Falling,
                        TriggerCondition::Either,
                        TriggerCondition::WindowEnter,
                        TriggerCondition::WindowExit,
                    ] {
                        trig_changed |= ui
                            .selectable_value(
                                &mut self.trigger_cfg.condition,
                                cond,
                                condition_label(cond),
                            )
                            .changed();
                    }
                });

            ui.label("Lvl:");
            trig_changed |= ui
                .add(
                    egui::DragValue::new(&mut self.trigger_cfg.level)
                        .range(-1_000_000.0..=1_000_000.0)
                        .speed(0.05)
                        .max_decimals(3),
                )
                .changed();

            let mut pre_pct = (self.trigger_cfg.pre_trigger_ratio * 100.0).round() as i32;
            ui.label("Pre:");
            if ui
                .add(egui::DragValue::new(&mut pre_pct).range(5..=90).suffix("%"))
                .changed()
            {
                self.trigger_cfg.pre_trigger_ratio = pre_pct as f64 / 100.0;
                trig_changed = true;
            }

            ui.label("Window:");
            trig_changed |= ui
                .add(
                    egui::DragValue::new(&mut self.trigger_cfg.window_seconds)
                        .range(0.001..=60.0)
                        .speed(0.01)
                        .max_decimals(3)
                        .suffix("s"),
                )
                .changed();
            let is_window_cond = matches!(
                self.trigger_cfg.condition,
                TriggerCondition::WindowEnter | TriggerCondition::WindowExit
            );
            if is_window_cond {
                ui.label("Band:");
                trig_changed |= ui
                    .add(
                        egui::DragValue::new(&mut self.trigger_cfg.window_band)
                            .range(0.0..=1_000_000.0)
                            .speed(0.05)
                            .max_decimals(3),
                    )
                    .changed();
            }
            ui.label("Hyst:");
            trig_changed |= ui
                .add(
                    egui::DragValue::new(&mut self.trigger_cfg.hysteresis)
                        .range(0.0..=1_000_000.0)
                        .speed(0.01)
                        .max_decimals(3),
                )
                .changed();

            if trig_changed && self.trigger_cfg.enabled && self.trigger_cfg.source_path.is_none()
            {
                self.trigger_cfg.source_path = self
                    .watched
                    .iter()
                    .find(|w| !w.stale)
                    .map(|w| w.var.canonical_path.clone());
            }
            if trig_changed {
                // Any explicit trigger edit supersedes a deferred dynamic
                // trigger intent; the old path/enabled state must not arm itself
                // later when that channel appears.
                self.pending_dynamic_trigger = None;
                self.push_trigger_to_pipeline();
            }

            // Live trigger state pill
            if self.trigger_cfg.enabled
                && let Some(pipe) = &self.pipeline_worker
            {
                let st = pipe.state().read().trigger_state;
                let col = match st {
                    TriggerState::Frozen => Color32::from_rgb(255, 196, 61),
                    TriggerState::Triggered | TriggerState::PostFilling => {
                        Color32::from_rgb(0, 224, 150)
                    }
                    TriggerState::AutoRoll => Color32::from_rgb(56, 189, 248),
                    _ => Color32::from_rgb(148, 163, 184),
                };
                ui.colored_label(col, RichText::new(format!("[{}]", st.label())).strong());
            }
        });
    }

    fn render_status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(io) = &self.io_worker {
                let s = io.stats_snapshot();
                let dot_color = if !s.connected {
                    Color32::from_rgb(248, 113, 113)
                } else if !s.paused {
                    Color32::from_rgb(0, 224, 150)
                } else {
                    Color32::from_rgb(255, 196, 61)
                };
                let state_txt = if !s.connected && s.reconnecting {
                    "Reconnecting…"
                } else if !s.connected {
                    "Connection Lost"
                } else if s.paused {
                    "Paused"
                } else {
                    "Connected"
                };
                ui.colored_label(
                    dot_color,
                    format!(
                        "● {state_txt} ({}, {:.1} MHz)",
                        s.probe_name,
                        s.swd_speed_khz as f64 / 1000.0
                    ),
                );
                ui.separator();
                ui.label(format!(
                    "Coalesced: {} vars → {} chunk{}",
                    s.watched_vars,
                    s.coalesced_chunks,
                    if s.coalesced_chunks == 1 { "" } else { "s" }
                ));
                ui.separator();
                ui.label(format!("Rate: {:.2} kHz", s.sample_rate_hz / 1000.0));
                ui.separator();
                ui.label(format!(
                    "Writes: {} | Drop: {}",
                    s.write_count, s.dropped_packets
                ));
                let diag = io.diagnostics_snapshot();
                let aux_dropped = diag
                    .aux_dropped_logs
                    .saturating_add(diag.aux_dropped_traces)
                    .saturating_add(diag.aux_dropped_sdk_chunks);
                if aux_dropped > 0
                    || diag.dropped_samples > 0
                    || diag.write_superseded > 0
                    || diag.write_rejected_queue_full > 0
                {
                    ui.separator();
                    ui.colored_label(
                        Color32::from_rgb(255, 196, 61),
                        format!("Dropped aux/samples: {aux_dropped}/{}", diag.dropped_samples),
                    )
                    .on_hover_text(format!(
                        "Attempted samples {} | delivered {} | dropped {}\nAux dropped: logs {}, traces {}, SDK chunks {} ({} bytes)\nWrites superseded {} | queue-full rejects {} | paused rejects {} | reconnecting rejects {} | control drops {}",
                        diag.attempted_samples,
                        diag.delivered_samples,
                        diag.dropped_samples,
                        diag.aux_dropped_logs,
                        diag.aux_dropped_traces,
                        diag.aux_dropped_sdk_chunks,
                        diag.aux_dropped_sdk_bytes,
                        diag.write_superseded,
                        diag.write_rejected_queue_full,
                        diag.write_rejected_paused,
                        diag.write_rejected_reconnecting,
                        diag.control_dropped,
                    ));
                }
                if let Some(err) = s.last_error {
                    ui.separator();
                    ui.colored_label(Color32::from_rgb(248, 113, 113), format!("Err: {err}"));
                }
            } else if self.serial_worker.is_some() {
                let (status_text, status_color) = if self.acquisition_paused {
                    ("⏸ UART Paused", Color32::from_rgb(255, 196, 61))
                } else {
                    ("● UART Connected", Color32::from_rgb(56, 189, 248))
                };
                ui.colored_label(
                    status_color,
                    format!(
                        "{status_text} ({} @ {} baud)",
                        self.selected_serial_port, self.serial_baudrate,
                    ),
                );
            } else if let Some(job) = &self.pending_hardware_connect {
                ui.spinner();
                ui.colored_label(
                    Color32::from_rgb(255, 196, 61),
                    if job.cancelled {
                        format!("◌ Cancelling connection to {}…", job.label)
                    } else {
                        format!("◌ Connecting in background to {}…", job.label)
                    },
                );
            } else {
                ui.colored_label(
                    Color32::from_rgb(148, 163, 184),
                    "○ Disconnected — click 'Try Demo', connect an SWD probe, or open UART",
                );
            }

            if let Some(notice) = &self.rtt_safety_notice {
                ui.separator();
                ui.colored_label(Color32::from_rgb(248, 113, 113), notice);
            }

            ui.separator();
            ui.label(&self.elf_status_banner);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{:.0} FPS", self.smoothed_fps));
                if !self.notices.is_empty() {
                    ui.menu_button(format!("Notices ({})", self.notices.len()), |ui| {
                        for (notice, at) in self.notices.iter().rev().take(12) {
                            ui.label(format!("{:.1}s ago  {notice}", at.elapsed().as_secs_f64()));
                        }
                    });
                }
            });
        });
    }

    // ---- Panel 1: ELF Symbol Explorer ----
    fn render_symbol_explorer(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label("🔍");
            ui.add(
                egui::TextEdit::singleline(&mut self.symbol_filter)
                    .hint_text("Filter symbols (e.g. i_q, kp, flags)...")
                    .desired_width(ui.available_width()),
            );
        });
        ui.separator();

        if self.symbol_table.roots.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.label("Drop a .elf binary here");
                ui.label("or click 'Try Demo: Virtual FOC Motor'");
            });
            return;
        }

        let filter = self.symbol_filter.trim().to_ascii_lowercase();
        let mut to_toggle: Vec<WatchVariable> = Vec::new();
        let table = Arc::clone(&self.symbol_table);

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !filter.is_empty() {
                    let matches = table.filter_scalars(&filter, 200);
                    for var in matches {
                        let mut checked = self.is_watched(&var.canonical_path);
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut checked, "Watch")
                                .on_hover_text(format!("Watch {}", var.canonical_path))
                                .changed()
                            {
                                to_toggle.push(var.clone());
                            }
                            ui.label(&var.canonical_path);
                            ui.weak(format!("({})", var.value_type.type_label()));
                            if var.read_only {
                                ui.colored_label(Color32::from_rgb(148, 163, 184), "🔒");
                            }
                        });
                    }
                } else {
                    let mut rows_left = 400usize;
                    for root in &table.roots {
                        if rows_left == 0 {
                            break;
                        }
                        self.render_symbol_node(ui, root, &mut to_toggle, &mut rows_left);
                    }
                    if rows_left == 0 {
                        ui.weak(
                            "Symbol tree preview capped at 400 visible rows; type a filter to find any symbol.",
                        );
                    }
                }
            });

        for var in to_toggle {
            self.toggle_watched_var(var);
        }
    }

    fn render_symbol_node(
        &mut self,
        ui: &mut Ui,
        node: &SymbolNode,
        to_toggle: &mut Vec<WatchVariable>,
        rows_left: &mut usize,
    ) {
        if *rows_left == 0 {
            return;
        }
        *rows_left = rows_left.saturating_sub(1);
        match &node.kind {
            SymbolNodeKind::Scalar(var) => {
                let mut checked = self.is_watched(&var.canonical_path);
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut checked, "Watch")
                        .on_hover_text(format!("Watch {}", var.canonical_path))
                        .changed()
                    {
                        to_toggle.push(var.clone());
                    }
                    ui.label(&node.name);
                    ui.weak(format!("({})", node.type_name));
                    if var.enum_variants.is_some() {
                        ui.colored_label(Color32::from_rgb(167, 139, 250), "enum");
                    }
                    if var.value_type.is_bitfield() {
                        ui.colored_label(Color32::from_rgb(255, 196, 61), "⚡bf");
                    }
                    if var.read_only {
                        ui.colored_label(Color32::from_rgb(148, 163, 184), "🔒RO");
                    }
                });
            }
            SymbolNodeKind::Struct { children } => {
                let header = format!("{}  ({})", node.name, node.type_name);
                egui::CollapsingHeader::new(header)
                    .id_salt(&node.canonical_path)
                    .default_open(node.name == "g_motor_ctrl")
                    .show(ui, |ui| {
                        for child in children {
                            self.render_symbol_node(ui, child, to_toggle, rows_left);
                        }
                    });
            }
            SymbolNodeKind::Array(desc) => {
                let header = format!("{}[{}]  ({})", node.name, desc.len, desc.element_type_name);
                egui::CollapsingHeader::new(header)
                    .id_salt(&node.canonical_path)
                    .default_open(desc.len <= 4)
                    .show(ui, |ui| {
                        const PAGE_SIZE: usize = 64;
                        let page = *self.array_pages.get(&desc.canonical_path).unwrap_or(&0);
                        let start = page * PAGE_SIZE;
                        let end = (start + PAGE_SIZE).min(desc.len);

                        if desc.len > PAGE_SIZE {
                            ui.horizontal(|ui| {
                                if ui.small_button("◀").clicked() && page > 0 {
                                    self.array_pages
                                        .insert(desc.canonical_path.clone(), page - 1);
                                }
                                ui.weak(format!("[{start}..{end}) / {}", desc.len));
                                if ui.small_button("▶").clicked() && end < desc.len {
                                    self.array_pages
                                        .insert(desc.canonical_path.clone(), page + 1);
                                }
                                let jump_str = self
                                    .array_jump_inputs
                                    .entry(desc.canonical_path.clone())
                                    .or_default();
                                ui.add(
                                    egui::TextEdit::singleline(jump_str)
                                        .hint_text("idx")
                                        .desired_width(48.0),
                                );
                                if ui.small_button("Go").clicked()
                                    && let Ok(idx) = jump_str.trim().parse::<usize>()
                                    && idx < desc.len
                                {
                                    self.array_pages
                                        .insert(desc.canonical_path.clone(), idx / PAGE_SIZE);
                                }
                            });
                        }

                        for elem in desc.materialize_page(start, PAGE_SIZE) {
                            self.render_symbol_node(ui, &elem, to_toggle, rows_left);
                        }
                    });
            }
        }
    }

    // ---- Panel 2: Oscilloscope Plot (egui_plot + LTTB + Dual Cursors + XY) ----
    fn render_oscilloscope(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.scope_mode,
                ScopeViewMode::TimeDomain,
                "Time Domain",
            );
            ui.selectable_value(
                &mut self.scope_mode,
                ScopeViewMode::XyLissajous,
                "XY Lissajous",
            );

            ui.separator();

            let dynamic_xy_opts: Vec<(String, VariableId)> = self
                .pipeline_worker
                .as_ref()
                .map(|pipe| {
                    let st = pipe.state().read();
                    let mut list: Vec<(String, VariableId)> = st
                        .dynamic_channels
                        .iter()
                        .map(|(name, id)| (name.clone(), *id))
                        .collect();
                    list.sort_by(|a, b| a.0.cmp(&b.0));
                    list
                })
                .unwrap_or_default();
            if self.scope_mode == ScopeViewMode::TimeDomain {
                ui.label("Window:");
                for &(secs, lbl) in &[
                    (0.1, "100ms"),
                    (0.5, "500ms"),
                    (2.0, "2s"),
                    (5.0, "5s"),
                    (10.0, "10s"),
                ] {
                    if ui
                        .selectable_label((self.timebase_s - secs).abs() < 1e-6, lbl)
                        .clicked()
                    {
                        self.timebase_s = secs;
                    }
                }
                ui.separator();
                ui.checkbox(&mut self.cursors_enabled, "Cursors (Δt / Δy)");
                let mut follow_checked = self.plot_auto_follow && !self.scope_frozen_manual;
                let follow_response = ui
                    .add_enabled_ui(!self.acquisition_paused, |ui| {
                        ui.checkbox(&mut follow_checked, "Follow Live")
                            .on_hover_text("Auto-scroll the time window; dragging or zooming turns this off so your view stays put")
                    })
                    .inner
                    .on_disabled_hover_text(
                        "Acquisition is paused — click ▶ RUN to resume live scrolling; checking this box alone cannot unpause the pipeline.",
                    );
                if follow_response.changed() && !self.acquisition_paused {
                    self.plot_auto_follow = follow_checked;
                    self.scope_frozen_manual = !follow_checked;
                }
            } else {
                ui.label("X:");
                let x_lbl = self.var_label_by_id(self.xy_x_var);
                let mut xy_x_changed = false;
                egui::ComboBox::from_id_salt("xy_x")
                    .selected_text(x_lbl)
                    .show_ui(ui, |ui| {
                        // Any actual click (including `<none>` when the value is
                        // already None) is an explicit user choice and cancels
                        // the remembered pending selector. Never react to
                        // non-clicked automatic value synchronisation.
                        xy_x_changed |= selector_none_option(
                            ui,
                            &mut self.xy_x_var,
                            &mut self.pending_xy_x_source,
                        )
                        .clicked();
                        for w in &self.watched {
                            if w.stale {
                                continue;
                            }
                            xy_x_changed |= ui
                                .selectable_value(
                                    &mut self.xy_x_var,
                                    Some(w.id),
                                    w.alias.as_deref().unwrap_or(&w.var.canonical_path),
                                )
                                .clicked();
                        }
                        if !dynamic_xy_opts.is_empty() {
                            ui.separator();
                            for (name, id) in &dynamic_xy_opts {
                                xy_x_changed |= ui
                                    .selectable_value(
                                        &mut self.xy_x_var,
                                        Some(*id),
                                        format!("proto:{name}"),
                                    )
                                    .clicked();
                            }
                        }
                    });
                clear_pending_on_user_change(&mut self.pending_xy_x_source, xy_x_changed);
                ui.label("Y:");
                let y_lbl = self.var_label_by_id(self.xy_y_var);
                let mut xy_y_changed = false;
                egui::ComboBox::from_id_salt("xy_y")
                    .selected_text(y_lbl)
                    .show_ui(ui, |ui| {
                        xy_y_changed |= selector_none_option(
                            ui,
                            &mut self.xy_y_var,
                            &mut self.pending_xy_y_source,
                        )
                        .clicked();
                        for w in &self.watched {
                            if w.stale {
                                continue;
                            }
                            xy_y_changed |= ui
                                .selectable_value(
                                    &mut self.xy_y_var,
                                    Some(w.id),
                                    w.alias.as_deref().unwrap_or(&w.var.canonical_path),
                                )
                                .clicked();
                        }
                        if !dynamic_xy_opts.is_empty() {
                            ui.separator();
                            for (name, id) in &dynamic_xy_opts {
                                xy_y_changed |= ui
                                    .selectable_value(
                                        &mut self.xy_y_var,
                                        Some(*id),
                                        format!("proto:{name}"),
                                    )
                                    .clicked();
                            }
                        }
                    });
                clear_pending_on_user_change(&mut self.pending_xy_y_source, xy_y_changed);
            }
        });

        let Some(pipe) = &self.pipeline_worker else {
            ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.heading("SwdScope Digital Oscilloscope");
                ui.label(
                    "Click 'Try Demo: Virtual FOC Motor' in the top bar for instant 2kHz waveforms, or open a UART port.",
                );
            });
            return;
        };

        let plot_width_px = ui.available_width().max(200.0) as usize;
        let max_lttb_pts = (plot_width_px * 2).clamp(400, 4096);

        let state_guard = pipe.state().read();

        if self.scope_mode == ScopeViewMode::XyLissajous {
            let mut xy_pts: Vec<[f64; 2]> = Vec::new();
            if let (Some(xid), Some(yid)) = (self.xy_x_var, self.xy_y_var)
                && let (Some(xb), Some(yb)) = (
                    state_guard.store.channel(xid),
                    state_guard.store.channel(yid),
                )
            {
                let (ts, xs) = xb.extract_recent(2000);
                xy_pts.reserve(ts.len());
                for (&t, &x) in ts.iter().zip(xs.iter()) {
                    if let Some(y) = yb.sample_at_time(t) {
                        xy_pts.push([x, y]);
                    }
                }
            }
            drop(state_guard);

            Plot::new("swdscope_xy_plot")
                .data_aspect(1.0)
                .legend(Legend::default())
                .show(ui, |plot_ui| {
                    plot_ui.line(
                        Line::new("XY Lissajous", PlotPoints::new(xy_pts))
                            .color(Color32::from_rgb(0, 224, 150))
                            .width(1.6),
                    );
                });
            return;
        }

        // Determine whether to display aligned Trigger Snapshot or live rolling LTTB window
        let use_trigger_snapshot = self.trigger_cfg.enabled
            && state_guard.trigger_state != TriggerState::AutoRoll
            && state_guard.trigger_snapshot.is_some();
        let trigger_truncated = use_trigger_snapshot
            && state_guard
                .trigger_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.truncated);

        let latest_t = state_guard.store.latest_time_s();
        let live_end = latest_t;
        let live_start = (live_end - self.timebase_s).max(0.0);
        let follow_live = self.plot_auto_follow
            && !self.scope_frozen_manual
            && !use_trigger_snapshot
            && live_end > 0.0;
        // When not following, query data for the actual frozen viewport rather than the
        // moving live window, so panned/zoomed waveforms remain visible.
        let (t_start, t_end) = if !use_trigger_snapshot && !follow_live {
            self.plot_view_range
                .filter(|(a, b)| a.is_finite() && b.is_finite() && b > a)
                .unwrap_or((live_start, live_end))
        } else {
            (live_start, live_end)
        };

        // Compute exact cursor coordinates & yA/yB/Δy in BOTH Trigger Snapshot and Time Domain modes!
        let (cursor_a_x, cursor_b_x) = if self.cursors_enabled {
            let pre_dur = self.trigger_cfg.window_seconds.max(1e-3)
                * self.trigger_cfg.pre_trigger_ratio.clamp(0.05, 0.90);
            let post_dur = self.trigger_cfg.window_seconds.max(1e-3) - pre_dur;

            let (ca, cb) = if use_trigger_snapshot {
                self.cursor_a_trig_s = self.cursor_a_trig_s.clamp(-pre_dur, post_dur);
                self.cursor_b_trig_s = self.cursor_b_trig_s.clamp(-pre_dur, post_dur);
                (self.cursor_a_trig_s, self.cursor_b_trig_s)
            } else {
                (
                    (t_end + self.cursor_a_offset_s).max(t_start),
                    (t_end + self.cursor_b_offset_s).max(t_start),
                )
            };

            let dt = (cb - ca).abs();
            let freq_str = if dt > 1e-6 {
                format!("{:.1} Hz", 1.0 / dt)
            } else {
                "∞".into()
            };

            let primary_var_id = self
                .watched
                .iter()
                .find(|w| w.visible && !w.stale)
                .map(|w| w.id);
            let primary_dy = primary_var_id.and_then(|vid| {
                if use_trigger_snapshot {
                    let pts = state_guard.trigger_snapshot.as_ref()?.channels.get(&vid)?;
                    let ya = interpolate_points(pts, ca)?;
                    let yb = interpolate_points(pts, cb)?;
                    Some((ya, yb, yb - ya))
                } else {
                    let buf = state_guard.store.channel(vid)?;
                    let ya = buf.sample_at_time(ca)?;
                    let yb = buf.sample_at_time(cb)?;
                    Some((ya, yb, yb - ya))
                }
            });

            ui.horizontal_wrapped(|ui| {
                ui.colored_label(Color32::from_rgb(56, 189, 248), "Cursor A:");
                if use_trigger_snapshot {
                    ui.add(
                        egui::DragValue::new(&mut self.cursor_a_trig_s)
                            .speed(0.002)
                            .range(-pre_dur..=post_dur)
                            .suffix(" s"),
                    );
                } else {
                    ui.add(
                        egui::DragValue::new(&mut self.cursor_a_offset_s)
                            .speed(0.01)
                            .range(-self.timebase_s..=0.0)
                            .suffix(" s"),
                    );
                }
                ui.colored_label(Color32::from_rgb(244, 114, 182), "Cursor B:");
                if use_trigger_snapshot {
                    ui.add(
                        egui::DragValue::new(&mut self.cursor_b_trig_s)
                            .speed(0.002)
                            .range(-pre_dur..=post_dur)
                            .suffix(" s"),
                    );
                } else {
                    ui.add(
                        egui::DragValue::new(&mut self.cursor_b_offset_s)
                            .speed(0.01)
                            .range(-self.timebase_s..=0.0)
                            .suffix(" s"),
                    );
                }
                ui.separator();
                ui.strong(format!("Δt = {:.2} ms ({freq_str})", dt * 1000.0));
                if let Some((ya, yb, dy)) = primary_dy {
                    ui.separator();
                    ui.strong(format!("yA={ya:.3}  yB={yb:.3}  Δy={dy:+.3}"));
                }
            });
            (Some(ca), Some(cb))
        } else {
            (None, None)
        };

        // Collect LTTB series while holding read lock briefly, then release before GPU draw
        let mut series: Vec<(String, Color32, Vec<[f64; 2]>)> = Vec::new();
        if use_trigger_snapshot {
            if let Some(snap) = &state_guard.trigger_snapshot {
                let mut cache = self.trigger_downsample_cache.lock();
                let trigger_time_bits = snap.trigger_time_s.to_bits();
                let stale = cache.as_ref().is_none_or(|(seq, time_bits, max, _)| {
                    *seq != snap.capture_seq
                        || *time_bits != trigger_time_bits
                        || *max != max_lttb_pts
                });
                if stale {
                    let mut reduced = HashMap::with_capacity(snap.channels.len());
                    for (&id, pts) in &snap.channels {
                        // Snapshot points are [relative_time_s, value]; reduce each
                        // channel to the same pixel-derived budget as the live view.
                        let reduced_pts = if pts.len() <= max_lttb_pts {
                            pts.clone()
                        } else {
                            let ts: Vec<f64> = pts.iter().map(|p| p[0]).collect();
                            let ys: Vec<f64> = pts.iter().map(|p| p[1]).collect();
                            swdscope_timeseries::lttb_downsample_slices(&ts, &ys, max_lttb_pts)
                        };
                        reduced.insert(id, reduced_pts);
                    }
                    *cache = Some((snap.capture_seq, trigger_time_bits, max_lttb_pts, reduced));
                }
                let reduced = &cache.as_ref().expect("cache populated above").3;
                for w in &self.watched {
                    if !w.visible || w.stale {
                        continue;
                    }
                    if let Some(pts) = reduced.get(&w.id) {
                        let name = w
                            .alias
                            .clone()
                            .unwrap_or_else(|| w.var.canonical_path.clone());
                        series.push((name, color32_from_rgb(w.color), pts.clone()));
                    }
                }
                let mut dyn_list: Vec<(String, VariableId)> = state_guard
                    .dynamic_channels
                    .iter()
                    .map(|(name, &id)| (name.clone(), id))
                    .collect();
                dyn_list.sort_by(|a, b| a.0.cmp(&b.0));
                for (i, (dyn_name, dyn_id)) in dyn_list.iter().enumerate() {
                    if let Some(pts) = reduced.get(dyn_id) {
                        let col = color32_from_rgb(trace_color(self.watched.len() + i));
                        series.push((format!("proto:{dyn_name}"), col, pts.clone()));
                    }
                }
            }
        } else {
            for w in &self.watched {
                if !w.visible || w.stale {
                    continue;
                }
                let pts = state_guard.query_lttb(w.id, t_start, t_end, max_lttb_pts);
                let name = w
                    .alias
                    .clone()
                    .unwrap_or_else(|| w.var.canonical_path.clone());
                series.push((name, color32_from_rgb(w.color), pts));
            }
            let mut dyn_list: Vec<(String, VariableId)> = state_guard
                .dynamic_channels
                .iter()
                .map(|(name, &id)| (name.clone(), id))
                .collect();
            dyn_list.sort_by(|a, b| a.0.cmp(&b.0));
            for (i, (dyn_name, dyn_id)) in dyn_list.iter().enumerate() {
                let pts = state_guard.query_lttb(*dyn_id, t_start, t_end, max_lttb_pts);
                if !pts.is_empty() {
                    let col = color32_from_rgb(trace_color(self.watched.len() + i));
                    series.push((format!("proto:{dyn_name}"), col, pts));
                }
            }
        }
        drop(state_guard);
        if trigger_truncated {
            ui.colored_label(
                Color32::from_rgb(255, 196, 61),
                "⚠ Trigger capture hit its memory bound; oldest window samples were dropped.",
            );
        }

        let x_label = if use_trigger_snapshot {
            "Relative Time from Trigger (s)"
        } else {
            "Time (s)"
        };

        let mut plot = Plot::new("swdscope_main_plot")
            .x_axis_label(x_label)
            .legend(Legend::default())
            .allow_drag(true)
            .allow_zoom(true);

        if follow_live {
            plot = plot.include_x(t_start).include_x(t_end);
        }

        let plot_response = plot.show(ui, |plot_ui| {
            if follow_live {
                // egui_plot remembers manual pan/zoom in its own `auto_bounds` memory;
                // re-enabling Follow Live must explicitly reset it.
                plot_ui.set_auto_bounds([true, true]);
            } else if !use_trigger_snapshot {
                plot_ui.set_auto_bounds([false, false]);
                if t_end > t_start {
                    plot_ui.set_plot_bounds_x(t_start..=t_end);
                }
            }
            for (name, color, pts) in series {
                plot_ui.line(
                    Line::new(name, PlotPoints::new(pts))
                        .color(color)
                        .width(1.7),
                );
            }
            if self.trigger_cfg.enabled {
                plot_ui.hline(
                    HLine::new("Trigger Level", self.trigger_cfg.level)
                        .color(Color32::from_rgb(255, 196, 61))
                        .style(egui_plot::LineStyle::Dashed { length: 8.0 }),
                );
                if use_trigger_snapshot {
                    plot_ui.vline(
                        VLine::new("t=0 Trigger", 0.0)
                            .color(Color32::from_rgb(255, 196, 61))
                            .width(1.2),
                    );
                }
            }
            if let (Some(ca), Some(cb)) = (cursor_a_x, cursor_b_x) {
                plot_ui.vline(
                    VLine::new("Cursor A", ca)
                        .color(Color32::from_rgb(56, 189, 248))
                        .style(egui_plot::LineStyle::Dashed { length: 5.0 }),
                );
                plot_ui.vline(
                    VLine::new("Cursor B", cb)
                        .color(Color32::from_rgb(244, 114, 182))
                        .style(egui_plot::LineStyle::Dashed { length: 5.0 }),
                );
            }
        });
        let mut keyboard_nav_changed = false;
        if !use_trigger_snapshot
            && plot_response.response.hovered()
            && !ui.ctx().text_edit_focused()
        {
            let (left, right, zoom_in, zoom_out, follow_key) = ui.input(|input| {
                if !plot_keyboard_nav_allowed(&input.modifiers) {
                    return (false, false, false, false, false);
                }
                (
                    input.key_pressed(egui::Key::ArrowLeft),
                    input.key_pressed(egui::Key::ArrowRight),
                    input.key_pressed(egui::Key::Plus),
                    input.key_pressed(egui::Key::Minus),
                    input.key_pressed(egui::Key::Home),
                )
            });
            if !self.acquisition_paused && follow_key {
                self.plot_auto_follow = true;
                self.scope_frozen_manual = false;
                self.plot_view_range = None;
                keyboard_nav_changed = true;
            } else if !self.acquisition_paused && (left || right || zoom_in || zoom_out) {
                let bounds = plot_response.transform.bounds().range_x();
                let (lo, hi) = (*bounds.start(), *bounds.end());
                let span = hi - lo;
                if lo.is_finite() && hi.is_finite() && span > 0.0 {
                    let factor = if zoom_in {
                        0.8
                    } else if zoom_out {
                        1.25
                    } else {
                        1.0
                    };
                    let new_span = (span * factor).clamp(1e-6, 1e9);
                    let center = (lo + hi) * 0.5;
                    let mut new_lo = center - new_span * 0.5;
                    let mut new_hi = center + new_span * 0.5;
                    if left {
                        new_lo -= new_span * 0.1;
                        new_hi -= new_span * 0.1;
                    }
                    if right {
                        new_lo += new_span * 0.1;
                        new_hi += new_span * 0.1;
                    }
                    self.plot_view_range = Some((new_lo, new_hi));
                    self.plot_auto_follow = false;
                    self.scope_frozen_manual = true;
                    keyboard_nav_changed = true;
                }
            }
        }
        let user_changed_viewport = plot_response.response.dragged()
            || (plot_response.response.hovered()
                && ui
                    .input(|i| i.zoom_delta() != 1.0 || i.smooth_scroll_delta != egui::Vec2::ZERO));
        if user_changed_viewport {
            self.plot_auto_follow = false;
        }
        if !use_trigger_snapshot && !keyboard_nav_changed {
            let range = plot_response.transform.bounds().range_x();
            let (lo, hi) = (*range.start(), *range.end());
            if lo.is_finite() && hi.is_finite() && hi > lo {
                self.plot_view_range = Some((lo, hi));
            }
        }
    }

    // ---- Panel 3: Watch & Live Tuning ----
    fn render_watch_and_tuner(&mut self, ui: &mut Ui) {
        if self.watched.is_empty() {
            ui.label("Check variables in the ELF Symbols tree to watch & live-tune them.");
            return;
        }

        let latest_vals: HashMap<VariableId, (f64, Option<ScalarValue>)> =
            if let Some(pipe) = &self.pipeline_worker {
                let st = pipe.state().read();
                self.watched
                    .iter()
                    .filter(|w| !w.stale)
                    .filter_map(|w| {
                        let (_, y) = st.store.channel(w.id)?.latest()?;
                        let raw = st.store.latest_raw(w.id);
                        Some((w.id, (y, raw)))
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        let tune_regions = self.effective_memory_regions();
        let has_io = self
            .io_worker
            .as_ref()
            .is_some_and(|worker| worker.stats_snapshot().connected);
        let mut writes_to_send: Vec<PendingLiveWrite> = Vec::new();
        let mut write_errors: Vec<String> = Vec::new();
        let mut remove_idx: Option<usize> = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (idx, entry) in self.watched.iter_mut().enumerate() {
                    let (live_val, live_raw) = latest_vals
                        .get(&entry.id)
                        .copied()
                        .unwrap_or((entry.tune_draft, None));

                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut entry.visible, "Visible");
                        let dot_col = color32_from_rgb(entry.color);
                        ui.colored_label(dot_col, "●");

                        let title = entry.alias.as_deref().unwrap_or(&entry.var.canonical_path);
                        ui.strong(title).on_hover_text(format!(
                            "{} @ 0x{:08X} ({})",
                            entry.var.canonical_path,
                            entry.var.address,
                            entry.var.value_type.type_label()
                        ));

                        let formatted = match live_raw {
                            Some(raw) => raw.format_display(
                                entry.var.enum_variants.as_deref().map(Vec::as_slice),
                            ),
                            None => format!("{live_val:.3}"),
                        };
                        let unit = entry.var.unit.as_deref().unwrap_or("");
                        ui.monospace(format!("{formatted} {unit}"));

                        ui.separator();

                        if entry.stale {
                            ui.colored_label(Color32::from_rgb(248, 113, 113), "⚠ Missing in ELF")
                                .on_hover_text(
                                    "Symbol not found after ELF hot-reload; polling & writes disabled for safety.",
                                );
                        } else if entry.var.read_only {
                            ui.colored_label(Color32::from_rgb(148, 163, 184), "🔒 RO");
                        } else {
                            let writable_region = is_write_permitted(
                                entry.var.address,
                                entry.var.value_type.byte_size(),
                                &tune_regions,
                            );
                            let safe_tune_region = is_safe_sram_region(
                                entry.var.address,
                                entry.var.value_type.byte_size(),
                                &tune_regions,
                            );
                            if !writable_region {
                                ui.colored_label(
                                    Color32::from_rgb(148, 163, 184),
                                    "🔒 Memory protected",
                                );
                            } else if !safe_tune_region {
                                ui.colored_label(
                                    Color32::from_rgb(248, 113, 113),
                                    if entry.var.value_type.is_bitfield() {
                                        "🚫 Unsafe bitfield"
                                    } else {
                                        "🚫 Unsafe/MMIO"
                                    },
                                )
                                .on_hover_text(
                                    "Online tuning is only enabled for verified safe SRAM, never MMIO/peripheral space.",
                                );
                            } else if !has_io {
                                ui.colored_label(Color32::from_rgb(148, 163, 184), "Offline");
                            } else if self.acquisition_paused {
                                ui.colored_label(
                                    Color32::from_rgb(255, 196, 61),
                                    "⏸ Paused — writes disabled",
                                )
                                .on_hover_text(
                                    "STOP pauses acquisition and rejects live-tuning writes; press RUN to resume before changing values.",
                                );
                            }
                            let bounds_valid = entry.tune_min.is_finite()
                                && entry.tune_max.is_finite()
                                && entry.tune_min < entry.tune_max;
                            let step_valid = entry.tune_step.is_none_or(|s| s.is_finite() && s > 0.0);
                            if !bounds_valid {
                                ui.colored_label(
                                    Color32::from_rgb(248, 113, 113),
                                    "Invalid tuning bounds (min must be less than max)",
                                );
                            }
                            if !step_valid {
                                ui.colored_label(
                                    Color32::from_rgb(248, 113, 113),
                                    "Invalid tuning step (must be a positive finite number)",
                                );
                            }
                            let allowed_range = (entry.tune_range_explicit && bounds_valid)
                                .then_some((entry.tune_min, entry.tune_max));
                            let can_tune =
                                has_io
                                    && !self.acquisition_paused
                                    && writable_region
                                    && safe_tune_region
                                    && bounds_valid
                                    && step_valid;
                            ui.add_enabled_ui(can_tune, |ui| {
                                if let Some(variants) = &entry.var.enum_variants {
                                    let cur_i64 = live_raw.and_then(ScalarValue::try_as_i64);
                                    let cur_name = variants
                                        .iter()
                                        .find(|(v, _)| Some(*v) == cur_i64)
                                        .map(|(_, n)| n.as_str())
                                        .unwrap_or("Unknown");
                                    egui::ComboBox::from_id_salt(("enum_tune", entry.id.0))
                                        .selected_text(cur_name)
                                        .show_ui(ui, |ui| {
                                            for (val, name) in variants.iter() {
                                                if ui
                                                    .selectable_label(Some(*val) == cur_i64, name)
                                                    .clicked()
                                                {
                                                    writes_to_send.push((
                                                        entry.id,
                                                        entry.var.clone(),
                                                        ScalarValue::Signed(*val),
                                                        allowed_range,
                                                    ));
                                                }
                                            }
                                        });
                                } else if entry.var.value_type == ScalarSpec::Bool {
                                    let mut b = live_val != 0.0;
                                    if ui.checkbox(&mut b, "On").changed() {
                                        writes_to_send.push((
                                            entry.id,
                                            entry.var.clone(),
                                            ScalarValue::Bool(b),
                                            allowed_range,
                                        ));
                                    }
                                } else if uses_exact_integer_editor(&entry.var) {
                                    let spec = entry.var.value_type;
                                    ui.label("Exact integer:");
                                    let response = ui.add(
                                        egui::TextEdit::singleline(&mut entry.tune_exact_text)
                                            .desired_width(170.0)
                                            .hint_text(match spec {
                                                ScalarSpec::U64 => "0 ..= 18446744073709551615",
                                                _ => "-9223372036854775808 ..= 9223372036854775807",
                                            })
                                            .font(egui::TextStyle::Monospace),
                                    );
                                    let enter = response.has_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    let apply_clicked = ui
                                        .small_button("Apply")
                                        .on_hover_text(
                                            "Parse the full decimal integer without f64 rounding and send it as U64/I64",
                                        )
                                        .clicked();
                                    if response.changed() {
                                        entry.tune_exact_dirty = true;
                                        entry.tune_exact_error = None;
                                    }
                                    let submitted = response.lost_focus() || enter || apply_clicked;
                                    if submitted && (entry.tune_exact_dirty || apply_clicked) {
                                        match apply_exact_integer_input(
                                            spec,
                                            &mut entry.tune_exact_text,
                                            &mut entry.tune_exact_dirty,
                                            &mut entry.tune_exact_error,
                                            allowed_range,
                                        ) {
                                            Ok(typed) => {
                                                let transport_range =
                                                    exact_transport_allowed_range(typed, allowed_range);
                                                entry.last_tune_sent_at = Some(Instant::now());
                                                entry.last_tune_sent_value = Some(typed.as_f64());
                                                entry.tune_draft = typed.as_f64();
                                                writes_to_send.push((
                                                    entry.id,
                                                    entry.var.clone(),
                                                    typed,
                                                    transport_range,
                                                ));
                                            }
                                            Err(e) => {
                                                write_errors.push(format!(
                                                    "{} = '{}': {e}",
                                                    entry.var.canonical_path,
                                                    entry.tune_exact_text.trim()
                                                ));
                                                // Keep focus on the rejected input;
                                                // applying with a click otherwise moves
                                                // focus to the Apply button.
                                                response.request_focus();
                                            }
                                        }
                                    } else if !response.has_focus()
                                        && !entry.tune_exact_dirty
                                        && !submitted
                                        && !entry.last_tune_sent_at.is_some_and(|at| {
                                            at.elapsed() < Duration::from_millis(750)
                                        })
                                        && let Some(text) =
                                            exact_integer_live_text(spec, live_raw)
                                    {
                                        entry.tune_exact_text = text;
                                    }
                                    if let Some(err) = &entry.tune_exact_error {
                                        ui.colored_label(
                                            Color32::from_rgb(248, 113, 113),
                                            format!("Invalid exact integer: {err}"),
                                        );
                                    }
                                } else {
                                    if entry.var.value_type.is_bitfield() {
                                        ui.colored_label(
                                            Color32::from_rgb(255, 196, 61),
                                            "⚡ RMW",
                                        )
                                        .on_hover_text(
                                            "Bitfield write on verified SRAM uses non-atomic Read-Modify-Write while the MCU runs (disable interrupts/cache hazards); MMIO/peripheral RMW is refused.",
                                        );
                                    }
                                    let mut slider = egui::Slider::new(
                                        &mut entry.tune_draft,
                                        entry.tune_min..=entry.tune_max,
                                    )
                                    .clamping(egui::SliderClamping::Edits)
                                    .max_decimals(3);
                                    if let Some(step) = entry.tune_step {
                                        slider = slider.step_by(step);
                                    }
                                    let slider_resp = ui.add(slider);
                                    let mut numeric = egui::DragValue::new(&mut entry.tune_draft)
                                        .speed(entry.tune_step.unwrap_or(0.01).abs().max(1e-6))
                                        .max_decimals(9);
                                    if let Some((lo, hi)) = allowed_range {
                                        numeric = numeric.range(lo..=hi);
                                    }
                                    let numeric_resp = ui.add(numeric);
                                    let edited = slider_resp.changed() || numeric_resp.changed();
                                    let released = slider_resp.drag_stopped()
                                        || numeric_resp.drag_stopped()
                                        || (!slider_resp.dragged()
                                            && !numeric_resp.dragged()
                                            && edited);
                                    let throttled = entry.last_tune_sent_at.is_some_and(|at| {
                                        at.elapsed() < Duration::from_millis(80)
                                    });
                                    let should_send = if edited {
                                        released || !throttled
                                    } else {
                                        released
                                            && entry.last_tune_sent_value != Some(entry.tune_draft)
                                    };
                                    if should_send {
                                        let draft = entry.tune_draft;
                                        if !draft.is_finite() {
                                            write_errors.push(format!(
                                                "{} = {draft}: value is not finite",
                                                entry.var.canonical_path
                                            ));
                                            entry.tune_draft = live_val;
                                        } else if let Some((lo, hi)) = allowed_range
                                            && (draft < lo || draft > hi)
                                        {
                                            write_errors.push(format!(
                                                "{} = {draft}: outside allowed tuning range {lo}..={hi}",
                                                entry.var.canonical_path
                                            ));
                                            entry.tune_draft = live_val;
                                        } else if is_wide_integer_spec(entry.var.value_type)
                                            && draft.abs() > MAX_EXACT_INTEGER_F64
                                        {
                                            write_errors.push(format!(
                                                "{} = {draft}: a scaled 64-bit integer above 2^53 cannot be represented exactly; use identity scaling (scale 1, offset 0) with the exact integer editor",
                                                entry.var.canonical_path
                                            ));
                                            entry.tune_draft = live_val;
                                        } else {
                                            match entry
                                                .var
                                                .value_type
                                                .try_from_f64(entry.var.unapply_scaling(draft))
                                            {
                                                Ok(typed) => {
                                                    entry.last_tune_sent_at = Some(Instant::now());
                                                    entry.last_tune_sent_value = Some(draft);
                                                    writes_to_send.push((
                                                        entry.id,
                                                        entry.var.clone(),
                                                        ScalarValue::Float(
                                                            entry.var
                                                                .apply_scaling(typed.as_f64()),
                                                        ),
                                                        allowed_range,
                                                    ));
                                                }
                                                Err(e) => write_errors.push(format!(
                                                    "{} = {draft}: {e}",
                                                    entry.var.canonical_path
                                                )),
                                            }
                                        }
                                    } else if !slider_resp.dragged()
                                        && !numeric_resp.dragged()
                                        && !slider_resp.has_focus()
                                        && !numeric_resp.has_focus()
                                    {
                                        entry.tune_draft = live_val;
                                    }
                                }
                            });
                        }

                        if ui.small_button("✕").on_hover_text("Remove watch").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                    let mut reset_bounds = false;
                    let mut bounds_edited = false;
                    let mut step_edited = false;
                    egui::CollapsingHeader::new("Bounds & step")
                        .id_salt(("tune_bounds", entry.id.0))
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Min");
                                bounds_edited |= ui
                                    .add(
                                        egui::DragValue::new(&mut entry.tune_min)
                                            .speed(0.01)
                                            .max_decimals(9),
                                    )
                                    .changed();
                                ui.label("Max");
                                bounds_edited |= ui
                                    .add(
                                        egui::DragValue::new(&mut entry.tune_max)
                                            .speed(0.01)
                                            .max_decimals(9),
                                    )
                                    .changed();
                                ui.checkbox(
                                    &mut entry.tune_range_explicit,
                                    "Enforce limits on write",
                                )
                                .on_hover_text(
                                    "Automatic slider bounds are convenience only. Check this to reject values outside Min..Max, or let strict variable type validation govern the full range.",
                                );
                                if ui.small_button("Auto range").clicked() {
                                    reset_bounds = true;
                                }
                            });
                            ui.horizontal_wrapped(|ui| {
                                let mut use_step = entry.tune_step.is_some();
                                if ui.checkbox(&mut use_step, "Custom step").changed() {
                                    entry.tune_step = use_step.then_some(1.0);
                                    step_edited = true;
                                }
                                if let Some(step) = &mut entry.tune_step {
                                    step_edited |= ui
                                        .add(
                                            egui::DragValue::new(step)
                                                .speed(0.001)
                                                .range(1e-9..=1e12),
                                        )
                                        .changed();
                                }
                            });
                        });
                    if bounds_edited {
                        entry.tune_range_explicit = true;
                    }
                    if bounds_edited || step_edited {
                        entry.last_tune_sent_at = None;
                        entry.last_tune_sent_value = None;
                    }
                    if reset_bounds {
                        let (lo, hi) = default_tune_slider_range(entry.var.value_type);
                        entry.tune_min = lo;
                        entry.tune_max = hi;
                        entry.tune_range_explicit = false;
                        entry.tune_exact_text = "0".into();
                        entry.tune_exact_dirty = false;
                        entry.tune_exact_error = None;
                        entry.last_tune_sent_at = None;
                        entry.last_tune_sent_value = None;
                    }
                }
            });

        for (id, var, val, allowed_range) in writes_to_send {
            self.send_live_write(id, &var, val, allowed_range);
        }
        if let Some(err) = write_errors.first() {
            self.set_toast(format!(
                "写值被拒绝（{} 个错误）：{err}",
                write_errors.len()
            ));
        }
        if let Some(i) = remove_idx {
            self.remove_watched_at(i);
        }
    }

    // ---- Panel 4: FFT Spectrum ----
    fn render_fft_spectrum(&mut self, ui: &mut Ui) {
        if let Some(id) = self.fft_source_var
            && self.watched.iter().any(|w| w.id == id && w.stale)
        {
            self.fft_source_var = self.watched.iter().find(|w| !w.stale).map(|w| w.id);
        }
        let mut dyn_channels: Vec<(String, VariableId)> = self
            .pipeline_worker
            .as_ref()
            .map(|p| {
                p.state()
                    .read()
                    .dynamic_channels
                    .iter()
                    .map(|(k, &v)| (k.clone(), v))
                    .collect()
            })
            .unwrap_or_default();
        dyn_channels.sort_by(|a, b| a.0.cmp(&b.0));

        ui.horizontal_wrapped(|ui| {
            let src_label = self.var_label_by_id(self.fft_source_var);
            let mut fft_selection_changed = false;
            egui::ComboBox::from_id_salt("fft_src")
                .width(120.0)
                .selected_text(src_label)
                .show_ui(ui, |ui| {
                    // User click semantics (not `.changed()`): clicking `<none>`
                    // when the value is already None must still cancel pending.
                    fft_selection_changed |= selector_none_option(
                        ui,
                        &mut self.fft_source_var,
                        &mut self.pending_fft_source,
                    )
                    .clicked();
                    for w in &self.watched {
                        if w.stale {
                            continue;
                        }
                        fft_selection_changed |= ui
                            .selectable_value(
                                &mut self.fft_source_var,
                                Some(w.id),
                                w.alias.as_deref().unwrap_or(&w.var.canonical_path),
                            )
                            .clicked();
                    }
                    for (name, id) in &dyn_channels {
                        fft_selection_changed |= ui
                            .selectable_value(
                                &mut self.fft_source_var,
                                Some(*id),
                                format!("proto:{name}"),
                            )
                            .clicked();
                    }
                });
            // An explicit FFT selection (static, dynamic, or cancel/none) is the
            // user's new intent and invalidates any earlier pending selector.
            clear_pending_on_user_change(&mut self.pending_fft_source, fft_selection_changed);

            egui::ComboBox::from_id_salt("fft_win")
                .width(80.0)
                .selected_text(self.fft_window.label())
                .show_ui(ui, |ui| {
                    for w in [
                        WindowFunction::Hann,
                        WindowFunction::Hamming,
                        WindowFunction::Blackman,
                        WindowFunction::Rectangular,
                    ] {
                        ui.selectable_value(&mut self.fft_window, w, w.label());
                    }
                });

            ui.checkbox(&mut self.fft_db_scale, "dB");
            ui.checkbox(&mut self.fft_remove_dc, "-DC");
        });

        let Some(pipe) = &self.pipeline_worker else {
            ui.weak("Start Demo, connect a probe, or open UART to view live FFT.");
            return;
        };
        let Some(src_id) = self.fft_source_var else {
            ui.weak("Select a channel for FFT analysis.");
            return;
        };

        let samples = {
            let st = pipe.state().read();
            st.store.channel(src_id).map(|cb| cb.extract_recent(2048))
        };

        let Some((ts, ys)) = samples else {
            ui.weak("Waiting for samples...");
            return;
        };

        let Some(spec) = compute_fft_spectrum(&ts, &ys, self.fft_window, self.fft_remove_dc) else {
            if ts.len() < 16 {
                ui.weak("Collecting FFT window (>=16 samples)...");
            } else if let Some(quality) = check_fft_sampling(&ts)
                && quality.non_uniform
            {
                ui.colored_label(
                    Color32::from_rgb(255, 196, 61),
                    format!(
                        "⚠ FFT paused: sample spacing is too irregular (robust ratio {:.2}×). Frequency would be misleading; reduce poll jitter/dropouts or inspect the time-domain waveform.",
                        quality.spacing_ratio
                    ),
                );
            } else {
                ui.weak("FFT unavailable for the current samples.");
            }
            return;
        };

        ui.horizontal(|ui| {
            ui.colored_label(
                Color32::from_rgb(0, 224, 150),
                format!(
                    "Peak: {:.1} Hz (mag {:.4}) | Fs estimate: {:.0} Hz",
                    spec.peak_freq_hz, spec.peak_magnitude, spec.sample_rate_hz
                ),
            );
        });
        if spec.non_uniform {
            ui.colored_label(
                Color32::from_rgb(255, 196, 61),
                format!(
                    "⚠ Elevated sample-spacing irregularity (robust ratio {:.2}×): FFT still treats samples as a regular grid; frequency/magnitude are approximate and should not be used as a precision measurement.",
                    spec.spacing_ratio
                ),
            );
        }

        let pts: Vec<[f64; 2]> = spec
            .freqs_hz
            .iter()
            .zip(if self.fft_db_scale {
                spec.magnitudes_db.iter()
            } else {
                spec.magnitudes.iter()
            })
            .map(|(&f, &m)| [f, m])
            .collect();

        Plot::new("swdscope_fft_plot")
            .x_axis_label("Frequency (Hz)")
            .y_axis_label(if self.fft_db_scale { "dB" } else { "Magnitude" })
            .show(ui, |plot_ui| {
                plot_ui.line(
                    Line::new("FFT", PlotPoints::new(pts))
                        .color(Color32::from_rgb(56, 189, 248))
                        .fill(if self.fft_db_scale { -100.0 } else { 0.0 })
                        .width(1.5),
                );
            });
    }

    // ---- Panel 5: Terminal / Hex Frame Inspector / RTOS Trace ----
    fn render_uart_controls(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            if self.serial_worker.is_some() {
                ui.label(format!(
                    "UART active: {} @ {} baud (close to change)",
                    self.selected_serial_port, self.serial_baudrate
                ));
                if ui.small_button("⏹ Close UART").clicked() {
                    // Tear down serial worker AND its standalone pipeline together.
                    self.remember_dynamic_bindings();
                    self.disconnect();
                    self.transport_is_serial = false;
                    self.set_toast("Closed UART port and acquisition pipeline");
                }
            } else {
                egui::ComboBox::from_id_salt("uart_port_sel")
                    .width(150.0)
                    .selected_text(if self.selected_serial_port.is_empty() {
                        "UART: <none>".into()
                    } else {
                        self.selected_serial_port.clone()
                    })
                    .show_ui(ui, |ui| {
                        for p in &self.available_serial {
                            ui.selectable_value(&mut self.selected_serial_port, p.clone(), p);
                        }
                    });
                if let Some(proto) = &self.loaded_protocol {
                    ui.label(format!("{} baud (from protocol)", proto.transport.baudrate))
                        .on_hover_text(
                            "The loaded binary protocol is the single authority for UART baudrate.",
                        );
                } else {
                    ui.add(
                        egui::DragValue::new(&mut self.serial_baudrate)
                            .range(300..=4_000_000)
                            .speed(1000)
                            .suffix(" baud"),
                    );
                }
                if !self.selected_serial_port.is_empty()
                    && ui.small_button("⚡ Open UART").clicked()
                {
                    let port = self.selected_serial_port.clone();
                    let baud = self.serial_baudrate;
                    self.open_uart_port(&port, baud);
                } else if self.selected_serial_port.is_empty() {
                    ui.weak("No serial ports found (click ↻ in the top bar after plugging in).");
                }
            }
            if self.loaded_protocol.is_some() {
                ui.separator();
                if ui
                    .small_button("Unload protocol (Text mode)")
                    .on_hover_text("Stop treating UART bytes as binary YAML frames and parse Teleplot/CSV/log text again")
                    .clicked()
                    && !self.guard_project_action(PendingProjectAction::UnloadProtocol)
                {
                    self.unload_loaded_protocol();
                }
            }
        });
    }

    fn render_terminal_inspector(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.bottom_tab, BottomTab::Logs, "RTT / UART Logs");
            ui.selectable_value(
                &mut self.bottom_tab,
                BottomTab::HexFrames,
                "Hex Frame Inspector (YAML)",
            );
            ui.selectable_value(
                &mut self.bottom_tab,
                BottomTab::RtosTrace,
                "RTOS Trace (Perfetto)",
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Open Perfetto ↗").clicked() {
                    self.open_in_perfetto();
                }
                if ui.small_button("Save .pftrace").clicked() {
                    self.save_pftrace_dialog();
                }
            });
        });
        ui.separator();

        match self.bottom_tab {
            BottomTab::Logs => {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Filter:");
                    ui.add(egui::TextEdit::singleline(&mut self.log_filter).desired_width(140.0));
                    ui.separator();
                    ui.label("Test Teleplot:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.teleplot_test_input)
                            .desired_width(150.0),
                    );
                    if ui.small_button("Send").clicked() {
                        self.ensure_standalone_pipeline();
                        if let Some(pipe) = &self.pipeline_worker {
                            let mut bytes = self.teleplot_test_input.as_bytes().to_vec();
                            bytes.push(b'\n');
                            pipe.send_cmd(PipelineCmd::InjectTextBytes {
                                source: "Manual".into(),
                                bytes,
                            });
                        }
                    }
                    if ui.small_button("Clear").clicked()
                        && let Some(pipe) = &self.pipeline_worker
                    {
                        pipe.send_cmd(PipelineCmd::ClearLogs);
                    }
                    if ui.small_button("Export logs").clicked() {
                        self.export_logs_dialog();
                    }
                });
                self.render_uart_controls(ui);

                if let Some(pipe) = &self.pipeline_worker {
                    let filter = self.log_filter.trim().to_ascii_lowercase();
                    let revision = pipe.state().read().logs_revision;
                    let cache_fresh = self
                        .log_view_cache
                        .as_ref()
                        .is_some_and(|cache| cache.revision == revision && cache.filter == filter);
                    if !cache_fresh {
                        let mut snapshot = {
                            let st = pipe.state().read();
                            const MAX_PREVIEW_LINES: usize = 150;
                            const MAX_SEARCH_BYTES_PER_REFRESH: usize = 2 * 1024 * 1024;
                            let mut previews = Vec::new();
                            let mut matched = 0usize;
                            let mut scanned_bytes = 0usize;
                            let mut search_truncated = false;
                            for line in st.logs.iter().rev() {
                                if filter.is_empty() {
                                    matched = st.logs.len();
                                } else {
                                    if scanned_bytes >= MAX_SEARCH_BYTES_PER_REFRESH {
                                        search_truncated = true;
                                        break;
                                    }
                                    scanned_bytes = scanned_bytes.saturating_add(line.text.len());
                                    if !contains_ascii_case_insensitive(&line.text, &filter) {
                                        continue;
                                    }
                                    matched += 1;
                                }
                                if previews.len() < MAX_PREVIEW_LINES {
                                    let preview: String = line.text.chars().take(1024).collect();
                                    let suffix = if preview.len() < line.text.len() {
                                        format!(
                                            " … [preview truncated; {} bytes total]",
                                            line.text.len()
                                        )
                                    } else {
                                        String::new()
                                    };
                                    previews.push(format!(
                                        "[{:07.3}] [{}] {preview}{suffix}",
                                        line.timestamp_s, line.source
                                    ));
                                }
                                if filter.is_empty() && previews.len() >= MAX_PREVIEW_LINES {
                                    break;
                                }
                            }
                            LogViewSnapshot {
                                revision: st.logs_revision,
                                filter: filter.clone(),
                                previews,
                                matched,
                                total: st.logs.len(),
                                dropped: st.logs_dropped_total,
                                search_truncated,
                            }
                        };
                        // The ring may have advanced between the revision probe and
                        // the snapshot read; key by the revision actually rendered.
                        snapshot.filter = filter;
                        self.log_view_cache = Some(snapshot);
                    }
                    let view = self
                        .log_view_cache
                        .as_ref()
                        .expect("log view cache populated above");
                    if view.dropped > 0 || view.matched > 150 || view.search_truncated {
                        let search_note = if view.search_truncated {
                            " Filter search was capped at the latest 2 MiB of log text; narrow the filter or clear logs."
                        } else {
                            ""
                        };
                        ui.colored_label(
                            Color32::from_rgb(255, 196, 61),
                            format!(
                                "Log window: retaining latest {} lines; {} older lines were evicted; showing latest {}/{} matched lines.{search_note} Export/record to a file for full history.",
                                view.total,
                                view.dropped,
                                view.previews.len(),
                                view.matched
                            ),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for preview in view.previews.iter().rev() {
                                ui.monospace(preview);
                            }
                        });
                }
            }
            BottomTab::HexFrames => {
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("📂 Load protocol.yaml").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Protocol YAML", &["yaml", "yml"])
                            .pick_file()
                        && !self
                            .guard_project_action(PendingProjectAction::LoadProtocol(path.clone()))
                    {
                        self.load_protocol_from_path(&path);
                    }
                    if ui.small_button("⚡ Inject Test Binary Frame").clicked() {
                        self.ensure_standalone_pipeline();
                        if self.loaded_protocol.is_none() {
                            let default_proto_yaml = r#"
framing:
  mode: magic_header
  sync_bytes: [0xAA, 0x55]
  endian: little
  crc:
    algorithm: crc16_ccitt
fields:
  - name: timestamp_us
    type: u32
    role: device_timestamp
  - name: motor_iq
    type: i16
    scale: 0.001
  - name: bus_voltage
    type: u16
    scale: 0.01
"#;
                            if let Ok(proto) = ProtocolConfig::from_yaml_str(default_proto_yaml) {
                                self.protocol_status =
                                    "Built-in Example Protocol (0xAA 0x55 + CRC16)".into();
                                if let Some(pipe) = &self.pipeline_worker {
                                    pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(
                                        proto.clone(),
                                    )));
                                }
                                self.loaded_protocol = Some(proto);
                                self.reset_dynamic_only_bindings();
                            }
                        }
                        if let (Some(proto), Some(pipe)) =
                            (&self.loaded_protocol, &self.pipeline_worker)
                            && let Ok(dec) = BinaryFrameDecoder::new(proto.clone())
                        {
                            // Monotonic synthetic device timeline for repeated manual injections.
                            let next_us =
                                (self.manual_inject_latest_s * 1e6).round() as u64 + 1_000;
                            let now_us = next_us as f64;
                            self.manual_inject_latest_s = now_us * 1e-6;
                            let vals: Vec<f64> = proto
                                .fields
                                .iter()
                                .enumerate()
                                .map(|(i, f)| {
                                    if f.role == swdscope_protocol::FieldRole::DeviceTimestamp {
                                        now_us
                                    } else {
                                        (now_us * 1e-5 + i as f64).sin() * 3.0 + 2.0
                                    }
                                })
                                .collect();
                            if let Ok(frame_bytes) = dec.encode_frame(&vals) {
                                pipe.send_cmd(PipelineCmd::InjectBinaryBytes(frame_bytes));
                            }
                        }
                    }
                    ui.weak(&self.protocol_status);
                    ui.separator();
                    self.render_uart_controls(ui);
                });

                if let Some(pipe) = &self.pipeline_worker {
                    let st = pipe.state().read();
                    // Build bounded display previews while holding the read lock instead
                    // of cloning up to 60 full 16 KiB frames every repaint.
                    let frames: Vec<String> = st
                        .raw_frames
                        .iter()
                        .rev()
                        .take(60)
                        .map(|f| {
                            let hex = format_hex_preview(&f.bytes);
                            let tail = if f.bytes.len() > 128 {
                                format!(" … (+{} bytes)", f.bytes.len() - 128)
                            } else {
                                String::new()
                            };
                            let badge = if f.crc_ok { "CRC✓" } else { "CRC✗" };
                            format!(
                                "[{:07.3}] {badge} [{hex}{tail}]  →  {}",
                                f.timestamp_s, f.summary
                            )
                        })
                        .collect();
                    let ok_cnt = st.protocol_frames_ok;
                    let err_cnt = st.protocol_crc_errors;
                    let framing_cnt = st.protocol_framing_errors;
                    let discarded = st.protocol_bytes_discarded;
                    let raw_total = st.raw_frames.len();
                    let raw_dropped = st.raw_frames_dropped_total;
                    drop(st);

                    ui.weak(format!(
                        "Frames OK: {ok_cnt} | CRC Errors: {err_cnt} | Framing Errors: {framing_cnt} | Discarded: {discarded} bytes | Retained frames: {raw_total} (older evicted: {raw_dropped})"
                    ));
                    if raw_dropped > 0 {
                        ui.colored_label(
                            Color32::from_rgb(255, 196, 61),
                            format!(
                                "Raw-frame ring keeps the latest {} frames; showing the latest {}. {raw_dropped} older frames were evicted.",
                                raw_total,
                                frames.len().min(60)
                            ),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for preview in frames {
                                ui.monospace(preview);
                            }
                        });
                }
            }
            BottomTab::RtosTrace => {
                if let Some(pipe) = &self.pipeline_worker {
                    let st = pipe.state().read();
                    let total = st.trace_events.len();
                    let sdk_packets = st.sdk_packets_ok;
                    let sdk_crc = st.sdk_crc_errors;
                    let sdk_drops = st.sdk_seq_drops;
                    let evicted = st.trace_events_dropped_total;
                    let sample: Vec<_> = st.trace_events.iter().rev().take(40).cloned().collect();
                    drop(st);
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "Retained {total} RTOS/ISR trace events (ready for Perfetto .pftrace)"
                        ));
                        if ui.small_button("Clear").clicked() {
                            pipe.send_cmd(PipelineCmd::ClearTraces);
                        }
                    });
                    ui.weak(format!(
                        "RTT Ch1 SDK: {sdk_packets} packets | {sdk_crc} CRC errors | {sdk_drops} sequence drops"
                    ));
                    if evicted > 0 {
                        ui.colored_label(
                            Color32::from_rgb(255, 196, 61),
                            format!(
                                "Trace history is bounded: oldest {evicted} events were evicted; export is a rolling window, not a complete recording."
                            ),
                        );
                    }
                    if total > sample.len() {
                        ui.weak(format!(
                            "Showing the latest {} of {total} retained events.",
                            sample.len()
                        ));
                    }
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for ev in sample {
                                ui.monospace(format!(
                                    "{:>12} ns | {:<20} | {:<10?} | {} {}",
                                    ev.timestamp_ns,
                                    ev.track_name,
                                    ev.kind,
                                    ev.name,
                                    ev.value.map(|v| format!("= {v:.3}")).unwrap_or_default()
                                ));
                            }
                        });
                }
            }
        }
    }

    fn var_label_by_id(&self, id: Option<VariableId>) -> String {
        let Some(vid) = id else {
            return "<select>".into();
        };
        if let Some(w) = self.watched.iter().find(|w| w.id == vid) {
            return w
                .alias
                .clone()
                .unwrap_or_else(|| short_name(&w.var.canonical_path));
        }
        if let Some(pipe) = &self.pipeline_worker {
            let st = pipe.state().read();
            if let Some((name, _)) = st.dynamic_channels.iter().find(|(_, v)| **v == vid) {
                return format!("proto:{name}");
            }
        }
        "<select>".into()
    }
}

struct WorkbenchBehavior<'a> {
    app: &'a mut SwdScopeApp,
}

impl egui_tiles::Behavior<WorkbenchPane> for WorkbenchBehavior<'_> {
    fn tab_title_for_pane(&mut self, pane: &WorkbenchPane) -> egui::WidgetText {
        pane.title().into()
    }

    fn pane_ui(
        &mut self,
        ui: &mut Ui,
        _tile_id: egui_tiles::TileId,
        pane: &mut WorkbenchPane,
    ) -> egui_tiles::UiResponse {
        egui::Frame::NONE
            .inner_margin(6.0)
            .show(ui, |ui| match pane {
                WorkbenchPane::SymbolExplorer => self.app.render_symbol_explorer(ui),
                WorkbenchPane::Oscilloscope => self.app.render_oscilloscope(ui),
                WorkbenchPane::WatchAndTuner => self.app.render_watch_and_tuner(ui),
                WorkbenchPane::FftSpectrum => self.app.render_fft_spectrum(ui),
                WorkbenchPane::TerminalInspector => self.app.render_terminal_inspector(ui),
            });
        egui_tiles::UiResponse::None
    }
}

impl eframe::App for SwdScopeApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.intercept_close_request(ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let prefs = AccessibilityPrefs {
            ui_scale: self.ui_scale,
            high_contrast: self.high_contrast,
        }
        .sanitized();
        eframe::set_value(storage, ACCESSIBILITY_PREFS_KEY, &prefs);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_accessibility_preferences(&ctx);
        self.render_exit_confirmation(&ctx);
        if self.project_dirty.confirmation_open {
            // Freeze the entire background UI while the confirmation is open.
            // A plain egui::Window/Modal only blocks pointer hits after its
            // backdrop has been registered; skipping all background widgets
            // also removes stale keyboard focus and AccessKit nodes, and defers
            // asynchronous ELF/hot-reload results until the user decides.
            ctx.request_repaint();
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame_instant).as_secs_f64();
        self.last_frame_instant = now;
        if dt > 1e-4 && dt < 1.0 {
            let inst_fps = 1.0 / dt;
            self.smoothed_fps = self.smoothed_fps * 0.9 + inst_fps * 0.1;
        }

        self.handle_dropped_files(&ctx);
        self.poll_device_discovery();
        self.poll_pending_elf_load();
        self.poll_elf_hot_reload();
        self.poll_serial_worker();
        self.poll_hardware_connect();
        self.sync_pending_bindings();
        let export_results = {
            let mut queue = self.export_status.lock();
            std::mem::take(&mut *queue)
        };
        for result in export_results {
            match result {
                Ok((path, rows)) => {
                    self.set_toast(format!(
                        "Exported {rows} CSV rows (best-effort live snapshot) to {path}"
                    ));
                }
                Err(err) => self.set_toast(err),
            }
        }
        let log_export_results = {
            let mut queue = self.log_export_status.lock();
            std::mem::take(&mut *queue)
        };
        for result in log_export_results {
            match result {
                Ok(message) => self.set_toast(message),
                Err(error) => self.set_toast(format!("Log export error: {error}")),
            }
        }
        let write_feedback = self
            .io_worker
            .as_ref()
            .map(TransportWorkerHandle::take_write_feedback)
            .unwrap_or_default();
        let failed_writes: Vec<_> = write_feedback.iter().filter(|f| !f.ok).collect();
        if let Some(failed) = failed_writes.last() {
            self.set_toast(format!(
                "{} of {} write(s) failed; latest: {}: {}",
                failed_writes.len(),
                write_feedback.len(),
                failed.canonical_path,
                failed.message
            ));
        } else if let Some(ok) = write_feedback.last()
            && ok.applied_value.is_some()
        {
            self.set_toast(ok.message.clone());
        }

        egui::Panel::top("swdscope_toolbar")
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(6.0))
            .show(ui, |ui| {
                self.render_top_toolbar(ui);
            });

        egui::Panel::bottom("swdscope_status_bar")
            .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(5.0))
            .show(ui, |ui| {
                self.render_status_bar(ui);
            });

        if self.show_welcome_banner && self.io_worker.is_none() && self.serial_worker.is_none() {
            egui::Panel::top("swdscope_welcome_banner").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        Color32::from_rgb(0, 224, 150),
                        RichText::new(
                            "Welcome to SwdScope — 100% Open-Source SWD Oscilloscope & Live PID Tuner",
                        )
                        .strong(),
                    );
                    ui.label(
                        "No board plugged in right now? Click 'Try Demo: Virtual FOC Motor' above or drag-and-drop any .elf file!",
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            self.show_welcome_banner = false;
                        }
                    });
                });
            });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(2.0))
            .show(ui, |ui| {
                if let Some(mut tree) = self.tile_tree.take() {
                    let mut behavior = WorkbenchBehavior { app: self };
                    tree.ui(&mut behavior, ui);
                    self.tile_tree = Some(tree);
                }
            });

        // Toasts live in their own foreground overlay with wrapping and a bounded
        // history menu, so long errors neither overlap the status bar nor vanish
        // without a trace after seven seconds.
        if let Some((msg, at)) = &self.status_toast
            && at.elapsed() < Duration::from_secs(12)
        {
            egui::Area::new(ui.make_persistent_id("swdscope_notice_overlay"))
                .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -38.0])
                .order(egui::Order::Foreground)
                .interactable(false)
                .show(&ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.set_max_width(520.0);
                            ui.colored_label(Color32::from_rgb(56, 189, 248), msg);
                        });
                });
        }

        // Stream at ~60 FPS only while acquisition is actually running. STOP/paused and
        // idle sessions still poll for commands, hot reload and write feedback, but at
        // a low cadence so a forgotten open window does not pin a CPU core.
        let actively_streaming =
            !self.acquisition_paused && (self.io_worker.is_some() || self.serial_worker.is_some());
        let idle_session_polling = self.io_worker.is_some()
            || self.serial_worker.is_some()
            || self.pipeline_worker.is_some()
            || self.elf_reloader.is_some();
        if let Some(delay) = next_repaint_delay(
            actively_streaming,
            self.pending_hardware_connect.is_some(),
            idle_session_polling,
        ) {
            ctx.request_repaint_after(delay);
        }
    }
}

fn resolve_relative_to_config(config_dir: &Path, candidate: &Path) -> PathBuf {
    if candidate.is_relative() {
        // A project reference is resolved against the YAML's directory, never
        // against the process working directory. Falling back to CWD when the
        // intended file is missing can silently pair a hardware project with a
        // same-named ELF or protocol from somewhere else.
        return config_dir.join(candidate);
    }
    candidate.to_path_buf()
}

/// A saved layout must be a single rooted acyclic tree containing all five
/// workbench panes and no hidden orphan tiles. serde alone accepts dangling or
/// null roots, which previously produced a permanently blank workspace.
fn valid_workbench_tree(tree: &egui_tiles::Tree<WorkbenchPane>) -> bool {
    let Some(root) = tree.root() else {
        return false;
    };
    let mut stack = vec![root];
    let mut seen = std::collections::HashSet::new();
    let mut panes = std::collections::HashSet::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            return false;
        }
        let Some(tile) = tree.tiles.get(id) else {
            return false;
        };
        match tile {
            egui_tiles::Tile::Pane(pane) => {
                panes.insert(*pane);
            }
            egui_tiles::Tile::Container(container) => {
                stack.extend(container.children().copied());
            }
        }
    }
    seen.len() == tree.tiles.len() && panes.len() == 5
}

/// Store project references relative to the YAML when they live under the
/// same directory tree. This keeps a saved project portable across machines
/// while falling back to an absolute path for references outside that tree.
fn portable_config_path(config_path: &Path, referenced: &Path) -> PathBuf {
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Use lexical absolute paths for both sides. canonicalize() can return a
    // different verbatim/8.3 spelling on Windows or resolve a symlinked project
    // directory, which broke the strip_prefix portability comparison.
    let base_abs = if base.is_absolute() {
        base.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(base),
            Err(_) => return referenced.to_path_buf(),
        }
    };
    // Keep the configured path lexical (do NOT canonicalize a symlink): build
    // systems commonly retarget fw.elf -> build/vN/fw.elf and hot reload depends
    // on preserving that indirection across Save Project.
    let referenced_abs = if referenced.is_absolute() {
        referenced.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(referenced))
            .unwrap_or_else(|_| referenced.to_path_buf())
    };
    referenced_abs
        .strip_prefix(&base_abs)
        .map(Path::to_path_buf)
        .unwrap_or(referenced_abs)
}

fn interpolate_points(pts: &[[f64; 2]], target_x: f64) -> Option<f64> {
    if pts.is_empty() {
        return None;
    }
    let idx = pts.partition_point(|p| p[0] < target_x);
    if idx == 0 {
        return Some(pts[0][1]);
    }
    if idx >= pts.len() {
        return Some(pts[pts.len() - 1][1]);
    }
    let p0 = pts[idx - 1];
    let p1 = pts[idx];
    let dx = p1[0] - p0[0];
    if dx.abs() < 1e-12 {
        Some(p1[1])
    } else {
        let alpha = ((target_x - p0[0]) / dx).clamp(0.0, 1.0);
        Some(p0[1] + alpha * (p1[1] - p0[1]))
    }
}

/// Min-heap entry for a multiway merge of per-channel timestamp vectors.
#[derive(Debug, Clone, Copy)]
struct CsvHeapItem {
    t: f64,
    ch: usize,
    idx: usize,
}

impl PartialEq for CsvHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.t.total_cmp(&other.t) == Ordering::Equal
            && self.ch == other.ch
            && self.idx == other.idx
    }
}
impl Eq for CsvHeapItem {}
impl Ord for CsvHeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed timestamp ordering turns BinaryHeap into a min-heap. Ties are
        // ordered deterministically by channel index.
        other
            .t
            .total_cmp(&self.t)
            .then_with(|| other.ch.cmp(&self.ch))
            .then_with(|| other.idx.cmp(&self.idx))
    }
}
impl PartialOrd for CsvHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn next_csv_sample(ts: &[f64], ys: &[f64], start: usize) -> Option<(usize, f64, f64)> {
    if ts.len() != ys.len() {
        return None;
    }
    let mut idx = start;
    while idx < ts.len() {
        if ts[idx].is_finite() && ys[idx].is_finite() {
            return Some((idx, ts[idx], ys[idx]));
        }
        idx += 1;
    }
    None
}

fn write_csv_header<W: Write>(writer: &mut W, names: &[String]) -> std::io::Result<()> {
    write!(writer, "timestamp_s")?;
    for (col, name) in names.iter().enumerate() {
        // Match the library CSV exporter: one physical header line, no all-blank
        // cells, deterministic channel_N fallback, then spreadsheet-safe escaping.
        let normalized = swdscope_timeseries::normalize_csv_header_name(name, col);
        write!(writer, ",{}", csv_escape_cell(&normalized))?;
    }
    writeln!(writer)
}

/// Writes one already ordered, bounded window of channel samples on their union
/// time axis. No channel is interpolated and missing timestamps stay empty.
fn write_csv_rows<W: Write>(
    writer: &mut W,
    snapshots: &[(String, Vec<f64>, Vec<f64>)],
) -> std::io::Result<usize> {
    let mut heap = BinaryHeap::new();
    for (ch, (_, ts, ys)) in snapshots.iter().enumerate() {
        if let Some((idx, t, _)) = next_csv_sample(ts, ys, 0) {
            heap.push(CsvHeapItem { t, ch, idx });
        }
    }
    let mut rows = 0usize;
    let mut values: Vec<(usize, f64)> = Vec::new();
    while let Some(first) = heap.pop() {
        let t = first.t;
        values.clear();
        let mut item = Some(first);
        while let Some(entry) = item {
            let (_, _, y) =
                next_csv_sample(&snapshots[entry.ch].1, &snapshots[entry.ch].2, entry.idx)
                    .expect("heap only holds finite samples");
            values.push((entry.ch, y));
            if let Some((next_idx, next_t, _)) = next_csv_sample(
                &snapshots[entry.ch].1,
                &snapshots[entry.ch].2,
                entry.idx + 1,
            ) {
                heap.push(CsvHeapItem {
                    t: next_t,
                    ch: entry.ch,
                    idx: next_idx,
                });
            }
            item = heap
                .peek()
                .filter(|peek| peek.t.total_cmp(&t) == Ordering::Equal)
                .copied()
                .and_then(|_| heap.pop());
        }
        // Entries popped in deterministic (timestamp, channel) order.
        write!(writer, "{t}")?;
        let mut vi = 0usize;
        for ch in 0..snapshots.len() {
            write!(writer, ",")?;
            if vi < values.len() && values[vi].0 == ch {
                // f64 Display emits the shortest decimal that round-trips exactly.
                write!(writer, "{}", values[vi].1)?;
                vi += 1;
            }
        }
        writeln!(writer)?;
        rows += 1;
    }
    Ok(rows)
}

/// Writes every channel's own samples on a union time axis. No channel is
/// interpolated onto another channel's clock and no finite value is rounded to
/// a fixed decimal count; missing timestamps are emitted as empty CSV cells.
#[cfg(test)]
fn write_csv_snapshot(
    snapshots: &[(String, Vec<f64>, Vec<f64>)],
    path: &Path,
) -> std::io::Result<usize> {
    let mut writer = BufWriter::with_capacity(64 * 1024, std::fs::File::create(path)?);
    let names: Vec<String> = snapshots.iter().map(|(name, _, _)| name.clone()).collect();
    write_csv_header(&mut writer, &names)?;
    let rows = write_csv_rows(&mut writer, snapshots)?;
    writer.flush()?;
    Ok(rows)
}

/// Upper bound of samples copied out of the live store for one export window.
const CSV_EXPORT_WINDOW_SAMPLES: usize = 200_000;

static CSV_EXPORT_PATH_LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Weak<StdMutex<()>>>>> =
    OnceLock::new();
static NEXT_CSV_TEMP_ID: AtomicU64 = AtomicU64::new(1);

fn csv_export_path_key(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let key = parent.join(path.file_name().unwrap_or_default());
    if cfg!(windows) {
        PathBuf::from(key.to_string_lossy().to_lowercase())
    } else {
        key
    }
}

fn csv_export_lock_for_path(path: &Path) -> Arc<StdMutex<()>> {
    let key = csv_export_path_key(path);
    let locks = CSV_EXPORT_PATH_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut map = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Entries are weak references so the table cannot grow forever when the UI
    // exports to many different paths over a long session. Drop dead entries on
    // every lookup; a live export keeps its strong Arc for the whole write.
    map.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(StdMutex::new(()));
    map.insert(key, Arc::downgrade(&lock));
    lock
}

#[cfg(test)]
fn csv_export_live_lock_count() -> usize {
    let locks = CSV_EXPORT_PATH_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut map = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.len()
}

fn create_csv_temp_file(path: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "CSV path has no file name",
            )
        })?
        .to_string_lossy();
    for _ in 0..64 {
        let id = NEXT_CSV_TEMP_ID.fetch_add(1, AtomicOrdering::Relaxed);
        let candidate = parent.join(format!(".{name}.swdscope-{}-{id}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            // Exported captures are private to the current user. Create the
            // temporary file with mode 0600 from the start (the rename preserves it).
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        // On Windows the temporary file inherits the destination directory's ACL
        // (no explicit DACL is constructed here); document this platform caveat.
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique CSV temporary file",
    ))
}

struct CleanupCsvTemp {
    path: PathBuf,
    committed: bool,
}

impl Drop for CleanupCsvTemp {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn count_csv_window_candidates(
    st: &crate::pipeline::PipelineState,
    channels: &[(VariableId, String)],
    start: f64,
    end: f64,
) -> usize {
    let mut total = 0usize;
    for (id, _) in channels {
        if let Some(buffer) = st.store.channel(*id) {
            let (lo, hi) = buffer.strict_range_indices(start, end);
            total = total.saturating_add(hi.saturating_sub(lo));
        }
    }
    total
}

/// Finds the next distinct timestamp after `budget` per-channel rows have been
/// counted in `[start, end]`. Unlike a fixed binary search over f64, this walks
/// the sorted per-channel streams directly and terminates for arbitrary dynamic
/// ranges (including values around 1e100). The returned cutoff is a real sample
/// timestamp and belongs to the next half-open window.
fn find_csv_window_cutoff(
    st: &crate::pipeline::PipelineState,
    channels: &[(VariableId, String)],
    start: f64,
    end: f64,
    budget: usize,
) -> Option<f64> {
    let buffers: Vec<_> = channels
        .iter()
        .filter_map(|(id, _)| st.store.channel(*id))
        .collect();
    // (next logical index, exclusive end)
    let mut positions: Vec<(usize, usize)> = buffers
        .iter()
        .map(|buf| buf.strict_range_indices(start, end))
        .collect();
    let mut counted = 0usize;
    loop {
        let mut next_min: Option<f64> = None;
        for (buf, &(idx, hi)) in buffers.iter().zip(&positions) {
            let mut i = idx;
            while i < hi {
                if let Some((t, _)) = buf.get(i)
                    && t.is_finite()
                    && t >= start
                    && t <= end
                {
                    if next_min.is_none_or(|m| t < m) {
                        next_min = Some(t);
                    }
                    break;
                }
                i += 1;
            }
        }
        let min_t = next_min?;
        // The copy phase emits one row per (channel, distinct finite timestamp).
        // All static channels usually share the exact worker batch timestamp,
        // so counting global timestamps here under-counted aligned captures by
        // the channel count and let an over-budget window reach the copy phase.
        let rows_at_t = buffers
            .iter()
            .zip(&positions)
            .filter(|pair| {
                let (buf, pos) = *pair;
                let (idx, hi) = *pos;
                let mut i = idx;
                while i < hi {
                    let Some((t, y)) = buf.get(i) else {
                        i += 1;
                        continue;
                    };
                    if t.is_finite() && t >= start && t <= end {
                        return t == min_t && y.is_finite();
                    }
                    i += 1;
                }
                false
            })
            .count();
        if counted.saturating_add(rows_at_t) > budget {
            return Some(min_t);
        }
        counted += rows_at_t;
        // Advance every channel at min_t past that timestamp and any duplicates.
        for (buf, (idx, hi)) in buffers.iter().zip(positions.iter_mut()) {
            while *idx < *hi {
                let Some((t, _)) = buf.get(*idx) else {
                    *idx += 1;
                    continue;
                };
                if !t.is_finite() || t <= min_t {
                    *idx += 1;
                } else {
                    break;
                }
            }
        }
    }
}

/// Streaming counterpart of `write_csv_snapshot` used by the GUI exporter.
/// It freezes only the initial timestamp bounds and channel names, then copies
/// timestamp windows bounded by both a time range and a sample budget under
/// short read locks and merges each window in order. Live eviction between
/// windows is possible, so this is a best-effort view rather than a consistent
/// database snapshot; the UI says so explicitly.
fn write_csv_stream_from_store(
    state: &parking_lot::RwLock<crate::pipeline::PipelineState>,
    channels: &[(VariableId, String)],
    path: &Path,
) -> std::io::Result<usize> {
    write_csv_stream_from_store_report(state, channels, path).map(|(rows, _)| rows)
}

/// Returns `(rows_written, max_snapshot_samples)` for bounded-window regression tests.
fn write_csv_stream_from_store_report(
    state: &parking_lot::RwLock<crate::pipeline::PipelineState>,
    channels: &[(VariableId, String)],
    path: &Path,
) -> std::io::Result<(usize, usize)> {
    // Serialize exports targeting the same canonical destination (case-insensitive
    // on Windows) so two create/rename cycles cannot truncate or overwrite each other.
    let destination_lock = csv_export_lock_for_path(path);
    let _destination_guard = destination_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let (t_min, t_max, total_samples) = {
        let st = state.read();
        let mut t_min = f64::INFINITY;
        let mut t_max = f64::NEG_INFINITY;
        let mut total = 0usize;
        for (id, _) in channels {
            if let Some(buf) = st.store.channel(*id) {
                total = total.saturating_add(buf.len());
                if let Some((first, last)) = buf.time_bounds() {
                    if first.is_finite() {
                        t_min = t_min.min(first);
                    }
                    if last.is_finite() {
                        t_max = t_max.max(last);
                    }
                }
            }
        }
        (t_min, t_max, total)
    };
    if total_samples == 0 || !t_min.is_finite() || !t_max.is_finite() || t_max < t_min {
        return Ok((0, 0));
    }

    let names: Vec<String> = channels.iter().map(|(_, name)| name.clone()).collect();
    let (temp_path, file) = create_csv_temp_file(path)?;
    let mut temp_guard = CleanupCsvTemp {
        path: temp_path.clone(),
        committed: false,
    };
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    write_csv_header(&mut writer, &names)?;
    let mut rows = 0usize;
    let mut max_window_samples = 0usize;
    let mut window_start = t_min;
    loop {
        let (snapshots, window_end, is_last, window_samples) = {
            let st = state.read();
            let total_candidates = count_csv_window_candidates(&st, channels, window_start, t_max);
            let (window_end, is_last) = if total_candidates <= CSV_EXPORT_WINDOW_SAMPLES {
                (t_max, true)
            } else {
                match find_csv_window_cutoff(
                    &st,
                    channels,
                    window_start,
                    t_max,
                    CSV_EXPORT_WINDOW_SAMPLES,
                ) {
                    Some(cutoff) => (cutoff, false),
                    None => (t_max, true),
                }
            };
            let mut snapshots = Vec::with_capacity(channels.len());
            let mut copied = 0usize;
            for (id, name) in channels {
                let Some(buf) = st.store.channel(*id) else {
                    snapshots.push((name.clone(), Vec::new(), Vec::new()));
                    continue;
                };
                let (lo, hi) = buf.strict_range_indices(window_start, window_end);
                let mut ts: Vec<f64> = Vec::new();
                let mut ys: Vec<f64> = Vec::new();
                for logical in lo..hi {
                    let Some((t, y)) = buf.get(logical) else {
                        continue;
                    };
                    let inside = t >= window_start
                        && t >= t_min
                        && t <= t_max
                        && (is_last || t < window_end);
                    if inside && t.is_finite() && y.is_finite() {
                        if ts.last().copied() == Some(t) {
                            // Keep one row per (channel, timestamp), bounded even
                            // when malformed data repeated the same instant.
                            if let Some(last_y) = ys.last_mut() {
                                *last_y = y;
                            }
                        } else {
                            ts.push(t);
                            ys.push(y);
                            copied += 1;
                        }
                    }
                }
                snapshots.push((name.clone(), ts, ys));
            }
            (snapshots, window_end, is_last, copied)
        };
        if window_samples > CSV_EXPORT_WINDOW_SAMPLES {
            return Err(std::io::Error::other(format!(
                "CSV export window exceeded its {}-sample memory budget (got {window_samples})",
                CSV_EXPORT_WINDOW_SAMPLES
            )));
        }
        max_window_samples = max_window_samples.max(window_samples);
        if window_samples > 0 {
            rows = rows.saturating_add(write_csv_rows(&mut writer, &snapshots)?);
        }
        if is_last || window_end <= window_start {
            break;
        }
        window_start = window_end;
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    drop(writer);
    // Atomic replacement in the destination directory. If rename fails the guard
    // removes the private temporary file and the previous export remains intact.
    std::fs::rename(&temp_path, path)?;
    temp_guard.committed = true;
    let _ = &temp_guard;
    Ok((rows, max_window_samples))
}

fn csv_escape_cell(field: &str) -> String {
    // Reversible formula-injection escaping shared with the CSV importer.
    swdscope_timeseries::csv_escape_field(field)
}

/// Semantic identity of a parsed symbol table, used to ignore duplicate watcher
/// notifications for an unchanged ELF (notably the initial post-subscribe refresh).
fn symbol_table_fingerprint(table: &SymbolTable) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match table.endian {
        swdscope_core::Endianness::Little => 0u8.hash(&mut hasher),
        swdscope_core::Endianness::Big => 1u8.hash(&mut hasher),
    }
    table.memory_regions.len().hash(&mut hasher);
    for region in &table.memory_regions {
        format!("{region:?}").hash(&mut hasher);
    }
    table.roots.len().hash(&mut hasher);
    for root in &table.roots {
        hash_symbol_node(root, &mut hasher);
    }
    hasher.finish()
}

fn hash_symbol_node<H: Hasher>(node: &SymbolNode, hasher: &mut H) {
    node.name.hash(hasher);
    node.canonical_path.hash(hasher);
    node.type_name.hash(hasher);
    node.address.hash(hasher);
    match &node.kind {
        SymbolNodeKind::Scalar(v) => {
            0u8.hash(hasher);
            v.canonical_path.hash(hasher);
            v.address.hash(hasher);
            match v.endian {
                swdscope_core::Endianness::Little => 0u8.hash(hasher),
                swdscope_core::Endianness::Big => 1u8.hash(hasher),
            }
            hash_scalar_spec(v.value_type, hasher);
            v.read_only.hash(hasher);
            if let Some(variants) = v.enum_variants.as_deref() {
                1u8.hash(hasher);
                variants.len().hash(hasher);
                for (value, name) in variants {
                    value.hash(hasher);
                    name.hash(hasher);
                }
            } else {
                0u8.hash(hasher);
            }
            v.unit.hash(hasher);
            v.scale.to_bits().hash(hasher);
            v.offset.to_bits().hash(hasher);
        }
        SymbolNodeKind::Struct { children } => {
            1u8.hash(hasher);
            children.len().hash(hasher);
            for child in children {
                hash_symbol_node(child, hasher);
            }
        }
        SymbolNodeKind::Array(desc) => {
            2u8.hash(hasher);
            desc.canonical_path.hash(hasher);
            desc.element_type_name.hash(hasher);
            desc.base_address.hash(hasher);
            desc.element_stride.hash(hasher);
            desc.len.hash(hasher);
            hash_symbol_node(&desc.element_template, hasher);
            desc.element_overrides.len().hash(hasher);
            for override_entry in &desc.element_overrides {
                override_entry.index.hash(hasher);
                hash_symbol_node(&override_entry.template, hasher);
            }
        }
    }
}

fn hash_scalar_spec<H: Hasher>(spec: ScalarSpec, hasher: &mut H) {
    match spec {
        ScalarSpec::Bool => 0u8.hash(hasher),
        ScalarSpec::U8 => 1u8.hash(hasher),
        ScalarSpec::I8 => 2u8.hash(hasher),
        ScalarSpec::U16 => 3u8.hash(hasher),
        ScalarSpec::I16 => 4u8.hash(hasher),
        ScalarSpec::U32 => 5u8.hash(hasher),
        ScalarSpec::I32 => 6u8.hash(hasher),
        ScalarSpec::U64 => 7u8.hash(hasher),
        ScalarSpec::I64 => 8u8.hash(hasher),
        ScalarSpec::F32 => 9u8.hash(hasher),
        ScalarSpec::F64 => 10u8.hash(hasher),
        ScalarSpec::Bitfield {
            container_bytes,
            bit_offset,
            bit_width,
            signed,
        } => {
            11u8.hash(hasher);
            container_bytes.hash(hasher);
            bit_offset.hash(hasher);
            bit_width.hash(hasher);
            signed.hash(hasher);
        }
    }
}

const DYNAMIC_ID_START: u32 = 10_000;
const MAX_EXACT_INTEGER_F64: f64 = 9_007_199_254_740_992.0;

fn is_wide_integer_spec(spec: ScalarSpec) -> bool {
    matches!(spec, ScalarSpec::U64 | ScalarSpec::I64)
}

/// Identity scaling allows the target representation and the engineering value
/// to be identical, so the exact integer can be sent as `Unsigned`/`Signed`.
/// Scaled 64-bit variables still use the bounded f64 tuning path below.
fn uses_exact_integer_editor(var: &WatchVariable) -> bool {
    is_wide_integer_spec(var.value_type) && var.scale == 1.0 && var.offset == 0.0
}

fn parse_exact_integer_tune(spec: ScalarSpec, text: &str) -> Result<ScalarValue, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("enter an exact integer value".into());
    }
    match spec {
        ScalarSpec::U64 => {
            let parsed = text
                .parse::<u128>()
                .map_err(|_| format!("'{text}' is not an unsigned decimal integer"))?;
            let value = u64::try_from(parsed)
                .map_err(|_| format!("{parsed} exceeds the U64 maximum {}", u64::MAX))?;
            Ok(ScalarValue::Unsigned(value))
        }
        ScalarSpec::I64 => {
            let parsed = text
                .parse::<i128>()
                .map_err(|_| format!("'{text}' is not a signed decimal integer"))?;
            let value = i64::try_from(parsed).map_err(|_| {
                format!(
                    "{parsed} is outside the I64 range {}..={}",
                    i64::MIN,
                    i64::MAX
                )
            })?;
            Ok(ScalarValue::Signed(value))
        }
        _ => Err("exact integer input is only defined for U64/I64".into()),
    }
}

/// Applies an exact-integer editor submission. Only a fully accepted value clears
/// `dirty` and the inline error; invalid text stays untouched and dirty so the
/// live-value refresh can never overwrite what the user typed.
fn apply_exact_integer_input(
    spec: ScalarSpec,
    text: &mut String,
    dirty: &mut bool,
    inline_error: &mut Option<String>,
    allowed_range: Option<(f64, f64)>,
) -> Result<ScalarValue, String> {
    match parse_exact_integer_tune(spec, text) {
        Ok(typed) => {
            if let Some((lo, hi)) = allowed_range
                && !exact_integer_within_bounds(typed, lo, hi)
            {
                let message = format!("{}: outside allowed tuning range {lo}..={hi}", text.trim());
                *dirty = true;
                *inline_error = Some(message.clone());
                return Err(message);
            }
            *dirty = false;
            *inline_error = None;
            *text = match typed {
                ScalarValue::Unsigned(value) => value.to_string(),
                ScalarValue::Signed(value) => value.to_string(),
                _ => unreachable!(),
            };
            Ok(typed)
        }
        Err(message) => {
            *dirty = true;
            *inline_error = Some(message.clone());
            Err(message)
        }
    }
}

fn exact_integer_as_i128(value: ScalarValue) -> Option<i128> {
    match value {
        ScalarValue::Unsigned(value) => Some(i128::from(value)),
        ScalarValue::Signed(value) => Some(i128::from(value)),
        ScalarValue::Bool(_) | ScalarValue::Float(_) => None,
    }
}

/// For an integer N, `N >= min` is exactly `N >= ceil(min)` and `N <= max` is
/// exactly `N <= floor(max)`. Converting the f64 range to integer bounds avoids
/// comparing N through a lossy f64 cast, including at magnitudes above 2^53.
fn exact_integer_within_bounds(value: ScalarValue, min: f64, max: f64) -> bool {
    if !min.is_finite() || !max.is_finite() || min > max {
        return false;
    }
    let Some(value) = exact_integer_as_i128(value) else {
        return false;
    };
    let lower = min.ceil() as i128;
    let upper = max.floor() as i128;
    value >= lower && value <= upper
}

/// The worker refuses to combine a >2^53 exact U64/I64 write with a f64 range
/// because that range check would itself be ambiguous. The GUI has already done
/// the exact integer-bound comparison above; pass no redundant f64 range for
/// those large values. Smaller exact values retain the defense-in-depth range.
fn exact_transport_allowed_range(
    value: ScalarValue,
    explicit_range: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    let exactly_f64_comparable = match value {
        ScalarValue::Unsigned(value) => value <= MAX_EXACT_INTEGER_F64 as u64,
        ScalarValue::Signed(value) => value.unsigned_abs() <= MAX_EXACT_INTEGER_F64 as u64,
        ScalarValue::Bool(_) | ScalarValue::Float(_) => false,
    };
    if exactly_f64_comparable {
        explicit_range
    } else {
        None
    }
}

fn exact_integer_live_text(spec: ScalarSpec, raw: Option<ScalarValue>) -> Option<String> {
    match (spec, raw) {
        (ScalarSpec::U64, Some(ScalarValue::Unsigned(value))) => Some(value.to_string()),
        (ScalarSpec::I64, Some(ScalarValue::Signed(value))) => Some(value.to_string()),
        _ => None,
    }
}

/// Bounds for the convenience slider only. These are deliberately NOT write
/// restrictions unless a project or the user explicitly supplies limits.
fn default_tune_slider_range(spec: ScalarSpec) -> (f64, f64) {
    match spec {
        ScalarSpec::Bool => (0.0, 1.0),
        ScalarSpec::U8 => (0.0, 255.0),
        ScalarSpec::I8 => (-128.0, 127.0),
        ScalarSpec::U16 => (0.0, u16::MAX as f64),
        ScalarSpec::I16 => (i16::MIN as f64, i16::MAX as f64),
        ScalarSpec::U32 => (0.0, u32::MAX as f64),
        ScalarSpec::I32 => (i32::MIN as f64, i32::MAX as f64),
        // Convenience slider bounds only. Identity-scaled U64/I64 variables use the
        // independent exact decimal editor instead and are sent as typed integers;
        // scaled 64-bit variables remain on the bounded f64 path and reject >2^53.
        ScalarSpec::U64 => (0.0, u32::MAX as f64),
        ScalarSpec::I64 => (i32::MIN as f64, i32::MAX as f64),
        ScalarSpec::F32 | ScalarSpec::F64 => (0.0, 25.0),
        ScalarSpec::Bitfield {
            bit_width, signed, ..
        } => {
            if signed {
                let magnitude_bits = bit_width.saturating_sub(1);
                let magnitude = if magnitude_bits >= 53 {
                    MAX_EXACT_INTEGER_F64
                } else {
                    (1_u64 << magnitude_bits) as f64
                };
                (-magnitude, (magnitude - 1.0).min(MAX_EXACT_INTEGER_F64))
            } else {
                let max_bits = bit_width.min(53);
                let max = (1_u64 << max_bits) as f64 - 1.0;
                (0.0, max.min(MAX_EXACT_INTEGER_F64))
            }
        }
    }
}

fn short_name(path: &str) -> String {
    path.rsplit('.').next().unwrap_or(path).to_string()
}

/// ASCII-case-insensitive substring search without allocating a lowercase copy of a
/// potentially multi-kilobyte log line on every UI frame. Non-ASCII needles (e.g.
/// Chinese filters) fall back to Unicode lowercase matching.
fn contains_ascii_case_insensitive(haystack: &str, lowercase_needle: &str) -> bool {
    if lowercase_needle.is_empty() {
        return true;
    }
    if !lowercase_needle.is_ascii() {
        return haystack.to_lowercase().contains(lowercase_needle);
    }
    let needle = lowercase_needle.as_bytes();
    haystack.as_bytes().windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

/// Uppercase hex preview capped at 128 bytes without one allocation per byte.
fn format_hex_preview(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let shown = bytes.len().min(128);
    let mut out = String::with_capacity(shown.saturating_mul(3));
    for (index, &byte) in bytes.iter().take(shown).enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Iterative node-count budget for untrusted JSON layouts. Avoids recursion so a
/// deeply nested saved tree cannot overflow the stack during validation.
fn json_within_node_budget(root: &serde_json::Value, max_nodes: usize) -> bool {
    let mut stack: Vec<&serde_json::Value> = vec![root];
    let mut count = 0usize;
    while let Some(value) = stack.pop() {
        count += 1;
        if count > max_nodes {
            return false;
        }
        match value {
            serde_json::Value::Array(items) => stack.extend(items.iter()),
            serde_json::Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    true
}

/// Defense in depth for project loading: never prepare duplicate canonical
/// bindings or more than the app's watched-channel budget, even if a caller
/// bypasses core's `ProjectConfig::validate` (or a future config version permits
/// repeated entries).
fn unique_channel_indices(
    channels: &[ChannelConfig],
    max_channels: usize,
    warnings: &mut Vec<String>,
) -> Vec<usize> {
    let mut selected = Vec::with_capacity(channels.len().min(max_channels));
    let mut seen: Vec<&str> = Vec::with_capacity(channels.len().min(max_channels));
    for (index, channel) in channels.iter().enumerate() {
        if selected.len() >= max_channels {
            warnings.push(format!(
                "project has more than {max_channels} channels; remaining entries ignored"
            ));
            break;
        }
        if seen.contains(&channel.canonical_path.as_str()) {
            warnings.push(format!(
                "duplicate channel '{}' ignored (first definition wins)",
                channel.canonical_path
            ));
            continue;
        }
        seen.push(&channel.canonical_path);
        selected.push(index);
    }
    selected
}

fn condition_label(c: TriggerCondition) -> &'static str {
    match c {
        TriggerCondition::Rising => "Rising ↗",
        TriggerCondition::Falling => "Falling ↘",
        TriggerCondition::Either => "Either ↕",
        TriggerCondition::WindowEnter => "Win Enter",
        TriggerCondition::WindowExit => "Win Exit",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PipelineState;

    #[test]
    fn csv_export_uses_union_axis_without_interpolation_and_escapes_names() {
        let snapshots = vec![
            ("=cmd,evil".to_string(), vec![1.0, 2.0], vec![7.0, 9.0]),
            (
                "short".to_string(),
                vec![0.0, 1.0, 2.0],
                vec![10.0, 20.0, 30.0],
            ),
        ];
        let path = std::env::current_dir()
            .unwrap()
            .join(format!("swdscope_csv_unit_test_{}.csv", std::process::id()));
        let rows = write_csv_snapshot(&snapshots, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, 3);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "timestamp_s,\"'=cmd,evil\",short");
        assert_eq!(lines[1], "0,,10");
        assert_eq!(lines[2], "1,7,20");
        assert_eq!(lines[3], "2,9,30");
    }

    #[test]
    fn csv_export_preserves_other_channel_timestamps_and_roundtrips_small_values() {
        let snapshots = vec![
            (
                "A".to_string(),
                vec![0.0, 1.0, 2.0, 3.0],
                vec![10.0, 1e-7, 4.9e-7, 1.23456789012345],
            ),
            (
                "B".to_string(),
                vec![0.5, 1.5, 2.5],
                vec![100.0, 101.0, 102.0],
            ),
        ];
        let path = std::env::current_dir().unwrap().join(format!(
            "swdscope_csv_union_test_{}.csv",
            std::process::id()
        ));
        let rows = write_csv_snapshot(&snapshots, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, 7);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0], "timestamp_s,A,B");
        // B's own sample times become real rows with B's original values.
        assert_eq!(lines[1], "0,10,");
        assert_eq!(lines[2], "0.5,,100");
        assert_eq!(lines[3], "1,0.0000001,");
        assert_eq!(lines[4], "1.5,,101");
        assert_eq!(lines[5], "2,0.00000049,");
        assert_eq!(lines[6], "2.5,,102");
        assert_eq!(lines[7], "3,1.23456789012345,");
    }

    #[test]
    fn streaming_csv_export_normalizes_newline_blank_and_formula_header_names() {
        let mut st = PipelineState::default();
        let ids = [VariableId(1), VariableId(2), VariableId(3)];
        let names = ["line\nbreak", "   ", "=SUM(A1)"];
        for (id, value) in ids.iter().zip([1.0, 2.0, 3.0]) {
            st.store.push_scalar(*id, 0.0, value);
        }
        let state = parking_lot::RwLock::new(st);
        let channels: Vec<(VariableId, String)> = ids
            .iter()
            .zip(names.iter())
            .map(|(id, name)| (*id, (*name).to_string()))
            .collect();
        let path = std::env::temp_dir().join(format!(
            "swdscope_csv_header_normalize_{}.csv",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (rows, _) = write_csv_stream_from_store_report(&state, &channels, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, 1);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "header must remain a single physical line: {text:?}"
        );
        assert_eq!(lines[0], "timestamp_s,line break,channel_2,'=SUM(A1)");
        assert_eq!(lines[1], "0,1,2,3");
        // The streaming exporter must match the library's normalization/escaping
        // pipeline column-for-column.
        let expected: Vec<String> = names
            .iter()
            .enumerate()
            .map(|(col, name)| {
                csv_escape_cell(&swdscope_timeseries::normalize_csv_header_name(name, col))
            })
            .collect();
        assert_eq!(lines[0], format!("timestamp_s,{}", expected.join(",")));
    }

    #[test]
    fn relative_project_references_never_fall_back_to_process_cwd() {
        let config_dir = Path::new("some-project");
        assert_eq!(
            resolve_relative_to_config(config_dir, Path::new("missing/firmware.elf")),
            config_dir.join("missing/firmware.elf")
        );
        let absolute = std::env::temp_dir().join("fw.elf");
        assert_eq!(resolve_relative_to_config(config_dir, &absolute), absolute);
    }

    #[test]
    fn accessibility_preferences_roundtrip_and_sanitize_corrupt_values() {
        let prefs = AccessibilityPrefs {
            ui_scale: 0.2,
            high_contrast: true,
        }
        .sanitized();
        assert_eq!(prefs.ui_scale, 0.75);
        assert!(prefs.high_contrast);
        let encoded = serde_json::to_value(prefs).unwrap();
        let decoded: AccessibilityPrefs = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.ui_scale, 0.75);
        assert!(decoded.high_contrast);
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let repaired = AccessibilityPrefs {
                ui_scale: invalid,
                high_contrast: false,
            }
            .sanitized();
            assert_eq!(repaired.ui_scale, 1.0);
        }
        let missing: AccessibilityPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.ui_scale, 1.0);
        assert!(!missing.high_contrast);
    }

    #[test]
    fn project_dirty_tracker_blocks_close_until_cancel_or_explicit_discard() {
        let mut tracker = ProjectDirtyTracker::default();
        assert!(!tracker.is_dirty("initial"));
        tracker.mark_clean("initial".into());
        assert!(!tracker.is_dirty("initial"));
        assert!(tracker.is_dirty("edited"));
        // Clean close passes without showing the confirmation.
        assert!(!tracker.gate_close(false, "initial"));
        assert!(!tracker.confirmation_open);
        // Dirty close is cancelled and opens the confirmation.
        assert!(tracker.gate_close(true, "edited"));
        assert!(tracker.confirmation_open);
        // Cancel returns to editing; a subsequent dirty close is gated again.
        tracker.cancel_exit();
        assert!(!tracker.confirmation_open);
        assert!(!tracker.allow_exit);
        assert!(tracker.gate_close(true, "edited"));
        // Only an explicit discard/confirm permits the next close request through.
        tracker.confirm_exit("edited".into());
        assert!(!tracker.confirmation_open);
        assert!(tracker.allow_exit);
        assert!(!tracker.gate_close(true, "edited"));
        // The bypass is one-shot; if the platform does not deliver Close,
        // a later dirty request is gated again.
        assert!(!tracker.allow_exit);
        assert!(tracker.gate_close(true, "edited"));
        tracker.cancel_exit();
        // Even if the platform never delivered the confirmed Close and the
        // user edited again, the old confirmation cannot bypass this close.
        tracker.confirm_exit("edited".into());
        assert!(tracker.gate_close(true, "edited-again"));
        tracker.cancel_exit();
        // A later successful save/load revokes any still-pending exit grant;
        // returning to the old fingerprinted state is dirty against the new
        // baseline and must be confirmed again.
        let mut stale_authorization = ProjectDirtyTracker::default();
        stale_authorization.mark_clean("A".into());
        assert!(stale_authorization.gate_close(true, "B"));
        stale_authorization.confirm_exit("B".into());
        stale_authorization.mark_clean("B".into());
        assert!(!stale_authorization.allow_exit);
        assert!(stale_authorization.allow_exit_for_fingerprint.is_none());
        stale_authorization.mark_clean("C".into());
        assert!(stale_authorization.gate_close(true, "B"));
        stale_authorization.cancel_exit();
        // Saving changes updates the baseline; an unmodified state stays clean.
        tracker.mark_clean("edited".into());
        assert!(!tracker.is_dirty("edited"));
        assert!(tracker.is_dirty("edited-again"));
        // A successful background save/load closes any stale confirmation
        // without granting exit permission.
        let mut background = ProjectDirtyTracker::default();
        background.mark_clean("saved".into());
        assert!(background.gate_close(true, "changed"));
        assert!(background.confirmation_open);
        background.mark_clean("newly-loaded".into());
        assert!(!background.confirmation_open);
        assert!(!background.allow_exit);
        // Non-close destructive actions share the same guard: clean projects
        // proceed immediately, dirty projects defer the exact requested action.
        let mut action_tracker = ProjectDirtyTracker::default();
        action_tracker.mark_clean("saved".into());
        assert!(!action_tracker.request_action(false, PendingProjectAction::StartDemo));
        assert!(!action_tracker.confirmation_open);
        let target = PathBuf::from("next-project.yaml");
        assert!(
            action_tracker.request_action(true, PendingProjectAction::LoadProject(target.clone()))
        );
        assert!(action_tracker.confirmation_open);
        assert!(!action_tracker.allow_exit);
        // A second destructive request or an OS close must not overwrite the
        // first captured action while the modal is open.
        assert!(action_tracker.request_action(true, PendingProjectAction::StartDemo));
        assert!(action_tracker.gate_close(true, "edited"));
        match action_tracker.pending_action.as_ref() {
            Some(PendingProjectAction::LoadProject(path)) => assert_eq!(path, &target),
            other => panic!("first captured action was overwritten: {other:?}"),
        }
        action_tracker.cancel_exit();
        assert!(action_tracker.pending_action.is_none());
        assert!(
            action_tracker.request_action(true, PendingProjectAction::LoadProject(target.clone()))
        );
        match action_tracker.take_confirmed_action() {
            Some(PendingProjectAction::LoadProject(path)) => assert_eq!(path, target),
            other => panic!("expected deferred project load, got {other:?}"),
        }
        assert!(!action_tracker.confirmation_open);
        assert!(action_tracker.pending_action.is_none());
    }

    #[test]
    fn clear_generation_acknowledgement_waits_for_target_and_handles_wrap() {
        assert!(!clear_generation_completed(4, 5));
        assert!(clear_generation_completed(5, 5));
        assert!(clear_generation_completed(6, 5));
        // A later clear queued before the first acknowledges also advances.
        assert!(!clear_generation_completed(5, 6));
        assert!(clear_generation_completed(7, 6));
        // Generation wrap still treats zero as having passed u64::MAX.
        assert!(!clear_generation_completed(u64::MAX, 0));
        assert!(clear_generation_completed(0, u64::MAX));
        assert!(clear_generation_completed(1, u64::MAX));
        // A pending Clear from an old pipeline never blocks a replacement
        // pipeline, even though the latter's generation restarts at zero.
        assert!(pending_clear_blocks_resolution(7, 4, 7, 3));
        assert!(!pending_clear_blocks_resolution(7, 4, 7, 4));
        assert!(!pending_clear_blocks_resolution(7, 4, 8, 0));
    }

    #[test]
    fn log_export_formats_retained_lines_and_escapes_embedded_control_newlines() {
        let lines = vec![
            TerminalLine {
                timestamp_s: 1.25,
                source: "RTT".into(),
                text: "hello world".into(),
            },
            TerminalLine {
                timestamp_s: 2.5,
                source: "UART".into(),
                text: "first\r\nsecond\\tail".into(),
            },
            TerminalLine {
                timestamp_s: 3.0,
                source: "RT\nT".into(),
                text: "esc\u{1b}[31m\u{2028}next\t".into(),
            },
        ];
        let text = format_log_export(&lines);
        assert_eq!(
            text,
            "[00001.250000] [RTT] hello world\n[00002.500000] [UART] first\\r\\nsecond\\\\tail\n[00003.000000] [RT\\nT] esc\\u{001b}[31m\\u{2028}next\\u{0009}\n"
        );
        assert_eq!(text.lines().count(), 3);
        assert!(format_log_export(&[]).is_empty());
        let document = format_log_export_document(&lines, 42);
        assert!(document.starts_with(
            "# SwdScope log export v1\n# exported_lines=3\n# ring_evicted_before_export=42\n# Integrity note:"
        ));
        assert!(document.ends_with(&text));
        assert_eq!(document.lines().count(), 7);

        let dir = std::env::temp_dir().join(format!(
            "swdscope_log_export_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("logs.txt");
        let bytes = write_log_export_atomic(&path, &document).unwrap();
        assert_eq!(bytes, document.len());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), document);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saved_project_references_inside_project_become_relative() {
        let root = std::env::temp_dir().join(format!(
            "swdscope_portable_paths_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("build")).unwrap();
        let config = root.join("swdscope.yaml");
        let elf = root.join("build").join("firmware.elf");
        std::fs::write(&elf, b"dummy").unwrap();
        let portable = portable_config_path(&config, &elf);
        assert_eq!(portable, PathBuf::from("build").join("firmware.elf"));
        assert_eq!(resolve_relative_to_config(&root, &portable), elf);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn automatic_tuner_bounds_cover_full_typed_ranges_including_wide_bitfields() {
        assert_eq!(default_tune_slider_range(ScalarSpec::U16), (0.0, 65535.0));
        assert_eq!(
            default_tune_slider_range(ScalarSpec::I16),
            (i16::MIN as f64, i16::MAX as f64)
        );
        assert_eq!(
            default_tune_slider_range(ScalarSpec::Bitfield {
                container_bytes: 4,
                bit_offset: 0,
                bit_width: 32,
                signed: false,
            }),
            (0.0, u32::MAX as f64)
        );
        let (lo, hi) = default_tune_slider_range(ScalarSpec::Bitfield {
            container_bytes: 8,
            bit_offset: 0,
            bit_width: 64,
            signed: true,
        });
        assert_eq!(
            (lo, hi),
            (-MAX_EXACT_INTEGER_F64, MAX_EXACT_INTEGER_F64 - 1.0)
        );
    }

    #[test]
    fn log_filter_is_ascii_case_insensitive_without_requiring_lowercase_copy() {
        assert!(contains_ascii_case_insensitive(
            "INFO Motor_Ready",
            "motor_ready"
        ));
        assert!(!contains_ascii_case_insensitive(
            "INFO Motor_Ready",
            "fault"
        ));
        assert!(contains_ascii_case_insensitive("状态：就绪", "就绪"));
    }

    #[test]
    fn streaming_csv_export_handles_window_boundaries_without_dropping_or_duplicating_rows() {
        let mut st = PipelineState::default();
        let a = VariableId(1);
        let b = VariableId(2);
        for i in 0..120_000u32 {
            st.store.push_scalar(a, i as f64 * 1e-3, i as f64);
        }
        for i in 0..100_000u32 {
            st.store
                .push_scalar(b, 0.0005 + i as f64 * 1e-3, (i as f64) * 10.0);
        }
        let state = parking_lot::RwLock::new(st);
        let channels = vec![(a, "a".to_string()), (b, "b".to_string())];
        let path = std::env::current_dir().unwrap().join(format!(
            "swdscope_csv_stream_test_{}.csv",
            std::process::id()
        ));
        let rows = write_csv_stream_from_store(&state, &channels, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, 220_000);
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("timestamp_s,a,b"));
        let mut previous = f64::NEG_INFINITY;
        let mut count = 0usize;
        for line in lines {
            let mut cells = line.split(',');
            let t: f64 = cells.next().unwrap().parse().unwrap();
            assert!(t > previous, "timestamps must be strictly increasing");
            previous = t;
            let a_value = cells.next().unwrap();
            let b_value = cells.next().unwrap();
            assert!(a_value.is_empty() != b_value.is_empty());
            assert!(cells.next().is_none());
            count += 1;
        }
        assert_eq!(count, 220_000);
        assert!((previous - 119.999).abs() < 1e-9);
    }

    #[test]
    fn symbol_fingerprint_is_sensitive_to_scalar_semantics_without_debug_formatting() {
        let var = WatchVariable {
            canonical_path: "g_motor.i_q".into(),
            address: 0x2000_0010,
            endian: swdscope_core::Endianness::Little,
            value_type: ScalarSpec::I32,
            read_only: false,
            enum_variants: Some(Arc::new(vec![(0, "Idle".into()), (1, "Run".into())])),
            unit: Some("A".into()),
            scale: 0.001,
            offset: 0.0,
        };
        let make_table = |v: WatchVariable| {
            let mut table = SymbolTable::default();
            table.roots.push(SymbolNode {
                name: "i_q".into(),
                canonical_path: v.canonical_path.clone(),
                type_name: "int32_t".into(),
                address: v.address,
                kind: SymbolNodeKind::Scalar(v),
            });
            table
        };
        let baseline = symbol_table_fingerprint(&make_table(var.clone()));
        assert_eq!(baseline, symbol_table_fingerprint(&make_table(var.clone())));

        let mut changed_unit = var.clone();
        changed_unit.unit = Some("mA".into());
        assert_ne!(
            baseline,
            symbol_table_fingerprint(&make_table(changed_unit))
        );

        let mut changed_scale = var.clone();
        changed_scale.scale = 0.002;
        assert_ne!(
            baseline,
            symbol_table_fingerprint(&make_table(changed_scale))
        );

        let mut changed_enum = var;
        changed_enum.enum_variants = Some(Arc::new(vec![(0, "Halt".into())]));
        assert_ne!(
            baseline,
            symbol_table_fingerprint(&make_table(changed_enum))
        );
    }

    #[test]
    fn json_layout_budget_is_iterative_and_bounded() {
        let small: serde_json::Value =
            serde_json::from_str(r#"{"tiles":[{"id":1},{"id":2}],"root":0}"#).unwrap();
        assert!(json_within_node_budget(&small, 16));
        assert!(!json_within_node_budget(&small, 5));
        // Deep nesting must be rejected by count rather than recursing on the stack.
        let mut deep = serde_json::Value::Null;
        for _ in 0..200 {
            deep = serde_json::Value::Array(vec![deep]);
        }
        assert!(!json_within_node_budget(&deep, 100));
    }

    #[test]
    fn project_channel_selection_dedupes_before_capping_duplicate_entries() {
        let channel = |path: &str| ChannelConfig {
            canonical_path: path.into(),
            alias: None,
            visible: true,
            color: [0, 0, 0],
            unit: None,
            tune_min: None,
            tune_max: None,
            tune_step: None,
        };
        let channels = vec![
            channel("a"),
            channel("b"),
            channel("a"),
            channel("c"),
            channel("b"),
            channel("d"),
        ];
        let mut warnings = Vec::new();
        assert_eq!(
            unique_channel_indices(&channels, 2, &mut warnings),
            vec![0, 1]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("more than 2 channels"));

        warnings.clear();
        assert_eq!(
            unique_channel_indices(&channels, 4, &mut warnings),
            vec![0, 1, 3, 5]
        );
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().all(|warning| warning.contains("duplicate")));
    }

    #[test]
    fn hex_preview_is_bounded_and_byte_exact() {
        let bytes: Vec<u8> = (0..200u16).map(|v| v as u8).collect();
        let preview = format_hex_preview(&bytes);
        assert!(preview.starts_with("00 01 02 03 04 05"));
        assert!(preview.ends_with("7D 7E 7F"));
        assert_eq!(preview.matches(' ').count(), 127);
        assert_eq!(format_hex_preview(&[]), "");
    }

    #[test]
    fn exact_integer_tuner_sends_full_u64_and_i64_range_without_f64_rounding() {
        assert_eq!(
            parse_exact_integer_tune(ScalarSpec::U64, "9007199254740993").unwrap(),
            ScalarValue::Unsigned(9_007_199_254_740_993)
        );
        assert_eq!(
            parse_exact_integer_tune(ScalarSpec::U64, " 18446744073709551615 ").unwrap(),
            ScalarValue::Unsigned(u64::MAX)
        );
        // Demonstrate the old lossy f64 path this editor replaces.
        assert_eq!(
            9_007_199_254_740_993_u64 as f64 as u64,
            9_007_199_254_740_992
        );
        assert!(parse_exact_integer_tune(ScalarSpec::U64, "18446744073709551616").is_err());
        assert!(parse_exact_integer_tune(ScalarSpec::U64, "-1").is_err());
        assert!(parse_exact_integer_tune(ScalarSpec::U64, "1e3").is_err());
        assert!(parse_exact_integer_tune(ScalarSpec::U64, "1.0").is_err());
        assert_eq!(
            parse_exact_integer_tune(ScalarSpec::I64, "-9223372036854775808").unwrap(),
            ScalarValue::Signed(i64::MIN)
        );
        assert_eq!(
            parse_exact_integer_tune(ScalarSpec::I64, "9223372036854775807").unwrap(),
            ScalarValue::Signed(i64::MAX)
        );
        assert!(parse_exact_integer_tune(ScalarSpec::I64, "9223372036854775808").is_err());
        assert!(parse_exact_integer_tune(ScalarSpec::I64, "-9223372036854775809").is_err());
        assert!(parse_exact_integer_tune(ScalarSpec::I32, "1").is_err());
    }

    #[test]
    fn exact_integer_explicit_bounds_are_compared_as_integer_bounds() {
        let above = ScalarValue::Unsigned(9_007_199_254_740_993);
        // Casting `above` to f64 would round down to 2^53 and falsely pass this
        // inclusive upper bound. Exact ceil/floor integer bounds reject it.
        assert!(!exact_integer_within_bounds(
            above,
            0.0,
            9_007_199_254_740_992.0
        ));
        assert!(exact_integer_within_bounds(
            above,
            0.0,
            9_007_199_254_740_994.0
        ));
        assert!(!exact_integer_within_bounds(
            above,
            9_007_199_254_740_994.0,
            u64::MAX as f64
        ));
        // Fractional engineering bounds round inward for integer candidates.
        assert!(!exact_integer_within_bounds(
            ScalarValue::Unsigned(0),
            0.05,
            6.0
        ));
        assert!(exact_integer_within_bounds(
            ScalarValue::Unsigned(1),
            0.05,
            6.0
        ));
        assert!(exact_integer_within_bounds(
            ScalarValue::Unsigned(u64::MAX),
            0.0,
            1.8446744073709552e19
        ));
        assert!(exact_integer_within_bounds(
            ScalarValue::Signed(i64::MIN),
            i64::MIN as f64,
            i64::MAX as f64
        ));
        assert!(exact_integer_within_bounds(
            ScalarValue::Signed(-9_007_199_254_740_993),
            -9_007_199_254_740_994.0,
            -9_007_199_254_740_992.0
        ));
        assert!(!exact_integer_within_bounds(
            ScalarValue::Signed(-9_007_199_254_740_993),
            i64::MIN as f64,
            -9_007_199_254_740_994.0
        ));
        assert!(!exact_integer_within_bounds(above, 2.0, 1.0));
        assert!(!exact_integer_within_bounds(above, 0.0, f64::INFINITY));

        // >2^53 values drop only the redundant f64 range after exact checking;
        // the typed U64/I64 itself is still sent exactly. Small values keep both.
        assert_eq!(exact_transport_allowed_range(above, None), None);
        assert_eq!(
            exact_transport_allowed_range(ScalarValue::Unsigned(u64::MAX), None),
            None
        );
        assert_eq!(
            exact_transport_allowed_range(ScalarValue::Unsigned(42), Some((0.0, 100.0))),
            Some((0.0, 100.0))
        );
        assert_eq!(
            exact_transport_allowed_range(ScalarValue::Signed(-42), Some((-100.0, 0.0))),
            Some((-100.0, 0.0))
        );
        assert_eq!(
            exact_integer_live_text(ScalarSpec::U64, Some(ScalarValue::Unsigned(u64::MAX))),
            Some(u64::MAX.to_string())
        );
        assert_eq!(
            exact_integer_live_text(ScalarSpec::I64, Some(ScalarValue::Signed(i64::MIN))),
            Some(i64::MIN.to_string())
        );
        // A Float raw value cannot prove the original 64-bit exactness and is not
        // used to overwrite the exact text editor with a rounded live value.
        assert_eq!(
            exact_integer_live_text(ScalarSpec::U64, Some(ScalarValue::Float(1.0))),
            None
        );
    }

    #[test]
    fn transport_connect_route_respects_serial_project_intent() {
        assert_eq!(connect_route(true, false), ConnectRoute::ReopenSerial);
        assert_eq!(
            connect_route(true, true),
            ConnectRoute::AlreadySerialConnected
        );
        assert_eq!(connect_route(false, false), ConnectRoute::SelectedProbe);
        let var = WatchVariable {
            canonical_path: "g_motor_ctrl.foc[0].target_iq".into(),
            address: 0x2000_0010,
            endian: swdscope_core::Endianness::Little,
            value_type: ScalarSpec::F32,
            read_only: false,
            enum_variants: None,
            unit: Some("A".into()),
            scale: 1.0,
            offset: 0.0,
        };
        assert!(!uses_exact_integer_editor(&var));
        let mut u64_var = var; // exact U64 path is identity-scaling only
        u64_var.value_type = ScalarSpec::U64;
        assert!(uses_exact_integer_editor(&u64_var));
        u64_var.scale = 0.1;
        assert!(!uses_exact_integer_editor(&u64_var));
    }

    #[test]
    fn pending_hardware_connect_requests_repaint_and_can_be_cancelled() {
        assert_eq!(
            next_repaint_delay(false, true, false),
            Some(Duration::from_millis(50))
        );
        assert_eq!(
            next_repaint_delay(true, false, true),
            Some(Duration::from_millis(16))
        );
        assert_eq!(
            next_repaint_delay(false, false, true),
            Some(Duration::from_millis(75))
        );
        assert_eq!(next_repaint_delay(false, false, false), None);
        let (_sender, receiver) = std::sync::mpsc::channel();
        let mut job = HardwareConnectJob {
            receiver,
            cancelled: false,
            label: "probe".into(),
            preserve: AcquisitionFreeze::default(),
            rtt_enabled: true,
            notice: HardwareNoticePlan::default(),
        };
        job.cancel();
        assert!(job.cancelled);
        assert!(plot_keyboard_nav_allowed(&egui::Modifiers::NONE));
        assert!(plot_keyboard_nav_allowed(&egui::Modifiers::SHIFT));
        assert!(!plot_keyboard_nav_allowed(&egui::Modifiers::CTRL));
        assert!(!plot_keyboard_nav_allowed(&egui::Modifiers::ALT));
        assert!(!plot_keyboard_nav_allowed(&egui::Modifiers::COMMAND));
        let mut ctrl_shift = egui::Modifiers::CTRL;
        ctrl_shift.shift = true;
        assert!(!plot_keyboard_nav_allowed(&ctrl_shift));
    }

    #[test]
    fn hardware_connect_rtt_notice_lifecycle_retains_restores_and_clears() {
        let old_notice = Some("RTT disabled: old _SEGGER_RTT is unsafe".to_string());
        let new_unsafe_notice = Some("RTT disabled: new _SEGGER_RTT is unsafe".to_string());
        let make_job = |notice: HardwareNoticePlan, receiver| HardwareConnectJob {
            receiver,
            cancelled: false,
            label: "probe".into(),
            preserve: AcquisitionFreeze::default(),
            rtt_enabled: true,
            notice,
        };

        // An RTT-enabling reconnect starts from the old unsafe notice: the notice
        // stays visible for the whole pending attach instead of being cleared when
        // the background probe thread merely spawns.
        let plan = HardwareNoticePlan::new(old_notice.clone(), None);
        let mut live_notice = plan.pending_notice();
        assert_eq!(live_notice, old_notice);
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let job = make_job(plan, receiver);
        assert_eq!(job.notice.pending_notice(), old_notice);
        // Only a real attach result + successful adoption clears the notice.
        job.settle_notice(&mut live_notice, true);
        assert_eq!(
            live_notice, None,
            "successful RTT reconnect clears old notice"
        );

        // Attach failure (`Ok(Err(..))` from the probe thread) restores the old notice.
        let plan = HardwareNoticePlan::new(old_notice.clone(), None);
        let mut live_notice = plan.pending_notice();
        let (sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        sender.send(Err("probe attach failed".to_string())).unwrap();
        let job = make_job(plan, receiver);
        match job.receiver.try_recv() {
            Ok(Err(_)) => job.settle_notice(&mut live_notice, false),
            Ok(Ok(_)) => panic!("expected attach error, got a transport"),
            Err(err) => panic!("expected attach error, got receive error {err:?}"),
        }
        assert_eq!(
            live_notice, old_notice,
            "attach error restores previous notice"
        );

        // Worker adoption failure after a successful attach also restores it.
        let plan = HardwareNoticePlan::new(old_notice.clone(), None);
        let mut live_notice = plan.pending_notice();
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let job = make_job(plan, receiver);
        job.settle_notice(&mut live_notice, false);
        assert_eq!(live_notice, old_notice);

        // User cancellation of an in-flight reconnect restores the previous notice
        // (and cancelling a first attach with no previous notice stays None).
        let plan = HardwareNoticePlan::new(old_notice.clone(), None);
        let mut live_notice = plan.pending_notice();
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let mut job = make_job(plan, receiver);
        job.cancel();
        assert!(job.cancelled);
        job.settle_notice(&mut live_notice, false);
        assert_eq!(live_notice, old_notice, "cancel restores previous notice");

        let plan = HardwareNoticePlan::new(None, None);
        let mut live_notice = plan.pending_notice();
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let mut job = make_job(plan, receiver);
        job.cancel();
        job.settle_notice(&mut live_notice, false);
        assert_eq!(
            live_notice, None,
            "cancel without previous notice stays clear"
        );

        // A new unsafe ELF publishes its own notice immediately while pending and
        // keeps it on success; a failed attach restores the old session's notice.
        let plan = HardwareNoticePlan::new(old_notice.clone(), new_unsafe_notice.clone());
        let mut live_notice = plan.pending_notice();
        assert_eq!(live_notice, new_unsafe_notice);
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let job = make_job(plan, receiver);
        job.settle_notice(&mut live_notice, true);
        assert_eq!(live_notice, new_unsafe_notice);

        // ReconnectWithoutRtt installs its notice before starting the attach; that
        // notice is both previous and next, so it survives success and failure.
        let plan = HardwareNoticePlan::new(new_unsafe_notice.clone(), new_unsafe_notice.clone());
        let mut live_notice = plan.pending_notice();
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let job = make_job(plan, receiver);
        job.settle_notice(&mut live_notice, true);
        assert_eq!(live_notice, new_unsafe_notice);
        let plan = HardwareNoticePlan::new(new_unsafe_notice.clone(), new_unsafe_notice.clone());
        let mut live_notice = plan.pending_notice();
        let (_sender, receiver) = std::sync::mpsc::channel::<HardwareConnectResult>();
        let job = make_job(plan, receiver);
        job.settle_notice(&mut live_notice, false);
        assert_eq!(live_notice, new_unsafe_notice);
    }

    #[test]
    fn concurrent_csv_exports_to_same_path_are_serialized_and_atomic() {
        let a = VariableId(1);
        let make_state = |base: f64| {
            let mut st = PipelineState::default();
            for i in 0..20_000u32 {
                st.store.push_scalar(a, i as f64 * 1e-3, base + i as f64);
            }
            Arc::new(parking_lot::RwLock::new(st))
        };
        let state_a = make_state(0.0);
        let state_b = make_state(100_000.0);
        let path = std::env::temp_dir().join(format!(
            "swdscope_csv_concurrent_{}.csv",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let spawn = |state: Arc<parking_lot::RwLock<PipelineState>>,
                     barrier: Arc<std::sync::Barrier>,
                     path: PathBuf| {
            std::thread::spawn(move || {
                let channels = vec![(a, "a".to_string())];
                barrier.wait();
                write_csv_stream_from_store(&state, &channels, &path).unwrap()
            })
        };
        let first = spawn(Arc::clone(&state_a), Arc::clone(&barrier), path.clone());
        let second = spawn(Arc::clone(&state_b), Arc::clone(&barrier), path.clone());
        barrier.wait();
        assert_eq!(first.join().unwrap(), 20_000);
        assert_eq!(second.join().unwrap(), 20_000);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some("timestamp_s,a"));
        let mut values = Vec::new();
        for line in lines {
            let mut cells = line.split(',');
            let _t: f64 = cells.next().unwrap().parse().unwrap();
            values.push(cells.next().unwrap().parse::<f64>().unwrap());
            assert!(cells.next().is_none());
        }
        assert_eq!(values.len(), 20_000);
        assert!(
            values.windows(2).all(|w| w[1] - w[0] == 1.0),
            "final file must be exactly one writer's complete dataset"
        );
        let base = if values[0] >= 100_000.0 {
            100_000.0
        } else {
            0.0
        };
        assert!(
            values
                .iter()
                .enumerate()
                .all(|(i, value)| *value == base + i as f64)
        );
        let _ = std::fs::remove_file(&path);
        // No hidden temporary sibling may be left after the atomic rename.
        let prefix = format!(".{}.swdscope-", path.file_name().unwrap().to_string_lossy());
        let leftovers = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn clustered_csv_export_never_builds_an_oversized_snapshot_window() {
        // The default live ring may be smaller than the 200k export budget; use a
        // larger store here so one time cluster can actually contain >200k samples.
        let mut st = PipelineState {
            store: swdscope_timeseries::TimeSeriesStore::with_channel_capacity(1_048_576),
            ..Default::default()
        };
        let a = VariableId(1);
        // 210k samples in a tiny first cluster plus 10k far later. The old fixed
        // equal-time two-window split copied all 210k into the first snapshot.
        for i in 0..210_000u32 {
            st.store.push_scalar(a, i as f64 * 1e-9, i as f64);
        }
        for i in 0..10_000u32 {
            st.store
                .push_scalar(a, 100.0 + i as f64 * 1e-6, 500_000.0 + i as f64);
        }
        let state = parking_lot::RwLock::new(st);
        let channels = vec![(a, "a".to_string())];
        let path =
            std::env::temp_dir().join(format!("swdscope_csv_clustered_{}.csv", std::process::id()));
        let (rows, max_window) =
            write_csv_stream_from_store_report(&state, &channels, &path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, 220_000);
        assert!(
            max_window <= CSV_EXPORT_WINDOW_SAMPLES,
            "one snapshot window copied {max_window} samples (budget {CSV_EXPORT_WINDOW_SAMPLES})"
        );
        assert!(max_window > 0);
    }

    #[test]
    fn failed_atomic_csv_rename_removes_private_temp_file() {
        let mut st = PipelineState::default();
        let a = VariableId(1);
        st.store.push_scalar(a, 0.0, 1.0);
        st.store.push_scalar(a, 1.0, 2.0);
        let state = parking_lot::RwLock::new(st);
        let channels = vec![(a, "a".to_string())];
        let dir = std::env::temp_dir().join(format!("swdscope_csv_failure_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Renaming a file over a non-empty directory fails on Windows and Unix.
        let target = dir.join("occupied.csv");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"existing").unwrap();
        let err = write_csv_stream_from_store(&state, &channels, &target);
        assert!(err.is_err());
        assert!(target.join("keep.txt").exists());
        let prefix = ".occupied.csv.swdscope-";
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gui_step_5a_is_a_real_transient_not_an_instant_baseline_jump() {
        let table = MockFocMotorTarget::build_symbol_table();
        let target_var = table
            .resolve_path("g_motor_ctrl.foc[0].target_iq")
            .expect("mock target_iq symbol");
        let iq_var = table
            .resolve_path("g_motor_ctrl.foc[0].i_q")
            .expect("mock iq symbol");
        let target_id = VariableId(1);
        let iq_id = VariableId(2);
        let io = TransportWorkerHandle::spawn(
            Box::new(MockFocMotorTarget::from_symbol_table(&table)),
            vec![
                ActiveVar {
                    id: target_id,
                    var: target_var.clone(),
                },
                ActiveVar {
                    id: iq_id,
                    var: iq_var,
                },
            ],
            TransportWorkerConfig {
                poll_rate_hz: 2000,
                max_coalesce_gap: 64,
                max_coalesce_chunk: 1024,
                memory_regions: table.memory_regions.clone(),
                batch_channel_capacity: 1024,
            },
        )
        .expect("spawn mock transport worker");
        let pipe = PipelineWorkerHandle::spawn(
            io.batch_receiver().clone(),
            io.aux_receiver().clone(),
            TriggerConfig::default(),
            None,
        )
        .expect("spawn pipeline worker");

        // Wait for a healthy live stream (the Mock auto-step excitation starts
        // near its default 3A operating point; Step 5A itself preconditions 0A).
        let deadline = Instant::now() + Duration::from_secs(4);
        let baseline_count = loop {
            let st = pipe.state().read();
            let iq_len = st.store.channel(iq_id).map(|c| c.len()).unwrap_or(0);
            let iq_latest = st
                .store
                .channel(iq_id)
                .and_then(|c| c.latest())
                .map(|(_, y)| y);
            if iq_len >= 50 && iq_latest.is_some_and(f64::is_finite) {
                break iq_len;
            }
            drop(st);
            assert!(Instant::now() < deadline, "mock live stream never started");
            std::thread::sleep(Duration::from_millis(2));
        };

        enqueue_mock_five_amp_step(&io, target_id, &target_var, None);

        let deadline = Instant::now() + Duration::from_secs(5);
        let (new_iq, final_target) = loop {
            let st = pipe.state().read();
            let target_latest = st
                .store
                .channel(target_id)
                .and_then(|c| c.latest())
                .map(|(_, y)| y);
            if let Some(buffer) = st.store.channel(iq_id)
                && buffer.len() > baseline_count + 20
                && target_latest.is_some_and(|v| (v - 5.0).abs() < 1e-4)
                && buffer.latest().is_some_and(|(_, v)| v > 4.5)
            {
                break (
                    (baseline_count..buffer.len())
                        .map(|i| buffer.get(i).unwrap().1)
                        .collect::<Vec<_>>(),
                    target_latest.unwrap(),
                );
            }
            drop(st);
            assert!(
                Instant::now() < deadline,
                "step did not drive target_iq to 5A"
            );
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!((final_target - 5.0).abs() < 1e-4);
        let minimum_after_step = new_iq.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            minimum_after_step < 1.0,
            "i_q jumped immediately to the new 5A baseline instead of starting from the 0A preconditioned steady state: min={minimum_after_step}"
        );
        assert!(
            new_iq.iter().any(|v| *v > 4.5),
            "closed-loop i_q should rise towards the written 5A target"
        );
        io.send_cmd(ControlCmd::Shutdown);
    }

    #[test]
    fn pending_binding_state_machine_handles_cancel_static_edit_save_and_reconnect() {
        // 1. Offline trigger cancel clears pending; later discovery cannot re-enable it.
        let mut pending_trigger = Some(("iq".to_string(), true));
        let mut trigger_cfg = TriggerConfig {
            enabled: false,
            source_path: Some("iq".into()),
            ..TriggerConfig::default()
        };
        clear_pending_on_user_change(&mut pending_trigger, true);
        assert!(pending_trigger.is_none());
        assert!(!restore_pending_trigger_binding(
            &mut pending_trigger,
            &mut trigger_cfg,
            Some(VariableId(10_000)),
        ));
        assert!(!trigger_cfg.enabled);
        let saved_trigger = trigger_for_save(&trigger_cfg, &pending_trigger);
        assert!(!saved_trigger.enabled);

        // 2. Explicit static FFT / XY selections clear pending and are never overwritten.
        let mut pending_fft = Some("proto:iq".to_string());
        let mut active_fft = Some(VariableId(2));
        clear_pending_on_user_change(&mut pending_fft, true);
        assert!(pending_fft.is_none());
        assert!(!restore_pending_selector_binding(
            &mut pending_fft,
            &mut active_fft,
            Some(VariableId(10_000)),
        ));
        assert_eq!(active_fft, Some(VariableId(2)));

        for (pending, active_value) in [("xy_x", 3u32), ("xy_y", 4u32)] {
            let mut pending_xy = Some("proto:iq".to_string());
            let mut active_xy = Some(VariableId(active_value));
            clear_pending_on_user_change(&mut pending_xy, true);
            assert!(pending_xy.is_none(), "{pending} should clear");
            restore_pending_selector_binding(
                &mut pending_xy,
                &mut active_xy,
                Some(VariableId(10_000)),
            );
            assert_eq!(
                active_xy,
                Some(VariableId(active_value)),
                "{pending} static edit"
            );
        }

        // 3. Disconnect remembers dynamic selection, clears the active ID and persists
        //    pending even if a temporary static placeholder is currently displayed.
        let mut pending_save = None;
        assert!(remember_pending_selector(
            Some("proto:iq".to_string()),
            &mut pending_save
        ));
        assert_eq!(
            selector_for_save(Some("static_first".to_string()), &pending_save).as_deref(),
            Some("proto:iq")
        );
        let placeholder_cfg = TriggerConfig {
            enabled: false,
            source_path: None,
            ..TriggerConfig::default()
        };
        let pending_saved_trigger = Some(("iq".to_string(), true));
        let saved = trigger_for_save(&placeholder_cfg, &pending_saved_trigger);
        assert_eq!(saved.source_path.as_deref(), Some("iq"));
        assert!(saved.enabled);

        // 4. Hardware/manual reconnect with a fresh pipeline: old ID 10000 may now be
        //    another channel ("vbus"); pending "proto:iq" stays unresolved and the
        //    active binding stays empty until iq is actually discovered at a new ID.
        let mut pending_reconnect = None;
        assert!(remember_pending_selector(
            Some("proto:iq".to_string()),
            &mut pending_reconnect
        ));
        let mut active_reconnect: Option<VariableId> = None;
        assert!(!restore_pending_selector_binding(
            &mut pending_reconnect,
            &mut active_reconnect,
            None,
        ));
        assert_eq!(active_reconnect, None, "must not alias new ID 10000");
        assert_eq!(pending_reconnect.as_deref(), Some("proto:iq"));
        assert!(restore_pending_selector_binding(
            &mut pending_reconnect,
            &mut active_reconnect,
            Some(VariableId(10_001)),
        ));
        assert_eq!(active_reconnect, Some(VariableId(10_001)));
        assert!(pending_reconnect.is_none());
    }

    #[test]
    fn exact_integer_apply_failure_keeps_text_dirty_and_inline_error() {
        let mut text = "not-an-int".to_string();
        let mut dirty = true;
        let mut inline_error = None;
        assert!(
            apply_exact_integer_input(
                ScalarSpec::U64,
                &mut text,
                &mut dirty,
                &mut inline_error,
                None
            )
            .is_err()
        );
        assert_eq!(text, "not-an-int");
        assert!(dirty);
        assert!(
            inline_error
                .as_deref()
                .is_some_and(|e| e.contains("unsigned"))
        );
        // Mirrors the UI refresh guard: dirty input is not overwritten by live values.
        if !dirty {
            text = "42".to_string();
        }
        assert_eq!(text, "not-an-int");

        // A second Apply on the same invalid text still keeps it and the error.
        assert!(
            apply_exact_integer_input(
                ScalarSpec::U64,
                &mut text,
                &mut dirty,
                &mut inline_error,
                None
            )
            .is_err()
        );
        assert_eq!(text, "not-an-int");
        assert!(dirty);

        // Out-of-range input is rejected without clearing dirty either.
        let mut ranged_text = "123".to_string();
        let mut ranged_dirty = true;
        let mut ranged_error = None;
        assert!(
            apply_exact_integer_input(
                ScalarSpec::U64,
                &mut ranged_text,
                &mut ranged_dirty,
                &mut ranged_error,
                Some((0.0, 100.0))
            )
            .is_err()
        );
        assert_eq!(ranged_text, "123");
        assert!(ranged_dirty);
        assert!(ranged_error.as_deref().is_some_and(|e| e.contains("range")));

        // Only an accepted parse clears dirty/error and normalizes the text.
        let mut ok_text = " 00042 ".to_string();
        let mut ok_dirty = true;
        let mut ok_error = Some("stale error".to_string());
        let value = apply_exact_integer_input(
            ScalarSpec::U64,
            &mut ok_text,
            &mut ok_dirty,
            &mut ok_error,
            Some((0.0, 100.0)),
        )
        .unwrap();
        assert_eq!(value, ScalarValue::Unsigned(42));
        assert_eq!(ok_text, "42");
        assert!(!ok_dirty);
        assert!(ok_error.is_none());
    }

    #[test]
    fn csv_export_keeps_same_logical_event_channels_on_one_row() {
        let pipe = PipelineWorkerHandle::spawn_standalone(TriggerConfig::default(), None).unwrap();
        pipe.send_cmd(PipelineCmd::InjectTextBytes {
            source: "csv-export".into(),
            bytes: b"time_s,a,b,c\n0,1,2,3\n0,4,5,6\n".to_vec(),
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let (a, b, c) = loop {
            let st = pipe.state().read();
            let ids = ["a", "b", "c"].map(|name| st.dynamic_channels.get(name).copied());
            if let [Some(a), Some(b), Some(c)] = ids
                && [a, b, c].iter().all(|id| {
                    st.store
                        .channel(*id)
                        .is_some_and(|buffer| buffer.len() >= 2)
                })
            {
                break (a, b, c);
            }
            drop(st);
            assert!(Instant::now() < deadline, "CSV rows not delivered");
            std::thread::sleep(Duration::from_millis(2));
        };
        let state = pipe.state_handle();
        let channels = vec![
            (a, "a".to_string()),
            (b, "b".to_string()),
            (c, "c".to_string()),
        ];
        let path = std::env::temp_dir().join(format!(
            "swdscope_csv_logical_event_{}.csv",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let rows = write_csv_stream_from_store(&state, &channels, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        // Two logical rows (duplicate raw advances once for the next row only).
        assert_eq!(rows, 2);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "timestamp_s,a,b,c");
        for line in &lines[1..] {
            let cells: Vec<&str> = line.split(',').collect();
            assert_eq!(cells.len(), 4, "exported row split unexpectedly: {line}");
            assert!(cells.iter().all(|cell| !cell.is_empty()));
        }
    }

    #[test]
    fn csv_export_path_lock_table_reclaims_unused_entries() {
        let path = std::env::temp_dir().join(format!(
            "swdscope_csv_lock_reclaim_{}.csv",
            std::process::id()
        ));
        let key = csv_export_path_key(&path);
        {
            let lock = csv_export_lock_for_path(&path);
            let same = csv_export_lock_for_path(&path);
            assert!(Arc::ptr_eq(&lock, &same));
            drop(same);
            let locks = CSV_EXPORT_PATH_LOCKS.get().unwrap();
            let map = locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(
                map.get(&key).and_then(Weak::upgrade).is_some(),
                "live export lock must remain in table"
            );
        }
        let _ = csv_export_live_lock_count();
        let locks = CSV_EXPORT_PATH_LOCKS.get().unwrap();
        let map = locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            map.get(&key).and_then(Weak::upgrade).is_none(),
            "dropped export lock entry must be reclaimed"
        );
    }

    #[test]
    fn desktop_rtt_startup_refuses_unsafe_elf_symbol_without_full_scan() {
        let table_with_rtt = |addr: Option<u64>| {
            let mut table = SymbolTable::default();
            if let Some(address) = addr {
                table.roots.push(SymbolNode {
                    name: "_SEGGER_RTT".into(),
                    canonical_path: "_SEGGER_RTT".into(),
                    type_name: String::new(),
                    address,
                    kind: SymbolNodeKind::Struct {
                        children: Vec::new(),
                    },
                });
            }
            table
        };

        // Safe ELF symbol: exact-address attach, never scan.
        let safe_addr = 0x2000_0100u64;
        let safe = DesktopRttStartup::from_elf(&table_with_rtt(Some(safe_addr)), &[], true);
        assert_eq!(safe, DesktopRttStartup::EnabledExact(safe_addr));
        assert_eq!(safe.probe_args(), (true, Some(safe_addr)));
        assert!(safe.notice().is_none());
        assert_eq!(
            rtt_reload_action(safe, true, Some(true)),
            RttReloadAction::SetAddress(Some(safe_addr))
        );
        assert_eq!(
            rtt_reload_action(safe, true, Some(false)),
            RttReloadAction::ReconnectWithRtt(Some(safe_addr))
        );
        // Worst legal probe-rs RTT header bound: 24-byte header + 510 * 32.
        assert_eq!(RTT_CB_SAFETY_BYTES, 16_344);
        assert_eq!(RTT_CB_SAFETY_BYTES, 24 + 510 * 32);
        // A symbol near the end of verified SRAM is only safe when the complete
        // conservative control block fits (not merely the first 4 bytes).
        let edge_region = |end: u64| {
            vec![MemoryRegion {
                name: "sram".into(),
                start: 0x2000_0000,
                end,
                kind: swdscope_core::MemoryRegionKind::Sram,
                writable: true,
            }]
        };
        let short_sram = edge_region(safe_addr + (RTT_CB_SAFETY_BYTES as u64 - 1));
        let too_short =
            DesktopRttStartup::from_elf(&table_with_rtt(Some(safe_addr)), &short_sram, true);
        assert_eq!(too_short, DesktopRttStartup::DisabledUnsafe(safe_addr));
        assert_eq!(too_short.probe_args(), (false, None));
        assert!(too_short.notice().is_some());
        let exact_sram = edge_region(safe_addr + RTT_CB_SAFETY_BYTES as u64);
        let exact_fit =
            DesktopRttStartup::from_elf(&table_with_rtt(Some(safe_addr)), &exact_sram, true);
        assert_eq!(exact_fit, DesktopRttStartup::EnabledExact(safe_addr));

        // No symbol at all: desktop's documented automatic-scan fallback remains.
        let missing = DesktopRttStartup::from_elf(&table_with_rtt(None), &[], true);
        assert_eq!(missing, DesktopRttStartup::EnabledAutoScan);
        assert_eq!(missing.probe_args(), (true, None));
        assert_eq!(
            rtt_reload_action(missing, true, Some(true)),
            RttReloadAction::SetAddress(None)
        );
        assert_eq!(
            rtt_reload_action(missing, true, Some(false)),
            RttReloadAction::ReconnectWithRtt(None)
        );

        // Symbol present but outside verified safe SRAM: disable RTT with a notice.
        // Must never collapse to (true, None) / FullScan or SetAddress(None) on reload.
        let unsafe_addr = 0x4000_0100u64;
        let refused = DesktopRttStartup::from_elf(&table_with_rtt(Some(unsafe_addr)), &[], true);
        assert_eq!(refused, DesktopRttStartup::DisabledUnsafe(unsafe_addr));
        assert_eq!(refused.probe_args(), (false, None));
        let notice = refused.notice().expect("unsafe RTT must report a notice");
        assert!(notice.contains("_SEGGER_RTT"), "{notice}");
        assert!(notice.contains("0x40000100"), "{notice}");
        assert!(notice.contains("safe SRAM"), "{notice}");
        assert!(notice.contains("refusing"), "{notice}");
        assert_eq!(
            rtt_reload_action(refused, true, Some(true)),
            RttReloadAction::ReconnectWithoutRtt
        );
        // A hardware session already created with enable_rtt=false (e.g. its first
        // ELF was unsafe) must NOT disconnect/reconnect on every ordinary reload
        // that still maps _SEGGER_RTT to an unsafe address.
        assert_eq!(
            rtt_reload_action(refused, true, Some(false)),
            RttReloadAction::None
        );
        assert_eq!(
            rtt_reload_action(refused, false, None),
            RttReloadAction::None
        );
        assert_eq!(
            rtt_reload_action(refused, true, None),
            RttReloadAction::None
        );
        assert!(!refused.probe_args().0);

        // Explicitly disabled configuration never enables RTT even with a safe symbol.
        let disabled = DesktopRttStartup::from_elf(&table_with_rtt(Some(safe_addr)), &[], false);
        assert_eq!(disabled, DesktopRttStartup::DisabledByUser);
        assert_eq!(disabled.probe_args(), (false, None));
        assert_eq!(
            rtt_reload_action(disabled, true, Some(false)),
            RttReloadAction::SetAddress(None),
            "explicitly disabling RTT must never trigger a reconnect"
        );
    }

    #[cfg(unix)]
    #[test]
    fn csv_export_temp_and_final_files_are_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt as _;

        let mut st = PipelineState::default();
        let a = VariableId(1);
        st.store.push_scalar(a, 0.0, 1.0);
        st.store.push_scalar(a, 1.0, 2.0);
        let state = parking_lot::RwLock::new(st);
        let channels = vec![(a, "a".to_string())];
        let path =
            std::env::temp_dir().join(format!("swdscope_csv_unix_mode_{}.csv", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (temp_path, file) = create_csv_temp_file(&path).unwrap();
        let temp_mode = file.metadata().unwrap().permissions().mode() & 0o777;
        drop(file);
        let _ = std::fs::remove_file(&temp_path);
        assert_eq!(temp_mode, 0o600, "temporary CSV file must be owner-only");
        let rows = write_csv_stream_from_store(&state, &channels, &path).unwrap();
        let final_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_file(&path);
        assert_eq!(rows, 2);
        assert_eq!(
            final_mode, 0o600,
            "renamed CSV file must keep owner-only mode"
        );
    }

    #[test]
    fn reconnect_without_rtt_preserves_stop_and_paused_fresh_workers_reject_writes() {
        // 1. Reload decision: only a hardware session actually created with RTT
        //    enabled needs the automatic reconnect; a session already running at
        //    enable_rtt=false stays connected on every equally-unsafe ELF reload.
        let unsafe_elf = DesktopRttStartup::DisabledUnsafe(0x4000_0100);
        assert_eq!(
            rtt_reload_action(unsafe_elf, true, Some(true)),
            RttReloadAction::ReconnectWithoutRtt
        );
        assert_eq!(
            rtt_reload_action(unsafe_elf, true, Some(false)),
            RttReloadAction::None
        );
        assert_eq!(
            rtt_reload_action(unsafe_elf, false, None),
            RttReloadAction::None
        );

        // 2. STOP + manual view freeze survive the disconnect/reconnect boundary.
        let preserve = AcquisitionFreeze::capture(true, true);
        assert_eq!(
            preserve,
            AcquisitionFreeze {
                paused: true,
                scope_frozen: true
            }
        );
        // disconnect() clears the UI pause flag and drops the old worker pair.
        let mut restored_paused = false;
        let mut restored_frozen = false;
        preserve.restore_to_fresh_workers(None, None, &mut restored_frozen, &mut restored_paused);
        assert!(restored_paused, "ReconnectWithoutRtt must never resume");
        assert!(restored_frozen, "manual view freeze must restore with STOP");
        // A running session keeps the normal auto-follow view after reconnect.
        assert_eq!(
            AcquisitionFreeze::capture(false, true),
            AcquisitionFreeze::default()
        );

        // 3. Real fresh workers (Mock transport; no hardware probe available):
        //    adopting under a preserved STOP sends Pause / SetPaused(true);
        //    a tuning write is rejected and never reaches the target.
        let table = MockFocMotorTarget::build_symbol_table();
        let var = table
            .resolve_path("g_motor_ctrl.iq_pid.kp")
            .expect("mock kp symbol");
        let id = VariableId(1);
        let io = TransportWorkerHandle::spawn(
            Box::new(MockFocMotorTarget::from_symbol_table(&table)),
            vec![ActiveVar {
                id,
                var: var.clone(),
            }],
            TransportWorkerConfig {
                poll_rate_hz: 2000,
                max_coalesce_gap: 64,
                max_coalesce_chunk: 1024,
                memory_regions: table.memory_regions.clone(),
                batch_channel_capacity: 1024,
            },
        )
        .expect("spawn fresh mock transport worker");
        let pipe = PipelineWorkerHandle::spawn(
            io.batch_receiver().clone(),
            io.aux_receiver().clone(),
            TriggerConfig::default(),
            None,
        )
        .expect("spawn fresh pipeline worker");
        let mut ui_paused = false;
        let mut ui_frozen = false;
        preserve.restore_to_fresh_workers(Some(&io), Some(&pipe), &mut ui_frozen, &mut ui_paused);
        assert!(ui_paused && ui_frozen);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !(io.stats_snapshot().paused && pipe.state().read().paused) {
            assert!(
                Instant::now() < deadline,
                "fresh workers never acknowledged the preserved STOP"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // Pipeline is paused: anything the fresh I/O worker queued before Pause
        // acknowledgement is discarded, so the store stops growing.
        let samples_at_pause = pipe
            .state()
            .read()
            .store
            .channel(id)
            .map(|buffer| buffer.len())
            .unwrap_or(0);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            pipe.state()
                .read()
                .store
                .channel(id)
                .map(|buffer| buffer.len())
                .unwrap_or(0),
            samples_at_pause,
            "paused pipeline must not ingest samples after STOP is preserved"
        );
        // Live tuning write is rejected by the paused transport write gate.
        io.send_write(WriteCommand {
            var_id: id,
            var: var.clone(),
            value: ScalarValue::Float(2.0),
            allowed_range: None,
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut receipts = Vec::new();
        while receipts.is_empty() {
            receipts.extend(io.take_write_feedback());
            assert!(
                Instant::now() < deadline,
                "paused write produced no rejection receipt"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            receipts
                .iter()
                .all(|receipt| !receipt.ok && receipt.message.contains("paused (STOP)")),
            "paused write must be rejected: {receipts:?}"
        );
        assert_eq!(io.stats_snapshot().write_count, 0);
        assert!(io.diagnostics_snapshot().write_rejected_paused >= 1);
        io.send_cmd(ControlCmd::Shutdown);
    }

    #[test]
    fn rtt_reload_reenables_rtt_for_unsafe_session_after_safe_elf_and_preserves_stop() {
        let safe_addr = 0x2000_0100u64;
        let unsafe_elf = DesktopRttStartup::DisabledUnsafe(0x4000_0100);
        let safe_exact = DesktopRttStartup::EnabledExact(safe_addr);
        let safe_auto = DesktopRttStartup::EnabledAutoScan;
        // An unsafe session runs with enable_rtt=false. SetRttAddress is a no-op
        // there, so a later safe ELF must reconnect with RTT enabled.
        assert_eq!(
            rtt_reload_action(safe_exact, true, Some(false)),
            RttReloadAction::ReconnectWithRtt(Some(safe_addr))
        );
        assert_eq!(safe_exact.probe_args(), (true, Some(safe_addr)));
        assert_eq!(
            rtt_reload_action(safe_auto, true, Some(false)),
            RttReloadAction::ReconnectWithRtt(None)
        );
        assert_eq!(safe_auto.probe_args(), (true, None));
        // Explicitly disabled RTT must never trigger a reconnect.
        assert_eq!(
            rtt_reload_action(DesktopRttStartup::DisabledByUser, true, Some(false)),
            RttReloadAction::SetAddress(None)
        );
        // Staying unsafe on an already unsafe session still does not reconnect;
        // an RTT-enabled unsafe session still reconnects without RTT.
        assert_eq!(
            rtt_reload_action(unsafe_elf, true, Some(false)),
            RttReloadAction::None
        );
        assert_eq!(
            rtt_reload_action(unsafe_elf, true, Some(true)),
            RttReloadAction::ReconnectWithoutRtt
        );
        // STOP + manual view freeze must survive the RTT-enabling reconnect.
        let preserve = AcquisitionFreeze::capture(true, true);
        assert_eq!(
            preserve,
            AcquisitionFreeze {
                paused: true,
                scope_frozen: true
            }
        );
    }

    #[test]
    fn inflight_hardware_connect_follows_latest_stop_run_intent_on_adoption() {
        let table = MockFocMotorTarget::build_symbol_table();
        let var = table
            .resolve_path("g_motor_ctrl.iq_pid.kp")
            .expect("mock kp symbol");
        let id = VariableId(1);
        let spawn_pair = |paused: bool| {
            let io = TransportWorkerHandle::spawn_with_initial_paused(
                Box::new(MockFocMotorTarget::from_symbol_table(&table)),
                vec![ActiveVar {
                    id,
                    var: var.clone(),
                }],
                TransportWorkerConfig {
                    poll_rate_hz: 2000,
                    max_coalesce_gap: 64,
                    max_coalesce_chunk: 1024,
                    memory_regions: table.memory_regions.clone(),
                    batch_channel_capacity: 1024,
                },
                paused,
            )
            .expect("spawn mock transport with initial pause state");
            let pipe = PipelineWorkerHandle::spawn_with_initial_paused(
                io.batch_receiver().clone(),
                io.aux_receiver().clone(),
                TriggerConfig::default(),
                None,
                paused,
            )
            .expect("spawn pipeline with initial pause state");
            (io, pipe)
        };

        // Case 1: connect launched while STOP was active, then the user clicks RUN.
        let (_sender, receiver) = std::sync::mpsc::channel();
        let mut job = HardwareConnectJob {
            receiver,
            cancelled: false,
            label: "probe".into(),
            preserve: AcquisitionFreeze::capture(true, true),
            rtt_enabled: true,
            notice: HardwareNoticePlan::default(),
        };
        // RUN during the in-flight attach updates the UI fields and pending job.
        let run_preserve = job.sync_preserve(false, false);
        assert_eq!(run_preserve, AcquisitionFreeze::default());
        assert_eq!(job.preserve, AcquisitionFreeze::default());
        let (io, pipe) = spawn_pair(run_preserve.paused);
        assert!(!io.stats_snapshot().paused);
        assert!(!pipe.state().read().paused);
        assert!(
            io.batch_receiver()
                .recv_timeout(Duration::from_secs(2))
                .is_ok(),
            "RUN during connect must leave the adopted worker running"
        );
        io.send_cmd(ControlCmd::Shutdown);
        drop(io);
        drop(pipe);

        // Case 2: connect launched while RUNning, then the user clicks STOP.
        let (_sender, receiver) = std::sync::mpsc::channel();
        let mut job = HardwareConnectJob {
            receiver,
            cancelled: false,
            label: "probe".into(),
            preserve: AcquisitionFreeze::default(),
            rtt_enabled: true,
            notice: HardwareNoticePlan::default(),
        };
        // STOP during the in-flight attach updates the UI fields and pending job.
        let stop_preserve = job.sync_preserve(true, true);
        assert_eq!(
            stop_preserve,
            AcquisitionFreeze {
                paused: true,
                scope_frozen: true
            }
        );
        assert_eq!(job.preserve, stop_preserve);
        let (io, pipe) = spawn_pair(stop_preserve.paused);
        assert!(io.stats_snapshot().paused);
        assert!(pipe.state().read().paused);
        io.send_write(WriteCommand {
            var_id: id,
            var,
            value: ScalarValue::Float(2.0),
            allowed_range: None,
        });
        let receipts = io.take_write_feedback();
        assert!(
            receipts
                .iter()
                .all(|receipt| !receipt.ok && receipt.message.contains("paused (STOP)")),
            "STOP during connect must keep fresh-worker writes rejected: {receipts:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            pipe.state()
                .read()
                .store
                .channel(id)
                .is_none_or(|buffer| buffer.is_empty()),
            "STOP during connect must prevent samples before any async Pause ack"
        );
        io.send_cmd(ControlCmd::Shutdown);
    }

    #[test]
    fn static_trigger_intent_survives_elf_error_and_restores_only_when_resolved() {
        let mut trigger_cfg = TriggerConfig {
            enabled: true,
            source_path: Some("g_motor.iq".into()),
            ..TriggerConfig::default()
        };
        let mut pending = None;
        let watched = vec!["g_motor.iq".to_string(), "g_motor.id".to_string()];
        assert!(remember_static_trigger_before_elf_error(
            &mut trigger_cfg,
            &mut pending,
            &watched
        ));
        assert_eq!(pending, Some(("g_motor.iq".to_string(), true)));
        assert!(trigger_cfg.source_path.is_none());
        assert!(!trigger_cfg.enabled);
        // While the reloaded ELF still lacks the symbol, the pending intent is
        // not consumed and the trigger remains disabled.
        assert!(!restore_pending_trigger_binding(
            &mut pending,
            &mut trigger_cfg,
            None
        ));
        assert_eq!(pending, Some(("g_motor.iq".to_string(), true)));
        assert!(trigger_cfg.source_path.is_none());
        assert!(!trigger_cfg.enabled);
        // Saving while unresolved still persists the user's choice.
        let saved = trigger_for_save(&trigger_cfg, &pending);
        assert_eq!(saved.source_path.as_deref(), Some("g_motor.iq"));
        assert!(saved.enabled);
        // Once the remapped symbol resolves, the binding is restored and pushed.
        assert!(restore_pending_trigger_binding(
            &mut pending,
            &mut trigger_cfg,
            Some(VariableId(1))
        ));
        assert!(pending.is_none());
        assert_eq!(trigger_cfg.source_path.as_deref(), Some("g_motor.iq"));
        assert!(trigger_cfg.enabled);

        // Disabled static selection keeps its path but stays disabled.
        let mut disabled_cfg = TriggerConfig {
            enabled: false,
            source_path: Some("g_motor.id".into()),
            ..TriggerConfig::default()
        };
        let mut disabled_pending = None;
        assert!(remember_static_trigger_before_elf_error(
            &mut disabled_cfg,
            &mut disabled_pending,
            &watched
        ));
        assert_eq!(disabled_pending, Some(("g_motor.id".to_string(), false)));
        assert!(restore_pending_trigger_binding(
            &mut disabled_pending,
            &mut disabled_cfg,
            Some(VariableId(2))
        ));
        assert_eq!(disabled_cfg.source_path.as_deref(), Some("g_motor.id"));
        assert!(!disabled_cfg.enabled);

        // A dynamic protocol source is not captured by the static helper; the
        // existing remember_dynamic_bindings path owns that case.
        let mut dynamic_cfg = TriggerConfig {
            enabled: true,
            source_path: Some("iq".into()),
            ..TriggerConfig::default()
        };
        let mut dynamic_pending = None;
        assert!(!remember_static_trigger_before_elf_error(
            &mut dynamic_cfg,
            &mut dynamic_pending,
            &watched
        ));
        assert_eq!(dynamic_cfg.source_path.as_deref(), Some("iq"));
        assert!(dynamic_pending.is_none());
    }

    fn egui_raw_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 200.0),
            )),
            events,
            ..Default::default()
        }
    }

    fn primary_button_event(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn real_egui_click_on_none_selector_clears_pending_when_value_is_already_none() {
        let ctx = egui::Context::default();
        let mut active: Option<VariableId> = None;
        let mut pending: Option<String> = Some("proto:iq".into());
        let mut rect = egui::Rect::NOTHING;
        let mut clicked_any = false;
        let run = |events: Vec<egui::Event>,
                   active: &mut Option<VariableId>,
                   pending: &mut Option<String>,
                   rect: &mut egui::Rect,
                   clicked_any: &mut bool| {
            let mut output = ctx.run_ui(egui_raw_input(events), |ui| {
                let response = selector_none_option(ui, active, pending);
                *rect = response.rect;
                *clicked_any |= response.clicked();
            });
            // Headless test: no renderer consumes the font atlas delta.
            output.textures_delta.clear();
        };
        // Frame 1: layout with no input. Automatic sync is not a user action and
        // must leave the pending selector intact.
        run(
            Vec::new(),
            &mut active,
            &mut pending,
            &mut rect,
            &mut clicked_any,
        );
        assert!(!clicked_any);
        assert_eq!(pending.as_deref(), Some("proto:iq"));
        assert!(rect.is_positive(), "widget rect not laid out: {rect:?}");
        let center = rect.center();
        // Frame 2/3: real pointer press + release on `<none>`. The value is
        // already None (`None -> None` yields `changed() == false`), yet the
        // user click must still cancel the pending selector.
        run(
            vec![
                egui::Event::PointerMoved(center),
                primary_button_event(center, true),
            ],
            &mut active,
            &mut pending,
            &mut rect,
            &mut clicked_any,
        );
        run(
            vec![primary_button_event(center, false)],
            &mut active,
            &mut pending,
            &mut rect,
            &mut clicked_any,
        );
        assert!(
            clicked_any,
            "real egui click on <none> must report clicked()"
        );
        assert!(active.is_none());
        assert!(
            pending.is_none(),
            "clicking <none> while already None must still clear pending selector"
        );
    }

    #[test]
    fn real_egui_click_on_trigger_checkbox_cancels_pending_trigger_intent() {
        let ctx = egui::Context::default();
        let mut enabled = false;
        let mut pending: Option<(String, bool)> = Some(("iq".to_string(), true));
        let mut rect = egui::Rect::NOTHING;
        let mut clicked_any = false;
        let mut changed_any = false;
        let run = |events: Vec<egui::Event>,
                   enabled: &mut bool,
                   pending: &mut Option<(String, bool)>,
                   rect: &mut egui::Rect,
                   clicked_any: &mut bool,
                   changed_any: &mut bool| {
            let mut output = ctx.run_ui(egui_raw_input(events), |ui| {
                let response = ui.checkbox(enabled, "Trigger");
                *rect = response.rect;
                let clicked = response.clicked();
                let changed = response.changed();
                *clicked_any |= clicked;
                *changed_any |= changed;
                // Mirrors render_top_toolbar: a checkbox toggle is an explicit
                // user choice and clears any remembered pending trigger intent.
                clear_pending_on_user_change(pending, clicked || changed);
            });
            output.textures_delta.clear();
        };
        run(
            Vec::new(),
            &mut enabled,
            &mut pending,
            &mut rect,
            &mut clicked_any,
            &mut changed_any,
        );
        assert_eq!(pending, Some(("iq".to_string(), true)));
        assert!(rect.is_positive());
        let center = rect.center();
        run(
            vec![
                egui::Event::PointerMoved(center),
                primary_button_event(center, true),
            ],
            &mut enabled,
            &mut pending,
            &mut rect,
            &mut clicked_any,
            &mut changed_any,
        );
        run(
            vec![primary_button_event(center, false)],
            &mut enabled,
            &mut pending,
            &mut rect,
            &mut clicked_any,
            &mut changed_any,
        );
        assert!(clicked_any && changed_any);
        assert!(enabled);
        assert!(
            pending.is_none(),
            "checking Trigger must cancel pending intent"
        );

        // Re-arm a pending intent, then click the checked checkbox off again:
        // the cancel path works in both toggle directions.
        pending = Some(("iq".to_string(), true));
        clicked_any = false;
        changed_any = false;
        run(
            vec![
                egui::Event::PointerMoved(center),
                primary_button_event(center, true),
            ],
            &mut enabled,
            &mut pending,
            &mut rect,
            &mut clicked_any,
            &mut changed_any,
        );
        run(
            vec![primary_button_event(center, false)],
            &mut enabled,
            &mut pending,
            &mut rect,
            &mut clicked_any,
            &mut changed_any,
        );
        assert!(clicked_any && changed_any);
        assert!(!enabled);
        assert!(
            pending.is_none(),
            "unchecking Trigger must also cancel pending intent"
        );
    }
}
