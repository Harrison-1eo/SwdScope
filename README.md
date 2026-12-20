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
  - Only linked firmware ELF images are accepted; relocatable `.o` files are rejected with a clear error (link them first). Malformed/unsupported DWARF is rejected as a whole instead of silently producing partial symbols: structural errors are propagated, struct/array/bitfield members must stay inside their parent object, and corrupted data cannot fabricate aliases into unrelated SRAM. A trailing incomplete multi-dimensional flexible array member (GCC emits only its inner subrange) is treated as unaddressable and skipped, not as corruption. Compiler-anonymous members use `<anonN>` paths so they cannot collide with a real `_anon0` member.
  - **ELF Hot-Reload (`notify`)**: Watches `.elf` rebuilds with 250ms debounce & ELF header integrity verification, automatically remapping watched variables by `canonical_path` (`g_motor_ctrl.foc[0].i_q`). Missing symbols are marked stale, queued writes to changed/removed symbols are cancelled, and Mock sessions are reconnected from the new layout. The watcher subscribes first and refreshes the current snapshot immediately, so rebuilds during loading or while Auto-Reload was off are not missed; after a retarget it updates the watched target directory and filename so later in-place rebuilds of the new target are observed; a temporarily dangling link is resolved with `read_link`; its intended target directory is watched once that directory exists (the reloader retries registration about once per second while it is still missing) so creating the new firmware file triggers a reload. File size, per-CU name/comp_dir (32 KiB), global DWARF name/canonical-path copies (32 MiB), section names, compressed DWARF expansion, scope depth/visits, flattened index entries/bytes and array rank are all budgeted and fail with recoverable errors. Same-named statics in different lexical blocks receive distinct stable paths, and duplicate canonical paths are rejected rather than overwritten. Automatic ARM32 SRAM/Flash classification requires ELF `.ARM.attributes` proof of M-profile; other ARM32 images get an unclassified guard and need explicit project `memory_regions`.
- **Coalesced SWD Block Reads & Peripheral Safety Fence (`swdscope-transport`)**:
  - Powered by `probe-rs` (ST-Link V2/V3, J-Link, CMSIS-DAP, ESP USB-JTAG) in **non-halting** mode.
  - Greedy address coalescing (`build_read_plan`) merges nearby SRAM variables into 4-byte-aligned 32-bit MEM-AP burst reads, reducing USB round trips; actual speedup depends on probe, bus and layout (no fixed multiplier is promised).
  - **Automatic-read Safety Fence**: Only verified SRAM (coalesced) or read-only Flash/ROM (exact width, no coalescing) is read automatically. Peripheral registers, PPB and unclassified addresses are **not read at all** and produce a clear UI/MCP notice, preventing `USART_DR` / `SPI_DR` read-to-clear or FIFO-pop side effects. ELF `SHF_WRITE` bits no longer create an SRAM whitelist; non-Cortex-M/custom layouts must declare trusted SRAM/Flash ranges in the project's `memory_regions`.
  - Priority Live Tuning write queue drained before every sample cycle. Every queued write is bound to the current watched-variable identity; values are checked against type/scaling, read-only metadata, and verified safe SRAM (out-of-range/unsafe values are rejected, never silently clamped), with an explicit success/failure receipt in the UI. Bitfields use non-atomic RMW on verified SRAM only and are refused for standard and custom peripheral/PPB regions.
- **Three-Tier Multi-Source Protocol Engine (`swdscope-protocol` + `target-sdk/c/swdscope_target.h`)**:
  - **Tier 1 (Zero-Config Text)**: Auto-detects Teleplot-compatible syntax (shorthand `>iq:1.24`, the official `§` unit suffix such as `25.3§°C`, and `|xy`, `|t`/`|log` flags; `|xy` expands to two same-timestamp channels `<name>.x`/`<name>.y` for plotting y vs x in XY view, while `|t` and `|log` stay logs; legacy `|A`/`|V` remain accepted) and headered CSV streams (`time`, `time_s`, `time_ms`, `time_us`, `time_ns`, …), cleanly separating waveforms from regular RTT/UART logs. Multi-byte UTF-8 split across chunks is reassembled, and timestamp-less lines receive strictly increasing host timestamps.
  - **Tier 2 (YAML Declarative Binary)**: Define `magic_header`, `cobs`, or `fixed_length` binary frames with CRC-16 CCITT/Modbus, CRC-32 IEEE, or checksum8, device hardware timestamps, and linear scaling in `protocol.yaml`. An optional `framing.crc.endian: little|big` independently selects CRC byte order. Both protocol and project YAML reject unknown fields, so a misspelled CRC/scaling key fails loudly instead of silently downgrading integrity or values.
  - **Tier 3 (High-Speed C Single-Header SDK)**: Drop in [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) and call `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)` inside a 20–50 kHz PWM ISR over SEGGER RTT Up-Channel 1. Define `SWDSCOPE_IMPLEMENTATION` in **exactly one translation unit** before including the header (it emits global definitions; other translation units include the header without the macro), and define one output sink: `SWDSCOPE_USE_SEGGER_RTT` (provide `SEGGER_RTT.h` and its implementation first, then configure RTT Up-Channel 1 with `SEGGER_RTT_MODE_NO_BLOCK_SKIP`), or a custom `SWDSCOPE_WRITE_BYTES(ptr, len)`. A custom sink must return the number of bytes actually written (convertible to `size_t`, range `0..len`); a `void` or `bool` sink is not compatible, and a short write means the whole frame is dropped without retry. `SWDSCOPE_USE_INTERNAL_RING` is an offline/unit-test buffer only (not visible to SWD); compiling the implementation without any sink is a compile-time error. Tier-3 trace tracks can optionally be named at startup with `SWDSCOPE_REGISTER_TRACK(track_id, "name")` (or `swdscope_trace_register`), carrying up to 64 UTF-8 bytes in a metadata packet (`0x03`) that the host decoder consumes and applies to subsequent events; unregistered IDs keep `Track_N`/`Event_N`.
