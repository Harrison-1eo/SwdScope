mod app;
mod panels;
mod pipeline;
mod theme;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use swdscope_core::{ActiveVar, ControlCmd, TriggerConfig, VariableId};
use swdscope_mcp::{McpServerConfig, run_stdio_mcp_server};
use swdscope_timeseries::{
    ChannelBuffer, MAX_CHANNEL_CAPACITY, WindowFunction, compute_fft_spectrum,
    lttb_downsample_buffer,
};
use swdscope_trace::encode_pftrace;
use swdscope_transport::{
    MockFocMotorTarget, TransportWorkerConfig, TransportWorkerHandle, list_available_probes,
    list_serial_ports,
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
    #[arg(long)]
    mcp: bool,

    /// Launch immediately into Demo Mode (Virtual FOC Motor & PID Simulator)
    #[arg(long)]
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

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.mcp {
        // MCP uses stdout for JSON-RPC 2.0, so direct tracing logs strictly to stderr
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
        return run_stdio_mcp_server(McpServerConfig {
            elf_path: cli.elf,
            chip: cli.chip,
            probe_selector: cli.probe,
            swd_speed_khz: 4000,
        });
    }

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    if cli.list_probes {
        let probes = list_available_probes();
        println!("Detected SWD/JTAG probes ({}):", probes.len());
        for p in probes {
            println!("  - {} [selector={}]", p.identifier, p.selector);
        }
        let ports = list_serial_ports();
        println!("Detected serial ports ({}):", ports.len());
        for p in ports {
            println!("  - {} ({})", p.port_name, p.description);
        }
        return Ok(());
    }

    if cli.headless_bench {
        return run_headless_benchmark();
    }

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
