# SwdScope

**English** | [简体中文](README.zh-CN.md)

<p align="center">
  <img src="docs/assets/swdscope-workbench.png" alt="SwdScope desktop workbench showing live FOC motor waveforms, tuning controls, FFT spectrum, and RTT logs" width="900">
</p>

SwdScope is a cross-platform, pure-Rust desktop workbench for embedded firmware. It reads
variables from a linked ELF over SWD without halting the CPU or changing firmware, and combines
live plots and safe RAM tuning with RTT/UART decoding, waveform analysis, Perfetto trace
export, and an MCP server for scripted or AI-assisted workflows.

## Features

- **Inspect live firmware variables.** Browse nested structs, lazy arrays, bitfields, and enums
  parsed from DWARF. A rebuilt ELF can be reloaded into a running session. A hardware target
  needs a linked ELF with debug information; relocatable `.o` files are rejected.
- **Sample over SWD safely.** `probe-rs` supports ST-Link V2/V3, J-Link, CMSIS-DAP, and ESP
  USB-JTAG. Polling is non-halting, and nearby SRAM variables are read in coalesced bursts.
  Automatic access is limited to trusted memory ranges; peripheral and unclassified addresses
  are refused.
- **Analyze waveforms.** Live plots, zooming, dual cursors, XY plots, digital triggers, FFT
  spectra, LTTB viewport downsampling, and CSV export.
- **Tune writable RAM online.** Edits are checked against the variable type, tuning bounds, and
  permissions, then verified by a typed readback. Invalid or stale writes are rejected.
- **Read RTT, UART, and custom telemetry.** Text input accepts Teleplot syntax and CSV.
  `protocol.yaml` describes framed binary data: magic headers, COBS, fixed-length frames, CRC,
  scaling, and device timestamps. High-rate capture can use the C SDK below.
- **Share results and automate.** Export native Perfetto `.pftrace` traces and open them through
  a local bridge, or let an MCP client list symbols, capture waveforms, write variables, and
  export traces.

## Quick start

Prebuilt archives for Windows x64, Linux x86-64, and macOS Apple Silicon are available from
[GitHub Releases](https://github.com/Harrison-1eo/SwdScope/releases), each with a SHA-256
checksum. The release builds are unsigned and not notarized: Windows SmartScreen may warn, and
macOS Gatekeeper may block the download. macOS users can build from source or use an
independently signed build.

To run from a checkout (Rust 1.96 or newer):

```bash
# Built-in virtual FOC motor and PID demo
cargo run --release --locked --bin swdscope -- --demo

# Bundled mock project with channels, tuning controls, and a trigger
cargo run --release --locked --bin swdscope -- --config examples/mock_foc_motor/swdscope.yaml
```

The built-in demo needs no hardware. The mock project uses a symbol-layout fixture, not
firmware that can be flashed onto a motor controller.

To connect a target, select a probe in the top bar, set the chip, SWD clock, and RTT option,
click **Load ELF**, choose the linked ELF built from the matching firmware, and click
**Connect**. Then check the variables you want in the ELF Symbols tree. Project files
(`swdscope.yaml`) save the transport, ELF path, channels, tuning bounds, and trigger settings.
Relative paths in a project resolve from the YAML file's directory, not from the process
working directory.

### MCP server

`swdscope --mcp` serves JSON-RPC over stdio. It exposes `list_firmware_symbols`,
`capture_waveform_stats`, `write_variable`, and `export_perfetto_trace`.

```bash
swdscope --mcp                                         # virtual motor
swdscope --mcp --elf build/firmware.elf --chip STM32G474RETx
swdscope --mcp --config swdscope.yaml
```

Hardware MCP mode needs both `--elf` and `--chip`, or a hardware project passed with `--config`.
Point your MCP client at the SwdScope executable with these arguments. Use absolute paths
because the client's working directory may differ. If a hardware MCP connection is lost,
restart the server.

### C SDK for high-rate capture

[`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) is a single-header C99/C11
SDK. In one translation unit, define `SWDSCOPE_IMPLEMENTATION` and choose
`SWDSCOPE_USE_SEGGER_RTT` (with RTT Up-Channel 1 configured) or a custom
`SWDSCOPE_WRITE_BYTES` sink before including the header. Call
`SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)` from the ISR. The header documents RTT setup,
locking for multiple contexts, and the offline test ring.

## Hardware safety

SwdScope can change RAM, so it relies on an accurate memory map. Before using a physical target:

- Use a linked ELF that matches the running firmware, and do not connect with missing symbols
  or stale debug information.
- Automatic reads cover verified SRAM and read-only flash; writes are limited to verified
  writable SRAM. Peripheral registers, PPB, and unclassified addresses are refused. An ELF
  `SHF_WRITE` flag is not enough to make memory safe.
- `memory_regions` is a trusted device description. Declare real SRAM and flash ranges for
  custom layouts and non-Cortex-M targets; never mark peripheral or PPB ranges as SRAM. A
  non-empty map replaces the default Cortex-M SRAM fallback, so list every required range.
- Read-only variables, values outside the declared type or tuning bounds, and writes to memory
  that is not safe SRAM are rejected. A write is reported as successful only after the typed
  readback matches. Bitfield writes use non-atomic read-modify-write.

A memory map has half-open ranges (`end` is exclusive) and `kind` is one of `sram`, `flash`,
`peripheral`, `private_peripheral_bus`, or `unknown`:

```yaml
memory_regions:
  - name: SRAM
    start: 0x20000000
    end: 0x20020000      # illustrative; use your device's actual bounds
    kind: sram
    writable: true
  - name: Flash
    start: 0x08000000
    end: 0x08100000
    kind: flash
    writable: false
```

FFT analysis assumes near-uniform sampling, and LTTB downsampling can hide single-sample spikes.
Use trigger capture or CSV export when every sample matters. Automated tests and Mock mode do
not replace validation on your probe, target, and firmware.

## Requirements

- **Building from source:** Rust 1.96 or newer. Windows needs MSVC Build Tools for `hidapi`.
  Linux needs libudev, X11/xkbcommon, and OpenSSL development packages, plus an OpenGL, EGL, or
  Vulkan driver. See [CI](.github/workflows/ci.yml) for the exact Linux packages.
- **Release binaries:** Windows requires the Microsoft Visual C++ 2015–2022 Redistributable.
  Linux requires glibc 2.39 or newer, `libudev.so.1`, and a graphics driver. macOS is distributed
  for Apple Silicon only and requires Metal.
- **Physical probes:** hardware-in-the-loop validation is not part of automated CI. Test with
  your own probe, target, and firmware before relying on it in production. Run `swdscope --help`
  for command-line options.

On Linux, install the standard `probe-rs` udev rules so non-root users can access debug probes:

```bash
curl -L https://probe.rs/files/69-probe-rs.rules | sudo tee /etc/udev/rules.d/69-probe-rs.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

## Development

The workspace under `crates/` contains the ELF, transport, protocol, time-series, trace, MCP,
and desktop/CLI crates. [`examples/mock_foc_motor/`](examples/mock_foc_motor) contains the demo
fixture and project files. From the repository root:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

For implementation history and detailed behavioral notes, see [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under either of the following, at your option:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

Third-party components and bundled font notices are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