- **Interactive Oscilloscope, LTTB, Trigger Engine & FFT (`swdscope-timeseries`)**:
  - Columnar SoA fixed-capacity ring buffers (zero allocation on push). The GUI defaults to 2¹⁷ = 131,072 samples/channel (~2 MiB per watched channel at 16 B/sample) and 2¹⁶ for dynamically discovered protocol channels; the library API supports up to 2²¹ for benchmarking/advanced use. Stored timestamps are strictly increasing: on a backward clock jump or an untrusted large forward jump the ring starts a conservative new clock-segment candidate. Unconfirmed candidates never advance the confirmed timeline (candidate ticks are staged/held as pending without moving the confirmed frontier or bias); a candidate is committed only after consecutive monotonic ticks confirm it, and an interrupted candidate is dropped without touching the confirmed frontier or bias (safe rollback). Late or ambiguous old-epoch samples are folded/clamped at the frontier instead of rewinding time. This is heuristic safety handling, not exact restart detection, so call `reset_timing` at known reconnect/reboot boundaries.
  - **LTTB (Largest-Triangle-Three-Buckets)** viewport downsampling returns at most the requested number of real-sample vertices (≤4096 in the GUI). It reduces dense waveforms for `wgpu` (Metal / DX12 / Vulkan), but LTTB is a visual approximation and may miss some single-sample glitches; use CSV export or trigger capture when every sample matters. The GUI requests repaint at ~60 FPS only while acquisition is running; paused or idle sessions poll at a low cadence to avoid pinning a CPU core. Trigger snapshots are cached and reduced with the same pixel-derived LTTB budget.
  - Software digital trigger FSM (`Auto` / `Normal` / `Single`; `Rising` / `Falling` / `Either` / `WindowEnter` / `WindowExit` with hysteresis & pre-trigger ratio), dual measurement cursors (`Δt`, `1/Δt Hz`, `Δy`), XY Lissajous mode, real-time `rustfft` spectrum, and CSV export.
- **One-Click Google Perfetto Bridge (`swdscope-trace`)**:
  - Encodes RTOS task/ISR slices and variable counter tracks into native Perfetto Protobuf (`.pftrace`).
  - Hosts a local CORS HTTP bridge (prefers `127.0.0.1:9001/trace.pftrace`; if port 9001 is occupied, automatically binds an ephemeral port) and opens the actual bridge URL with `https://ui.perfetto.dev` in your browser.
- **Built-In AI Agent MCP Server (`swdscope --mcp`)**:
  - Standard JSON-RPC 2.0 over stdio exposing `list_firmware_symbols`, `capture_waveform_stats` (rise time, overshoot %, settling time relative to the step/trigger instant, FFT peak, and a time-aligned LTTB CSV with at most `downsample_points` rows), `write_variable` (typed/range-validated; success is returned only when exact typed readback matches), and `export_perfetto_trace` — enabling AI coding agents to tune real or simulated PID loops. `--mcp --config project.yaml` reuses the project's relative ELF path, probe/chip/speed, custom `memory_regions` and channel `tune_min..=tune_max` envelopes for writes and both hardware and Mock capture steps. JSON-RPC batches are supported for clients negotiating MCP 2024-11-05/2025-03-26. Batches that exceed the aggregate limits are rejected before any element executes: the limits are 64 items, 32 `tools/call` entries, an estimated 4,000,000 capture sample cells, at most two trace exports / 10,000 ms of total exported trace time, and at most two Mock ELF reloads / 256 MiB of total ELF input (repeated requests are charged even when the file is unchanged; each ELF read is capped at 256 MiB); batch and single-request replies are capped at 16 MiB, and conservative per-tool response-size bounds are checked before any batch element executes. Mock ELF reload preflight counts each ELF file's size visible at preflight; if a file grows after preflight, runtime enforces the actual byte budget/256 MiB per-file cap fail-closed, and elements already processed earlier in that batch are not rolled back (only batches rejected at preflight are guaranteed to have performed no write/export side effects). MCP capture CSV numeric cells use fixed decimal formatting for magnitudes in `[1e-6, 1e15)` and shortest round-trippable scientific notation outside that range; non-finite values in the primary series are filtered out by LTTB, so the corresponding rows are omitted entirely, while non-finite secondary-channel cells (or missing timestamps) are written as empty cells — never as `nan`/`inf` tokens; header names starting with a spreadsheet formula prefix (`=`, `+`, `-`, `@`, tab or CR) are prefixed with an apostrophe. The MCP trace exporter only accepts relative `.pftrace` paths inside the server working directory; it rejects traversal, Windows device names/alternate data streams, and symlink/junction/reparse parents, refuses to overwrite existing files, creates Unix files with mode 0600, and revalidates the real path/file after writing (a concurrent parent-directory rename by another local process on std-only Unix yields an explicit error rather than a false success). Repeated exports use one monotonic capture clock. Mock tuning state survives listing the same ELF again and is retained only while its content fingerprint is unchanged; an on-disk rebuild or content/layout change reloads it and resets Mock state to defaults. Mock simulates only fields matching the built-in FOC layout; other variables in arbitrary ELF files read as zero. U64/I64 inputs above 2^53 are rejected in integer, decimal/exponent and post-scaling raw forms instead of being silently rounded. Because serde_json can pre-round a decimal `.0` literal near 2^53 before the guard sees it, float-form JSON inputs for U64/I64 are accepted only below 2^50 (use an integer literal for larger exact integers); Mock steps always drive `g_motor_ctrl.foc[0].target_iq` and reject a different explicit `step_variable`. A Mock step also validates `step_baseline` (default `0`) against the same type and project tuning envelope, uses it for the pre-step target samples and as the simulated plant's starting target instead of silently resetting to zero. Both the Mock step baseline and `step_target_iq` must be physically holdable at the current `iq_pid.ki` and inside the simulated plant's ±15 A physical current range: with `ki > 0` the equilibrium condition is `|0.85 × value / ki| ≤ 2`, with `ki == 0` only the zero-current operating point is holdable, and a negative or non-finite `iq_pid.ki` is rejected. An unreachable baseline or target is rejected before any target write or simulated plant reset; the project tuning envelope and declared scalar type still apply alongside this plant-domain check. `--config` honours `probe_rs.enable_rtt` (enabled when omitted/default `true`, disabled only by explicit `false`); hardware `export_perfetto_trace` also requires RTT enabled with the complete worst-case RTT control-block span (16,344 bytes) in verified safe SRAM, otherwise it fails closed. Hardware MCP sessions do not auto-reconnect yet; if a probe disconnect or target reset breaks the connection, restart the MCP server.

