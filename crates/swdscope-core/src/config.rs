use std::collections::HashSet;
use std::io::Read;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::memory::MemoryRegion;

/// Oscilloscope trigger mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerMode {
    #[default]
    Auto,
    Normal,
    Single,
}

/// Oscilloscope trigger condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerCondition {
    #[default]
    Rising,
    Falling,
    Either,
    WindowEnter,
    WindowExit,
}

/// Configuration for the software digital trigger engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TriggerConfig {
    pub enabled: bool,
    pub mode: TriggerMode,
    pub condition: TriggerCondition,
    /// Canonical path of the trigger source variable.
    pub source_path: Option<String>,
    /// Primary trigger threshold level.
    pub level: f64,
    /// Secondary level or half-band for window triggers.
    #[serde(default = "default_window_band")]
    pub window_band: f64,
    /// Hysteresis band to reject noise jitter around threshold.
    #[serde(default = "default_hysteresis")]
    pub hysteresis: f64,
    /// Fraction of capture window before trigger (`0.05 ..= 0.90`, default `0.20`).
    #[serde(default = "default_pre_trigger_ratio")]
    pub pre_trigger_ratio: f64,
    /// Total capture window length in seconds.
    #[serde(default = "default_window_seconds")]
    pub window_seconds: f64,
    /// Auto-roll timeout in milliseconds when no trigger occurs.
    #[serde(default = "default_auto_timeout_ms")]
    pub auto_timeout_ms: u64,
}

fn default_window_band() -> f64 {
    0.5
}
fn default_hysteresis() -> f64 {
    0.05
}
fn default_pre_trigger_ratio() -> f64 {
    0.20
}
fn default_window_seconds() -> f64 {
    0.25
}
fn default_auto_timeout_ms() -> u64 {
    150
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: TriggerMode::Auto,
            condition: TriggerCondition::Rising,
            source_path: None,
            level: 4.5,
            window_band: default_window_band(),
            hysteresis: default_hysteresis(),
            pre_trigger_ratio: default_pre_trigger_ratio(),
            window_seconds: default_window_seconds(),
            auto_timeout_ms: default_auto_timeout_ms(),
        }
    }
}

/// Transport source selection stored in `swdscope.yaml`.
///
/// Serialization keeps the compact `kind: mock_foc_motor` form. Deserialization
/// deliberately goes through a private struct-variant enum so that unknown keys
/// are rejected for **every** transport kind, including the field-less Mock
/// variant (serde's unit-variant handling would otherwise ignore them).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportKindConfig {
    #[default]
    MockFocMotor,
    ProbeRs {
        #[serde(default)]
        probe_selector: Option<String>,
        #[serde(default = "default_chip")]
        chip: String,
        #[serde(default = "default_swd_speed_khz")]
        speed_khz: u32,
        #[serde(default = "default_true")]
        enable_rtt: bool,
    },
    Serial {
        port: String,
        #[serde(default = "default_baudrate")]
        baudrate: u32,
        #[serde(default)]
        protocol_yaml: Option<PathBuf>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TransportKindConfigDe {
    MockFocMotor {},
    ProbeRs {
        #[serde(default)]
        probe_selector: Option<String>,
        #[serde(default = "default_chip")]
        chip: String,
        #[serde(default = "default_swd_speed_khz")]
        speed_khz: u32,
        #[serde(default = "default_true")]
        enable_rtt: bool,
    },
    Serial {
        port: String,
        #[serde(default = "default_baudrate")]
        baudrate: u32,
        #[serde(default)]
        protocol_yaml: Option<PathBuf>,
    },
}

impl<'de> Deserialize<'de> for TransportKindConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match TransportKindConfigDe::deserialize(deserializer)? {
            TransportKindConfigDe::MockFocMotor {} => TransportKindConfig::MockFocMotor,
            TransportKindConfigDe::ProbeRs {
                probe_selector,
                chip,
                speed_khz,
                enable_rtt,
            } => TransportKindConfig::ProbeRs {
                probe_selector,
                chip,
                speed_khz,
                enable_rtt,
            },
            TransportKindConfigDe::Serial {
                port,
                baudrate,
                protocol_yaml,
            } => TransportKindConfig::Serial {
                port,
                baudrate,
                protocol_yaml,
            },
        })
    }
}

fn default_chip() -> String {
    "STM32G474RETx".to_string()
}
fn default_swd_speed_khz() -> u32 {
    4000
}
fn default_baudrate() -> u32 {
    2_000_000
}

/// Per-channel display & live-tuning metadata persisted in `swdscope.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelConfig {
    pub canonical_path: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default = "default_color")]
    pub color: [u8; 3],
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub tune_min: Option<f64>,
    #[serde(default)]
    pub tune_max: Option<f64>,
    #[serde(default)]
    pub tune_step: Option<f64>,
}

fn default_true() -> bool {
    true
}
fn default_color() -> [u8; 3] {
    [56, 189, 248]
}

