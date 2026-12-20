use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt as UnixMetadataExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as UnixOpenOptionsExt;
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swdscope_core::{
    ActiveVar, ControlCmd, MemoryRegion, ScalarSpec, ScalarValue, SymbolTable, TraceEvent,
    TriggerCondition, TriggerConfig, TriggerMode, VariableId, WatchVariable, WriteCommand,
    is_safe_sram_region, is_write_permitted,
};
use swdscope_elf::parse_elf_bytes;
use swdscope_protocol::{TargetSdkDecoder, TargetSdkPacket};
use swdscope_timeseries::{
    ChannelBuffer, TriggerEngine, TriggerState, compute_waveform_stats_with_step,
    lttb_downsample_slices,
};
use swdscope_transport::{
    MockFocMotorTarget, PlannedReadChunk, ProbeRsBackend, TargetTransport, build_read_plan,
    extract_samples_from_chunk,
};

const MAX_MCP_CONTENT_LENGTH: usize = 16 * 1024 * 1024; // 16 MiB DoS cap
const MAX_CAPTURE_VARIABLES: usize = 64;
const PRE_STEP_SAMPLES: usize = 5;
/// Maximum total per-variable sample cells across one MCP capture (~64 MiB at 16 B/cell).
const MAX_CAPTURE_CELLS: usize = 4_000_000;
const MAX_SYMBOL_LIMIT: usize = 1000;
const MAX_EXPORT_TRACE_EVENTS: usize = 200_000;
/// Conservative ceiling for a complete serialized tool payload. Listing tools checks this
/// before returning a success response; batch admission reserves it for an ELF reload.
const MAX_LIST_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// JSON-RPC batches are convenience containers, not a way to queue unbounded work.
const MAX_BATCH_ITEMS: usize = 64;
const MAX_BATCH_TOOL_CALLS: usize = 32;
const MAX_BATCH_CAPTURE_CELLS: u64 = 4_000_000;
const MAX_BATCH_EXPORT_MS: u64 = 10_000;
const MAX_BATCH_EXPORT_CALLS: usize = 2;
const MAX_BATCH_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RPC_RESPONSE_BYTES: usize = MAX_BATCH_RESPONSE_BYTES;
/// A batch may replace the loaded mock ELF at most twice and read at most 256 MiB of ELF
/// input in total. Repeated requests are budgeted even when an unchanged file would be cached.
const MAX_BATCH_ELF_LOADS: usize = 2;
const MAX_BATCH_ELF_BYTES: u64 = 256 * 1024 * 1024;
/// Hard per-file read ceiling for Mock ELF loading.
const MAX_ELF_BYTES: u64 = 256 * 1024 * 1024;
/// Upper bound on the serialized bytes of one finite `f64` value (or `null` for a
/// non-finite value) in `serde_json` output. `serde_json` uses ryu's shortest
/// round-trip representation: at most a sign, one integer digit, a decimal point,
/// 16 fractional digits, `e`, an exponent sign and a three-digit exponent = 24 bytes.
const JSON_NUMBER_BOUND: usize = 32;
/// Upper bound on one formatted CSV numeric cell. `format_csv_number` uses fixed
/// `Display` only for magnitudes in `[1e-6, 1e15)` (at most a sign, 15 integer
/// digits, a decimal point and 17 significant fractional digits) and shortest
/// scientific notation outside that range (at most 24 bytes); 32 leaves margin.
const CSV_NUMBER_BOUND: usize = 32;
/// Upper bound on one serialized `WaveformStats` object in the `stats` map. The
/// struct currently has 17 fields (including `fft_sampling_non_uniform` and
/// `fft_sampling_spacing_ratio`); the longest key (`"fft_sampling_spacing_ratio"`)
/// is 28 JSON bytes including quotes, and every value (number/bool/null) fits in
/// `JSON_NUMBER_BOUND`. 17 * (28 + 1 + 32 + 1) + 512 = 1566 bytes, where the 512
/// bytes cover punctuation plus boolean/`null` and future field margin.
const STATS_OBJECT_JSON_BOUND: usize = 17 * (28 + 1 + JSON_NUMBER_BOUND + 1) + 512;
/// Fixed portion of a `capture_waveform_stats` payload: scalar JSON fields,
/// punctuation and the empty `stats` object/`csv` string. Variable paths, CSV rows,
/// per-variable stats objects and an optional `step_variable` path are added on top.
const CAPTURE_FIXED_PAYLOAD_BOUND: usize = 4096;
/// Successful captures echo the resolved `step_variable` canonical path. The resolver
/// refuses longer canonical paths before any write, so this fixed ceiling bounds the echo
/// even when a short request path resolves through an alias to a longer canonical path.
const MAX_STEP_VARIABLE_CANONICAL_PATH_BYTES: usize = 32 * 1024;
/// Worst-case JSON string encoding of a canonical path of at most
/// `MAX_STEP_VARIABLE_CANONICAL_PATH_BYTES`: serde_json can expand one control byte to
/// six bytes (`\u00XX`) and adds two quotes.
const MAX_STEP_VARIABLE_ECHO_JSON_BOUND: usize = MAX_STEP_VARIABLE_CANONICAL_PATH_BYTES * 6 + 2;
/// Minimum verified safe-SRAM span required for the `_SEGGER_RTT` control block.
///
/// probe-rs 0.32 reads a 24-byte header (`SEGGER RTT\0...` magic plus two u32
/// channel counts) and then as many upstream/downstream channel descriptors as
/// the header declares. Each count is a single byte, so a legal header can
/// declare up to 255 + 255 = 510 channels; a 64-bit descriptor
/// (`RttChannelBufferInner<u64>`) is 32 bytes (a 32-bit descriptor is smaller).
/// The worst-case block is therefore 24 + 510 * 32 = 16344 bytes, independent
/// of the default 3+3 layout. Requiring that fixed worst-case span rejects
/// some small-SRAM firmware that would fit a smaller runtime header; that is
/// the conservative tradeoff for never letting a declared table straddle
/// verified SRAM.
const MIN_RTT_CB_BYTES: usize = 16_344;
const MAX_RPC_ID_BYTES: usize = 256;
const MAX_ERROR_ECHO_BYTES: usize = 128;
const MAX_ERROR_MESSAGE_BYTES: usize = 4096;
/// Upper bound for a compact JSON-RPC error response. A truncated 4096-byte message can
/// expand to six JSON bytes per byte when it contains control characters.
const ERROR_RESPONSE_BUDGET_BYTES: usize = MAX_ERROR_MESSAGE_BYTES * 6 + 2048;
const TOOLS_LIST_RESPONSE_BUDGET_BYTES: usize = 64 * 1024;
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

/// Configuration for launching `swdscope --mcp`.
#[derive(Debug, Clone, Default)]
pub struct McpServerConfig {
    pub elf_path: Option<PathBuf>,
    pub chip: Option<String>,
    pub probe_selector: Option<String>,
    pub swd_speed_khz: u32,
    /// Trusted device memory map from a project file (required for non-Cortex-M SRAM/Flash).
    pub memory_regions: Vec<MemoryRegion>,
    /// Optional tuning envelopes from the project's watched channels, keyed by canonical path.
    pub tune_ranges: HashMap<String, (f64, f64)>,
    /// Set when the project explicitly disables probe-rs RTT (`probe_rs.enable_rtt: false`).
    pub disable_rtt: bool,
}

/// Partial trigger schema accepted by `capture_waveform_stats` (all fields optional with sensible defaults).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct McpTriggerParams {
    #[serde(default)]
    mode: TriggerMode,
    #[serde(default)]
    condition: TriggerCondition,
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default = "default_level")]
    level: f64,
    #[serde(default = "default_hyst")]
    hysteresis: f64,
    #[serde(default = "default_pre")]
    pre_trigger_ratio: f64,
    #[serde(default = "default_win_s")]
    window_seconds: f64,
    #[serde(default = "default_window_band")]
    window_band: f64,
    #[serde(
        default = "default_auto_timeout_ms",
        deserialize_with = "deserialize_lenient_u64"
    )]
    auto_timeout_ms: u64,
}

fn default_level() -> f64 {
    4.5
}
fn default_hyst() -> f64 {
    0.05
}
fn default_pre() -> f64 {
    0.20
}
fn default_win_s() -> f64 {
    0.20
}
fn default_window_band() -> f64 {
    0.5
}
fn default_auto_timeout_ms() -> u64 {
    150
}

fn json_integer_u64(value: &Value, name: &str) -> Result<u64> {
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    if let Some(n) = value.as_f64()
        && n.is_finite()
        && n >= 0.0
        && n.fract() == 0.0
        && n <= 9_007_199_254_740_992.0
    {
        return Ok(n as u64);
    }
    bail!("'{name}' must be a non-negative integer (a whole JSON number such as 100 or 100.0)")
}

fn deserialize_lenient_u64<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    json_integer_u64(&value, "auto_timeout_ms").map_err(serde::de::Error::custom)
}

impl McpTriggerParams {
    fn validate(&self) -> Result<()> {
        if !self.level.is_finite()
            || !self.hysteresis.is_finite()
            || self.hysteresis < 0.0
            || self.hysteresis > 1_000_000.0
        {
            bail!("trigger level/hysteresis must be finite (hysteresis within 0..=1e6)");
        }
        if !self.window_band.is_finite() || self.window_band < 0.0 || self.window_band > 1e6 {
            bail!("trigger window_band must be finite and within 0..=1e6");
        }
        if !self.pre_trigger_ratio.is_finite() || !(0.05..=0.90).contains(&self.pre_trigger_ratio) {
            bail!("trigger pre_trigger_ratio must be within 0.05..=0.90");
        }
        if !self.window_seconds.is_finite() || !(0.005..=5.0).contains(&self.window_seconds) {
            bail!("trigger window_seconds must be within 0.005..=5.0");
        }
        if !(1..=60_000).contains(&self.auto_timeout_ms) {
            bail!("trigger auto_timeout_ms must be within 1..=60000");
        }
        Ok(())
    }

    fn to_trigger_config(&self, source_path: Option<String>) -> TriggerConfig {
        TriggerConfig {
            enabled: true,
            mode: self.mode,
            condition: self.condition,
            source_path,
            level: self.level,
            window_band: self.window_band,
            hysteresis: self.hysteresis,
            pre_trigger_ratio: self.pre_trigger_ratio,
            window_seconds: self.window_seconds,
            auto_timeout_ms: self.auto_timeout_ms,
        }
    }
}

/// Standard JSON-RPC 2.0 MCP Server exposing SwdScope symbol inspection,
/// waveform/step-response capture, live RAM parameter tuning, and Perfetto trace export.
pub struct McpServer {
    symbol_table: Arc<SymbolTable>,
    transport: Box<dyn TargetTransport>,
    is_mock: bool,
    /// Trusted project regions supplied via `--config`; re-applied after any ELF reload
    /// so deny-list/allowed-region contracts survive `list_firmware_symbols`.
    config_memory_regions: Vec<MemoryRegion>,
    /// Source of the currently loaded symbol table; `None` means the built-in Mock FOC ELF.
    loaded_elf_label: Option<String>,
    /// Content identity of the loaded Mock ELF, so an in-place rebuild at the same path is
    /// detected even when size and mtime happen to be unchanged.
    loaded_elf_fingerprint: Option<ElfFingerprint>,
    tune_ranges: HashMap<String, (f64, f64)>,
    /// Monotonic logical clock shared by all MCP auxiliary/RTT captures in this process.
    aux_clock_s: f64,
    /// Persistent SDK/RTT byte-stream state across exports so a frame split at the end of one
    /// export is completed by the next one instead of being lost with a fresh decoder.
    sdk_decoder: TargetSdkDecoder,
    last_sdk_feed_s: Option<f64>,
    /// Set when hardware mode cannot safely enable RTT (disabled by config or missing
    /// `_SEGGER_RTT`). Trace export fails explicitly instead of scanning unverified RAM.
    rtt_disabled_reason: Option<String>,
    /// Remaining ELF load/byte budgets while executing a JSON-RPC batch. `None` outside
    /// batch execution. Bytes are charged from the actual number of bytes read, so a file
    /// that grows after metadata-based preflight cannot bypass the aggregate budget.
    batch_elf_loads_remaining: Option<usize>,
    batch_elf_bytes_remaining: Option<u64>,
    /// Shared with the stdin reader thread: cooperative cancellation of the
    /// currently executing JSON-RPC request(s), including long captures/batches.
    cancellation: Arc<Mutex<RequestCancellation>>,
    #[cfg(test)]
    elf_parse_count: u64,
}

#[derive(Default)]
struct RequestCancellation {
    active: HashSet<String>,
    /// Request ids already parsed by the reader thread but not yet begun by
    /// the owner. Lets an early cancel target a real queued request without
    /// retaining tombstones for arbitrary or already-finished ids.
    pending: HashSet<String>,
    cancelled: HashSet<String>,
}

impl RequestCancellation {
    fn clear_finished(&mut self, ids: &[String]) {
        for id in ids {
            self.active.remove(id);
            self.pending.remove(id);
            self.cancelled.remove(id);
        }
    }
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    serde_json::to_value(JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: truncate_utf8_bytes(&message, MAX_ERROR_MESSAGE_BYTES),
        }),
    })
    .unwrap()
}

/// Returns a UTF-8-safe prefix of at most `max_bytes` bytes, marking truncation with `...`.
fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= 3 {
        return ".".repeat(max_bytes);
    }
    let mut end = max_bytes - 3;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&text[..end]);
    out.push_str("...");
    out
}

fn short_error_echo(text: &str) -> String {
    truncate_utf8_bytes(text, MAX_ERROR_ECHO_BYTES)
}

fn encoded_json_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Length of a string as a JSON string literal (including surrounding quotes and escapes).
fn json_encoded_string_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |encoded| encoded.len())
}

/// Upper bound for a successful tools/call response carrying `payload`.
///
/// The success envelope carries the payload twice: once as `structuredContent` and once as
/// compact JSON embedded in `content[0].text`. Compact JSON contains only ASCII structural
/// characters, so the outer string escaping of that copy is at most twice its size.
fn tool_success_response_budget(payload_json_upper_bound: usize) -> usize {
    payload_json_upper_bound
        .saturating_mul(3)
        .saturating_add(2048)
}

fn rpc_id_is_allowed(id: &Value) -> bool {
    id.is_string() && id.as_str().is_some_and(|s| s.len() <= MAX_RPC_ID_BYTES)
        || id.is_number()
        || id.is_null()
}

/// The id that a JSON-RPC response for this item will carry, or `None` for notifications.
fn rpc_reply_id(item: &Value) -> Option<Value> {
    let Some(obj) = item.as_object() else {
        return Some(Value::Null);
    };
    let id = obj.get("id")?;
    Some(if rpc_id_is_allowed(id) {
        id.clone()
    } else {
        Value::Null
    })
}

/// A spec-shaped batch error: one bounded JSON-RPC error per original request id, omitting
/// notifications. Used when a whole batch is refused before executing any item.
fn batch_errors_for_ids(ids: &[Option<Value>], code: i64, message: &str) -> Value {
    let mut replies = Vec::new();
    for id in ids.iter().flatten() {
        replies.push(rpc_error(id.clone(), code, message.to_string()));
    }
    if replies.is_empty() {
        rpc_error(Value::Null, code, message.to_string())
    } else {
        Value::Array(replies)
    }
}

/// Conservative upper bound on capture loop iterations × variables for batch admission.
/// Invalid arguments contribute zero here and are rejected with a normal tool error later.
fn estimate_capture_cells(args: &Value) -> u64 {
    let Some(obj) = args.as_object() else {
        return 0;
    };
    let n_vars = obj
        .get("variables")
        .and_then(Value::as_array)
        .map_or(1, |v| v.len() as u64);
    let duration_ms = obj
        .get("duration_ms")
        .and_then(|v| json_integer_u64(v, "duration_ms").ok())
        .filter(|v| (10..=10_000).contains(v))
        .unwrap_or(350);
    let poll_rate = obj
        .get("poll_rate_hz")
        .and_then(|v| json_integer_u64(v, "poll_rate_hz").ok())
        .filter(|v| (50..=20_000).contains(v))
        .unwrap_or(1000);
    let requested_steps = ((duration_ms as f64 / 1000.0) * poll_rate as f64)
        .round()
        .max(1.0) as u64;
    let mut steps = requested_steps;
    if obj.contains_key("step_target_iq") {
        steps = steps.saturating_add(PRE_STEP_SAMPLES as u64);
    }
    if let Some(trigger) = obj.get("trigger").and_then(Value::as_object) {
        let window = trigger
            .get("window_seconds")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.005..=5.0).contains(v))
            .unwrap_or(0.2);
        let ratio = trigger
            .get("pre_trigger_ratio")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && (0.05..=0.90).contains(v))
            .unwrap_or(0.20);
        // Match the actual max_steps formula exactly. The pre- and post-trigger ceilings must
        // be rounded separately: ceil(a) + ceil(b) can be one greater than ceil(a + b).
        let prefill = ((window * ratio * poll_rate as f64).ceil() as u64).max(1) + 2;
        let post = (window * (1.0 - ratio) * poll_rate as f64).ceil() as u64 + 2;
        steps = steps
            .saturating_add(prefill)
            .saturating_add(post)
            .saturating_add(4);
    }
    steps.saturating_mul(n_vars)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ElfFingerprint {
    canonical_path: PathBuf,
    length: u64,
    fnv1a_64: u64,
}

/// Reads a Mock ELF once and keeps a content fingerprint for identity checks. Parsing is a
/// separate step so an unchanged file can skip the expensive parser entirely.
fn load_elf_bytes_and_fingerprint(path: &Path) -> Result<(Vec<u8>, ElfFingerprint)> {
    load_elf_bytes_and_fingerprint_limited(path, MAX_ELF_BYTES).0
}

// Test-only seam that runs after the opened handle's metadata check and before
// the read, letting a regression test grow the file mid-load deterministically.
#[cfg(test)]
type ElfAfterMetadataHook = Box<dyn FnOnce(&Path)>;
#[cfg(test)]
std::thread_local! {
    static ELF_AFTER_METADATA_HOOK: std::cell::RefCell<Option<ElfAfterMetadataHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Reads at most `max_bytes` from a regular ELF file. FIFOs, devices, sockets and
/// directories are rejected from metadata before any blocking read is attempted, and
/// the opened handle's own metadata is re-checked to narrow path-swap races.
///
/// Returns the load result together with the number of bytes actually read from the
/// file, including when the load fails (for example a file that grew past
/// `max_bytes` while being read). Callers enforcing a cumulative byte budget must
/// charge that count even on the error path.
fn load_elf_bytes_and_fingerprint_limited(
    path: &Path,
    max_bytes: u64,
) -> (Result<(Vec<u8>, ElfFingerprint)>, u64) {
    let mut bytes_read = 0u64;
    let result = (|| -> Result<(Vec<u8>, ElfFingerprint)> {
        let canonical_path = path
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("cannot resolve ELF path '{}': {e}", path.display()))?;
        let path_meta = std::fs::symlink_metadata(&canonical_path)
            .map_err(|e| anyhow::anyhow!("cannot inspect ELF path '{}': {e}", path.display()))?;
        if !path_meta.is_file() {
            bail!(
                "ELF path '{}' is not a regular file (refusing FIFO/device/socket/directory)",
                path.display()
            );
        }
        if path_meta.len() > max_bytes {
            bail!("ELF file exceeds the {max_bytes} byte safety limit");
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        let file = options.open(&canonical_path)?;
        let file_meta = file.metadata()?;
        if !file_meta.is_file() {
            bail!(
                "ELF path '{}' changed to a non-regular file while opening",
                path.display()
            );
        }
        if file_meta.len() > max_bytes {
            bail!("ELF file exceeds the {max_bytes} byte safety limit");
        }
        #[cfg(test)]
        ELF_AFTER_METADATA_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook(&canonical_path);
            }
        });
        let mut bytes = Vec::new();
        let read_result = file.take(max_bytes + 1).read_to_end(&mut bytes);
        bytes_read = bytes.len() as u64;
        read_result?;
        if bytes_read > max_bytes {
            bail!("ELF file exceeds the {max_bytes} byte safety limit");
        }
        let mut fnv1a_64: u64 = 0xcbf29ce484222325;
        for byte in &bytes {
            fnv1a_64 ^= u64::from(*byte);
            fnv1a_64 = fnv1a_64.wrapping_mul(0x100000001b3);
        }
        let fingerprint = ElfFingerprint {
            canonical_path,
            length: bytes.len() as u64,
            fnv1a_64,
        };
        Ok((bytes, fingerprint))
    })();
    (result, bytes_read)
}

/// Reads and parses a Mock ELF from the exact same in-memory bytes used for its fingerprint.
fn load_fingerprinted_elf(path: &Path) -> Result<(SymbolTable, ElfFingerprint)> {
    let (bytes, fingerprint) = load_elf_bytes_and_fingerprint(path)?;
    let table = parse_elf_bytes(&bytes)?;
    Ok((table, fingerprint))
}

/// Decides the only RTT settings safe to hand to the hardware backend. Hardware MCP never
/// enables RTT without a verified ELF-provided address: a missing `_SEGGER_RTT` disables
/// RTT for this session (capture/tuning stay available, trace export fails explicitly).
fn resolve_rtt_startup(
    symbol_table: &SymbolTable,
    requested_enabled: bool,
) -> Result<(bool, Option<u64>, Option<String>)> {
    if !requested_enabled {
        return Ok((
            false,
            None,
            Some("RTT is disabled by configuration (probe_rs.enable_rtt=false)".into()),
        ));
    }
    match symbol_table.symbol_address("_SEGGER_RTT") {
        Some(addr)
            if is_safe_sram_region(addr, MIN_RTT_CB_BYTES, &symbol_table.memory_regions) =>
        {
            Ok((true, Some(addr), None))
        }
        Some(addr) => bail!(
            "ELF declares _SEGGER_RTT at 0x{addr:08X}, but the complete {MIN_RTT_CB_BYTES}-byte RTT control block is not inside verified safe SRAM; refusing an unsafe automatic RTT scan. Fix the ELF/RTT placement or disable RTT explicitly."
        ),
        None => Ok((
            false,
            None,
            Some(
                "RTT was not enabled because the loaded ELF does not declare a verified `_SEGGER_RTT` symbol; MCP refuses to scan unverified RAM automatically. Rebuild with RTT enabled or expose a safe-SRAM `_SEGGER_RTT` symbol."
                    .into(),
            ),
        )),
    }
}

