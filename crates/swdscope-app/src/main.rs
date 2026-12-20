#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod panels;
mod pipeline;
mod theme;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use swdscope_core::{
    ActiveVar, ControlCmd, ProjectConfig, TransportKindConfig, TriggerConfig, VariableId,
};
use swdscope_mcp::{McpServerConfig, run_stdio_mcp_server};
use swdscope_timeseries::{
    ChannelBuffer, MAX_CHANNEL_CAPACITY, WindowFunction, compute_fft_spectrum,
    lttb_downsample_buffer,
};
use swdscope_trace::encode_pftrace;
use swdscope_transport::{
    MockFocMotorTarget, TransportWorkerConfig, TransportWorkerHandle, list_available_probes,
    try_list_serial_ports,
};

use crate::app::{AppLaunchOptions, SwdScopeApp};
use crate::pipeline::PipelineWorkerHandle;

#[derive(Debug, Parser)]
#[command(
    name = "swdscope",
    version,
    about = "Open-source Rust non-intrusive SWD live variable oscilloscope, binary protocol visualizer, and Perfetto RTOS trace workbench"
)]
struct Cli {
    /// Start in headless stdio MCP Server mode for AI agents (Claude / Cursor / Antigravity)
    #[arg(long, conflicts_with_all = ["demo", "headless_bench", "list_probes"])]
    mcp: bool,

    /// Launch immediately into Demo Mode (Virtual FOC Motor & PID Simulator)
    #[arg(long, conflicts_with_all = ["elf", "config"])]
    demo: bool,

    /// Path to firmware .elf binary for symbol inspection & hot-reload
    #[arg(long)]
    elf: Option<PathBuf>,

    /// Path to project configuration (swdscope.yaml)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Target chip name when running --mcp with physical hardware probe (e.g. STM32G474RETx)
    #[arg(long)]
    chip: Option<String>,

    /// Probe selector (VID:PID or serial) when running --mcp with hardware
    #[arg(long)]
    probe: Option<String>,

    /// List connected SWD/JTAG debug probes and serial ports, then exit
    #[arg(long)]
    list_probes: bool,

    /// Run a headless end-to-end 3-thread pipeline + 2M-point LTTB benchmark and exit
    #[arg(long)]
    headless_bench: bool,
}

#[cfg(all(windows, not(debug_assertions)))]
unsafe extern "system" {
    fn AttachConsole(process_id: u32) -> i32;
    fn GetStdHandle(std_handle: u32) -> *mut core::ffi::c_void;
    fn GetFileType(file_handle: *mut core::ffi::c_void) -> u32;
}

/// The release GUI uses the Windows GUI subsystem so double-clicking never flashes
/// a console window. CLI modes inherit a console handle from their parent terminal
/// so `--help`, `--version`, `--list-probes`, `--headless-bench` and `--mcp` keep
/// working exactly like the debug console build.
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console_if_cli() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has_cli_flag = args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--mcp" | "--list-probes" | "--headless-bench" | "--help" | "-h" | "--version" | "-V"
        )
    });
    let has_gui_flag = args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--demo" | "--elf" | "--config"));
    // Pipes and files already carry usable stdout/stderr handles (MCP clients,
    // shells capturing output, CI). Leave them untouched; only attach to a parent
    // console when the GUI-subsystem process has no redirected I/O.
    let stdout_or_stderr_is_redirected = unsafe {
        let stdout = GetStdHandle(-11i32 as u32);
        let stderr = GetStdHandle(-12i32 as u32);
        (!stdout.is_null() && GetFileType(stdout) != 0)
            || (!stderr.is_null() && GetFileType(stderr) != 0)
    };
    if (has_cli_flag || !has_gui_flag) && !stdout_or_stderr_is_redirected {
        // ATTACH_PARENT_PROCESS = -1. Failure simply means there is no parent
        // console (Explorer launch), which is the normal silent-GUI case.
        unsafe {
            let _ = AttachConsole(u32::MAX);
        }
    }
}

#[cfg(all(windows, not(debug_assertions)))]
struct AppendLogWriter(std::path::PathBuf);

