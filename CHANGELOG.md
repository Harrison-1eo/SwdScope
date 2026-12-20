# Changelog

All notable changes are documented here. This project follows semantic versioning.

## [Unreleased] - 2026-12-20

### Release-candidate hardening

- Canonicalize variable paths and tuning envelopes across desktop and MCP;
  explicit project memory maps are authoritative, large 64-bit bitfield values
  are written and verified exactly, and failed Mock writes are rejected instead
  of silently clamped or overwritten.
- Install atomic session snapshots with a reload generation gate that cancels
  queued writes from the previous ELF address generation.
- Fix SDK timer wrap epochs for both sequenced samples and trace-only streams,
  delay idle CRC retries until reset markers are consumed, and reset SDK UI
  counters on protocol switches.
- Replace placeholder third-party license fallbacks with vendored upstream
  files/provenance under `LICENSES/`, use the verbatim Apache-2.0 text, include
  complete MPL-2.0 plus source availability in the release archives, and regenerate
  `THIRD_PARTY_NOTICES.md` (now 309 distinct texts; regenerated SHA-256
  `f5ef621d10341fe89913e1ab2bc9fa10a8d13e95313a6e36816afcfd4ba976f2`).
  Legal texts and notices have one canonical source at the repository root;
  duplicated per-crate `LICENSE-*`, `THIRD_PARTY_NOTICES.md` and `LICENSES/`
  files were removed, and the generator now fails if a crate reintroduces them.
- CI now has read-only default permissions, a weekly advisory schedule and
  Dependabot configuration; SECURITY.md and SUPPORT.md document disclosure and
  the unsigned-artifact/hardware verification limits.
- The one-click Perfetto HTTP bridge now requires a random 256-bit per-session
  capability token in `trace_url()`/`perfetto_ui_url()` (missing, invalid and
  duplicate tokens receive 401 without trace bytes); capacity failures include
  CORS and `Retry-After` headers.
- MCP stdio uses a dedicated bounded-input reader thread and cooperative
  `notifications/cancelled` handling: long captures, trace exports and
  remaining batch items stop at safe checkpoints, and later requests such as
  `ping` are processed. Pure hardware reads retry once after automatic
  `TargetTransport::reconnect`; writes are never blindly retried.
- Desktop accessibility preferences (UI scale 75%–175% and high contrast) are
  persisted through eframe storage and sanitize corrupt/non-finite saved values
  back to safe defaults.
- Lazy arrays can carry per-index metadata overrides. `LazyArrayDesc`/
  `SymbolTable` serde deserialization defaults the new field to empty for older
  data and omits empty overrides when serializing; downstream crates that write
  `LazyArrayDesc` struct literals must add `element_overrides` (source-level API
  change). Older readers ignore non-empty overrides. The built-in Mock FOC table now reports
  `foc[1].target_iq` as read-only while keeping axis 0 tunable, with the correct
  shifted address; symbol fingerprints include overrides.
- The desktop log tab can export all retained RTT/UART/protocol lines as UTF-8
  text on a background thread through a private temporary file and atomic
  rename. Source/text backslashes, CR/LF, all C0/DEL/C1 controls and Unicode
  line separators are escaped; a versioned file header records exported count,
  ring-evicted count and the limits of that count. The wrapped toolbar remains
  reachable at supported UI scales, and the completion toast also reports ring
  evictions.
- The notice generator writes and verifies only the root
  `THIRD_PARTY_NOTICES.md`, validates the canonical `LICENSE-APACHE`,
  `LICENSE-MIT`, `LICENSES/MPL-2.0.txt` and `LICENSES/SOURCE-OFFER.md`, and
  rejects duplicate crate-level copies. Crate manifests retain the canonical
  SPDX identifier `MIT OR Apache-2.0`; source archives and standalone release
  archives carry the root legal texts and notices once.
- CI compiles and runs the single-header Target SDK as C++17 consumers with
  strict warnings on Unix `c++` and MSVC, in addition to the existing C99/C11
  checks; the header passes a local MinGW g++17 `-Wall -Wextra -Werror
  -pedantic` compile/run smoke.
- Desktop project state now tracks an in-process stable fingerprint of the exact
  persisted `ProjectConfig` (startup, successful load and Save/Save As reset the
  baseline). Closing a dirty window is intercepted in `eframe::App::logic`, so
  minimized/occluded frames cannot bypass it, with an explicit dialog offering
  Save project, Cancel, or Discard changes and exit. Successful saves/loads
  dismiss any stale confirmation and revoke a still-pending Exit authorization;
  the one-shot exit grant is bound to the exact confirmed project fingerprint.
  Runtime telemetry/logs do not spuriously
  mark the project dirty. Clear preserves dynamic trigger/FFT/XY selectors before
  the pipeline releases dynamic channels, and waits for the worker's monotonic
  clear-generation acknowledgement before resolving pending `proto:<name>`
  selectors against newly discovered ids. Acknowledgements are scoped to a
  process-unique `PipelineState::instance_id`, so reconnect/hot-reload replacement
  pipelines are never blocked by a marker from a torn-down predecessor.
- The unsaved-project confirmation is shared by non-close destructive actions:
  Open project; dropping a project/protocol YAML; Load protocol.yaml; Unload
  protocol; Load ELF (button or drop); Try Demo; and switching the probe selection. Dirty
  state defers the request behind a true `egui::Modal` with Save/Cancel/Discard;
  the first captured action and its discard label are preserved against extra
  OS drops/closes while deciding. While the modal is open the entire background
  UI, input, drops, AccessKit nodes and async ELF/hot-reload result application
  are frozen, so stale keyboard focus cannot edit through it. Switching probe
  restores the previous selection until confirmed; protocol/ELF paths are
  revalidated/parsed after confirmation and UART reopen or standalone-pipeline
  startup failures are not overwritten by a success toast.

## [0.2.0] - 2026-12-17

### Safety and correctness

- Bind live-tuning writes to watched-variable identity and current safe-SRAM
  regions; cancel queued writes after ELF reload/removal or variable changes.
- Reject bitfield read-modify-write for both built-in and custom MMIO regions.
- Make probe selection exact and fail on ambiguous multi-probe configurations.
- Resolve project references only against the project YAML directory, and save
  in-project paths portably.
- Disambiguate same-basename compilation units in ELF/DWARF symbol paths.
- Rebuild Mock transport layouts after loading or hot-reloading an ELF.
- Pause UART/protocol ingestion as well as SWD/Mock polling with **STOP**.
- Fix large-offset standard-deviation cancellation, isolated out-of-order
  timing-axis bias, SDK timestamp reset handling, trailing endpoint clamping in
  CSV export, and overlong text-line bounds.
- Support non-default C SDK channel counts and enforce its wire limits; use
  SEGGER RTT's own write lock and C11 atomic sequence allocation.
- Restrict automatic reads to verified SRAM (coalesced) or read-only Flash
  (exact width); skip peripheral, PPB and unclassified addresses instead of
  issuing read-sensitive accesses, and never infer an SRAM whitelist from
  writable ELF sections.
- Enforce ELF file size, DWARF decompression, scope-walk/symbol and array-rank
  budgets so malformed firmware cannot exhaust memory or CPU.