/// Conservative JSON size bound for a successful `capture_waveform_stats` payload.
/// It depends only on the validated request shape: variable count/name bytes, downsample
/// ceiling, how many samples the capture loop can actually produce, and stats per variable.
fn estimate_capture_payload_json_bound(args: &Value) -> Option<usize> {
    let obj = args.as_object()?;
    let raw_paths = obj.get("variables")?.as_array()?;
    if raw_paths.is_empty() || raw_paths.len() > MAX_CAPTURE_VARIABLES {
        return None;
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(raw_paths.len());
    let mut paths: Vec<&str> = Vec::with_capacity(raw_paths.len());
    let mut header = String::from("time_s");
    for value in raw_paths {
        let path = value.as_str()?;
        if path.len() > 1024 || !seen.insert(path) {
            return None;
        }
        header.push(',');
        header.push_str(&csv_escape(path));
        paths.push(path);
    }
    let downsample_pts = match obj.get("downsample_points") {
        None => 64usize,
        Some(v) => {
            let n = json_integer_u64(v, "downsample_points").ok()?;
            if !(8..=2048).contains(&n) {
                return None;
            }
            n as usize
        }
    };
    let duration_ms = match obj.get("duration_ms") {
        None => 350u64,
        Some(v) => {
            let n = json_integer_u64(v, "duration_ms").ok()?;
            if !(10..=10_000).contains(&n) {
                return None;
            }
            n
        }
    };
    let poll_rate = match obj.get("poll_rate_hz") {
        None => 1000u64,
        Some(v) => {
            let n = json_integer_u64(v, "poll_rate_hz").ok()?;
            if !(50..=20_000).contains(&n) {
                return None;
            }
            n
        }
    };
    let requested_steps = ((duration_ms as f64 / 1000.0) * poll_rate as f64)
        .round()
        .max(1.0) as u64;
    let mut max_samples = requested_steps.saturating_add(4);
    if obj.contains_key("step_target_iq") {
        max_samples = max_samples.saturating_add(PRE_STEP_SAMPLES as u64);
    }
    if let Some(trigger) = obj.get("trigger") {
        let trigger = trigger.as_object()?;
        let window = match trigger.get("window_seconds") {
            None => 0.2,
            Some(v) => v
                .as_f64()
                .filter(|v| v.is_finite() && (0.005..=5.0).contains(v))?,
        };
        let ratio = match trigger.get("pre_trigger_ratio") {
            None => 0.20,
            Some(v) => v
                .as_f64()
                .filter(|v| v.is_finite() && (0.05..=0.90).contains(v))?,
        };
        let prefill = ((window * ratio * poll_rate as f64).ceil() as u64).max(1) + 2;
        let post = (window * (1.0 - ratio) * poll_rate as f64).ceil() as u64 + 2;
        max_samples = max_samples
            .saturating_add(prefill)
            .saturating_add(post)
            .saturating_add(4);
    }
    let rows_upper = downsample_pts.min(max_samples.max(1) as usize);
    let mut payload = CAPTURE_FIXED_PAYLOAD_BOUND;
    payload = payload.saturating_add(json_encoded_string_len(&header));
    if let Some(step_variable) = obj.get("step_variable") {
        let step_variable = step_variable.as_str()?;
        // The response echoes the resolved canonical step_variable path, which
        // `prepare_hardware_step` bounds to `MAX_STEP_VARIABLE_CANONICAL_PATH_BYTES`
        // before any write. Worst-case JSON escaping of that bound covers the echo;
        // also budget the request string itself so an oversized (and thus rejected)
        // request can never make the direct estimator smaller than its argument.
        payload = payload.saturating_add(
            MAX_STEP_VARIABLE_ECHO_JSON_BOUND
                .max(json_encoded_string_len(step_variable).saturating_mul(2)),
        );
    }
    // Every formatted CSV numeric cell fits in `CSV_NUMBER_BOUND` bytes; each cell is
    // preceded by ',' and each row ends in a newline, which JSON encodes with a two-byte
    // escape. The row contains only ASCII digits/signs/dots/e/exponents and commas, so
    // JSON encoding cannot expand individual cells.
    let row_bound = CSV_NUMBER_BOUND
        .saturating_add(
            paths
                .len()
                .saturating_mul(CSV_NUMBER_BOUND.saturating_add(1)),
        )
        .saturating_add(2);
    payload = payload.saturating_add(rows_upper.saturating_mul(row_bound));
    for path in paths {
        // Stats map key plus the complete serialized WaveformStats object bound. Numeric
        // fields are serde_json/ryu-encoded and bounded by JSON_NUMBER_BOUND each.
        payload = payload
            .saturating_add(json_encoded_string_len(path))
            .saturating_add(STATS_OBJECT_JSON_BOUND);
    }
    // Fixed header/CSV-structure overhead from paths.len() is already covered by the
    // 4096-byte fixed bound above; per-path header/stat key bytes are counted explicitly.
    Some(payload)
}

fn estimate_write_payload_json_bound(args: &Value) -> Option<usize> {
    let path = args.as_object()?.get("canonical_path")?.as_str()?;
    Some(1024usize.saturating_add(json_encoded_string_len(path).saturating_mul(2)))
}

fn estimate_export_payload_json_bound(args: &Value) -> Option<usize> {
    let raw = args.as_object()?.get("output_path")?.as_str()?;
    let cwd_len = std::env::current_dir()
        .ok()
        .map_or(4096, |path| path.as_os_str().len());
    Some(
        2048usize.saturating_add(
            json_encoded_string_len(raw)
                .saturating_add(cwd_len)
                .saturating_add(64)
                .saturating_mul(4),
        ),
    )
}

fn validate_enum_value(var: &WatchVariable, typed: ScalarValue, label: &str) -> Result<()> {
    let Some(variants) = var.enum_variants.as_deref() else {
        return Ok(());
    };
    let integer = match typed {
        ScalarValue::Bool(b) => Some(i64::from(b)),
        ScalarValue::Signed(v) => Some(v),
        ScalarValue::Unsigned(v) => i64::try_from(v).ok(),
        ScalarValue::Float(_) => None,
    };
    if integer.is_some_and(|v| variants.iter().any(|(declared, _)| *declared == v)) {
        return Ok(());
    }
    let allowed = variants
        .iter()
        .map(|(value, name)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "{label} for '{}' is not a declared enum variant; allowed values: [{allowed}]",
        var.canonical_path
    )
}

/// A transport write can fail after the request has already reached the wire (for example
/// when the probe loses its ACK while reading it back). Never report such an error as if the
/// target had definitely remained unchanged.
fn write_outcome_uncertain_error(
    var: &WatchVariable,
    context: &str,
    error: impl std::fmt::Display,
) -> anyhow::Error {
    let transfer_note = if var.value_type.is_bitfield() {
        "bitfield read-modify-write; bits may be partially modified"
    } else if var.value_type.byte_size() > 1 {
        "multi-byte write; bytes may be partially written"
    } else {
        "single-byte write"
    };
    anyhow::anyhow!(
        "{context} to '{}' failed: the write request may have been sent completely or partially ({transfer_note}); the target value is uncertain, so read it back to confirm: {error}",
        var.canonical_path
    )
}

fn write_variable_checked(
    transport: &mut dyn TargetTransport,
    var: &WatchVariable,
    value: ScalarValue,
    allowed_range: Option<(f64, f64)>,
    regions: &[MemoryRegion],
    context: &str,
) -> Result<()> {
    transport
        .write_variable(
            &WriteCommand {
                var_id: VariableId(u32::MAX),
                var: var.clone(),
                value,
                allowed_range,
            },
            regions,
        )
        .map_err(|error| match error {
            swdscope_core::SwdScopeError::ReadOnlyVariable(_)
            | swdscope_core::SwdScopeError::InvalidValue(_) => anyhow::anyhow!(
                "{context} to '{}' was rejected before modifying the target: {error}",
                var.canonical_path
            ),
            error => write_outcome_uncertain_error(var, context, error),
        })
}

impl McpServer {
    pub fn new(cfg: McpServerConfig) -> Result<Self> {
        if cfg.chip.is_some() && cfg.elf_path.is_none() {
            bail!(
                "hardware MCP mode (--chip) requires --elf <matching firmware.elf>; refusing to use the built-in mock symbol table against a physical target"
            );
        }
        if cfg.probe_selector.is_some() && cfg.chip.is_none() {
            bail!(
                "--probe selects a physical SWD probe and requires --chip <target> (use --chip with --elf for hardware MCP mode)"
            );
        }
        for (path, &(lo, hi)) in &cfg.tune_ranges {
            if !lo.is_finite() || !hi.is_finite() || lo >= hi {
                bail!(
                    "invalid project tuning range for '{path}': expected finite min < max, got {lo}..={hi}"
                );
            }
        }
        let loaded_elf_label = cfg.elf_path.as_deref().map(elf_label);
        let speed = if cfg.swd_speed_khz == 0 {
            4000
        } else {
            cfg.swd_speed_khz
        };
        let enable_rtt_requested = !cfg.disable_rtt;
        let (mut symbol_table, loaded_elf_fingerprint) = if let Some(path) = cfg.elf_path.as_deref()
        {
            let (table, fingerprint) = load_fingerprinted_elf(path)?;
            (Arc::new(table), Some(fingerprint))
        } else {
            (Arc::new(MockFocMotorTarget::build_symbol_table()), None)
        };
        if !cfg.memory_regions.is_empty() {
            // An explicit project memory map is authoritative: it replaces the
            // automated ELF inference/default Cortex-M window instead of extending it.
            Arc::make_mut(&mut symbol_table).memory_regions = cfg.memory_regions.clone();
        }
        // Canonicalize tuning-range keys using the actual symbol table. Otherwise
        // raw aliases such as foc[00] can carry a conflicting envelope that never
        // applies to the canonical variable identity.
        let mut normalized_tune_ranges: HashMap<String, (f64, f64)> = HashMap::new();
        for (path, &range) in &cfg.tune_ranges {
            let Some(canonical) = symbol_table.resolve_path(path).map(|v| v.canonical_path) else {
                bail!(
                    "project tuning range references unknown variable '{path}'; refusing to keep an unenforceable fail-open envelope"
                );
            };
            if let Some(previous) = normalized_tune_ranges.insert(canonical.clone(), range)
                && previous != range
            {
                bail!(
                    "project defines conflicting tuning ranges for '{}': {previous:?} vs {range:?}",
                    canonical
                );
            }
        }

        let mut rtt_disabled_reason = None;
        let (transport, is_mock): (Box<dyn TargetTransport>, bool) =
            if let Some(chip) = cfg.chip.as_deref() {
                // Fail fast when `--chip` is explicitly requested — NEVER silently substitute Mock hardware!
                // RTT is enabled only for a verified safe-SRAM `_SEGGER_RTT` symbol. A missing symbol
                // disables RTT instead of asking probe-rs to full-scan unverified RAM.
                let (rtt_enabled, rtt_addr, disabled_reason) =
                    resolve_rtt_startup(&symbol_table, enable_rtt_requested)?;
                rtt_disabled_reason = disabled_reason;
                let hw = ProbeRsBackend::connect_with_rtt_addr(
                    cfg.probe_selector.as_deref(),
                    chip,
                    speed,
                    rtt_enabled,
                    rtt_addr,
                )?;
                (Box::new(hw), false)
            } else {
                let mut mock = MockFocMotorTarget::from_symbol_table(&symbol_table);
                mock.set_auto_step_cycle(false);
                mock.set_glitch_enabled(false);
                (Box::new(mock), true)
            };

        Ok(Self {
            symbol_table,
            transport,
            is_mock,
            config_memory_regions: cfg.memory_regions,
            loaded_elf_label,
            loaded_elf_fingerprint,
            tune_ranges: normalized_tune_ranges,
            aux_clock_s: 0.0,
            sdk_decoder: TargetSdkDecoder::new(),
            last_sdk_feed_s: None,
            rtt_disabled_reason,
            batch_elf_loads_remaining: None,
            batch_elf_bytes_remaining: None,
            cancellation: Arc::new(Mutex::new(RequestCancellation::default())),
            #[cfg(test)]
            elf_parse_count: 0,
        })
    }

    fn begin_request_ids(&self, ids: &[String]) {
        let mut state = self
            .cancellation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in ids {
            state.pending.remove(id);
            state.active.insert(id.clone());
        }
    }

    fn finish_request_ids(&self, ids: &[String]) {
        let mut state = self
            .cancellation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.clear_finished(ids);
    }

    fn cancel_requested(&self) -> bool {
        let state = self
            .cancellation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active.iter().any(|id| state.cancelled.contains(id))
    }

    /// Hardware reads are side-effect free, so a lost USB/target session gets
    /// one automatic reconnect and retry. Writes deliberately do NOT use this
    /// path: retrying a write whose outcome is uncertain could duplicate a
    /// read-modify-write or pulse. Mock never reconnects.
    fn read_memory_chunk_reconnecting(
        transport: &mut dyn TargetTransport,
        is_mock: bool,
        chunk: &PlannedReadChunk,
        buf: &mut [u8],
    ) -> Result<()> {
        match transport.read_memory_chunk(chunk, buf) {
            Ok(()) => Ok(()),
            Err(first) if !is_mock => match transport.reconnect() {
                Ok(()) => transport.read_memory_chunk(chunk, buf).map_err(|second| {
                    anyhow::anyhow!(
                        "read failed before reconnect: {first}; retry after automatic reconnect also failed: {second}"
                    )
                }),
                Err(reconnect_error) => anyhow::bail!(
                    "read failed: {first}; automatic hardware reconnect failed: {reconnect_error}"
                ),
            },
            Err(error) => anyhow::bail!("{error}"),
        }
    }

    /// Loads a Mock ELF through the currently active batch budget, charging the actual bytes
    /// read (not metadata length) and the load count. Outside batch execution only the
    /// per-file ceiling and regular-file checks apply.
    fn load_mock_elf_for_request(&mut self, path: &Path) -> Result<(Vec<u8>, ElfFingerprint)> {
        if let Some(loads_remaining) = self.batch_elf_loads_remaining.as_mut() {
            if *loads_remaining == 0 {
                bail!(
                    "batch ELF reload budget exceeded during execution (maximum {MAX_BATCH_ELF_LOADS} loads); split the requests"
                );
            }
            *loads_remaining -= 1;
        }
        let max_bytes = self
            .batch_elf_bytes_remaining
            .map_or(MAX_ELF_BYTES, |remaining| remaining.min(MAX_ELF_BYTES));
        let (result, bytes_read) = load_elf_bytes_and_fingerprint_limited(path, max_bytes);
        // Charge actual bytes read even when the load fails after reading past the
        // remaining budget (for example a file that grew after the metadata preflight).
        let remaining_after = if let Some(remaining) = self.batch_elf_bytes_remaining.as_mut() {
            *remaining = remaining.saturating_sub(bytes_read);
            Some(*remaining)
        } else {
            None
        };
        let (bytes, fingerprint) = result.map_err(|error| {
            if let Some(remaining) = remaining_after
                && max_bytes < MAX_ELF_BYTES
            {
                anyhow::anyhow!(
                    "ELF load failed within the remaining batch byte budget ({max_bytes} bytes allowed, {bytes_read} bytes actually read, {remaining} remaining); the file may have grown after preflight or be invalid: {error}"
                )
            } else {
                error
            }
        })?;
        Ok((bytes, fingerprint))
    }

    /// Enforces an optional project tuning envelope for trusted programmatic writes.
    fn enforce_tune_range(&self, path: &str, engineering_value: f64) -> Result<()> {
        if let Some(&(lo, hi)) = self.tune_ranges.get(path)
            && (!engineering_value.is_finite() || engineering_value < lo || engineering_value > hi)
        {
            bail!(
                "value {engineering_value} for '{path}' is outside the project tuning range {lo}..={hi}"
            );
        }
        Ok(())
    }

    /// Conservative payload-size bound for `list_firmware_symbols`. A request naming a new
    /// non-mock ELF reserves the tool's hard payload ceiling because its names are unknown
    /// until parsing. Queries of the live/built-in table use the actual matching entries.
    /// When `symbol_table_may_have_changed` is set (an earlier batch item may have reloaded
    /// a custom ELF or switched back to the built-in Mock), a query without an explicit
    /// `elf_path` cannot know the current table's symbol names, so it reserves the ceiling.
    fn estimate_list_payload_json_bound(
        &self,
        args: &Value,
        symbol_table_may_have_changed: bool,
    ) -> Option<usize> {
        let obj = args.as_object()?;
        for key in ["elf_path", "filter"] {
            if let Some(value) = obj.get(key)
                && !value.is_string()
            {
                return None;
            }
        }
        let elf_path = obj.get("elf_path").and_then(Value::as_str);
        if !self.is_mock && elf_path.is_some() {
            // Hardware mode rejects elf_path before any reload or response.
            return None;
        }
        let wants_builtin_mock =
            elf_path.is_some_and(|p| p.is_empty() || p.eq_ignore_ascii_case("mock"));
        if elf_path.is_some() && !wants_builtin_mock {
            // A potentially new ELF may produce any payload up to the hard listing cap.
            return Some(MAX_LIST_PAYLOAD_BYTES);
        }
        if symbol_table_may_have_changed {
            // An earlier item in this batch may have replaced the symbol table (custom
            // reload or a switch back to the built-in Mock); later listings in the batch
            // must reserve the hard listing ceiling during preflight.
            return Some(MAX_LIST_PAYLOAD_BYTES);
        }
        let limit = match obj.get("limit") {
            None => 100usize,
            Some(v) => {
                let n = json_integer_u64(v, "limit").ok()?;
                if !(1..=MAX_SYMBOL_LIMIT as u64).contains(&n) {
                    return None;
                }
                n as usize
            }
        };
        let filter = obj.get("filter").and_then(Value::as_str).unwrap_or("");
        let builtin_table;
        let table = if wants_builtin_mock && self.loaded_elf_label.is_some() {
            builtin_table = MockFocMotorTarget::build_symbol_table();
            &builtin_table
        } else {
            &self.symbol_table
        };
        let matches = table.filter_scalars(filter, limit);
        let mut payload =
            2048usize.saturating_add(json_encoded_string_len(&self.transport.target_name()));
        for var in matches {
            payload = payload
                .saturating_add(512)
                .saturating_add(json_encoded_string_len(&var.canonical_path))
                .saturating_add(json_encoded_string_len(&var.value_type.type_label()));
            if let Some(unit) = var.unit.as_deref() {
                payload = payload.saturating_add(json_encoded_string_len(unit));
            }
            if let Some(variants) = var.enum_variants.as_deref() {
                payload = payload.saturating_add(variants.len().saturating_mul(64));
                for (_, name) in variants {
                    payload = payload.saturating_add(json_encoded_string_len(name));
                }
            }
        }
        Some(payload.min(MAX_LIST_PAYLOAD_BYTES))
    }

    /// Upper bound for the complete JSON-RPC response to one batch item. It must be computed
    /// before any item executes because batches may contain side-effecting writes/exports.
    fn estimate_item_response_bytes(&self, item: &Value) -> usize {
        self.estimate_item_response_bytes_in_state(item, false)
    }

    /// State-aware variant used while preflighting an ordered batch. `symbol_table_may_have_changed`
    /// records whether an earlier item in the same batch may have replaced the current symbol
    /// table; subsequent implicit-table `list_firmware_symbols` queries must then reserve the
    /// maximum listing payload. Capture responses are built from validated request paths
    /// (bounded to 1024 bytes each and already counted above) plus a resolved `step_variable`
    /// path; the latter is budgeted from the request string inside the capture estimator, so
    /// a post-reload table cannot enlarge the response beyond that bound.
    fn estimate_item_response_bytes_in_state(
        &self,
        item: &Value,
        symbol_table_may_have_changed: bool,
    ) -> usize {
        let Some(obj) = item.as_object() else {
            return ERROR_RESPONSE_BUDGET_BYTES;
        };
        if !obj.contains_key("id") {
            // Notifications are never executed and never produce a response.
            return 0;
        }
        let id = obj.get("id").expect("id presence checked");
        let id_len = if rpc_id_is_allowed(id) {
            encoded_json_len(id)
        } else {
            4 // "null"
        };
        let error_budget = id_len.saturating_add(ERROR_RESPONSE_BUDGET_BYTES);
        if !rpc_id_is_allowed(id) {
            return error_budget;
        }
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return error_budget;
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return error_budget;
        };
        let empty_params = serde_json::Map::new();
        let params = match obj.get("params") {
            None => &empty_params,
            Some(Value::Object(map)) => map,
            Some(_) => return error_budget,
        };
        match method {
            "initialize" => id_len.saturating_add(2048),
            "ping" => id_len.saturating_add(256),
            "tools/list" => id_len.saturating_add(TOOLS_LIST_RESPONSE_BUDGET_BYTES),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return error_budget;
                };
                if !matches!(
                    name,
                    "list_firmware_symbols"
                        | "capture_waveform_stats"
                        | "write_variable"
                        | "export_perfetto_trace"
                ) {
                    return error_budget;
                }
                let empty_args = json!({});
                let args = params.get("arguments").unwrap_or(&empty_args);
                let payload_bound = match name {
                    "list_firmware_symbols" => {
                        self.estimate_list_payload_json_bound(args, symbol_table_may_have_changed)
                    }
                    "capture_waveform_stats" => estimate_capture_payload_json_bound(args),
                    "write_variable" => estimate_write_payload_json_bound(args),
                    "export_perfetto_trace" => estimate_export_payload_json_bound(args),
                    _ => None,
                };
                match payload_bound {
                    Some(payload) => tool_success_response_budget(payload)
                        .saturating_add(id_len)
                        .max(error_budget),
                    None => error_budget,
                }
            }
            _ => error_budget,
        }
    }

    /// Processes a single JSON-RPC 2.0 request and returns `Some(response)` (or `None` for notifications).
    pub fn handle_message(&mut self, raw_json: &str) -> Option<Value> {
        // Be liberal in what we accept from clients that prepend a UTF-8 BOM.
        let raw_json = raw_json.strip_prefix('\u{feff}').unwrap_or(raw_json);
        let value: Value = match serde_json::from_str(raw_json) {
            Ok(v) => v,
            Err(e) => {
                return Some(rpc_error(Value::Null, -32700, format!("Parse error: {e}")));
            }
        };
        if let Value::Array(items) = value {
            // JSON-RPC 2.0 batching (required by MCP 2024-11-05 and 2025-03-26).
            if items.is_empty() {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: empty batch".into(),
                ));
            }
            if items.len() > MAX_BATCH_ITEMS {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    format!(
                        "Invalid Request: batch has {} items (maximum {MAX_BATCH_ITEMS})",
                        items.len()
                    ),
                ));
            }
            let reply_ids: Vec<Option<Value>> = items.iter().map(rpc_reply_id).collect();
            // Validate the aggregate work before running any element so an oversized
            // batch cannot perform partial side effects and then be rejected.
            let mut tool_calls = 0usize;
            let mut export_calls = 0usize;
            let mut export_ms = 0u64;
            let mut capture_cells = 0u64;
            let mut elf_loads = 0usize;
            let mut elf_bytes = 0u64;
            let mut symbol_table_may_have_changed = false;
            // Batch array brackets plus one comma per possible reply.
            let mut estimated_response_bytes = 2usize;
            for item in &items {
                let item_estimate =
                    self.estimate_item_response_bytes_in_state(item, symbol_table_may_have_changed);
                if item_estimate > 0 {
                    estimated_response_bytes = estimated_response_bytes
                        .saturating_add(item_estimate)
                        .saturating_add(1);
                }
                let Some(obj) = item.as_object() else {
                    continue;
                };
                if !obj.contains_key("id")
                    || obj.get("method").and_then(Value::as_str) != Some("tools/call")
                {
                    continue;
                }
                let Some(params) = obj.get("params").and_then(Value::as_object) else {
                    continue;
                };
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    continue;
                };
                tool_calls = tool_calls.saturating_add(1);
                let empty_args = json!({});
                let args = params.get("arguments").unwrap_or(&empty_args);
                match name {
                    "capture_waveform_stats" => {
                        capture_cells = capture_cells.saturating_add(estimate_capture_cells(args));
                    }
                    "export_perfetto_trace" => {
                        export_calls += 1;
                        let duration_ms = args
                            .get("duration_ms")
                            .and_then(|v| json_integer_u64(v, "duration_ms").ok())
                            .filter(|ms| (10..=5000).contains(ms))
                            .unwrap_or(200);
                        export_ms = export_ms.saturating_add(duration_ms);
                    }
                    "list_firmware_symbols" => {
                        if let Some(raw) = args.get("elf_path").and_then(Value::as_str)
                            && !raw.is_empty()
                            && !raw.eq_ignore_ascii_case("mock")
                        {
                            // Budget every requested reload even if the same ELF is unchanged
                            // (the execution path separately caches unchanged content). A path
                            // whose metadata cannot be inspected, is not a regular file, or is
                            // over the per-file cap is charged the whole aggregate byte budget:
                            // execution rejects non-regular files, but metadata must never make
                            // an attempted load free.
                            elf_loads += 1;
                            let charged = match std::fs::metadata(Path::new(raw)) {
                                Ok(meta) if meta.is_file() && meta.len() <= MAX_BATCH_ELF_BYTES => {
                                    meta.len()
                                }
                                _ => MAX_BATCH_ELF_BYTES,
                            };
                            elf_bytes = elf_bytes.saturating_add(charged);
                        }
                        // Simulate the ordered batch state: after any possibly-executed
                        // request with an explicit ELF path (custom reload or switch to the
                        // built-in Mock), the live symbol table is unknown to later preflight
                        // estimates, which must reserve the maximum listing payload.
                        if self.is_mock
                            && args.is_object()
                            && args.get("elf_path").is_some_and(Value::is_string)
                            && obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                            && obj.get("id").is_some_and(rpc_id_is_allowed)
                        {
                            symbol_table_may_have_changed = true;
                        }
                    }
                    _ => {}
                }
            }
            if tool_calls > MAX_BATCH_TOOL_CALLS {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    format!(
                        "Invalid Request: batch contains {tool_calls} tool calls (maximum {MAX_BATCH_TOOL_CALLS})"
                    ),
                ));
            }
            if capture_cells > MAX_BATCH_CAPTURE_CELLS {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    format!(
                        "Invalid Request: batch capture workload is {capture_cells} sample cells (maximum {MAX_BATCH_CAPTURE_CELLS}); split the work into smaller requests"
                    ),
                ));
            }
            if export_calls > MAX_BATCH_EXPORT_CALLS || export_ms > MAX_BATCH_EXPORT_MS {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    format!(
                        "Invalid Request: batch export workload exceeds {MAX_BATCH_EXPORT_CALLS} calls or {MAX_BATCH_EXPORT_MS} ms total trace time"
                    ),
                ));
            }
            if elf_loads > MAX_BATCH_ELF_LOADS || elf_bytes > MAX_BATCH_ELF_BYTES {
                return Some(rpc_error(
                    Value::Null,
                    -32600,
                    format!(
                        "Invalid Request: batch ELF reload budget exceeded ({elf_loads} loads, {elf_bytes} bytes; maximum {MAX_BATCH_ELF_LOADS} loads and {MAX_BATCH_ELF_BYTES} bytes); split the requests"
                    ),
                ));
            }
            if estimated_response_bytes > MAX_RPC_RESPONSE_BYTES {
                // Reject the entire batch before any write/export/reload can run. Each call
                // keeps its own request id and receives a bounded JSON-RPC error response.
                let message = format!(
                    "batch rejected before execution: conservative response-size upper bound {estimated_response_bytes} bytes exceeds the {MAX_RPC_RESPONSE_BYTES}-byte limit; lower downsample_points/variables/limit or split the batch"
                );
                return Some(batch_errors_for_ids(&reply_ids, -32603, &message));
            }
            let mut replies = Vec::new();
            // Charge actual bytes read while executing this batch so files that grow or are
            // replaced after the metadata preflight cannot exceed the aggregate ELF budget.
            self.batch_elf_loads_remaining = Some(MAX_BATCH_ELF_LOADS);
            self.batch_elf_bytes_remaining = Some(MAX_BATCH_ELF_BYTES);
            for item in items {
                if self.cancel_requested() {
                    if let Some(id) = item.get("id").cloned() {
                        replies.push(rpc_error(
                            id,
                            -32800,
                            "Request cancelled by client; remaining batch items were not executed"
                                .into(),
                        ));
                    }
                    continue;
                }
                if let Some(reply) = self.handle_value(item) {
                    replies.push(reply);
                }
            }
            self.batch_elf_loads_remaining = None;
            self.batch_elf_bytes_remaining = None;
            if replies.is_empty() {
                return None;
            }
            let batch_reply = Value::Array(replies);
            if encoded_json_len(&batch_reply) > MAX_RPC_RESPONSE_BYTES {
                // Defense in depth if an estimator ever drifts below the actual encoding.
                return Some(batch_errors_for_ids(
                    &reply_ids,
                    -32603,
                    &format!(
                        "response exceeded the {MAX_RPC_RESPONSE_BYTES}-byte MCP limit; lower downsample_points/variables/limit or split the batch"
                    ),
                ));
            }
            return Some(batch_reply);
        }
        // Single requests get the same preflight guarantee: an oversized response must not
        // execute a side-effecting tool first and only then discover it cannot be returned.
        let estimated = self.estimate_item_response_bytes(&value);
        if estimated > MAX_RPC_RESPONSE_BYTES {
            let id = rpc_reply_id(&value).unwrap_or(Value::Null);
            return Some(rpc_error(
                id,
                -32603,
                format!(
                    "request rejected before execution: conservative response-size upper bound {estimated} bytes exceeds the {MAX_RPC_RESPONSE_BYTES}-byte MCP limit; lower downsample_points/variables/limit or split the request"
                ),
            ));
        }
        let reply = self.handle_value(value)?;
        if encoded_json_len(&reply) > MAX_RPC_RESPONSE_BYTES {
            let id = reply
                .get("id")
                .cloned()
                .filter(rpc_id_is_allowed)
                .unwrap_or(Value::Null);
            return Some(rpc_error(
                id,
                -32603,
                format!(
                    "response exceeded the {MAX_RPC_RESPONSE_BYTES}-byte MCP limit; lower downsample_points/variables/limit or split the request"
                ),
            ));
        }
        Some(reply)
    }

    /// Handles one JSON-RPC request object (already extracted from a single message or batch).
    fn handle_value(&mut self, value: Value) -> Option<Value> {
        let Some(obj) = value.as_object() else {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request".into()));
        };
        let id_present = obj.contains_key("id");
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        if let Some(id) = obj.get("id")
            && !rpc_id_is_allowed(id)
        {
            return Some(rpc_error(
                Value::Null,
                -32600,
                format!(
                    "Invalid Request: id must be a string (maximum {MAX_RPC_ID_BYTES} bytes), number, or null"
                ),
            ));
        }
        // JSON-RPC notifications (no `id`) never receive a response, including invalid
        // ones and notifications inside batches. In particular, a no-id tools/call must
        // not execute a side-effecting tool behind the client's back.
        if !id_present {
            return None;
        }
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(rpc_error(
                id,
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"".into(),
            ));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(rpc_error(
                id,
                -32600,
                "Invalid Request: missing method".into(),
            ));
        };
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Some(rpc_error(
                id,
                -32602,
                "Invalid params: params must be a JSON object".into(),
            ));
        }

        let response = match method {
            "initialize" => {
                if let Some(version) = params.get("protocolVersion")
                    && !version.is_string()
                {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: protocolVersion must be a string".into(),
                    ));
                }
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    "2025-06-18"
                };
                JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "swdscope",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    })),
                    error: None,
                }
            }
            "ping" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({})),
                error: None,
            },
            "tools/list" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({ "tools": Self::tool_definitions() })),
                error: None,
            },
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    return Some(rpc_error(
                        id,
                        -32602,
                        "Invalid params: tools/call requires a tool name".into(),
                    ));
                }
                if !matches!(
                    name,
                    "list_firmware_symbols"
                        | "capture_waveform_stats"
                        | "write_variable"
                        | "export_perfetto_trace"
                ) {
                    return Some(rpc_error(
                        id,
                        -32602,
                        format!("Unknown tool: {}", short_error_echo(name)),
                    ));
                }
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.dispatch_tool(name, args) {
                    Ok(payload) => JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string(&payload).unwrap_or_default()
                            }],
                            "structuredContent": payload
                        })),
                        error: None,
                    },
                    Err(e) => JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({
                            "isError": true,
                            "content": [{
                                "type": "text",
                                "text": truncate_utf8_bytes(
                                    &format!("Error: {e}"),
                                    MAX_ERROR_MESSAGE_BYTES
                                )
                            }]
                        })),
                        error: None,
                    },
                }
            }
            other => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32601,
                    message: truncate_utf8_bytes(
                        &format!("Method not found: {}", short_error_echo(other)),
                        MAX_ERROR_MESSAGE_BYTES,
                    ),
                }),
            },
        };

        Some(serde_json::to_value(response).unwrap_or_else(|e| {
            rpc_error(
                Value::Null,
                -32603,
                format!("Internal error: could not encode response: {e}"),
            )
        }))
    }

    fn tool_definitions() -> Value {
        json!([
            {
                "name": "list_firmware_symbols",
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false },
                "description": "List observable RAM/Flash variables matching an optional filter. In mock mode elf_path may point to another ELF or 'mock'; in hardware mode the symbol table is locked to the startup --elf.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "elf_path": { "type": "string", "description": "Mock mode only: path to .elf binary (or 'mock')" },
                        "filter": { "type": "string", "description": "Case-insensitive substring filter" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_SYMBOL_LIMIT, "description": "Maximum symbols returned (1..=1000, default 100)" }
                    }
                }
            },
            {
                "name": "capture_waveform_stats",
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false },
                "description": "Sample target variables via coalesced reads and compute mean/min/max/peak-to-peak/RMS/dominant FFT peak. If step_target_iq is provided, step metrics (rise_time, overshoot_pct, settling_time_s) are computed relative to the step/trigger instant. Each per-variable stats object also reports fft_sampling_non_uniform and fft_sampling_spacing_ratio (max spacing / robust central timestamp spacing) for the FFT suffix window; the uniformity verdict is a heuristic advisory (null with fewer than 16 finite timestamp pairs), so non-uniform timestamps warn that the dominant-frequency values may be unreliable and uniform-looking timestamps do not validate the FFT peak. CSV is a time-aligned table with at most downsample_points rows (LTTB-selected on the primary variable).",
                "inputSchema": {
                    "type": "object",
                    "required": ["variables"],
                    "additionalProperties": false,
                    "properties": {
                        "variables": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "maxItems": MAX_CAPTURE_VARIABLES,
                            "description": "Canonical symbol paths (1..=64, e.g. ['g_motor_ctrl.foc[0].i_q'])"
                        },
                        "duration_ms": { "type": "integer", "minimum": 10, "maximum": 10000, "description": "Capture duration / trigger-wait budget in milliseconds (default 350). Triggered captures may continue past this budget until the post-trigger window completes." },
                        "poll_rate_hz": { "type": "integer", "minimum": 50, "maximum": 20000, "description": "Sampling rate in Hz (default 1000)" },
                        "step_target_iq": { "type": "number", "description": "Optional step target for closed-loop PID tuning. Mock mode drives the virtual FOC motor and rejects targets outside the simulated plant's reachable/holdable current domain (finite, |target| <= 15 A, and steady-state integrator inside the simulated clamp for the current iq_pid.ki) before any plant reset, pre-step sampling, or target write; hardware mode writes this value to step_variable and writes step_baseline before capture." },
                        "step_variable": { "type": "string", "description": "Hardware mode: canonical path of the target variable receiving the step (defaults to g_motor_ctrl.foc[0].target_iq if that symbol exists). Mock mode always drives g_motor_ctrl.foc[0].target_iq; specifying a different step_variable is rejected." },
                        "step_baseline": { "type": "number", "description": "Value applied to the step target before pre-step samples (default 0). Validated against the same declared type/project tuning envelope in hardware and Mock modes; Mock pre-step samples and the plant start from this baseline, and Mock rejects baselines the simulated plant cannot reach/hold at equilibrium before any plant reset or write." },
                        "downsample_points": { "type": "integer", "minimum": 8, "maximum": 2048, "description": "Maximum CSV rows (8..=2048, default 64)" },
                        "trigger": {
                            "type": "object",
                            "additionalProperties": false,
                            "description": "Optional software trigger config. source_path defaults to the first variable in `variables`.",
                            "properties": {
                                "mode": { "type": "string", "enum": ["auto", "normal", "single"] },
                                "condition": { "type": "string", "enum": ["rising", "falling", "either", "window_enter", "window_exit"] },
                                "source_path": { "type": "string" },
                                "level": { "type": "number", "default": 4.5 },
                                "window_band": { "type": "number", "minimum": 0, "maximum": 1000000, "default": 0.5 },
                                "hysteresis": { "type": "number", "minimum": 0, "maximum": 1000000, "default": 0.05 },
                                "pre_trigger_ratio": { "type": "number", "minimum": 0.05, "maximum": 0.90, "default": 0.20 },
                                "window_seconds": { "type": "number", "minimum": 0.005, "maximum": 5, "default": 0.20 },
                                "auto_timeout_ms": { "type": "integer", "minimum": 1, "maximum": 60000, "default": 150 }
                            }
                        }
                    }
                }
            },
            {
                "name": "write_variable",
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false },
                "description": "Live-write a scalar or bitfield variable directly into target MCU RAM (e.g. PID kp/ki/kd) without halting execution. Values must be finite, within the variable type range, and match a declared enum variant when enum metadata exists; out-of-range or undeclared values are rejected rather than clamped. Bitfield writes are non-atomic RMW.",
                "inputSchema": {
                    "type": "object",
                    "required": ["canonical_path", "value"],
                    "additionalProperties": false,
                    "properties": {
                        "canonical_path": { "type": "string" },
                        "value": { "type": "number" }
                    }
                }
            },
            {
                "name": "export_perfetto_trace",
                "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
                    "description": "Capture RTOS/ISR & variable counter events and write a new Perfetto .pftrace protobuf file inside the current working directory. Requires target-SDK trace packets over RTT (with probe_rs.enable_rtt enabled) or mock mode, refuses to overwrite existing files, refuses reparse-point/junction output directories, and refuses to write when no events were captured.",
                "inputSchema": {
                    "type": "object",
                    "required": ["output_path"],
                    "additionalProperties": false,
                    "properties": {
                        "output_path": { "type": "string", "description": "New relative path inside the current working directory ending with .pftrace (no absolute paths, '..', symlinks, Windows device names, or alternate data streams; existing files are not overwritten)." },
                        "duration_ms": { "type": "integer", "minimum": 10, "maximum": 5000, "description": "Trace duration in ms (10..=5000, default 200)" }
                    }
                }
            }
        ])
    }

    fn dispatch_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        match name {
            "list_firmware_symbols" => self.tool_list_symbols(args),
            "capture_waveform_stats" => self.tool_capture_waveform_stats(args),
            "write_variable" => self.tool_write_variable(args),
            "export_perfetto_trace" => self.tool_export_perfetto_trace(args),
            other => anyhow::bail!("Unknown MCP tool '{other}'"),
        }
    }

    fn tool_list_symbols(&mut self, args: Value) -> Result<Value> {
        validate_argument_keys(
            &args,
            &["elf_path", "filter", "limit"],
            "list_firmware_symbols",
        )?;
        let args = args
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("arguments must be a JSON object"))?;
        for (key, value) in args {
            if (key == "elf_path" || key == "filter") && !value.is_string() {
                bail!("'{key}' must be a string");
            }
        }
        let elf_path = args.get("elf_path").and_then(Value::as_str);
        let filter = args.get("filter").and_then(Value::as_str).unwrap_or("");
        let limit = match args.get("limit") {
            None => 100,
            Some(v) => {
                let n = json_integer_u64(v, "limit")?;
                if !(1..=MAX_SYMBOL_LIMIT as u64).contains(&n) {
                    bail!("'limit' must be within 1..={MAX_SYMBOL_LIMIT}");
                }
                n as usize
            }
        };

        // A successful listing may replace the symbol table and Mock transport. Build all
        // replacement state first and validate the payload size before committing anything,
        // so a failed/oversized reload leaves the live table, transport, Mock state and
        // fingerprint untouched.
        let mut pending_symbol_table: Option<Arc<SymbolTable>> = None;
        let mut pending_transport: Option<Box<dyn TargetTransport>> = None;
        let mut pending_label: Option<Option<String>> = None;
        let mut pending_fingerprint: Option<Option<ElfFingerprint>> = None;
        #[cfg(test)]
        let mut pending_parsed = false;
        if let Some(p) = elf_path {
            if !self.is_mock {
                bail!(
                    "list_firmware_symbols cannot switch ELF in hardware mode; restart the MCP server with the desired --elf"
                );
            }
            let wants_builtin_mock = p.eq_ignore_ascii_case("mock") || p.is_empty();
            let requested_label = if wants_builtin_mock {
                None
            } else {
                Some(elf_label(Path::new(p)))
            };
            // Re-listing the currently loaded ELF is a read-only query. Rebuilding the Mock
            // transport here would erase tuned PID gains and simulated motor state.
            if wants_builtin_mock {
                if self.loaded_elf_label.is_some() {
                    let mut table = MockFocMotorTarget::build_symbol_table();
                    if !self.config_memory_regions.is_empty() {
                        table.memory_regions = self.config_memory_regions.clone();
                    }
                    let table = Arc::new(table);
                    let mut mock = MockFocMotorTarget::from_symbol_table(&table);
                    mock.set_auto_step_cycle(false);
                    mock.set_glitch_enabled(false);
                    pending_symbol_table = Some(table);
                    pending_transport = Some(Box::new(mock));
                    pending_label = Some(None);
                    pending_fingerprint = Some(None);
                }
            } else {
                let (bytes, fingerprint) = self.load_mock_elf_for_request(Path::new(p))?;
                if self.loaded_elf_fingerprint.as_ref() != Some(&fingerprint) {
                    // Hash the bytes first and only invoke the expensive DWARF parser when
                    // the content actually changed. Recursive/navigation requests that repeat
                    // the same path therefore avoid redundant parses entirely.
                    let mut parsed = parse_elf_bytes(&bytes)?;
                    if !self.config_memory_regions.is_empty() {
                        parsed.memory_regions = self.config_memory_regions.clone();
                    }
                    let table = Arc::new(parsed);
                    let mut mock = MockFocMotorTarget::from_symbol_table(&table);
                    mock.set_auto_step_cycle(false);
                    mock.set_glitch_enabled(false);
                    pending_symbol_table = Some(table);
                    pending_transport = Some(Box::new(mock));
                    pending_label = Some(requested_label);
                    pending_fingerprint = Some(Some(fingerprint));
                    #[cfg(test)]
                    {
                        pending_parsed = true;
                    }
                } else {
                    // Same bytes at the same canonical path (possibly only mtime touched):
                    // keep live tuning state and refresh the informational label.
                    pending_label = Some(requested_label);
                }
            }
        }

        let effective_table = pending_symbol_table
            .as_deref()
            .unwrap_or(self.symbol_table.as_ref());
        let mut pending_tune_ranges: Option<HashMap<String, (f64, f64)>> = None;
        if pending_symbol_table.is_some() {
            let mut normalized = HashMap::new();
            for (path, &range) in &self.tune_ranges {
                let Some(canonical) = effective_table.resolve_path(path).map(|v| v.canonical_path)
                else {
                    bail!(
                        "cannot switch symbol table: tuning range for '{path}' no longer resolves; refusing a fail-open envelope"
                    );
                };
                if let Some(previous) = normalized.insert(canonical.clone(), range)
                    && previous != range
                {
                    bail!(
                        "symbol-table switch creates conflicting tuning ranges for '{canonical}'"
                    );
                }
            }
            pending_tune_ranges = Some(normalized);
        }
        let matches = effective_table.filter_scalars(filter, limit);
        let symbols: Vec<Value> = matches
            .into_iter()
            .map(|v| {
                json!({
                    "canonical_path": v.canonical_path,
                    "address": format!("0x{:08X}", v.address),
                    "type": v.value_type.type_label(),
                    "read_only": v.read_only,
                    "unit": v.unit,
                    "enum_variants": v.enum_variants.as_deref()
                })
            })
            .collect();

        let payload = json!({
            "target": self.transport.target_name(),
            "mock_mode": self.is_mock,
            "mock_note": self.is_mock.then_some(
                "Built-in Mock FOC simulation supplies dynamics only for recognized FOC fields; other variables (including custom ELF symbols) read back as zero."
            ),
            "count": symbols.len(),
            "symbols": symbols
        });
        let payload_bytes = encoded_json_len(&payload);
        if payload_bytes > MAX_LIST_PAYLOAD_BYTES {
            bail!(
                "list_firmware_symbols response is {payload_bytes} bytes (maximum {MAX_LIST_PAYLOAD_BYTES}); narrow the filter or lower limit"
            );
        }
        // Commit only after the complete payload has been validated.
        if let Some(table) = pending_symbol_table {
            self.symbol_table = table;
        }
        if let Some(ranges) = pending_tune_ranges {
            self.tune_ranges = ranges;
        }
        if let Some(transport) = pending_transport {
            self.transport = transport;
        }
        if let Some(label) = pending_label {
            self.loaded_elf_label = label;
        }
        if let Some(fingerprint) = pending_fingerprint {
            self.loaded_elf_fingerprint = fingerprint;
        }
        #[cfg(test)]
        if pending_parsed {
            self.elf_parse_count += 1;
        }
        Ok(payload)
    }

    fn tool_write_variable(&mut self, args: Value) -> Result<Value> {
        validate_argument_keys(&args, &["canonical_path", "value"], "write_variable")?;
        let requested_path = args
            .get("canonical_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing canonical_path"))?;
        let var = self
            .symbol_table
            .resolve_path(requested_path)
            .ok_or_else(|| anyhow::anyhow!("symbol '{requested_path}' not found"))?;
        // Every policy lookup, error, and receipt uses the resolved identity. Raw
        // spellings such as foc[00] or foc[+0] must never select a different policy.
        let path = var.canonical_path.clone();
        let raw_value = args
            .get("value")
            .ok_or_else(|| anyhow::anyhow!("missing finite numeric value"))?;
        let exact_typed = if var.scale == 1.0 && var.offset == 0.0 {
            json_exact_identity_value(raw_value, var.value_type)?
        } else {
            None
        };
        let val = match &exact_typed {
            Some(value) => value.as_f64(),
            None => json_engineering_value(raw_value, var.value_type)?,
        };
        if var.read_only {
            anyhow::bail!("variable '{path}' is read-only");
        }
        if !is_write_permitted(
            var.address,
            var.value_type.byte_size(),
            &self.symbol_table.memory_regions,
        ) {
            anyhow::bail!("variable '{path}' overlaps a declared read-only memory region");
        }
        if !is_safe_sram_region(
            var.address,
            var.value_type.byte_size(),
            &self.symbol_table.memory_regions,
        ) {
            anyhow::bail!(
                "live tuning is restricted to verified safe SRAM; '{path}' at 0x{:08X} is not writable online",
                var.address
            );
        }
        let raw = var.unapply_scaling(val);
        if !var.scale.is_finite() || var.scale == 0.0 || !var.offset.is_finite() {
            bail!("variable '{path}' has a non-invertible scale/offset and cannot be tuned safely");
        }
        if exact_typed.is_none()
            && is_wide_integer_spec(var.value_type)
            && (!raw.is_finite() || raw.abs() >= 9_007_199_254_740_992.0)
        {
            bail!(
                "raw value for '{path}' exceeds the exact JSON/f64 range (2^53); refusing a silently rounded 64-bit integer write"
            );
        }
        self.enforce_tune_range(&path, val)?;
        let typed = match &exact_typed {
            Some(value) => *value,
            None => var
                .value_type
                .try_from_f64(raw)
                .map_err(|e| anyhow::anyhow!("invalid value for '{path}': {e}"))?,
        };
        validate_enum_value(&var, typed, &format!("value {val}"))?;
        let expected = var.apply_scaling(typed.as_f64());

        // Send the original engineering value; the transport performs the same single
        // unscale -> strict typed conversion, avoiding double-rounding at scaled boundaries.
        let allowed_range = self.tune_ranges.get(&path).copied();
        write_variable_checked(
            self.transport.as_mut(),
            &var,
            exact_typed.unwrap_or(ScalarValue::Float(val)),
            allowed_range,
            &self.symbol_table.memory_regions,
            "write_variable",
        )?;

        // Readback confirmation via coalescer
        let plan = build_read_plan(
            &[ActiveVar {
                id: VariableId(0),
                var: var.clone(),
            }],
            64,
            1024,
            &self.symbol_table.memory_regions,
        );
        let readback_sample = if let Some(chunk) = plan.first() {
            let mut buf = vec![0u8; chunk.byte_len];
            Self::read_memory_chunk_reconnecting(self.transport.as_mut(), self.is_mock, chunk, &mut buf).map_err(|e| {
                anyhow::anyhow!(
                    "write was issued to '{path}', but the readback transfer failed; the target may have changed despite the missing verification: {e}"
                )
            })?;
            extract_samples_from_chunk(chunk, &buf)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "write was issued to '{path}', but its readback could not be decoded; the target may have changed: {e}"
                    )
                })?
                .into_iter()
                .next()
        } else {
            None
        };
        let readback = readback_sample.as_ref().map(|p| p.value);
        // Compare decoded typed values, not floats with a loose relative tolerance: integer,
        // bool and bitfield readbacks must be exact (and f32/f64 round-trip exactly here).
        let verified = readback_sample.as_ref().is_some_and(|p| p.raw == typed);
        if !verified {
            if let Some(sample) = readback_sample.as_ref() {
                bail!(
                    "write was issued to '{}', but readback verification failed: expected {:?}, read {}. The target may have overwritten the value or the address may be volatile/unmapped.",
                    path,
                    typed,
                    sample.raw.as_f64()
                );
            }
            bail!(
                "write was issued to '{}', but no readback was possible; target state could not be verified",
                path
            );
        }

        Ok(json!({
            "canonical_path": path,
            "requested_path": requested_path,
            "address": format!("0x{:08X}", var.address),
            "written": expected,
            "written_raw": typed,
            "readback": readback,
            "verified": verified,
            "non_atomic_rmw": var.value_type.is_bitfield()
        }))
    }

    fn prepare_hardware_step(
        &self,
        explicit_var: Option<&str>,
        step_target: f64,
        step_baseline: f64,
    ) -> Result<(WatchVariable, ScalarValue, ScalarValue)> {
        let requested_path = match explicit_var {
            Some(p) => p.to_string(),
            None => {
                let default = "g_motor_ctrl.foc[0].target_iq";
                if self.symbol_table.resolve_path(default).is_some() {
                    default.to_string()
                } else {
                    bail!(
                        "step_target_iq on hardware requires step_variable (symbol '{default}' was not found)"
                    );
                }
            }
        };
        let var = self
            .symbol_table
            .resolve_path(&requested_path)
            .ok_or_else(|| anyhow::anyhow!("step_variable '{requested_path}' not found"))?;
        let path = var.canonical_path.clone();
        if var.canonical_path.len() > MAX_STEP_VARIABLE_CANONICAL_PATH_BYTES {
            bail!(
                "step_variable '{}' resolves to a {}-byte canonical path (maximum {MAX_STEP_VARIABLE_CANONICAL_PATH_BYTES} bytes)",
                short_error_echo(&var.canonical_path),
                var.canonical_path.len()
            );
        }
        if var.read_only {
            bail!("step_variable '{path}' is read-only");
        }
        if !is_write_permitted(
            var.address,
            var.value_type.byte_size(),
            &self.symbol_table.memory_regions,
        ) {
            bail!("step_variable '{path}' overlaps a declared read-only memory region");
        }
        if !is_safe_sram_region(
            var.address,
            var.value_type.byte_size(),
            &self.symbol_table.memory_regions,
        ) {
            bail!(
                "step_variable '{path}' is not in verified safe SRAM; online tuning is disabled for MMIO/PPB"
            );
        }
        if !var.scale.is_finite() || var.scale == 0.0 || !var.offset.is_finite() {
            bail!("step_variable '{path}' has a non-invertible scale/offset");
        }
        let baseline_typed = var
            .value_type
            .try_from_f64(var.unapply_scaling(step_baseline))
            .map_err(|e| anyhow::anyhow!("invalid step_baseline for '{path}': {e}"))?;
        let target_typed = var
            .value_type
            .try_from_f64(var.unapply_scaling(step_target))
            .map_err(|e| anyhow::anyhow!("invalid step_target_iq for '{path}': {e}"))?;
        validate_enum_value(
            &var,
            baseline_typed,
            &format!("step_baseline {step_baseline}"),
        )?;
        validate_enum_value(&var, target_typed, &format!("step_target_iq {step_target}"))?;
        if is_wide_integer_spec(var.value_type) {
            for (label, eng) in [
                ("step_baseline", step_baseline),
                ("step_target_iq", step_target),
            ] {
                let raw = var.unapply_scaling(eng);
                if !raw.is_finite() || raw.abs() > 9_007_199_254_740_992.0 {
                    bail!(
                        "{label} raw value for '{path}' exceeds the exact JSON/f64 range (2^53); refusing a silently rounded 64-bit integer step"
                    );
                }
            }
        }
        self.enforce_tune_range(&path, step_baseline)?;
        self.enforce_tune_range(&path, step_target)?;
        Ok((
            var.clone(),
            // Keep the original engineering values: transports apply unscale -> validate ->
            // encode once, avoiding double-rounding at scaled integer boundaries.
            ScalarValue::Float(step_baseline),
            ScalarValue::Float(step_target),
        ))
    }

    fn tool_capture_waveform_stats(&mut self, args: Value) -> Result<Value> {
        validate_argument_keys(
            &args,
            &[
                "variables",
                "duration_ms",
                "poll_rate_hz",
                "step_target_iq",
                "step_variable",
                "step_baseline",
                "downsample_points",
                "trigger",
            ],
            "capture_waveform_stats",
        )?;
        let raw_paths = args
            .get("variables")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("missing 'variables' string array"))?;
        if raw_paths.is_empty() {
            bail!("variables array must not be empty");
        }
        if raw_paths.len() > MAX_CAPTURE_VARIABLES {
            bail!("too many variables requested (max {MAX_CAPTURE_VARIABLES})");
        }
        // Check the count BEFORE hashing/deduplicating so an oversized array cannot burn
        // CPU and memory in argument validation.
        let mut var_paths: Vec<String> = Vec::with_capacity(raw_paths.len());
        let mut seen_paths: HashSet<&str> = HashSet::with_capacity(raw_paths.len());
        for v in raw_paths {
            let s = v
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("variables must contain only strings"))?;
            if s.len() > 1024 {
                bail!("variable path is too long (max 1024 bytes)");
            }
            if !seen_paths.insert(s) {
                bail!("duplicate variable '{s}' in variables array");
            }
            var_paths.push(s.to_string());
        }

        let arg_u64 = |name: &str, default: u64, min: u64, max: u64| -> Result<u64> {
            let raw = match args.get(name) {
                None => default,
                Some(v) => json_integer_u64(v, name).map_err(|_| {
                    anyhow::anyhow!(
                        "'{name}' must be a non-negative whole integer (null is not allowed)"
                    )
                })?,
            };
            if raw < min || raw > max {
                bail!("'{name}' must be within {min}..={max}");
            }
            Ok(raw)
        };
        let duration_ms = arg_u64("duration_ms", 350, 10, 10_000)?;
        let poll_rate_hz = arg_u64("poll_rate_hz", 1000, 50, 20_000)?;
        let downsample_pts = arg_u64("downsample_points", 64, 8, 2048)? as usize;

        let mut step_target_iq: Option<f64> = None;
        if let Some(v) = args.get("step_target_iq") {
            let n = v
                .as_f64()
                .filter(|n| n.is_finite() && (-1e6..=1e6).contains(n))
                .ok_or_else(|| {
                    anyhow::anyhow!("step_target_iq must be a finite number within +-1e6")
                })?;
            step_target_iq = Some(n);
        }
        let step_baseline = match args.get("step_baseline") {
            None => 0.0,
            Some(v) => v
                .as_f64()
                .filter(|n| n.is_finite() && (-1e6..=1e6).contains(n))
                .ok_or_else(|| {
                    anyhow::anyhow!("step_baseline must be a finite number within +-1e6")
                })?,
        };
        let step_variable_arg = match args.get("step_variable") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| anyhow::anyhow!("'step_variable' must be a string"))?,
            ),
        };
        if step_target_iq.is_none() && step_variable_arg.is_some() {
            bail!("step_variable requires step_target_iq");
        }
        if step_target_iq.is_none() && args.get("step_baseline").is_some() {
            bail!("step_baseline requires step_target_iq");
        }

        let mut active_vars = Vec::with_capacity(var_paths.len());
        for (idx, p) in var_paths.iter().enumerate() {
            let v = self
                .symbol_table
                .resolve_path(p)
                .ok_or_else(|| anyhow::anyhow!("symbol '{p}' not found"))?;
            active_vars.push(ActiveVar {
                id: VariableId(idx as u32),
                var: v,
            });
        }
        // Deduplicate and label by resolved identity. Raw aliases such as
        // foc[0] / foc[00] are the same target variable and must not turn into
        // duplicate CSV columns or identical samples read twice.
        let mut seen_canonical: HashSet<String> = HashSet::with_capacity(var_paths.len());
        for (idx, p) in var_paths.iter_mut().enumerate() {
            let canonical = active_vars[idx].var.canonical_path.clone();
            if canonical.len() > 1024 {
                bail!(
                    "resolved variable path is too long ({} bytes, max 1024)",
                    canonical.len()
                );
            }
            if !seen_canonical.insert(canonical.clone()) {
                bail!(
                    "duplicate variable '{canonical}' in variables array (multiple spellings resolve to the same symbol)"
                );
            }
            *p = canonical;
        }

        let plan = build_read_plan(&active_vars, 64, 1024, &self.symbol_table.memory_regions);
        let planned_ids: std::collections::HashSet<VariableId> = plan
            .iter()
            .flat_map(|chunk| chunk.extractions.iter().map(|e| e.var_id))
            .collect();
        let blocked: Vec<&str> = active_vars
            .iter()
            .zip(&var_paths)
            .filter(|(av, _)| !planned_ids.contains(&av.id))
            .map(|(_, path)| path.as_str())
            .collect();
        if !blocked.is_empty() {
            bail!(
                "refusing capture of {}: address is not verified safe SRAM or read-only Flash. Automatic reads of peripheral/unknown memory are blocked to avoid read-to-clear/FIFO side effects. For non-Cortex-M/custom memory, load a project memory map in the desktop app or use supported Cortex-M SRAM/Flash.",
                blocked.join(", ")
            );
        }
        let max_chunk = plan.iter().map(|c| c.byte_len).max().unwrap_or(64);
        let mut read_buf = vec![0u8; max_chunk];
        let dt_s = 1.0 / poll_rate_hz as f64;
        let requested_steps = ((duration_ms as f64 / 1000.0) * poll_rate_hz as f64)
            .round()
            .max(1.0) as usize;

        let mut trigger_engine = None;
        let mut trigger_mode = None;
        let mut prefill_steps = 0usize;
        let mut post_steps = 0usize;
        if let Some(t_val) = args.get("trigger") {
            if !t_val.is_object() {
                bail!("invalid trigger object: trigger must be a JSON object with named fields");
            }
            let p: McpTriggerParams = serde_json::from_value(t_val.clone())
                .map_err(|e| anyhow::anyhow!("invalid trigger object: {e}"))?;
            p.validate()?;
            let (source_path, source_idx) = match p.source_path.as_deref() {
                Some(sp) => {
                    let canonical_source = self
                        .symbol_table
                        .resolve_path(sp)
                        .map(|v| v.canonical_path)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "trigger.source_path '{sp}' is not one of the captured variables"
                            )
                        })?;
                    let idx = var_paths
                        .iter()
                        .position(|vp| vp == &canonical_source)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "trigger.source_path '{sp}' is not one of the captured variables"
                            )
                        })?;
                    (canonical_source, idx)
                }
                None => (var_paths[0].clone(), 0),
            };
            let cfg = p.to_trigger_config(Some(source_path));
            trigger_mode = Some(p.mode);
            let pre_s = cfg.window_seconds * cfg.pre_trigger_ratio;
            let post_s = cfg.window_seconds * (1.0 - cfg.pre_trigger_ratio);
            let prefill_transition_steps = ((pre_s * poll_rate_hz as f64).ceil() as usize).max(1);
            prefill_steps = prefill_transition_steps.saturating_add(2);
            post_steps = (post_s * poll_rate_hz as f64).ceil() as usize + 2;
            trigger_engine = Some(TriggerEngine::new(cfg, Some(VariableId(source_idx as u32))));
        }
        let trigger_configured = trigger_engine.is_some();
        let step_at = if trigger_configured {
            prefill_steps.saturating_sub(2)
        } else {
            0
        };
        // With a trigger, allow the requested duration as trigger-wait budget after pre-fill,
        // then continue until the post-trigger snapshot is actually latched.
        let max_steps = if trigger_configured {
            prefill_steps
                .saturating_add(requested_steps)
                .saturating_add(post_steps)
                .saturating_add(4)
        } else {
            requested_steps
        };
        if max_steps > 2_000_000 || max_steps.saturating_mul(var_paths.len()) > MAX_CAPTURE_CELLS {
            bail!(
                "capture too large ({} steps x {} variables); lower duration_ms/poll_rate_hz or capture fewer variables",
                max_steps,
                var_paths.len()
            );
        }
        let buffer_capacity = max_steps.saturating_add(5).next_power_of_two().max(64);
        let mut buffers: Vec<ChannelBuffer> = (0..active_vars.len())
            .map(|_| ChannelBuffer::with_capacity(buffer_capacity))
            .collect();

        // Validate the step target/baseline and project tuning envelope for Mock too.
        // Mock drives the plant model directly, but allowing an out-of-range step there
        // would let an agent tune against a configuration that hardware refuses.
        let hardware_step = match step_target_iq {
            Some(target) => {
                // The Mock plant's step command only drives the canonical target_iq
                // symbol. Always validate that actual target so an explicit
                // step_variable cannot bypass its configured tuning envelope.
                let effective_explicit = if self.is_mock {
                    const MOCK_STEP_TARGET: &str = "g_motor_ctrl.foc[0].target_iq";
                    if let Some(path) = step_variable_arg
                        && path != MOCK_STEP_TARGET
                    {
                        bail!(
                            "step_variable '{path}' is not supported in Mock mode; Mock steps always drive '{MOCK_STEP_TARGET}'"
                        );
                    }
                    None
                } else {
                    step_variable_arg
                };
                Some(self.prepare_hardware_step(effective_explicit, target, step_baseline)?)
            }
            None => None,
        };
        let memory_regions = &self.symbol_table.memory_regions;
        let write_step_value = |transport: &mut dyn TargetTransport,
                                var: &WatchVariable,
                                eng: ScalarValue,
                                allowed_range: Option<(f64, f64)>,
                                context: &str| {
            write_variable_checked(transport, var, eng, allowed_range, memory_regions, context)
        };
        let mut baseline_written = false;
        let mut step_applied = false;
        let mut step_time_abs: Option<f64> = None;
        let mut prestep_samples = 0usize;
        let mut prestep_elapsed_s = 0.0;
        let step_var_path = hardware_step
            .as_ref()
            .map(|(var, _, _)| var.canonical_path.clone());
        if self.cancel_requested() {
            bail!("request cancelled by client before any target write or simulated plant reset");
        }
        if !self.is_mock && hardware_step.is_some() {
            // Hardware transports currently accept any baseline (the baseline is a real
            // target write validated above); keep the pre-step validation hook wired for
            // transports that do enforce operating-point constraints.
            self.transport
                .validate_step_baseline(step_baseline as f32)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "step_baseline {step_baseline} is rejected before any target write: {e}"
                    )
                })?;
        }
        if self.is_mock
            && let Some((_, _, _)) = &hardware_step
        {
            // Reset the plant to the requested pre-step baseline before collecting
            // pre-step samples. `step_baseline` has already been validated against
            // the same project tuning envelope as the step target.
            self.transport
                .validate_step_baseline(step_baseline as f32)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "step_baseline {step_baseline} is rejected before any target write or simulated plant reset: {e}"
                    )
                })?;
            // Validate the actual step target against the same physical/steady-state
            // domain before any plant reset, pre-step tick, or target write. Otherwise an
            // unreachable target (for example 20 A, or a target the PID integrator cannot
            // hold at the current ki) would be reported as `step_applied: true` while
            // the plant silently clamps `i_q_actual` to [-15, 15] A and the statistics
            // describe an operating point that cannot be reached or held.
            if let Some(target_iq) = step_target_iq {
                self.transport
                    .validate_step_baseline(target_iq as f32)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Mock step target {target_iq} cannot be reached/held before any target write, simulated plant reset, or pre-step sampling: {e}"
                        )
                    })?;
            }
            self.transport
                .handle_special_cmd(&ControlCmd::TriggerStepResponse {
                    target_iq: step_baseline as f32,
                });
        }
        if !self.is_mock
            && !trigger_configured
            && let Some((var, baseline, _)) = &hardware_step
        {
            // Non-triggered hardware captures still honor step_baseline before
            // taking the pre-step samples, then write the target below.
            write_step_value(
                self.transport.as_mut(),
                var,
                *baseline,
                self.tune_ranges.get(&var.canonical_path).copied(),
                "step baseline",
            )?;
            baseline_written = true;
        }
        // For a non-triggered step capture there is no prefill window. Record
        // honest pre-step samples before changing the target; otherwise the
        // first post-step points become the reported "initial" baseline and
        // bias rise/overshoot/settling metrics.
        if step_target_iq.is_some() && !trigger_configured {
            let prestep_wall_start = std::time::Instant::now();
            for baseline_idx in 0..PRE_STEP_SAMPLES {
                if self.cancel_requested() {
                    bail!(
                        "request cancelled by client during pre-step sampling; if a step baseline was written the target may still hold that value"
                    );
                }
                if self.is_mock {
                    self.transport.tick(dt_s);
                }
                let mut baseline_pts = Vec::with_capacity(active_vars.len());
                for chunk in &plan {
                    Self::read_memory_chunk_reconnecting(
                        self.transport.as_mut(),
                        self.is_mock,
                        chunk,
                        &mut read_buf[..chunk.byte_len],
                    )
                    .map_err(|e| {
                        capture_read_error(
                            e,
                            baseline_written,
                            step_applied,
                            step_var_path.as_deref(),
                        )
                    })?;
                    let pts = extract_samples_from_chunk(chunk, &read_buf[..chunk.byte_len])
                        .map_err(|e| {
                            capture_read_error(
                                e,
                                baseline_written,
                                step_applied,
                                step_var_path.as_deref(),
                            )
                        })?;
                    baseline_pts.extend(pts);
                }
                let t_s = -((PRE_STEP_SAMPLES - baseline_idx) as f64) * dt_s;
                for pt in baseline_pts {
                    buffers[pt.var_id.0 as usize].push(t_s, pt.value);
                }
            }
            prestep_samples = PRE_STEP_SAMPLES;
            prestep_elapsed_s = prestep_wall_start.elapsed().as_secs_f64();
        }
        if step_target_iq.is_some() {
            if self.is_mock {
                if !trigger_configured {
                    // Baseline samples are complete; apply the actual step through the
                    // validated transport write path so the plant keeps its integrator
                    // state and transitions continuously from the chosen baseline.
                    let (var, _, target_value) = hardware_step.as_ref().unwrap();
                    write_step_value(
                        self.transport.as_mut(),
                        var,
                        *target_value,
                        self.tune_ranges.get(&var.canonical_path).copied(),
                        "step target",
                    )?;
                    step_applied = true;
                    step_time_abs = Some(0.0);
                }
            } else if let Some((var, baseline, target_value)) = &hardware_step {
                let (value, context, failure_context) = if trigger_configured {
                    (
                        baseline,
                        "step baseline",
                        "failed to write the step baseline",
                    )
                } else {
                    (
                        target_value,
                        "step target",
                        "failed to write the step target after the baseline was applied",
                    )
                };
                write_step_value(
                    self.transport.as_mut(),
                    var,
                    *value,
                    self.tune_ranges.get(&var.canonical_path).copied(),
                    context,
                )
                .map_err(|e| {
                    anyhow::anyhow!("{failure_context} to '{}': {e}", var.canonical_path)
                })?;
                if trigger_configured {
                    baseline_written = true;
                } else {
                    step_applied = true;
                    step_time_abs = Some(0.0);
                }
            }
        }

        let mut triggered = false;
        let mut steps_run = 0usize;
        let start_wall = std::time::Instant::now();
        let mut trigger_wait_started: Option<std::time::Instant> = None;
        while steps_run < max_steps {
            if self.cancel_requested() {
                bail!(
                    "request cancelled by client; no trigger-aligned statistics were returned{}",
                    if step_applied {
                        "; the target may remain at the new step value"
                    } else {
                        ""
                    }
                );
            }
            if !self.is_mock {
                if trigger_configured {
                    if steps_run >= prefill_steps {
                        let wait_started =
                            *trigger_wait_started.get_or_insert_with(std::time::Instant::now);
                        let is_post_filling = trigger_engine.as_ref().is_some_and(|engine| {
                            matches!(
                                engine.state(),
                                TriggerState::PostFilling | TriggerState::Triggered
                            )
                        });
                        if !is_post_filling
                            && wait_started.elapsed()
                                >= std::time::Duration::from_millis(duration_ms)
                        {
                            break;
                        }
                    }
                } else if start_wall.elapsed() >= std::time::Duration::from_millis(duration_ms) {
                    break;
                }
            }
            let step = steps_run;
            if trigger_configured && step == step_at && step_target_iq.is_some() {
                if let Some((var, _, target_value)) = &hardware_step {
                    write_step_value(
                        self.transport.as_mut(),
                        var,
                        *target_value,
                        self.tune_ranges.get(&var.canonical_path).copied(),
                        "step target",
                    )
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "failed to write step target to '{}' after the baseline was applied: {e}",
                            var.canonical_path
                        )
                    })?;
                    step_time_abs = Some(if self.is_mock {
                        step as f64 * dt_s
                    } else {
                        start_wall.elapsed().as_secs_f64()
                    });
                }
                step_applied = true;
            }
            let t_s = if self.is_mock {
                self.transport.tick(dt_s);
                step as f64 * dt_s
            } else {
                start_wall.elapsed().as_secs_f64()
            };

            let mut batch_pts = Vec::with_capacity(active_vars.len());
            for chunk in &plan {
                Self::read_memory_chunk_reconnecting(
                    self.transport.as_mut(),
                    self.is_mock,
                    chunk,
                    &mut read_buf[..chunk.byte_len],
                )
                .map_err(|e| {
                    capture_read_error(e, baseline_written, step_applied, step_var_path.as_deref())
                })?;
                let pts = extract_samples_from_chunk(chunk, &read_buf[..chunk.byte_len]).map_err(
                    |e| {
                        capture_read_error(
                            e,
                            baseline_written,
                            step_applied,
                            step_var_path.as_deref(),
                        )
                    },
                )?;
                batch_pts.extend(pts);
            }
            for pt in &batch_pts {
                buffers[pt.var_id.0 as usize].push(t_s, pt.value);
            }
            if let Some(trig) = trigger_engine.as_mut() {
                let batch = swdscope_core::SampleBatch {
                    timestamp_s: t_s,
                    device_timestamp_us: None,
                    samples: batch_pts,
                };
                if trig.process_batch(&batch) {
                    triggered = true;
                }
            }
            steps_run += 1;
            if triggered {
                break;
            }

            if !self.is_mock {
                let target_elapsed = std::time::Duration::from_secs_f64(steps_run as f64 * dt_s);
                if let Some(rem) = target_elapsed.checked_sub(start_wall.elapsed()) {
                    std::thread::sleep(rem);
                }
            }
        }

        if trigger_configured && !triggered && !matches!(trigger_mode, Some(TriggerMode::Auto)) {
            let target_note = if let Some(path) = step_var_path.as_deref() {
                if step_applied {
                    format!(" The step write to '{path}' may remain at the new target value.")
                } else if baseline_written {
                    format!(" The baseline write to '{path}' may remain in place.")
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            bail!(
                "trigger did not complete within the capture budget ({} ms wait, mode {:?}); no trigger-aligned statistics were returned. Increase duration_ms or relax the trigger condition.{target_note}",
                duration_ms,
                trigger_mode.unwrap_or(TriggerMode::Normal)
            );
        }
        let total_samples = steps_run.saturating_add(prestep_samples);
        let actual_duration_s = if self.is_mock {
            total_samples as f64 * dt_s
        } else {
            prestep_elapsed_s + start_wall.elapsed().as_secs_f64()
        };
        let actual_poll_rate_hz = if actual_duration_s > 0.0 {
            total_samples as f64 / actual_duration_s
        } else {
            0.0
        };
        let stats_basis = if triggered {
            "trigger_snapshot"
        } else if trigger_configured {
            "untriggered_capture"
        } else if step_applied {
            "step_capture"
        } else {
            "raw_capture"
        };
        let snapshot = trigger_engine
            .as_ref()
            .and_then(|t| t.latest_snapshot())
            .filter(|_| triggered)
            .cloned();
        let mut stats_map = serde_json::Map::new();
        let mut series: Vec<(String, Vec<[f64; 2]>)> = Vec::with_capacity(var_paths.len());
        // Step metrics must be anchored at the actual write instant, not the trigger instant
        // (the trigger may fire before or after the step). Snapshot channel times are relative
        // to `snapshot.trigger_time_s`.
        let step_time_for_stats = if step_applied {
            step_time_abs.map(|abs| abs - snapshot.as_ref().map_or(0.0, |snap| snap.trigger_time_s))
        } else {
            None
        };

        if let Some(snap) = snapshot {
            for (idx, path) in var_paths.iter().enumerate() {
                let pts = snap
                    .channels
                    .get(&VariableId(idx as u32))
                    .cloned()
                    .unwrap_or_default();
                let ts: Vec<f64> = pts.iter().map(|p| p[0]).collect();
                let ys: Vec<f64> = pts.iter().map(|p| p[1]).collect();
                if let Some(st) = compute_waveform_stats_with_step(&ts, &ys, step_time_for_stats) {
                    stats_map.insert(path.clone(), serde_json::to_value(st)?);
                }
                series.push((path.clone(), pts));
            }
        } else {
            for (idx, path) in var_paths.iter().enumerate() {
                let (ts, ys) = buffers[idx].extract_recent(buffers[idx].len());
                if let Some(st) = compute_waveform_stats_with_step(&ts, &ys, step_time_for_stats) {
                    stats_map.insert(path.clone(), serde_json::to_value(st)?);
                }
                let pts: Vec<[f64; 2]> = ts.iter().copied().zip(ys).map(|(t, y)| [t, y]).collect();
                series.push((path.clone(), pts));
            }
        }
        let csv = build_time_aligned_csv(&var_paths, &series, downsample_pts);

        Ok(json!({
            "duration_ms": duration_ms,
            "actual_duration_ms": actual_duration_s * 1000.0,
            "poll_rate_hz": poll_rate_hz,
            "actual_poll_rate_hz": actual_poll_rate_hz,
            "coalesced_chunks": plan.len(),
            "triggered": triggered,
            "trigger_incomplete": trigger_configured && !triggered,
            "samples_captured": total_samples,
            "prestep_samples": prestep_samples,
            "stats_basis": stats_basis,
            "step_applied": step_applied,
            "step_variable": hardware_step.as_ref().map(|(v, _, _)| v.canonical_path.clone()),
            "stats": stats_map,
            "csv": csv
        }))
    }

    fn tool_export_perfetto_trace(&mut self, args: Value) -> Result<Value> {
        validate_argument_keys(
            &args,
            &["output_path", "duration_ms"],
            "export_perfetto_trace",
        )?;
        let output_path = args
            .get("output_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing output_path"))?;
        validate_safe_pftrace_path(output_path)?;

        let duration_ms = match args.get("duration_ms") {
            None => 200,
            Some(v) => {
                let n = json_integer_u64(v, "duration_ms")?;
                if !(10..=5000).contains(&n) {
                    bail!("'duration_ms' must be within 10..=5000");
                }
                n
            }
        };
        if let Some(reason) = &self.rtt_disabled_reason {
            bail!(
                "cannot export Perfetto trace in hardware MCP mode: {reason}. Capture and RAM tuning remain available."
            );
        }

        let mut logs = Vec::new();
        let mut traces: Vec<TraceEvent> = Vec::new();
        let mut sdk_bytes = Vec::new();

        let dt_s = 0.001;
        let wall_start = std::time::Instant::now();
        for step in 0..duration_ms {
            if self.cancel_requested() {
                bail!("request cancelled by client; no trace file was written");
            }
            // Use one logical monotonic clock across repeated exports. Reset-per-call
            // clocks interact badly with Mock's persistent trace baseline and with
            // RTT Ch0's persistent throttling timestamp.
            self.aux_clock_s += dt_s;
            let now_s = self.aux_clock_s;
            if self.is_mock {
                self.transport.tick(dt_s);
            }
            sdk_bytes.clear();
            self.transport
                .poll_auxiliary(now_s, &mut logs, &mut traces, &mut sdk_bytes);
            // Export does not consume plain-text logs; discard each iteration so a
            // chatty RTT Ch0 cannot allocate unbounded TerminalLine objects.
            logs.clear();
            if traces.len() > MAX_EXPORT_TRACE_EVENTS {
                bail!(
                    "trace export exceeded {MAX_EXPORT_TRACE_EVENTS} events; lower duration_ms or reduce target trace volume"
                );
            }
            if !sdk_bytes.is_empty() {
                self.last_sdk_feed_s = Some(now_s);
                for pkt in self.sdk_decoder.feed_bytes_at(&sdk_bytes, Some(now_s)) {
                    if let TargetSdkPacket::Trace(ev) = pkt {
                        traces.push(ev);
                        if traces.len() > MAX_EXPORT_TRACE_EVENTS {
                            bail!(
                                "trace export exceeded {MAX_EXPORT_TRACE_EVENTS} events; lower duration_ms or reduce target trace volume"
                            );
                        }
                    }
                }
            }
            if let Some(last) = self.last_sdk_feed_s
                && now_s - last >= 1.25
            {
                // Wrap-boundary lookahead is held for at most one quiet grace period;
                // release it (including a confirmed or single-event restart) into export.
                self.last_sdk_feed_s = None;
                for pkt in self.sdk_decoder.flush_pending(Some(now_s)) {
                    if let TargetSdkPacket::Trace(ev) = pkt {
                        traces.push(ev);
                        if traces.len() > MAX_EXPORT_TRACE_EVENTS {
                            bail!(
                                "trace export exceeded {MAX_EXPORT_TRACE_EVENTS} events; lower duration_ms or reduce target trace volume"
                            );
                        }
                    }
                }
            }
            if !self.is_mock {
                let target = std::time::Duration::from_millis(step + 1);
                if let Some(rem) = target.checked_sub(wall_start.elapsed()) {
                    std::thread::sleep(rem);
                }
            }
        }
        let final_now_s = self.aux_clock_s;
        for pkt in self.sdk_decoder.flush_pending(Some(final_now_s)) {
            if let TargetSdkPacket::Trace(ev) = pkt {
                traces.push(ev);
                if traces.len() > MAX_EXPORT_TRACE_EVENTS {
                    bail!(
                        "trace export exceeded {MAX_EXPORT_TRACE_EVENTS} events; lower duration_ms or reduce target trace volume"
                    );
                }
            }
        }
        self.last_sdk_feed_s = None;
        if traces.is_empty() {
            if self.is_mock {
                bail!(
                    "no trace events were generated during this export window; retry with a larger duration_ms"
                );
            } else {
                bail!(
                    "no trace events were captured; configure target-SDK SWDSCOPE_TRACE_* packets on RTT Up-Channel 1"
                );
            }
        }
        // Revalidate and create through a verified parent chain. On Windows directory
        // handles deny delete/rename sharing, so a parent junction cannot be swapped
        // between validation and creation. On Unix std-only code cannot openat() relative
        // to a descriptor; it uses O_NOFOLLOW/O_EXCL and verifies directory/file identities
        // before and immediately after the write (a residual rename race is documented).
        let payload = swdscope_trace::encode_pftrace(&traces);
        let mut output = create_pftrace_output_file(output_path)?;
        let validated_path = output.path.clone();
        {
            let file = output.file.as_mut().expect("new output file handle");
            file.write_all(&payload)?;
            file.sync_all()?;
        }
        output.verify_committed_path()?;
        output.commit();
        let bytes_written = payload.len();

        Ok(json!({
            "output_path": display_clean_path(&validated_path),
            "event_count": traces.len(),
            "bytes_written": bytes_written
        }))
    }
}