#[cfg(all(windows, not(debug_assertions)))]
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for AppendLogWriter {
    type Writer = std::fs::File;

    fn make_writer(&'a self) -> Self::Writer {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
            .unwrap_or_else(|_| {
                let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(null)
                    .expect("open platform null device")
            })
    }
}

/// Resolve the diagnostic log location with explicit override precedence, then
/// per-user LocalAppData, then a temporary-directory fallback. Empty environment
/// variables are treated as unset.
#[cfg(any(test, all(windows, not(debug_assertions))))]
fn diagnostic_log_path(
    override_path: Option<std::ffi::OsString>,
    local_app_data: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = override_path
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return path;
    }
    local_app_data
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("SwdScope")
        .join("logs")
        .join("swdscope.log")
}

/// Unconditionally append one diagnostic record, creating the file on first use.
/// Used by the startup marker and the panic hook so a release GUI (which has no
/// console stdout/stderr) always leaves a useful file even with no tracing events.
#[cfg(any(test, all(windows, not(debug_assertions))))]
fn append_diagnostic_log(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")?;
    file.flush()
}

#[cfg(all(windows, not(debug_assertions)))]
fn resolve_gui_log_path() -> PathBuf {
    diagnostic_log_path(
        std::env::var_os("SWDSCOPE_LOG_FILE"),
        std::env::var_os("LOCALAPPDATA"),
    )
}

/// Debug builds and non-Windows platforms keep diagnostic logs on the console.
/// Release Windows GUI builds append to `%LOCALAPPDATA%\\SwdScope\\logs\\swdscope.log`
/// (or `SWDSCOPE_LOG_FILE`) because a GUI-subsystem process has no console stdout.
fn init_gui_tracing() {
    #[cfg(all(windows, not(debug_assertions)))]
    {
        let path = resolve_gui_log_path();
        let startup = format!(
            "[startup] SwdScope {} process={} diagnostic log initialized",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        );
        let _ = append_diagnostic_log(&path, &startup);
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(AppendLogWriter(path.clone()))
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .init();
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            pid = std::process::id(),
            log_file = %path.display(),
            "SwdScope GUI starting"
        );
        let panic_log_path = path;
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let location = info
                .location()
                .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
                .unwrap_or_else(|| "<unknown location>".into());
            let payload = if let Some(message) = info.payload().downcast_ref::<&str>() {
                (*message).to_string()
            } else if let Some(message) = info.payload().downcast_ref::<String>() {
                message.clone()
            } else {
                "<non-string panic payload>".into()
            };
            let thread = std::thread::current();
            let line = format!(
                "[panic] thread '{}' at {location}: {payload}",
                thread.name().unwrap_or("<unnamed>")
            );
            let _ = append_diagnostic_log(&panic_log_path, &line);
            previous_hook(info);
        }));
    }
    #[cfg(not(all(windows, not(debug_assertions))))]
    {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .init();
    }
}

