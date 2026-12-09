use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Color32, RichText, Ui};
use egui_plot::{HLine, Legend, Line, Plot, PlotPoints, VLine};
use swdscope_core::{
    ActiveVar, ChannelConfig, ControlCmd, MemoryRegion, ProjectConfig, ScalarSpec, ScalarValue,
    SymbolNode, SymbolNodeKind, SymbolTable, TransportKindConfig, TriggerCondition, TriggerConfig,
    TriggerMode, VariableId, WatchVariable, WriteCommand,
};
use swdscope_elf::{ElfHotReloader, ElfReloadEvent, parse_elf_file};
use swdscope_protocol::{BinaryFrameDecoder, ProtocolConfig};
use swdscope_timeseries::{TriggerState, WindowFunction, compute_fft_spectrum};
use swdscope_trace::{
    DEFAULT_PERFETTO_PORT, PerfettoHttpBridge, encode_pftrace, open_url_in_browser,
    write_pftrace_file,
};
use swdscope_transport::{
    MockFocMotorTarget, ProbeInfoSummary, ProbeRsBackend, SerialReaderWorker, TargetTransport,
    TransportWorkerConfig, TransportWorkerHandle, list_available_probes, list_serial_ports,
};

use crate::panels::{WorkbenchPane, create_default_tile_tree};
use crate::pipeline::{PipelineCmd, PipelineWorkerHandle};
use crate::theme::{apply_industrial_dark_theme, color32_from_rgb, trace_color};

/// A single active watched channel tracked in the UI & I/O workers.
#[derive(Debug, Clone)]
struct WatchedEntry {
    id: VariableId,
    var: WatchVariable,
    alias: Option<String>,
    visible: bool,
    /// True if an ELF hot-reload removed this symbol — excluded from polling & live writes for safety!
    stale: bool,
    color: [u8; 3],
    tune_min: f64,
    tune_max: f64,
    tune_step: Option<f64>,
    tune_draft: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeSelection {
    MockFocMotor,
    /// Stores canonical `VID:PID:SERIAL` selector string so USB refresh never shifts targets.
    HardwareProbe(String),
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

/// Main SwdScope Desktop Workbench Application (`eframe::App`).
pub struct SwdScopeApp {
    // Dockable layout tree (`Option` avoids per-frame dummy allocation during `tree.ui`)
    tile_tree: Option<egui_tiles::Tree<WorkbenchPane>>,

    // Active project / transport state
    symbol_table: Arc<SymbolTable>,
    project_memory_regions: Vec<MemoryRegion>,
    elf_path: Option<PathBuf>,
    elf_auto_reload: bool,
    elf_reloader: Option<ElfHotReloader>,
    elf_status_banner: String,

    available_probes: Vec<ProbeInfoSummary>,
    available_serial: Vec<String>,
    probe_selection: ProbeSelection,
    target_chip: String,
    swd_speed_khz: u32,
    enable_rtt: bool,
    poll_rate_hz: u32,
    max_coalesce_gap: u64,
    max_coalesce_chunk: usize,

    // Isolated worker threads (Thread 3: I/O, Thread 2: Pipeline, Optional UART reader)
    io_worker: Option<TransportWorkerHandle>,
    pipeline_worker: Option<PipelineWorkerHandle>,
    serial_worker: Option<SerialReaderWorker>,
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
    xy_x_var: Option<VariableId>,
    xy_y_var: Option<VariableId>,
    cursors_enabled: bool,
    cursor_a_offset_s: f64,
    cursor_b_offset_s: f64,
    cursor_a_trig_s: f64,
    cursor_b_trig_s: f64,
    trigger_cfg: TriggerConfig,

    // FFT UI state
    fft_source_var: Option<VariableId>,
    fft_window: WindowFunction,
    fft_db_scale: bool,
    fft_remove_dc: bool,

    // Bottom Terminal / Protocol / Trace UI state
    bottom_tab: BottomTab,
    log_filter: String,
    teleplot_test_input: String,
    loaded_protocol: Option<ProtocolConfig>,
    protocol_status: String,

    // General UI telemetry & FPS
    status_toast: Option<(String, Instant)>,
    last_frame_instant: Instant,
    smoothed_fps: f64,
    show_welcome_banner: bool,
}

impl SwdScopeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, opts: AppLaunchOptions) -> Self {
        apply_industrial_dark_theme(&cc.egui_ctx);

        let available_probes = list_available_probes();
        let available_serial: Vec<String> = list_serial_ports()
            .into_iter()
            .map(|p| p.port_name)
            .collect();
        let selected_serial_port = available_serial.first().cloned().unwrap_or_default();

        let mut app = Self {
            tile_tree: Some(create_default_tile_tree()),
            symbol_table: Arc::new(SymbolTable::default()),
            project_memory_regions: Vec::new(),
            elf_path: None,
            elf_auto_reload: true,
            elf_reloader: None,
            elf_status_banner: "No ELF loaded".into(),
            available_probes,
            available_serial,
            probe_selection: ProbeSelection::MockFocMotor,
            target_chip: "STM32G474RETx".into(),
            swd_speed_khz: 4000,
            enable_rtt: true,
            poll_rate_hz: 2000,
            max_coalesce_gap: 64,
            max_coalesce_chunk: 1024,
            io_worker: None,
            pipeline_worker: None,
            serial_worker: None,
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
            xy_x_var: None,
            xy_y_var: None,
            cursors_enabled: false,
            cursor_a_offset_s: -0.6,
            cursor_b_offset_s: -0.2,
            cursor_a_trig_s: 0.0,
            cursor_b_trig_s: 0.05,
            trigger_cfg: TriggerConfig::default(),
            fft_source_var: None,
            fft_window: WindowFunction::Hann,
            fft_db_scale: false,
            fft_remove_dc: true,
            bottom_tab: BottomTab::Logs,
            log_filter: String::new(),
            teleplot_test_input: ">custom_sig:3.14".into(),
            loaded_protocol: None,
            protocol_status: "No protocol.yaml loaded".into(),
            status_toast: None,
            last_frame_instant: Instant::now(),
            smoothed_fps: 60.0,
            show_welcome_banner: true,
        };

