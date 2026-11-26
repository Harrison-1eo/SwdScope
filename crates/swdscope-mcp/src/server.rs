use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swdscope_core::{
    ActiveVar, ControlCmd, ScalarValue, SymbolTable, TraceEvent, TriggerCondition, TriggerConfig,
    TriggerMode, VariableId, WriteCommand,
};
use swdscope_elf::parse_elf_file;
use swdscope_protocol::{TargetSdkDecoder, TargetSdkPacket};
use swdscope_timeseries::{
    ChannelBuffer, TriggerEngine, compute_waveform_stats, lttb_downsample_buffer,
};
use swdscope_trace::write_pftrace_file;
use swdscope_transport::{
    MockFocMotorTarget, ProbeRsBackend, TargetTransport, build_read_plan,
    extract_samples_from_chunk,
};

const MAX_MCP_CONTENT_LENGTH: usize = 16 * 1024 * 1024; // 16 MiB DoS cap
const MAX_CAPTURE_VARIABLES: usize = 64;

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
struct McpTriggerParams {
    #[serde(default)]
    mode: TriggerMode,
    #[serde(default)]
    condition: TriggerCondition,
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default)]
    level: f64,
    #[serde(default = "default_hyst")]
    hysteresis: f64,
    #[serde(default = "default_pre")]
    pre_trigger_ratio: f64,
    #[serde(default = "default_win_s")]
    window_seconds: f64,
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

/// Standard JSON-RPC 2.0 MCP Server exposing SwdScope symbol inspection,
/// waveform/step-response capture, live RAM parameter tuning, and Perfetto trace export.
pub struct McpServer {
    symbol_table: Arc<SymbolTable>,
    transport: Box<dyn TargetTransport>,
    is_mock: bool,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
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

impl McpServer {
    pub fn new(cfg: McpServerConfig) -> Result<Self> {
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
        let req: JsonRpcRequest = match serde_json::from_str(raw_json) {
            Ok(r) => r,
            Err(e) => {
                return Some(
                    serde_json::to_value(JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: Value::Null,
                        result: None,
                        error: Some(JsonRpcError {
                            code: -32700,
                            message: format!("Parse error: {e}"),
                        }),
                    })
                    .unwrap(),
                );
            }
        };

        // Notifications have no `id` and expect no reply.
        let id = req.id?;