- Reject unknown protocol/project YAML keys, read config files with a bounded
  reader, and stop drag-and-drop from silently downgrading a broken protocol
  file to an empty project.
- Correct 32-bit device timestamp wrap, late-frame/epoch handling, C SDK
  16-bit sequence wrap and sample/trace/restart unwrapping; add explicit
  `reset_timing` hooks for transport reconnects.
- Make magic-header resynchronization allocation-free and table-driven,
  refill bad-frame log budgets over time, and preserve RTT/rate processing
  across failed read cycles.
- Harden ring-buffer clock resets, LTTB viewport bounds, multi-channel CSV
  export, sample-by-sample trigger evaluation with streaming global limits,
  and FFT DC/noise-floor/non-finite handling; split Perfetto counter and slice
  tracks even when they share a track ID; make the HTTP bridge retry writes
  until the full payload or deadline.
- Add automatic probe reconnect with backoff, reset dependent decoders on a
  new session, surface Reconnecting/Reconnect/Disconnect UI, and fail connect
  when a probe rejects the requested SWD speed.
- Pin the industrial dark theme for both theme slots so startup is not
  overwritten by the OS default theme.
- Add optional C SDK track-name metadata (`SWDSCOPE_REGISTER_TRACK`,
  `swdscope_trace_register`) decoded into Perfetto track/event names.
- From independent-review follow-up: bound actual zstd/zlib DWARF expansion
  (not just the attacker-controlled size header), cap shared type-DIE AST
  expansion, restrict automatic ELF region classification to 32-bit ARM (other
  architectures get an unclassified guard and require project `memory_regions`),
  and disable the default Cortex-M SRAM fallback whenever any explicit memory
  map is present.
- Correct late high-word frames after a timestamp wrap so they cannot advance
  the epoch again, recognize low-sequence and trace-only restarts after a wrap,
  and keep FFT DC bins separate from AC peak detection when `-DC` is off.
- Harden ring-buffer reset candidates for sub-second clock resets and clamp
  late samples from previous epochs after a confirmed reset.
- From the second independent-review round: use bounded lookahead for
  wrap-boundary timestamps so late frames cannot poison the epoch while
  legitimate forward jumps still advance (exact heuristic boundaries are
  documented in the protocol module); hold restart-candidate first frames and
  add `flush_pending` so single-event traces and samples are released with the
  correct epoch; gate FFT AC peaks by median+MAD statistics (instead of a fixed
  8×median) so moderate tones in noise are not rejected; clamp continuous
  old-epoch samples outside the historical raw window; and mark the non-ARM
  architecture guard `Unknown` with `writable: true` (it grants no permission)
  so it cannot veto explicitly trusted project SRAM writes.
- From the third review round: defer host-unexplained forward jumps after a
  wrap, treat clearly late chains conservatively as previous-epoch, gate epoch
  increments by host time since the epoch anchor, make unconfirmed
  `flush_pending` outputs tentative and side-effect free, and add
  `discard_pending` so paused frames cannot alter decoder clock/sequence state
  (see protocol module heuristic boundary documentation for current rules).
- From the fourth review round: keep a tentative forward baseline after an
  unconfirmed flush so following high-region frames resume the current epoch,
  and hold a bounded lookahead queue of increasing high-region frames before
  committing a forward chain; a late low frame no longer misclassifies a valid
  pending high frame. Exact bounds are part of the protocol module heuristics.

### MCP and networking

- Validate tool arguments strictly; reject unknown/misspelled keys and
  out-of-range values.
- Return an error when Normal/Single triggers miss; expose explicit capture
  basis and make untriggered step captures include pre-step baselines.
- Enforce a wall-clock budget for hardware captures and report actual duration
  and sample rate.
- Accept `Content-Length` after any header in framed stdio MCP transports.
- Make the Perfetto HTTP bridge concurrent and bounded, validate Host/Origin,
  and avoid blocking shutdown on idle clients.
- Fail `write_variable` unless exact typed readback matches; report when a
  failed capture read follows an applied step write; strip the Windows
  verbatim prefix from user-facing paths; cap exported trace event count and
  reject unverified/peripheral variable captures.
- Allow `--mcp --config` to reuse a project's relative ELF path, probe/chip
  settings, speed and trusted `memory_regions`.

### Product and release

- Declare Rust 1.96 as the actual MSRV and verify it in CI.
- Add visible write receipts, disabled offline/unsafe tuning controls, protocol
  framing/SDK drop telemetry, and reconnect locking for hardware target fields.
- Add release packaging for Linux, Windows, and macOS artifacts with generated
  SHA-256 checksum files; verify the tag matches the workspace version and smoke
  test the packaged binary version.
- Add a RustSec advisory audit job to CI and run tests with `--locked`.
- Document unsigned default artifacts, non-Cortex-M memory-map requirements,
  hardware read safety, reconnect/MCP behaviour and known hardware/signing
  limitations.
- From independent-review follow-up: exponential reconnect backoff that waits
  for a successful read before reporting connected, release the old probe
  session before re-opening, preserve config-provided `memory_regions` across
  mock ELF reloads, reset both decoders on a reconnect even while paused,
  preserve GUI auto-probe selection (ambiguous rigs fail at connect), and
  report baseline-write/target-write state on failed captures or trigger
  misses.

### Release-blocking audit follow-up (2026-12-18)

- **ELF/DWARF correctness and resource bounds:** malformed structure errors now
  fail the whole parse; struct/array/bitfield members are range-checked against
  their parent; duplicate canonical paths are rejected; same-named lexical-block
  statics get stable unique paths; section names, DWARF name copies and the
  flattened index are globally budgeted; ARM32 auto SRAM/Flash classification
  requires `.ARM.attributes` M-profile proof; `symbol_address` resolves nested
  struct/array nodes; the watcher refreshes on subscribe, survives symlink
  retargeting and reports overlapping Reloaded/Error events in order.
- **Live tuning safety:** project/UI `tune_min..=tune_max` is enforced by the
  UI, MCP project tools and worker/transport; non-invertible scale/offset is
  rejected; desktop writes require strict typed readback before reporting
  success; plot sliders clamp keyboard input with an explicit bounds check.
- **Transport resilience:** RTT `ReadPointerChanged`/corrupt control blocks
  trigger address-aware re-attach with backoff and logged recovery; hot reload
  updates `_SEGGER_RTT`; worker auxiliary-queue backpressure no longer deadlocks
  shutdown and Drop uses a bounded wait; Mock layout construction never fills
  missing symbols at overlapping default offsets; RTT Ch1 drains in bounded
  batches with high-rate throttling.
- **Protocol/timeline/algorithm fixes:** late old-epoch high frames no longer
  confirm a pending chain and shift timestamps by 2^32 us; epoch-0 late low
  samples need sequence evidence to count as restart; sample/trace share one
  wrap epoch; FFT rejects severe non-uniform spacing and flags moderate
  irregularity without rejecting ordinary scheduling jitter; trigger hysteresis
  re-arms correctly through prefill and completion batches feed the next round;
  CRC work is bounded under dense sync noise; COBS reports discarded bytes;
  round-trip CSV formatting, sparse/quoted CSV parsing, large-finite stats and
  ULP-safe duplicate timestamps.