/// Informational label for the currently loaded Mock ELF. Actual identity decisions use
/// `ElfFingerprint` (canonical path + full content hash + length), which also detects an
/// in-place rebuild when size and mtime happen to be preserved.
fn elf_label(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut label = canonical.to_string_lossy().into_owned();
    if let Ok(meta) = std::fs::metadata(&canonical) {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        label.push_str(&format!("|{}|{mtime}", meta.len()));
    }
    label
}

/// Converts a JSON numeric argument to the f64 engineering value used by the
/// transport while refusing integers that f64 cannot represent exactly. Without
/// this guard a JSON `u64/i64` above 2^53 would be silently rounded before the
/// typed write path ever saw it.
fn json_engineering_value(value: &Value, spec: ScalarSpec) -> Result<f64> {
    let number = value
        .as_number()
        .ok_or_else(|| anyhow::anyhow!("missing finite numeric value"))?;
    let float = number
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| anyhow::anyhow!("missing finite numeric value"))?;
    if matches!(spec, ScalarSpec::U64 | ScalarSpec::I64) {
        const MAX_EXACT_INTEGER: u64 = 1_u64 << 53;
        // Decimal/exponent JSON literals are parsed through f64 by serde_json, so
        // `9007199254740993.0` has already rounded to 2^53 before we see it.
        // Require a strict margin for every f64-represented number rather than
        // trusting as_u64/as_i64 (both are None for such literals).
        let too_large = if number.is_f64() {
            // Keep a wide safety margin below 2^53: serde_json's default decimal
            // parser can round a `.0` literal near the boundary by an ULP, which
            // would otherwise write a different integer and still verify against
            // that rounded value. Float-form values at/above 2^50 must be sent as
            // an integer JSON literal instead.
            const MAX_EXACT_F64_FORM_INTEGER: f64 = 1_125_899_906_842_624.0; // 2^50
            !float.is_finite() || float.abs() >= MAX_EXACT_F64_FORM_INTEGER
        } else {
            number.as_u64().is_some_and(|u| u > MAX_EXACT_INTEGER)
                || number
                    .as_i64()
                    .is_some_and(|i| i.unsigned_abs() > MAX_EXACT_INTEGER)
        };
        if too_large {
            bail!(
                "64-bit integer value exceeds the exact JSON/f64 range (2^53; float-form JSON inputs are limited to |v| < 2^50 to absorb parser rounding); refusing a silently rounded write"
            );
        }
    }
    Ok(float)
}