/// Root engineering project configuration (`swdscope.yaml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    #[serde(default = "default_project_name")]
    pub name: String,
    #[serde(default)]
    pub transport: TransportKindConfig,
    #[serde(default)]
    pub elf_path: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub elf_auto_reload: bool,
    #[serde(default = "default_poll_rate_hz")]
    pub poll_rate_hz: u32,
    #[serde(default = "default_max_coalesce_gap")]
    pub max_coalesce_gap_bytes: u64,
    #[serde(default = "default_max_coalesce_chunk")]
    pub max_coalesce_chunk_bytes: usize,
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    #[serde(default)]
    pub trigger: TriggerConfig,
    #[serde(default)]
    pub memory_regions: Vec<MemoryRegion>,
    /// Optional serialized UI tile layout (JSON/YAML string).
    #[serde(default)]
    pub ui_layout: Option<String>,
    /// Optional FFT channel binding: `proto:<name>` for a dynamic channel or a
    /// canonical symbol path for a watched channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fft_source: Option<String>,
    /// Optional XY horizontal channel binding (same addressing as `fft_source`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_x_source: Option<String>,
    /// Optional XY vertical channel binding (same addressing as `fft_source`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_y_source: Option<String>,
}

fn default_project_name() -> String {
    "SwdScope Project".to_string()
}
fn default_poll_rate_hz() -> u32 {
    2000
}
fn default_max_coalesce_gap() -> u64 {
    64
}
fn default_max_coalesce_chunk() -> usize {
    1024
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: default_project_name(),
            transport: TransportKindConfig::default(),
            elf_path: None,
            elf_auto_reload: true,
            poll_rate_hz: default_poll_rate_hz(),
            max_coalesce_gap_bytes: default_max_coalesce_gap(),
            max_coalesce_chunk_bytes: default_max_coalesce_chunk(),
            channels: Vec::new(),
            trigger: TriggerConfig::default(),
            memory_regions: Vec::new(),
            ui_layout: None,
            fft_source: None,
            xy_x_source: None,
            xy_y_source: None,
        }
    }
}

/// Maximum UTF-8 byte length of a channel's display alias.
pub const MAX_CHANNEL_ALIAS_BYTES: usize = 256;
/// Maximum UTF-8 byte length of a channel's display unit.
pub const MAX_CHANNEL_UNIT_BYTES: usize = 64;
/// Maximum byte length of a persisted channel binding/source reference.
pub const MAX_SOURCE_REF_BYTES: usize = 512;
/// Maximum byte length of a serial port name or probe selector.
pub const MAX_TRANSPORT_SELECTOR_BYTES: usize = 256;
/// Maximum nesting depth of flow/block collections accepted by the YAML preflight scanner.
pub const MAX_YAML_FLOW_DEPTH: usize = 128;
/// Upper bound on YAML events inspected for one configuration input. The
/// budget is cumulative over the entire event stream, including every document
/// in a multi-document input. A project has at most 128 channels and a 1 MiB
/// layout string, so a legitimate configuration is far below this budget; the
/// cap only bounds adversarial, event-dense input.
const MAX_YAML_PREFLIGHT_EVENTS: usize = 1_000_000;