        let response = match req.method.as_str() {
            "initialize" => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "swdscope",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                })),
                error: None,
            },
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
                let name = req.params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = req
                    .params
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
                "description": "Parse an ELF firmware binary (or the built-in virtual FOC motor when elf_path is omitted or 'mock') and list observable RAM/Flash variables matching an optional filter.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "elf_path": { "type": "string", "description": "Optional path to .elf binary (or 'mock')" },
                        "filter": { "type": "string", "description": "Case-insensitive substring filter" },
                        "limit": { "type": "integer", "description": "Maximum symbols returned (default 100)" }
                    }
                }
            },
            {
                "name": "capture_waveform_stats",
                "description": "Sample target variables via coalesced reads, compute mean/min/max/peak-to-peak/RMS/rise_time/overshoot_pct/settling_time/dominant FFT peak, and return LTTB-downsampled CSV.",
                "inputSchema": {
                    "type": "object",
                    "required": ["variables"],
                    "properties": {
                        "variables": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Canonical symbol paths (max 64, e.g. ['g_motor_ctrl.foc[0].i_q'])"
                        },
                        "duration_ms": { "type": "integer", "description": "Capture duration in milliseconds (default 350)" },
                        "poll_rate_hz": { "type": "integer", "description": "Sampling rate in Hz (default 1000)" },
                        "step_target_iq": { "type": "number", "description": "Optional step excitation target_iq (for closed-loop PID tuning)" },
                        "downsample_points": { "type": "integer", "description": "Max LTTB CSV points per series (default 64)" },
                        "trigger": {
                            "type": "object",
                            "description": "Optional software trigger config (level, condition, mode, source_path, window_seconds)"
                        }
                    }
                }
            },
            {
                "name": "write_variable",
                "description": "Live-write a scalar or bitfield variable directly into target MCU RAM (e.g. PID kp/ki/kd) without halting execution.",
                "inputSchema": {
                    "type": "object",
                    "required": ["canonical_path", "value"],
                    "properties": {
                        "canonical_path": { "type": "string" },
                        "value": { "type": "number" }
                    }
                }
            },
            {
                "name": "export_perfetto_trace",
                "description": "Capture RTOS/ISR & variable counter events and write a Perfetto .pftrace protobuf file (must end with .pftrace without '..' traversal).",
                "inputSchema": {
                    "type": "object",
                    "required": ["output_path"],
                    "properties": {
                        "output_path": { "type": "string" },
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
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;

        if let Some(p) = elf_path {
            if p.eq_ignore_ascii_case("mock") || p.is_empty() {
                self.symbol_table = Arc::new(MockFocMotorTarget::build_symbol_table());
            } else {
                let parsed = parse_elf_file(Path::new(p))?;
                self.symbol_table = Arc::new(parsed);
            }
            if self.is_mock {
                let mut mock = MockFocMotorTarget::from_symbol_table(&self.symbol_table);
                mock.set_auto_step_cycle(false);
                mock.set_glitch_enabled(false);
                self.transport = Box::new(mock);
            }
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

        // Pass engineering float directly; transport unscales before integer clamping.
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
        let readback = if let Some(chunk) = plan.first() {
            let mut buf = vec![0u8; chunk.byte_len];
            self.transport.read_memory_chunk(chunk, &mut buf)?;
            extract_samples_from_chunk(chunk, &buf)?
                .first()
                .map(|p| p.value)
                .unwrap_or(val)
        } else {
            val
        };

        Ok(json!({
            "canonical_path": path,
            "address": format!("0x{:08X}", var.address),
            "written": val,
            "readback": readback,
            "non_atomic_rmw": var.value_type.is_bitfield()
        }))
    }

    fn tool_capture_waveform_stats(&mut self, args: Value) -> Result<Value> {
        let var_paths: Vec<String> = args
            .get("variables")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("missing 'variables' string array"))?
            .iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect();
        if var_paths.is_empty() {
            anyhow::bail!("variables array must not be empty");
        }
        if var_paths.len() > MAX_CAPTURE_VARIABLES {
            anyhow::bail!("too many variables requested (max {MAX_CAPTURE_VARIABLES})");
        }

        let duration_ms = args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(350)
            .clamp(10, 10_000);
        let poll_rate_hz = args
            .get("poll_rate_hz")
            .and_then(Value::as_u64)
            .unwrap_or(1000)
            .clamp(50, 20_000);
        let downsample_pts = args
            .get("downsample_points")
            .and_then(Value::as_u64)
            .unwrap_or(64)
            .clamp(8, 2048) as usize;

        let step_target_iq = args.get("step_target_iq").and_then(Value::as_f64);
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

        let total_steps = ((duration_ms as f64 / 1000.0) * poll_rate_hz as f64).round() as usize;
        let dt_s = 1.0 / poll_rate_hz as f64;

        let mut buffers: Vec<ChannelBuffer> = (0..active_vars.len())
            .map(|_| ChannelBuffer::with_capacity(total_steps.next_power_of_two().max(64)))
            .collect();

        // Optional partial software trigger config
        let mut pre_trigger_delay_steps: usize = 0;
        let mut trigger_engine = if let Some(t_val) = args.get("trigger") {
            let p: McpTriggerParams = serde_json::from_value(t_val.clone())
                .map_err(|e| anyhow::anyhow!("invalid trigger object: {e}"))?;
            let cfg = TriggerConfig {
                enabled: true,
                mode: p.mode,
                condition: p.condition,
                source_path: p.source_path.clone(),
                level: p.level,
                hysteresis: p.hysteresis,
                pre_trigger_ratio: p.pre_trigger_ratio,
                window_seconds: p.window_seconds,
                ..Default::default()
            };
            let pre_s = cfg.window_seconds.max(1e-3) * cfg.pre_trigger_ratio.clamp(0.05, 0.90);
            pre_trigger_delay_steps = ((pre_s * poll_rate_hz as f64).ceil() as usize) + 2;
            let src_id = cfg
                .source_path
                .as_ref()
                .and_then(|sp| var_paths.iter().position(|vp| vp == sp))
                .map(|i| VariableId(i as u32))
                .or(Some(VariableId(0)));
            Some(TriggerEngine::new(cfg, src_id))
        } else {
            None
        };

        // If step excitation is requested without a trigger, fire immediately;
        // with a trigger, hold at 0A during pre-trigger fill and fire the step right once armed!
        if let Some(step_iq) = step_target_iq {
            if trigger_engine.is_some() {
                self.transport
                    .handle_special_cmd(&ControlCmd::TriggerStepResponse { target_iq: 0.0 });
            } else {
                self.transport
                    .handle_special_cmd(&ControlCmd::TriggerStepResponse {
                        target_iq: step_iq as f32,
                    });
            }
        }

        let mut triggered = false;
        let start_wall = std::time::Instant::now();
        for step in 0..total_steps {
            if let Some(step_iq) = step_target_iq
                && trigger_engine.is_some()
                && step == pre_trigger_delay_steps
            {
                self.transport
                    .handle_special_cmd(&ControlCmd::TriggerStepResponse {
                        target_iq: step_iq as f32,
                    });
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

            if !self.is_mock {
                let target_elapsed = std::time::Duration::from_secs_f64((step + 1) as f64 * dt_s);
                if let Some(rem) = target_elapsed.checked_sub(start_wall.elapsed()) {
                    std::thread::sleep(rem);
                }
            }
        }

        let mut stats_map = serde_json::Map::new();
        let mut csv_lines = vec![format!("time_s,{}", var_paths.join(","))];

        // If a trigger snapshot was captured, report stats & CSV aligned to that trigger window!
        if let Some(snap) = trigger_engine
            .as_ref()
            .and_then(|t| t.latest_snapshot())
            .filter(|_| triggered)
        {
            for (idx, path) in var_paths.iter().enumerate() {
                if let Some(pts) = snap.channels.get(&VariableId(idx as u32)) {
                    let ts: Vec<f64> = pts.iter().map(|p| p[0]).collect();
                    let ys: Vec<f64> = pts.iter().map(|p| p[1]).collect();
                    if let Some(st) = compute_waveform_stats(&ts, &ys) {
                        stats_map.insert(path.clone(), serde_json::to_value(st)?);
                    }
                }
            }
            if let Some(primary) = snap.channels.get(&VariableId(0)) {
                let step_stride = (primary.len() / downsample_pts.max(1)).max(1);
                for (i, pt) in primary.iter().enumerate().step_by(step_stride) {
                    let mut row = format!("{:.6}", pt[0]);
                    for idx in 0..var_paths.len() {
                        let y = snap
                            .channels
                            .get(&VariableId(idx as u32))
                            .and_then(|v| v.get(i))
                            .map(|p| p[1])
                            .unwrap_or(f64::NAN);
                        row.push_str(&format!(",{y:.5}"));
                    }
                    csv_lines.push(row);
                }
            }
        } else {
            for (idx, path) in var_paths.iter().enumerate() {
                let (ts, ys) = buffers[idx].extract_recent(total_steps);
                if let Some(st) = compute_waveform_stats(&ts, &ys) {
                    stats_map.insert(path.clone(), serde_json::to_value(st)?);
                }
            }
            if let Some((t0, t1)) = buffers[0].time_bounds() {
                let down = lttb_downsample_buffer(&buffers[0], t0, t1, downsample_pts);
                for pt in down {
                    let mut row = format!("{:.6}", pt[0]);
                    for buf in &buffers {
                        let y = buf.sample_at_time(pt[0]).unwrap_or(f64::NAN);
                        row.push_str(&format!(",{y:.5}"));
                    }
                    csv_lines.push(row);
                }
            }
        }

        Ok(json!({
            "duration_ms": duration_ms,
            "poll_rate_hz": poll_rate_hz,
            "coalesced_chunks": plan.len(),
            "triggered": triggered,
            "stats": stats_map,
            "csv": csv_lines.join("\n")
        }))
    }

    fn tool_export_perfetto_trace(&mut self, args: Value) -> Result<Value> {
        let output_path = args
            .get("output_path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing output_path"))?;
        let validated_path = validate_safe_pftrace_path(output_path)?;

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
        let bytes_written = write_pftrace_file(&traces, &validated_path)?;

        Ok(json!({
            "output_path": validated_path.display().to_string(),
            "event_count": traces.len(),
            "bytes_written": bytes_written
        }))
    }
}

/// Enforces `.pftrace` extension and rejects `..` path traversal to prevent arbitrary file overwrite.
fn validate_safe_pftrace_path(raw: &str) -> Result<PathBuf> {
    let path = PathBuf::from(raw.trim());
    if path.as_os_str().is_empty() {
        anyhow::bail!("output_path must not be empty");
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        anyhow::bail!("output_path must not contain '..' traversal segments");
    }
    let ext_ok = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pftrace"));
    if !ext_ok {
        anyhow::bail!("output_path must end with '.pftrace'");
    }
    Ok(path)
}

/// Runs the MCP server reading JSON-RPC 2.0 requests from `stdin` and writing responses to `stdout`.
/// Automatically supports both NDJSON (line-delimited) and `Content-Length` framed MCP transports.
pub fn run_stdio_mcp_server(cfg: McpServerConfig) -> Result<()> {
    let mut server = McpServer::new(cfg)?;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        if line.len() > MAX_MCP_CONTENT_LENGTH {
            anyhow::bail!("MCP JSON-RPC line exceeded maximum allowed size");
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check if LSP/Content-Length framed or NDJSON line-delimited
        let (body, use_content_length) = if let Some(rest) = trimmed.strip_prefix("Content-Length:")
        {
            let len: usize = rest
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid Content-Length header"))?;
            if len > MAX_MCP_CONTENT_LENGTH {
                anyhow::bail!(
                    "MCP Content-Length {len} exceeds maximum allowed {MAX_MCP_CONTENT_LENGTH} bytes"
                );
            }
            // Consume remaining headers until empty line
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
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
}
