# SwdScope (`swdscope`)

<p align="center">
  <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

> **100% Open-Source & Free for Commercial Use Forever (MIT OR Apache-2.0)** — No variable limits, no Pro paywalls.

**SwdScope** is a pure-Rust, cross-platform **non-intrusive SWD live variable oscilloscope**, **declarative binary protocol visualizer**, **live RAM parameter tuner**, **Perfetto RTOS trace bridge**, and **AI MCP hardware-in-the-loop server**.

> *"Without modifying a single line of firmware, drop your `.elf` into SwdScope to plot kHz MCU RAM waveforms over SWD, drag sliders to live-tune PID gains while the CPU runs, inspect RTT/UART binary frames, and open RTOS timelines in Google Perfetto with one click."*

---

## Key Features

- **Zero-Hardware 5-Second Demo Mode**: Launch and click **`Try Demo: Virtual FOC Motor`** (or run `swdscope --demo`) to immediately experience 2 kHz coalesced waveforms, live PID slider tuning, step-response capture, FFT spectrum, XY Lissajous plots, RTT logs, and Perfetto RTOS trace export — no physical board required.
- **Non-Intrusive ELF / DWARF Symbol Engine (`swdscope-elf`)**:
  - Zero-copy parsing via `object` + `gimli` supporting nested `struct`/`class`/`union`, arrays with **lazy O(1) pagination** (handles `uint8_t rx_buf[65536]` effortlessly), **bitfields** (DWARF 4 & 5, signed/unsigned), **enums** (named state step plots & dropdown tuning), `const`/`volatile`/`typedef`, file-local `static` variables, and automatic `.rodata`/Flash read-only protection.
  - **ELF Hot-Reload (`notify`)**: Watches `.elf` rebuilds with 250ms debounce & ELF header integrity verification, automatically remapping watched variables by `canonical_path` (`g_motor_ctrl.foc[0].i_q`) without restarting your session.
- **Coalesced SWD Block Reads & Peripheral Safety Fence (`swdscope-transport`)**:
  - Powered by `probe-rs` (ST-Link V2/V3, J-Link, CMSIS-DAP, ESP USB-JTAG) in **non-halting** mode.
  - Greedy address coalescing (`build_read_plan`) merges nearby SRAM variables into 4-byte-aligned 32-bit MEM-AP burst reads (boosting sampling rate 10×–30× over USB probes).
  - **Hardware Safety Guarantee**: Strictly prevents coalescing or widening across peripheral register regions (`0x4000_0000..0x6000_0000`, PPB `>= 0xE000_0000`, or custom MMIO regions), eliminating read-to-clear (`USART_DR` / `SPI_DR`) side effects.
  - Priority Live Tuning write queue drained before every sample cycle, with atomic 32-bit writes and explicit `⚡ RMW` warnings for bitfields.
- **Three-Tier Multi-Source Protocol Engine (`swdscope-protocol` + `target-sdk/c/swdscope_target.h`)**:
  - **Tier 1 (Zero-Config Text)**: Auto-detects Teleplot (`>iq:1.24`) and headered CSV streams, cleanly separating waveforms from regular RTT/UART logs.
  - **Tier 2 (YAML Declarative Binary)**: Define `magic_header`, `cobs`, or `fixed_length` binary frames with CRC-16 CCITT/Modbus, CRC-32 IEEE, or checksum8, device hardware timestamps, and linear scaling in `protocol.yaml`.
  - **Tier 3 (High-Speed C Single-Header SDK)**: Drop in [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) and call `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)` inside a 20–50 kHz PWM ISR (< 0.3 µs) over SEGGER RTT Up-Channel 1.
