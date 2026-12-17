# SwdScope (`swdscope`)

<p align="center">
  <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a>
</p>

**SwdScope** is a pure-Rust, cross-platform **non-intrusive SWD live variable oscilloscope**, **declarative binary protocol visualizer**, **live RAM parameter tuner**, **Perfetto RTOS trace bridge**, and **AI MCP hardware-in-the-loop server**.

<p align="center">
  <img src="docs/assets/swdscope-workbench.png" alt="SwdScope desktop workbench showing live FOC motor waveforms, tuning controls, FFT spectrum, and RTT logs" width="900">
</p>

> *"Without modifying a single line of firmware, drop your `.elf` into SwdScope to plot kHz MCU RAM waveforms over SWD, drag sliders to live-tune PID gains while the CPU runs, inspect RTT/UART binary frames, and open RTOS timelines in Google Perfetto with one click."*

---

## Key Features

- **Zero-Hardware 5-Second Demo Mode**: Launch and click **`Try Demo: Virtual FOC Motor`** (or run `swdscope --demo`) to immediately experience 2 kHz coalesced waveforms, live PID slider tuning, step-response capture, FFT spectrum, XY Lissajous plots, RTT logs, and Perfetto RTOS trace export — no physical board required.
- **Non-Intrusive ELF / DWARF Symbol Engine (`swdscope-elf`)**:
  - Parsing via `object` + `gimli` (including compressed debug sections) supporting nested `struct`/`class`/`union`, arrays with **lazy O(1) pagination** (handles `uint8_t rx_buf[65536]` effortlessly), **bitfields** (DWARF 4 & 5, signed/unsigned), **enums** (named state step plots & dropdown tuning), `const`/`volatile`/`typedef`, file-local `static` variables, and automatic `.rodata`/Flash read-only protection.
  - Only linked firmware ELF images are accepted; relocatable `.o` files are rejected with a clear error (link them first). Malformed/unsupported DWARF is reported instead of silently producing partial symbols.
  - **ELF Hot-Reload (`notify`)**: Watches `.elf` rebuilds with 250ms debounce & ELF header integrity verification, automatically remapping watched variables by `canonical_path` (`g_motor_ctrl.foc[0].i_q`) without restarting your session.
- **Coalesced SWD Block Reads & Peripheral Safety Fence (`swdscope-transport`)**:
  - Powered by `probe-rs` (ST-Link V2/V3, J-Link, CMSIS-DAP, ESP USB-JTAG) in **non-halting** mode.
  - Greedy address coalescing (`build_read_plan`) merges nearby SRAM variables into 4-byte-aligned 32-bit MEM-AP burst reads (boosting sampling rate 10×–30× over USB probes).
  - **Hardware Safety Guarantee**: Strictly prevents coalescing or widening across peripheral register regions (`0x4000_0000..0x6000_0000`, PPB `>= 0xE000_0000`, or custom MMIO regions), eliminating read-to-clear (`USART_DR` / `SPI_DR`) side effects.
  - Priority Live Tuning write queue drained before every sample cycle. Values are checked against the variable's type/scaling and read-only metadata (out-of-range values are rejected, never silently clamped); endianness is honored for 16/32-bit writes. Bitfields use non-atomic RMW on SRAM only and are refused for peripheral/PPB registers.
- **Three-Tier Multi-Source Protocol Engine (`swdscope-protocol` + `target-sdk/c/swdscope_target.h`)**:
  - **Tier 1 (Zero-Config Text)**: Auto-detects Teleplot (`>iq:1.24`) and headered CSV streams (`time`, `time_s`, `time_ms`, `time_us`, `time_ns`, …), cleanly separating waveforms from regular RTT/UART logs. Multi-byte UTF-8 split across chunks is reassembled, and timestamp-less lines receive strictly increasing host timestamps.
  - **Tier 2 (YAML Declarative Binary)**: Define `magic_header`, `cobs`, or `fixed_length` binary frames with CRC-16 CCITT/Modbus, CRC-32 IEEE, or checksum8, device hardware timestamps, and linear scaling in `protocol.yaml`.
  - **Tier 3 (High-Speed C Single-Header SDK)**: Drop in [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) and call `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)` inside a 20–50 kHz PWM ISR over SEGGER RTT Up-Channel 1. You **must** define one output sink: `SWDSCOPE_USE_SEGGER_RTT` (configure RTT Up-Channel 1 with `SEGGER_RTT_MODE_NO_BLOCK_SKIP`), or a custom `SWDSCOPE_WRITE_BYTES(ptr, len)`. `SWDSCOPE_USE_INTERNAL_RING` is an offline/unit-test buffer only (not visible to SWD); compiling the implementation without any sink is a compile-time error.
- **Interactive Oscilloscope, LTTB, Trigger Engine & FFT (`swdscope-timeseries`)**:
  - Columnar SoA fixed-capacity ring buffers (zero allocation on push). The GUI defaults to 2¹⁷ = 131,072 samples/channel (~2 MiB per watched channel at 16 B/sample) and 2¹⁶ for dynamically discovered protocol channels; the library API supports up to 2²¹ for benchmarking/advanced use.
  - **LTTB (Largest-Triangle-Three-Buckets)** viewport downsampling returns at most the requested number of real-sample vertices (≤4096 in the GUI). It reduces dense waveforms for `wgpu` (Metal / DX12 / Vulkan), but LTTB is a visual approximation and may miss some single-sample glitches; use CSV export or trigger capture when every sample matters. UI refresh follows the window/compositor repaint rate (commonly up to 120 FPS, hardware-dependent).
  - Software digital trigger FSM (`Auto` / `Normal` / `Single`; `Rising` / `Falling` / `Either` / `WindowEnter` / `WindowExit` with hysteresis & pre-trigger ratio), dual measurement cursors (`Δt`, `1/Δt Hz`, `Δy`), XY Lissajous mode, real-time `rustfft` spectrum, and CSV export.