        if let Some(cfg_path) = opts.config_path {
            app.load_project_config(&cfg_path);
        }
        if let Some(elf_path) = opts.elf_path {
            app.load_elf_path(elf_path);
        }
        if opts.start_demo {
            app.start_demo_foc_motor();
        }
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }

    /// Combines project-configured memory regions (including custom peripheral deny-lists)
    /// with ELF-derived memory regions.
    fn effective_memory_regions(&self) -> Vec<MemoryRegion> {
        let mut regions = self.project_memory_regions.clone();
        regions.extend(self.symbol_table.memory_regions.iter().cloned());
        regions
    }

    /// Ensures Thread 2 (`PipelineWorkerHandle`) is running so standalone UART / Teleplot /
    /// Binary Protocol modes work immediately even without an SWD or Mock probe connected.
    fn ensure_standalone_pipeline(&mut self) {
        if self.pipeline_worker.is_some() {
            return;
        }
        let trig_src = self
            .trigger_cfg
            .source_path
            .as_deref()
            .and_then(|p| self.find_var_id_by_path(p));
        match PipelineWorkerHandle::spawn_standalone(self.trigger_cfg.clone(), trig_src) {
            Ok(pipe) => {
                if let Some(proto) = &self.loaded_protocol {
                    pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(proto.clone())));
                }
                self.pipeline_worker = Some(pipe);
                self.show_welcome_banner = false;
            }
            Err(e) => self.set_toast(format!("Failed to start pipeline: {e}")),
        }
    }

    /// One-click Zero-Hardware 5-Second Experience: Virtual FOC Motor & PID Simulator!
    fn start_demo_foc_motor(&mut self) {
        self.disconnect();
        self.show_welcome_banner = false;
        self.probe_selection = ProbeSelection::MockFocMotor;
        self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
        self.project_memory_regions.clear();
        self.elf_path = None;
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

        self.connect_selected_transport();
        self.set_toast(
            "Demo started: Virtual FOC Motor running @ 2 kHz! Drag PID sliders to tune step response.",
        );
    }

    fn connect_selected_transport(&mut self) {
        self.disconnect();
        let transport_res: swdscope_core::Result<Box<dyn TargetTransport>> =
            match &self.probe_selection {
                ProbeSelection::MockFocMotor => {
                    if self.symbol_table.roots.is_empty() {
                        self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
                        self.elf_status_banner = "Built-in Virtual FOC Motor Symbols".into();
                    }
                    Ok(Box::new(MockFocMotorTarget::from_symbol_table(
                        &self.symbol_table,
                    )))
                }
                ProbeSelection::HardwareProbe(selector) => {
                    let rtt_addr = self
                        .symbol_table
                        .resolve_path("_SEGGER_RTT")
                        .map(|v| v.address);
                    ProbeRsBackend::connect_with_rtt_addr(
                        Some(selector.as_str()),
                        &self.target_chip,
                        self.swd_speed_khz,
                        self.enable_rtt,
                        rtt_addr,
                    )
                    .map(|b| Box::new(b) as Box<dyn TargetTransport>)
                }
            };

        match transport_res {
            Ok(transport) => {
                let active_vars = self.build_active_vars();
                let io_cfg = TransportWorkerConfig {
                    poll_rate_hz: self.poll_rate_hz,
                    max_coalesce_gap: self.max_coalesce_gap,
                    max_coalesce_chunk: self.max_coalesce_chunk,
                    memory_regions: self.effective_memory_regions(),
                    batch_channel_capacity: 4096,
                };
                match TransportWorkerHandle::spawn(transport, active_vars, io_cfg) {
                    Ok(io_handle) => {
                        let trig_src = self
                            .trigger_cfg
                            .source_path
                            .as_deref()
                            .and_then(|p| self.find_var_id_by_path(p));
                        match PipelineWorkerHandle::spawn(
                            io_handle.batch_receiver().clone(),
                            io_handle.aux_receiver().clone(),
                            self.trigger_cfg.clone(),
                            trig_src,
                        ) {
                            Ok(pipe_handle) => {
                                if let Some(proto) = &self.loaded_protocol {
                                    pipe_handle.send_cmd(PipelineCmd::SetBinaryProtocol(Some(
                                        proto.clone(),
                                    )));
                                }
                                self.io_worker = Some(io_handle);
                                self.pipeline_worker = Some(pipe_handle);
                                self.scope_frozen_manual = false;
                                self.show_welcome_banner = false;
                                self.set_toast("Connected to target.");
                            }
                            Err(e) => self.set_toast(format!("Pipeline spawn error: {e}")),
                        }
                    }
                    Err(e) => self.set_toast(format!("I/O worker spawn error: {e}")),
                }
            }
            Err(e) => {
                self.set_toast(format!("Connect failed: {e}"));
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(io) = self.io_worker.take() {
            io.send_cmd(ControlCmd::Shutdown);
        }
        // Keep pipeline alive if standalone UART is still open!
        if self.serial_worker.is_none() {
            self.pipeline_worker = None;
        }
    }

    fn open_uart_port(&mut self, port: &str, baudrate: u32) {
        self.ensure_standalone_pipeline();
        match SerialReaderWorker::open(port, baudrate) {
            Ok(worker) => {
                self.serial_worker = Some(worker);
                self.selected_serial_port = port.to_string();
                self.serial_baudrate = baudrate;
                self.set_toast(format!("Opened UART {port} @ {baudrate} baud"));
            }
            Err(e) => self.set_toast(format!("UART open error: {e}")),
        }
    }

    fn load_elf_path(&mut self, path: PathBuf) {
        // Always stop any previous ELF watcher first so stale project rebuilds cannot clobber state.
        self.elf_reloader = None;
        let start = Instant::now();
        match parse_elf_file(&path) {
            Ok(table) => {
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                let count = table.flat_scalars.len();
                self.symbol_table = Arc::new(table);
                self.elf_path = Some(path.clone());
                self.remap_watched_after_elf_update();
                self.elf_status_banner = format!(
                    "{} ({count} symbols, {elapsed_ms:.1}ms)",
                    path.file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string())
                );
                if self.elf_auto_reload {
                    self.elf_reloader =
                        ElfHotReloader::watch(path, Duration::from_millis(250)).ok();
                }
                self.set_toast(format!("Loaded ELF ({count} symbols in {elapsed_ms:.1}ms)"));
            }
            Err(e) => {
                self.set_toast(format!("ELF parse error: {e}"));
            }
        }
    }

    fn poll_serial_worker(&mut self) {
        let Some(serial) = &self.serial_worker else {
            return;
        };
        let Some(pipe) = &self.pipeline_worker else {
            return;
        };
        while let Ok(bytes) = serial.receiver().try_recv() {
            if self.loaded_protocol.is_some() {
                pipe.send_cmd(PipelineCmd::InjectBinaryBytes(bytes));
            } else {
                pipe.send_cmd(PipelineCmd::InjectTextBytes {
                    source: format!("UART {}", self.selected_serial_port),
                    bytes,
                });
            }
        }
    }

    fn poll_elf_hot_reload(&mut self) {
        let mut latest_event = None;
        if let Some(reloader) = &self.elf_reloader {
            while let Some(ev) = reloader.try_recv() {
                latest_event = Some(ev);
            }
        }
        if let Some(ev) = latest_event {
            match ev {
                ElfReloadEvent::Reloaded { table, elapsed_ms } => {
                    self.symbol_table = table;
                    let summary = self.remap_watched_after_elf_update();
                    self.elf_status_banner = format!("{summary} ({elapsed_ms:.1}ms)");
                    self.set_toast(summary);
                }
                ElfReloadEvent::Error(err) => {
                    self.set_toast(format!("ELF hot-reload failed: {err}"));
                }
            }
        }
    }

    fn remap_watched_after_elf_update(&mut self) -> String {
        let paths: Vec<String> = self
            .watched
            .iter()
            .map(|w| w.var.canonical_path.clone())
            .collect();
        let report = self.symbol_table.remap_paths(&paths);
        for entry in &mut self.watched {
            if let Some(updated) = self.symbol_table.resolve_path(&entry.var.canonical_path) {
                entry.var = updated;
                entry.stale = false;
            } else {
                // CRITICAL safety fence: mark missing symbol stale so old RAM addresses are NEVER read/written!
                entry.stale = true;
            }
        }
        if let Some(io) = &self.io_worker {
            io.send_cmd(ControlCmd::SetMemoryRegions(
                self.effective_memory_regions(),
            ));
        }
        self.push_watched_to_io();
        report.summary_line()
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
            existing.var = var;
            existing.stale = false;
            self.push_watched_to_io();
            return;
        }
        let idx = self.watched.len();
        let id = VariableId(self.next_var_id);
        self.next_var_id += 1;
        let (tmin, tmax) = tune_range.unwrap_or_else(|| default_tune_range(var.value_type));
        self.watched.push(WatchedEntry {
            id,
            var,
            alias,
            visible,
            stale: false,
            color: trace_color(idx),
            tune_min: tmin,
            tune_max: tmax,
            tune_step,
            tune_draft: 0.0,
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
            self.watched.remove(pos);
            self.push_watched_to_io();
        } else {
            self.add_watched_var(var, None, true, None, None);
        }
    }

    fn is_watched(&self, canonical_path: &str) -> bool {
        self.watched
            .iter()
            .any(|w| w.var.canonical_path == canonical_path && !w.stale)
    }

    fn find_var_id_by_path(&self, path: &str) -> Option<VariableId> {
        self.watched
            .iter()
            .find(|w| w.var.canonical_path == path)
            .map(|w| w.id)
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

    fn push_trigger_to_pipeline(&self) {
        if let Some(pipe) = &self.pipeline_worker {
            let src_id = self
                .trigger_cfg
                .source_path
                .as_deref()
                .and_then(|p| self.find_var_id_by_path(p));
            pipe.send_cmd(PipelineCmd::UpdateTrigger {
                config: self.trigger_cfg.clone(),
                source_id: src_id,
            });
        }
    }

    fn send_live_write(&self, var: &WatchVariable, value: ScalarValue) {
        if let Some(io) = &self.io_worker {
            io.send_write(WriteCommand {
                var: var.clone(),
                value,
            });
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
            return;
        };
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name("swdscope_trace.pftrace")
            .add_filter("Perfetto Trace", &["pftrace"])
            .save_file()
        {
            let events: Vec<_> = pipe.state().read().trace_events.iter().cloned().collect();
            match write_pftrace_file(&events, &path) {
                Ok(n) => self.set_toast(format!("Saved {} bytes to {}", n, path.display())),
                Err(e) => self.set_toast(format!("Trace save error: {e}")),
            }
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
            // Brief read-lock snapshot of timestamps + values, then release lock before disk I/O!
            let channels: Vec<(VariableId, String)> = {
                let mut list: Vec<(VariableId, String)> = self
                    .watched
                    .iter()
                    .filter(|w| w.visible)
                    .map(|w| (w.id, w.var.canonical_path.clone()))
                    .collect();
                let st = pipe.state().read();
                for (name, &id) in &st.dynamic_channels {
                    list.push((id, format!("proto:{name}")));
                }
                list
            };

            let snapshots: Vec<(String, Vec<f64>, Vec<f64>)> = {
                let st = pipe.state().read();
                channels
                    .into_iter()
                    .filter_map(|(id, name)| {
                        let cb = st.store.channel(id)?;
                        let (ts, ys) = cb.extract_recent(cb.len());
                        Some((name, ts, ys))
                    })
                    .collect()
            };

            if snapshots.is_empty() {
                self.set_toast("No recorded samples to export.");
                return;
            }
            let row_count = snapshots[0].1.len();
            let path_display = path.display().to_string();
            std::thread::Builder::new()
                .name("swdscope-csv-export".into())
                .spawn(move || {
                    let _ = write_csv_snapshot(&snapshots, &path);
                })
                .ok();
            self.set_toast(format!(
                "Exporting {row_count} rows to {path_display} in background..."
            ));
        }
    }

    fn save_project_config_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name("swdscope.yaml")
            .add_filter("SwdScope Project", &["yaml", "yml"])
            .save_file()
        {
            let transport = match &self.probe_selection {
                ProbeSelection::MockFocMotor => TransportKindConfig::MockFocMotor,
                ProbeSelection::HardwareProbe(sel) => TransportKindConfig::ProbeRs {
                    probe_selector: Some(sel.clone()),
                    chip: self.target_chip.clone(),
                    speed_khz: self.swd_speed_khz,
                    enable_rtt: self.enable_rtt,
                },
            };
            let ui_layout = self
                .tile_tree
                .as_ref()
                .and_then(|t| serde_json::to_string(t).ok());
            let cfg = ProjectConfig {
                name: "SwdScope Workbench".into(),
                transport,
                elf_path: self.elf_path.clone(),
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
                        tune_min: Some(w.tune_min),
                        tune_max: Some(w.tune_max),
                        tune_step: w.tune_step,
                    })
                    .collect(),
                trigger: self.trigger_cfg.clone(),
                memory_regions: self.effective_memory_regions(),
                ui_layout,
            };
            match cfg.save_to_path(&path) {
                Ok(()) => self.set_toast(format!("Saved project config to {}", path.display())),
                Err(e) => self.set_toast(format!("Save config error: {e}")),
            }
        }
    }

    fn load_project_config(&mut self, path: &Path) {
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        match ProjectConfig::load_from_path(path) {
            Ok(cfg) => {
                self.elf_auto_reload = cfg.elf_auto_reload;
                self.poll_rate_hz = cfg.poll_rate_hz;
                self.max_coalesce_gap = cfg.max_coalesce_gap_bytes;
                self.max_coalesce_chunk = cfg.max_coalesce_chunk_bytes;
                self.trigger_cfg = cfg.trigger;
                self.project_memory_regions = cfg.memory_regions;

                if let Some(layout_json) = cfg.ui_layout
                    && let Ok(tree) =
                        serde_json::from_str::<egui_tiles::Tree<WorkbenchPane>>(&layout_json)
                {
                    self.tile_tree = Some(tree);
                }

                let mut serial_to_open: Option<(String, u32)> = None;
                match cfg.transport {
                    TransportKindConfig::MockFocMotor => {
                        self.probe_selection = ProbeSelection::MockFocMotor;
                        self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
                    }
                    TransportKindConfig::ProbeRs {
                        probe_selector,
                        chip,
                        speed_khz,
                        enable_rtt,
                    } => {
                        self.target_chip = chip;
                        self.swd_speed_khz = speed_khz;
                        self.enable_rtt = enable_rtt;
                        let sel = probe_selector
                            .or_else(|| self.available_probes.first().map(|p| p.selector.clone()))
                            .unwrap_or_default();
                        self.probe_selection = ProbeSelection::HardwareProbe(sel);
                    }
                    TransportKindConfig::Serial {
                        port,
                        baudrate,
                        protocol_yaml,
                    } => {
                        if let Some(p) = protocol_yaml {
                            let resolved = resolve_relative_to_config(base_dir, &p);
                            if let Ok(proto) = ProtocolConfig::load_from_path(&resolved) {
                                self.protocol_status = format!(
                                    "Loaded protocol: {}",
                                    resolved.file_name().unwrap_or_default().to_string_lossy()
                                );
                                self.loaded_protocol = Some(proto);
                            }
                        }
                        serial_to_open = Some((port, baudrate));
                    }
                }

                if let Some(elf) = cfg.elf_path {
                    let resolved = resolve_relative_to_config(base_dir, &elf);
                    if resolved.exists() {
                        self.load_elf_path(resolved);
                    }
                }

                self.watched.clear();
                for ch in cfg.channels {
                    if let Some(mut var) = self.symbol_table.resolve_path(&ch.canonical_path) {
                        if ch.unit.is_some() {
                            var.unit = ch.unit;
                        }
                        let range = ch.tune_min.zip(ch.tune_max);
                        self.add_watched_var(var, ch.alias, ch.visible, range, ch.tune_step);
                        if let Some(last) = self.watched.last_mut() {
                            last.color = ch.color;
                        }
                    }
                }

                if let Some((port, baud)) = serial_to_open {
                    self.disconnect();
                    self.open_uart_port(&port, baud);
                } else {
                    self.connect_selected_transport();
                }
                self.set_toast(format!("Loaded project '{}'", cfg.name));
            }
            Err(e) => self.set_toast(format!("Failed to load project YAML: {e}")),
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
                if let Ok(proto) = ProtocolConfig::load_from_path(&path) {
                    self.protocol_status = format!(
                        "Loaded protocol: {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    self.ensure_standalone_pipeline();
                    if let Some(pipe) = &self.pipeline_worker {
                        pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(proto.clone())));
                    }
                    self.loaded_protocol = Some(proto);
                    self.set_toast("Loaded binary protocol.yaml");
                } else {
                    self.load_project_config(&path);
                }
            } else {
                self.load_elf_path(path);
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
            if ui.add(demo_btn).clicked() {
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

            if ui
                .small_button("↻")
                .on_hover_text("Refresh USB Probes & Serial Ports")
                .clicked()
            {
                self.available_probes = list_available_probes();
                self.available_serial = list_serial_ports()
                    .into_iter()
                    .map(|p| p.port_name)
                    .collect();
                if self.selected_serial_port.is_empty()
                    && let Some(first) = self.available_serial.first()
                {
                    self.selected_serial_port = first.clone();
                }
            }

            if matches!(self.probe_selection, ProbeSelection::HardwareProbe(_)) {
                ui.label("Chip:");
                ui.add(egui::TextEdit::singleline(&mut self.target_chip).desired_width(115.0));
                ui.add(
                    egui::DragValue::new(&mut self.swd_speed_khz)
                        .range(100..=24_000)
                        .speed(100)
                        .suffix(" kHz"),
                )
                .on_hover_text("SWD clock frequency");
                ui.checkbox(&mut self.enable_rtt, "RTT")
                    .on_hover_text("Attach SEGGER RTT (Ch0 logs + Ch1 high-speed capture)");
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

            let is_connected = self.io_worker.is_some();
            if is_connected {
                if ui.button("⏹ Disconnect").clicked() {
                    self.disconnect();
                }
            } else if ui.button("⚡ Connect").clicked() {
                self.connect_selected_transport();
            }

            ui.separator();

            if ui.button("📂 Load ELF").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("ELF Firmware", &["elf", "axf", "out"])
                    .pick_file()
            {
                self.load_elf_path(path);
            }
            if ui
                .checkbox(&mut self.elf_auto_reload, "Auto-Reload")
                .on_hover_text(
                    "Watch .elf for rebuilds (250ms debounce) and remap addresses automatically",
                )
                .changed()
            {
                if self.elf_auto_reload {
                    if let Some(p) = &self.elf_path {
                        self.elf_reloader =
                            ElfHotReloader::watch(p.clone(), Duration::from_millis(250)).ok();
                    }
                } else {
                    self.elf_reloader = None;
                }
            }

            ui.separator();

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
                self.load_project_config(&path);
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
            let paused = self
                .io_worker
                .as_ref()
                .map(|w| w.stats_snapshot().paused)
                .unwrap_or(false);

            if ui
                .selectable_label(!paused && self.io_worker.is_some(), "▶ RUN")
                .clicked()
            {
                self.scope_frozen_manual = false;
                if let Some(io) = &self.io_worker {
                    io.send_cmd(ControlCmd::Resume);
                } else {
                    self.connect_selected_transport();
                }
                if let Some(pipe) = &self.pipeline_worker {
                    pipe.send_cmd(PipelineCmd::RearmTrigger);
                }
            }
            if ui.selectable_label(paused, "⏸ STOP").clicked() {
                self.scope_frozen_manual = true;
                if let Some(io) = &self.io_worker {
                    io.send_cmd(ControlCmd::Pause);
                }
            }
            if ui.button("⚡ SINGLE").clicked() {
                self.trigger_cfg.enabled = true;
                self.trigger_cfg.mode = TriggerMode::Single;
                self.scope_frozen_manual = false;
                if let Some(io) = &self.io_worker {
                    io.send_cmd(ControlCmd::Resume);
                }
                self.push_trigger_to_pipeline();
            }
            if ui
                .button("📈 Step 5A")
                .on_hover_text(
                    "Trigger a 0A -> 5A torque current step response on Virtual FOC Motor",
                )
                .clicked()
                && let Some(io) = &self.io_worker
            {
                io.send_cmd(ControlCmd::TriggerStepResponse { target_iq: 5.0 });
            }
            if ui.button("🗑 Clear").clicked()
                && let Some(pipe) = &self.pipeline_worker
            {
                pipe.send_cmd(PipelineCmd::ClearBuffers);
            }

            ui.separator();

            // Trigger controls
            let mut trig_changed = false;
            trig_changed |= ui
                .checkbox(&mut self.trigger_cfg.enabled, "Trigger")
                .changed();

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
                        }
                    }
                });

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

            if trig_changed {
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
                let state_txt = if !s.connected {
                    "Disconnected (Error)"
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
                if let Some(err) = s.last_error {
                    ui.separator();
                    ui.colored_label(Color32::from_rgb(248, 113, 113), format!("Err: {err}"));
                }
            } else if self.serial_worker.is_some() {
                ui.colored_label(
                    Color32::from_rgb(56, 189, 248),
                    format!(
                        "● UART Connected ({} @ {} baud)",
                        self.selected_serial_port, self.serial_baudrate
                    ),
                );
            } else {
                ui.colored_label(
                    Color32::from_rgb(148, 163, 184),
                    "○ Disconnected — click 'Try Demo', connect an SWD probe, or open UART",
                );
            }

            ui.separator();
            ui.label(&self.elf_status_banner);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{:.0} FPS", self.smoothed_fps));
                if let Some((msg, at)) = &self.status_toast
                    && at.elapsed() < Duration::from_secs(7)
                {
                    ui.separator();
                    ui.colored_label(Color32::from_rgb(56, 189, 248), msg);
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
                            if ui.checkbox(&mut checked, "").changed() {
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
                    for root in &table.roots {
                        self.render_symbol_node(ui, root, &mut to_toggle);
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
    ) {
        match &node.kind {
            SymbolNodeKind::Scalar(var) => {
                let mut checked = self.is_watched(&var.canonical_path);
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut checked, "").changed() {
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
                            self.render_symbol_node(ui, child, to_toggle);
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
                            self.render_symbol_node(ui, &elem, to_toggle);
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
            } else {
                ui.label("X:");
                let x_lbl = self.var_label_by_id(self.xy_x_var);
                egui::ComboBox::from_id_salt("xy_x")
                    .selected_text(x_lbl)
                    .show_ui(ui, |ui| {
                        for w in &self.watched {
                            ui.selectable_value(
                                &mut self.xy_x_var,
                                Some(w.id),
                                w.alias.as_deref().unwrap_or(&w.var.canonical_path),
                            );
                        }
                    });
                ui.label("Y:");
                let y_lbl = self.var_label_by_id(self.xy_y_var);
                egui::ComboBox::from_id_salt("xy_y")
                    .selected_text(y_lbl)
                    .show_ui(ui, |ui| {
                        for w in &self.watched {
                            ui.selectable_value(
                                &mut self.xy_y_var,
                                Some(w.id),
                                w.alias.as_deref().unwrap_or(&w.var.canonical_path),
                            );
                        }
                    });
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

        let latest_t = state_guard.store.latest_time_s();
        let t_end = latest_t;
        let t_start = (t_end - self.timebase_s).max(0.0);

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

            let primary_var_id = self.watched.iter().find(|w| w.visible).map(|w| w.id);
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
                for w in &self.watched {
                    if !w.visible {
                        continue;
                    }
                    if let Some(pts) = snap.channels.get(&w.id) {
                        let name = w
                            .alias
                            .clone()
                            .unwrap_or_else(|| w.var.canonical_path.clone());
                        series.push((name, color32_from_rgb(w.color), pts.clone()));
                    }
                }
                for (i, (dyn_name, &dyn_id)) in state_guard.dynamic_channels.iter().enumerate() {
                    if let Some(pts) = snap.channels.get(&dyn_id) {
                        let col = color32_from_rgb(trace_color(self.watched.len() + i));
                        series.push((format!("proto:{dyn_name}"), col, pts.clone()));
                    }
                }
            }
        } else {
            for w in &self.watched {
                if !w.visible {
                    continue;
                }
                let pts = state_guard.query_lttb(w.id, t_start, t_end, max_lttb_pts);
                let name = w
                    .alias
                    .clone()
                    .unwrap_or_else(|| w.var.canonical_path.clone());
                series.push((name, color32_from_rgb(w.color), pts));
            }
            for (i, (dyn_name, &dyn_id)) in state_guard.dynamic_channels.iter().enumerate() {
                let pts = state_guard.query_lttb(dyn_id, t_start, t_end, max_lttb_pts);
                if !pts.is_empty() {
                    let col = color32_from_rgb(trace_color(self.watched.len() + i));
                    series.push((format!("proto:{dyn_name}"), col, pts));
                }
            }
        }
        drop(state_guard);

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

        if !self.scope_frozen_manual && !use_trigger_snapshot && t_end > 0.0 {
            plot = plot.include_x(t_start).include_x(t_end);
        }

        plot.show(ui, |plot_ui| {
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
                    .filter_map(|w| {
                        let (_, y) = st.store.channel(w.id)?.latest()?;
                        let raw = st.store.latest_raw(w.id);
                        Some((w.id, (y, raw)))
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        let mut writes_to_send: Vec<(WatchVariable, ScalarValue)> = Vec::new();
        let mut remove_idx: Option<usize> = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (idx, entry) in self.watched.iter_mut().enumerate() {
                    let (live_val, live_raw) = latest_vals
                        .get(&entry.id)
                        .copied()
                        .unwrap_or((entry.tune_draft, None));

                    ui.horizontal(|ui| {
                        ui.checkbox(&mut entry.visible, "");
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
                        } else if let Some(variants) = &entry.var.enum_variants {
                            let cur_i64 = live_raw.map(ScalarValue::as_i64).unwrap_or(0);
                            let cur_name = variants
                                .iter()
                                .find(|(v, _)| *v == cur_i64)
                                .map(|(_, n)| n.as_str())
                                .unwrap_or("Unknown");
                            egui::ComboBox::from_id_salt(("enum_tune", entry.id.0))
                                .selected_text(cur_name)
                                .show_ui(ui, |ui| {
                                    for (val, name) in variants.iter() {
                                        if ui.selectable_label(*val == cur_i64, name).clicked() {
                                            writes_to_send.push((
                                                entry.var.clone(),
                                                ScalarValue::Signed(*val),
                                            ));
                                        }
                                    }
                                });
                        } else if entry.var.value_type == ScalarSpec::Bool {
                            let mut b = live_val != 0.0;
                            if ui.checkbox(&mut b, "On").changed() {
                                writes_to_send.push((entry.var.clone(), ScalarValue::Bool(b)));
                            }
                        } else {
                            if entry.var.value_type.is_bitfield() {
                                ui.colored_label(Color32::from_rgb(255, 196, 61), "⚡ RMW")
                                    .on_hover_text(
                                        "Bitfield write uses non-atomic Read-Modify-Write while MCU runs",
                                    );
                            }
                            let mut slider = egui::Slider::new(
                                &mut entry.tune_draft,
                                entry.tune_min..=entry.tune_max,
                            )
                            .clamping(egui::SliderClamping::Never)
                            .max_decimals(3);
                            if let Some(step) = entry.tune_step {
                                slider = slider.step_by(step);
                            }
                            let resp = ui.add(slider);
                            if resp.changed() {
                                // Pass engineering value directly so transport unscales before integer clamping.
                                writes_to_send
                                    .push((entry.var.clone(), ScalarValue::Float(entry.tune_draft)));
                            } else if !resp.dragged() && !resp.has_focus() {
                                entry.tune_draft = live_val;
                            }
                        }

                        if ui.small_button("✕").on_hover_text("Remove watch").clicked() {
                            remove_idx = Some(idx);
                        }
                    });
                }
            });

        for (var, val) in writes_to_send {
            self.send_live_write(&var, val);
        }
        if let Some(i) = remove_idx {
            self.watched.remove(i);
            self.push_watched_to_io();
        }
    }

    // ---- Panel 4: FFT Spectrum ----
    fn render_fft_spectrum(&mut self, ui: &mut Ui) {
        let dyn_channels: Vec<(String, VariableId)> = self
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

        ui.horizontal_wrapped(|ui| {
            let src_label = self.var_label_by_id(self.fft_source_var);
            egui::ComboBox::from_id_salt("fft_src")
                .width(120.0)
                .selected_text(src_label)
                .show_ui(ui, |ui| {
                    for w in &self.watched {
                        ui.selectable_value(
                            &mut self.fft_source_var,
                            Some(w.id),
                            w.alias.as_deref().unwrap_or(&w.var.canonical_path),
                        );
                    }
                    for (name, id) in &dyn_channels {
                        ui.selectable_value(
                            &mut self.fft_source_var,
                            Some(*id),
                            format!("proto:{name}"),
                        );
                    }
                });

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
            ui.weak("Collecting FFT window (>=16 samples)...");
            return;
        };

        ui.horizontal(|ui| {
            ui.colored_label(
                Color32::from_rgb(0, 224, 150),
                format!(
                    "Peak: {:.1} Hz (mag {:.4}) | Fs: {:.0} Hz",
                    spec.peak_freq_hz, spec.peak_magnitude, spec.sample_rate_hz
                ),
            );
        });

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
                ui.horizontal(|ui| {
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
                });

                if let Some(pipe) = &self.pipeline_worker {
                    let filter = self.log_filter.to_ascii_lowercase();
                    let lines: Vec<_> = pipe
                        .state()
                        .read()
                        .logs
                        .iter()
                        .rev()
                        .take(150)
                        .filter(|l| {
                            filter.is_empty() || l.text.to_ascii_lowercase().contains(&filter)
                        })
                        .cloned()
                        .collect();
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for line in lines.into_iter().rev() {
                                ui.monospace(format!(
                                    "[{:07.3}] [{}] {}",
                                    line.timestamp_s, line.source, line.text
                                ));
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
                    {
                        match ProtocolConfig::load_from_path(&path) {
                            Ok(proto) => {
                                self.protocol_status = format!(
                                    "{} ({:?}, {} fields)",
                                    path.file_name().unwrap_or_default().to_string_lossy(),
                                    proto.framing.mode,
                                    proto.fields.len()
                                );
                                self.ensure_standalone_pipeline();
                                if let Some(pipe) = &self.pipeline_worker {
                                    pipe.send_cmd(PipelineCmd::SetBinaryProtocol(Some(
                                        proto.clone(),
                                    )));
                                }
                                self.loaded_protocol = Some(proto);
                            }
                            Err(e) => self.protocol_status = format!("Error: {e}"),
                        }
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
                            }
                        }
                        if let (Some(proto), Some(pipe)) =
                            (&self.loaded_protocol, &self.pipeline_worker)
                            && let Ok(dec) = BinaryFrameDecoder::new(proto.clone())
                        {
                            let now_us = pipe.state().read().store.latest_time_s() * 1e6;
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
                    egui::ComboBox::from_id_salt("uart_port_sel")
                        .width(140.0)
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
                    ui.add(
                        egui::DragValue::new(&mut self.serial_baudrate)
                            .range(9600..=4_000_000)
                            .speed(1000)
                            .suffix(" baud"),
                    );
                    if self.serial_worker.is_some() {
                        if ui.small_button("⏹ Close UART").clicked() {
                            self.serial_worker = None;
                            self.set_toast("Closed UART port");
                        }
                    } else if !self.selected_serial_port.is_empty()
                        && ui.small_button("⚡ Open UART").clicked()
                    {
                        let port = self.selected_serial_port.clone();
                        let baud = self.serial_baudrate;
                        self.open_uart_port(&port, baud);
                    }
                });

                if let Some(pipe) = &self.pipeline_worker {
                    let st = pipe.state().read();
                    let frames: Vec<_> = st.raw_frames.iter().rev().take(60).cloned().collect();
                    let ok_cnt = st.protocol_frames_ok;
                    let err_cnt = st.protocol_crc_errors;
                    drop(st);

                    ui.weak(format!("Frames OK: {ok_cnt} | CRC Errors: {err_cnt}"));
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for f in frames {
                                let hex: String = f
                                    .bytes
                                    .iter()
                                    .map(|b| format!("{b:02X}"))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                let badge = if f.crc_ok { "CRC✓" } else { "CRC✗" };
                                ui.monospace(format!(
                                    "[{:07.3}] {badge} [{hex}]  →  {}",
                                    f.timestamp_s, f.summary
                                ));
                            }
                        });
                }
            }
            BottomTab::RtosTrace => {
                if let Some(pipe) = &self.pipeline_worker {
                    let st = pipe.state().read();
                    let total = st.trace_events.len();
                    let sample: Vec<_> = st.trace_events.iter().rev().take(40).cloned().collect();
                    drop(st);
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "Captured {total} RTOS/ISR trace events (ready for Perfetto .pftrace)"
                        ));
                        if ui.small_button("Clear").clicked() {
                            pipe.send_cmd(PipelineCmd::ClearTraces);
                        }
                    });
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
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame_instant).as_secs_f64();
        self.last_frame_instant = now;
        if dt > 1e-4 && dt < 1.0 {
            let inst_fps = 1.0 / dt;
            self.smoothed_fps = self.smoothed_fps * 0.9 + inst_fps * 0.1;
        }

        self.handle_dropped_files(&ctx);
        self.poll_elf_hot_reload();
        self.poll_serial_worker();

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

        // Request VSync repaint whenever SWD/Mock OR standalone UART is actively streaming (60-120 FPS)
        if self.io_worker.is_some() || self.serial_worker.is_some() {
            ctx.request_repaint();
        }
    }
}