- **120 FPS Oscilloscope, LTTB, Trigger Engine & FFT (`swdscope-timeseries`)**:
  - Columnar SoA fixed-capacity ring buffers (zero allocation on push, up to 2²¹ ≈ 2.09M points/channel).
  - **LTTB (Largest-Triangle-Three-Buckets)** viewport downsampling — 100% preserves 1-sample transient glitches and overshoot peaks while rendering ≤ 2400 vertices per frame on `wgpu` (Metal / DX12 / Vulkan).
  - Software digital trigger FSM (`Auto` / `Normal` / `Single`; `Rising` / `Falling` / `Either` / `WindowEnter` / `WindowExit` with hysteresis & pre-trigger ratio), dual measurement cursors (`Δt`, `1/Δt Hz`, `Δy`), XY Lissajous mode, real-time `rustfft` spectrum, and CSV export.
- **One-Click Google Perfetto Bridge (`swdscope-trace`)**:
  - Encodes RTOS task/ISR slices and variable counter tracks into native Perfetto Protobuf (`.pftrace`).
  - Hosts a local CORS HTTP bridge (`127.0.0.1:9001/trace.pftrace`) and opens `https://ui.perfetto.dev` directly in your browser.
- **Built-In AI Agent MCP Server (`swdscope --mcp`)**:
  - Standard JSON-RPC 2.0 over stdio exposing `list_firmware_symbols`, `capture_waveform_stats` (rise time, overshoot %, settling time, FFT peak, downsampled CSV), `write_variable`, and `export_perfetto_trace` — enabling AI coding agents to tune real or simulated PID loops autonomously!

---

## Quick Start

### Build & Run Desktop Workbench (Demo Mode)

```bash
cargo run --release --bin swdscope -- --demo
```

### Load an Example ARM Cortex-M4 ELF + Project

```bash
cargo run --release --bin swdscope -- --config examples/mock_foc_motor/swdscope.yaml
```

### Run Headless End-to-End Benchmark (3-Thread Pipeline + 2M-Point LTTB + FFT + Perfetto)

```bash
cargo run --release --bin swdscope -- --headless-bench
```

### Start AI MCP Server (`swdscope --mcp`)

```bash
# Against the built-in Virtual FOC Motor (great for testing closed-loop AI PID tuning):
swdscope --mcp

# Against a real physical target over SWD:
swdscope --mcp --elf build/firmware.elf --chip STM32G474RETx
```

Example MCP client configuration:
```json
{
  "mcpServers": {
    "swdscope": {
      "command": "swdscope",
      "args": ["--mcp", "--elf", "examples/mock_foc_motor/foc_motor.elf"]
    }
  }
}
```

---

## Linux USB Permissions (`udev`)

On Linux, install the standard `probe-rs` udev rules so non-root users can access ST-Link, J-Link, CMSIS-DAP, and ESP USB-JTAG probes:

```bash
curl -L https://probe.rs/files/69-probe-rs.rules | sudo tee /etc/udev/rules.d/69-probe-rs.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

---

## Workspace Architecture

```text
SwdScope/
├── crates/
│   ├── swdscope-core/        # Shared scalar/symbol/memory/config/message types
│   ├── swdscope-elf/         # Zero-copy ELF+DWARF parser & debounced hot-reloader
│   ├── swdscope-transport/   # Coalesced read planner, probe-rs, UART, Mock FOC motor
│   ├── swdscope-protocol/    # Teleplot/CSV, YAML binary frames (magic/COBS/fixed+CRC), C-SDK decoder
│   ├── swdscope-timeseries/  # SoA ring buffer, LTTB, digital trigger FSM, FFT, step stats, CSV
│   ├── swdscope-trace/       # Native Perfetto .pftrace protobuf encoder & local CORS HTTP bridge
│   ├── swdscope-mcp/         # Standard stdio JSON-RPC 2.0 MCP server for AI hardware tuning
│   └── swdscope-app/         # Cross-platform egui/eframe/wgpu/egui_tiles desktop workbench & CLI
├── target-sdk/c/
│   └── swdscope_target.h     # Single-header C99/C11 high-speed RTT capture & trace SDK
└── examples/mock_foc_motor/  # Ready-to-run ARM Cortex-M4 FOC firmware C source, ELF, & YAML configs
```

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