- **Product workflow:** dynamic UART/protocol channels are selectable as
  trigger and XY sources; Clear releases dynamic channel names/IDs; bounded
  log/raw/trace histories show eviction counts and export warnings; serial
  ingestion applies pipeline backpressure; CSV export uses a union time axis
  with original samples and round-trippable values; FFT notices distinguish
  severe rejection from mild advisory; paused/idle repaint cadence is reduced;
  browser launch no longer blocks the UI; config saves use exclusive randomized
  temporary files and reject partial tune ranges.
- **MCP:** repeated Mock/hardware Perfetto exports share a monotonic logical
  clock; exporting drops plain-text logs each tick so they cannot grow without
  bound; listing the already-loaded ELF preserves Mock state; JSON-RPC batches
  work for older negotiated protocol versions; `sync_all` failures clean up
  the new file; inexact >2^53 U64/I64 JSON inputs are refused; project tuning
  envelopes apply to writes and steps; CSV floats are round-trippable.
- **Release engineering:** CI pins Ubuntu 24.04/macOS 15/Windows 2022, compiles
  the C SDK with MSVC on Windows and runs a Linux release-package dry-run;
  release workflow supports non-publishing `workflow_dispatch` dry-runs; C11
  SDK ring head/tail/drop counters are atomic with C99 fallback and
  compile-time capacity checks.

### Independent re-audit fixes (2026-12-18)

- **ELF:** valid legal GCC multi-dimensional flexible array tails (`u8 x[][4]`,
  `Item items[][2]`) are skipped as unaddressable instead of failing the whole
  ELF; compiler-anonymous members use `<anonN>` so a real `_anon0` member cannot
  collide; CU name/comp_dir copies are charged to one global 32 MiB name budget
  with a 32 KiB per-name cap and CU labels are shared via `Arc<str>`; watcher
  retargeting now replaces the watched target directory/filename for later
  in-place rebuilds.
- **Live writes and Mock:** allowed-range tolerance is limited to half a raw F32
  ULP at the boundary (scaled to engineering units) plus one f64 arithmetic ULP
  only when scaling is non-identity; unscaled integers/F64 have zero tolerance.
  Direct U64/I64 values keep their exact typed integer when unscaled/unranged;
  scaling or range checks above 2^53 and Float-path raw values above 2^53 are
  refused. Mock bindings check exact scalar/bitfield width and real array length
  (never fill a hard-coded 4096 bytes past a shorter `rx_buf`). Desktop enum and
  Bool writes send the tuning envelope, and Mock MCP capture steps run the same
  validation as hardware steps.
- **RTT:** channels are looked up by `UpChannel::number()` rather than compressed
  Vec index, so Ch1-only firmware reaches Tier-3 decoding; a known exact
  `_SEGGER_RTT` address never falls back to a stale RAM-scanned control block;
  initial/reconnect attach retry is anchored to the next poll's clock instead of
  an absolute 2 s worker timestamp; same-address hot reload still invalidates
  cached channel descriptors.
- **Timeline and framing:** a high->low transition at a proven high clock no
  longer unconditional-wraps; host elapsed must cover the span (same-tick
  boundary crossings use a bounded allowance; see protocol module heuristics).
  SDK `seq=0` at the timer origin is immediate restart evidence even after a
  long pause; late low frames are emitted read-only without lowering the
  confirmed raw/host frontier. Binary keeps the frontier during ambiguous
  backward jumps and requires bounded onward-increasing candidate confirmation
  before restarting an epoch (current policy in protocol module heuristics).
  CRC work allows 512x input amplification
  (16 MiB per burst) and **pauses at an exhausted candidate without skipping
  bytes**, so short sync-heavy noise and a single fixed-length CRC error recover
  instead of swallowing or permanently desynchronizing later frames (`>64 KiB`
  sustained floods are bounded by compaction that keeps the unverified head
  candidate plus a three-frame tail window and reports
  `bytes_compacted`/`buffer_compactions`; see the seventh-round follow-up).
  CSV accepts omitted trailing empty fields and silently consumes all-empty
  sparse rows; `f64::MAX` duplicate timestamps saturate finite instead of
  producing `inf`.
- **Workflow/UI:** `workflow_dispatch` publishing now requires and validates
  `release_tag=v<Cargo version>`, passes `tag_name`/`target_commitish`, and the
  publish job directly needs both `verify` and `build`. Clear removes old dynamic
  channel buffers from the store and trigger/clock state (no ~1 MiB/channel
  accumulation); reopening UART clears stale dynamic FFT/XY/trigger bindings.
- **Known limits:** real-hardware RTT reset/re-attach and probe-specific
  disconnect/reconnect behavior remain hardware-in-the-loop validation items;
  automated CI has no physical target. A trace-only origin-region jump after a
  host-proven high frontier can be genuinely indistinguishable without a
  sequence number and conservatively keeps the established epoch unless
  `reset_timing` is called by the transport/session lifecycle (exact heuristic
  bounds are documented in the protocol module). A synchronous
  probe-rs call cannot be cancelled in-process; the detached-worker registry
  blocks overlapping reconnects until it returns, and a permanently stuck call
  requires restarting the application.

### Second independent re-audit follow-up (2026-12-18)

- **MCP JSON integer precision:** decimal/exponent JSON inputs for U64/I64 are
  now limited to `|v| < 2^50`, leaving a wide margin below 2^53 where
  serde_json's pre-rounding could turn `9007199254740991.0` into `...990` and
  still verify against the altered value. Integer literals up to 2^53 remain
  exact. Explicit `step_variable` cannot bypass the Mock target's tuning range:
  Mock steps always validate/drive `g_motor_ctrl.foc[0].target_iq`.
- **Exact bounds and Mock layout:** F32 envelope slack is now the exact distance
  from the raw bound to its nearest F32 (at most half the nearer-side ULP),
  closing asymmetric power-of-two bad-accepts while keeping ordinary boundary
  quantization valid. Mock `flags` binding additionally requires the exact
  bit-0, width-1 unsigned U32 bitfield metadata. Huge exact U64/I64 worker
  feedback messages print the exact typed integer (the legacy f64
  `applied_value` field remains a rounded numeric view); successful writes only
  clear write-related errors, including `Invalid value:`.
- **ELF/watcher:** incomplete arrays are identified structurally (a DWARF
  subrange missing both count and upper bound), not by "array extends past
  parent"; fixed-size out-of-bounds arrays again reject the whole ELF, while
  legitimate GCC multi-dimensional flexible tails with padding remain skipped.
  CU name/comp_dir raw byte length is checked before UTF-8 conversion and invalid
  UTF-8 is rejected without lossy 3x allocation. Watcher retargeting resolves a
  dangling symlink's intended target directory with `read_link`, watches it when
  present, cleans stale target directories even when the new directory was
  already watched, and keeps old names/directories if registration fails. The
  reloader retries registration about once per second while the target's parent
  directory does not exist yet; if the target already exists when registration
  finally succeeds it synthesizes one reload instead of waiting for another write.
- **Timeline:** natural-wrap heuristics use host-elapsed/anchor evidence so a
  long-pause reboot is not promoted to another epoch (exact tolerance and
  confirmation boundaries live in the protocol module heuristic documentation).
  Restart-low suppression applies only to host-proven high frontiers; live
  trace origin jumps use an anchor-aware restart check, low-frontier/
  weak-sequence samples use bounded lookahead, `seq==0` natural wraps after
  drops are not restarts, and Binary origin candidates after multiple wraps are
  emitted on epoch 0 without moving the confirmed frontier.