fn is_wide_integer_spec(spec: ScalarSpec) -> bool {
    match spec {
        ScalarSpec::U64 | ScalarSpec::I64 => true,
        ScalarSpec::Bitfield { bit_width, .. } => bit_width > 53,
        _ => false,
    }
}

/// Preserves exact JSON integer literals for identity-scaled 64-bit fields and
/// wide bitfields. Returns `None` when the ordinary f64 path is safe and exact
/// (small values or fractional float-form JSON); refuses a float-form literal
/// above 2^53 because serde_json has already rounded it before this function.
fn json_exact_identity_value(value: &Value, spec: ScalarSpec) -> Result<Option<ScalarValue>> {
    let number = value
        .as_number()
        .ok_or_else(|| anyhow::anyhow!("missing finite numeric value"))?;
    match spec {
        ScalarSpec::U64 => Ok(number.as_u64().map(ScalarValue::Unsigned)),
        ScalarSpec::I64 => Ok(number.as_i64().map(ScalarValue::Signed)),
        ScalarSpec::Bitfield {
            bit_width, signed, ..
        } if bit_width > 53 => {
            const MAX_EXACT_F64: f64 = 9_007_199_254_740_992.0; // 2^53
            if signed {
                if let Some(i) = number.as_i64() {
                    let min = if bit_width == 64 {
                        i64::MIN as i128
                    } else {
                        -(1_i128 << (bit_width - 1))
                    };
                    let max_exclusive = 1_i128 << (bit_width - 1);
                    if (i as i128) < min || (i as i128) >= max_exclusive {
                        bail!("integer value {i} is outside the signed {bit_width}-bit range");
                    }
                    return Ok(Some(ScalarValue::Signed(i)));
                }
                if number.is_f64() {
                    if number
                        .as_f64()
                        .is_some_and(|f| f.is_finite() && f.abs() < MAX_EXACT_F64)
                    {
                        return Ok(None);
                    }
                    bail!(
                        "signed {bit_width}-bit bitfield float-form value at or above 2^53 cannot be represented exactly; send an integer JSON literal"
                    );
                }
                bail!("integer value is outside the signed {bit_width}-bit range");
            } else {
                if let Some(u) = number.as_u64() {
                    let fits = if bit_width == 64 {
                        true
                    } else {
                        u < (1_u64 << bit_width)
                    };
                    if !fits {
                        bail!("integer value {u} is outside the unsigned {bit_width}-bit range");
                    }
                    return Ok(Some(ScalarValue::Unsigned(u)));
                }
                if number.is_f64() {
                    if number
                        .as_f64()
                        .is_some_and(|f| f.is_finite() && f.abs() < MAX_EXACT_F64)
                    {
                        return Ok(None);
                    }
                    bail!(
                        "unsigned {bit_width}-bit bitfield float-form value at or above 2^53 cannot be represented exactly; send an integer JSON literal"
                    );
                }
                bail!("integer value is outside the unsigned {bit_width}-bit range");
            }
        }
        _ => Ok(None),
    }
}

fn validate_argument_keys(args: &Value, allowed: &[&str], tool: &str) -> Result<()> {
    let object = args
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("arguments for {tool} must be a JSON object"))?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !allowed.iter().any(|allowed| allowed == key))
    {
        bail!(
            "unknown argument '{}' for {tool}; allowed keys: {}",
            short_error_echo(unknown),
            allowed.join(", ")
        );
    }
    Ok(())
}

/// Builds a time-aligned CSV table using LTTB on the primary series and interpolation for
/// secondary channels. Output rows are capped at `max_rows`, with blanks outside a channel's
/// observed time range instead of clamping stale endpoint values. Non-finite primary
/// samples are filtered out by LTTB before rows are emitted (the whole row is absent);
/// non-finite secondary values are rendered as empty cells.
fn build_time_aligned_csv(
    names: &[String],
    series: &[(String, Vec<[f64; 2]>)],
    max_rows: usize,
) -> String {
    let mut header = String::from("time_s");
    for name in names {
        header.push(',');
        header.push_str(&csv_escape(name));
    }
    let primary = series.first().map(|s| s.1.as_slice()).unwrap_or(&[]);
    if primary.is_empty() {
        return header;
    }
    let ts: Vec<f64> = primary.iter().map(|p| p[0]).collect();
    let ys: Vec<f64> = primary.iter().map(|p| p[1]).collect();
    let sampled = lttb_downsample_slices(&ts, &ys, max_rows.max(3));
    let mut rows = Vec::with_capacity(sampled.len());
    for [t, primary_y] in sampled {
        // Use a length-bounded representation so extreme target floats cannot inflate a
        // response beyond the preflight JSON bound. Ordinary values keep readable fixed
        // `Display` formatting; extreme magnitudes use shortest scientific notation.
        let mut row = format_csv_number(t);
        for (idx, (_, pts)) in series.iter().enumerate() {
            let y = if idx == 0 {
                Some(primary_y)
            } else {
                interpolate_points(pts, t)
            };
            row.push(',');
            if let Some(y) = y
                && y.is_finite()
            {
                row.push_str(&format_csv_number(y));
            }
        }
        rows.push(row);
    }
    format!("{header}\n{}", rows.join("\n"))
}

/// Formats one CSV numeric cell using at most `CSV_NUMBER_BOUND` bytes while keeping
/// finite values parseable and round-tripping them exactly. Non-finite values produce
/// an empty cell, so CSV output never contains `nan`/`inf` tokens.
fn format_csv_number(value: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    let abs = value.abs();
    if abs != 0.0 && !(1e-6..1e15).contains(&abs) {
        // LowerExp with no precision emits the shortest round-trip digits plus an
        // exponent; e.g. 1e308 -> "1e308", 5e-324 -> "5e-324".
        format!("{value:e}")
    } else {
        // `Display` for f64 emits the shortest decimal that round-trips; inside
        // [1e-6, 1e15) plus signed zero its length is bounded well below 32 bytes.
        format!("{value}")
    }
}

fn csv_escape(field: &str) -> String {
    let mut s = field.to_string();
    if ['=', '+', '-', '@', '\t', '\r']
        .iter()
        .any(|c| s.starts_with(*c))
    {
        // Mitigate spreadsheet formula injection for names coming from firmware symbols.
        s.insert(0, '\'');
    }
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

fn interpolate_points(pts: &[[f64; 2]], t: f64) -> Option<f64> {
    if pts.is_empty() || t < pts[0][0] || t > pts[pts.len() - 1][0] {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = pts.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pts[mid][0] < t {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo < pts.len() && (pts[lo][0] - t).abs() <= 1e-12 {
        return Some(pts[lo][1]);
    }
    if lo == 0 || lo >= pts.len() {
        return None;
    }
    let (t0, y0) = (pts[lo - 1][0], pts[lo - 1][1]);
    let (t1, y1) = (pts[lo][0], pts[lo][1]);
    if t1 <= t0 {
        return Some(y0);
    }
    let alpha = (t - t0) / (t1 - t0);
    Some(y0 + (y1 - y0) * alpha)
}

/// Pure lexical validation of a relative `.pftrace` name. Filesystem checks and creation are
/// performed separately through the handle-based helpers below.
fn parse_safe_pftrace_relative(raw: &str) -> Result<PathBuf> {
    if raw.trim() != raw {
        anyhow::bail!("output_path must not start or end with whitespace");
    }
    if raw.is_empty() {
        anyhow::bail!("output_path must not be empty");
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        anyhow::bail!("output_path must name a file, not a directory (trailing separator)");
    }
    if raw.ends_with("/.") || raw.ends_with("\\.") {
        anyhow::bail!("output_path must name a file, not a directory (trailing '/.')");
    }
    if raw.contains("//") || raw.contains("\\\\") {
        anyhow::bail!("output_path must not contain empty path segments");
    }
    // `Path::components()` silently drops interior `.` segments on Windows, which would
    // normalize e.g. `dir/./x.pftrace` to a different raw path. Only a leading `./` is
    // tolerated; any later `.` segment is rejected before normalization.
    if raw.split(['/', '\\']).skip(1).any(|segment| segment == ".") {
        anyhow::bail!(
            "output_path must not contain '.' segments that normalize or retarget the requested path"
        );
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        anyhow::bail!("output_path must be relative to the MCP server working directory");
    }
    let mut clean = PathBuf::new();
    let mut saw_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                saw_normal = true;
                let text = part
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("output_path components must be valid UTF-8"))?;
                if text.contains(':') {
                    anyhow::bail!(
                        "output_path must not contain ':' (drive prefixes or alternate data streams)"
                    );
                }
                if text.contains('\\') || text.contains('/') {
                    anyhow::bail!("output_path components must not contain path separators");
                }
                if text.ends_with('.') || text.ends_with(' ') {
                    anyhow::bail!("output_path components must not end with '.' or space");
                }
                let stem = text.split('.').next().unwrap_or(text).to_ascii_uppercase();
                // Windows ignores trailing spaces/dots when resolving DOS device names, so
                // "CON .pftrace" or "NUL .pftrace" still name the CON/NUL devices.
                let stem = stem.trim_end_matches([' ', '.']);
                let mut stem_chars = stem.chars();
                let prefix: String = stem_chars.by_ref().take(3).collect();
                let device_digit = matches!(prefix.as_str(), "COM" | "LPT")
                    && matches!(
                        stem_chars.next(),
                        Some('1' | '2' | '3' | '4' | '5' | '6' | '7' | '8' | '9' | '¹' | '²' | '³')
                    );
                let reserved = matches!(
                    stem,
                    "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
                ) || device_digit;
                if reserved {
                    anyhow::bail!(
                        "output_path must not use a reserved Windows device name ('{text}')"
                    );
                }
                clean.push(part);
            }
            Component::CurDir => {
                if saw_normal {
                    anyhow::bail!(
                        "output_path must not contain '.' segments that normalize or retarget the requested path"
                    );
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!(
                    "output_path must stay inside the MCP server working directory (no '..', roots, or prefixes)"
                );
            }
        }
    }
    if clean.as_os_str().is_empty() {
        anyhow::bail!("output_path must name a file");
    }
    let ext_ok = clean
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pftrace"));
    if !ext_ok {
        anyhow::bail!("output_path must end with '.pftrace'");
    }
    Ok(clean)
}

/// Verified parent chain from the server cwd to the output file's directory.
/// On Windows directory handles deny delete/rename sharing and therefore pin the path.
/// On Unix std cannot openat() relative to a directory handle without a platform dependency,
/// so handles are retained as identity witnesses and checked before/after the write; the
/// residual rename race is documented and fails closed on post-write verification.
struct SecureParent {
    display: PathBuf,
    #[cfg(windows)]
    #[allow(dead_code)]
    dirs: Vec<File>,
    #[cfg(unix)]
    dirs: Vec<UnixDirGuard>,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnixNodeId {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl UnixNodeId {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

#[cfg(unix)]
struct UnixDirGuard {
    path: PathBuf,
    file: File,
    id: UnixNodeId,
}

// Use the C library's per-architecture values. Hand-written Linux/macOS constants are wrong
// on other architectures (for example aarch64 Linux reportedly overlaps O_DIRECT). Only
// targets whose libc exposes both flags are supported; everything else fails closed.
#[cfg(all(
    unix,
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    )
))]
fn unix_create_no_follow_flag() -> Result<i32> {
    Ok(libc::O_NOFOLLOW)
}
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))
))]
fn unix_create_no_follow_flag() -> Result<i32> {
    bail!(
        "secure MCP trace export is unsupported on this Unix target (no vetted O_NOFOLLOW/O_DIRECTORY mapping)"
    )
}

#[cfg(all(
    unix,
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    )
))]
fn unix_directory_open_flags() -> Result<i32> {
    Ok(libc::O_DIRECTORY | libc::O_NOFOLLOW)
}
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))
))]
fn unix_directory_open_flags() -> Result<i32> {
    bail!(
        "secure MCP trace export is unsupported on this Unix target (no vetted O_DIRECTORY/O_NOFOLLOW mapping)"
    )
}

#[cfg(unix)]
fn open_unix_dir_guard(path: &Path) -> Result<UnixDirGuard> {
    let flags = unix_directory_open_flags()?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| {
            anyhow::anyhow!(
                "output directory '{}' does not exist, is inaccessible, or is a symlink/reparse point: {e}",
                path.display()
            )
        })?;
    let meta = file.metadata()?;
    if !meta.is_dir() {
        anyhow::bail!("output directory '{}' is not a directory", path.display());
    }
    Ok(UnixDirGuard {
        path: path.to_path_buf(),
        file,
        id: UnixNodeId::from_metadata(&meta),
    })
}

#[cfg(unix)]
fn verify_unix_dirs(dirs: &[UnixDirGuard]) -> Result<()> {
    for dir in dirs {
        let handle_id = UnixNodeId::from_metadata(&dir.file.metadata()?);
        let path_meta = std::fs::symlink_metadata(&dir.path).map_err(|e| {
            anyhow::anyhow!(
                "output directory '{}' disappeared or changed during validation: {e}",
                dir.path.display()
            )
        })?;
        if path_meta.file_type().is_symlink()
            || handle_id != dir.id
            || UnixNodeId::from_metadata(&path_meta) != dir.id
        {
            anyhow::bail!(
                "output directory '{}' was replaced by a symlink or a different directory while writing; refusing to report success",
                dir.path.display()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn open_secure_parent(raw: &str) -> Result<SecureParent> {
    let clean = parse_safe_pftrace_relative(raw)?;
    let cwd = std::env::current_dir()?.canonicalize()?;
    let mut dirs = vec![open_unix_dir_guard(&cwd)?];
    let parent_rel = clean
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut current = cwd.clone();
    for component in parent_rel.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            dirs.push(open_unix_dir_guard(&current)?);
        }
    }
    // Check every opened handle still names the same directory at its path. This closes the
    // common swap window during traversal; rename races after this point are caught by the
    // post-write verification below.
    verify_unix_dirs(&dirs)?;
    let display = cwd.join(&clean);
    if let Ok(meta) = std::fs::symlink_metadata(&display) {
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to write output_path through a symlink");
        }
        if meta.is_dir() {
            anyhow::bail!("output_path refers to a directory");
        }
    }
    Ok(SecureParent { display, dirs })
}

#[cfg(windows)]
const WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

#[cfg(windows)]
fn open_directory_no_reparse_no_delete(path: &Path) -> Result<File> {
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| {
            anyhow::anyhow!("output directory '{}' is inaccessible: {e}", path.display())
        })?;
    let meta = file.metadata()?;
    if meta.file_attributes() & WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        anyhow::bail!(
            "refusing to write output_path through a symlink, junction, or other reparse point in '{}'",
            path.display()
        );
    }
    if !meta.is_dir() {
        anyhow::bail!("output directory '{}' is not a directory", path.display());
    }
    Ok(file)
}

#[cfg(windows)]
fn open_secure_parent(raw: &str) -> Result<SecureParent> {
    let clean = parse_safe_pftrace_relative(raw)?;
    let cwd = std::env::current_dir()?.canonicalize()?;
    let cwd_handle = open_directory_no_reparse_no_delete(&cwd)?;
    let mut dirs = vec![cwd_handle];
    let parent_rel = clean
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut current = cwd.clone();
    for component in parent_rel.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            let handle = open_directory_no_reparse_no_delete(&current)?;
            dirs.push(handle);
        }
    }
    let display = cwd.join(&clean);
    if let Ok(meta) = std::fs::symlink_metadata(&display) {
        if meta.file_attributes() & WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            anyhow::bail!("refusing to write output_path through a symlink or junction");
        }
        if meta.is_dir() {
            anyhow::bail!("output_path refers to a directory");
        }
    }
    Ok(SecureParent { display, dirs })
}

/// Newly created output file plus identity witnesses for its location and a cleanup guard
/// that removes only a file it can still identify as its own after an incomplete write.
struct SecureOutputFile {
    path: PathBuf,
    file: Option<File>,
    committed: bool,
    #[cfg(windows)]
    #[allow(dead_code)]
    dirs: Vec<File>,
    #[cfg(unix)]
    dirs: Vec<UnixDirGuard>,
    #[cfg(unix)]
    file_id: UnixNodeId,
}

impl SecureOutputFile {
    fn commit(mut self) {
        self.committed = true;
    }

    /// Must be called after the final write/fsync and before commit. On Windows the open
    /// directory/file handles already pin the path; on Unix this re-checks that every parent
    /// directory and the final file still have the identity observed at creation time.
    fn verify_committed_path(&self) -> Result<()> {
        #[cfg(unix)]
        {
            verify_unix_dirs(&self.dirs)?;
            let path_meta = std::fs::symlink_metadata(&self.path).map_err(|e| {
                anyhow::anyhow!(
                    "output file '{}' disappeared or was moved before the write completed: {e}",
                    display_clean_path(&self.path)
                )
            })?;
            let open_meta = self
                .file
                .as_ref()
                .expect("new output file handle")
                .metadata()?;
            if path_meta.file_type().is_symlink()
                || UnixNodeId::from_metadata(&path_meta) != self.file_id
                || UnixNodeId::from_metadata(&open_meta) != self.file_id
            {
                anyhow::bail!(
                    "output file '{}' was replaced or moved while it was being written; the operation failed post-write location verification",
                    display_clean_path(&self.path)
                );
            }
        }
        Ok(())
    }
}

impl Drop for SecureOutputFile {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Close our own handle before attempting removal (required on Windows).
        #[cfg(unix)]
        let still_ours = self.dirs.iter().all(|dir| {
            dir.file
                .metadata()
                .ok()
                .is_some_and(|meta| UnixNodeId::from_metadata(&meta) == dir.id)
        }) && std::fs::symlink_metadata(&self.path)
            .map(|meta| {
                !meta.file_type().is_symlink() && UnixNodeId::from_metadata(&meta) == self.file_id
            })
            .unwrap_or(false);
        drop(self.file.take());
        // Directory handles on Windows are held without FILE_SHARE_DELETE, so the path
        // cannot be swapped underneath this cleanup. On Unix remove only when both the
        // directory chain and final file identity still match this writer's observations.
        #[cfg(windows)]
        let still_ours = true;
        if still_ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn create_pftrace_output_file(raw: &str) -> Result<SecureOutputFile> {
    let parent = open_secure_parent(raw)?;
    let display = parent.display.clone();
    let error_path = display.clone();
    let existing_error = move |e: std::io::Error| {
        anyhow::anyhow!(
            "cannot create output_path '{}' (existing files are not overwritten): {e}",
            display_clean_path(&error_path)
        )
    };
    #[cfg(unix)]
    let (file, file_id) = {
        // O_EXCL|O_CREAT never follows an existing symlink, O_NOFOLLOW adds extra protection,
        // and mode 0600 keeps trace files private (subject to the process umask).
        let no_follow = unix_create_no_follow_flag()?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(no_follow)
            .open(&display)
            .map_err(existing_error)?;
        let file_id = UnixNodeId::from_metadata(&file.metadata()?);
        (file, file_id)
    };
    #[cfg(windows)]
    let file = {
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_WRITE: u32 = 0x2;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&display)
            .map_err(existing_error)?
    };
    let output = SecureOutputFile {
        path: display,
        file: Some(file),
        committed: false,
        #[cfg(windows)]
        dirs: parent.dirs,
        #[cfg(unix)]
        dirs: parent.dirs,
        #[cfg(unix)]
        file_id,
    };
    // Verify that the parent chain observed before creation is still bound to the same
    // directories and that the final path is the inode we opened. On failure the Drop guard
    // performs a conservative cleanup without deleting an attacker's replacement file.
    output.verify_committed_path()?;
    Ok(output)
}