fn check_bounded_text(
    field: &str,
    value: &str,
    max_bytes: usize,
    require_nonempty: bool,
) -> Result<()> {
    if value.len() > max_bytes {
        return Err(crate::SwdScopeError::Protocol(format!(
            "{field} must be at most {max_bytes} UTF-8 bytes"
        )));
    }
    if require_nonempty && value.trim().is_empty() {
        return Err(crate::SwdScopeError::Protocol(format!(
            "{field} must not be empty"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(crate::SwdScopeError::Protocol(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(())
}

/// Remove exactly one leading UTF-8 BOM (U+FEFF) before YAML parsing.
///
/// libyaml's reader accepts a BOM at a stream boundary, but older serde_yaml
/// deserializers can mistake it for a second document when followed by a
/// multi-key mapping. Loaders therefore strip one BOM from the decoded string
/// before both preflight parsing and deserialization.
pub fn strip_yaml_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Owned libyaml parser whose input buffer must outlive it.
///
/// `libyaml-rs` is the same pure-Rust libyaml implementation used by
/// `yaml_serde`. Driving its event API directly lets us reject YAML aliases
/// before a serde loader materializes them. This is the security boundary; do
/// not replace it with pattern matching over source text, which must understand
/// every YAML quoting, comment and line-break rule to be sound.
struct YamlEventParser<'a> {
    parser: Box<MaybeUninit<libyaml_rs::yaml_parser_t>>,
    _input: PhantomData<&'a [u8]>,
}

impl<'a> YamlEventParser<'a> {
    fn new(input: &'a [u8]) -> std::result::Result<Self, ()> {
        let mut parser = Box::new(MaybeUninit::<libyaml_rs::yaml_parser_t>::uninit());
        // SAFETY: `parser` is a valid, writable, properly aligned allocation for
        // `yaml_parser_t`. `yaml_parser_initialize` either fully initializes it
        // (and we then own cleanup through Drop) or returns failure, in which
        // case we do not construct the guard and do not call parser routines.
        if unsafe { libyaml_rs::yaml_parser_initialize(parser.as_mut_ptr()) }.fail {
            return Err(());
        }
        let mut guard = Self {
            parser,
            _input: PhantomData,
        };
        // SAFETY: the parser was initialized above. UTF-8 is forced so the
        // parser cannot interpret bytes as another encoding; the input
        // pointer remains valid until this guard is dropped because `'a`
        // borrows the slice in `new`.
        unsafe {
            libyaml_rs::yaml_parser_set_encoding(
                guard.parser_ptr(),
                libyaml_rs::yaml_encoding_t::YAML_UTF8_ENCODING,
            );
            libyaml_rs::yaml_parser_set_input_string(
                guard.parser_ptr(),
                input.as_ptr(),
                input.len() as u64,
            );
        }
        Ok(guard)
    }

    fn parser_ptr(&mut self) -> *mut libyaml_rs::yaml_parser_t {
        // `Box<MaybeUninit<T>>::as_mut_ptr` goes through `&mut self`, so the
        // parser is only ever written through an exclusive borrow. Never cast
        // the shared `as_ptr()` here: libyaml mutates parser state on every
        // call (including `set_input_string` and `parse`).
        self.parser.as_mut_ptr()
    }
}

impl Drop for YamlEventParser<'_> {
    fn drop(&mut self) {
        // SAFETY: the guard is only constructed after a successful
        // `yaml_parser_initialize`, and the pointer is never freed elsewhere.
        unsafe {
            libyaml_rs::yaml_parser_delete(self.parser_ptr());
        }
    }
}

/// One successfully parsed libyaml event; deletion is guaranteed on all paths.
struct YamlEvent {
    raw: MaybeUninit<libyaml_rs::yaml_event_t>,
}

impl YamlEvent {
    fn next(parser: &mut YamlEventParser<'_>) -> std::result::Result<Self, ()> {
        let mut raw = MaybeUninit::<libyaml_rs::yaml_event_t>::uninit();
        // SAFETY: the parser is live and exclusively borrowed. libyaml
        // initializes the event only when it reports success; on failure the
        // event is not wrapped and must not be passed to `yaml_event_delete`.
        if unsafe { libyaml_rs::yaml_parser_parse(parser.parser_ptr(), raw.as_mut_ptr()) }.fail {
            return Err(());
        }
        Ok(Self { raw })
    }

    fn kind(&self) -> libyaml_rs::yaml_event_type_t {
        // SAFETY: `next` only returns Self after a successful parse, which
        // fully initializes the event including its `type_` tag.
        unsafe { (*self.raw.as_ptr()).type_ }
    }
}

impl Drop for YamlEvent {
    fn drop(&mut self) {
        // SAFETY: the event was produced successfully by libyaml and has not
        // been deleted yet; this releases anchors, tags and scalar buffers.
        unsafe {
            libyaml_rs::yaml_event_delete(self.raw.as_mut_ptr());
        }
    }
}

/// Preflight check for untrusted project/configuration YAML.
///
/// A real libyaml parser turns the document into events without expanding
/// aliases. Any `YAML_ALIAS_EVENT` is rejected before `serde_yaml` is called, so
/// alias-anchor expansion cannot allocate a materialized document and exhaust
/// memory. Because the decision is made from parser events it is unaffected by
/// quoted scalars, block scalars, CR-only or Unicode line breaks, comments, or
/// any other YAML syntax that a hand-written lexer would have to reproduce.
///
/// Anchors without aliases are harmless and accepted. Collection nesting and
/// total event count are bounded to keep the recursive typed deserializer
/// stack-safe and the scan time bounded. The event budget spans the complete
/// input stream (multiple documents share the same 1,000,000-event allowance).
pub fn validate_yaml_text_safety(text: &str) -> Result<()> {
    use libyaml_rs::yaml_event_type_t::{
        YAML_ALIAS_EVENT, YAML_MAPPING_END_EVENT, YAML_MAPPING_START_EVENT,
        YAML_SEQUENCE_END_EVENT, YAML_SEQUENCE_START_EVENT, YAML_STREAM_END_EVENT,
    };

    let text = strip_yaml_bom(text);
    let mut parser = YamlEventParser::new(text.as_bytes()).map_err(|()| {
        crate::SwdScopeError::Protocol(
            "could not initialize the YAML safety parser (out of memory)".into(),
        )
    })?;
    let mut depth = 0usize;
    let mut events = 0usize;
    loop {
        events += 1;
        if events > MAX_YAML_PREFLIGHT_EVENTS {
            return Err(crate::SwdScopeError::Protocol(format!(
                "YAML input contains more than {MAX_YAML_PREFLIGHT_EVENTS} parser events across all documents"
            )));
        }
        let event = YamlEvent::next(&mut parser).map_err(|()| {
            crate::SwdScopeError::Protocol("invalid YAML syntax in configuration document".into())
        })?;
        match event.kind() {
            YAML_ALIAS_EVENT => {
                return Err(crate::SwdScopeError::Protocol(
                    "YAML anchors/aliases are not supported in SwdScope configuration files; inline repeated values instead"
                        .into(),
                ));
            }
            YAML_SEQUENCE_START_EVENT | YAML_MAPPING_START_EVENT => {
                depth += 1;
                if depth > MAX_YAML_FLOW_DEPTH {
                    return Err(crate::SwdScopeError::Protocol(format!(
                        "YAML collection nesting exceeds {MAX_YAML_FLOW_DEPTH} levels"
                    )));
                }
            }
            YAML_SEQUENCE_END_EVENT | YAML_MAPPING_END_EVENT => {
                depth = depth.saturating_sub(1);
            }
            YAML_STREAM_END_EVENT => return Ok(()),
            _ => {}
        }
    }
}

impl ProjectConfig {
    /// Validates user-supplied project configuration before it is allowed to reach worker
    /// allocations, polling loops, or target write paths.
    pub fn validate(&self) -> Result<()> {
        let bad = |msg: String| Err(crate::SwdScopeError::Protocol(msg));
        if self.name.len() > 256 {
            return bad("project name must be at most 256 bytes".into());
        }
        if !(50..=20_000).contains(&self.poll_rate_hz) {
            return bad(format!(
                "poll_rate_hz {} is outside 50..=20000",
                self.poll_rate_hz
            ));
        }
        if self.max_coalesce_gap_bytes > 4096 {
            return bad("max_coalesce_gap_bytes must be <= 4096".into());
        }
        if !(8..=65_536).contains(&self.max_coalesce_chunk_bytes) {
            return bad("max_coalesce_chunk_bytes must be within 8..=65536".into());
        }
        if self.channels.len() > 128 {
            return bad("project declares more than 128 channels".into());
        }
        let mut seen_paths = HashSet::with_capacity(self.channels.len());
        for ch in &self.channels {
            if ch.canonical_path.trim().is_empty() || ch.canonical_path.len() > 512 {
                return bad("each channel needs a non-empty canonical_path (<= 512 bytes)".into());
            }
            if ch.canonical_path.chars().any(char::is_control) {
                return bad(format!(
                    "channel path {:?} must not contain control characters",
                    ch.canonical_path
                ));
            }
            if !seen_paths.insert(ch.canonical_path.as_str()) {
                return bad(format!(
                    "channel '{}' is declared more than once",
                    ch.canonical_path
                ));
            }
            if let Some(alias) = ch.alias.as_deref() {
                check_bounded_text(
                    &format!("channel '{}' alias", ch.canonical_path),
                    alias,
                    MAX_CHANNEL_ALIAS_BYTES,
                    false,
                )?;
            }
            if let Some(unit) = ch.unit.as_deref() {
                check_bounded_text(
                    &format!("channel '{}' unit", ch.canonical_path),
                    unit,
                    MAX_CHANNEL_UNIT_BYTES,
                    false,
                )?;
            }
            match (ch.tune_min, ch.tune_max) {
                (Some(min), Some(max)) => {
                    if !min.is_finite() || !max.is_finite() || min >= max {
                        return bad(format!(
                            "channel '{}' has invalid tune range {min}..={max}; tune_min must be strictly less than tune_max",
                            ch.canonical_path
                        ));
                    }
                }
                (None, None) => {}
                _ => {
                    return bad(format!(
                        "channel '{}' must specify both tune_min and tune_max (partial tune ranges are ambiguous)",
                        ch.canonical_path
                    ));
                }
            }
            if ch.tune_step.is_some_and(|v| !v.is_finite() || v <= 0.0) {
                return bad(format!(
                    "channel '{}' tune_step must be finite and > 0",
                    ch.canonical_path
                ));
            }
        }
        if let Some(source) = self.trigger.source_path.as_deref() {
            check_bounded_text("trigger.source_path", source, MAX_SOURCE_REF_BYTES, true)?;
        }
        for (field, source) in [
            ("fft_source", self.fft_source.as_deref()),
            ("xy_x_source", self.xy_x_source.as_deref()),
            ("xy_y_source", self.xy_y_source.as_deref()),
        ] {
            if let Some(source) = source {
                check_bounded_text(field, source, MAX_SOURCE_REF_BYTES, true)?;
            }
        }
        let t = &self.trigger;
        if !t.level.is_finite()
            || !t.hysteresis.is_finite()
            || !t.window_band.is_finite()
            || t.hysteresis < 0.0
            || t.window_band < 0.0
        {
            return bad(
                "trigger level/hysteresis/window_band must be finite and non-negative".into(),
            );
        }
        if !t.pre_trigger_ratio.is_finite() || !(0.05..=0.90).contains(&t.pre_trigger_ratio) {
            return bad("trigger pre_trigger_ratio must be within 0.05..=0.90".into());
        }
        if !t.window_seconds.is_finite() || !(0.001..=60.0).contains(&t.window_seconds) {
            return bad("trigger window_seconds must be within 0.001..=60".into());
        }
        if !(1..=60_000).contains(&t.auto_timeout_ms) {
            return bad("trigger auto_timeout_ms must be within 1..=60000".into());
        }
        if self.memory_regions.len() > 256 {
            return bad("too many memory_regions entries (max 256)".into());
        }
        for r in &self.memory_regions {
            if r.name.trim().is_empty() || r.name.len() > 128 {
                return bad("each memory region needs a non-empty name (<= 128 bytes)".into());
            }
            if r.start >= r.end {
                return bad(format!(
                    "memory region '{}' must satisfy start < end",
                    r.name
                ));
            }
        }
        for (i, a) in self.memory_regions.iter().enumerate() {
            for b in self.memory_regions.iter().skip(i + 1) {
                if a.start < b.end && b.start < a.end && a.kind != b.kind {
                    return bad(format!(
                        "memory regions '{}' ({:?}) and '{}' ({:?}) overlap with conflicting kinds",
                        a.name, a.kind, b.name, b.kind
                    ));
                }
            }
        }
        match &self.transport {
            TransportKindConfig::MockFocMotor => {}
            TransportKindConfig::ProbeRs {
                probe_selector,
                chip,
                speed_khz,
                ..
            } => {
                if chip.trim().is_empty() || chip.len() > 64 {
                    return bad("probe-rs transport requires a chip name (<= 64 bytes)".into());
                }
                if chip.chars().any(char::is_control) {
                    return bad("probe-rs chip name must not contain control characters".into());
                }
                if let Some(selector) = probe_selector.as_deref() {
                    check_bounded_text(
                        "probe_selector",
                        selector,
                        MAX_TRANSPORT_SELECTOR_BYTES,
                        false,
                    )?;
                }
                if !(100..=24_000).contains(speed_khz) {
                    return bad("SWD speed_khz must be within 100..=24000".into());
                }
            }
            TransportKindConfig::Serial { port, baudrate, .. } => {
                if port.trim().is_empty() {
                    return bad("serial transport requires a non-empty port".into());
                }
                check_bounded_text("serial port", port, MAX_TRANSPORT_SELECTOR_BYTES, true)?;
                if !(300..=4_000_000).contains(baudrate) {
                    return bad("serial baudrate must be within 300..=4000000".into());
                }
            }
        }
        if self
            .ui_layout
            .as_ref()
            .is_some_and(|s| s.len() > 1024 * 1024)
        {
            return bad("ui_layout is too large (max 1 MiB)".into());
        }
        Ok(())
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;
        let file = std::fs::File::open(path)?;
        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text)?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err(crate::SwdScopeError::Protocol(format!(
                "project config is too large (max {MAX_CONFIG_BYTES} bytes)"
            )));
        }
        let text = strip_yaml_bom(&text);
        validate_yaml_text_safety(text)?;
        let cfg: Self = serde_yaml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let text = serde_yaml::to_string(self)?;
        // Serialize replacement within this process so concurrent saves cannot race
        // each other's rename on Windows and always leave one complete document.
        static SAVE_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _save_guard = SAVE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().ok_or_else(|| {
            crate::SwdScopeError::InvalidValue(format!(
                "invalid config path (missing file name): {}",
                path.display()
            ))
        })?;
        // Create the sidecar exclusively with an unpredictable name so a pre-planted
        // symlink in a shared directory cannot redirect the write. Concurrent saves
        // in this process each get their own temporary file.
        static SAVE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_path = {
            let mut chosen = None;
            for attempt in 0..32u64 {
                let seq = SAVE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut tmp_name = std::ffi::OsString::from(".");
                tmp_name.push(file_name);
                tmp_name.push(format!(
                    ".{}.{nonce}.{seq}.{attempt}.tmp",
                    std::process::id()
                ));
                let candidate = parent.join(tmp_name);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(mut file) => {
                        use std::io::Write;
                        let write_result = (|| -> std::io::Result<()> {
                            file.write_all(text.as_bytes())?;
                            file.sync_all()?;
                            Ok(())
                        })();
                        drop(file);
                        if let Err(e) = write_result {
                            let _ = std::fs::remove_file(&candidate);
                            return Err(e.into());
                        }
                        chosen = Some(candidate);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            chosen.ok_or_else(|| {
                crate::SwdScopeError::InvalidValue(
                    "could not allocate a unique temporary config file".into(),
                )
            })?
        };
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_config_yaml_roundtrip() {
        let mut cfg = ProjectConfig {
            name: "FOC Motor Bench".into(),
            ..Default::default()
        };
        cfg.channels.push(ChannelConfig {
            canonical_path: "g_motor_ctrl.foc[0].i_q".into(),
            alias: Some("Iq".into()),
            visible: true,
            color: [0, 220, 130],
            unit: Some("A".into()),
            tune_min: None,
            tune_max: None,
            tune_step: None,
        });
        let yaml = serde_yaml::to_string(&cfg).unwrap();
        let parsed: ProjectConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn validate_rejects_unsafe_or_unbounded_project_settings() {
        assert!(ProjectConfig::default().validate().is_ok());
        let cfg = ProjectConfig {
            poll_rate_hz: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = ProjectConfig {
            max_coalesce_chunk_bytes: usize::MAX,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.channels.push(ChannelConfig {
            canonical_path: "x".into(),
            alias: None,
            visible: true,
            color: [0, 0, 0],
            unit: None,
            tune_min: Some(5.0),
            tune_max: Some(5.0),
            tune_step: None,
        });
        assert!(
            cfg.validate().is_err(),
            "a zero-width tuning range must be rejected instead of creating a dead slider"
        );
        let mut cfg = ProjectConfig::default();
        cfg.channels.push(ChannelConfig {
            canonical_path: "x".into(),
            alias: None,
            visible: true,
            color: [0, 0, 0],
            unit: None,
            tune_min: Some(2.0),
            tune_max: Some(1.0),
            tune_step: None,
        });
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.channels.push(ChannelConfig {
            canonical_path: "x".into(),
            alias: None,
            visible: true,
            color: [0, 0, 0],
            unit: None,
            tune_min: Some(2.0),
            tune_max: None,
            tune_step: None,
        });
        assert!(
            cfg.validate().is_err(),
            "half-specified tuning envelopes must not be silently ignored"
        );
        let mut cfg = ProjectConfig::default();
        cfg.trigger.window_seconds = 0.0;
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.trigger.enabled = true;
        cfg.trigger.level = f64::NAN;
        assert!(cfg.validate().is_err());
        let mut cfg = ProjectConfig::default();
        cfg.memory_regions.push(MemoryRegion {
            name: "bad".into(),
            start: 10,
            end: 10,
            kind: crate::memory::MemoryRegionKind::Flash,
            writable: false,
        });
        assert!(cfg.validate().is_err());
        let cfg = ProjectConfig {
            transport: TransportKindConfig::Serial {
                port: String::new(),
                baudrate: 115_200,
                protocol_yaml: None,
            },
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn save_replaces_existing_file_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "swdscope_config_save_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("project.yaml");
        std::fs::write(&path, "old: true\n").unwrap();
        let cfg = ProjectConfig {
            name: "Atomic Save".into(),
            ..Default::default()
        };
        cfg.save_to_path(&path).unwrap();
        let loaded = ProjectConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded.name, "Atomic Save");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary save files left: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_saves_use_distinct_exclusive_temporary_files() {
        let dir = std::env::temp_dir().join(format!(
            "swdscope_config_concurrent_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("project.yaml");
        let mut handles = Vec::new();
        for i in 0..8u32 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                let cfg = ProjectConfig {
                    name: format!("Concurrent Writer {i}"),
                    ..Default::default()
                };
                cfg.save_to_path(&path)
            }));
        }
        for handle in handles {
            handle
                .join()
                .unwrap()
                .expect("concurrent save should succeed");
        }
        let loaded = ProjectConfig::load_from_path(&path).expect("final file must be valid YAML");
        assert!(loaded.name.starts_with("Concurrent Writer "));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_config_replace_removes_its_exclusive_temporary_file() {
        let dir = std::env::temp_dir().join(format!(
            "swdscope_config_failed_replace_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The final rename of a file over an existing directory fails on both
        // Unix and Windows after the temporary sidecar was written and synced.
        let destination = dir.join("project.yaml");
        std::fs::create_dir(&destination).unwrap();
        let sentinel = destination.join("keep.txt");
        std::fs::write(&sentinel, b"existing data").unwrap();
        let error = ProjectConfig::default()
            .save_to_path(&destination)
            .unwrap_err();
        assert!(!error.to_string().is_empty());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"existing data");
        assert!(destination.is_dir());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed save must clean its temporary file: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_top_level_and_nested_keys_are_rejected() {
        let typo_transport = r#"
name: broken
transprot:
  kind: probe_rs
  chip: STM32G474RETx
chanels: []
"#;
        assert!(serde_yaml::from_str::<ProjectConfig>(typo_transport).is_err());

        let typo_region = r#"
name: broken
memory_regions:
  - name: RAM
    start: 536870912
    end: 536871936
    kind: sram
    writable: true
    writabel: false
"#;
        assert!(serde_yaml::from_str::<ProjectConfig>(typo_region).is_err());

        let typo_transport_field = r#"
name: broken
transport:
  kind: probe_rs
  chip: STM32G474RETx
  swd_speed: 4000
"#;
        assert!(serde_yaml::from_str::<ProjectConfig>(typo_transport_field).is_err());
    }

    #[test]
    fn mock_transport_rejects_unknown_fields_but_keeps_compact_form() {
        assert!(
            serde_yaml::from_str::<TransportKindConfig>("kind: mock_foc_motor\nbogus: 1\n")
                .is_err(),
            "field-less mock transport must reject unknown keys like every other kind"
        );
        let project = "name: x\ntransport:\n  kind: mock_foc_motor\n  bogus: 1\n";
        assert!(serde_yaml::from_str::<ProjectConfig>(project).is_err());

        let parsed: TransportKindConfig = serde_yaml::from_str("kind: mock_foc_motor\n").unwrap();
        assert_eq!(parsed, TransportKindConfig::MockFocMotor);
        let serialized = serde_yaml::to_string(&parsed).unwrap();
        assert_eq!(serialized.trim(), "kind: mock_foc_motor");
    }

    #[test]
    fn probe_transport_enables_rtt_by_default_and_honours_explicit_disable() {
        let omitted: TransportKindConfig =
            serde_yaml::from_str("kind: probe_rs\nchip: STM32G474RETx\n").unwrap();
        assert!(matches!(
            omitted,
            TransportKindConfig::ProbeRs {
                enable_rtt: true,
                ..
            }
        ));
        let explicit: TransportKindConfig =
            serde_yaml::from_str("kind: probe_rs\nchip: STM32G474RETx\nenable_rtt: false\n")
                .unwrap();
        assert!(matches!(
            explicit,
            TransportKindConfig::ProbeRs {
                enable_rtt: false,
                ..
            }
        ));
        let project: ProjectConfig = serde_yaml::from_str(
            "name: rtt-default\ntransport:\n  kind: probe_rs\n  chip: STM32G474RETx\n",
        )
        .unwrap();
        assert!(matches!(
            project.transport,
            TransportKindConfig::ProbeRs {
                enable_rtt: true,
                ..
            }
        ));
    }

    #[test]
    fn yaml_alias_expansion_is_rejected_before_deserialization() {
        let bomb = r#"
defaults: &defaults
  retained: &blob "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
name: *defaults
channels: [*defaults, *defaults, *defaults, *blob, *blob]
"#;
        let err = validate_yaml_text_safety(bomb).unwrap_err();
        assert!(
            err.to_string().contains("anchors/aliases"),
            "unexpected error: {err}"
        );
        let bom_bomb = format!("\u{feff}{bomb}");
        assert!(
            validate_yaml_text_safety(&bom_bomb).is_err(),
            "a UTF-8 BOM must not hide a leading anchor/alias"
        );
        let hash_in_plain_scalar = "name: &a value\nfoo#bar: *a\n";
        assert!(
            validate_yaml_text_safety(hash_in_plain_scalar).is_err(),
            "'#' inside a plain scalar is not a comment; the anchor/alias after it must still be rejected"
        );

        let dir = std::env::temp_dir().join(format!(
            "swdscope_config_alias_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bomb.yaml");
        std::fs::write(&path, bomb).unwrap();
        let err = ProjectConfig::load_from_path(&path).unwrap_err();
        assert!(
            err.to_string().contains("anchors/aliases"),
            "loader must reject alias before serde expands it, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let safe = r#"
# A comment may mention &anchor and *alias.
name: 'R &D *lab'
channels:
  - canonical_path: "g_motor.iq"
    alias: "A & B *gain"
    unit: "A"
"#;
        assert!(validate_yaml_text_safety(safe).is_ok());
        let parsed: ProjectConfig = serde_yaml::from_str(safe).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.channels[0].alias.as_deref(), Some("A & B *gain"));

        let deep_flow = "[".repeat(MAX_YAML_FLOW_DEPTH + 1);
        assert!(validate_yaml_text_safety(&deep_flow).is_err());
    }

    #[test]
    fn yaml_preflight_uses_parser_events_for_comments_blocks_and_bom() {
        // CR-only and Unicode NEL line endings are real YAML line breaks. A
        // hand-written scanner treating only LF as a line end believed these
        // aliases were inside the comment.
        let cr_only = "# comment\rname: &a value\rchannels: [*a]\r";
        let err = validate_yaml_text_safety(cr_only).unwrap_err();
        assert!(err.to_string().contains("anchors/aliases"), "{err}");
        let nel = "# comment\u{85}name: &a value\u{85}channels: [*a]\u{85}";
        let err = validate_yaml_text_safety(nel).unwrap_err();
        assert!(err.to_string().contains("anchors/aliases"), "{err}");

        // An apostrophe inside a literal block scalar is quoted text, not the
        // start of a YAML single-quoted scalar. The real aliases that follow
        // must still be seen by the parser.
        let block_then_alias = "note: |-\n  it's plain block text; no quote mode here\nname: &a value\nchannels: [*a]\n";
        let err = validate_yaml_text_safety(block_then_alias).unwrap_err();
        assert!(err.to_string().contains("anchors/aliases"), "{err}");

        // Conversely, anchors/alias-looking text inside a block scalar, quoted
        // scalar, or ordinary plain scalar is data, not an alias. Many literal
        // bracket characters are data as well and must not trip a nesting cap.
        let brackets = "[".repeat(129);
        let alias_text = format!("[{brackets}]");
        let legal = format!(
            "# ordinary comment mentioning &anchor and *alias\n\
             name: |-\n  R &D *lab\n  &not_an_anchor *not_an_alias\n\
             poll_rate_hz: 500\n\
             channels:\n  - canonical_path: \"g_motor.iq\"\n    alias: \"{alias_text}\"\n    unit: \"A*B & C\"\n"
        );
        validate_yaml_text_safety(&legal).unwrap();
        let parsed: ProjectConfig = serde_yaml::from_str(&legal).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.poll_rate_hz, 500);
        assert_eq!(parsed.channels.len(), 1);
        assert_eq!(
            parsed.channels[0].alias.as_deref(),
            Some(alias_text.as_str())
        );

        // A real (balanced) over-deep collection is rejected by event depth,
        // not by accidentally counting `[` characters inside a scalar.
        let nested = format!(
            "{}{}",
            "[".repeat(MAX_YAML_FLOW_DEPTH + 1),
            "]".repeat(MAX_YAML_FLOW_DEPTH + 1)
        );
        let err = validate_yaml_text_safety(&nested).unwrap_err();
        assert!(err.to_string().contains("nesting"), "{err}");

        // Anchors with no alias cannot expand anything and remain accepted.
        validate_yaml_text_safety("name: &unused labelled\n").unwrap();
        let anchored: ProjectConfig = serde_yaml::from_str("name: &unused labelled\n").unwrap();
        assert_eq!(anchored.name, "labelled");
    }

    #[test]
    fn project_loader_strips_one_leading_bom_before_scan_and_deserialize() {
        let dir = std::env::temp_dir().join(format!(
            "swdscope_config_bom_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bom.yaml");
        let body = "name: bom-project\npoll_rate_hz: 500\nchannels:\n  - canonical_path: g_motor.iq\n    alias: \"phase current\"\n";
        std::fs::write(&path, format!("\u{feff}{body}")).unwrap();
        let parsed = ProjectConfig::load_from_path(&path).unwrap();
        assert_eq!(parsed.name, "bom-project");
        assert_eq!(parsed.poll_rate_hz, 500);
        assert_eq!(parsed.channels.len(), 1);

        // Only one BOM is a stream marker; a second U+FEFF is document data and
        // must not be silently stripped or accepted as a second document.
        std::fs::write(&path, format!("\u{feff}\u{feff}{body}")).unwrap();
        assert!(ProjectConfig::load_from_path(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_analysis_bindings_are_backward_compatible_and_roundtrip() {
        let old: ProjectConfig = serde_yaml::from_str("name: older-project\n").unwrap();
        assert_eq!(old.fft_source, None);
        assert_eq!(old.xy_x_source, None);
        assert_eq!(old.xy_y_source, None);

        let cfg = ProjectConfig {
            fft_source: Some("proto:phase_current".into()),
            xy_x_source: Some("g_motor_ctrl.foc[0].i_q".into()),
            xy_y_source: Some("proto:i_d".into()),
            ..Default::default()
        };
        cfg.validate().unwrap();
        let yaml = serde_yaml::to_string(&cfg).unwrap();
        assert!(yaml.contains("fft_source: proto:phase_current"));
        assert!(yaml.contains("xy_x_source:"));
        assert!(yaml.contains("xy_y_source: proto:i_d"));
        let parsed: ProjectConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, cfg);

        let default_yaml = serde_yaml::to_string(&ProjectConfig::default()).unwrap();
        assert!(!default_yaml.contains("fft_source"));
        assert!(!default_yaml.contains("xy_x_source"));
        assert!(!default_yaml.contains("xy_y_source"));
    }

    #[test]
    fn validation_bounds_untrusted_labels_sources_and_conflicting_regions() {
        let mut cfg = ProjectConfig::default();
        cfg.channels.push(ChannelConfig {
            canonical_path: "g_motor.kp".into(),
            alias: Some("x".repeat(MAX_CHANNEL_ALIAS_BYTES + 1)),
            visible: true,
            color: [0, 0, 0],
            unit: None,
            tune_min: None,
            tune_max: None,
            tune_step: None,
        });
        assert!(cfg.validate().is_err());
        cfg.channels[0].alias = None;
        cfg.channels[0].unit = Some("u".repeat(MAX_CHANNEL_UNIT_BYTES + 1));
        assert!(cfg.validate().is_err());
        cfg.channels[0].unit = None;
        cfg.channels[0].alias = Some("Kp\0hidden".into());
        assert!(cfg.validate().is_err());
        cfg.channels[0].alias = None;

        cfg.channels.push(cfg.channels[0].clone());
        assert!(
            cfg.validate().is_err(),
            "duplicate canonical paths must be rejected before they create duplicate VariableIds"
        );
        cfg.channels.pop();

        cfg.fft_source = Some(" ".into());
        assert!(cfg.validate().is_err());
        cfg.fft_source = Some("x".repeat(MAX_SOURCE_REF_BYTES + 1));
        assert!(cfg.validate().is_err());
        cfg.fft_source = None;
        cfg.xy_y_source = Some("proto:iq\nignored".into());
        assert!(cfg.validate().is_err());
        cfg.xy_y_source = None;
        cfg.trigger.source_path = Some(String::new());
        assert!(cfg.validate().is_err());
        cfg.trigger.source_path = None;

        cfg.memory_regions = vec![
            MemoryRegion {
                name: "SRAM".into(),
                start: 0x2000_0000,
                end: 0x2000_1000,
                kind: crate::memory::MemoryRegionKind::Sram,
                writable: true,
            },
            MemoryRegion {
                name: "ConflictingFlash".into(),
                start: 0x2000_0f00,
                end: 0x2000_1100,
                kind: crate::memory::MemoryRegionKind::Flash,
                writable: false,
            },
        ];
        assert!(cfg.validate().is_err());

        cfg.memory_regions[1].kind = crate::memory::MemoryRegionKind::Sram;
        cfg.memory_regions[1].writable = false;
        assert!(
            cfg.validate().is_ok(),
            "a read-only SRAM subrange inside writable SRAM is a valid hardening layout"
        );
    }

    #[test]
    fn empty_comment_only_and_bom_only_project_yaml_parse_as_default() {
        // Current documented behavior: an empty project YAML, a comments-only
        // file, or a UTF-8 BOM with no document is accepted by serde as the
        // default ProjectConfig (Mock transport, no channels, no writes). This
        // test pins the behavior so documentation stays accurate.
        for doc in ["", "# only a comment\n", "\u{feff}", "\u{feff}# comment\n"] {
            let text = strip_yaml_bom(doc);
            validate_yaml_text_safety(text).unwrap();
            let cfg: ProjectConfig = serde_yaml::from_str(text)
                .unwrap_or_else(|e| panic!("default ProjectConfig expected for {doc:?}: {e}"));
            assert_eq!(cfg, ProjectConfig::default(), "{doc:?}");
            cfg.validate().unwrap();
        }
    }

    #[test]
    fn yaml_event_budget_is_cumulative_across_documents() {
        // Each document here is far below the 1,000,000-event cap, but the
        // combined multi-document stream exceeds it: the budget is per input
        // stream, not per document.
        let one_doc = format!("---\n{}", "- a\n".repeat(70_000));
        validate_yaml_text_safety(&one_doc).unwrap();
        let two_docs = format!("{one_doc}{one_doc}");
        validate_yaml_text_safety(&two_docs).unwrap();

        let many_docs = one_doc.repeat(15);
        let err = validate_yaml_text_safety(&many_docs).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("across all documents") && message.contains("1000000"),
            "unexpected cumulative-budget error: {message}"
        );
    }
}