---

## Hardware Safety & Prerequisites

- **Firmware ELF must match the target.** In hardware mode, loading/connecting requires an ELF symbol table; switching probes clears old/demo symbols and watched variables, and MCP `--chip` refuses to start without `--elf`. `list_firmware_symbols` cannot switch to another ELF while hardware is attached. Hot-reload marks symbols missing from a rebuilt ELF as stale and stops polling/writing them.
- **Live writes are guarded.** Online writes are restricted to verified safe SRAM and rejected for read-only variables, declared read-only memory regions, non-finite numbers, non-invertible scale/offset, values outside the scalar/bitfield range, and values outside the project/UI tuning envelope. The desktop sends that envelope for sliders, enum choices and Bool controls; MCP `--config` tools (including Mock steps) and the worker/transport enforce an explicitly supplied `allowed_range`. At an F32 tuning bound only the exact distance from the raw bound to its nearest F32 (the value `try_from_f64` produces, at most half the nearer-side ULP, scaled to engineering units) is tolerated; unscaled integers and F64 have zero tolerance, and scaled types get at most one f64 ULP for arithmetic rounding. Identity-scaled (`scale = 1`, `offset = 0`) desktop U64/I64 variables have a separate exact decimal editor that sends an exact typed `Unsigned`/`Signed` value and compares explicit integer bounds with exact integer ceil/floor arithmetic, so values above 2^53 can be tuned without f64 rounding or a redundant float range. Scaled 64-bit desktop variables still use the f64 path and reject magnitudes above 2^53 rather than rounding them. Unscaled direct U64/I64 transport writes preserve the exact typed integer (without a tuning range); large integers with scaling or a range check fail closed, and desktop readback compares the exact typed value. A queued write is cancelled if its watched identity changed or disappeared during ELF hot-reload. Desktop live writes perform a strict typed readback and only report success when the value matches; a write ACK without the expected value is reported as failed/unverified. Bitfield writes use a non-atomic read-modify-write and are refused on standard and custom peripheral/PPB regions; do not use bitfield RMW on registers with write-one-to-clear bits or side effects. `memory_regions` in a project is a trusted device description: never declare peripheral/PPB addresses as SRAM.
- **Probe recovery and exclusivity.** When unplugging a probe or resetting the target causes all read chunks to fail repeatedly, the I/O worker marks the connection lost, retries probe enumeration/attach/RTT with backoff, and surfaces `Reconnecting…` plus manual Reconnect/Disconnect controls. If only RTT reports a reset read pointer (`ReadPointerChanged`/corrupted control block), the backend drops the stale channels and re-attaches RTT at the current control-block address without waiting for all SWD reads to fail; recovery/failure is logged. With an ELF `_SEGGER_RTT` address only that exact block is accepted (a failed exact attach is retried with backoff rather than attaching to a stale RAM-scanned block); automatic scanning is used only when no ELF address is known (the MCP hardware server never performs this fallback scan: it disables RTT and records the reason instead). If an ELF contains `_SEGGER_RTT`, the full conservative worst-case RTT control-block span must fit inside verified safe SRAM/declared project memory: the default 3+3 (3 up + 3 down) layout is 216 bytes, while probe-rs can legally read up to 510 channel descriptors from a crafted/non-default header, so 24 + 510 × 32 = 16,344 bytes is required conservatively. If that worst-case span does not fit, the symbol is untrusted: the desktop shows an explicit safety notice, disables RTT, continues connecting without RTT, never falls back to scanning all RAM, and on ELF hot reload reconnects without RTT rather than switching to auto-scan (preserving the STOP/paused state); the MCP hardware server fails closed at startup with an explicit error instead of continuing or scanning. ELF hot reload updates that control-block address and invalidates cached RTT channel descriptors even when the address is unchanged. RTT channels are selected by their RTT channel number, so a firmware that configures only Up-Ch1 still routes Tier-3 bytes to `sdk_bytes`. Ch1 drains in bounded batches with a low-rate poll throttle. Worker shutdown is bounded even when the auxiliary queue is full. `ProbeRsBackend` reserves the physical-probe lease at construction time, before open/attach, and releases it if spawn fails or the backend is dropped. Automatic reconnect is pinned to the first physical probe it actually connected to, so it cannot silently migrate to another probe while retaining the old exclusivity slot. For hardware the key is the physical probe identity (VID/PID/interface/serial, not the configured chip target or display name); if a synchronous probe call stuck inside probe-rs outlives the bounded 500 ms drop wait, the slot remains marked detached. `TransportWorkerHandle::spawn` returns `WouldBlock` for an overlapping active or detached session on the same physical probe until the old call returns, and the desktop surfaces that as a spawn-error toast. A different physical probe can still connect; a second probe session on the same probe cannot overlap or accumulate. Exclusivity also spans cooperating SwdScope processes through an advisory OS-level lease keyed by a SHA-256 of the physical probe key. It is acquired before the probe is opened, shared by the probe and worker roles of one session, held until the last role drops, and released by the OS if a process exits. On Windows the lease is a named kernel semaphore in the `Local\` session namespace: it is not a filesystem artifact, is shared by the desktop and MCP processes in the same logon session, and processes in another Windows session do not contend with it. On Unix the lease is an advisory `flock` on a no-follow regular lock file in a private per-effective-uid directory (`/run/user/<uid>` when it is a verified private runtime directory, otherwise `/tmp` with sticky/owner checks); the directory is validated by owner/uid and forced to mode 0700, the lock file is verified as a regular file owned by this uid, and paths derive only from `geteuid()`—never from `TEMP`/`TMP`/`HOME`/`USER`/`XDG_RUNTIME_DIR`/`SWDSCOPE_LEASE_DIR`. Unix lock files are intentionally never unlinked. A second SwdScope process receives a `WouldBlock`/actionable error; unrelated debuggers or tools that do not honor these advisory leases, processes in another Windows session, or processes on a different Unix uid are not excluded. Lease setup failures are reported rather than silently granting access. A blocked OS/USB call cannot be cancelled in-process; if it never returns, restart the application. If the probe rejects `set_speed`, connect fails with an actionable message instead of silently using a slower speed while displaying the requested one.
- **MCP specifics.** MCP arguments are validated strictly: unknown/misspelled keys and out-of-range values return `isError: true` rather than being ignored or clamped; automatic captures reject peripheral/unverified addresses instead of issuing reads with side effects. Hardware capture with `step_target_iq` writes `step_variable` (default `g_motor_ctrl.foc[0].target_iq` when present; otherwise pass `step_variable` explicitly) with `step_baseline` before capture, or returns a clear error. Non-triggered step captures record pre-step samples, and hardware no-trigger captures stop at a wall-clock deadline with `actual_duration_ms`/`actual_poll_rate_hz` reported. `Normal`/`Single` trigger misses return an error; an `Auto` fallback reports `stats_basis: "untriggered_capture"` explicitly. `write_variable` succeeds only when exact typed readback matches; otherwise it reports that the write was issued but unverified/mismatched. If a step write succeeded and a later capture read fails, the error states that the target may remain at the new value. `export_perfetto_trace` only accepts a relative `.pftrace` path inside the MCP server's working directory, rejects traversal, Windows device names/alternate data streams and symlinks, never overwrites an existing file, returns user-facing paths without the internal Windows `\\?\` prefix, and rejects missing or excessive trace events.
- **UART / protocol specifics.** A loaded `protocol.yaml` switches UART bytes to binary frame decoding and applies its `transport.baudrate`; if UART is already open it is reopened at the new baud rate before switching decoders. Use **Unload protocol (Text mode)** to return to Teleplot/CSV/log parsing. Loading a Serial project records a persistent Serial transport intent: closing UART or losing the port does not convert the project to Mock; **RUN**/**Connect** reopen the remembered UART with its port, baud rate and protocol, and saving preserves the Serial transport. Only **Try Demo** or explicitly switching to another probe clears that intent. Both protocol and project YAML first pass the syntax-aware safety preflight described under [Project YAML Validation and Compatibility](#project-yaml-validation-and-compatibility), then are size- and field-validated, reject unknown keys and zero scale, and require trailing CRC bytes. Protocol `transport.type` accepts only `uart` (ASCII case-insensitive; surrounding whitespace is trimmed); there may be at most one `device_timestamp`, which must be an unsigned 32-bit integer with `scale > 0` and `offset >= 0`; only exact `scale == 0` is rejected as non-invertible. Optional `framing.crc.endian: little|big` controls only the CRC bytes (defaulting to `framing.endian`), enabling big-endian fields with a little-endian Modbus CRC. Port/baud controls are locked while open; when the decoder falls behind, the desktop stops moving bytes into the pipeline command queue and lets the bounded serial reader count/drop excess bytes instead of growing memory without bound. **STOP** (Pause) pauses both SWD/Mock and UART/protocol ingestion; data arriving while paused is discarded instead of entering buffers, and **Follow Live** is disabled while stopped so it cannot claim to follow paused data. All online write requests are explicitly rejected with a visible receipt while paused and are not queued for replay on resume (press **RUN** to resume acquisition before tuning again). While paused, pending wrap candidates are discarded side-effect free and each text input source drops its pending bytes and any partial line, so RUN cannot concatenate pre-pause bytes with post-pause data into a phantom sample (the CSV schema survives Pause). A transport/session reset is still processed while paused: it resets the SDK/binary timing and dynamic stream clock offsets and rebuilds the per-source text decoders so a new session's CSV schema and first line cannot be swallowed by the old session's state. The write queue is bounded (at most 256 pending writes, latest-wins per variable; superseded requests are reported as superseded), so stale intermediate slider values are not replayed on resume. Protocol switches and UART reopen clear stale frames/captures and reset dynamic trigger/FFT/XY bindings, and framing errors, discarded bytes, SDK CRC errors and sequence drops are shown in the inspector. Serial enumeration reports errors explicitly via `try_list_serial_ports()` instead of disguising them as an empty port list; the reader exposes `last_error`/`is_running`, and fatal read-disconnect reasons are retained for diagnosis. UART/protocol dynamic channels are available for plotting, FFT, CSV export, trigger sources and XY inputs. Dynamic channel discovery is capped at 32; **Clear** releases dynamic channel names, IDs and their `TimeSeriesStore` buffers so repeated Clear does not leak ~1 MiB per old channel (switching protocols also resets and frees them). Raw frames (500), logs (2,000) and trace events (20,000) are rolling bounded histories: evicted-entry counters and warnings are shown in the UI, and Perfetto/CSV exports state when they cover only a retained window. CSV export copies at most 200,000 samples per snapshot window, then advances its time cursor and merges successive windows, so a large retained range is exported across multiple windows instead of being truncated at 200,000 total; concurrent exports to the same path are serialized, each uses an exclusive temporary file in the destination directory with flush/`sync_all` and atomic replacement, and failures clean up their temporary file. On Unix the temporary and final exported files are created with mode 0600; on Windows the file inherits the destination directory's DACL (no explicit DACL is constructed), so sensitive exports should target a private directory. An export is a best-effort snapshot of retained data: evicted samples can be missing, and the UI reports that coverage rather than implying a lossless capture. For zero-config text/CSV input, without an active schema only a time-first header or a simple plain-identifier generic header is accepted implicitly; other non-time generic headers and complex names require an explicit `# columns:`/`# header:` directive or `reset_csv_headers()`. Once a schema exists only an explicit directive/reset switches it; text lines longer than 16 KiB are discarded, and headers containing control characters are rejected. Both library and desktop CSV export normalize CR/LF in channel names to spaces, replace empty or all-whitespace names with `channel_<1-based column>`, prefix spreadsheet-formula leads with an apostrophe, and write non-finite signal cells as empty. Each text input source uses an independent `TextStreamDecoder` and per-source pending bytes; only a prefix bounded by the real host window is pumped once host time yields a strictly positive window (capped to 0.25 s after idle), with remaining bytes kept pending for later windows, timestamp-less rows are spread across that window and capped at its end, parser output timestamps are non-decreasing (ties are possible at the cap), and ring-buffer storage still enforces strictly increasing timestamps. Pending dynamic trigger/FFT/XY bindings saved across a disconnect are restored by name only once the channel is discovered in the new pipeline (cleared by explicit edits/cancel or a new project, persisted on save) so a reused dynamic ID is never aliased. Magic-header/fixed-length resynchronization validates borrowed slices with table-driven CRC and a bounded CRC work budget (512× input amplification, at most 16 MiB byte-work per burst). When tokens are exhausted the decoder pauses at that candidate and retains unscanned bytes for the next feed instead of skipping them, so a short sync-heavy noise prefix or one corrupt fixed-length frame cannot swallow or permanently desynchronize following valid frames. While a throttled backlog remains, the decoder also earns up to four full work budgets per second of idle-time tokens; the desktop pipeline calls `BinaryFrameDecoder::poll_idle` on every loop tick, so a retained valid frame after a near-64 KiB sync flood is emitted without needing further UART bytes (standalone library users should poll `poll_idle` with the monotonic host clock while a protocol session is open). A sustained flood larger than the 64 KiB stream buffer is bounded conservatively: for magic-header/fixed-length framing, compaction retains the unverified head candidate (up to one frame length) plus a tail window of three frame lengths and removes only the middle; removed bytes are reported in `bytes_discarded`/`bytes_compacted` and every compaction increments `buffer_compactions`, so a genuine frame in that middle window may be dropped but is explicitly counted rather than silently ignored. The three-frame tail window keeps a complete maximum-size frame plus up to about two frame lengths of trailing garbage (or two complete tail frames) recoverable by idle polling; more than roughly two frame lengths of garbage after the last complete frame can push that frame out of the tail window, making it unrecoverable. COBS has no recoverable boundary inside a delimiterless overflow fragment and drops it as a framing error (counted in `bytes_discarded`/`framing_errors`). 32-bit device-timestamp wrap/restart, sample/trace shared wrap epochs and C SDK sequence handles are coordinated heuristically: a late low frame does not rewind the confirmed high frontier. The Binary protocol frame carries no sequence counter, so after a timestamp wrap a raw-forward step in the timer-origin region (same batch or with small host elapsed) is bit-for-bit indistinguishable from an in-place forward reboot and stays on the established epoch; only a raw-backward restart or an explicit `reset_timing` returns to epoch 0, while a host-proven modular wrap advances to the next epoch. C SDK trace-only packets likewise have no sequence field and share that forward-origin ambiguity, while sample packets carry a sequence: a frame repeating the current frontier's `seq` and raw timestamp is treated as a current-epoch duplicate across all raw ranges, and a real reboot that produces the same `seq` and raw values at that frontier is indistinguishable from that duplicate and stays on the established epoch. Natural-wrap versus restart decisions otherwise depend on host elapsed-time coverage, sequence evidence and bounded confirmation/lookahead, so other origin-region or large jumps may remain genuinely ambiguous and conservatively stay on the established epoch (or are safely clamped/held for confirmation) instead of guessing. A weak forward-origin restart candidate followed by an old stream that makes an equally large raw jump is also inherently ambiguous; once the candidate self-proves, the decoder prefers the new origin and documents that heuristic choice. The exact tolerance/confirmation boundaries are intentionally not repeated here; see the protocol module comments and tests for the current heuristic boundaries and explicitly indistinguishable cases. Paused input discards pending candidates without side effects. Reconnect resets the clock session. Timestamp disambiguation relies on monotonic host elapsed time: constant-time/offline batch replay without real host elapsed can, for extreme sequences spanning multiple wrap cycles, attribute a jump frame to an adjacent epoch. Call/trigger `reset_timing` at known session reconnect/reboot boundaries (done automatically by desktop reconnect).
- **Sampling/FFT caveat.** FFT assumes uniformly spaced samples over the largest power-of-two suffix window (16–16,384 samples, requiring at least 16 samples). `compute_fft_spectrum` checks sampling quality first: it uses the robust central interval (mean of the middle half of sorted `dt`, trimming 25% on each tail) and measures the trimmed spacing ratio (`p90/p10` of consecutive `dt`) plus pause excess (extra time from intervals at least 1.9× the central interval, as a fraction of span). A stream is rejected with no spectrum when the trimmed ratio exceeds 1.5 (unless it is bounded low-rate jitter: central interval ≥0.5 ms, `p90−p10 ≤2 ms`, and mean interval within 8% of the central interval), when mean deviation from the central interval exceeds 8%, when the largest interval exceeds 16× the central interval, when pause excess exceeds 4% of the span, or for a systematic pure two-level wide alternation (less than 20% of intervals within ±5% of the central interval, less than 10% in the empty valley around the midpoint of p10/p90, and either trimmed ratio >1.515 or `p90−p10 >1.25 ms`). Continuous multi-level jitter that fills that valley is treated as advisory jitter instead of a two-level dropout cadence. Accepted spectra whose trimmed ratio exceeds 1.25 or whose pause excess exceeds 2% are flagged `non_uniform` with `spacing_ratio = max dt / central dt`, and the UI shows an advisory warning; isolated small OS scheduling jitter is tolerated so a healthy 2 kHz Demo still computes FFT. `check_fft_sampling(timestamps)` exposes the same quality verdict for callers even when `compute_fft_spectrum` returns `None`; non-finite/non-increasing timestamps are flagged `non_uniform` with `spacing_ratio = +∞`. This is not an exact dropped-poll counter. `dominant_freq_hz`/`peak_freq_hz` is a heuristic bin-peak detector snapped to the nearest FFT bin (no sub-bin interpolation, DC excluded), not a pure-tone or noise-immune classifier: for `N ≤ 32` a strict single-sinusoid narrowband-purity gate (≥99.8% fitted energy) rejects colored-noise false positives and may also suppress noisy low-purity small-N tones; for `N > 32` the central-interval/MAD threshold is used directly, so strongly colored low-frequency noise (positive-rho AR(1), pink, or brown noise) can still be reported as a dominant peak. The special Nyquist correction is narrower: at every `N`, a joint least-squares model of a constant, an alternating Nyquist component and one lower-frequency sinusoid must fit with R²≥0.998 and the fitted Nyquist amplitude must exceed the fitted lower-frequency amplitude by at least 1% (an almost-zero alternating residual is also accepted). A lower-frequency-dominant mixture is therefore not renamed Nyquist: for `N > 32` it falls back to the strongest non-Nyquist windowed bin, while small `N` may conservatively suppress the peak. This single-companion-tone model does not claim to resolve stronger or multiple companions near Nyquist. Colored noise still cannot trigger the override merely because it has a large alternating projection. MCP `stats.<variable>` includes `fft_sampling_non_uniform` (`true`/`false`, or `null` for fewer than 16 samples) and `fft_sampling_spacing_ratio` alongside `dominant_freq_hz`/`dominant_freq_mag`; when the quality gate rejects the window, `dominant_freq_hz` and `dominant_freq_mag` are serialized in JSON as `null` (not omitted and not replaced by a default numeric value); otherwise they remain heuristic estimates. Use caution when tuning a PID loop from the dominant peak: validate it against the time-domain waveform, and do not treat it as a precision frequency counter or proof of a pure tone on jittery SWD polling or narrowband colored noise. Constant/DC-only inputs do not produce a fake dominant AC peak (only the 0 Hz DC component); extreme finite inputs whose derived spectrum is non-finite return no spectrum instead of NaNs. CSV import accepts quoted fields, empty signal cells and sparse rows, and both GUI and library CSV exports use a union time axis with round-trippable float formatting rather than interpolating onto one channel's clock.
- **Build prerequisites.** Rust **1.96 or newer** (enforced by the workspace `rust-version`; the locked transitive `parlance 0.1.2` declares MSRV 1.96). Windows needs MSVC Build Tools (C compiler for `hidapi`), Linux needs the libudev, X11/xkbcommon and OpenSSL development packages listed in CI, plus a working OpenGL/EGL/Vulkan graphics driver (the hosted CI runner image supplies graphics development libraries); install the probe-rs udev rules below, and note that `rfd` uses the xdg-desktop-portal backend, not GTK3. Physical probe operation cannot be validated without matching hardware and firmware; CI and local regression cover unit/integration tests, mock end-to-end capture, CLI benchmarks and the C SDK compile checks.