/// Enforces a relative `.pftrace` path confined to the MCP server's working directory.
fn validate_safe_pftrace_path(raw: &str) -> Result<PathBuf> {
    let parent = open_secure_parent(raw)?;
    let display = parent.display.clone();
    if let Ok(meta) = std::fs::symlink_metadata(&display) {
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to write output_path through a symlink");
        }
        #[cfg(windows)]
        if meta.file_attributes() & WINDOWS_FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            anyhow::bail!("refusing to write output_path through a symlink or junction");
        }
        if meta.is_dir() {
            anyhow::bail!("output_path refers to a directory");
        }
    }
    Ok(display)
}

/// Strips Windows' internal verbatim prefix from user-facing paths while retaining it for I/O.
fn display_clean_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    text
}

fn capture_read_error(
    error: impl std::fmt::Display,
    baseline_written: bool,
    step_applied: bool,
    step_var: Option<&str>,
) -> anyhow::Error {
    let target_state = if step_applied {
        "the new value"
    } else if baseline_written {
        "the baseline value"
    } else {
        return anyhow::anyhow!("{error}");
    };
    if let Some(path) = step_var {
        anyhow::anyhow!(
            "capture read failed after a hardware write to '{path}'; the target may remain at {target_state}: {error}"
        )
    } else {
        anyhow::anyhow!("{error}")
    }
}

enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

/// Reads one newline-terminated byte line with a hard memory bound. An oversized line is fully
/// drained so the stream stays framed for subsequent messages; it is reported as `TooLong`
/// instead of terminating the server or allocating an attacker-sized String.
fn read_bounded_line<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut overflow = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if overflow {
                BoundedLine::TooLong
            } else if buf.is_empty() {
                BoundedLine::Eof
            } else {
                BoundedLine::Line(buf)
            });
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !overflow {
                if buf.len().saturating_add(pos) > max {
                    overflow = true;
                    buf.clear();
                    buf.shrink_to_fit();
                } else {
                    buf.extend_from_slice(&available[..pos]);
                }
            }
            reader.consume(pos + 1);
            return Ok(if overflow {
                BoundedLine::TooLong
            } else {
                BoundedLine::Line(buf)
            });
        }
        let len = available.len();
        if !overflow {
            if buf.len().saturating_add(len) > max {
                overflow = true;
                buf.clear();
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }
}

fn write_rpc_reply<W: Write>(writer: &mut W, reply: &Value, framed: bool) -> Result<()> {
    let encoded = serde_json::to_string(reply)?;
    if framed {
        write!(
            writer,
            "Content-Length: {}\r\n\r\n{}",
            encoded.len(),
            encoded
        )?;
    } else {
        writeln!(writer, "{encoded}")?;
    }
    writer.flush()?;
    Ok(())
}

fn is_framing_header_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && matches!(
            name.to_ascii_lowercase().as_str(),
            "content-length"
                | "content-type"
                | "accept"
                | "accept-encoding"
                | "mcp-protocol-version"
                | "mcp-session-id"
                | "authorization"
                | "user-agent"
        )
}

pub fn run_stdio_mcp_server(cfg: McpServerConfig) -> Result<()> {
    let mut server = McpServer::new(cfg)?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    // Move `Stdin` itself: `StdinLock` guards a Mutex and is not Send. The
    // dedicated reader thread is the only user of stdin for this server.
    let reader = BufReader::new(stdin);
    let mut writer = stdout.lock();
    run_mcp_io(&mut server, reader, &mut writer)
}

enum McpInput {
    Eof,
    Reply {
        reply: Value,
        framed: bool,
        close: bool,
    },
    Body {
        body: String,
        framed: bool,
    },
}

fn request_id_keys(body: &str) -> Vec<String> {
    fn id_key(id: &Value) -> Option<String> {
        let key = match id {
            Value::String(text) => {
                return (text.len() <= MAX_RPC_ID_BYTES).then(|| text.clone());
            }
            Value::Null | Value::Number(_) => id.to_string(),
            _ => return None,
        };
        (key.len() <= MAX_RPC_ID_BYTES).then_some(key)
    }
    fn collect(value: &Value, out: &mut Vec<String>) {
        if let Some(obj) = value.as_object()
            && let Some(key) = obj.get("id").and_then(id_key)
        {
            out.push(key);
        }
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    match &value {
        Value::Array(items) => {
            for item in items {
                collect(item, &mut ids);
            }
        }
        other => collect(other, &mut ids),
    }
    ids
}

fn note_cancel_notification(shared: &Arc<Mutex<RequestCancellation>>, body: &str) {
    // Cheap prefilter: reader thread only parses messages that may carry a cancel.
    if !body.contains("notifications/cancelled") {
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return;
    };
    let mut messages = Vec::new();
    match value {
        Value::Array(items) => messages.extend(items),
        other => messages.push(other),
    }
    for message in messages {
        if message.get("method").and_then(Value::as_str) != Some("notifications/cancelled") {
            continue;
        }
        let Some(request_id) = message.pointer("/params/requestId") else {
            continue;
        };
        let Some(key) = (match request_id {
            Value::String(text) if text.len() <= MAX_RPC_ID_BYTES => Some(text.clone()),
            Value::Number(_) | Value::Null => {
                let key = request_id.to_string();
                (key.len() <= MAX_RPC_ID_BYTES).then_some(key)
            }
            _ => None,
        }) else {
            continue;
        };
        let mut state = shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.active.contains(&key) || state.pending.contains(&key) {
            state.cancelled.insert(key);
        }
    }
}

/// Reads exactly one bounded NDJSON or Content-Length-framed MCP message.
/// Pure parser (no writes): framing/UTF-8 errors are returned as JSON-RPC replies
/// so the owner thread remains the only writer on stdout.
fn next_mcp_message<R: BufRead>(reader: &mut R) -> Result<McpInput> {
    loop {
        let line_bytes = match read_bounded_line(reader, MAX_MCP_CONTENT_LENGTH)? {
            BoundedLine::Eof => return Ok(McpInput::Eof),
            BoundedLine::TooLong => {
                return Ok(McpInput::Reply {
                    reply: rpc_error(
                        Value::Null,
                        -32700,
                        format!(
                            "Parse error: MCP input line exceeded {MAX_MCP_CONTENT_LENGTH} bytes"
                        ),
                    ),
                    framed: false,
                    close: false,
                });
            }
            BoundedLine::Line(bytes) => bytes,
        };
        let line = match String::from_utf8(line_bytes) {
            Ok(line) => line,
            Err(_) => {
                // Never lossily turn invalid bytes inside a method/tool string into
                // replacement characters and then execute the altered request.
                return Ok(McpInput::Reply {
                    reply: rpc_error(
                        Value::Null,
                        -32700,
                        "Parse error: MCP input is not valid UTF-8".into(),
                    ),
                    framed: false,
                    close: false,
                });
            }
        };
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }

        // Support both NDJSON and legacy LSP-style header blocks. A header
        // block is recognized only by a valid, known MCP framing header name.
        // Arbitrary JSON strings such as `"http://x"` are left for the JSON parser.
        let looks_like_header_block = trimmed
            .split_once(':')
            .is_some_and(|(name, _)| is_framing_header_name(name));
        if !looks_like_header_block {
            return Ok(McpInput::Body {
                body: trimmed.to_string(),
                framed: false,
            });
        }
        const MAX_MCP_HEADER_BYTES: usize = 8 * 1024;
        let mut content_length: Option<usize> = None;
        let mut framing_problem: Option<String> = None;
        let mut current_header = trimmed.to_string();
        let mut header_bytes = 0usize;
        loop {
            header_bytes += current_header.len();
            if header_bytes > MAX_MCP_HEADER_BYTES {
                framing_problem = Some(format!(
                    "MCP header block exceeded {MAX_MCP_HEADER_BYTES} bytes"
                ));
            }
            if framing_problem.is_none()
                && let Some((name, value)) = current_header.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                if content_length.is_some() {
                    framing_problem = Some("Duplicate MCP Content-Length header".into());
                } else {
                    match value.trim().parse::<usize>() {
                        Ok(len) if len > MAX_MCP_CONTENT_LENGTH => {
                            framing_problem = Some(format!(
                                "MCP Content-Length {len} exceeds maximum allowed {MAX_MCP_CONTENT_LENGTH} bytes"
                            ));
                        }
                        Ok(len) => content_length = Some(len),
                        Err(_) => {
                            framing_problem = Some(
                                "MCP Content-Length is not a valid non-negative integer".into(),
                            );
                        }
                    }
                }
            }
            if framing_problem.is_some() {
                break;
            }
            match read_bounded_line(reader, MAX_MCP_HEADER_BYTES)? {
                BoundedLine::Eof => {
                    framing_problem = Some("unexpected EOF inside MCP header block".into());
                    break;
                }
                BoundedLine::TooLong => {
                    framing_problem = Some(format!(
                        "MCP header line exceeded {MAX_MCP_HEADER_BYTES} bytes"
                    ));
                    break;
                }
                BoundedLine::Line(bytes) => {
                    let text = match String::from_utf8(bytes) {
                        Ok(text) => text,
                        Err(_) => {
                            framing_problem = Some("MCP header block is not valid UTF-8".into());
                            break;
                        }
                    };
                    if text.trim().is_empty() {
                        break;
                    }
                    current_header = text.trim().to_string();
                }
            }
        }
        if framing_problem.is_none() && content_length.is_none() {
            framing_problem = Some("framed MCP request is missing Content-Length".into());
        }
        if let Some(problem) = framing_problem {
            // Without a reliable Content-Length we cannot know where the next message
            // begins; report the framing error and close after it.
            return Ok(McpInput::Reply {
                reply: rpc_error(Value::Null, -32700, format!("Parse error: {problem}")),
                framed: true,
                close: true,
            });
        }
        let len = content_length.expect("validated Content-Length");
        let mut buf = vec![0u8; len];
        if let Err(e) = reader.read_exact(&mut buf) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(McpInput::Eof);
            }
            return Err(e.into());
        }
        let body = match String::from_utf8(buf) {
            Ok(body) => body,
            Err(_) => {
                return Ok(McpInput::Reply {
                    reply: rpc_error(
                        Value::Null,
                        -32700,
                        "Parse error: MCP input is not valid UTF-8".into(),
                    ),
                    framed: true,
                    close: false,
                });
            }
        };
        return Ok(McpInput::Body { body, framed: true });
    }
}