- **RTT retry detail:** after the sentinel anchors the first retry, the backoff
  is advanced before that attempt so failed retries are spaced 2, 4, 8 seconds.

### Known-risk cleanup follow-up (2026-12-18)

- **Detached worker lifecycle:** an exclusive worker slot is reserved atomically
  at `TransportWorkerHandle::spawn` and released by a RAII guard when the worker
  thread exits. Hardware keys use the selected probe's physical VID/PID/
  interface/serial identity (falling back to identifier only when no serial is
  reported), never the chip target, so the same probe cannot run overlapping
  sessions while a different physical probe remains connectable. After the
  bounded 500 ms `Drop` wait times out, the slot is marked detached and a
  same-probe spawn returns `WouldBlock` (desktop shows the spawn-error toast)
  until the blocking call returns. This also closes the active-handle and Drop-
  grace race; an uninterruptible OS/USB call still requires process restart if it
  never returns. Added slow-transport regression coverage for active overlap,
  detached refusal and eventual reaping.
- **CRC backlog recovery:** `BinaryFrameDecoder` now earns idle-time CRC tokens
  at up to four full budgets per second while a throttled backlog remains, and
  the desktop pipeline calls `poll_idle` on every loop tick. A valid frame
  retained after a near-64 KiB sync flood is emitted without needing further
  UART bytes; CPU work stays bounded (16 MiB CRC byte-work per burst, at most
  four budgets per second of idle time). The refill baseline keeps the greatest
  finite host time seen, so a backwards wall-clock step cannot earn duplicate
  tokens when time returns to the old value; non-finite samples reset the
  baseline conservatively. Added zero-byte poll recovery and clock-oscillation
  regression tests; sustained floods above the 64 KiB stream-buffer cap still
  stay bounded: compaction retains the head candidate and a three-frame tail
  window, discards the unverified middle and reports
  `bytes_compacted`/`buffer_compactions` (final details in the seventh-round
  follow-up).

### Third independent release-audit fixes (2026-12-18)

- **Release workflow and supply chain:** moved macOS CI/packaging from retired
  `macos-14` (x64) to `macos-15` and explicitly install the matrix
  `aarch64-apple-darwin` target; pinned every GitHub Action to a commit, pinned
  Rust 1.96.0 and cargo-audit 0.23.0, added `--locked` to clippy and headless
  runs, and made workspace `cargo package --no-verify` a CI/release check.
  Manual publishing now refuses an existing tag that does not dereference to
  the exact commit being released instead of attaching new binaries to an old
  tag. Linux archive checks assert `ldd` resolves every linked library.
- **License and runtime documentation:** added a deterministic
  `scripts/generate_third_party_notices.py` generator and checked-in
  `THIRD_PARTY_NOTICES.md` covering every locked dependency including OFL/UFL
  font licenses and Unicode-3.0; release archives now include it and CI rejects
  stale notices. READMEs document the Windows `VCRUNTIME140.dll`/VC++
  redistributable requirement, Linux `libudev`/GPU/portal runtime expectations,
  SHA-256 commands for all three platforms, extraction, Gatekeeper quarantine
  handling, PATH requirements, the 9001 port fallback, and the `memory_regions`
  YAML schema. Corrected C SDK examples to define `SWDSCOPE_IMPLEMENTATION`,
  include `SEGGER_RTT.h`, and document/return the custom sink byte count.
- **Project configuration hardening:** untrusted YAML is preflighted by a real
  libyaml event parser (through the maintained `yaml_serde` backend, replacing
  deprecated `serde_yaml`); every alias event is rejected before any typed value
  can be materialized, while anchors without aliases are accepted. Comments,
  quoted/block scalars, CR-only/NEL line breaks and a single leading UTF-8 BOM
  are handled by the YAML implementation rather than by text heuristics. One
  optional BOM is stripped before both preflight and deserialization for
  multi-key project/protocol files; collection nesting is limited to 128 levels
  and a single input to 1,000,000 parser events cumulatively across the whole
  event stream (multi-document input shares that one budget). Project files
  (`swdscope.yaml`) are capped at 8 MiB and protocol files (`protocol.yaml`) at
  1 MiB by bounded readers. Field-less `mock_foc_motor` now rejects unknown keys while keeping its compact
  serialized form. Validation bounds alias/unit/source/port metadata, rejects
  duplicate channel paths and overlapping regions of conflicting kinds, and
  persists optional `fft_source`/`xy_x_source`/`xy_y_source` bindings with
  backward-compatible `None` defaults. Memory-region docs now state half-open
  bounds and that CCM/DTCM requires an explicit trusted project region.
- **Perfetto/HTTP trace hardening:** trace-local UUIDs are allocated
  sequentially, independently of arbitrary 64-bit track IDs, and checked for
  exhaustion instead of wrapping, saturating or reusing the root/zero UUID;
  multiple counter signals on one track receive separate descriptors and event
  names. `.pftrace` saves write and `sync_all` a uniquely named sibling
  temporary file, then rename it into place, so symlink entries are replaced
  rather than followed. Encoding/write/sync/rename failure removes the
  temporary file and returns an error; on rename failure the destination is
  left intact. This is best-effort durability with a Unix directory sync, not a
  power-loss guarantee. The HTTP
  bridge rejects duplicate `Host`/`Origin`, malformed/folded headers,
  unterminated requests (`400`), and headers beyond the exact 8 KiB limit
  (`431`) instead of answering a truncated request with `200`.
- **Documentation aligned with the hardening work:** READMEs now describe
  official Teleplot `§unit`/`|xy`/`|t`/`|log` compatibility, optional
  `framing.crc.endian`, strict `transport.type`/`device_timestamp` rules,
  content-fingerprint-based Mock tuning retention, Mock's built-in FOC-only
  simulation scope (other ELF variables read as zero), `probe_rs.enable_rtt`
  handling, hardware MCP export failing closed without safe-SRAM RTT and current
  hardware MCP sessions requiring a server restart after disconnect, MCP export
  rejecting all junction/reparse/symlink parents with mode 0600 on Unix and
  post-write verification, STOP rejecting writes with receipts and bounded latest-wins queues,
  probe-lease/reconnect pinning, fail-closed untrusted RTT symbol addresses,
  and serial-port diagnostics. Both language versions' C SDK examples compile
  strictly as C99, C11, and C++17 against an RTT stub.

### Fourth independent release-audit fixes (2026-12-18)