### C SDK Output Sink Example

The following is a complete single-translation-unit implementation. `SWDSCOPE_IMPLEMENTATION` must be defined in exactly one `.c`/`.cpp` file. Other source files that call `swdscope_trace_register` or similar helpers should define only their sink and include the header **without** defining the implementation macro again.

```c
#include "SEGGER_RTT.h"

#define SWDSCOPE_IMPLEMENTATION
#define SWDSCOPE_USE_SEGGER_RTT
#include "swdscope_target.h"

static uint8_t rtt_up1[8192];
extern uint32_t dwt_us(void);
extern float i_a, i_b, angle;

void app_init(void) {
    SEGGER_RTT_Init();
    SEGGER_RTT_ConfigUpBuffer(SWDSCOPE_RTT_CHANNEL, "SwdScope", rtt_up1,
                              sizeof(rtt_up1), SEGGER_RTT_MODE_NO_BLOCK_SKIP);
}

void control_isr(void) {
    SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle); /* Up-Channel 1, 20-50 kHz */
}
```

A custom sink is defined by defining `SWDSCOPE_WRITE_BYTES(ptr, len)` before including the implementation header in that same translation unit. It must return the number of bytes actually written. This illustrative skeleton expects the firmware to provide `platform_uart_try_write`:

```c
#include <stddef.h>

extern size_t platform_uart_try_write(const unsigned char *ptr, size_t len);

static size_t swdscope_custom_sink(const unsigned char *ptr, size_t len) {
    /* Return 0..len bytes actually accepted; all-or-nothing, no partial retry. */
    return platform_uart_try_write(ptr, len);
}

#define SWDSCOPE_IMPLEMENTATION
#define SWDSCOPE_WRITE_BYTES(ptr, len) \
    swdscope_custom_sink((const unsigned char *)(ptr), (size_t)(len))
#include "swdscope_target.h"
```