- **One-Click Google Perfetto Bridge (`swdscope-trace`)**:
  - Encodes RTOS task/ISR slices and variable counter tracks into native Perfetto Protobuf (`.pftrace`).
  - Hosts a local CORS HTTP bridge (`127.0.0.1:9001/trace.pftrace`) and opens `https://ui.perfetto.dev` directly in your browser.
- **Built-In AI Agent MCP Server (`swdscope --mcp`)**:
  - Standard JSON-RPC 2.0 over stdio exposing `list_firmware_symbols`, `capture_waveform_stats` (rise time, overshoot %, settling time relative to the step/trigger instant, FFT peak, and a time-aligned LTTB CSV with at most `downsample_points` rows), `write_variable` (typed/range-validated with readback), and `export_perfetto_trace` — enabling AI coding agents to tune real or simulated PID loops.

---

## Hardware Safety & Prerequisites

- **Firmware ELF must match the target.** In hardware mode, loading/connecting requires an ELF symbol table; switching probes clears old/demo symbols and watched variables, and MCP `--chip` refuses to start without `--elf`. `list_firmware_symbols` cannot switch to another ELF while hardware is attached. Hot-reload marks symbols missing from a rebuilt ELF as stale and stops polling/writing them.
- **Live writes are guarded.** Writes are rejected for read-only variables, declared read-only memory regions, non-finite numbers, and values outside the scalar/bitfield range. Bitfield writes use a non-atomic read-modify-write on SRAM and are refused on peripheral/PPB addresses; do not use bitfield RMW on registers with write-one-to-clear bits or side effects.
- **MCP specifics.** Hardware capture with `step_target_iq` writes `step_variable` (default `g_motor_ctrl.foc[0].target_iq` when present; otherwise pass `step_variable` explicitly) with `step_baseline` before capture, or returns a clear error. `step_applied` reflects an actual write; step-response metrics are anchored at that write instant relative to the trigger snapshot. Write verification compares exact typed readback values (no loose relative tolerance for integers/bitfields). `export_perfetto_trace` only accepts a relative `.pftrace` path inside the MCP server's working directory, rejects traversal, Windows device names/alternate data streams and symlinks, never overwrites an existing file, and returns an error when no trace events were captured (hardware needs target-SDK trace packets).
- **UART / protocol specifics.** A loaded `protocol.yaml` switches UART bytes to binary frame decoding and applies its `transport.baudrate`; if UART is already open it is reopened at the new baud rate before switching decoders. Use **Unload protocol (Text mode)** to return to Teleplot/CSV/log parsing. `protocol.yaml` is size- and field-validated; CRC must be trailing. Port/baud controls are locked while open, and a full reader queue drops in user space with every discarded byte counted and surfaced in UI/toasts. UART/protocol dynamic channels are available for plotting, FFT and CSV export; GUI trigger sources are watched SWD/Mock channels, so unrelated dynamic batches never advance trigger timers.
- **Sampling/FFT caveat.** FFT assumes uniformly spaced samples; the UI warns when spacing is strongly non-uniform or polls were dropped. Protocol channel discovery is capped (32 dynamic channels) to keep memory bounded.
- **Build prerequisites.** A recent stable Rust toolchain with edition 2024 support (Rust 1.85+; developed/tested on 1.96). Windows needs MSVC Build Tools (C compiler for `hidapi`), Linux needs the udev/GTK/X11 dev packages listed in CI plus the probe-rs udev rules below. Physical probe operation cannot be validated without matching hardware and firmware; CI and local regression cover unit/integration tests, mock end-to-end capture, CLI benchmarks and the C SDK compile checks.

### C SDK Output Sink Example

```c
#define SWDSCOPE_USE_SEGGER_RTT
/* SEGGER_RTT_ConfigUpBuffer(1, "SwdScope", buf, sizeof(buf), SEGGER_RTT_MODE_NO_BLOCK_SKIP); */
#include "swdscope_target.h"

void control_isr(void) {
    SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle); /* Up-Channel 1, 20-50 kHz */
}
```

For a custom transport define `SWDSCOPE_WRITE_BYTES(ptr, len)` before the implementation include. See the header comments for trace macros and the offline internal-ring test sink.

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

Paths inside a project YAML are resolved relative to the YAML file's directory first (the example uses `foc_motor.elf`); an absolute path is used as-is. Hardware projects without a valid `elf_path` are rejected rather than connected with Demo symbols.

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

Hardware MCP mode requires both `--elf` (matching linked firmware ELF) and `--chip`; mock mode (`swdscope --mcp` or `--elf <file>` without `--chip`) drives the virtual motor.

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
└── examples/mock_foc_motor/  # C symbol-layout fixture compiled into a demo ELF (not ready-to-run motor firmware), protocol & project YAML
```

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