- **YAML safety boundary rebuilt on real parser events:** replaced the
  hand-written anchor/alias scanner with libyaml event parsing. Anything that
  looks like an alias in a comment, quoted/plain scalar or block scalar is no
  longer misclassified as syntax, while real aliases hidden behind CR-only/NEL
  line breaks or apostrophes inside block scalars can no longer evade
  detection. Aliases are rejected before serde materializes a value (closing the
  170 KB PoC that expanded to roughly 962 MB in the old scanner); anchors without
  aliases remain valid. Collection nesting (flow or block) is capped at 128 and a
  single input at 1,000,000 events cumulatively across all documents
  (multi-document streams share one budget; this is not a per-document
  allowance). Project YAML is capped at 8 MiB and protocol YAML at 1 MiB by
  bounded readers. Empty, comments-only or BOM-only project YAML is still
  accepted by serde as the default `ProjectConfig` (Mock transport, no channels,
  no hardware access); this is documented as intentional current behavior, not
  a security hole. Project and protocol loaders strip exactly one
  leading BOM before preflight/deserialization, fixing multi-key BOM files.
  Migrated the workspace from deprecated `serde_yaml` 0.9 to maintained
  `yaml_serde` 0.10.7. Regression tests cover CR-only, NEL, block-scalar quotes,
  legal `&`/`*` and many literal brackets in block/quoted scalars, BOM
  round-trips, anchors without aliases and real over-deep collections.
- **License completeness and honesty:** third-party notice generation now
  recursively collects attribution texts under font directories, so embedded
  fonts' `emoji-icon-font-mit-license.txt` (copyright John Slegers),
  `Hack-Regular.txt`, `OFL.txt`, `UFL.txt` and `egui-icons.txt` are included.
  Rust sources such as `src/copying.rs` are never treated as COPYING licenses.
  Missing root license notices produce clearly labelled standard MIT/Apache/BSL
  template fallbacks with a holder placeholder; Cargo metadata authors are no
  longer substituted into copyright lines and no fallback is described as a
  verbatim upstream notice. SPDX expressions are parsed into OR alternatives
  and AND conjuncts so every required supported component is emitted instead of
  returning after the first match. The regenerated notices are checked by
  `--check` and include explicit regression assertions for the font
  attributions.
- **RTT defaults and tuning-range consistency:** `probe_rs.enable_rtt` now truly
  defaults to `true` (omitted or `true` enables RTT; only explicit `false`
  disables it) in both serde paths and is covered by regression tests. On the
  desktop transport, enabled RTT without an ELF `_SEGGER_RTT` symbol may still
  try a cached hint/full scan. The MCP hardware server is stricter: it disables
  RTT for that session and records the reason (`export_perfetto_trace` reports
  that error, while capture/tuning remain available) and never scans. When the
  ELF declares `_SEGGER_RTT` at an address outside verified safe SRAM/declared
  project memory, or without room for the complete conservative worst-case
  RTT control-block span in that safe region, the symbol is untrusted. The
  conservative requirement is 16,344 bytes (24-byte header + 510 legal ×
  32-byte channel descriptors), not merely the 216-byte default 3+3 up/down
  layout, because `probe-rs` can read up to 510 descriptors from a crafted or
  non-default header. The desktop shows an explicit safety notice, disables
  RTT, continues connecting without RTT, never falls back to scanning, and on
  ELF hot reload reconnects without RTT instead of switching to auto-scan
  (preserving the STOP/paused state), while the MCP hardware server fails
  closed at startup with an explicit error. An ELF-provided verified exact
  address covering that worst-case span is the only RTT region accepted for
  that session. `tune_min == tune_max` is rejected
  uniformly (strict `min < max`) so zero-width dead sliders cannot be saved or
  loaded.