A typical `void`-returning UART send routine cannot be used directly as `SWDSCOPE_WRITE_BYTES`: the SDK uses the return value to decide whether the whole frame was accepted, and a short write drops the frame. See the header comment in [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) for trace macros, the required RTT header, and the offline internal-ring buffer.

C11 builds use atomic sequence allocation, atomic ring head/tail/drop counters plus acquire/release fences, and SEGGER RTT's locking write API; C99 keeps volatile fields with barriers. The atomic counters prevent data races but do **not** preserve allocation-to-wire ordering across preempting contexts. Firmware (C99 or C11) that calls the SDK from more than one execution context must define a real `SWDSCOPE_LOCK()`/`SWDSCOPE_UNLOCK()` critical section around sequence allocation and sink write; the default is a no-op intended for a single ISR context. Ring capacity is required to be a power of two and is checked at compile time in C99/C11/C++.

### Project `memory_regions` Schema & Example

`memory_regions` is the trusted device memory-safety description at the top level of a project YAML. Each section is the half-open range `[start, end)` (`end` is exclusive); `start` and `end` are 64-bit integers (decimal or `0x` hexadecimal), `kind` is one of `sram`, `flash`, `peripheral`, `private_peripheral_bus`, or `unknown`, and `writable` is a boolean:

```yaml
name: My STM32G474 project
poll_rate_hz: 2000
memory_regions:
  - name: SRAM
    start: 0x20000000
    end: 0x20020000      # exclusive; illustrative bounds — use your actual SRAM map
    kind: sram
    writable: true
  - name: Flash
    start: 0x08000000
    end: 0x08100000      # exclusive; illustrative bounds
    kind: flash
    writable: false
  - name: USART1
    start: 0x40013800
    end: 0x40013C00      # deny-list entry; never declare this range as sram
    kind: peripheral
    writable: false
```