fn main() -> Result<()> {
    #[cfg(all(windows, not(debug_assertions)))]
    attach_parent_console_if_cli();
    let cli = Cli::parse();

    if cli.mcp {
        // MCP uses stdout for JSON-RPC 2.0, so direct tracing logs strictly to stderr
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
        let mcp_cfg = build_mcp_config(&cli)?;
        return run_stdio_mcp_server(mcp_cfg);
    }

    if cli.list_probes {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
        let probes = list_available_probes();
        println!("Detected SWD/JTAG probes ({}):", probes.len());
        for p in probes {
            println!("  - {} [selector={}]", p.identifier, p.selector);
        }
        match try_list_serial_ports() {
            Ok(ports) => {
                println!("Detected serial ports ({}):", ports.len());
                for p in ports {
                    println!("  - {} ({})", p.port_name, p.description);
                }
            }
            Err(e) => {
                eprintln!("Serial port enumeration failed: {e}");
            }
        }
        return Ok(());
    }

    if cli.headless_bench {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
        return run_headless_benchmark();
    }

    init_gui_tracing();

    let opts = AppLaunchOptions {
        start_demo: cli.demo,
        elf_path: cli.elf,
        config_path: cli.config,
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SwdScope — Real-Time Embedded Oscilloscope & Live Tuner")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([960.0, 600.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "SwdScope",
        native_options,
        Box::new(move |cc| Ok(Box::new(SwdScopeApp::new(cc, opts)))),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {e}"))
}

fn build_mcp_config(cli: &Cli) -> Result<McpServerConfig> {
    let mut cfg = McpServerConfig {
        elf_path: cli.elf.clone(),
        chip: cli.chip.clone(),
        probe_selector: cli.probe.clone(),
        swd_speed_khz: 4000,
        memory_regions: Vec::new(),
        tune_ranges: HashMap::new(),
        disable_rtt: false,
    };
    let Some(config_path) = cli.config.as_deref() else {
        return Ok(cfg);
    };
    let project = ProjectConfig::load_from_path(config_path)?;
    if cfg.elf_path.is_none() {
        let base = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        cfg.elf_path = project.elf_path.as_ref().map(|p| {
            if p.is_absolute() {
                p.clone()
            } else {
                base.join(p)
            }
        });
    }
    cfg.memory_regions = project.memory_regions.clone();
    let mut tune_ranges: HashMap<String, (f64, f64)> = HashMap::new();
    for ch in &project.channels {
        if let Some(range) = ch.tune_min.zip(ch.tune_max)
            && let Some(previous) = tune_ranges.insert(ch.canonical_path.clone(), range)
            && previous != range
        {
            anyhow::bail!(
                "project defines conflicting tuning ranges for '{}': {previous:?} vs {range:?}",
                ch.canonical_path
            );
        }
    }
    cfg.tune_ranges = tune_ranges;
    match project.transport {
        TransportKindConfig::ProbeRs {
            probe_selector,
            chip,
            speed_khz,
            enable_rtt,
            ..
        } => {
            if cfg.chip.is_none() {
                cfg.chip = Some(chip);
            }
            if cfg.probe_selector.is_none() {
                cfg.probe_selector = probe_selector;
            }
            cfg.swd_speed_khz = speed_khz;
            cfg.disable_rtt = !enable_rtt;
        }
        TransportKindConfig::MockFocMotor => {}
        TransportKindConfig::Serial { .. } => {
            anyhow::bail!(
                "--mcp supports mock_foc_motor and probe_rs projects, not a serial-transport project"
            );
        }
    }
    Ok(cfg)
}

fn run_headless_benchmark() -> Result<()> {
    println!("=== SwdScope Headless End-to-End Benchmark ===");

    // 1. 3-Thread Mock FOC Motor Coalesced Polling Pipeline Benchmark (1 second @ 4 kHz target)
    let table = MockFocMotorTarget::build_symbol_table();
    let paths = [
        "g_motor_ctrl.foc[0].i_q",
        "g_motor_ctrl.foc[0].i_d",
        "g_motor_ctrl.foc[0].target_iq",
        "g_motor_ctrl.foc[0].v_bus",
        "g_motor_ctrl.iq_pid.kp",
        "g_motor_ctrl.iq_pid.ki",
    ];
    let watched: Vec<ActiveVar> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| ActiveVar {
            id: VariableId(i as u32),
            var: table.resolve_path(p).expect("demo symbol"),
        })
        .collect();

    let io = TransportWorkerHandle::spawn(
        Box::new(MockFocMotorTarget::new()),
        watched,
        TransportWorkerConfig {
            poll_rate_hz: 4000,
            max_coalesce_gap: 64,
            max_coalesce_chunk: 1024,
            memory_regions: table.memory_regions.clone(),
            batch_channel_capacity: 8192,
        },
    )?;

    let pipe = PipelineWorkerHandle::spawn(
        io.batch_receiver().clone(),
        io.aux_receiver().clone(),
        TriggerConfig::default(),
        Some(VariableId(0)),
    )?;

    std::thread::sleep(Duration::from_millis(1000));
    let stats = io.stats_snapshot();
    io.send_cmd(ControlCmd::Shutdown);
    drop(io);

    let (iq_samples, trace_count, log_count) = {
        let st = pipe.state().read();
        let n = st
            .store
            .channel(VariableId(0))
            .map(|c| c.len())
            .unwrap_or(0);
        (n, st.trace_events.len(), st.logs.len())
    };
    println!(
        "[Pipeline] {} vars coalesced -> {} chunk(s) | Rate: {:.2} kHz | Captured: {} samples/ch | Drops: {} | Logs: {} | Traces: {}",
        stats.watched_vars,
        stats.coalesced_chunks,
        stats.sample_rate_hz / 1000.0,
        iq_samples,
        stats.dropped_packets,
        log_count,
        trace_count
    );

    // 2. Perfetto protobuf encoding benchmark
    let traces: Vec<_> = pipe.state().read().trace_events.iter().cloned().collect();
    let t_pf = Instant::now();
    let pf_bytes = encode_pftrace(&traces);
    println!(
        "[Perfetto] Encoded {} trace events -> {} bytes (.pftrace) in {:.2} ms",
        traces.len(),
        pf_bytes.len(),
        t_pf.elapsed().as_secs_f64() * 1000.0
    );

    // 3. 2M-point SoA RingBuffer + LTTB viewport downsampling (2^21 points -> 2400 vertices)
    let mut rb = ChannelBuffer::with_capacity(MAX_CHANNEL_CAPACITY);
    let t_fill = Instant::now();
    for i in 0..MAX_CHANNEL_CAPACITY {
        let t = i as f64 * 0.0001;
        let y = if i == 1_234_567 {
            9.99 // glitch spike
        } else {
            (t * 15.0).sin()
        };
        rb.push(t, y);
    }
    let fill_ms = t_fill.elapsed().as_secs_f64() * 1000.0;

    let (t0, t1) = rb.time_bounds().unwrap();
    let t_lttb = Instant::now();
    let down = lttb_downsample_buffer(&rb, t0, t1, 2400);
    let lttb_ms = t_lttb.elapsed().as_secs_f64() * 1000.0;
    let peak = down.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
    println!(
        "[LTTB 2M] Filled {} pts in {:.2} ms | Downsampled to {} vertices in {:.2} ms | Glitch preserved: {:.2}",
        MAX_CHANNEL_CAPACITY,
        fill_ms,
        down.len(),
        lttb_ms,
        peak
    );

    // 4. FFT Spectrum benchmark (4096-pt)
    let (ts, ys) = rb.extract_recent(4096);
    let t_fft = Instant::now();
    let spec = compute_fft_spectrum(&ts, &ys, WindowFunction::Hann, true).unwrap();
    println!(
        "[FFT 4K] Computed in {:.3} ms | Peak: {:.2} Hz @ {:.4}",
        t_fft.elapsed().as_secs_f64() * 1000.0,
        spec.peak_freq_hz,
        spec.peak_magnitude
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn diagnostic_log_creates_appends_and_resolves_paths() {
        let dir =
            std::env::temp_dir().join(format!("swdscope_diag_log_test_{}", std::process::id()));
        let path = dir.join("nested").join("swdscope.log");
        append_diagnostic_log(&path, "first startup marker").unwrap();
        append_diagnostic_log(&path, "second record").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("first startup marker"));
        assert!(text.contains("second record"));
        assert_eq!(text.lines().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);

        let explicit = diagnostic_log_path(
            Some("D:\\logs\\override.log".into()),
            Some("C:\\Users\\example\\AppData\\Local".into()),
        );
        assert_eq!(explicit, PathBuf::from("D:\\logs\\override.log"));
        let local = diagnostic_log_path(None, Some("C:\\Users\\example\\AppData\\Local".into()));
        assert_eq!(
            local,
            PathBuf::from("C:\\Users\\example\\AppData\\Local")
                .join("SwdScope")
                .join("logs")
                .join("swdscope.log")
        );
        let empty_override = diagnostic_log_path(
            Some("".into()),
            Some("C:\\Users\\example\\AppData\\Local".into()),
        );
        assert!(empty_override.ends_with(Path::new("SwdScope").join("logs").join("swdscope.log")));
        // Fallback without LocalAppData must still resolve to a concrete file.
        let fallback = diagnostic_log_path(None, None);
        assert!(fallback.ends_with(Path::new("SwdScope").join("logs").join("swdscope.log")));
    }
}
