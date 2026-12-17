use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swdscope_core::{
    ActiveVar, ControlCmd, ScalarValue, SymbolTable, TraceEvent, TriggerCondition, TriggerConfig,
    TriggerMode, VariableId, WatchVariable, WriteCommand, is_write_permitted,
};
use swdscope_elf::parse_elf_file;
use swdscope_protocol::{TargetSdkDecoder, TargetSdkPacket};
use swdscope_timeseries::{
    ChannelBuffer, TriggerEngine, compute_waveform_stats_with_step, lttb_downsample_slices,
};
use swdscope_transport::{
    MockFocMotorTarget, ProbeRsBackend, TargetTransport, build_read_plan,
    extract_samples_from_chunk,
};

const MAX_MCP_CONTENT_LENGTH: usize = 16 * 1024 * 1024; // 16 MiB DoS cap
const MAX_CAPTURE_VARIABLES: usize = 64;
/// Maximum total per-variable sample cells across one MCP capture (~64 MiB at 16 B/cell).
const MAX_CAPTURE_CELLS: usize = 4_000_000;
const MAX_SYMBOL_LIMIT: usize = 1000;
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

/// Configuration for launching `swdscope --mcp`.
#[derive(Debug, Clone, Default)]
pub struct McpServerConfig {
    pub elf_path: Option<PathBuf>,
    pub chip: Option<String>,
    pub probe_selector: Option<String>,
    pub swd_speed_khz: u32,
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
    #[serde(default = "default_auto_timeout_ms")]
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
        error: Some(JsonRpcError { code, message }),
    })
    .unwrap()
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
        let symbol_table = if let Some(path) = cfg.elf_path.as_deref() {
            Arc::new(parse_elf_file(path)?)
        } else {
            Arc::new(MockFocMotorTarget::build_symbol_table())
        };

        let (transport, is_mock): (Box<dyn TargetTransport>, bool) =
            if let Some(chip) = cfg.chip.as_deref() {
                // Fail fast when `--chip` is explicitly requested — NEVER silently substitute Mock hardware!
                let speed = if cfg.swd_speed_khz == 0 {
                    4000
                } else {
                    cfg.swd_speed_khz
                };
                let rtt_addr = symbol_table.resolve_path("_SEGGER_RTT").map(|v| v.address);
                let hw = ProbeRsBackend::connect_with_rtt_addr(
                    cfg.probe_selector.as_deref(),
                    chip,
                    speed,
                    true,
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
        })
    }

    /// Processes a single JSON-RPC 2.0 request and returns `Some(response)` (or `None` for notifications).
    pub fn handle_message(&mut self, raw_json: &str) -> Option<Value> {
        let value: Value = match serde_json::from_str(raw_json) {
            Ok(v) => v,
            Err(e) => {
                return Some(rpc_error(Value::Null, -32700, format!("Parse error: {e}")));
            }
        };
        let Some(obj) = value.as_object() else {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request".into()));
        };
        let id_present = obj.contains_key("id");
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        if let Some(id) = obj.get("id")
            && !(id.is_string() || id.is_number() || id.is_null())
        {
            return Some(rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: id must be a string, number, or null".into(),
            ));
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
        // Notifications have no `id` and expect no reply.
        if !id_present {
            return None;
        }
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        let response = match method {
            "initialize" => {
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
                    return Some(rpc_error(id, -32602, format!("Unknown tool: {name}")));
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
                                "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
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
                                "text": format!("Error: {e}")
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
                    message: format!("Method not found: {other}"),
                }),
            },
        };

        Some(serde_json::to_value(response).unwrap())
    }

    fn tool_definitions() -> Value {
        json!([
            {
                "name": "list_firmware_symbols",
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
                "description": "Sample target variables via coalesced reads and compute mean/min/max/peak-to-peak/RMS/dominant FFT peak. If step_target_iq is provided, step metrics (rise_time, overshoot_pct, settling_time_s) are computed relative to the step/trigger instant. CSV is a time-aligned table with at most downsample_points rows (LTTB-selected on the primary variable).",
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
                        "step_target_iq": { "type": "number", "description": "Optional step target for closed-loop PID tuning. Mock mode drives the virtual FOC motor; hardware mode writes this value to step_variable and writes step_baseline before capture." },
                        "step_variable": { "type": "string", "description": "Hardware mode only: canonical path of the target variable receiving the step (defaults to g_motor_ctrl.foc[0].target_iq if that symbol exists)." },
                        "step_baseline": { "type": "number", "description": "Value written to step_variable before capture/trigger in hardware mode (default 0)." },
                        "downsample_points": { "type": "integer", "minimum": 8, "maximum": 2048, "description": "Maximum CSV rows (8..=2048, default 64)" },
                        "trigger": {
                            "type": "object",
                            "additionalProperties": false,
                            "description": "Optional software trigger config. source_path defaults to the first variable in `variables`.",
                            "properties": {
                                "mode": { "type": "string", "enum": ["auto", "normal", "single"] },
                                "condition": { "type": "string", "enum": ["rising", "falling", "either", "window_enter", "window_exit"] },
                                "source_path": { "type": "string" },
                                "level": { "type": "number" },
                                "window_band": { "type": "number" },
                                "hysteresis": { "type": "number" },
                                "pre_trigger_ratio": { "type": "number" },
                                "window_seconds": { "type": "number" },
                                "auto_timeout_ms": { "type": "integer" }
                            }
                        }
                    }
                }
            },
            {
                "name": "write_variable",
                "description": "Live-write a scalar or bitfield variable directly into target MCU RAM (e.g. PID kp/ki/kd) without halting execution. Values must be finite and within the variable type range; out-of-range values are rejected rather than clamped. Bitfield writes are non-atomic RMW.",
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
                    "description": "Capture RTOS/ISR & variable counter events and write a new Perfetto .pftrace protobuf file inside the current working directory. Requires target-SDK trace packets (or mock mode), refuses to overwrite existing files, and refuses to write when no events were captured.",
                "inputSchema": {
                    "type": "object",
                    "required": ["output_path"],
                    "additionalProperties": false,
                    "properties": {
                        "output_path": { "type": "string", "description": "New relative path inside the current working directory ending with .pftrace (no absolute paths, '..', symlinks, Windows device names, or alternate data streams; existing files are not overwritten)." },
                        "duration_ms": { "type": "integer", "description": "Trace duration in ms (default 200)" }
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
        let elf_path = args.get("elf_path").and_then(Value::as_str);
        let filter = args.get("filter").and_then(Value::as_str).unwrap_or("");
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, MAX_SYMBOL_LIMIT as u64) as usize;

        if let Some(p) = elf_path {
            if !self.is_mock {
                bail!(
                    "list_firmware_symbols cannot switch ELF in hardware mode; restart the MCP server with the desired --elf"
                );
            }
            if p.eq_ignore_ascii_case("mock") || p.is_empty() {
                self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
            } else {
                let parsed = parse_elf_file(Path::new(p))?;
                self.symbol_table = Arc::new(parsed);
            }
            let mut mock = MockFocMotorTarget::from_symbol_table(&self.symbol_table);
            mock.set_auto_step_cycle(false);
            mock.set_glitch_enabled(false);
            self.transport = Box::new(mock);
        }

        let matches = self.symbol_table.filter_scalars(filter, limit);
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

        Ok(json!({
            "target": self.transport.target_name(),
            "count": symbols.len(),
            "symbols": symbols
        }))
    }

    fn tool_write_variable(&mut self, args: Value) -> Result<Value> {
        let path = args
            .get("canonical_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing canonical_path"))?;
        let val = args
            .get("value")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| anyhow::anyhow!("missing finite numeric value"))?;

        let var = self
            .symbol_table
            .resolve_path(path)
            .ok_or_else(|| anyhow::anyhow!("symbol '{path}' not found"))?;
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
        let raw = var.unapply_scaling(val);
        let typed = var
            .value_type
            .try_from_f64(raw)
            .map_err(|e| anyhow::anyhow!("invalid value for '{path}': {e}"))?;
        let expected = var.apply_scaling(typed.as_f64());

        // Send the original engineering value; the transport performs the same single
        // unscale -> strict typed conversion, avoiding double-rounding at scaled boundaries.
        self.transport.write_variable(&WriteCommand {
            var: var.clone(),
            value: ScalarValue::Float(val),
        })?;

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
            self.transport.read_memory_chunk(chunk, &mut buf)?;
            extract_samples_from_chunk(chunk, &buf)?.into_iter().next()
        } else {
            None
        };
        let readback = readback_sample.as_ref().map(|p| p.value);
        // Compare decoded typed values, not floats with a loose relative tolerance: integer,
        // bool and bitfield readbacks must be exact (and f32/f64 round-trip exactly here).
        let verified = readback_sample.as_ref().is_some_and(|p| p.raw == typed);

        Ok(json!({
            "canonical_path": path,
            "address": format!("0x{:08X}", var.address),
            "written": expected,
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
        let path = match explicit_var {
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
            .resolve_path(&path)
            .ok_or_else(|| anyhow::anyhow!("step_variable '{path}' not found"))?;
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
        var.value_type
            .try_from_f64(var.unapply_scaling(step_baseline))
            .map_err(|e| anyhow::anyhow!("invalid step_baseline for '{path}': {e}"))?;
        var.value_type
            .try_from_f64(var.unapply_scaling(step_target))
            .map_err(|e| anyhow::anyhow!("invalid step_target_iq for '{path}': {e}"))?;
        Ok((
            var.clone(),
            // Keep the original engineering values: transports apply unscale -> validate ->
            // encode once, avoiding double-rounding at scaled integer boundaries.
            ScalarValue::Float(step_baseline),
            ScalarValue::Float(step_target),
        ))
    }

    fn tool_capture_waveform_stats(&mut self, args: Value) -> Result<Value> {
        let raw_paths = args
            .get("variables")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("missing 'variables' string array"))?;
        let mut var_paths: Vec<String> = Vec::with_capacity(raw_paths.len());
        for v in raw_paths {
            let s = v
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("variables must contain only strings"))?;
            if var_paths.iter().any(|existing| existing == s) {
                bail!("duplicate variable '{s}' in variables array");
            }
            var_paths.push(s.to_string());
        }
        if var_paths.is_empty() {
            bail!("variables array must not be empty");
        }
        if var_paths.len() > MAX_CAPTURE_VARIABLES {
            bail!("too many variables requested (max {MAX_CAPTURE_VARIABLES})");
        }

        let arg_u64 = |name: &str, default: u64, min: u64, max: u64| -> Result<u64> {
            let raw = match args.get(name) {
                None | Some(Value::Null) => default,
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("'{name}' must be a non-negative integer"))?,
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
        if let Some(v) = args.get("step_target_iq").filter(|v| !v.is_null()) {
            let n = v
                .as_f64()
                .filter(|n| n.is_finite() && (-1e6..=1e6).contains(n))
                .ok_or_else(|| {
                    anyhow::anyhow!("step_target_iq must be a finite number within +-1e6")
                })?;
            step_target_iq = Some(n);
        }
        let step_baseline = match args.get("step_baseline").filter(|v| !v.is_null()) {
            None => 0.0,
            Some(v) => v
                .as_f64()
                .filter(|n| n.is_finite() && (-1e6..=1e6).contains(n))
                .ok_or_else(|| {
                    anyhow::anyhow!("step_baseline must be a finite number within +-1e6")
                })?,
        };
        let step_variable_arg = args.get("step_variable").and_then(Value::as_str);
        if step_target_iq.is_none() && step_variable_arg.is_some() {
            bail!("step_variable requires step_target_iq");
        }
        if step_target_iq.is_none() && args.get("step_baseline").filter(|v| !v.is_null()).is_some()
        {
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

        let plan = build_read_plan(&active_vars, 64, 1024, &self.symbol_table.memory_regions);
        let max_chunk = plan.iter().map(|c| c.byte_len).max().unwrap_or(64);
        let mut read_buf = vec![0u8; max_chunk];
        let dt_s = 1.0 / poll_rate_hz as f64;
        let requested_steps = ((duration_ms as f64 / 1000.0) * poll_rate_hz as f64)
            .round()
            .max(1.0) as usize;

        let mut trigger_engine = None;
        let mut prefill_steps = 0usize;
        let mut post_steps = 0usize;
        if let Some(t_val) = args.get("trigger").filter(|v| !v.is_null()) {
            let p: McpTriggerParams = serde_json::from_value(t_val.clone())
                .map_err(|e| anyhow::anyhow!("invalid trigger object: {e}"))?;
            p.validate()?;
            let (source_path, source_idx) = match p.source_path.as_deref() {
                Some(sp) => {
                    let idx = var_paths.iter().position(|vp| vp == sp).ok_or_else(|| {
                        anyhow::anyhow!(
                            "trigger.source_path '{sp}' is not one of the captured variables"
                        )
                    })?;
                    (sp.to_string(), idx)
                }
                None => (var_paths[0].clone(), 0),
            };
            let cfg = p.to_trigger_config(Some(source_path));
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
        let buffer_capacity = max_steps.next_power_of_two().max(64);
        let mut buffers: Vec<ChannelBuffer> = (0..active_vars.len())
            .map(|_| ChannelBuffer::with_capacity(buffer_capacity))
            .collect();

        let hardware_step = if !self.is_mock {
            match step_target_iq {
                Some(target) => {
                    Some(self.prepare_hardware_step(step_variable_arg, target, step_baseline)?)
                }
                None => None,
            }
        } else {
            None
        };
        let write_step_value =
            |transport: &mut Box<dyn TargetTransport>, var: &WatchVariable, eng: ScalarValue| {
                transport.write_variable(&WriteCommand {
                    var: var.clone(),
                    value: eng,
                })
            };
        let mut step_applied = false;
        let mut step_time_abs: Option<f64> = None;
        if let Some(target) = step_target_iq {
            if self.is_mock {
                let initial = if trigger_configured {
                    0.0
                } else {
                    target as f32
                };
                self.transport
                    .handle_special_cmd(&ControlCmd::TriggerStepResponse { target_iq: initial });
                if !trigger_configured {
                    step_applied = true;
                    step_time_abs = Some(0.0);
                }
            } else if let Some((var, baseline, _)) = &hardware_step {
                let value = if trigger_configured {
                    baseline
                } else {
                    &hardware_step.as_ref().unwrap().2
                };
                write_step_value(&mut self.transport, var, *value)?;
                if !trigger_configured {
                    step_applied = true;
                    step_time_abs = Some(0.0);
                }
            }
        }

        let mut triggered = false;
        let mut steps_run = 0usize;
        let start_wall = std::time::Instant::now();
        while steps_run < max_steps {
            let step = steps_run;
            if trigger_configured
                && step == step_at
                && let Some(target) = step_target_iq
            {
                if self.is_mock {
                    self.transport
                        .handle_special_cmd(&ControlCmd::TriggerStepResponse {
                            target_iq: target as f32,
                        });
                    step_time_abs = Some(step as f64 * dt_s);
                } else if let Some((var, _, target_value)) = &hardware_step {
                    write_step_value(&mut self.transport, var, *target_value)?;
                    step_time_abs = Some(start_wall.elapsed().as_secs_f64());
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
                self.transport
                    .read_memory_chunk(chunk, &mut read_buf[..chunk.byte_len])?;
                let pts = extract_samples_from_chunk(chunk, &read_buf[..chunk.byte_len])?;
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
                let (ts, ys) = buffers[idx].extract_recent(steps_run);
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
            "poll_rate_hz": poll_rate_hz,
            "coalesced_chunks": plan.len(),
            "triggered": triggered,
            "trigger_incomplete": trigger_configured && !triggered,
            "samples_captured": steps_run,
            "step_applied": step_applied,
            "step_variable": hardware_step.as_ref().map(|(v, _, _)| v.canonical_path.clone()),
            "stats": stats_map,
            "csv": csv
        }))
    }

    fn tool_export_perfetto_trace(&mut self, args: Value) -> Result<Value> {
        let output_path = args
            .get("output_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing output_path"))?;
        validate_safe_pftrace_path(output_path)?;

        let duration_ms = args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(200)
            .clamp(10, 5000);

        let mut logs = Vec::new();
        let mut traces: Vec<TraceEvent> = Vec::new();
        let mut sdk_bytes = Vec::new();
        let mut sdk_decoder = TargetSdkDecoder::new();

        let dt_s = 0.001;
        let wall_start = std::time::Instant::now();
        for step in 0..duration_ms {
            let now_s = if self.is_mock {
                self.transport.tick(dt_s);
                step as f64 * dt_s
            } else {
                wall_start.elapsed().as_secs_f64()
            };
            sdk_bytes.clear();
            self.transport
                .poll_auxiliary(now_s, &mut logs, &mut traces, &mut sdk_bytes);
            if !sdk_bytes.is_empty() {
                for pkt in sdk_decoder.feed_bytes(&sdk_bytes) {
                    if let TargetSdkPacket::Trace(ev) = pkt {
                        traces.push(ev);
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
        if traces.is_empty() {
            bail!(
                "no trace events were captured; on hardware, configure target-SDK SWDSCOPE_TRACE_* packets on RTT Up-Channel 1 (mock mode generates demo traces automatically)"
            );
        }
        // Revalidate immediately before creating the file (the parent directory or final
        // component may have changed during the capture), then create_new so an existing
        // file or symlink is never followed/truncated.
        let validated_path = validate_safe_pftrace_path(output_path)?;
        let payload = swdscope_trace::encode_pftrace(&traces);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&validated_path)
            .map_err(|e| {
                anyhow::anyhow!(
                    "cannot create output_path '{}' (existing files are not overwritten): {e}",
                    validated_path.display()
                )
            })?;
        if let Err(e) = file.write_all(&payload) {
            drop(file);
            let _ = std::fs::remove_file(&validated_path);
            return Err(e.into());
        }
        file.sync_all()?;
        let bytes_written = payload.len();

        Ok(json!({
            "output_path": validated_path.display().to_string(),
            "event_count": traces.len(),
            "bytes_written": bytes_written
        }))
    }
}

/// Builds a time-aligned CSV table using LTTB on the primary series and interpolation for
/// secondary channels. Output rows are capped at `max_rows`, with blanks outside a channel's
/// observed time range instead of clamping stale endpoint values.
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
        let mut row = format!("{t:.6}");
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
                row.push_str(&format!("{y:.5}"));
            }
        }
        rows.push(row);
    }
    format!("{header}\n{}", rows.join("\n"))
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

/// Enforces a relative `.pftrace` path confined to the MCP server's working directory.
fn validate_safe_pftrace_path(raw: &str) -> Result<PathBuf> {
    if raw.trim() != raw {
        anyhow::bail!("output_path must not start or end with whitespace");
    }
    let path = PathBuf::from(raw);
    if path.as_os_str().is_empty() {
        anyhow::bail!("output_path must not be empty");
    }
    if path.is_absolute() {
        anyhow::bail!("output_path must be relative to the MCP server working directory");
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("output_path components must be valid UTF-8"))?;
                if text.contains(':') {
                    anyhow::bail!(
                        "output_path must not contain ':' (drive prefixes or alternate data streams)"
                    );
                }
                if text.ends_with('.') || text.ends_with(' ') {
                    anyhow::bail!("output_path components must not end with '.' or space");
                }
                let stem = text.split('.').next().unwrap_or(text).to_ascii_uppercase();
                let mut stem_chars = stem.chars();
                let prefix: String = stem_chars.by_ref().take(3).collect();
                let device_digit = matches!(prefix.as_str(), "COM" | "LPT")
                    && matches!(
                        stem_chars.next(),
                        Some('1' | '2' | '3' | '4' | '5' | '6' | '7' | '8' | '9' | '¹' | '²' | '³')
                    );
                let reserved = matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
                ) || device_digit;
                if reserved {
                    anyhow::bail!(
                        "output_path must not use a reserved Windows device name ('{text}')"
                    );
                }
                clean.push(part);
            }
            Component::CurDir => {}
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
    let cwd = std::env::current_dir()?.canonicalize()?;
    let parent = clean
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_abs = cwd
        .join(parent)
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("output directory does not exist or is inaccessible: {e}"))?;
    if !parent_abs.starts_with(&cwd) {
        anyhow::bail!("output directory escapes the MCP server working directory");
    }
    let file_name = clean
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("output_path must name a file"))?;
    let final_path = parent_abs.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&final_path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to write output_path through a symlink");
        }
        if meta.is_dir() {
            anyhow::bail!("output_path refers to a directory");
        }
    }
    Ok(final_path)
}