- Automatic reads enter only blocks fully contained in an explicit `sram` section, or exact-width blocks fully contained in an explicit non-writable `flash` section. `peripheral` and `private_peripheral_bus` ranges are always refused.
- Supplying any non-empty `memory_regions` disables the built-in default SRAM fallback (`0x2000_0000..0x4000_0000`). Uncovered addresses are treated as unknown and refused; CCM/DTCM, non-Cortex-M targets, and custom linker layouts must be listed explicitly in a trusted project.
- Every section must satisfy `start < end`, and sections with different `kind` values must not overlap. Overlap with the same kind is allowed (for example a read-only subrange inside writable SRAM). Verify ranges against the chip reference manual: marking peripheral/PPB addresses as `sram` breaks this trust boundary.

### Project YAML Validation and Compatibility

Project (`swdscope.yaml`) and protocol (`protocol.yaml`) files are UTF-8 YAML parsed with the maintained `yaml_serde` library backed by pure-Rust libyaml. Exactly one optional leading UTF-8 BOM is stripped before validation and deserialization, including multi-key documents. Unknown fields are rejected at the top level, trigger, channel, memory-region and every transport variant (including a field-less `kind: mock_foc_motor`, which keeps its compact serialized form).

Before any typed values are materialized, `validate_yaml_text_safety` drives libyaml's real parser events and rejects every YAML alias event. **YAML anchors/aliases and merge keys are not supported; repeat shared values inline.** An anchor without any alias cannot expand anything and is accepted. Because this decision uses YAML parser events rather than text scanning, `&`, `*`, `[` and quote characters inside comments, quoted scalars, plain scalars or literal/folded block scalars are data and do not cause false rejections; CR-only, CRLF, LF and Unicode NEL line breaks are handled by the parser. Collection nesting (flow or block mappings/sequences) is limited to 128 levels, and a single configuration input is limited to at most 1,000,000 parser events cumulatively across the entire event stream (multi-document input shares that one budget; it is not a per-document allowance). Project `swdscope.yaml` files are read with a bounded reader of at most 8 MiB (8,388,608 bytes), and `protocol.yaml` files at most 1 MiB (1,048,576 bytes); larger files are rejected. These checks only bound YAML syntax/materialization; the typed limits below still apply.