- **Physical probe exclusivity across processes:** every physical-probe lease
  now backs the in-process roles with an advisory OS-level lease keyed by a
  SHA-256 of the physical identity, acquired before opening the probe and
  released by the kernel on process exit. Windows uses a named kernel semaphore
  in the `Local\` session namespace (not a filesystem artifact; shared within
  one logon session, not across Windows sessions). Unix uses an advisory
  `flock` on a no-follow regular lock file in a private per-effective-uid
  directory (`/run/user/<uid>` when verified private, otherwise `/tmp` with
  sticky/owner checks), validated by owner/uid, mode 0700 and file type, with
  paths derived solely from `geteuid()` and never from environment variables
  such as `TEMP`/`HOME`/`XDG_RUNTIME_DIR`/`SWDSCOPE_LEASE_DIR`; lock files are
  retained rather than unlinked. A second cooperating SwdScope process receives
  `WouldBlock`/a clear "another SwdScope process already owns..." error and can
  reconnect after release. These are advisory leases among SwdScope processes,
  not a claim of exclusivity against unrelated debuggers, other Windows
  sessions or different Unix uids.
- **MCP aggregate work budgets and Mock baseline:** JSON-RPC batches are
  preflighted before any element runs (at most 64 items, 32 tool calls, an
  estimated 4,000,000 capture cells, two trace exports and 10,000 ms cumulative
  trace time); conservative per-tool response bounds are checked before any
  batch element executes, so a batch rejected by preflight causes no writes or
  exports, and both batch and single replies are capped at 16 MiB. ELF reload
  preflight accounts for each file's size visible at preflight; a file that
  grows afterwards makes the runtime read fail closed on the actual
  budget/per-file cap, without rolling back elements already processed earlier
  in that batch. Mock steps honour and validate `step_baseline` against the
  same type/project tuning envelope and initialise the simulated plant at the
  baseline steady state, so pre-step samples and step metrics start near that
  baseline instead of at zero.
- **STOP/UI, desktop data-entry and export:** STOP rejects online writes with a visible
  receipt, does not queue them for replay on resume, and disables Follow Live
  so the plot controls match the paused state. Plot keyboard navigation no
  longer intercepts Ctrl/Alt/Cmd shortcuts. Identity-scaled (`scale=1`,
  `offset=0`) desktop U64/I64 variables get an exact decimal editor that sends
  typed integers and compares explicit bounds with integer ceil/floor
  arithmetic, permitting values above 2^53 without f64 rounding; scaled
  64-bit variables still reject values above 2^53 explicitly. Serial projects
  retain their transport intent across UART close/disconnect, RUN/Connect
  reopens the remembered port/baud/protocol, and saving preserves Serial; only
  Try Demo or selecting another probe clears it. Concurrent CSV exports to one
  path are serialized through exclusive sibling temp files with flush/sync and
  atomic replacement (at most 200,000 samples are copied per snapshot window,
  with successive windows merged to cover the retained range; best-effort
  retained-window coverage is surfaced in the UI). Release Windows GUI builds use the GUI
  subsystem and append startup/panic/tracing diagnostics to
  `%LOCALAPPDATA%\\SwdScope\\logs\\swdscope.log` (override
  `SWDSCOPE_LOG_FILE`, default filter `info`, override `RUST_LOG`).
  Perfetto file saving
  uses a time/PID/counter-unique sibling temp file created exclusively (0600 on
  Unix), `sync_all`, atomic rename and cleanup on failure; new tests cover
  rename failure cleanup, missing parents, concurrent writers preserving one
  complete trace, and Unix mode. The symlink regression now prints an explicit
  `SKIPPED ...` diagnostic when an unprivileged Windows runner cannot create a
  symlink instead of silently doing nothing. Documentation no longer claims
  that sequential UUID allocation covers every representable event count or
  that a failed save can never affect the destination; the actual bounds and
  best-effort durability are stated.
- **Self-contained crate archives:** every workspace crate now points at its
  own local README and includes both `LICENSE-MIT` and `LICENSE-APACHE`, so
  `cargo package --workspace --locked --no-verify` produces usable `.crate`
  archives without the earlier broken inherited README references. The
  per-crate license copies mentioned in this historical snapshot were later
  removed in favor of the single root license source. The
  pre-publish remote-tag check remains a point-in-time guard; if repository
  write access is shared, verify that the release tag still dereferences to the
  intended source commit after publication.
- **Desktop Mock Step Test 5A:** the button now first settles the simulated
  plant at `target_iq = 0` through `TriggerStepResponse`, then issues the real
  5 A target through the normal typed write queue before capturing. This keeps
  the observed closed-loop rise/overshoot transient instead of replacing it
  with a pre-solved steady-state shortcut.

### Release-core follow-up (2026-12-19)

- **RTT trust boundary wording unified (final span):** Desktop and MCP
  behavior for enabled RTT is documented consistently in both READMEs and
  earlier entries. Desktop: a missing `_SEGGER_RTT` may still use a cached
  address hint and then a full RAM scan; a present `_SEGGER_RTT` outside
  verified safe SRAM/declared project memory, or without room for the complete
  conservative worst-case control-block span (16,344 bytes = 24 + 510 × 32;
  the default 3+3 layout is 216 bytes), disables RTT with an explicit safety
  notice, never scans, continues connecting without RTT, and an ELF reload
  reconnects without RTT instead of switching to auto-scan while preserving the
  STOP/paused state. MCP hardware: a missing symbol disables RTT for the
  session and records the reason (`export_perfetto_trace` errors with that
  reason; capture and tuning stay available); an unsafe symbol fails closed at
  startup instead of connecting or scanning. No documentation claims the
  desktop can scan an unsafe symbol address.
- **FFT sampling-quality and dominant-peak limits (final rules):** READMEs
  document the current `compute_fft_spectrum`/`check_fft_sampling` behavior:
  largest power-of-two suffix window of 16–16,384 samples (at least 16
  required); robust central interval (25% trimmed mean of sorted `dt`), trimmed
  `p90/p10` spacing ratio, mean-vs-central deviation (8%), max/central interval
  (16×), pause-excess checks using intervals of at least **1.9×** the central
  interval (4% hard reject, 2% advisory), a bounded low-rate jitter allowance
  (central interval ≥0.5 ms, `p90−p10 ≤2 ms`, mean interval within 8% of the
  central interval), and rejection of systematic pure two-level wide alternation
  (<20% of intervals within ±5% of the central interval, **<10% of intervals in
  the empty valley around the midpoint of p10/p90**, and either trimmed ratio
  >1.515 or `p90−p10 >1.25 ms`); continuous multi-level jitter that fills that
  valley is treated as advisory jitter rather than a two-level dropout cadence.
  `FftSpectrum` exposes `non_uniform`/`spacing_ratio`, and `WaveformStats`
  (serialized in MCP `stats.<variable>`) exposes
  `fft_sampling_non_uniform`/`fft_sampling_spacing_ratio`.
  `dominant_freq_hz`/`peak_freq_hz` is a heuristic bin peak (nearest bin, no
  sub-bin interpolation, DC excluded), not noise-immune: for `N ≤ 32` a strict
  single-sinusoid narrowband-purity gate (≥99.8% fitted energy) rejects
  colored-noise false positives and may suppress noisy low-purity small-N
  tones, while for `N > 32` ordinary peaks use the central-interval/MAD
  threshold directly and strong colored low-frequency noise (positive-rho
  AR(1), pink, brown) can still be reported as a dominant peak. The special
  Nyquist correction requires the same narrowband-purity residual gate at
  **every** `N`, so it never overrides an ordinary non-Nyquist peak merely
  because colored noise has a large alternating projection; a pure or
  Nyquist-dominant tone still passes only with that all-N purity evidence.
  PID tuning must not treat the dominant peak as a precision frequency counter
  or proof of a pure tone.
- **License notices fail closed per declared SPDX expression (final rules):**
  the notice generator parses every declared SPDX expression unconditionally
  into disjunctive normal form by OR alternatives and AND conjuncts. An
  alternative is supported only when every token is a known fallback/bundled
  token: alternatives containing `WITH` exceptions, `LicenseRef` identifiers
  or unknown tokens are unsupported and are never relied on for coverage. An
  OR expression passes when at least one plain non-`WITH` alternative is fully
  backed by evidence, so the locked
  `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` packages are covered
  by their MIT/Apache-2.0 branches; pure `WITH`/`LicenseRef`/unknown-only
  expressions fail closed in both coverage verification and fallback emission.
  For every supported `AND` alternative, each token must match a notice text
  collected from that package (required/forbidden marker rules cover MIT,
  Apache-2.0, BSL-1.0 and the bundled-only OFL-1.1, Ubuntu-font-1.0,
  Unicode-3.0, Zlib, BSD-2-Clause, BSD-3-Clause, ISC, MPL-2.0 and CC0-1.0
  tokens); a missing bundled-only text such as OFL/UFL/Unicode fails
  generation instead of being assumed. Built-in self-tests run before every
  `--check` and generation, covering complete and incomplete AND coverage;
  live generation also verifies all four currently locked AND packages (`dpi`,
  `epaint_default_fonts`, `unicode-ident`, `unicode-properties`). Generation
  writes the root notice; per-crate copies from earlier iterations were later
  consolidated into that single root source (see Unreleased).
- **YAML parser provenance and limits:** `YamlEventParser::parser_ptr` now
  takes `&mut self` and returns `self.parser.as_mut_ptr()`; `new` holds a
  mutable guard and `Drop` uses `&mut self`, so every libyaml write goes
  through an exclusive borrow instead of casting a shared pointer. Added core
  regression tests pin the cumulative multi-document event budget (the error
  reports exceeding 1,000,000 parser events across all documents), and the
  accepted default `ProjectConfig` for empty, comments-only or BOM-only project
  YAML. READMEs document that budget as per input stream (including
  multi-document accumulation), the 8 MiB `swdscope.yaml` and 1 MiB
  `protocol.yaml` size caps, and the intentional default-document behavior.
- **Lease, RTT control-block span and MCP budget/CSV docs synced with the r3
  code:** READMEs now describe the current cross-process lease (Windows
  `Local\` named kernel semaphore; Unix per-effective-uid private directory with
  no-follow `flock` lock file, paths from `geteuid()` only, never environment
  overrides), the requirement that the complete conservative worst-case RTT
  control-block span fit inside verified safe SRAM (default 3+3 layout 216
  bytes; worst-case legal channel header 24 + 510 × 32 = 16,344 bytes, which is
  what desktop and MCP conservatively require), and the MCP batch budgets added
  in the current tree (at most two Mock ELF reloads and 256 MiB of total ELF
  input per batch, repeated requests charged even when unchanged; per-file cap
  256 MiB; preflight uses the size visible at preflight, and a file that grows
  afterwards fails closed on actual bytes at runtime without rolling back
  earlier batch elements). MCP capture CSV formatting is documented precisely:
  fixed decimals for magnitudes in `[1e-6, 1e15)`, shortest round-trippable
  scientific notation outside that range, non-finite values in the primary
  series filtered out by LTTB so their rows are omitted entirely, non-finite
  secondary-channel cells (and missing timestamps) written as empty cells
  (never `nan`/`inf` tokens), and an apostrophe prefix for header names
  starting with `=`, `+`, `-`, `@`, tab or CR.
- **Release checksum verification:** the Windows packaging step in
  `release.yml` now reads back the first field of the `.sha256` file it just
  wrote and compares it with the archive's computed SHA-256 instead of hashing
  the same archive twice; the disclosed tag TOCTOU residual risk is retained.

### Release documentation and notice-verification follow-up (2026-12-19)

- **Notices fail closed for every declared license expression:** the generator
  now parses every package's SPDX expression unconditionally into OR
  alternatives (no `AND`-only shortcut). Alternatives containing `WITH`
  exceptions, `LicenseRef` identifiers or unknown tokens are unsupported; an
  OR expression passes only through a supported plain alternative, so the
  locked `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` packages are
  covered by their MIT/Apache-2.0 branches, while pure `WITH`/`LicenseRef`/
  unknown-only expressions fail in both coverage verification and fallback
  emission. Every token of a supported `AND` alternative still needs matching
  collected evidence. Evidence rules now match canonical untitled Zlib text
  (`foldhash`, `slotmap`, `zlib-rs`) and the short MPL-2.0 Exhibit-A notice
  (`serialport`). Self-tests cover mixed-OR acceptance, pure-unknown rejection
  in both entry points and every bad expression. Generation writes only the
  root notice; `--check` verifies it byte-for-byte, validates the canonical root
  legal files, and rejects duplicate crate-level copies. The final regenerated
  `THIRD_PARTY_NOTICES.md` hash is recorded in the Unreleased section.
- **Desktop CSV and text/CSV behavior aligned with the code:** CSV export
  copies at most 200,000 samples per snapshot window and merges successive
  windows across the full retained range instead of truncating the total at
  200,000; Unix temporary/final files are mode 0600 and Windows files inherit
  the destination directory's DACL (no explicit DACL; use a private directory
  for sensitive exports). Zero-config CSV rules are documented: without an
  active schema only time-first or simple plain-identifier generic headers
  are implicit; other generic/complex names need `# columns:`/`# header:` or
  `reset_csv_headers()`; an existing schema switches only explicitly; lines
  over 16 KiB are discarded and control-character headers are rejected. Export
  headers normalize CR/LF to spaces, empty or all-whitespace names to
  `channel_<1-based column>` (both the library exporter and the desktop
  streaming exporter apply the same normalization), and formula-leading names
  get an apostrophe; non-finite signal cells are empty.
  Each text input source has an independent decoder and per-source pending
  bytes (no hard byte cap is claimed); only a prefix bounded by the real-host
  window is pumped once a strictly positive host window exists (0.25 s max
  after idle), with remaining bytes kept for later windows, timestamp-less
  rows are spread and capped at the window end,
  parser output is non-decreasing (ties possible at the cap), and ring storage
  remains strictly increasing. Pending dynamic trigger/FFT/XY bindings survive
  disconnect/session reset as names, clear on explicit edits/cancel/new
  project, persist on save, and restore only when the named channel appears in
  the new pipeline (never aliasing a reused dynamic ID). Ring clock-reset
  handling uses a conservative segmented clock: unconfirmed backward or
  untrusted large-forward candidates never advance the confirmed timeline,
  commit only after consecutive monotonic ticks, and are dropped without
  touching the confirmed frontier or bias (safe rollback) when interrupted;
  this is heuristic folding/clamping, not exact restart detection. Call
  `reset_timing` at known session boundaries.