fn run_mcp_io<R: BufRead + Send + 'static, W: Write>(
    server: &mut McpServer,
    mut reader: R,
    writer: &mut W,
) -> Result<()> {
    // Bounded: at most four parsed messages can wait for the serialized owner,
    // so pipelined 16 MiB inputs cannot grow memory without limit.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<McpInput>>(4);
    let cancellation = Arc::clone(&server.cancellation);
    // The reader thread never touches stdout or McpServer state; it only parses
    // bounded input and records cancellation notifications. The owner thread
    // below remains the single serialized executor/writer, preserving tool state
    // while allowing long captures/batches to be interrupted.
    std::thread::Builder::new()
        .name("swdscope-mcp-reader".into())
        .spawn(move || {
            loop {
                let item = next_mcp_message(&mut reader);
                let stop = matches!(&item, Ok(McpInput::Eof) | Err(_));
                if let Ok(McpInput::Body { body, .. }) = &item {
                    let ids = request_id_keys(body);
                    if !ids.is_empty() {
                        let mut state = cancellation
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.pending.extend(ids);
                    }
                    note_cancel_notification(&cancellation, body);
                }
                if tx.send(item).is_err() || stop {
                    break;
                }
            }
        })?;
    while let Ok(item) = rx.recv() {
        match item? {
            McpInput::Eof => break,
            McpInput::Reply {
                reply,
                framed,
                close,
            } => {
                write_rpc_reply(writer, &reply, framed)?;
                if close {
                    break;
                }
            }
            McpInput::Body { body, framed } => {
                let ids = request_id_keys(&body);
                server.begin_request_ids(&ids);
                let reply = server.handle_message(&body);
                server.finish_request_ids(&ids);
                if let Some(reply) = reply {
                    write_rpc_reply(writer, &reply, framed)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_closed_loop_ai_pid_tuning_workflow() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();

        // 1. Initialize handshake
        let init = server
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "swdscope");

        // 2. List tools
        let tools = server
            .handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#)
            .unwrap();
        let tool_arr = tools["result"]["tools"].as_array().unwrap();
        assert_eq!(tool_arr.len(), 4);

        // 3. List firmware symbols with filter "iq_pid"
        let syms = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_firmware_symbols","arguments":{"filter":"iq_pid"}}}"#,
            )
            .unwrap();
        assert!(
            syms["result"]["structuredContent"]["count"]
                .as_u64()
                .unwrap()
                >= 3
        );

        // 4. Write aggressive underdamped PID gains & capture step response
        let _ = server.handle_message(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":3.5}}}"#,
        );
        let _ = server.handle_message(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.ki","value":90.0}}}"#,
        );
        let _ = server.handle_message(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kd","value":0.0}}}"#,
        );
        let cap_aggressive = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":400,"step_target_iq":5.0,"downsample_points":32}}}"#,
            )
            .unwrap();
        let overshoot_before = cap_aggressive["result"]["structuredContent"]["stats"]
            ["g_motor_ctrl.foc[0].i_q"]["overshoot_pct"]
            .as_f64()
            .unwrap();

        // 5. AI tunes PID gains to well-damped values & re-captures step response!
        let _ = server.handle_message(
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":1.2}}}"#,
        );
        let _ = server.handle_message(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.ki","value":12.0}}}"#,
        );
        let _ = server.handle_message(
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kd","value":0.06}}}"#,
        );
        let cap_tuned = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":400,"step_target_iq":5.0,"downsample_points":32}}}"#,
            )
            .unwrap();
        let overshoot_after = cap_tuned["result"]["structuredContent"]["stats"]
            ["g_motor_ctrl.foc[0].i_q"]["overshoot_pct"]
            .as_f64()
            .unwrap();

        assert!(
            overshoot_after < overshoot_before,
            "Expected tuned PID overshoot ({overshoot_after:.2}%) < aggressive overshoot ({overshoot_before:.2}%)"
        );
        let csv = cap_tuned["result"]["structuredContent"]["csv"]
            .as_str()
            .unwrap();
        assert!(csv.starts_with("time_s,g_motor_ctrl.foc[0].i_q\n"));
    }

    #[test]
    fn mcp_rejects_path_traversal_and_accepts_partial_trigger_schema() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();

        // Reject `../` traversal and non-pftrace extensions
        let bad = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"export_perfetto_trace","arguments":{"output_path":"../evil.txt"}}}"#,
            )
            .unwrap();
        assert_eq!(bad["result"]["isError"], true);

        // Accept partial trigger object (`level` + `condition` only)
        let trig_cap = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":350,"step_target_iq":5.0,"trigger":{"level":2.5,"condition":"rising"}}}}"#,
            )
            .unwrap();
        assert_ne!(trig_cap["result"]["isError"], true);
        assert_eq!(trig_cap["result"]["structuredContent"]["triggered"], true);
    }

    #[test]
    fn mcp_fails_fast_when_explicit_chip_requested_without_hardware() {
        let res = McpServer::new(McpServerConfig {
            chip: Some("STM32G474RETx".into()),
            ..Default::default()
        });
        assert!(
            res.is_err(),
            "explicit --chip must fail fast instead of silently falling back to Mock"
        );
    }

    #[test]
    fn mcp_jsonrpc_validation_negotiation_and_unknown_tools() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let parse = server.handle_message("{not json").unwrap();
        assert_eq!(parse["error"]["code"], -32700);
        assert!(
            server
                .handle_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none(),
            "notifications must not receive a reply"
        );
        let unknown_method = server
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"does/not/exist"}"#)
            .unwrap();
        assert_eq!(unknown_method["error"]["code"], -32601);
        let unknown_tool = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"erase_flash","arguments":{}}}"#,
            )
            .unwrap();
        assert_eq!(unknown_tool["error"]["code"], -32602);
        let missing_name = server
            .handle_message(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}}"#)
            .unwrap();
        assert_eq!(missing_name["error"]["code"], -32602);
        let negotiated = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            )
            .unwrap();
        assert_eq!(negotiated["result"]["protocolVersion"], "2025-06-18");
        let fallback = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":5,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
            )
            .unwrap();
        assert_eq!(fallback["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn mcp_capture_rejects_bad_variables_and_trigger_source_and_caps_csv_rows() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let bad_args = [
            r#"{"variables":[123]}"#,
            r#"{"variables":["g_motor_ctrl.foc[0].i_q","g_motor_ctrl.foc[0].i_q"]}"#,
            r#"{"variables":["g_motor_ctrl.foc[0].i_q"],"trigger":{"source_path":"g_motor_ctrl.foc[0].i_d"}}"#,
            r#"{"variables":["g_motor_ctrl.foc[0].i_q"],"step_target_iq":1e300}"#,
            r#"{"variables":["g_motor_ctrl.foc[0].i_q"],"poll_rate_hz":999999}"#,
        ];
        for args in bad_args {
            let req = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "capture_waveform_stats", "arguments": serde_json::from_str::<Value>(args).unwrap()}
            });
            let reply = server.handle_message(&req.to_string()).unwrap();
            assert_eq!(
                reply["result"]["isError"], true,
                "expected argument rejection for {args}, got {reply}"
            );
        }

        let req = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q","g_motor_ctrl.foc[0].i_d"],"duration_ms":120,"poll_rate_hz":2000,"downsample_points":16}}}"#;
        let reply = server.handle_message(req).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let content = &reply["result"]["structuredContent"];
        let csv = content["csv"].as_str().unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "time_s,g_motor_ctrl.foc[0].i_q,g_motor_ctrl.foc[0].i_d"
        );
        assert!(
            lines.len() <= 17,
            "CSV data rows must be <= downsample_points, got {}",
            lines.len() - 1
        );
        for line in &lines[1..] {
            assert_eq!(line.split(',').count(), 3);
        }
        // No step was requested: step-only metrics must be null, not invented from noise.
        assert!(content["stats"]["g_motor_ctrl.foc[0].i_q"]["rise_time_s"].is_null());
        assert!(content["stats"]["g_motor_ctrl.foc[0].i_q"]["overshoot_pct"].is_null());
    }

    #[test]
    fn mcp_write_validation_and_readback() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let overflow = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":1e300}}}"#,
            )
            .unwrap();
        assert_eq!(overflow["result"]["isError"], true);
        let ro = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_max_current_limit","value":1.0}}}"#,
            )
            .unwrap();
        assert_eq!(ro["result"]["isError"], true);
        let ok = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":2.5}}}"#,
            )
            .unwrap();
        assert_ne!(ok["result"]["isError"], true, "{ok}");
        let payload = &ok["result"]["structuredContent"];
        assert_eq!(payload["written"], 2.5);
        assert_eq!(payload["readback"], 2.5);
        assert_eq!(payload["verified"], true);
    }

    #[test]
    fn mcp_export_rejects_unsafe_paths_and_writes_relative_pftrace() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        for bad in [
            "/tmp/swdscope_evil.pftrace",
            "../evil.pftrace",
            "target/../evil.pftrace",
            "relative.txt",
            "NUL.pftrace",
            "CONIN$.pftrace",
            "COM¹.pftrace",
            "nested/CON.pftrace",
            "stream:evil.pftrace",
            "trailing.pftrace ",
        ] {
            let req = json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "export_perfetto_trace", "arguments": {"output_path": bad, "duration_ms": 10}}
            });
            let reply = server.handle_message(&req.to_string()).unwrap();
            assert_eq!(
                reply["result"]["isError"], true,
                "path {bad} must be rejected"
            );
        }
        let dir_name = format!(
            "mcp_export_test_tmp_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::fs::create_dir(&dir_name).unwrap();
        let name = format!("{dir_name}/trace.pftrace");
        let req = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "export_perfetto_trace", "arguments": {"output_path": name, "duration_ms": 20}}
        });
        let reply = server.handle_message(&req.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let payload = &reply["result"]["structuredContent"];
        assert!(payload["event_count"].as_u64().unwrap() > 0);
        let out_path = PathBuf::from(payload["output_path"].as_str().unwrap());
        let bytes = std::fs::read(&out_path).expect("relative pftrace should exist");
        assert_eq!(
            bytes.len() as u64,
            payload["bytes_written"].as_u64().unwrap()
        );
        // Never overwrite an existing output file (including symlinks/reparse points).
        let existing_name = format!("{dir_name}/existing.pftrace");
        let existing_path = PathBuf::from(&existing_name);
        std::fs::write(&existing_path, b"sentinel").unwrap();
        let mut fresh_server = McpServer::new(McpServerConfig::default()).unwrap();
        let existing_req = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "export_perfetto_trace", "arguments": {"output_path": existing_name, "duration_ms": 20}}
        });
        let second = fresh_server
            .handle_message(&existing_req.to_string())
            .unwrap();
        assert_eq!(second["result"]["isError"], true, "{second}");
        assert!(
            second["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("existing files are not overwritten"),
            "{second}"
        );
        assert_eq!(std::fs::read(&existing_path).unwrap(), b"sentinel");
        let _ = std::fs::remove_file(existing_path);
        let _ = std::fs::remove_file(out_path);
        let _ = std::fs::remove_dir(dir_name);
    }

    #[test]
    fn mcp_triggered_step_metrics_are_anchored_at_step_write_not_trigger() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let reply = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":600,"step_target_iq":5.0,"trigger":{"condition":"rising","level":2.5}}}}"#,
            )
            .unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let content = &reply["result"]["structuredContent"];
        assert_eq!(content["triggered"], true);
        assert_eq!(content["step_applied"], true);
        let stats = &content["stats"]["g_motor_ctrl.foc[0].i_q"];
        let initial = stats["initial_value"].as_f64().unwrap();
        assert!(
            initial < 0.5,
            "initial value must come from pre-step baseline, got {initial}; stats={stats}"
        );
        let rise = stats["rise_time_s"].as_f64().unwrap();
        assert!(rise > 0.0 && rise < 0.2, "unexpected rise {rise}");
        let overshoot = stats["overshoot_pct"].as_f64().unwrap();
        assert!(
            (0.0..100.0).contains(&overshoot),
            "unexpected overshoot {overshoot}"
        );
    }

    #[test]
    fn mcp_rejects_unknown_arguments_and_out_of_range_values() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let typo = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"], "step_target": 5.0
            }}
        });
        let reply = server.handle_message(&typo.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown argument 'step_target'")
        );

        let bad_limit = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "list_firmware_symbols", "arguments": {"limit": 0}}
        });
        let reply = server.handle_message(&bad_limit.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true);

        let explicit_null = json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"], "duration_ms": null
            }}
        });
        let reply = server.handle_message(&explicit_null.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true);

        let bad_export = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "export_perfetto_trace", "arguments": {
                "output_path": "should_not_exist.pftrace", "duration_ms": 0
            }}
        });
        let reply = server.handle_message(&bad_export.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert!(!Path::new("should_not_exist.pftrace").exists());
    }

    #[test]
    fn normal_trigger_miss_is_an_error_not_untriggered_statistics() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"],
                "duration_ms": 50, "poll_rate_hz": 1000,
                "trigger": {"mode": "normal", "level": 99999.0}
            }}
        });
        let reply = server.handle_message(&request.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("trigger did not complete")
        );
    }

    #[test]
    fn untriggered_step_capture_reports_a_pre_step_baseline() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"],
                "duration_ms": 120, "poll_rate_hz": 1000,
                "downsample_points": 2048, "step_target_iq": 5.0
            }}
        });
        let reply = server.handle_message(&request.to_string()).unwrap();
        let content = &reply["result"]["structuredContent"];
        assert_eq!(content["stats_basis"], "step_capture");
        let stats = &content["stats"]["g_motor_ctrl.foc[0].i_q"];
        let mut pre_step = Vec::new();
        for row in content["csv"].as_str().unwrap().lines().skip(1) {
            let mut cols = row.split(',');
            let t: f64 = cols.next().unwrap().parse().unwrap();
            let y: f64 = cols.next().unwrap().parse().unwrap();
            if t < 0.0 {
                pre_step.push(y);
            }
        }
        assert_eq!(pre_step.len(), 5, "must include the five pre-step samples");
        let baseline = pre_step.iter().sum::<f64>() / pre_step.len() as f64;
        let reported = stats["initial_value"].as_f64().unwrap();
        assert!(
            (baseline - reported).abs() < 1e-3,
            "reported initial={reported} differs from pre-step average={baseline}"
        );

        // A second capture in the same server must not sample the previous
        // capture's high steady state before the mock plant reset.
        let mut second_request = request;
        second_request["id"] = json!(2);
        let second = server.handle_message(&second_request.to_string()).unwrap();
        let second_stats =
            &second["result"]["structuredContent"]["stats"]["g_motor_ctrl.foc[0].i_q"];
        let second_initial = second_stats["initial_value"].as_f64().unwrap();
        assert!(
            second_initial.abs() < 0.2,
            "second capture sampled stale pre-reset state: {second_initial}"
        );
        let first_overshoot = stats["overshoot_pct"].as_f64().unwrap();
        let second_overshoot = second_stats["overshoot_pct"].as_f64().unwrap();
        assert!(
            (first_overshoot - second_overshoot).abs() < 5.0,
            "repeat capture metrics diverged: first={first_overshoot}, second={second_overshoot}"
        );
    }

    #[test]
    fn mcp_cancelled_capture_stops_and_later_ping_is_answered() {
        use std::sync::mpsc::{Receiver, channel};

        struct ChannelReader {
            rx: Receiver<Vec<u8>>,
            buf: Vec<u8>,
            pos: usize,
        }
        impl std::io::Read for ChannelReader {
            fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
                let available = self.fill_buf()?;
                let n = available.len().min(dst.len());
                dst[..n].copy_from_slice(&available[..n]);
                self.consume(n);
                Ok(n)
            }
        }
        impl std::io::BufRead for ChannelReader {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                if self.pos >= self.buf.len() {
                    self.buf = self.rx.recv().unwrap_or_default();
                    self.pos = 0;
                }
                Ok(&self.buf[self.pos..])
            }
            fn consume(&mut self, amount: usize) {
                self.pos = (self.pos + amount).min(self.buf.len());
            }
        }

        let (tx, rx) = channel::<Vec<u8>>();
        let runner = std::thread::spawn(move || {
            let mut server = McpServer::new(McpServerConfig::default()).unwrap();
            let mut output = Vec::new();
            run_mcp_io(
                &mut server,
                ChannelReader {
                    rx,
                    buf: Vec::new(),
                    pos: 0,
                },
                &mut output,
            )
            .unwrap();
            output
        });
        // The request is parsed and registered as pending by the reader thread;
        // the following cancel targets that real pending id without owning
        // McpServer. The captured request aborts at its first checkpoint.
        tx.send(
            b"{\"jsonrpc\":\"2.0\",\"id\":\"req-abc\",\"method\":\"tools/call\",\"params\":{\"name\":\"capture_waveform_stats\",\"arguments\":{\"variables\":[\"g_motor_ctrl.foc[0].i_q\"],\"duration_ms\":10000,\"poll_rate_hz\":1000}}}\n"
                .to_vec(),
        )
        .unwrap();
        tx.send(
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":\"req-abc\",\"reason\":\"test\"}}\n"
                .to_vec(),
        )
        .unwrap();
        tx.send(b"{\"jsonrpc\":\"2.0\",\"id\":\"ping-100\",\"method\":\"ping\"}\n".to_vec())
            .unwrap();
        drop(tx);
        let output = runner.join().unwrap();
        let text = String::from_utf8(output).unwrap();
        let replies: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 2, "{text}");
        assert_eq!(replies[0]["id"], "req-abc");
        assert!(
            replies[0]["result"]["isError"] == true
                || replies[0]["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("cancelled")),
            "cancelled capture must fail explicitly: {}",
            replies[0]
        );
        assert_eq!(replies[1]["id"], "ping-100");
        assert!(replies[1]["result"].is_object());

        // A pre-recorded cancel for a long export likewise writes no trace file.
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let id = "777".to_string();
        server.begin_request_ids(std::slice::from_ref(&id));
        note_cancel_notification(
            &server.cancellation,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"777"}}"#,
        );
        let path = format!("cancelled_export_{}.pftrace", std::process::id());
        let request = json!({
            "jsonrpc": "2.0", "id": 777, "method": "tools/call",
            "params": {"name": "export_perfetto_trace", "arguments": {"output_path": path, "duration_ms": 5000}}
        });
        let reply = server.handle_message(&request.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(!Path::new(&path).exists());
        server.finish_request_ids(&[id]);

        // Cancellation is checked before a step baseline/plant reset. A
        // pre-cancelled step capture must report that no target-side effect ran.
        let step_id = "55".to_string();
        server.begin_request_ids(std::slice::from_ref(&step_id));
        note_cancel_notification(
            &server.cancellation,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"55"}}"#,
        );
        let step_request = json!({
            "jsonrpc": "2.0", "id": 55, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"], "duration_ms": 20,
                "poll_rate_hz": 1000, "step_target_iq": 5.0, "step_baseline": 2.0
            }}
        });
        let step_reply = server.handle_message(&step_request.to_string()).unwrap();
        assert_eq!(step_reply["result"]["isError"], true, "{step_reply}");
        assert!(
            step_reply["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(
                    |text| text.contains("before any target write or simulated plant reset")
                ),
            "{step_reply}"
        );
        server.finish_request_ids(&[step_id]);

        // A late cancel for an already-finished/ping id is ignored and cannot
        // poison reuse of that id. Nested `_meta.id` is not a request id.
        note_cancel_notification(
            &server.cancellation,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#,
        );
        server.begin_request_ids(&["7".into()]);
        assert!(!server.cancel_requested());
        server.finish_request_ids(&["7".into()]);
        assert_eq!(
            request_id_keys(r#"{"id":1,"params":{"_meta":{"id":2},"nested":{"id":3}}}"#),
            vec!["1".to_string()]
        );
        assert_eq!(
            request_id_keys(r#"{"id":"req-abc","params":{"_meta":{"id":2}}}"#),
            vec!["req-abc".to_string()]
        );
        assert_eq!(
            request_id_keys(
                r#"[{"id":"a"},{"id":2},{"method":"notifications/cancelled","params":{"requestId":"a"}}]"#
            ),
            vec!["a".to_string(), "2".to_string()]
        );
    }

    #[test]
    fn mcp_hardware_read_reconnects_once_but_mock_never_reconnects() {
        struct ReconnectFixture {
            failures_left: usize,
            reconnect_fail: bool,
            reconnect_calls: usize,
        }
        impl TargetTransport for ReconnectFixture {
            fn probe_name(&self) -> String {
                "fixture".into()
            }
            fn target_name(&self) -> String {
                "fixture".into()
            }
            fn swd_speed_khz(&self) -> u32 {
                1000
            }
            fn read_memory_chunk(
                &mut self,
                _chunk: &PlannedReadChunk,
                buf: &mut [u8],
            ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
                if self.failures_left > 0 {
                    self.failures_left -= 1;
                    return Err(swdscope_core::SwdScopeError::Transport(
                        "probe unplugged".into(),
                    ));
                }
                buf.fill(0x5a);
                Ok(())
            }
            fn write_variable(
                &mut self,
                _cmd: &WriteCommand,
                _regions: &[MemoryRegion],
            ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
                Ok(())
            }
            fn reconnect(&mut self) -> std::result::Result<(), swdscope_core::SwdScopeError> {
                self.reconnect_calls += 1;
                if self.reconnect_fail {
                    Err(swdscope_core::SwdScopeError::Transport(
                        "still unplugged".into(),
                    ))
                } else {
                    Ok(())
                }
            }
        }
        let chunk = PlannedReadChunk {
            base_addr: 0,
            byte_len: 4,
            aligned_32: true,
            coalesced: true,
            extractions: Vec::new(),
        };
        let mut buf = [0u8; 4];
        let mut fixture = ReconnectFixture {
            failures_left: 1,
            reconnect_fail: false,
            reconnect_calls: 0,
        };
        McpServer::read_memory_chunk_reconnecting(&mut fixture, false, &chunk, &mut buf).unwrap();
        assert_eq!(fixture.reconnect_calls, 1);
        assert_eq!(buf, [0x5a; 4]);

        let mut mock = ReconnectFixture {
            failures_left: 1,
            reconnect_fail: false,
            reconnect_calls: 0,
        };
        assert!(
            McpServer::read_memory_chunk_reconnecting(&mut mock, true, &chunk, &mut buf).is_err()
        );
        assert_eq!(mock.reconnect_calls, 0);

        let mut failed = ReconnectFixture {
            failures_left: 1,
            reconnect_fail: true,
            reconnect_calls: 0,
        };
        let error = McpServer::read_memory_chunk_reconnecting(&mut failed, false, &chunk, &mut buf)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("automatic hardware reconnect failed"),
            "{error}"
        );
        assert_eq!(failed.reconnect_calls, 1);
        assert_eq!(failed.failures_left, 0);
    }

    #[test]
    fn stdio_mcp_accepts_content_length_after_another_header() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let input = format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let reader = std::io::Cursor::new(input.into_bytes());
        let mut output = Vec::new();
        run_mcp_io(&mut server, reader, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let (headers, body) = text
            .split_once("\r\n\r\n")
            .expect("Content-Length response");
        assert!(headers.to_ascii_lowercase().starts_with("content-length:"));
        let reply: Value = serde_json::from_str(body).unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["serverInfo"]["name"], "swdscope");
    }

    #[test]
    fn user_facing_paths_strip_windows_verbatim_prefix() {
        assert_eq!(
            display_clean_path(Path::new(r"\\?\C:\work\out.pftrace")),
            r"C:\work\out.pftrace"
        );
        assert_eq!(
            display_clean_path(Path::new(r"\\?\UNC\server\share\out.pftrace")),
            r"\\server\share\out.pftrace"
        );
        assert_eq!(
            display_clean_path(Path::new("relative/out.pftrace")),
            "relative/out.pftrace"
        );
    }

    #[test]
    fn read_error_after_step_write_reports_target_may_have_changed() {
        let error = capture_read_error(
            "SWD timeout",
            false,
            true,
            Some("g_motor_ctrl.foc[0].target_iq"),
        )
        .to_string();
        assert!(error.contains("may remain at the new value"));
        assert!(error.contains("g_motor_ctrl.foc[0].target_iq"));
        let baseline = capture_read_error(
            "SWD timeout",
            true,
            false,
            Some("g_motor_ctrl.foc[0].target_iq"),
        )
        .to_string();
        assert!(baseline.contains("may remain at the baseline value"));
        let plain = capture_read_error("SWD timeout", false, false, None).to_string();
        assert_eq!(plain, "SWD timeout");
    }

    #[test]
    fn config_memory_regions_survive_mock_elf_reload() {
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/mock_foc_motor/foc_motor.elf");
        let mut server = McpServer::new(McpServerConfig {
            elf_path: Some(elf.clone()),
            memory_regions: vec![MemoryRegion {
                name: "DENY_SRAM_BASE".into(),
                start: 0x2000_0000,
                end: 0x2000_0010,
                kind: swdscope_core::MemoryRegionKind::Peripheral,
                writable: true,
            }],
            ..Default::default()
        })
        .unwrap();
        let capture = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"], "duration_ms": 30, "poll_rate_hz": 1000
            }}
        });
        let before = server.handle_message(&capture.to_string()).unwrap();
        assert_eq!(before["result"]["isError"], true, "{before}");
        let reload = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "list_firmware_symbols", "arguments": {
                "elf_path": elf.to_string_lossy(), "limit": 5
            }}
        });
        let reloaded = server.handle_message(&reload.to_string()).unwrap();
        assert_ne!(reloaded["result"]["isError"], true, "{reloaded}");
        let after = server.handle_message(&capture.to_string()).unwrap();
        assert_eq!(
            after["result"]["isError"], true,
            "project Peripheral deny-list must still apply after ELF reload: {after}"
        );
        assert!(
            after["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("refusing capture")
        );
    }

    #[test]
    fn mcp_mock_export_can_repeat_on_cumulative_aux_clock() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let dir_name = format!(
            "mcp_repeat_export_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::fs::create_dir(&dir_name).unwrap();
        for (idx, duration_ms) in [30u64, 30, 60].into_iter().enumerate() {
            let name = format!("{dir_name}/trace_{idx}.pftrace");
            let req = json!({
                "jsonrpc": "2.0", "id": idx + 1, "method": "tools/call",
                "params": {"name": "export_perfetto_trace", "arguments": {
                    "output_path": name, "duration_ms": duration_ms
                }}
            });
            let reply = server.handle_message(&req.to_string()).unwrap();
            assert_ne!(reply["result"]["isError"], true, "export #{idx}: {reply}");
            let payload = &reply["result"]["structuredContent"];
            assert!(payload["event_count"].as_u64().unwrap() > 0);
            let out = PathBuf::from(payload["output_path"].as_str().unwrap());
            let _ = std::fs::remove_file(out);
        }
        let _ = std::fs::remove_dir(dir_name);
    }

    #[test]
    fn mcp_jsonrpc_batch_supports_old_protocol_clients() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let init = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            )
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        let reply = server
            .handle_message(
                r#"[
                    {"jsonrpc":"2.0","id":10,"method":"ping"},
                    {"jsonrpc":"2.0","method":"notifications/initialized"},
                    {"jsonrpc":"2.0","id":11,"method":"ping"}
                ]"#,
            )
            .unwrap();
        let array = reply.as_array().expect("batch response must be an array");
        assert_eq!(array.len(), 2);
        assert_eq!(array[0]["id"], 10);
        assert_eq!(array[1]["id"], 11);
        assert!(
            server
                .handle_message(r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#)
                .is_none(),
            "all-notification batch must not produce a response"
        );
        let empty = server.handle_message("[]").unwrap();
        assert_eq!(empty["error"]["code"], -32600);
    }

    #[test]
    fn mcp_listing_same_elf_preserves_tuned_mock_state() {
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/mock_foc_motor/foc_motor.elf");
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let list_req = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "list_firmware_symbols", "arguments": {
                "elf_path": elf.to_string_lossy(), "filter": "iq_pid.kp", "limit": 4
            }}
        });
        let first = server.handle_message(&list_req.to_string()).unwrap();
        assert_ne!(first["result"]["isError"], true, "{first}");
        let write_req = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "write_variable", "arguments": {
                "canonical_path": "g_motor_ctrl.iq_pid.kp", "value": 2.5
            }}
        });
        let written = server.handle_message(&write_req.to_string()).unwrap();
        assert_ne!(written["result"]["isError"], true, "{written}");
        // Clients commonly include the same ELF path on every call. That must be a
        // read-only query, not a hidden Mock transport reset.
        let second = server.handle_message(&list_req.to_string()).unwrap();
        assert_ne!(second["result"]["isError"], true, "{second}");
        let capture = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.iq_pid.kp"], "duration_ms": 20, "poll_rate_hz": 1000
            }}
        });
        let captured = server.handle_message(&capture.to_string()).unwrap();
        assert_ne!(captured["result"]["isError"], true, "{captured}");
        let mean =
            captured["result"]["structuredContent"]["stats"]["g_motor_ctrl.iq_pid.kp"]["mean"]
                .as_f64()
                .unwrap();
        assert!(
            (mean - 2.5).abs() < 1e-6,
            "tuned gain was reset: mean={mean}"
        );
    }

    #[test]
    fn mcp_enforces_project_tuning_envelope() {
        let mut tune_ranges = HashMap::new();
        tune_ranges.insert("g_motor_ctrl.iq_pid.kp".to_string(), (0.05, 6.0));
        let mut server = McpServer::new(McpServerConfig {
            tune_ranges,
            ..Default::default()
        })
        .unwrap();
        let too_large = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":100.0}}}"#,
            )
            .unwrap();
        assert_eq!(too_large["result"]["isError"], true, "{too_large}");
        assert!(
            too_large["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("outside the project tuning range")
        );
        let allowed = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":5.0}}}"#,
            )
            .unwrap();
        assert_ne!(allowed["result"]["isError"], true, "{allowed}");
    }

    #[test]
    fn mcp_refuses_inexact_64_bit_json_integers() {
        assert!(json_engineering_value(&json!(1_u64 << 53), ScalarSpec::U64).is_ok());
        let err = json_engineering_value(&json!((1_u64 << 53) + 1), ScalarSpec::U64)
            .expect_err("2^53+1 must not silently round");
        assert!(err.to_string().contains("exceeds the exact JSON/f64 range"));
        let err = json_engineering_value(&json!(-((1_i64 << 53) + 1)), ScalarSpec::I64)
            .expect_err("negative inexact i64 must be rejected");
        assert!(err.to_string().contains("exceeds the exact JSON/f64 range"));
        assert!(json_engineering_value(&json!((1_i64 << 53) + 1), ScalarSpec::U32).is_ok());
        for raw in [
            "9007199254740993.0",
            "10000000000000001e0",
            "9007199254740993e0",
            "9007199254740992.0",
            "9007199254740991.0",
            "4503599627370495.0",
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            let err = json_engineering_value(&value, ScalarSpec::U64)
                .expect_err("float-form values at/above the exact boundary must be rejected");
            assert!(
                err.to_string().contains("exceeds the exact JSON/f64 range"),
                "{raw}: {err}"
            );
        }
        assert!(json_engineering_value(&json!(5.0), ScalarSpec::U64).is_ok());
    }

    #[test]
    fn mcp_mock_step_cannot_bypass_target_envelope_with_explicit_variable() {
        let mut tune_ranges = HashMap::new();
        tune_ranges.insert("g_motor_ctrl.foc[0].target_iq".to_string(), (0.0, 8.0));
        let mut server = McpServer::new(McpServerConfig {
            tune_ranges,
            ..Default::default()
        })
        .unwrap();
        let bypass = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":20,"step_target_iq":100.0,"step_variable":"g_motor_ctrl.foc[0].i_q"}}}"#,
            )
            .unwrap();
        assert_eq!(bypass["result"]["isError"], true, "{bypass}");
        assert!(
            bypass["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("not supported in Mock mode")
        );
        let out_of_range = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":20,"step_target_iq":100.0,"step_variable":"g_motor_ctrl.foc[0].target_iq"}}}"#,
            )
            .unwrap();
        assert_eq!(out_of_range["result"]["isError"], true, "{out_of_range}");
        assert!(
            out_of_range["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("outside the project tuning range")
        );
        let allowed = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":20,"poll_rate_hz":1000,"step_target_iq":5.0}}}"#,
            )
            .unwrap();
        assert_ne!(allowed["result"]["isError"], true, "{allowed}");
        assert_eq!(allowed["result"]["structuredContent"]["step_applied"], true);
    }

    #[test]
    fn mcp_batch_budgets_reject_amplification_before_execution() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let oversized: Vec<Value> = (0..=MAX_BATCH_ITEMS)
            .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "ping"}))
            .collect();
        let reply = server
            .handle_message(&Value::Array(oversized).to_string())
            .unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("maximum 64")
        );

        let too_many_tools: Vec<Value> = (0..=MAX_BATCH_TOOL_CALLS)
            .map(|i| {
                json!({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                "params": {"name": "write_variable", "arguments": {
                    "canonical_path": "g_motor_ctrl.iq_pid.kp", "value": 3.0
                }}})
            })
            .collect();
        let reply = server
            .handle_message(&Value::Array(too_many_tools).to_string())
            .unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("tool calls")
        );

        let variables: Vec<String> = (0..MAX_CAPTURE_VARIABLES)
            .map(|i| format!("g_motor_ctrl.variable_{i}"))
            .collect();
        let capture_batch: Vec<Value> = (0..4)
            .map(|i| {
                json!({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                "params": {"name": "capture_waveform_stats", "arguments": {
                    "variables": variables, "duration_ms": 1000, "poll_rate_hz": 20000
                }}})
            })
            .collect();
        let reply = server
            .handle_message(&Value::Array(capture_batch).to_string())
            .unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("capture workload")
        );

        let export_batch: Vec<Value> = (0..3)
            .map(|i| {
                json!({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                "params": {"name": "export_perfetto_trace", "arguments": {
                    "output_path": format!("never_created_{i}.pftrace"), "duration_ms": 10
                }}})
            })
            .collect();
        let reply = server
            .handle_message(&Value::Array(export_batch).to_string())
            .unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("export workload")
        );
        for i in 0..3 {
            assert!(!Path::new(&format!("never_created_{i}.pftrace")).exists());
        }
    }

    #[test]
    fn mcp_variable_count_is_checked_before_deduplication() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "capture_waveform_stats", "arguments": {
            "variables": vec!["g_motor_ctrl.foc[0].i_q"; MAX_CAPTURE_VARIABLES + 1],
            "duration_ms": 20
        }}});
        let reply = server.handle_message(&request.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("too many variables"), "{text}");
        assert!(!text.contains("duplicate variable"), "{text}");

        let request = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "capture_waveform_stats", "arguments": {
            "variables": vec!["g_motor_ctrl.foc[0].i_q"; 2],
            "duration_ms": 20
        }}});
        let reply = server.handle_message(&request.to_string()).unwrap();
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("duplicate variable")
        );
    }

    #[test]
    fn mcp_trigger_rejects_positional_arrays_and_non_object_params() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let arrays = [
            json!([]),
            json!(["auto"]),
            json!(["rising", 4.5, 0.05, 0.2, 0.2, 0.5, "either", "auto", 0.2]),
        ];
        for (i, trigger) in arrays.iter().enumerate() {
            let request = json!({"jsonrpc": "2.0", "id": i, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].i_q"],
                "duration_ms": 20, "step_target_iq": 5.0, "trigger": trigger
            }}});
            let reply = server.handle_message(&request.to_string()).unwrap();
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert!(
                reply["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("must be a JSON object"),
                "{reply}"
            );
        }
        for bad in [
            r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/list","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"initialize","params":{"protocolVersion":5}}"#,
        ] {
            let reply = server.handle_message(bad).unwrap();
            assert_eq!(reply["error"]["code"], -32602, "{bad}: {reply}");
        }
    }

    #[test]
    fn mcp_notifications_never_reply_and_never_run_tools() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        for notification in [
            r#"{"jsonrpc":"1.0","method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":6.0}}}"#,
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":6.0}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
        ] {
            assert!(
                server.handle_message(notification).is_none(),
                "{notification}"
            );
        }
        let batch = r#"[{"jsonrpc":"2.0","method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":6.0}}},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#;
        assert!(
            server.handle_message(batch).is_none(),
            "all-notification batch"
        );
        // A buggy pre-fix notification would have written 6.0; verify the processable write
        // is still independent and valid, and more importantly that no reply was generated.
        let reply = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.iq_pid.kp","value":3.0}}}"#,
            )
            .unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
    }

    #[test]
    fn mcp_enum_write_rejects_undeclared_integer_values() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let bad = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.state","value":99}}}"#,
            )
            .unwrap();
        assert_eq!(bad["result"]["isError"], true, "{bad}");
        let text = bad["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("not a declared enum variant"), "{text}");
        assert!(text.contains("MOTOR_IDLE=0"), "{text}");
        let good = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"write_variable","arguments":{"canonical_path":"g_motor_ctrl.state","value":2}}}"#,
            )
            .unwrap();
        assert_ne!(good["result"]["isError"], true, "{good}");
        assert_eq!(good["result"]["structuredContent"]["verified"], true);
    }

    #[test]
    fn mcp_accepts_whole_float_integer_arguments() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let list = server
            .handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_firmware_symbols","arguments":{"limit":5.0}}}"#)
            .unwrap();
        assert_ne!(list["result"]["isError"], true, "{list}");
        let capture = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":20.0,"poll_rate_hz":1000.0,"downsample_points":32.0,"step_target_iq":5.0,"trigger":{"mode":"auto","level":0.0,"window_seconds":0.02,"auto_timeout_ms":150.0}}}}"#,
            )
            .unwrap();
        assert_ne!(capture["result"]["isError"], true, "{capture}");
        assert_eq!(
            capture["result"]["structuredContent"]["poll_rate_hz"],
            1000.0
        );
        let fractional = server
            .handle_message(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":20.5}}}"#)
            .unwrap();
        assert_eq!(fractional["result"]["isError"], true, "{fractional}");
    }

    #[test]
    fn mcp_stdio_survives_bom_bad_ndjson_and_invalid_utf8() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let mut input = Vec::new();
        input.extend_from_slice(
            b"\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
        );
        input.extend_from_slice(b"\"http://x\"\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\xff}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        let reader = std::io::Cursor::new(input);
        let mut writer = Vec::new();
        run_mcp_io(&mut server, reader, &mut writer).expect("malformed messages must not kill MCP");
        let text = String::from_utf8(writer).unwrap();
        let replies: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each output line is JSON"))
            .collect();
        assert_eq!(replies.len(), 4, "{text}");
        assert_eq!(replies[0]["id"], 1, "{}", replies[0]);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
        // A syntactically valid JSON string with no request object is an Invalid Request
        // (not a framing header and not a parse error).
        assert_eq!(replies[1]["error"]["code"], -32600, "{}", replies[1]);
        assert_eq!(replies[2]["error"]["code"], -32700, "{}", replies[2]);
        assert_eq!(replies[3]["id"], 2, "{}", replies[3]);
        assert!(replies[3]["result"].is_object(), "{}", replies[3]);
    }

    #[test]
    fn mcp_mock_step_honors_nonzero_baseline_inside_envelope() {
        let mut tune_ranges = HashMap::new();
        tune_ranges.insert("g_motor_ctrl.foc[0].target_iq".to_string(), (1.0, 8.0));
        let mut server = McpServer::new(McpServerConfig {
            tune_ranges,
            ..Default::default()
        })
        .unwrap();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "capture_waveform_stats", "arguments": {
            "variables": ["g_motor_ctrl.foc[0].target_iq", "g_motor_ctrl.foc[0].i_q"],
            "duration_ms": 120, "poll_rate_hz": 1000, "downsample_points": 2048,
            "step_target_iq": 5.0, "step_baseline": 1.0
        }}});
        let reply = server.handle_message(&request.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let content = &reply["result"]["structuredContent"];
        assert_eq!(content["step_applied"], true);
        assert_eq!(content["samples_captured"], 125);
        assert_eq!(content["prestep_samples"], 5);
        assert!((content["actual_duration_ms"].as_f64().unwrap() - 125.0).abs() < 1e-6);
        let mut pre_targets = Vec::new();
        let mut post_targets = Vec::new();
        let mut pre_currents = Vec::new();
        for row in content["csv"].as_str().unwrap().lines().skip(1) {
            let mut cols = row.split(',');
            let t: f64 = cols.next().unwrap().parse().unwrap();
            let target: f64 = cols.next().unwrap().parse().unwrap();
            let measured_current: f64 = cols.next().unwrap().parse().unwrap();
            if t < 0.0 {
                pre_targets.push(target);
                pre_currents.push(measured_current);
            } else {
                post_targets.push(target);
            }
        }
        assert!(!pre_targets.is_empty() && !post_targets.is_empty());
        assert!(
            pre_targets.iter().all(|v| (*v - 1.0).abs() < 1e-6),
            "pre-step target must be the requested baseline: {pre_targets:?}"
        );
        assert_eq!(pre_currents.len(), PRE_STEP_SAMPLES);
        assert!(
            pre_currents.iter().all(|v| (*v - 1.0).abs() < 0.25),
            "pre-step physical current i_q must start near the requested baseline, not 0: {pre_currents:?}"
        );
        assert!(
            post_targets.iter().all(|v| (*v - 5.0).abs() < 1e-6),
            "post-step target must be the step value: {post_targets:?}"
        );
        // Omitting step_baseline defaults to 0.0, which is outside this project's envelope.
        let missing_baseline = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"capture_waveform_stats","arguments":{"variables":["g_motor_ctrl.foc[0].i_q"],"duration_ms":20,"step_target_iq":5.0}}}"#,
            )
            .unwrap();
        assert_eq!(
            missing_baseline["result"]["isError"], true,
            "{missing_baseline}"
        );
        assert!(
            missing_baseline["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("outside the project tuning range")
        );
    }

    #[test]
    fn mcp_secure_output_create_and_rollback_use_exclusive_file() {
        let dir_name = format!(
            "mcp_secure_output_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::fs::create_dir(&dir_name).unwrap();
        let path = format!("{dir_name}/artifact.pftrace");
        assert!(validate_safe_pftrace_path(&format!("{path}/")).is_err());
        assert!(validate_safe_pftrace_path(&format!("{path}\\")).is_err());

        let output = create_pftrace_output_file(&path).unwrap();
        assert!(Path::new(&path).is_file());
        drop(output); // uncommitted handle is a rollback
        assert!(
            !Path::new(&path).exists(),
            "uncommitted output must be removed"
        );

        let mut output = create_pftrace_output_file(&path).unwrap();
        output
            .file
            .as_mut()
            .unwrap()
            .write_all(b"partial trace payload")
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "new trace files must be private on Unix");
        }
        output.commit();
        assert_eq!(std::fs::read(&path).unwrap(), b"partial trace payload");
        let duplicate = create_pftrace_output_file(&path)
            .err()
            .expect("existing file must not be overwritten");
        assert!(
            duplicate
                .to_string()
                .contains("existing files are not overwritten"),
            "{duplicate}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"partial trace payload");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir_name);
    }

    #[cfg(windows)]
    #[test]
    fn mcp_secure_output_rejects_junction_parent_without_following_it() {
        let base = format!(
            "mcp_secure_junction_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let target = format!("{base}_target");
        let link = format!("{base}_link");
        std::fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", &link, &target])
            .status();
        if !status.is_ok_and(|s| s.success()) {
            let _ = std::fs::remove_dir(&target);
            return; // restricted environment without junction creation permission
        }
        let output = create_pftrace_output_file(&format!("{link}/escaped.pftrace"));
        assert!(output.is_err(), "junction parent must be rejected");
        assert!(!Path::new(&target).join("escaped.pftrace").exists());
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir(&target);
    }

    fn scalar_mean_via_capture(server: &mut McpServer, path: &str) -> f64 {
        let request = json!({
            "jsonrpc": "2.0", "id": 9001, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": [path], "duration_ms": 10, "poll_rate_hz": 1000,
                "downsample_points": 8
            }}
        });
        let reply = server.handle_message(&request.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        reply["result"]["structuredContent"]["stats"][path]["mean"]
            .as_f64()
            .expect("captured numeric mean")
    }

    #[test]
    fn mcp_response_budget_rejects_batch_before_any_write_or_export() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let kp_path = "g_motor_ctrl.iq_pid.kp";
        let initial_kp = scalar_mean_via_capture(&mut server, kp_path);
        assert!((initial_kp - 1.8).abs() < 1e-3, "{initial_kp}");
        let variables: Vec<String> = server
            .symbol_table
            .filter_scalars("", MAX_SYMBOL_LIMIT)
            .into_iter()
            .map(|v| v.canonical_path)
            .take(MAX_CAPTURE_VARIABLES)
            .collect();
        assert!(
            variables.len() >= 16,
            "expected a rich built-in symbol table"
        );
        let capture_args = json!({
            "variables": variables, "duration_ms": 102, "poll_rate_hz": 20_000,
            "downsample_points": 2048
        });
        assert!(estimate_capture_payload_json_bound(&capture_args).is_some());
        // One large but legal capture (~2 MiB actual response) must remain usable.
        let single = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": capture_args}
        });
        let single_estimate = server.estimate_item_response_bytes(&single);
        assert!(
            single_estimate <= MAX_RPC_RESPONSE_BYTES,
            "legal single capture overestimated: {single_estimate}"
        );
        let single_reply = server.handle_message(&single.to_string()).unwrap();
        assert_ne!(
            single_reply["result"]["isError"],
            true,
            "legal single capture was rejected: {}",
            truncate_utf8_bytes(&single_reply.to_string(), 1024)
        );
        let single_response_bytes = encoded_json_len(&single_reply);
        assert!(single_response_bytes > 1_000_000, "{single_response_bytes}");
        assert!(single_response_bytes <= MAX_RPC_RESPONSE_BYTES);
        assert!(
            single_response_bytes <= single_estimate,
            "response bound underestimated actual: {single_response_bytes} > {single_estimate}"
        );

        let mut capture_batch: Vec<Value> = (0..8)
            .map(|i| {
                json!({
                    "jsonrpc": "2.0", "id": 10 + i, "method": "tools/call",
                    "params": {"name": "capture_waveform_stats", "arguments": capture_args}
                })
            })
            .collect();
        let mut write_then_captures = vec![json!({
            "jsonrpc": "2.0", "id": 100, "method": "tools/call",
            "params": {"name": "write_variable", "arguments": {
                "canonical_path": kp_path, "value": 4.75
            }}
        })];
        write_then_captures.append(&mut capture_batch);
        let estimated: usize = write_then_captures
            .iter()
            .map(|item| server.estimate_item_response_bytes(item))
            .sum();
        assert!(estimated > MAX_RPC_RESPONSE_BYTES, "{estimated}");
        let rejected = server
            .handle_message(&Value::Array(write_then_captures).to_string())
            .unwrap();
        let rejected_batch = rejected.as_array().expect("per-item batch errors");
        assert_eq!(rejected_batch.len(), 9);
        assert_eq!(rejected_batch[0]["id"], 100);
        assert!(rejected_batch.iter().all(|r| {
            r["error"]["code"] == -32603
                && r["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("batch rejected before execution")
        }));
        assert!(encoded_json_len(&rejected) <= MAX_RPC_RESPONSE_BYTES);
        let after_write_batch = scalar_mean_via_capture(&mut server, kp_path);
        assert!(
            (after_write_batch - initial_kp).abs() < 1e-6,
            "oversized batch must not write kp: {initial_kp} -> {after_write_batch}"
        );

        // The same preflight must also prevent an export from landing before rejection.
        let export_path = format!("mcp_budget_never_{}.pftrace", std::process::id());
        let _ = std::fs::remove_file(&export_path);
        let mut export_batch = vec![json!({
            "jsonrpc": "2.0", "id": 200, "method": "tools/call",
            "params": {"name": "export_perfetto_trace", "arguments": {
                "output_path": export_path, "duration_ms": 10
            }}
        })];
        export_batch.extend((0..8).map(|i| {
            json!({
                "jsonrpc": "2.0", "id": 210 + i, "method": "tools/call",
                "params": {"name": "capture_waveform_stats", "arguments": {
                    "variables": (0..10).map(|j| format!("mcp.budget.var_{j}")).collect::<Vec<_>>(),
                    "duration_ms": 102, "poll_rate_hz": 20_000, "downsample_points": 2048
                }}
            })
        }));
        let estimated_export: usize = export_batch
            .iter()
            .map(|item| server.estimate_item_response_bytes(item))
            .sum();
        assert!(
            estimated_export > MAX_RPC_RESPONSE_BYTES,
            "{estimated_export}"
        );
        let rejected_export = server
            .handle_message(&Value::Array(export_batch).to_string())
            .unwrap();
        assert_eq!(
            rejected_export.as_array().map(|r| r.len()),
            Some(9),
            "{}",
            truncate_utf8_bytes(&rejected_export.to_string(), 1024)
        );
        assert_eq!(rejected_export[0]["id"], 200);
        assert!(
            !Path::new(&export_path).exists(),
            "oversized batch must not create an export file"
        );
    }

    #[test]
    fn mcp_single_response_errors_are_bounded_and_echoes_truncated() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let kp_path = "g_motor_ctrl.iq_pid.kp";
        let initial_kp = scalar_mean_via_capture(&mut server, kp_path);
        // A write whose response bound alone exceeds 16 MiB is refused before the write.
        let huge_path = format!("g_motor_ctrl.iq_pid.kp_{}", "x".repeat(4 * 1024 * 1024));
        let big_write = json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "write_variable", "arguments": {
                "canonical_path": huge_path, "value": 4.75
            }}
        });
        let big_raw = big_write.to_string();
        assert!(big_raw.len() < MAX_RPC_RESPONSE_BYTES);
        let reply = server.handle_message(&big_raw).unwrap();
        assert_eq!(reply["error"]["code"], -32603, "{reply}");
        assert_eq!(reply["id"], 5);
        assert!(encoded_json_len(&reply) <= MAX_RPC_RESPONSE_BYTES);
        let unchanged = scalar_mean_via_capture(&mut server, kp_path);
        assert!((unchanged - initial_kp).abs() < 1e-6);

        let huge_name = "z".repeat(2048);
        let unknown_tool = json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": {"name": huge_name, "arguments": {}}
        });
        let reply = server.handle_message(&unknown_tool.to_string()).unwrap();
        let message = reply["error"]["message"].as_str().unwrap();
        assert_eq!(reply["error"]["code"], -32602);
        assert!(message.len() <= "Unknown tool: ".len() + MAX_ERROR_ECHO_BYTES);
        assert!(!message.contains(&huge_name));

        let mut bad_args = serde_json::Map::new();
        bad_args.insert("canonical_path".into(), json!(kp_path));
        bad_args.insert("value".into(), json!(1.8));
        bad_args.insert(huge_name.clone(), json!(1));
        let mut tool_params = serde_json::Map::new();
        tool_params.insert("name".into(), json!("write_variable"));
        tool_params.insert("arguments".into(), Value::Object(bad_args));
        let unknown_key = json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": tool_params
        });
        let reply = server.handle_message(&unknown_key.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let marker = "unknown argument '";
        let start = text.find(marker).expect("unknown-key error text") + marker.len();
        let echoed = &text[start..];
        let end = echoed.find('\'').expect("closing quote");
        assert!(end <= MAX_ERROR_ECHO_BYTES, "echoed {end} bytes");
        assert!(!text.contains(&huge_name));
        assert!(text.len() <= MAX_ERROR_MESSAGE_BYTES);
    }

    #[test]
    fn mcp_batch_elf_reload_budget_rejects_before_writes_or_parses() {
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/mock_foc_motor/foc_motor.elf");
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let kp_path = "g_motor_ctrl.iq_pid.kp";
        let initial_kp = scalar_mean_via_capture(&mut server, kp_path);
        let mut batch = vec![json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "write_variable", "arguments": {
                "canonical_path": kp_path, "value": 4.75
            }}
        })];
        batch.extend((0..3).map(|i| {
            json!({
                "jsonrpc": "2.0", "id": 10 + i, "method": "tools/call",
                "params": {"name": "list_firmware_symbols", "arguments": {
                    "elf_path": elf.to_string_lossy(), "limit": 5
                }}
            })
        }));
        let reply = server
            .handle_message(&Value::Array(batch).to_string())
            .unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ELF reload budget"),
            "{reply}"
        );
        assert_eq!(server.elf_parse_count, 0);
        let unchanged = scalar_mean_via_capture(&mut server, kp_path);
        assert!((unchanged - initial_kp).abs() < 1e-6);

        // Two files individually under 256 MiB still exceed the aggregate byte budget.
        let dir = format!("mcp_elf_budget_{}", std::process::id());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let first = format!("{dir}/first.elf");
        let second = format!("{dir}/second.elf");
        for path in [&first, &second] {
            let file = std::fs::File::create(path).unwrap();
            file.set_len(130 * 1024 * 1024).unwrap();
        }
        let byte_batch = json!([
            {"jsonrpc": "2.0", "id": 21, "method": "tools/call",
             "params": {"name": "list_firmware_symbols", "arguments": {"elf_path": first}}},
            {"jsonrpc": "2.0", "id": 22, "method": "tools/call",
             "params": {"name": "list_firmware_symbols", "arguments": {"elf_path": second}}}
        ]);
        let reply = server.handle_message(&byte_batch.to_string()).unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ELF reload budget"),
            "{reply}"
        );
        assert_eq!(server.elf_parse_count, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_listing_unchanged_elf_skips_reparse_and_mock_switch_keeps_regions() {
        use swdscope_core::MemoryRegionKind;
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/mock_foc_motor/foc_motor.elf");
        let table = MockFocMotorTarget::build_symbol_table();
        let kp = table.resolve_path("g_motor_ctrl.iq_pid.kp").unwrap();
        let deny = MemoryRegion {
            name: "project denies kp writes".into(),
            start: kp.address,
            end: kp.address + kp.value_type.byte_size() as u64,
            kind: MemoryRegionKind::Sram,
            writable: false,
        };
        let sram = MemoryRegion {
            name: "project sram".into(),
            start: 0x2000_0000,
            end: 0x4000_0000,
            kind: MemoryRegionKind::Sram,
            writable: true,
        };
        let mut server = McpServer::new(McpServerConfig {
            memory_regions: vec![sram, deny],
            ..Default::default()
        })
        .unwrap();
        let list_elf = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "list_firmware_symbols", "arguments": {
                "elf_path": elf.to_string_lossy(), "filter": "iq_pid.kp", "limit": 4
            }}
        })
        .to_string();
        let first = server.handle_message(&list_elf).unwrap();
        assert_ne!(first["result"]["isError"], true, "{first}");
        assert_eq!(server.elf_parse_count, 1);
        let second = server.handle_message(&list_elf).unwrap();
        assert_ne!(second["result"]["isError"], true, "{second}");
        assert_eq!(
            server.elf_parse_count, 1,
            "unchanged ELF content must not be reparsed"
        );

        let write = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "write_variable", "arguments": {
                "canonical_path": "g_motor_ctrl.iq_pid.kp", "value": 2.5
            }}
        })
        .to_string();
        let denied = server.handle_message(&write).unwrap();
        assert_eq!(denied["result"]["isError"], true, "{denied}");
        assert!(
            denied["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("read-only memory region"),
            "{denied}"
        );

        // Switching an ELF-loaded Mock back to built-in "mock" rebuilds the symbol table and
        // transport; the project's explicit memory map (deny-list) must be reapplied.
        let to_mock = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "list_firmware_symbols", "arguments": {
                "elf_path": "mock", "filter": "iq_pid.kp", "limit": 4
            }}
        });
        let switched = server.handle_message(&to_mock.to_string()).unwrap();
        assert_ne!(switched["result"]["isError"], true, "{switched}");
        assert!(
            server
                .symbol_table
                .memory_regions
                .iter()
                .any(|r| r.name == "project denies kp writes")
        );
        let denied_again = server.handle_message(&write).unwrap();
        assert_eq!(denied_again["result"]["isError"], true, "{denied_again}");
        assert!(
            denied_again["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("read-only memory region"),
            "{denied_again}"
        );
    }

    #[test]
    fn mcp_rtt_startup_disables_missing_symbol_and_export_fails_closed() {
        let empty = SymbolTable::default();
        let (enabled, addr, reason) = resolve_rtt_startup(&empty, true).unwrap();
        assert!(
            !enabled,
            "missing _SEGGER_RTT must never enable hardware RTT"
        );
        assert_eq!(addr, None);
        let reason = reason.expect("disabled reason must be recorded");
        assert!(reason.contains("_SEGGER_RTT"), "{reason}");
        assert!(reason.contains("does not declare"), "{reason}");
        assert!(
            reason.contains("refuses to scan unverified RAM"),
            "{reason}"
        );
        let (enabled, addr, disabled_by_config) = resolve_rtt_startup(&empty, false).unwrap();
        assert!(!enabled);
        assert_eq!(addr, None);
        assert!(
            disabled_by_config
                .unwrap()
                .contains("disabled by configuration")
        );

        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        server.rtt_disabled_reason = Some(reason);
        let path = format!("mcp_rtt_must_not_exist_{}.pftrace", std::process::id());
        let _ = std::fs::remove_file(&path);
        let export = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "export_perfetto_trace", "arguments": {
                "output_path": path, "duration_ms": 10
            }}
        });
        let reply = server.handle_message(&export.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("cannot export Perfetto trace"), "{text}");
        assert!(text.contains("_SEGGER_RTT"), "{text}");
        assert!(
            text.contains("Capture and RAM tuning remain available"),
            "{text}"
        );
        assert!(!Path::new(&path).exists());
    }

    #[test]
    fn capture_cell_estimate_matches_separate_trigger_ceilings() {
        let base = json!({
            "variables": ["g_motor_ctrl.foc[0].i_q"],
            "duration_ms": 10, "poll_rate_hz": 1000,
            "trigger": {"window_seconds": 0.005, "pre_trigger_ratio": 0.5}
        });
        // requested=10; prefill=ceil(2.5)+2=5; post=ceil(2.5)+2=5; +4 => max_steps=24.
        assert_eq!(estimate_capture_cells(&base), 24);
        let with_step = json!({
            "variables": ["g_motor_ctrl.foc[0].i_q"],
            "duration_ms": 10, "poll_rate_hz": 1000,
            "trigger": {"window_seconds": 0.005, "pre_trigger_ratio": 0.5},
            "step_target_iq": 5.0
        });
        assert_eq!(
            estimate_capture_cells(&with_step),
            24 + PRE_STEP_SAMPLES as u64
        );
    }

    #[test]
    fn output_path_rejects_windows_device_spaces_and_trailing_dot_segments() {
        for bad in [
            "CON .pftrace",
            "NUL .pftrace",
            "COM1 .pftrace",
            "LPT9..pftrace",
            "x.pftrace/.",
            "x.pftrace\\.",
            "dir/./x.pftrace",
            "dir//x.pftrace",
        ] {
            assert!(
                parse_safe_pftrace_relative(bad).is_err(),
                "unsafe path accepted: {bad}"
            );
            assert!(validate_safe_pftrace_path(bad).is_err(), "{bad}");
        }
        assert!(parse_safe_pftrace_relative("./safe.pftrace").is_ok());
        assert!(parse_safe_pftrace_relative("dir/safe.pftrace").is_ok());
    }

    #[test]
    fn mcp_stdio_strictly_rejects_invalid_utf8_inside_json_strings() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let mut input = Vec::new();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"\xff\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        let mut writer = Vec::new();
        run_mcp_io(&mut server, std::io::Cursor::new(input), &mut writer).unwrap();
        let text = String::from_utf8(writer).unwrap();
        let replies: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 2, "{text}");
        assert_eq!(replies[0]["error"]["code"], -32700, "{}", replies[0]);
        assert_eq!(replies[0]["id"], Value::Null, "{}", replies[0]);
        assert!(
            replies[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not valid UTF-8"),
            "{}",
            replies[0]
        );
        assert_eq!(replies[1]["id"], 2);
        assert!(replies[1]["result"].is_object());

        // The same strict decoding applies to Content-Length framed bodies, and the stream
        // remains usable for the next valid framed message.
        let invalid = b"{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"\xff\"}";
        let valid = b"{\"jsonrpc\":\"2.0\",\"id\":22,\"method\":\"ping\"}";
        let mut framed = Vec::new();
        framed.extend_from_slice(format!("Content-Length: {}\r\n\r\n", invalid.len()).as_bytes());
        framed.extend_from_slice(invalid);
        framed.extend_from_slice(format!("Content-Length: {}\r\n\r\n", valid.len()).as_bytes());
        framed.extend_from_slice(valid);
        let mut writer = Vec::new();
        run_mcp_io(&mut server, std::io::Cursor::new(framed), &mut writer).unwrap();
        let mut decoded_frames = Vec::new();
        let mut remaining = writer.as_slice();
        while !remaining.is_empty() {
            let header_end = remaining
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("framed header terminator");
            let header = std::str::from_utf8(&remaining[..header_end]).unwrap();
            assert!(header.starts_with("Content-Length: "), "{header}");
            let len: usize = header["Content-Length: ".len()..].parse().unwrap();
            let body_start = header_end + 4;
            let body = &remaining[body_start..body_start + len];
            decoded_frames.push(serde_json::from_slice::<Value>(body).unwrap());
            remaining = &remaining[body_start + len..];
        }
        assert_eq!(decoded_frames.len(), 2);
        let first = &decoded_frames[0];
        let second = &decoded_frames[1];
        assert_eq!(first["error"]["code"], -32700, "{first}");
        assert!(
            first["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not valid UTF-8"),
            "{first}"
        );
        assert_eq!(second["id"], 22);
        assert!(second["result"].is_object());
    }

    struct AckFailingTransport {
        inner: MockFocMotorTarget,
        write_attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TargetTransport for AckFailingTransport {
        fn probe_name(&self) -> String {
            "fake-ack-loss-probe".into()
        }
        fn target_name(&self) -> String {
            "fake-ack-loss-target".into()
        }
        fn swd_speed_khz(&self) -> u32 {
            4000
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn tick(&mut self, dt_s: f64) {
            self.inner.tick(dt_s);
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &swdscope_transport::PlannedReadChunk,
            buf: &mut [u8],
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            self.inner.read_memory_chunk(chunk, buf)
        }
        fn write_variable(
            &mut self,
            _cmd: &WriteCommand,
            _regions: &[MemoryRegion],
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            self.write_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(swdscope_core::SwdScopeError::Transport(
                "simulated transport ACK timeout after the write request was issued".into(),
            ))
        }
    }

    #[test]
    fn mcp_write_and_hardware_baseline_failures_report_uncertain_state() {
        let table = MockFocMotorTarget::build_symbol_table();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        server.transport = Box::new(AckFailingTransport {
            inner: MockFocMotorTarget::from_symbol_table(&table),
            write_attempts: attempts.clone(),
        });
        let write = |id: u64, path: &str, value: f64| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "write_variable", "arguments": {
                    "canonical_path": path, "value": value
                }}
            })
            .to_string()
        };
        let reply = server
            .handle_message(&write(1, "g_motor_ctrl.iq_pid.kp", 2.5))
            .unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("write_variable"), "{text}");
        assert!(
            text.contains("may have been sent completely or partially"),
            "{text}"
        );
        assert!(text.contains("the target value is uncertain"), "{text}");
        assert!(text.contains("read it back to confirm"), "{text}");
        assert!(
            text.contains("multi-byte write; bytes may be partially written"),
            "{text}"
        );
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        let reply = server
            .handle_message(&write(2, "g_motor_ctrl.flags.pwm_enabled", 1.0))
            .unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("bitfield read-modify-write"), "{text}");
        assert!(text.contains("bits may be partially modified"), "{text}");
        assert!(text.contains("read it back to confirm"), "{text}");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A non-triggered hardware capture writes its explicit baseline before sampling.
        // The same transport-ACK failure contract must cover that path.
        server.is_mock = false;
        let capture = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "capture_waveform_stats", "arguments": {
                "variables": ["g_motor_ctrl.foc[0].target_iq"],
                "duration_ms": 20, "poll_rate_hz": 1000, "downsample_points": 8,
                "step_variable": "g_motor_ctrl.foc[0].target_iq",
                "step_baseline": 1.0, "step_target_iq": 5.0
            }}
        });
        let reply = server.handle_message(&capture.to_string()).unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("step baseline"), "{text}");
        assert!(
            text.contains("may have been sent completely or partially"),
            "{text}"
        );
        assert!(text.contains("the target value is uncertain"), "{text}");
        assert!(text.contains("read it back to confirm"), "{text}");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    fn test_symbol_table(vars: &[(&str, u64, ScalarSpec)], region_end: u64) -> SymbolTable {
        use swdscope_core::{Endianness, MemoryRegionKind, SymbolNode, SymbolNodeKind};
        let mut roots = Vec::new();
        let mut flat = std::collections::BTreeMap::new();
        for (path, addr, spec) in vars {
            let var = WatchVariable {
                canonical_path: (*path).to_string(),
                address: *addr,
                endian: Endianness::Little,
                value_type: *spec,
                read_only: false,
                enum_variants: None,
                unit: None,
                scale: 1.0,
                offset: 0.0,
            };
            flat.insert((*path).to_string(), var.clone());
            roots.push(SymbolNode {
                name: (*path).to_string(),
                canonical_path: (*path).to_string(),
                type_name: spec.type_label(),
                address: *addr,
                kind: SymbolNodeKind::Scalar(var),
            });
        }
        SymbolTable {
            elf_path: None,
            endian: Endianness::Little,
            roots,
            flat_scalars: flat,
            memory_regions: vec![MemoryRegion {
                name: "test sram".into(),
                start: 0x2000_0000,
                end: region_end,
                kind: MemoryRegionKind::Sram,
                writable: true,
            }],
        }
    }

    fn server_with_table(table: SymbolTable) -> McpServer {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        server.symbol_table = Arc::new(table.clone());
        let mut mock = MockFocMotorTarget::from_symbol_table(&table);
        mock.set_auto_step_cycle(false);
        mock.set_glitch_enabled(false);
        server.transport = Box::new(mock);
        server
    }

    fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        })
    }

    fn error_text(reply: &Value) -> String {
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn csv_numeric_formatting_is_bounded_and_round_trips() {
        let values = [
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            5e-324,
            -5e-324,
            f32::MAX as f64,
            -(f32::MAX as f64),
            1e308,
            -1e308,
            1e-308,
            -1e-308,
            1e15,
            -1e15,
            999_999_999_999_999.9,
            1e-6,
            -1e-6,
            9.999_999e-7,
            1.000_000_000_000_000_2e-6,
            0.123_456_789_012_345_67,
            -0.0,
            0.0,
            1.8,
            -3.25,
            42.0,
        ];
        for value in values {
            let formatted = format_csv_number(value);
            assert!(
                formatted.len() <= CSV_NUMBER_BOUND,
                "CSV cell for {value:?} is {} bytes: {formatted}",
                formatted.len()
            );
            let parsed: f64 = formatted.parse().unwrap_or_else(|e| {
                panic!("formatted {value:?} -> {formatted:?} not parseable: {e}")
            });
            assert_eq!(
                parsed.to_bits(),
                value.to_bits(),
                "CSV cell {formatted:?} did not round-trip {value:?}"
            );
            let json_encoded = serde_json::to_string(&value).unwrap();
            assert!(
                json_encoded.len() <= JSON_NUMBER_BOUND,
                "JSON number for {value:?} is {} bytes: {json_encoded}",
                json_encoded.len()
            );
        }
        for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let formatted = format_csv_number(non_finite);
            assert_eq!(
                formatted, "",
                "non-finite CSV cells must be empty, got {formatted:?}"
            );
            let json_encoded = serde_json::to_string(&non_finite).unwrap();
            assert!(json_encoded.len() <= JSON_NUMBER_BOUND, "{json_encoded}");
        }
        // 1e308 and the smallest subnormal must not fall back to fixed 300+ digit Display.
        assert_eq!(format_csv_number(1e308), "1e308");
        assert_eq!(format_csv_number(5e-324), "5e-324");
        const {
            // WaveformStats has 17 serialized fields; the longest key is
            // "fft_sampling_spacing_ratio" (26 chars + 2 quotes = 28 JSON bytes).
            assert!(STATS_OBJECT_JSON_BOUND >= 17 * (28 + 1 + JSON_NUMBER_BOUND + 1) + 2);
        }
    }

    #[test]
    fn build_time_aligned_csv_never_emits_non_finite_tokens() {
        let names = vec!["primary".to_string(), "secondary".to_string()];
        let primary = vec![
            [0.0, 1.0],
            [0.1, f64::NAN],
            [0.2, 2.0],
            [0.3, f64::INFINITY],
            [0.4, 3.0],
            [0.5, f64::NEG_INFINITY],
            [0.6, 4.0],
        ];
        let secondary = vec![
            [0.0, 10.0],
            [0.1, 11.0],
            [0.2, f64::NAN],
            [0.3, 13.0],
            [0.4, f64::INFINITY],
            [0.5, 15.0],
            [0.6, f64::NEG_INFINITY],
        ];
        let csv = build_time_aligned_csv(
            &names,
            &[
                ("primary".to_string(), primary),
                ("secondary".to_string(), secondary),
            ],
            16,
        );
        // LTTB drops non-finite primary samples (t=0.1, 0.3, 0.5), so those rows are
        // entirely absent rather than rendered with a placeholder or NaN value.
        assert_eq!(
            csv,
            "time_s,primary,secondary\n0,1,10\n0.2,2,\n0.4,3,\n0.6,4,"
        );
        let lower = csv.to_ascii_lowercase();
        for token in ["nan", "inf", "null"] {
            assert!(
                !lower.contains(token),
                "CSV must not contain non-finite token {token:?}: {csv}"
            );
        }
        for row in csv.lines().skip(1) {
            let mut cols = row.split(',');
            let _time: f64 = cols.next().unwrap().parse().unwrap();
            let primary_y: f64 = cols.next().unwrap().parse().unwrap();
            let secondary_y = cols.next().unwrap();
            assert!(primary_y.is_finite());
            assert!(
                secondary_y.is_empty() || secondary_y.parse::<f64>().is_ok_and(f64::is_finite),
                "bad secondary cell {secondary_y:?} in {row}"
            );
        }
        // A primary series containing only non-finite values yields only the header.
        let all_non_finite = build_time_aligned_csv(
            &names[..1],
            &[(
                "primary".to_string(),
                vec![[0.0, f64::NAN], [0.1, f64::INFINITY]],
            )],
            16,
        );
        assert_eq!(all_non_finite, "time_s,primary\n");
    }

    #[test]
    fn capture_response_bound_covers_extreme_floats_and_long_names() {
        let long_name = format!("g_{}", "v".repeat(1022));
        assert_eq!(long_name.len(), 1024);
        let table = test_symbol_table(
            &[
                ("g_f64", 0x2000_0100, ScalarSpec::F64),
                ("g_f32", 0x2000_0110, ScalarSpec::F32),
                (long_name.as_str(), 0x2000_0120, ScalarSpec::F64),
            ],
            0x2000_1000,
        );
        let mut server = server_with_table(table);
        let write_f64 = |server: &mut McpServer, value: f64| {
            let call = tool_call(
                1,
                "write_variable",
                json!({"canonical_path": "g_f64", "value": value}),
            );
            let reply = server.handle_message(&call.to_string()).unwrap();
            assert_ne!(reply["result"]["isError"], true, "{reply}");
        };
        for extreme in [1e308_f64, f64::MAX, 5e-324, -0.0] {
            write_f64(&mut server, extreme);
            let args = json!({
                "variables": ["g_f64"],
                "duration_ms": 1024,
                "poll_rate_hz": 2000,
                "downsample_points": 2048
            });
            let call = tool_call(7, "capture_waveform_stats", args);
            let estimate = server.estimate_item_response_bytes(&call);
            let reply = server.handle_message(&call.to_string()).unwrap();
            assert_ne!(
                reply["result"]["isError"],
                true,
                "extreme capture {extreme:?} failed: {}",
                truncate_utf8_bytes(&reply.to_string(), 1024)
            );
            let actual = encoded_json_len(&reply);
            assert!(
                actual <= estimate,
                "actual response {actual} exceeds preflight estimate {estimate} for {extreme:?}"
            );
            let stats = &reply["result"]["structuredContent"]["stats"]["g_f64"];
            let stats_len = serde_json::to_string(stats).unwrap().len();
            assert!(
                stats_len <= STATS_OBJECT_JSON_BOUND,
                "stats object {stats} is {stats_len} bytes"
            );
            let csv = reply["result"]["structuredContent"]["csv"]
                .as_str()
                .unwrap();
            for row in csv.lines().skip(1) {
                for cell in row.split(',').skip(1) {
                    assert!(
                        cell.len() <= CSV_NUMBER_BOUND,
                        "CSV cell too long ({} bytes): {cell}",
                        cell.len()
                    );
                }
            }
        }

        // f32::MAX through an f32 variable.
        let call = tool_call(
            2,
            "write_variable",
            json!({"canonical_path": "g_f32", "value": f32::MAX as f64}),
        );
        let reply = server.handle_message(&call.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let args = json!({
            "variables": ["g_f32"], "duration_ms": 10, "poll_rate_hz": 1000,
            "downsample_points": 8
        });
        let call = tool_call(3, "capture_waveform_stats", args);
        let estimate = server.estimate_item_response_bytes(&call);
        let reply = server.handle_message(&call.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        assert!(encoded_json_len(&reply) <= estimate);
        let csv = reply["result"]["structuredContent"]["csv"]
            .as_str()
            .unwrap();
        assert!(
            csv.contains("3.4028235e38") || csv.contains("3.4028234663852886e38"),
            "{csv}"
        );

        // A maximum-length (1024-byte) capture variable name is fully accounted for.
        let args = json!({
            "variables": [long_name], "duration_ms": 50, "poll_rate_hz": 1000,
            "downsample_points": 8
        });
        let call = tool_call(4, "capture_waveform_stats", args);
        let estimate = server.estimate_item_response_bytes(&call);
        let reply = server.handle_message(&call.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let actual = encoded_json_len(&reply);
        assert!(
            actual <= estimate,
            "long-name actual {actual} exceeds preflight estimate {estimate}"
        );
    }

    #[test]
    fn capture_estimate_accounts_for_long_step_variable_path() {
        let step_path = format!("g_{}", "s".repeat(32 * 1024 - 2));
        assert_eq!(step_path.len(), 32 * 1024);
        let table = test_symbol_table(
            &[
                (step_path.as_str(), 0x2000_0100, ScalarSpec::F32),
                ("g_f64", 0x2000_0110, ScalarSpec::F64),
            ],
            0x2000_1000,
        );
        let mut server = server_with_table(table);
        // Hardware path (non-Mock capture) echoes the resolved step_variable canonical path.
        server.is_mock = false;
        let args = json!({
            "variables": ["g_f64"],
            "duration_ms": 10,
            "poll_rate_hz": 1000,
            "downsample_points": 8,
            "step_variable": step_path,
            "step_baseline": 0.0,
            "step_target_iq": 1.0
        });
        let bound = estimate_capture_payload_json_bound(&args).unwrap();
        assert!(
            bound >= json_encoded_string_len(&step_path) * 2,
            "step_variable path not budgeted: {bound}"
        );
        let call = tool_call(8, "capture_waveform_stats", args);
        let estimate = server.estimate_item_response_bytes(&call);
        let reply = server.handle_message(&call.to_string()).unwrap();
        assert_ne!(
            reply["result"]["isError"],
            true,
            "long step_variable capture failed: {}",
            truncate_utf8_bytes(&reply.to_string(), 2048)
        );
        let actual = encoded_json_len(&reply);
        assert!(
            actual <= estimate,
            "long step_variable actual {actual} exceeds estimate {estimate}"
        );
        assert_eq!(
            reply["result"]["structuredContent"]["step_variable"]
                .as_str()
                .unwrap()
                .len(),
            step_path.len()
        );
    }

    const MOCK_SRAM_BASE: u64 = 0x2000_0000;
    const MOCK_SRAM_BYTES: usize = 0x1_0000;
    const MOCK_TARGET_IQ: &str = "g_motor_ctrl.foc[0].target_iq";
    const MOCK_IQ_ACTUAL: &str = "g_motor_ctrl.foc[0].i_q";
    const MOCK_IQ_INTEGRAL: &str = "g_motor_ctrl.iq_pid.integral";

    /// Reads the complete Mock SRAM without ticking the plant or touching the server.
    fn mock_sram_snapshot(server: &mut McpServer) -> Vec<u8> {
        let chunk = swdscope_transport::PlannedReadChunk {
            base_addr: MOCK_SRAM_BASE,
            byte_len: MOCK_SRAM_BYTES,
            aligned_32: true,
            coalesced: true,
            extractions: Vec::new(),
        };
        let mut buf = vec![0u8; MOCK_SRAM_BYTES];
        server
            .transport
            .read_memory_chunk(&chunk, &mut buf)
            .expect("read complete Mock SRAM snapshot");
        buf
    }

    fn mock_f32_from_snapshot(server: &McpServer, snapshot: &[u8], path: &str) -> f32 {
        let var = server
            .symbol_table
            .resolve_path(path)
            .unwrap_or_else(|| panic!("Mock symbol '{path}' must exist"));
        assert!(matches!(var.value_type, ScalarSpec::F32), "{path}");
        assert_eq!(var.endian, swdscope_core::Endianness::Little, "{path}");
        let start = var
            .address
            .checked_sub(MOCK_SRAM_BASE)
            .and_then(|offset| usize::try_from(offset).ok())
            .unwrap_or_else(|| panic!("{path} is outside Mock SRAM"));
        let bytes: [u8; 4] = snapshot[start..start + 4]
            .try_into()
            .expect("f32 sample must fit inside the SRAM snapshot");
        f32::from_le_bytes(bytes)
    }

    #[derive(Default)]
    struct MockCallCounts {
        ticks: std::sync::atomic::AtomicUsize,
        writes: std::sync::atomic::AtomicUsize,
        special_cmds: std::sync::atomic::AtomicUsize,
    }

    impl MockCallCounts {
        fn snapshot(&self) -> (usize, usize, usize) {
            use std::sync::atomic::Ordering::SeqCst;
            (
                self.ticks.load(SeqCst),
                self.writes.load(SeqCst),
                self.special_cmds.load(SeqCst),
            )
        }
    }

    struct CountingMockTransport {
        inner: MockFocMotorTarget,
        counts: Arc<MockCallCounts>,
    }

    impl TargetTransport for CountingMockTransport {
        fn probe_name(&self) -> String {
            self.inner.probe_name()
        }
        fn target_name(&self) -> String {
            self.inner.target_name()
        }
        fn swd_speed_khz(&self) -> u32 {
            self.inner.swd_speed_khz()
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn tick(&mut self, dt_s: f64) {
            self.counts
                .ticks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.tick(dt_s);
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &swdscope_transport::PlannedReadChunk,
            buf: &mut [u8],
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            self.inner.read_memory_chunk(chunk, buf)
        }
        fn write_variable(
            &mut self,
            cmd: &WriteCommand,
            regions: &[MemoryRegion],
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            self.counts
                .writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.write_variable(cmd, regions)
        }
        fn handle_special_cmd(&mut self, cmd: &ControlCmd) {
            self.counts
                .special_cmds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.handle_special_cmd(cmd);
        }
        fn validate_step_baseline(
            &self,
            baseline_iq: f32,
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            self.inner.validate_step_baseline(baseline_iq)
        }
    }

    fn server_with_counting_mock() -> (McpServer, Arc<MockCallCounts>) {
        let table = MockFocMotorTarget::build_symbol_table();
        let counts = Arc::new(MockCallCounts::default());
        let mut inner = MockFocMotorTarget::from_symbol_table(&table);
        inner.set_auto_step_cycle(false);
        inner.set_glitch_enabled(false);
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        server.transport = Box::new(CountingMockTransport {
            inner,
            counts: counts.clone(),
        });
        (server, counts)
    }

    #[test]
    fn mock_step_rejects_unreachable_target_before_any_state_change() {
        let (mut server, counts) = server_with_counting_mock();
        let next_above_15 = f32::from_bits(15.0f32.to_bits() + 1) as f64;
        let next_below_minus_15 = f32::from_bits((-15.0f32).to_bits() + 1) as f64;
        assert!(next_above_15 > 15.0, "{next_above_15}");
        assert!(next_below_minus_15 < -15.0, "{next_below_minus_15}");
        let targets = [
            20.0_f64,
            -20.0,
            16.0,
            -16.0,
            next_above_15,
            next_below_minus_15,
        ];
        for target in targets {
            let before = mock_sram_snapshot(&mut server);
            assert_eq!(
                mock_f32_from_snapshot(&server, &before, MOCK_TARGET_IQ),
                3.0,
                "precondition for target {target}"
            );
            assert_eq!(
                mock_f32_from_snapshot(&server, &before, MOCK_IQ_ACTUAL),
                0.0,
                "precondition for target {target}"
            );
            assert_eq!(
                mock_f32_from_snapshot(&server, &before, MOCK_IQ_INTEGRAL),
                0.0,
                "precondition for target {target}"
            );
            // A non-zero baseline would visibly reset target/current/integrator if the
            // rejection happened after the plant reset rather than before it.
            let capture = tool_call(
                1,
                "capture_waveform_stats",
                json!({
                    "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                    "duration_ms": 40, "poll_rate_hz": 1000, "downsample_points": 64,
                    "step_target_iq": target, "step_baseline": 2.0
                }),
            );
            let reply = server.handle_message(&capture.to_string()).unwrap();
            let text = error_text(&reply);
            assert!(
                text.contains(&format!("Mock step target {target}")),
                "target {target}: {text}"
            );
            assert!(text.contains("cannot be reached/held"), "{text}");
            assert!(
                text.contains(
                    "before any target write, simulated plant reset, or pre-step sampling"
                ),
                "{text}"
            );
            let after = mock_sram_snapshot(&mut server);
            assert_eq!(
                after, before,
                "rejected Mock step target {target} changed SRAM/plant state"
            );
            assert_eq!(
                mock_f32_from_snapshot(&server, &after, MOCK_TARGET_IQ),
                3.0,
                "target {target}"
            );
            assert_eq!(
                mock_f32_from_snapshot(&server, &after, MOCK_IQ_ACTUAL),
                0.0,
                "target {target}"
            );
            assert_eq!(
                mock_f32_from_snapshot(&server, &after, MOCK_IQ_INTEGRAL),
                0.0,
                "target {target}"
            );
            assert_eq!(
                counts.snapshot(),
                (0, 0, 0),
                "rejected target {target} must not tick, write, or issue a plant command"
            );
        }
        // The same pre-reset validation also covers the triggered Mock step path.
        let before = mock_sram_snapshot(&mut server);
        let triggered = tool_call(
            2,
            "capture_waveform_stats",
            json!({
                "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                "duration_ms": 40, "poll_rate_hz": 1000, "downsample_points": 64,
                "step_target_iq": 20.0, "step_baseline": 2.0,
                "trigger": {"condition": "rising", "level": 0.0, "window_seconds": 0.02}
            }),
        );
        let reply = server.handle_message(&triggered.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("Mock step target 20"), "{text}");
        assert!(text.contains("cannot be reached/held"), "{text}");
        let after = mock_sram_snapshot(&mut server);
        assert_eq!(after, before, "rejected triggered step changed Mock SRAM");
        assert_eq!(counts.snapshot(), (0, 0, 0));
    }

    #[test]
    fn mock_step_rejects_unreachable_baseline_before_any_state_change() {
        let (mut server, counts) = server_with_counting_mock();
        let next_above_15 = f32::from_bits(15.0f32.to_bits() + 1) as f64;
        for baseline in [16.0_f64, -16.0, next_above_15] {
            let before = mock_sram_snapshot(&mut server);
            assert_eq!(
                mock_f32_from_snapshot(&server, &before, MOCK_TARGET_IQ),
                3.0
            );
            assert_eq!(
                mock_f32_from_snapshot(&server, &before, MOCK_IQ_ACTUAL),
                0.0
            );
            let capture = tool_call(
                1,
                "capture_waveform_stats",
                json!({
                    "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                    "duration_ms": 40, "poll_rate_hz": 1000, "downsample_points": 64,
                    "step_target_iq": 5.0, "step_baseline": baseline
                }),
            );
            let reply = server.handle_message(&capture.to_string()).unwrap();
            let text = error_text(&reply);
            assert!(
                text.contains(&format!("step_baseline {baseline}")),
                "baseline {baseline}: {text}"
            );
            assert!(text.contains("rejected"), "{text}");
            assert!(
                text.contains("before any target write or simulated plant reset"),
                "{text}"
            );
            let after = mock_sram_snapshot(&mut server);
            assert_eq!(
                after, before,
                "rejected Mock step baseline {baseline} changed SRAM/plant state"
            );
            assert_eq!(counts.snapshot(), (0, 0, 0));
        }
    }

    #[test]
    fn mock_step_accepts_boundary_pm15_and_negative_targets() {
        for target in [15.0_f64, -15.0, -5.0] {
            let mut server = McpServer::new(McpServerConfig::default()).unwrap();
            let capture = tool_call(
                1,
                "capture_waveform_stats",
                json!({
                    "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                    "duration_ms": 400, "poll_rate_hz": 1000, "downsample_points": 2048,
                    "step_target_iq": target, "step_baseline": 0.0
                }),
            );
            let reply = server.handle_message(&capture.to_string()).unwrap();
            assert_ne!(
                reply["result"]["isError"], true,
                "reachable Mock target {target} was rejected: {reply}"
            );
            let content = &reply["result"]["structuredContent"];
            assert_eq!(content["step_applied"], true, "target {target}");
            let csv = content["csv"].as_str().unwrap();
            let mut post_targets = Vec::new();
            let mut tail_iq = Vec::new();
            let mut pre_targets = Vec::new();
            for row in csv.lines().skip(1) {
                let mut cols = row.split(',');
                let t: f64 = cols.next().unwrap().parse().unwrap();
                let target_iq: f64 = cols.next().unwrap().parse().unwrap();
                let iq: f64 = cols.next().unwrap().parse().unwrap();
                if t < 0.0 {
                    pre_targets.push(target_iq);
                } else {
                    post_targets.push(target_iq);
                    if t >= 0.25 {
                        tail_iq.push(iq);
                    }
                }
            }
            assert!(!pre_targets.is_empty() && !post_targets.is_empty());
            assert!(
                pre_targets.iter().all(|v| v.abs() < 1e-6),
                "target {target}: pre-step targets {pre_targets:?}"
            );
            assert!(
                post_targets.iter().all(|v| (*v - target).abs() < 1e-5),
                "target {target}: post-step targets {post_targets:?}"
            );
            assert!(!tail_iq.is_empty(), "target {target}");
            let tail_mean = tail_iq.iter().sum::<f64>() / tail_iq.len() as f64;
            assert!(
                (tail_mean - target).abs() < 0.5,
                "target {target} must be reachable without a hidden clamp: tail i_q mean={tail_mean}, samples={tail_iq:?}"
            );
        }
    }

    #[test]
    fn mock_step_target_validation_uses_current_ki() {
        // With tiny positive ki only a small target satisfies the steady-state integrator
        // clamp: 0.85 * 0.002 / 0.001 = 1.7 <= 2, while 0.85 * 0.003 / 0.001 = 2.55 > 2.
        let (mut server, counts) = server_with_counting_mock();
        let set_ki = tool_call(
            1,
            "write_variable",
            json!({"canonical_path": "g_motor_ctrl.iq_pid.ki", "value": 0.001}),
        );
        let reply = server.handle_message(&set_ki.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let counts_before = counts.snapshot();
        for target in [0.003_f64, -0.003, 5.0] {
            let before = mock_sram_snapshot(&mut server);
            let capture = tool_call(
                2,
                "capture_waveform_stats",
                json!({
                    "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                    "duration_ms": 20, "poll_rate_hz": 1000, "downsample_points": 32,
                    "step_target_iq": target, "step_baseline": 0.0
                }),
            );
            let reply = server.handle_message(&capture.to_string()).unwrap();
            let text = error_text(&reply);
            assert!(
                text.contains(&format!("Mock step target {target}")),
                "target {target}: {text}"
            );
            assert!(text.contains("cannot be reached/held"), "{text}");
            assert!(text.contains("iq_pid.ki=0.001"), "{text}");
            let after = mock_sram_snapshot(&mut server);
            assert_eq!(
                after, before,
                "rejected tiny-ki target {target} changed state"
            );
            assert_eq!(
                counts.snapshot(),
                counts_before,
                "rejected tiny-ki target {target} must not tick, write, or reset"
            );
        }
        // ki == 0 rejects any non-zero step target (only the zero equilibrium is holdable).
        let set_ki_zero = tool_call(
            3,
            "write_variable",
            json!({"canonical_path": "g_motor_ctrl.iq_pid.ki", "value": 0.0}),
        );
        let reply = server.handle_message(&set_ki_zero.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let counts_before = counts.snapshot();
        let before = mock_sram_snapshot(&mut server);
        let capture = tool_call(
            4,
            "capture_waveform_stats",
            json!({
                "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                "duration_ms": 20, "poll_rate_hz": 1000, "downsample_points": 32,
                "step_target_iq": 5.0, "step_baseline": 0.0
            }),
        );
        let reply = server.handle_message(&capture.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("Mock step target 5"), "{text}");
        assert!(text.contains("cannot be reached/held"), "{text}");
        assert!(text.contains("iq_pid.ki=0"), "{text}");
        let after = mock_sram_snapshot(&mut server);
        assert_eq!(after, before, "rejected ki=0 target changed state");
        assert_eq!(counts.snapshot(), counts_before);

        // The reachable tiny-ki target is accepted and reported as applied.
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let reply = server
            .handle_message(
                &tool_call(
                    5,
                    "write_variable",
                    json!({"canonical_path": "g_motor_ctrl.iq_pid.ki", "value": 0.001}),
                )
                .to_string(),
            )
            .unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let capture = tool_call(
            6,
            "capture_waveform_stats",
            json!({
                "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                "duration_ms": 120, "poll_rate_hz": 1000, "downsample_points": 512,
                "step_target_iq": 0.002, "step_baseline": 0.0
            }),
        );
        let reply = server.handle_message(&capture.to_string()).unwrap();
        assert_ne!(
            reply["result"]["isError"], true,
            "reachable tiny-ki Mock target was rejected: {reply}"
        );
        let content = &reply["result"]["structuredContent"];
        assert_eq!(content["step_applied"], true);
        let csv = content["csv"].as_str().unwrap();
        let mut post_targets = Vec::new();
        for row in csv.lines().skip(1) {
            let mut cols = row.split(',');
            let t: f64 = cols.next().unwrap().parse().unwrap();
            let target_iq: f64 = cols.next().unwrap().parse().unwrap();
            let _iq: f64 = cols.next().unwrap().parse().unwrap();
            if t >= 0.0 {
                post_targets.push(target_iq);
            }
        }
        assert!(!post_targets.is_empty());
        assert!(
            post_targets.iter().all(|v| (*v - 0.002).abs() < 1e-7),
            "reachable tiny-ki target not applied: {post_targets:?}"
        );
    }

    #[test]
    fn direct_write_target20_is_allowed_but_step_target20_is_rejected_without_change() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let write = tool_call(
            1,
            "write_variable",
            json!({"canonical_path": MOCK_TARGET_IQ, "value": 20.0}),
        );
        let reply = server.handle_message(&write.to_string()).unwrap();
        assert_ne!(
            reply["result"]["isError"], true,
            "generic write_variable must remain usable for setpoint tuning: {reply}"
        );
        assert_eq!(reply["result"]["structuredContent"]["verified"], true);
        assert_eq!(
            reply["result"]["structuredContent"]["readback"].as_f64(),
            Some(20.0)
        );
        let before = mock_sram_snapshot(&mut server);
        assert_eq!(
            mock_f32_from_snapshot(&server, &before, MOCK_TARGET_IQ),
            20.0
        );
        let iq_before = mock_f32_from_snapshot(&server, &before, MOCK_IQ_ACTUAL);
        let capture = tool_call(
            2,
            "capture_waveform_stats",
            json!({
                "variables": [MOCK_TARGET_IQ, MOCK_IQ_ACTUAL],
                "duration_ms": 20, "poll_rate_hz": 1000, "downsample_points": 32,
                "step_target_iq": 20.0, "step_baseline": 0.0
            }),
        );
        let reply = server.handle_message(&capture.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("Mock step target 20"), "{text}");
        assert!(text.contains("cannot be reached/held"), "{text}");
        let after = mock_sram_snapshot(&mut server);
        assert_eq!(
            after, before,
            "rejected step capture changed the directly written setpoint or plant state"
        );
        assert_eq!(
            mock_f32_from_snapshot(&server, &after, MOCK_TARGET_IQ),
            20.0
        );
        assert_eq!(
            mock_f32_from_snapshot(&server, &after, MOCK_IQ_ACTUAL),
            iq_before
        );
    }

    #[test]
    fn mock_capture_rejects_unsafe_step_baseline_before_state_changes() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let set_ki = tool_call(
            1,
            "write_variable",
            json!({"canonical_path": "g_motor_ctrl.iq_pid.ki", "value": 0.0}),
        );
        let reply = server.handle_message(&set_ki.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let read_target = |server: &mut McpServer| -> f64 {
            let capture = tool_call(
                99,
                "capture_waveform_stats",
                json!({
                    "variables": ["g_motor_ctrl.foc[0].target_iq"],
                    "duration_ms": 10, "poll_rate_hz": 1000, "downsample_points": 8
                }),
            );
            let reply = server.handle_message(&capture.to_string()).unwrap();
            assert_ne!(reply["result"]["isError"], true, "{reply}");
            reply["result"]["structuredContent"]["stats"]["g_motor_ctrl.foc[0].target_iq"]["mean"]
                .as_f64()
                .unwrap()
        };
        let target_before = read_target(&mut server);
        assert!((target_before - 3.0).abs() < 1e-6, "{target_before}");
        let step = tool_call(
            2,
            "capture_waveform_stats",
            json!({
                "variables": ["g_motor_ctrl.foc[0].i_q"],
                "duration_ms": 20, "poll_rate_hz": 1000, "downsample_points": 8,
                "step_target_iq": 5.0, "step_baseline": 1.0
            }),
        );
        let reply = server.handle_message(&step.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("step_baseline 1"), "{text}");
        assert!(text.contains("rejected"), "{text}");
        assert!(
            text.contains("equilibrium") || text.contains("iq_pid.ki=0"),
            "{text}"
        );
        let target_after = read_target(&mut server);
        assert!(
            (target_after - target_before).abs() < 1e-6,
            "rejected baseline changed target: {target_before} -> {target_after}"
        );
    }

    struct FailSecondWriteTransport {
        inner: MockFocMotorTarget,
        writes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TargetTransport for FailSecondWriteTransport {
        fn probe_name(&self) -> String {
            "fake-second-write-probe".into()
        }
        fn target_name(&self) -> String {
            "fake-second-write-target".into()
        }
        fn swd_speed_khz(&self) -> u32 {
            4000
        }
        fn requires_exclusive_session(&self) -> bool {
            false
        }
        fn tick(&mut self, dt_s: f64) {
            self.inner.tick(dt_s);
        }
        fn read_memory_chunk(
            &mut self,
            chunk: &swdscope_transport::PlannedReadChunk,
            buf: &mut [u8],
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            self.inner.read_memory_chunk(chunk, buf)
        }
        fn write_variable(
            &mut self,
            cmd: &WriteCommand,
            regions: &[MemoryRegion],
        ) -> std::result::Result<(), swdscope_core::SwdScopeError> {
            let prior = self
                .writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if prior == 0 {
                self.inner.write_variable(cmd, regions)
            } else {
                Err(swdscope_core::SwdScopeError::Transport(
                    "simulated ACK timeout on the second (target) write".into(),
                ))
            }
        }
    }

    #[test]
    fn hardware_capture_target_ack_failure_is_labelled_as_target_not_baseline() {
        let table = MockFocMotorTarget::build_symbol_table();
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        server.is_mock = false;
        server.transport = Box::new(FailSecondWriteTransport {
            inner: MockFocMotorTarget::from_symbol_table(&table),
            writes: writes.clone(),
        });
        let capture = tool_call(
            1,
            "capture_waveform_stats",
            json!({
                "variables": ["g_motor_ctrl.foc[0].target_iq"],
                "duration_ms": 20, "poll_rate_hz": 1000, "downsample_points": 8,
                "step_variable": "g_motor_ctrl.foc[0].target_iq",
                "step_baseline": 1.0, "step_target_iq": 5.0
            }),
        );
        let reply = server.handle_message(&capture.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("step target"), "{text}");
        assert!(
            text.contains("failed to write the step target after the baseline was applied"),
            "{text}"
        );
        assert!(
            !text.contains("step baseline"),
            "target ACK failure mislabeled as baseline: {text}"
        );
        assert!(
            text.contains("may have been sent completely or partially"),
            "{text}"
        );
        assert!(text.contains("the target value is uncertain"), "{text}");
        assert!(text.contains("read it back to confirm"), "{text}");
        assert_eq!(writes.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn rtt_control_block_must_fit_entirely_inside_verified_sram() {
        // Region [0x2000_0000, 0x2000_5000) is 20 KiB, enough for the worst-case block.
        let end = 0x2000_5000u64;
        let table_at =
            |addr: u64| test_symbol_table(&[("_SEGGER_RTT", addr, ScalarSpec::U32)], end);
        // probe-rs reads 24 header bytes + up to 255 + 255 channels * 32-byte 64-bit
        // descriptors according to the header's max_up/max_down counts.
        assert_eq!(MIN_RTT_CB_BYTES, 24 + 510 * 32);
        assert_eq!(MIN_RTT_CB_BYTES, 16_344);
        // Only 4 bytes at the end of SRAM: the old check accepted this.
        let err = resolve_rtt_startup(&table_at(end - 4), true)
            .expect_err("4 trailing bytes must be rejected")
            .to_string();
        assert!(err.contains("_SEGGER_RTT"), "{err}");
        assert!(err.contains(&format!("{MIN_RTT_CB_BYTES}-byte")), "{err}");
        let err = resolve_rtt_startup(&table_at(end - MIN_RTT_CB_BYTES as u64 + 1), true)
            .expect_err("one byte short must be rejected")
            .to_string();
        assert!(
            err.contains("outside verified safe SRAM")
                || err.contains("not inside verified safe SRAM"),
            "{err}"
        );
        let (enabled, addr, reason) =
            resolve_rtt_startup(&table_at(end - MIN_RTT_CB_BYTES as u64), true).unwrap();
        assert!(enabled);
        assert_eq!(addr, Some(end - MIN_RTT_CB_BYTES as u64));
        assert_eq!(reason, None);
        // Room to spare also passes (no off-by-one at the boundary).
        let (enabled, _, _) =
            resolve_rtt_startup(&table_at(end - MIN_RTT_CB_BYTES as u64 - 1), true).unwrap();
        assert!(enabled);

        // Exactly 16344 bytes of verified SRAM starting at the symbol is accepted;
        // starting one byte later leaves only 16343 bytes and must be rejected.
        let exact_region_end = 0x2000_0000u64 + MIN_RTT_CB_BYTES as u64;
        let exact_table_at = |addr: u64| {
            test_symbol_table(&[("_SEGGER_RTT", addr, ScalarSpec::U32)], exact_region_end)
        };
        let (enabled, addr, reason) =
            resolve_rtt_startup(&exact_table_at(0x2000_0000), true).unwrap();
        assert!(enabled);
        assert_eq!(addr, Some(0x2000_0000));
        assert_eq!(reason, None);
        let err = resolve_rtt_startup(&exact_table_at(0x2000_0001), true)
            .expect_err("16343 bytes of SRAM must be rejected")
            .to_string();
        assert!(err.contains("16344-byte"), "{err}");
        assert!(err.contains("not inside verified safe SRAM"), "{err}");
    }

    #[derive(Clone)]
    struct TestElfSection {
        name: &'static str,
        addr: u32,
        flags: u32,
        sh_type: u32,
        link: u32,
        info: u32,
        entsize: u32,
        data: Vec<u8>,
    }

    fn build_test_elf32(machine: u16, sections: &[TestElfSection]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            name_offsets.push(shstrtab.len() as u32);
            shstrtab.extend_from_slice(section.name.as_bytes());
            shstrtab.push(0);
        }
        let shstrtab_name_offset = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut image = vec![0u8; 52];
        let mut data_offsets = Vec::with_capacity(sections.len());
        for section in sections {
            while !image.len().is_multiple_of(4) {
                image.push(0);
            }
            data_offsets.push(image.len() as u32);
            image.extend_from_slice(&section.data);
        }
        while !image.len().is_multiple_of(4) {
            image.push(0);
        }
        let shstrtab_offset = image.len() as u32;
        image.extend_from_slice(&shstrtab);
        while !image.len().is_multiple_of(4) {
            image.push(0);
        }

        let shoff = image.len() as u32;
        let shnum = sections.len() + 2;
        image.extend_from_slice(&[0u8; 40]);
        for (index, section) in sections.iter().enumerate() {
            image.extend_from_slice(&name_offsets[index].to_le_bytes());
            image.extend_from_slice(&section.sh_type.to_le_bytes());
            image.extend_from_slice(&section.flags.to_le_bytes());
            image.extend_from_slice(&section.addr.to_le_bytes());
            image.extend_from_slice(&data_offsets[index].to_le_bytes());
            image.extend_from_slice(&(section.data.len() as u32).to_le_bytes());
            image.extend_from_slice(&section.link.to_le_bytes());
            image.extend_from_slice(&section.info.to_le_bytes());
            image.extend_from_slice(&4u32.to_le_bytes());
            image.extend_from_slice(&section.entsize.to_le_bytes());
        }
        image.extend_from_slice(&shstrtab_name_offset.to_le_bytes());
        image.extend_from_slice(&3u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&shstrtab_offset.to_le_bytes());
        image.extend_from_slice(&(shstrtab.len() as u32).to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&1u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(image.len(), shoff as usize + shnum * 40);

        image[0..4].copy_from_slice(b"\x7fELF");
        image[4] = 1;
        image[5] = 1;
        image[6] = 1;
        image[16..18].copy_from_slice(&2u16.to_le_bytes());
        image[18..20].copy_from_slice(&machine.to_le_bytes());
        image[20..24].copy_from_slice(&1u32.to_le_bytes());
        image[32..36].copy_from_slice(&shoff.to_le_bytes());
        image[40..42].copy_from_slice(&52u16.to_le_bytes());
        image[46..48].copy_from_slice(&40u16.to_le_bytes());
        image[48..50].copy_from_slice(&(shnum as u16).to_le_bytes());
        image[50..52].copy_from_slice(&((sections.len() + 1) as u16).to_le_bytes());
        image
    }

    fn build_bigname_elf() -> Vec<u8> {
        const SYMBOL_COUNT: usize = 160;
        const NAME_LEN: usize = 16 * 1024;
        let mut strtab = vec![0u8];
        let mut symtab = vec![0u8; 16];
        let mut data_len = 0usize;
        for index in 0..SYMBOL_COUNT {
            let prefix = format!("sym_{index:03}_");
            let mut name = prefix;
            name.push_str(&"a".repeat(NAME_LEN - name.len()));
            let name_offset = strtab.len() as u32;
            strtab.extend_from_slice(name.as_bytes());
            strtab.push(0);
            symtab.extend_from_slice(&name_offset.to_le_bytes());
            let addr = 0x2000_0000u32 + (index as u32) * 8;
            symtab.extend_from_slice(&addr.to_le_bytes());
            symtab.extend_from_slice(&8u32.to_le_bytes());
            symtab.push(0x11); // STB_GLOBAL | STT_OBJECT
            symtab.push(0);
            symtab.extend_from_slice(&1u16.to_le_bytes());
            data_len += 8;
        }
        let sections = vec![
            TestElfSection {
                name: ".data",
                addr: 0x2000_0000,
                flags: 3,
                sh_type: 1,
                link: 0,
                info: 0,
                entsize: 0,
                data: vec![0u8; data_len],
            },
            TestElfSection {
                name: ".symtab",
                addr: 0,
                flags: 0,
                sh_type: 2,
                link: 3,
                info: 1,
                entsize: 16,
                data: symtab,
            },
            TestElfSection {
                name: ".strtab",
                addr: 0,
                flags: 0,
                sh_type: 3,
                link: 0,
                info: 0,
                entsize: 0,
                data: strtab,
            },
        ];
        build_test_elf32(40, &sections)
    }

    #[test]
    fn batch_preflight_reserves_table_dependent_lists_after_elf_reload() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let kp_path = "g_motor_ctrl.iq_pid.kp";
        let initial_kp = scalar_mean_via_capture(&mut server, kp_path);
        let bigname_path = std::env::temp_dir().join(format!(
            "swdscope_mcp_bigname_batch_{}.elf",
            std::process::id()
        ));
        std::fs::write(&bigname_path, build_bigname_elf()).unwrap();
        let mut batch = vec![tool_call(
            1,
            "write_variable",
            json!({"canonical_path": kp_path, "value": 4.75}),
        )];
        batch.push(tool_call(
            2,
            "list_firmware_symbols",
            json!({"elf_path": bigname_path.to_string_lossy()}),
        ));
        for i in 0..12 {
            batch.push(tool_call(
                3 + i,
                "list_firmware_symbols",
                json!({"filter": "AAAA", "limit": 25}),
            ));
        }
        let before_paths = server
            .symbol_table
            .filter_scalars("", MAX_SYMBOL_LIMIT)
            .len();
        let reply = server
            .handle_message(&Value::Array(batch).to_string())
            .unwrap();
        let replies = reply.as_array().expect("per-item batch errors");
        assert_eq!(replies.len(), 14, "{reply}");
        assert!(
            replies.iter().all(|r| {
                r["error"]["code"] == -32603
                    && r["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("batch rejected before execution")
            }),
            "{reply}"
        );
        assert_eq!(server.elf_parse_count, 0);
        assert_eq!(server.loaded_elf_label, None);
        assert_eq!(server.loaded_elf_fingerprint, None);
        assert_eq!(
            server
                .symbol_table
                .filter_scalars("", MAX_SYMBOL_LIMIT)
                .len(),
            before_paths
        );
        let unchanged = scalar_mean_via_capture(&mut server, kp_path);
        assert!(
            (unchanged - initial_kp).abs() < 1e-6,
            "batch rejected before execution must not write kp: {initial_kp} -> {unchanged}"
        );
        let _ = std::fs::remove_file(&bigname_path);
        let _ = std::fs::remove_dir_all("mcp_elf_budget_noop");
    }

    #[test]
    fn oversized_elf_reload_is_transactional_and_small_elf_still_works() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let kp_path = "g_motor_ctrl.iq_pid.kp";
        let write = tool_call(
            1,
            "write_variable",
            json!({"canonical_path": kp_path, "value": 2.5}),
        );
        let reply = server.handle_message(&write.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let tuned_kp = scalar_mean_via_capture(&mut server, kp_path);
        assert!((tuned_kp - 2.5).abs() < 1e-3, "{tuned_kp}");

        let bigname_path = std::env::temp_dir().join(format!(
            "swdscope_mcp_bigname_tx_{}.elf",
            std::process::id()
        ));
        std::fs::write(&bigname_path, build_bigname_elf()).unwrap();
        let big_list = tool_call(
            2,
            "list_firmware_symbols",
            json!({"elf_path": bigname_path.to_string_lossy(), "limit": 1000}),
        );
        let reply = server.handle_message(&big_list.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("list_firmware_symbols response is"), "{text}");
        assert!(text.contains("maximum"), "{text}");
        // Failed reload must leave table, transport/Mock tuning state, fingerprint and label intact.
        assert_eq!(server.elf_parse_count, 0);
        assert_eq!(server.loaded_elf_label, None);
        assert_eq!(server.loaded_elf_fingerprint, None);
        assert!(server.symbol_table.resolve_path(kp_path).is_some());
        assert!(
            server
                .symbol_table
                .resolve_path("g_motor_ctrl.foc[0].i_q")
                .is_some()
        );
        let kp_after_failure = scalar_mean_via_capture(&mut server, kp_path);
        assert!(
            (kp_after_failure - tuned_kp).abs() < 1e-3,
            "failed ELF reload reset Mock state: {tuned_kp} -> {kp_after_failure}"
        );

        // A normal small ELF list still succeeds and actually loads.
        let small_elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/mock_foc_motor/foc_motor.elf");
        let small_list = tool_call(
            3,
            "list_firmware_symbols",
            json!({"elf_path": small_elf.to_string_lossy(), "filter": "iq_pid.kp", "limit": 4}),
        );
        let reply = server.handle_message(&small_list.to_string()).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        assert_eq!(server.elf_parse_count, 1);
        assert!(server.loaded_elf_label.is_some());
        assert!(
            reply["result"]["structuredContent"]["count"]
                .as_u64()
                .unwrap()
                >= 1
        );
        let _ = std::fs::remove_file(&bigname_path);
    }

    #[test]
    fn batch_elf_budget_charges_uninspectable_paths_and_runtime_actual_bytes() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let kp_path = "g_motor_ctrl.iq_pid.kp";
        let initial_kp = scalar_mean_via_capture(&mut server, kp_path);
        let missing_a = format!("mcp_missing_elf_a_{}.elf", std::process::id());
        let missing_b = format!("mcp_missing_elf_b_{}.elf", std::process::id());
        let batch = Value::Array(vec![
            tool_call(
                1,
                "write_variable",
                json!({"canonical_path": kp_path, "value": 4.75}),
            ),
            tool_call(2, "list_firmware_symbols", json!({"elf_path": missing_a})),
            tool_call(3, "list_firmware_symbols", json!({"elf_path": missing_b})),
        ]);
        let reply = server.handle_message(&batch.to_string()).unwrap();
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ELF reload budget exceeded"),
            "{reply}"
        );
        assert_eq!(server.elf_parse_count, 0);
        let unchanged = scalar_mean_via_capture(&mut server, kp_path);
        assert!((unchanged - initial_kp).abs() < 1e-6);

        // Runtime charging uses the actual bytes read, not a stale metadata length.
        let small_elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/mock_foc_motor/foc_motor.elf");
        let file_len = std::fs::metadata(&small_elf).unwrap().len();
        server.batch_elf_bytes_remaining = Some(file_len - 1);
        server.batch_elf_loads_remaining = Some(1);
        let err = server
            .load_mock_elf_for_request(&small_elf)
            .expect_err("one byte below actual file size must fail")
            .to_string();
        assert!(
            err.contains("budget") || err.contains("safety limit"),
            "{err}"
        );
        assert_eq!(server.elf_parse_count, 0);
        server.batch_elf_bytes_remaining = Some(file_len + 7);
        server.batch_elf_loads_remaining = Some(1);
        let (bytes, _) = server.load_mock_elf_for_request(&small_elf).unwrap();
        assert_eq!(bytes.len() as u64, file_len);
        assert_eq!(server.batch_elf_bytes_remaining, Some(7));
        assert_eq!(server.batch_elf_loads_remaining, Some(0));
        let err = server
            .load_mock_elf_for_request(&small_elf)
            .expect_err("zero remaining loads must fail")
            .to_string();
        assert!(err.contains("load budget"), "{err}");
        server.batch_elf_bytes_remaining = None;
        server.batch_elf_loads_remaining = None;
    }

    #[test]
    fn batch_elf_growth_failure_charges_actual_bytes_and_exhausts_budget() {
        let path = std::env::temp_dir().join(format!(
            "swdscope_mcp_growing_elf_{}_{}.elf",
            std::process::id(),
            line!()
        ));
        let initial_len = 4096u64;
        std::fs::write(&path, vec![0u8; initial_len as usize]).unwrap();
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let allowed = initial_len + 10;
        server.batch_elf_bytes_remaining = Some(allowed);
        server.batch_elf_loads_remaining = Some(4);
        // Grow the file after both metadata checks and before the read, so the read
        // consumes allowed+1 bytes and fails the limit check.
        ELF_AFTER_METADATA_HOOK.with(|slot| {
            let target = path.clone();
            *slot.borrow_mut() = Some(Box::new(move |_canonical: &Path| {
                let mut file = OpenOptions::new().append(true).open(&target).unwrap();
                file.write_all(&[0xAA; 64]).unwrap();
            }));
        });
        let err = server
            .load_mock_elf_for_request(&path)
            .expect_err("growing past the remaining limit must fail")
            .to_string();
        assert!(err.contains(&format!("{allowed} bytes allowed")), "{err}");
        assert!(
            err.contains(&format!("{} bytes actually read", allowed + 1)),
            "{err}"
        );
        assert!(err.contains("0 remaining"), "{err}");
        assert!(err.contains("exceeds"), "{err}");
        assert_eq!(server.batch_elf_bytes_remaining, Some(0));
        assert_eq!(server.batch_elf_loads_remaining, Some(3));
        assert_eq!(server.elf_parse_count, 0);

        // The next attempt cannot ride a fresh budget: the failed read charged the
        // full remaining allowance, so any further load fails immediately.
        let err = server
            .load_mock_elf_for_request(&path)
            .expect_err("exhausted byte budget must reject the next load")
            .to_string();
        assert!(err.contains("0 bytes allowed"), "{err}");
        assert!(err.contains("budget"), "{err}");
        assert_eq!(server.batch_elf_bytes_remaining, Some(0));
        assert_eq!(server.batch_elf_loads_remaining, Some(2));
        assert_eq!(server.elf_parse_count, 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn elf_loader_rejects_non_regular_files() {
        let mut server = McpServer::new(McpServerConfig::default()).unwrap();
        let dir =
            std::env::temp_dir().join(format!("swdscope_mcp_regular_dir_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let call = tool_call(
            1,
            "list_firmware_symbols",
            json!({"elf_path": dir.to_string_lossy()}),
        );
        let reply = server.handle_message(&call.to_string()).unwrap();
        let text = error_text(&reply);
        assert!(text.contains("not a regular file"), "{text}");
        assert_eq!(server.elf_parse_count, 0);
        assert_eq!(server.loaded_elf_label, None);
        let _ = std::fs::remove_dir(&dir);

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let fifo =
                std::env::temp_dir().join(format!("swdscope_mcp_elf_fifo_{}", std::process::id()));
            let _ = std::fs::remove_file(&fifo);
            let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed");
            let err = load_elf_bytes_and_fingerprint(&fifo)
                .expect_err("FIFO must be rejected without reading")
                .to_string();
            assert!(err.contains("not a regular file"), "{err}");
            let call = tool_call(
                2,
                "list_firmware_symbols",
                json!({"elf_path": fifo.to_string_lossy()}),
            );
            let reply = server.handle_message(&call.to_string()).unwrap();
            let text = error_text(&reply);
            assert!(text.contains("not a regular file"), "{text}");
            let _ = std::fs::remove_file(&fifo);
        }
    }
}