An empty project `swdscope.yaml`, a file containing only comments, or a file consisting solely of one optional leading UTF-8 BOM is currently accepted by serde as the default `ProjectConfig` (Mock FOC transport, no channels, no hardware access or target writes). That is intentional current behavior rather than a security hole: such a project requests nothing privileged. `protocol.yaml` is not covered by this default-document behavior and is rejected when its mandatory fields are missing.

Project field notes beyond the examples in this README:

- The project `name` is limited to 256 bytes. Channel `canonical_path` must be non-empty and unique, paths are limited to 512 bytes, channel `alias` to 256 UTF-8 bytes and `unit` to 64 UTF-8 bytes; control characters are rejected in paths and labels. Project `ui_layout` is capped at 1 MiB.
- A channel's `tune_min` and `tune_max` are optional, but must be supplied together as finite values with **`tune_min < tune_max`**. A partial or zero-width range is rejected rather than creating a dead or ambiguous slider. `tune_step`, when present, must be finite and greater than zero. The same strict range rule is enforced by project validation, the desktop and MCP. Channel `tune_min`/`tune_max` are engineering-unit bounds after applying the variable's scale/offset.
- `trigger.source_path`, `fft_source`, `xy_x_source` and `xy_y_source` are optional persisted channel references (the latter three accept a canonical symbol path or `proto:<name>` for a dynamic channel) and are bounded to 512 bytes. Analysis bindings are omitted from YAML when unset and default to `None` for older projects. Dynamic bindings become pending across disconnect/session reset and are restored by name only once the named channel is discovered in the new pipeline (explicit edits/cancel or a new project clear them; saving preserves pending choices), so a reused dynamic ID is never aliased to the old channel.
- `transport.kind: probe_rs` accepts `probe_selector`, `chip`, `speed_khz` and `enable_rtt`. **`enable_rtt` defaults to `true`** when omitted and can be disabled only with an explicit `enable_rtt: false`. When RTT is enabled and the ELF has no `_SEGGER_RTT`, the desktop transport may still fall back to a RAM scan (after an optional cached address hint); the MCP hardware server instead disables RTT for that session and records the reason (`export_perfetto_trace` reports that error, while capture and tuning remain available) and never scans. If the ELF declares `_SEGGER_RTT` at an address outside verified safe SRAM/declared project memory, or without room for the complete conservative worst-case RTT control block inside that safe region, it is untrusted: the default 3+3 layout is 216 bytes, but a worst-case legal channel header can describe 16,344 bytes (24 + 510 × 32), so that conservative span is required. The desktop then shows an explicit safety notice, disables RTT, continues connecting without RTT, never falls back to scanning, and on ELF hot reload reconnects without RTT (preserving STOP) rather than switching to auto-scan; the MCP hardware server fails closed at startup with an explicit error instead of continuing or scanning. An exact verified ELF address spanning the worst-case block is the only RTT region accepted for that session.
- `transport.kind: serial` stores `port`, `baudrate` and optional `protocol_yaml`; `transport.kind: mock_foc_motor` needs no fields. Transport selectors and serial ports are bounded to 256 bytes. Relative `elf_path`/`protocol_yaml` references resolve against the project file's directory.

---

## Quick Start

### Install a Release

Tagged releases (`v0.2.0` and newer) publish standalone Linux x86-64, Windows x86-64, and macOS Apple Silicon archives together with SHA-256 checksums. Extract the archive and run `swdscope` (or `swdscope.exe`); the C SDK, example project, README files, and licenses are included. No Rust toolchain is needed for a release archive. The Linux binary is built on pinned Ubuntu 24.04 and requires glibc 2.39 or newer; build from source on older distributions. CI includes a Linux release-package dry-run; the release workflow can also be dispatched on a branch without publishing to exercise all three platform packages. To publish from `workflow_dispatch`, set `publish: true` and supply `release_tag` exactly `v<Cargo version>` (for example `v0.2.0`); tag push publication uses the pushed tag. If the tag already exists, its dereferenced commit must exactly equal this run's `GITHUB_SHA`; otherwise the publish job refuses to attach new-commit artifacts to the old source tag. Windows CI compiles the C SDK with MSVC, and Linux/macOS CI compile it in strict C99/C11 modes. The default workflow builds unsigned artifacts and **contains no code-signing or notarization steps**: Windows SmartScreen warns about an unknown publisher, and macOS Gatekeeper typically blocks an un-notarized arm64 download from a browser (build from source or use an independently signed build; do not bypass Gatekeeper). Verify SHA-256 before first use; commercial distribution must add and configure signing/notarization (Windows `signtool`, macOS `codesign` + `notarytool`) before publishing. No physical probe/target board is available in the automated CI: RTT reset recovery/re-attach, SWD throughput, probe-specific reconnect paths and the detached-worker reconnect edge require a hardware-in-the-loop smoke test before a GA release.