- **RTT, MCP and protocol docs aligned with current code:** RTT safety now
  requires the complete conservative worst-case control-block span in
  verified safe SRAM: default 3+3 layout is 216 bytes, while a worst-case legal
  channel header can describe 24 + 510 × 32 = 16,344 bytes, so 16,344 is the
  conservative requirement for desktop and MCP. An unsafe desktop
  `_SEGGER_RTT` shows a safety notice, disables RTT, continues connecting
  without RTT, never scans, and reconnects without RTT on ELF hot reload while
  preserving STOP; MCP fails closed at startup. MCP `dominant_freq_hz` and
  `dominant_freq_mag` are serialized as JSON `null` (not omitted/defaulted)
  when the quality gate rejects the window; in MCP capture CSV, non-finite
  primary-series values are filtered out by LTTB so their rows are omitted,
  while non-finite secondary-channel cells are blank. MCP ELF-reload preflight
  uses the file size visible at preflight;
  post-preflight file growth fails closed on actual bytes at runtime without
  rolling back earlier batch elements (only preflight-rejected batches
  guarantee zero write/export side effects). Protocol `transport.type` accepts
  `uart` case-insensitively with surrounding whitespace trimmed. Protocol
  timestamp tolerance details point at the protocol module comments/tests for
  the current heuristic boundaries and explicitly indistinguishable
  origin/large-jump cases instead of repeating frozen 1%/4% thresholds.

### Seventh independent release-audit follow-up (2026-12-19)

This final follow-up closes the remaining review findings. Where an earlier
0.2.0 entry above described an intermediate behavior, the facts in this
section are the final ones.

- **SPDX notice verification is strict and fail-closed in both entry points:**
  `parse_spdx_alternatives` now scans the expression token by token by
  position instead of using a filtering `findall`. Any character that cannot
  start a token (for example `!`, `&`, `?`, `,`, `;`, `@`, or a standalone
  `+`/`-`/`.`), unbalanced parenthesis, missing operand and
  consecutive/misplaced operator raises `ValueError` immediately; malformed
  inputs such as `MIT AND !Apache-2.0`, `MIT OR Apache-2.0 &`, `???`,
  `MIT AND AND Apache-2.0` or an unclosed `(MIT OR Apache-2.0` are rejected by
  the parser, `fallback_texts` and `verify_and_license_coverage` even when
  complete MIT/Apache evidence is supplied. Lexically formed but unknown
  tokens (for example `MIT+`) still fail closed as unsupported. Valid legacy
  `MIT/Apache-2.0` and mixed `OR` expressions parse to the same DNF as before.
  Expressions are parsed unconditionally per OR alternative: `WITH`-only,
  `LicenseRef` and unknown alternatives are never relied on for coverage,
  while mixed expressions such as
  `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` are satisfied by their
  plain MIT/Apache-2.0 branches; every token of a supported `AND` alternative
  must still be backed by collected evidence. The seventh-round snapshot covered
  all 561 locked third-party packages (292 distinct license/notice texts);
  duplicated per-crate copies were later removed and superseded by the 309-text
  single-source regeneration recorded in Unreleased. The built-in self-tests
  (including the malformed-token matrix) run before both generation and
  `--check`.
- **RTT 16,344-byte trust boundary, STOP and pending/session state:** Desktop
  and MCP require the complete conservative worst-case RTT control-block span
  to fit in verified safe SRAM: the default 3+3 layout is 216 bytes, but a
  worst-case legal channel header can describe 24 + 510 × 32 = 16,344 bytes,
  so 16,344 bytes is the conservative requirement. An unsafe `_SEGGER_RTT`
  symbol makes the desktop show an explicit safety notice, disable RTT,
  continue connecting without RTT and never scan; ELF hot reload reconnects
  without RTT instead of switching to auto-scan and preserves the STOP/paused
  state. MCP hardware disables RTT for a missing symbol (recording the reason
  while capture/tuning remain available) and fails closed at startup for an
  unsafe symbol. STOP rejects all online writes with a visible receipt and
  does not queue them, discards paused input and pending wrap candidates
  without side effects, and drops per-source text pending bytes and partial
  lines so RUN cannot stitch pre-pause bytes to post-pause data (the CSV
  schema survives Pause). A session reset is still processed while paused: it
  resets SDK/binary timing and stream clock offsets and rebuilds per-source
  text decoders so a new session's CSV schema and first line cannot be
  swallowed by the old session's state. Pending dynamic trigger/FFT/XY
  bindings survive disconnect/session reset as names and restore only when
  the named channel appears in the new pipeline.