fn resolve_relative_to_config(config_dir: &Path, candidate: &Path) -> PathBuf {
    if candidate.is_relative() {
        let rel = config_dir.join(candidate);
        if rel.exists() {
            return rel;
        }
    }
    candidate.to_path_buf()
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

fn write_csv_snapshot(
    snapshots: &[(String, Vec<f64>, Vec<f64>)],
    path: &Path,
) -> std::io::Result<()> {
    let mut writer = BufWriter::with_capacity(64 * 1024, std::fs::File::create(path)?);
    write!(writer, "timestamp_s")?;
    for (name, _, _) in snapshots {
        write!(writer, ",{name}")?;
    }
    writeln!(writer)?;

    let ref_ts = &snapshots[0].1;
    let mut cursors = vec![0usize; snapshots.len()];

    for &t in ref_ts {
        write!(writer, "{t:.9}")?;
        for (ch_idx, (_, ts, ys)) in snapshots.iter().enumerate() {
            if ts.is_empty() {
                write!(writer, ",")?;
                continue;
            }
            let c = &mut cursors[ch_idx];
            while *c + 1 < ts.len() && ts[*c + 1] <= t {
                *c += 1;
            }
            let val = if *c + 1 < ts.len() && ts[*c] < t {
                let dt = ts[*c + 1] - ts[*c];
                if dt.abs() < 1e-12 {
                    ys[*c]
                } else {
                    let a = ((t - ts[*c]) / dt).clamp(0.0, 1.0);
                    ys[*c] + a * (ys[*c + 1] - ys[*c])
                }
            } else {
                ys[*c]
            };
            write!(writer, ",{val:.6}")?;
        }
        writeln!(writer)?;
    }
    writer.flush()
}

fn default_tune_range(spec: ScalarSpec) -> (f64, f64) {
    match spec {
        ScalarSpec::Bool => (0.0, 1.0),
        ScalarSpec::U8 => (0.0, 255.0),
        ScalarSpec::I8 => (-128.0, 127.0),
        ScalarSpec::U16 => (0.0, 1000.0),
        ScalarSpec::I16 => (-1000.0, 1000.0),
        ScalarSpec::U32 | ScalarSpec::U64 => (0.0, 1000.0),
        ScalarSpec::I32 | ScalarSpec::I64 => (-1000.0, 1000.0),
        ScalarSpec::F32 | ScalarSpec::F64 => (0.0, 25.0),
        ScalarSpec::Bitfield {
            bit_width, signed, ..
        } => {
            if signed {
                let half = (1_i64 << (bit_width.saturating_sub(1).min(30))) as f64;
                (-half, half - 1.0)
            } else {
                let max = ((1_u64 << bit_width.min(31)) - 1) as f64;
                (0.0, max)
            }
        }
    }
}

fn short_name(path: &str) -> String {
    path.rsplit('.').next().unwrap_or(path).to_string()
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