### Runtime Dependencies, Verification & Extraction

Download archives from [GitHub Releases](https://github.com/Harrison-1eo/SwdScope/releases). Archive names follow `swdscope-v0.2.0-x86_64-pc-windows-msvc.zip`, `swdscope-v0.2.0-x86_64-unknown-linux-gnu.tar.gz`, and `swdscope-v0.2.0-aarch64-apple-darwin.tar.gz`; each has a matching `.sha256` file. Archives include `THIRD_PARTY_NOTICES.md` with third-party and bundled-font license texts.

**Runtime requirements:**

- **Windows x64**: Requires the x64 Microsoft Visual C++ Redistributable 2015–2022 (it supplies `VCRUNTIME140.dll`; supported Windows versions normally include the UCRT). If launch reports a missing `VCRUNTIME140.dll`, install Microsoft's official `vc_redist.x64.exe` and retry. Running a release does not require Rust or the MSVC build tools. Release GUI builds use the Windows GUI subsystem and write diagnostic output to `%LOCALAPPDATA%\SwdScope\logs\swdscope.log` (override with `SWDSCOPE_LOG_FILE`); startup markers and uncaught-panic diagnostics are appended there even when tracing produces no events. The default tracing filter is `info`, overrideable with `RUST_LOG`.
- **Linux x86_64**: Requires glibc 2.39+, `libudev.so.1` (Debian/Ubuntu package `libudev1`), and a working Vulkan, EGL, or OpenGL driver. VMs/remote desktops can use Mesa software drivers (for example the `mesa-vulkan-drivers` package). Serial-port discovery relies on udev; native file dialogs use the `xdg-desktop-portal` backend (the default `rfd` feature set in this release does not link GTK3). CI's `ldd` check only proves that linked libraries resolve; it does not validate GPU/desktop-session behavior.
- **macOS Apple Silicon**: The published artifact is `aarch64-apple-darwin` (requires a Metal-capable macOS; no Intel x64 build is provided). Archives are unsigned and not notarized; until trusted signing/notarization is configured, build from source or use an independently signed build rather than bypassing Gatekeeper.

**Verify SHA-256 (from the download directory):**

```bash
# Linux
sha256sum -c swdscope-v0.2.0-x86_64-unknown-linux-gnu.tar.gz.sha256

# macOS
shasum -a 256 -c swdscope-v0.2.0-aarch64-apple-darwin.tar.gz.sha256
```

```powershell
# Windows PowerShell
$file = ".\swdscope-v0.2.0-x86_64-pc-windows-msvc.zip"
$expected = ((Get-Content "$file.sha256" -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
$actual = (Get-FileHash $file -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actual -ne $expected) { throw "SHA-256 mismatch for $file" }
```

**Extract and launch:**

```bash
# Linux: using the Linux archive as an example; create the destination first
mkdir swdscope && tar -xzf swdscope-v0.2.0-x86_64-unknown-linux-gnu.tar.gz -C swdscope
./swdscope/swdscope --version
./swdscope/swdscope --demo

# macOS: unsigned archives are not recommended for browser downloads.
# Build from source (`cargo run --release --locked --bin swdscope -- --demo`)
# or wait for a trusted Developer ID signed and notarized artifact.
```

```powershell
Expand-Archive .\swdscope-v0.2.0-x86_64-pc-windows-msvc.zip -DestinationPath .\swdscope
.\swdscope\swdscope.exe --version
.\swdscope\swdscope.exe --demo
```

Archive binaries are not added to `PATH` automatically. Where examples below invoke `swdscope`, either add the extracted directory to `PATH` or use the executable's absolute path (for example `C:\Tools\SwdScope\swdscope.exe`). The MCP client example `"command": "swdscope"` follows the same rule: use the absolute path to `swdscope.exe` when the directory is not on `PATH`. `--version` and `--headless-bench` do not open a window; run `--demo` from a terminal to see graphics-backend/driver errors. Linux serial access also needs distro-appropriate udev rules; otherwise ports may be denied or listed as unavailable.

To install from source instead:

```bash
cargo install --path crates/swdscope-app --locked
```

### Build & Run Desktop Workbench (Demo Mode)

```bash
cargo run --release --locked --bin swdscope -- --demo
```

### Load an Example ARM Cortex-M4 ELF + Project

```bash
cargo run --release --locked --bin swdscope -- --config examples/mock_foc_motor/swdscope.yaml
```

Relative paths inside a project YAML are resolved **only** against that YAML file's directory (never a same-named file in the process CWD); absolute paths are used as-is. Hardware projects without a valid `elf_path` are rejected rather than connected with Demo symbols. Saving a project stores references beneath its directory as portable relative paths.

### Run Headless End-to-End Benchmark (3-Thread Pipeline + 2M-Point LTTB + FFT + Perfetto)

```bash
cargo run --release --locked --bin swdscope -- --headless-bench
```

### Start AI MCP Server (`swdscope --mcp`)

```bash
# Against the built-in Virtual FOC Motor (great for testing closed-loop AI PID tuning):
swdscope --mcp

# Against a real physical target over SWD:
swdscope --mcp --elf build/firmware.elf --chip STM32G474RETx

# Or reuse a project file (ELF, probe, chip, speed and custom memory_regions):
swdscope --mcp --config swdscope.yaml
```

Hardware MCP mode requires both `--elf` (matching linked firmware ELF) and `--chip`, or `--config` pointing to a project with a hardware transport. Mock mode (`swdscope --mcp` or `--elf <file>` without `--chip`) drives the virtual motor. Non-Cortex-M targets must declare trusted SRAM/Flash ranges via `memory_regions` in the config passed with `--config`.

Example MCP client configuration:
`command` and `args` are resolved by the MCP client, usually with its own working
directory (not the repository or archive root). Replace the placeholders with absolute
paths (and quote them as JSON strings on Windows):
```json
{
  "mcpServers": {
    "swdscope": {
      "command": "<ABSOLUTE_PATH>/swdscope",
      "args": ["--mcp", "--elf", "<ABSOLUTE_PATH>/examples/mock_foc_motor/foc_motor.elf"]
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

Third-party components and bundled font notices are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