- **Protocol ambiguity and bounded-buffer recovery:** Binary frames carry no
  sequence counter, so after a timestamp wrap a raw-forward step in the
  timer-origin region (same batch or with small host elapsed) is bit-for-bit
  indistinguishable from an in-place forward reboot and remains on the
  established epoch; only a raw-backward restart or an explicit `reset_timing`
  returns to epoch 0, while a host-proven modular wrap advances to the next
  epoch. C SDK trace-only packets
  likewise have no sequence field and share that forward-origin ambiguity;
  sample packets carry a sequence, and a frame repeating the current
  frontier's `seq` and raw timestamp (in any raw range) is treated as a
  current-epoch duplicate (a real reboot that produces the same `seq` and raw
  values at that frontier is indistinguishable from that duplicate and stays
  on the established epoch). When a sustained flood exceeds the 64 KiB Binary
  stream buffer, magic-header/fixed-length compaction keeps the unverified head
  candidate (up to one frame) plus a tail window of three frame lengths and
  drops the middle; dropped bytes are counted in
  `bytes_discarded`/`bytes_compacted` and
  each compaction increments `buffer_compactions`, so frames in the compacted
  middle may be lost but are explicitly reported. The three-frame tail window
  keeps a maximum-size frame plus up to about two frame lengths of trailing
  garbage (or two complete tail frames) recoverable; more than roughly two
  frame lengths of trailing garbage after the last complete frame can push it
  out of the window, making it unrecoverable. COBS drops a delimiterless
  overflow fragment as a framing error.
- **Conservative ring segments and final FFT rules:** the ring buffer's
  segmented clock never lets an unconfirmed candidate advance the confirmed
  timeline; backward jumps and untrusted large forward jumps open a pending
  candidate whose ticks are staged/clamped as pending without moving the
  confirmed frontier or bias, commit only after consecutive monotonic ticks
  confirm it, and an interrupted candidate is dropped without touching the
  confirmed frontier or bias (safe rollback). Late or ambiguous old-epoch
  samples are clamped/folded at the frontier; this remains heuristic safety
  handling rather than exact restart detection. FFT sampling quality uses
  pause gaps of at least 1.9× the
  central interval (not 2×), a pure two-level wide-alternation rejection
  requiring less than 20% central mass, less than 10% mass in the empty valley
  around the p10/p90 midpoint and either trimmed ratio >1.515 or
  `p90−p10 >1.25 ms`. The Nyquist correction is a joint constant +
  alternating-Nyquist + single-lower-tone least-squares fit requiring
  `R² ≥ 0.998` and a fitted Nyquist amplitude at least 1% larger than the
  lower-tone amplitude (or an almost-zero alternating residual); it is not
  based on an unwindowed single-bin magnitude comparison. READMEs and earlier
  entries are aligned with these final rules.
- **Mock step target domain and MCP CSV non-finite precision:** a Mock
  capture step validates both `step_baseline` and `step_target_iq` with the
  transport's physical/holdable operating-point check before any target write,
  simulated plant reset or baseline sample: values must be finite, inside the
  simulated plant's ±15 A physical current range, and holdable at the current
  `iq_pid.ki` (`|0.85 × value / ki| ≤ 2` for `ki > 0`; with `ki == 0` only zero
  is holdable; negative or non-finite `ki` is rejected). An unreachable
  baseline or target is rejected with no side effects; the project tuning
  envelope, declared scalar type and the Mock canonical-target rule
  (`g_motor_ctrl.foc[0].target_iq`; no other explicit `step_variable`) still
  apply. MCP capture CSV formats finite numeric cells
  as before, but non-finite primary-series values are filtered out by LTTB so
  their rows are omitted entirely, and non-finite secondary-channel cells (or
  missing timestamps) are written as empty cells — never `nan`/`inf`.
- **Desktop/library CSV header normalization and release docs:** both the
  library exporter and the desktop streaming exporter normalize CSV header
  names identically: CR/LF become spaces, empty or all-whitespace names become
  `channel_<1-based column>`, spreadsheet-formula-leading names get an
  apostrophe, and non-finite signal cells are written empty; streaming export
  and library regression tests cover these rules. Windows exported files
  inherit the destination directory's DACL (no explicit DACL is built; use a
  private directory for sensitive exports), while Unix temporary/final files
  are mode 0600. README.md and README.zh-CN.md are aligned on RTT 16,344
  bytes, STOP/pending/session reset, ring candidate semantics, protocol
  no-sequence ambiguity and the tail window, MCP CSV non-finite handling,
  Mock target domain, FFT 1.9×/valley/Nyquist rules, and Windows DACL
  behavior. CI and release workflows parse cleanly; notices `--check`, package
  resources and the regenerated root `THIRD_PARTY_NOTICES.md` were re-verified
  for this follow-up. Duplicate crate-level copies were later removed.

### Eighth independent release-audit follow-up (2026-12-19)

- **Nyquist override is joint-fit dominance based:** the alternating component
  must beat a jointly fitted lower-frequency sinusoid by at least 1% at
  `R² ≥ 0.998`; lower-dominant non-integer-bin mixtures stay non-Nyquist
  (`N > 32` falls back to the strongest non-Nyquist windowed bin, small `N`
  may return no peak). Pure Nyquist tones, Nyquist-dominant mixtures and
  negative-rho colored-noise regressions remain covered; the single-companion
  model is explicitly limited for stronger or multiple near-Nyquist tones.
- **Session/gap resets discard stale decoder bytes:** `reset_timing()` now
  clears the SDK and Binary internal byte buffers, so a partial frame or a
  budget-exhausted trailing old frame cannot combine with the next session or
  be emitted after `SessionReset` / `SdkChunkGap`; text decoders are cleared
  only by a physical session reset as before.
- **Safe restart confirmation:** current-frontier duplicate or small-backward
  old-stream frames no longer confirm a false reset or inflate `seq_drops`;
  weak/regressed forward-origin restart candidates allow higher pending
  sequence numbers and a 32-frame confirmation budget and may cross the old
  watermark once raw has advanced beyond the old frontier. A weak candidate
  followed by an old stream that makes an equally large raw jump remains
  inherently ambiguous and prefers the new origin; this is documented as a
  heuristic residual rather than an exact guarantee.
- **RTT reconnect notice and initial pause:** an asynchronous RTT re-enable
  reconnect retains the previous unsafe-ELF safety notice until adoption
  succeeds and restores it on error/cancel; initial-paused workers reject
  writes and ingest no samples before resume. Host-proven modular wraps are
  documented as advancing to the next epoch, not returning to epoch 0.