/// Runs the MCP server reading JSON-RPC 2.0 requests from `stdin` and writing responses to `stdout`.
/// Automatically supports both NDJSON (line-delimited) and `Content-Length` framed MCP transports.
fn read_bounded_line<R: BufRead>(reader: &mut R, line: &mut String, max: usize) -> Result<usize> {
    line.clear();
    let n = {
        // Bound allocation *before* reading instead of checking afterwards.
        let mut limited = (&mut *reader).take((max.saturating_add(2)) as u64);
        limited.read_line(line)?
    };
    if n > max {
        bail!("MCP input line exceeded maximum allowed size ({max} bytes)");
    }
    Ok(n)
}

pub fn run_stdio_mcp_server(cfg: McpServerConfig) -> Result<()> {
    let mut server = McpServer::new(cfg)?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    let mut line = String::new();
    loop {
        let n = read_bounded_line(&mut reader, &mut line, MAX_MCP_CONTENT_LENGTH)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check if LSP/Content-Length framed or NDJSON line-delimited
        let content_length_prefix = {
            let lower = trimmed.to_ascii_lowercase();
            lower
                .strip_prefix("content-length:")
                .map(|_| trimmed.len() - lower.len() + "content-length:".len())
        };
        let (body, use_content_length) = if let Some(prefix_len) = content_length_prefix {
            let len: usize = trimmed[prefix_len..]
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid Content-Length header"))?;
            if len > MAX_MCP_CONTENT_LENGTH {
                anyhow::bail!(
                    "MCP Content-Length {len} exceeds maximum allowed {MAX_MCP_CONTENT_LENGTH} bytes"
                );
            }
            // Consume remaining headers until empty line
            const MAX_MCP_HEADER_BYTES: usize = 8 * 1024;
            let mut header_bytes = 0usize;
            loop {
                let hn = read_bounded_line(&mut reader, &mut line, MAX_MCP_HEADER_BYTES)?;
                if hn == 0 {
                    break;
                }
                header_bytes += hn;
                if header_bytes > MAX_MCP_HEADER_BYTES || line.trim().is_empty() {
                    break;
                }
            }
            let mut buf = vec![0u8; len];
            std::io::Read::read_exact(&mut reader, &mut buf)?;
            (String::from_utf8_lossy(&buf).into_owned(), true)
        } else {
            (trimmed.to_string(), false)
        };

        if let Some(reply) = server.handle_message(&body) {
            let encoded = serde_json::to_string(&reply)?;
            if use_content_length {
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
}
