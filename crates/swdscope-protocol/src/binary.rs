use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use swdscope_core::{Endianness, RawFrameRecord, Result, ScalarSpec, SwdScopeError};

use crate::cobs::{cobs_decode, cobs_encode};
use crate::crc::{checksum8, crc16_ccitt, crc16_modbus, crc32_ieee};

/// Binary transport metadata inside `protocol.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolTransportConfig {
    #[serde(rename = "type", default = "default_uart")]
    pub transport_type: String,
    #[serde(default = "default_baud")]
    pub baudrate: u32,
}

impl Default for ProtocolTransportConfig {
    fn default() -> Self {
        Self {
            transport_type: default_uart(),
            baudrate: default_baud(),
        }
    }
}

fn default_uart() -> String {
    "uart".into()
}
fn default_baud() -> u32 {
    2_000_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FramingMode {
    #[default]
    MagicHeader,
    Cobs,
    FixedLength,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrcAlgorithm {
    #[default]
    None,
    Checksum8,
    Crc16Ccitt,
    Crc16Modbus,
    Crc32Ieee,
}

impl CrcAlgorithm {
    pub fn byte_len(self) -> usize {
        match self {
            CrcAlgorithm::None => 0,
            CrcAlgorithm::Checksum8 => 1,
            CrcAlgorithm::Crc16Ccitt | CrcAlgorithm::Crc16Modbus => 2,
            CrcAlgorithm::Crc32Ieee => 4,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrcConfig {
    #[serde(default)]
    pub algorithm: CrcAlgorithm,
    /// Number of bytes from the end of the payload/frame where CRC starts (defaults to algorithm byte len).
    #[serde(default)]
    pub offset_from_end: Option<usize>,
    /// Byte order in which the CRC value is appended. When omitted, the CRC
    /// follows `framing.endian` for backwards compatibility. Set this
    /// explicitly to `little` for protocols such as Modbus that carry
    /// big-endian data fields but append a little-endian CRC-16.
    #[serde(default)]
    pub endian: Option<Endianness>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FramingConfig {
    #[serde(default)]
    pub mode: FramingMode,
    #[serde(default)]
    pub sync_bytes: Vec<u8>,
    #[serde(default)]
    pub endian: Endianness,
    #[serde(default)]
    pub crc: Option<CrcConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldRole {
    #[default]
    Signal,
    DeviceTimestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Bool,
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    U64,
    I64,
    F32,
    F64,
}

impl FieldType {
    pub fn to_scalar_spec(self) -> ScalarSpec {
        match self {
            FieldType::Bool => ScalarSpec::Bool,
            FieldType::U8 => ScalarSpec::U8,
            FieldType::I8 => ScalarSpec::I8,
            FieldType::U16 => ScalarSpec::U16,
            FieldType::I16 => ScalarSpec::I16,
            FieldType::U32 => ScalarSpec::U32,
            FieldType::I32 => ScalarSpec::I32,
            FieldType::U64 => ScalarSpec::U64,
            FieldType::I64 => ScalarSpec::I64,
            FieldType::F32 => ScalarSpec::F32,
            FieldType::F64 => ScalarSpec::F64,
        }
    }

    pub fn byte_size(self) -> usize {
        self.to_scalar_spec().byte_size()
    }
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolField {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: FieldType,
    #[serde(default)]
    pub role: FieldRole,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub offset: f64,
    #[serde(default)]
    pub unit: Option<String>,
}

/// Complete YAML declarative binary frame protocol specification (`protocol.yaml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolConfig {
    #[serde(default)]
    pub transport: ProtocolTransportConfig,
    pub framing: FramingConfig,
    pub fields: Vec<ProtocolField>,
}

impl ProtocolConfig {
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        // A UTF-8 BOM is accepted by YAML and must not bypass the safety
        // scanner before the document is handed to serde.
        let yaml = swdscope_core::strip_yaml_bom(yaml);
        // Real libyaml event preflight rejects anchors/aliases, arbitrary
        // collection nesting deeper than 128 levels, and documents over 1e6
        // events before the serde parser can materialise an expansion.
        swdscope_core::validate_yaml_text_safety(yaml)?;
        let cfg: Self = serde_yaml::from_str(yaml)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        const MAX_PROTOCOL_YAML_BYTES: u64 = 1024 * 1024;
        let file = std::fs::File::open(path)?;
        let mut text = String::new();
        file.take(MAX_PROTOCOL_YAML_BYTES + 1)
            .read_to_string(&mut text)?;
        if text.len() as u64 > MAX_PROTOCOL_YAML_BYTES {
            return Err(SwdScopeError::Protocol(format!(
                "protocol.yaml exceeds the {MAX_PROTOCOL_YAML_BYTES} byte limit"
            )));
        }
        Self::from_yaml_str(&text)
    }

    pub fn validate(&self) -> Result<()> {
        if !self
            .transport
            .transport_type
            .trim()
            .eq_ignore_ascii_case("uart")
        {
            return Err(SwdScopeError::Protocol(
                "transport.type must be 'uart' (the only supported binary transport)".into(),
            ));
        }
        if !(300..=4_000_000).contains(&self.transport.baudrate) {
            return Err(SwdScopeError::Protocol(
                "transport.baudrate must be within 300..=4000000".into(),
            ));
        }
        if self.fields.is_empty() {
            return Err(SwdScopeError::Protocol(
                "protocol.yaml must declare at least one field".into(),
            ));
        }
        if self.fields.len() > 256 {
            return Err(SwdScopeError::Protocol(
                "protocol.yaml must declare at most 256 fields".into(),
            ));
        }
        let mut seen_names = std::collections::HashSet::new();
        let mut timestamp_field: Option<&ProtocolField> = None;
        for f in &self.fields {
            if f.name.trim().is_empty() || f.name.len() > 128 {
                return Err(SwdScopeError::Protocol(
                    "each field needs a non-empty name (<= 128 bytes)".into(),
                ));
            }
            if !seen_names.insert(f.name.as_str()) {
                return Err(SwdScopeError::Protocol(format!(
                    "duplicate field name '{}'",
                    f.name
                )));
            }
            if !f.scale.is_finite() || !f.offset.is_finite() {
                return Err(SwdScopeError::Protocol(format!(
                    "field '{}' scale/offset must be finite",
                    f.name
                )));
            }
            if f.scale == 0.0 {
                return Err(SwdScopeError::Protocol(format!(
                    "field '{}' scale must be non-zero (a zero scale is not invertible for test encoding)",
                    f.name
                )));
            }
            let max_raw: Option<f64> = match f.field_type {
                FieldType::Bool | FieldType::U8 => Some(255.0),
                FieldType::I8 => Some(128.0),
                FieldType::U16 => Some(65_535.0),
                FieldType::I16 => Some(32_768.0),
                FieldType::U32 => Some(4_294_967_295.0),
                FieldType::I32 => Some(2_147_483_648.0),
                FieldType::U64 => Some(u64::MAX as f64),
                FieldType::I64 => Some(9_223_372_036_854_775_808.0),
                FieldType::F32 => Some(f32::MAX as f64),
                // F64 wire values can be arbitrarily large; decode checks
                // finiteness per sample instead of rejecting every finite scale.
                FieldType::F64 => None,
            };
            if let Some(max_raw) = max_raw {
                let scaled_magnitude = max_raw * f.scale.abs() + f.offset.abs();
                if !scaled_magnitude.is_finite() {
                    return Err(SwdScopeError::Protocol(format!(
                        "field '{}' scale/offset can overflow finite {max_raw}-range values to infinity",
                        f.name
                    )));
                }
            }
            if f.role == FieldRole::DeviceTimestamp {
                if timestamp_field.is_some() {
                    return Err(SwdScopeError::Protocol(
                        "protocol.yaml may declare at most one device_timestamp field".into(),
                    ));
                }
                if f.field_type != FieldType::U32 {
                    return Err(SwdScopeError::Protocol(format!(
                        "device_timestamp field '{}' must have type u32 (microsecond timer with wrap handling)",
                        f.name
                    )));
                }
                if f.scale <= 0.0 {
                    return Err(SwdScopeError::Protocol(format!(
                        "device_timestamp field '{}' scale must be positive",
                        f.name
                    )));
                }
                if f.offset < 0.0 {
                    return Err(SwdScopeError::Protocol(format!(
                        "device_timestamp field '{}' offset must be non-negative",
                        f.name
                    )));
                }
                const MAX_SAFE_TIMESTAMP_SCALE_US: f64 = 1.0e15;
                let max_cycle_us = f64::from(u32::MAX) * f.scale + f.offset;
                if !max_cycle_us.is_finite()
                    || !(0.0..=MAX_SAFE_TIMESTAMP_SCALE_US).contains(&max_cycle_us)
                {
                    return Err(SwdScopeError::Protocol(format!(
                        "device_timestamp field '{}' scale/offset produce unsafe scaled microseconds (max cycle {max_cycle_us}); require a finite value <= 1e15 us",
                        f.name
                    )));
                }
                timestamp_field = Some(f);
            }
        }
        if self.framing.mode == FramingMode::MagicHeader && self.framing.sync_bytes.is_empty() {
            return Err(SwdScopeError::Protocol(
                "magic_header framing requires non-empty sync_bytes".into(),
            ));
        }
        if self.framing.sync_bytes.len() > 16 {
            return Err(SwdScopeError::Protocol(
                "sync_bytes must be at most 16 bytes".into(),
            ));
        }
        let payload_len = self.fields_byte_len() + self.crc_algorithm().byte_len();
        let frame_len = match self.framing.mode {
            FramingMode::MagicHeader => self.framing.sync_bytes.len() + payload_len,
            FramingMode::Cobs => payload_len + payload_len / 254 + 2,
            FramingMode::FixedLength => payload_len,
        };
        if frame_len > MAX_BINARY_FRAME_BYTES {
            return Err(SwdScopeError::Protocol(format!(
                "configured frame size ({frame_len} bytes) exceeds {MAX_BINARY_FRAME_BYTES} byte limit"
            )));
        }
        if let Some(crc) = &self.framing.crc {
            let crc_len = crc.algorithm.byte_len();
            if let Some(off) = crc.offset_from_end {
                if crc_len == 0 {
                    return Err(SwdScopeError::Protocol(
                        "crc.offset_from_end cannot be set when algorithm is none".into(),
                    ));
                }
                if off != crc_len {
                    return Err(SwdScopeError::Protocol(format!(
                        "crc.offset_from_end={off} is not supported; CRC must be the trailing {crc_len} byte(s)"
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn fields_byte_len(&self) -> usize {
        self.fields.iter().map(|f| f.field_type.byte_size()).sum()
    }

    pub fn crc_algorithm(&self) -> CrcAlgorithm {
        self.framing
            .crc
            .as_ref()
            .map(|c| c.algorithm)
            .unwrap_or(CrcAlgorithm::None)
    }

    /// Byte order of the trailing CRC value. An explicit `crc.endian` wins;
    /// otherwise it inherits `framing.endian` (historical behaviour).
    pub fn crc_endian(&self) -> Endianness {
        self.framing
            .crc
            .as_ref()
            .and_then(|crc| crc.endian)
            .unwrap_or(self.framing.endian)
    }

    pub fn payload_with_crc_len(&self) -> usize {
        self.fields_byte_len() + self.crc_algorithm().byte_len()
    }
}

/// Decoded binary frame ready for ingestion into the timeseries engine & Hex Frame Inspector.
#[derive(Debug, Clone)]
pub struct DecodedBinaryFrame {
    pub timestamp_s: f64,
    pub device_timestamp_us: Option<u64>,
    pub signals: Vec<(String, f64, Option<String>)>,
    pub raw_record: RawFrameRecord,
}

#[derive(Debug, Clone, Default)]
pub struct ProtocolStats {
    pub frames_ok: u64,
    pub crc_errors: u64,
    pub framing_errors: u64,
    pub bytes_discarded: u64,
    /// Bytes removed from the middle of the bounded stream buffer by
    /// compaction. A genuine frame in that unverified middle window is dropped
    /// (and counted here) because the decoder cannot buffer the stream without
    /// bound; the trailing recovery window is retained for idle-time polling.
    pub bytes_compacted: u64,
    /// Number of bounded-buffer compactions performed.
    pub buffer_compactions: u64,
}

const MAX_BINARY_STREAM_BUF_BYTES: usize = 64 * 1024;
const MAX_BINARY_FRAME_BYTES: usize = 16 * 1024;
/// Retain three maximum-frame windows at the tail during compaction so a
/// complete maximum-size frame plus trailing garbage, or two complete frames,
/// survive the bounded-buffer squeeze.
const BINARY_TAIL_WINDOW_FRAMES: usize = 3;
const MAX_LOGGED_BAD_FRAMES_PER_WINDOW: u32 = 20;
const BAD_FRAME_LOG_WINDOW_S: f64 = 1.0;
/// Upper bound on CRC bytes scanned per input byte while searching for frame
/// alignment. Dense false sync candidates (e.g. a noise stream consisting of
/// the sync byte repeated) otherwise cause `input_bytes * frame_size` work.
const MAX_CRC_WORK_AMPLIFICATION: u64 = 512;
/// Cap on accumulated CRC work tokens (16 MiB of CRC byte-work), so a long idle
/// period cannot bank unbounded work for a later burst. At the worst-case frame
/// size this allows at most 8192 candidate checks per burst.
const MAX_CRC_WORK_BUDGET: u64 = (MAX_BINARY_STREAM_BUF_BYTES as u64) * 256;
/// Idle-time replenishment while a throttled candidate backlog remains. Four
/// full budgets per second allow recovery without more input bytes, while still
/// capping sustained CRC work to `4 * MAX_CRC_WORK_BUDGET` per second.
const CRC_WORK_REFILL_TOKENS_PER_S: f64 = (MAX_CRC_WORK_BUDGET as f64) * 4.0;
const TIMER_WRAP_HIGH: u32 = 0xC000_0000;
const TIMER_WRAP_LOW: u32 = 0x4000_0000;
/// A lone deferred frame followed by a high-half frame is only confirmed as a
/// real boundary crossing when host time proves it or the two frames are a
/// local transition. A huge gap from one pending frame to `>= 0xC000_0000`
/// is indistinguishable from an old-epoch late frame and must not be promoted.
const LOCAL_PENDING_CONFIRM_WINDOW_S: f64 = 5.0;
/// Timer origin region (16.777216 s) used for post-wrap restart candidates.
const RESTART_ORIGIN_MAX_US_BINARY: u32 = 0x0100_0000;

#[derive(Debug, Clone, Copy)]
struct ResetCandidate {
    /// Raw timestamp before the suspected restart.
    pre_drop_ts: u32,
    /// Last low frame observed for this candidate.
    last_raw: u32,
    last_host_s: f64,
    /// Number of consecutive onward increases observed since the drop.
    onward_increases: u8,
    /// Epoch used for candidate frames before a reset is confirmed. Ordinary
    /// late frames below the current epoch's anchor belong to the previous epoch.
    late_epoch: u64,
}

#[derive(Debug)]
struct PendingBinaryForward {
    body: Vec<u8>,
    raw_bytes: Vec<u8>,
    raw_ts_u32: u32,
    host_now_s: f64,
}

enum BinaryTimingDecision {
    Emit(u64),
    Defer,
}

/// Streaming Tier 2 YAML declarative binary frame decoder.
pub struct BinaryFrameDecoder {
    config: ProtocolConfig,
    buf: Vec<u8>,
    stats: ProtocolStats,
    last_dev_ts_u32: Option<u32>,
    dev_ts_wrap_epoch: u64,
    last_dev_ts_host_s: Option<f64>,
    /// (raw timestamp, host arrival time) at the moment the current wrap epoch
    /// was established. Used to gate another epoch increment: a high-to-low
    /// transition cannot create a new epoch unless host elapsed time since the
    /// anchor can cover the device span across that wrap.
    epoch_anchor: Option<(u32, f64)>,
    /// A non-wrap backward timestamp is ambiguous (late frame vs restart).
    /// After a wrap epoch is established we require deterministic multi-frame
    /// evidence before dropping back to epoch 0.
    reset_candidate: Option<ResetCandidate>,
    /// Bounded verified-increasing forward chain (at most 3 frames) that cannot
    /// yet be proven by host elapsed time.
    pending_forward: Vec<PendingBinaryForward>,
    /// Tentative baseline emitted by `flush_pending` without host proof. It
    /// never overwrites the confirmed `last_dev_ts_u32`; the next timestamp
    /// either promotes it (cur > raw) or discards it before normal decoding.
    tentative_forward: Option<(u32, f64)>,
    /// Bad frames logged in the current wall-clock budget window.
    bad_frames_logged: u32,
    bad_frame_window_start_s: Option<f64>,
    /// Byte-work tokens for CRC verification during resync. Refilled
    /// proportionally to incoming bytes and capped to bound burst CPU.
    crc_work_budget: u64,
    /// Last finite host time observed by `feed_bytes`, used only for bounded
    /// idle-time CRC token refill.
    last_crc_host_s: Option<f64>,
}

impl BinaryFrameDecoder {
    pub fn new(config: ProtocolConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            buf: Vec::with_capacity(4096),
            stats: ProtocolStats::default(),
            last_dev_ts_u32: None,
            dev_ts_wrap_epoch: 0,
            last_dev_ts_host_s: None,
            epoch_anchor: None,
            reset_candidate: None,
            pending_forward: Vec::new(),
            tentative_forward: None,
            bad_frames_logged: 0,
            bad_frame_window_start_s: None,
            crc_work_budget: 0,
            last_crc_host_s: None,
        })
    }

    /// Clears device timestamp unwrap/restart state and discards the framing
    /// buffer.
    ///
    /// Call this when the transport reconnects or a new capture session starts,
    /// so a fresh device timer begins at epoch 0 and does not inherit stale
    /// wrap/restart evidence from the previous connection. Any retained bytes
    /// (an incomplete old half-frame or an unparsed complete old frame left by
    /// CRC work-budget exhaustion) belong to the old session and are dropped so
    /// they cannot produce CRC errors or be emitted after the reset.
    pub fn reset_timing(&mut self) {
        self.last_dev_ts_u32 = None;
        self.dev_ts_wrap_epoch = 0;
        self.last_dev_ts_host_s = None;
        self.epoch_anchor = None;
        self.reset_candidate = None;
        // Unreturned deferred/tentative state cannot be placed on a fresh session.
        self.pending_forward.clear();
        self.tentative_forward = None;
        self.buf.clear();
    }

    /// Drops a deferred lookahead frame without touching confirmed timing
    /// state, epoch, `last_raw`, or host anchor. Safe to call while paused.
    pub fn discard_pending(&mut self) {
        self.pending_forward.clear();
        self.tentative_forward = None;
    }

    /// Releases the bounded pending forward chain.
    ///
    /// With enough host elapsed time the whole chain is committed as
    /// current-epoch forward progress. Otherwise all pending frames are emitted
    /// on the tentative current epoch without touching confirmed timing state,
    /// and the chain's last frame is remembered as a tentative baseline: the
    /// next timestamp either promotes it (cur > raw) or discards it (cur <= raw)
    /// before decoding from the original confirmed clock.
    pub fn flush_pending(&mut self, host_now_s: f64) -> Vec<DecodedBinaryFrame> {
        let mut out = Vec::new();
        let pending = std::mem::take(&mut self.pending_forward);
        if pending.is_empty() {
            return out;
        }
        self.tentative_forward = None;
        let last_pending = pending.last().expect("non-empty pending chain");
        let scale = self
            .first_u32_timestamp(&last_pending.body)
            .map(|(_, scale)| scale)
            .unwrap_or(1.0);
        let forward_ticks = self.last_dev_ts_u32.map_or(0, |prev| {
            last_pending.raw_ts_u32.saturating_sub(prev) as u64
        });
        let forward_s = forward_ticks as f64 * scale * 1e-6;
        let elapsed = self.last_dev_ts_host_s.and_then(|previous| {
            (host_now_s.is_finite() && previous.is_finite())
                .then(|| (host_now_s - previous).max(0.0))
        });
        let plausible =
            elapsed.is_some_and(|elapsed| forward_s <= elapsed + (forward_s * 0.05).max(0.05));
        if plausible {
            self.last_dev_ts_u32 = Some(last_pending.raw_ts_u32);
            self.last_dev_ts_host_s = Some(last_pending.host_now_s);
            self.reset_candidate = None;
        } else {
            self.tentative_forward = Some((last_pending.raw_ts_u32, last_pending.host_now_s));
        }
        let epoch = self.dev_ts_wrap_epoch;
        for pending in pending {
            if let Ok(frame) = self.unpack_body(
                &pending.body,
                pending.raw_bytes,
                true,
                pending.host_now_s,
                Some(epoch),
            ) {
                self.stats.frames_ok += 1;
                out.push(frame);
            }
        }
        out
    }

    fn first_u32_timestamp(&self, body: &[u8]) -> Option<(u32, f64)> {
        let endian = self.config.framing.endian;
        let mut cursor = 0usize;
        for field in &self.config.fields {
            let sz = field.field_type.byte_size();
            if field.role == FieldRole::DeviceTimestamp && field.field_type == FieldType::U32 {
                if cursor + sz > body.len() {
                    return None;
                }
                let val = ScalarSpec::U32
                    .decode_from_bytes(&body[cursor..cursor + sz], endian)
                    .ok()?;
                return Some((val.as_f64().max(0.0).round() as u32, field.scale.abs()));
            }
            cursor += sz;
        }
        None
    }

    fn resolve_u32_timing(
        &mut self,
        cur32: u32,
        scale: f64,
        host_now_s: f64,
        allow_defer: bool,
    ) -> BinaryTimingDecision {
        let Some(prev32) = self.last_dev_ts_u32 else {
            self.reset_candidate = None;
            self.last_dev_ts_u32 = Some(cur32);
            self.last_dev_ts_host_s = Some(host_now_s);
            // Anchor the unconstrained first-cycle clock as well. Without this
            // anchor host time was only checked as a lower bound across the
            // first wrap, so a long-pause reboot at raw=0 looked like epoch 1.
            if host_now_s.is_finite() {
                self.epoch_anchor = Some((cur32, host_now_s));
            }
            return BinaryTimingDecision::Emit(self.dev_ts_wrap_epoch);
        };
        let anchor_matches_clock = |anchor_raw: u32, anchor_host: f64| -> bool {
            if !host_now_s.is_finite() || !anchor_host.is_finite() {
                return false;
            }
            let elapsed = (host_now_s - anchor_host).max(0.0);
            let period_s = (1u64 << 32) as f64 * scale * 1e-6;
            if !(period_s.is_finite() && period_s > 0.0) {
                return false;
            }
            let expected_s = (anchor_raw as f64 * scale * 1e-6 + elapsed).rem_euclid(period_s);
            let raw_s = cur32 as f64 * scale * 1e-6;
            let direct_diff = (raw_s - expected_s).abs();
            let circular_diff = direct_diff.min(period_s - direct_diff);
            // Relative drift plus a generous fixed allowance for host-side
            // buffering (a timer frame may be delivered up to ~1 s late).
            // Long pauses still fail because the modular prediction diverges
            // by far more than 1% of elapsed time.
            let tolerance_s = (elapsed * 0.01).max(1.1);
            circular_diff <= tolerance_s
        };
        let host_elapsed_s = self.last_dev_ts_host_s.and_then(|previous| {
            (host_now_s.is_finite() && previous.is_finite())
                .then(|| (host_now_s - previous).max(0.0))
        });
        if cur32 < prev32 {
            let forward_ticks = cur32.wrapping_sub(prev32);
            let forward_s = forward_ticks as f64 * scale * 1e-6;
            let boundary_wrap = prev32 >= TIMER_WRAP_HIGH
                && cur32 <= TIMER_WRAP_LOW
                && forward_ticks <= (1u32 << 31);
            let host_confirmed_wrap = host_elapsed_s
                .is_some_and(|elapsed| forward_s <= elapsed + (forward_s * 0.05).max(0.05));
            let wrap_candidate = boundary_wrap || host_confirmed_wrap;

            // Every epoch increment (including the first wrap) requires host
            // proof from the established clock anchor. The lower-bound span
            // alone is not enough: a long pause can exceed a full period, in
            // which case a reboot at the origin would otherwise be mistaken
            // for a natural wrap. The modular prediction also rejects that.
            if wrap_candidate && let Some((anchor_raw, anchor_host)) = self.epoch_anchor {
                let anchor_elapsed = (host_now_s.is_finite() && anchor_host.is_finite())
                    .then(|| (host_now_s - anchor_host).max(0.0));
                let span_ticks = (1u64 << 32) - anchor_raw as u64 + cur32 as u64;
                let span_s = span_ticks as f64 * scale * 1e-6;
                let anchor_proves = anchor_elapsed
                    .is_some_and(|elapsed| span_s <= elapsed + (span_s * 0.05).max(0.05))
                    && anchor_matches_clock(anchor_raw, anchor_host);
                if anchor_proves {
                    self.dev_ts_wrap_epoch = self.dev_ts_wrap_epoch.wrapping_add(1);
                    self.epoch_anchor = Some((cur32, host_now_s));
                    self.reset_candidate = None;
                    self.last_dev_ts_u32 = Some(cur32);
                    self.last_dev_ts_host_s = Some(host_now_s);
                    return BinaryTimingDecision::Emit(self.dev_ts_wrap_epoch);
                }
                // Small boundary-adjacent crossings delivered in the same
                // host tick or a short host batch: the anchored modular
                // prediction agrees and the device span across the crossing is
                // short, so accept the deterministic natural wrap even though
                // the elapsed lower bound has not yet been reached. Exact
                // origin (raw 0) with zero elapsed and a far high anchor stay
                // on the conservative restart path below.
                let elapsed = anchor_elapsed.unwrap_or(0.0);
                let near_boundary = span_ticks <= 100_000;
                let exact_zero_same_tick = cur32 == 0 && elapsed == 0.0;
                if boundary_wrap
                    && self.dev_ts_wrap_epoch == 0
                    && near_boundary
                    && !exact_zero_same_tick
                    && anchor_matches_clock(anchor_raw, anchor_host)
                {
                    self.dev_ts_wrap_epoch = self.dev_ts_wrap_epoch.wrapping_add(1);
                    self.epoch_anchor = Some((cur32, host_now_s));
                    self.reset_candidate = None;
                    self.last_dev_ts_u32 = Some(cur32);
                    self.last_dev_ts_host_s = Some(host_now_s);
                    return BinaryTimingDecision::Emit(self.dev_ts_wrap_epoch);
                }
            }
            // A same-host batch or an offline capture may have no usable
            // initial anchor. Preserve the historical local boundary crossing
            // for that case, but never use it to mint an epoch when a finite
            // anchor exists and contradicts the clock prediction above.
            if host_confirmed_wrap && self.dev_ts_wrap_epoch == 0 && self.epoch_anchor.is_none() {
                self.dev_ts_wrap_epoch = self.dev_ts_wrap_epoch.wrapping_add(1);
                self.epoch_anchor = Some((cur32, host_now_s));
                self.reset_candidate = None;
                self.last_dev_ts_u32 = Some(cur32);
                self.last_dev_ts_host_s = Some(host_now_s);
                return BinaryTimingDecision::Emit(self.dev_ts_wrap_epoch);
            }
            if self.dev_ts_wrap_epoch == 0 {
                // Unproven boundary high->low almost always means the device
                // restarted at/near zero (or a very old low frame arrived).
                // Re-anchor the epoch-0 frontier to it instead of keeping the
                // stale high frontier; later low frames then flow normally.
                let anchor_mismatch = self.epoch_anchor.is_some_and(|(anchor_raw, anchor_host)| {
                    !anchor_matches_clock(anchor_raw, anchor_host)
                });
                if boundary_wrap || anchor_mismatch {
                    self.last_dev_ts_u32 = Some(cur32);
                    self.last_dev_ts_host_s = Some(host_now_s);
                    self.epoch_anchor = host_now_s.is_finite().then_some((cur32, host_now_s));
                }
                // Ordinary backward jitter before a wrap never moves the
                // confirmed frontier.
                return BinaryTimingDecision::Emit(0);
            }

            // A possible restart (or a very late previous-epoch frame). Keep the
            // confirmed high frontier intact; emit candidate frames read-only and
            // only reset to epoch 0 after two onward-increasing low frames.
            if let Some(mut candidate) = self
                .reset_candidate
                .filter(|candidate| candidate.pre_drop_ts == prev32)
            {
                if cur32 > candidate.last_raw && cur32 < candidate.pre_drop_ts {
                    candidate.onward_increases = candidate.onward_increases.saturating_add(1);
                    candidate.last_raw = cur32;
                    candidate.last_host_s = host_now_s;
                    if candidate.onward_increases >= 2 {
                        self.dev_ts_wrap_epoch = 0;
                        self.epoch_anchor = host_now_s.is_finite().then_some((cur32, host_now_s));
                        self.reset_candidate = None;
                        self.last_dev_ts_u32 = Some(cur32);
                        self.last_dev_ts_host_s = Some(host_now_s);
                        return BinaryTimingDecision::Emit(0);
                    }
                    let late_epoch = candidate.late_epoch;
                    self.reset_candidate = Some(candidate);
                    return BinaryTimingDecision::Emit(late_epoch);
                }
                return BinaryTimingDecision::Emit(candidate.late_epoch);
            }
            let anchor_contradicts = self.epoch_anchor.is_some_and(|(anchor_raw, anchor_host)| {
                !anchor_matches_clock(anchor_raw, anchor_host)
            });
            let late_epoch = if let Some((anchor_raw, _)) = self.epoch_anchor {
                if self.dev_ts_wrap_epoch > 0
                    && prev32 <= RESTART_ORIGIN_MAX_US_BINARY
                    && cur32 <= RESTART_ORIGIN_MAX_US_BINARY
                    && cur32 < prev32
                {
                    // A raw-backward origin low frame on a wrapped clock is a
                    // restart candidate. Label candidate frames tentatively
                    // epoch 0; only two onward-increasing low frames commit the
                    // reset, and ordinary late frames never move the frontier.
                    0
                } else if self.dev_ts_wrap_epoch > 1
                    && cur32 < 0x8000_0000
                    && (cur32 < anchor_raw || anchor_contradicts)
                {
                    // After two or more wrapped epochs an origin restart candidate
                    // must not be labelled on epoch-1 if the confirmed reset would
                    // jump back to epoch 0 a frame later. Keep higher late frames
                    // on epoch-1, but origin-adjacent candidates are read as epoch 0
                    // tentatively without moving the confirmed frontier.
                    0
                } else if cur32 < anchor_raw {
                    self.dev_ts_wrap_epoch.saturating_sub(1)
                } else {
                    self.dev_ts_wrap_epoch
                }
            } else {
                self.dev_ts_wrap_epoch
            };
            self.reset_candidate = Some(ResetCandidate {
                pre_drop_ts: prev32,
                last_raw: cur32,
                last_host_s: host_now_s,
                onward_increases: 0,
                late_epoch,
            });
            return BinaryTimingDecision::Emit(late_epoch);
        }

        let forward_ticks = (cur32 - prev32) as u64;
        let forward_s = forward_ticks as f64 * scale * 1e-6;
        let anchor_matches_clock = |anchor_raw: u32, anchor_host: f64| -> bool {
            if !host_now_s.is_finite() || !anchor_host.is_finite() {
                return false;
            }
            let elapsed = (host_now_s - anchor_host).max(0.0);
            let period_s = (1u64 << 32) as f64 * scale * 1e-6;
            if !(period_s.is_finite() && period_s > 0.0) {
                return false;
            }
            let expected_s = (anchor_raw as f64 * scale * 1e-6 + elapsed).rem_euclid(period_s);
            let raw_s = cur32 as f64 * scale * 1e-6;
            let direct_diff = (raw_s - expected_s).abs();
            let circular_diff = direct_diff.min(period_s - direct_diff);
            let tolerance_s = (elapsed * 0.01).max(0.5);
            circular_diff <= tolerance_s
        };
        let forward_plausible = host_elapsed_s
            .is_some_and(|elapsed| forward_s <= elapsed + (forward_s * 0.05).max(0.05));
        let origin_forward = self.dev_ts_wrap_epoch > 0
            && prev32 <= RESTART_ORIGIN_MAX_US_BINARY
            && cur32 <= RESTART_ORIGIN_MAX_US_BINARY;
        let anchor_contradicts_forward =
            self.epoch_anchor.is_some_and(|(anchor_raw, anchor_host)| {
                !anchor_matches_clock(anchor_raw, anchor_host)
            });
        // No-sequence timer streams cannot distinguish a same-batch / small
        // in-place forward reboot from ordinary epoch-N forward progress:
        // raw 0x100 followed by 0x200 at the same or a nearby host time has
        // exactly the same wire evidence. Be deliberately conservative: once
        // wrapped, any raw-forward step (including low-origin increments and
        // arbitrary small positive steps) is current-epoch progress and never
        // opens a restart. Only a raw-backward frame (reset candidate below),
        // a host-proven modular wrap, or an explicit `reset_timing` can return
        // to epoch 0; a host-proven modular wrap enters the next epoch rather
        // than returning to epoch 0. A genuine forward reboot is documented as
        // undetectable without a sequence counter / transport reconnect.
        if self.dev_ts_wrap_epoch == 0
            && host_elapsed_s.is_some()
            && !forward_plausible
            && anchor_contradicts_forward
        {
            // A forward jump after a long pause is also inconsistent with the
            // anchored free-running timer. Treat it as a fresh epoch-0 origin
            // instead of retaining a stale high/low frontier.
            self.last_dev_ts_u32 = Some(cur32);
            self.last_dev_ts_host_s = Some(host_now_s);
            self.epoch_anchor = host_now_s.is_finite().then_some((cur32, host_now_s));
            self.reset_candidate = None;
            return BinaryTimingDecision::Emit(0);
        }
        if allow_defer && self.dev_ts_wrap_epoch > 0 && !forward_plausible && !origin_forward {
            if prev32 < 0x8000_0000 && cur32 >= TIMER_WRAP_HIGH {
                // Two increasing late high frames must not form a fake forward
                // chain after a wrapped low clock. Release directly on the
                // previous epoch without updating last_raw/host.
                return BinaryTimingDecision::Emit(self.dev_ts_wrap_epoch.saturating_sub(1));
            }
            // Any advanced forward jump that host time cannot prove is
            // deferred until the next timestamp resolves late vs forward. This
            // applies to high frontiers (>= 0x80000000) too: gating it on a low
            // frontier let a late 0xA0000000 frame poison the epoch-1 clock.
            return BinaryTimingDecision::Defer;
        }
        if let Some(candidate) = self.reset_candidate {
            if cur32 == prev32 {
                if cur32 >= candidate.pre_drop_ts {
                    self.reset_candidate = None;
                }
            } else if cur32 > prev32 && cur32 < candidate.pre_drop_ts {
                let onward_increases = candidate.onward_increases.saturating_add(1);
                if onward_increases >= 2 {
                    self.dev_ts_wrap_epoch = 0;
                    self.epoch_anchor = host_now_s.is_finite().then_some((cur32, host_now_s));
                    self.reset_candidate = None;
                } else {
                    self.reset_candidate = Some(ResetCandidate {
                        onward_increases,
                        ..candidate
                    });
                }
            } else {
                self.reset_candidate = None;
            }
        }
        self.last_dev_ts_u32 = Some(cur32);
        self.last_dev_ts_host_s = Some(host_now_s);
        BinaryTimingDecision::Emit(self.dev_ts_wrap_epoch)
    }

    fn decode_ready_frame(
        &mut self,
        body: &[u8],
        raw_bytes: Vec<u8>,
        host_now_s: f64,
        out: &mut Vec<DecodedBinaryFrame>,
    ) {
        let Some((cur32, scale)) = self.first_u32_timestamp(body) else {
            if let Ok(frame) = self.unpack_body(body, raw_bytes, true, host_now_s, None) {
                self.stats.frames_ok += 1;
                out.push(frame);
            }
            return;
        };

        // A flushed tentative baseline is promoted only when the next raw
        // timestamp is a plausible local continuation (or host-proven progress).
        // A late old-epoch high frame far above the tentative baseline must not
        // promote it and poison the confirmed clock.
        let mut bypass_defer = false;
        if let Some((tentative_raw, tentative_host)) = self.tentative_forward.take()
            && cur32 > tentative_raw
        {
            let forward_ticks = cur32.wrapping_sub(tentative_raw) as u64;
            let forward_s = forward_ticks as f64 * scale * 1e-6;
            let elapsed = (host_now_s.is_finite() && tentative_host.is_finite())
                .then(|| (host_now_s - tentative_host).max(0.0));
            if forward_elapsed_plausible(forward_ticks, scale, elapsed)
                || forward_s <= LOCAL_PENDING_CONFIRM_WINDOW_S
            {
                self.last_dev_ts_u32 = Some(tentative_raw);
                self.last_dev_ts_host_s = Some(tentative_host);
                self.reset_candidate = None;
                bypass_defer = true;
            }
        }

        let pending = std::mem::take(&mut self.pending_forward);
        if !pending.is_empty() {
            let last_raw = pending.last().expect("non-empty pending chain").raw_ts_u32;
            if cur32 > last_raw {
                if cur32 >= TIMER_WRAP_HIGH {
                    // Two pending frames plus the current frame form a three-frame
                    // increasing chain. A single pending frame is not enough when
                    // the current frame is a far-away old-epoch high timestamp:
                    // require host proof across the confirmed clock or a local
                    // boundary crossing.
                    let confirmed = pending.len() >= 2 || {
                        let total_ticks = self
                            .last_dev_ts_u32
                            .map_or(0, |prev| cur32.wrapping_sub(prev) as u64);
                        let elapsed = self.last_dev_ts_host_s.and_then(|previous| {
                            (host_now_s.is_finite() && previous.is_finite())
                                .then(|| (host_now_s - previous).max(0.0))
                        });
                        let local_s = cur32.wrapping_sub(last_raw) as u64 as f64 * scale * 1e-6;
                        forward_elapsed_plausible(total_ticks, scale, elapsed)
                            || local_s <= LOCAL_PENDING_CONFIRM_WINDOW_S
                    };
                    if confirmed {
                        for frame in pending {
                            self.last_dev_ts_u32 = Some(frame.raw_ts_u32);
                            self.last_dev_ts_host_s = Some(frame.host_now_s);
                            self.reset_candidate = None;
                            if let Ok(decoded) = self.unpack_body(
                                &frame.body,
                                frame.raw_bytes,
                                true,
                                frame.host_now_s,
                                Some(self.dev_ts_wrap_epoch),
                            ) {
                                self.stats.frames_ok += 1;
                                out.push(decoded);
                            }
                        }
                        bypass_defer = true;
                    } else {
                        // The pending frame and the current high frame are late
                        // frames from the previous epoch. Do not touch confirmed
                        // timing state; leave `bypass_defer` false so
                        // `resolve_u32_timing` classifies the current high frame
                        // on the previous epoch as well.
                        let late_epoch = self.dev_ts_wrap_epoch.saturating_sub(1);
                        for frame in pending {
                            if let Ok(decoded) = self.unpack_body(
                                &frame.body,
                                frame.raw_bytes,
                                true,
                                frame.host_now_s,
                                Some(late_epoch),
                            ) {
                                self.stats.frames_ok += 1;
                                out.push(decoded);
                            }
                        }
                    }
                } else {
                    let mut pending = pending;
                    pending.push(PendingBinaryForward {
                        body: body.to_vec(),
                        raw_bytes,
                        raw_ts_u32: cur32,
                        host_now_s,
                    });
                    if pending.len() >= 3 {
                        for frame in pending {
                            self.last_dev_ts_u32 = Some(frame.raw_ts_u32);
                            self.last_dev_ts_host_s = Some(frame.host_now_s);
                            self.reset_candidate = None;
                            if let Ok(decoded) = self.unpack_body(
                                &frame.body,
                                frame.raw_bytes,
                                true,
                                frame.host_now_s,
                                Some(self.dev_ts_wrap_epoch),
                            ) {
                                self.stats.frames_ok += 1;
                                out.push(decoded);
                            }
                        }
                    } else {
                        self.pending_forward = pending;
                    }
                    return;
                }
            } else if cur32 < 0x8000_0000 {
                let confirmed_low = self.last_dev_ts_u32.unwrap_or(last_raw);
                if cur32 <= confirmed_low {
                    // The low frame is itself late/early (at or below the
                    // original confirmed low). That proves the preceding
                    // pending high frame was NOT confirmed current-epoch
                    // progress: release the whole chain read-only on the
                    // previous epoch, never commit it to the current frontier.
                    let late_epoch = self.dev_ts_wrap_epoch.saturating_sub(1);
                    for frame in pending {
                        if let Ok(decoded) = self.unpack_body(
                            &frame.body,
                            frame.raw_bytes,
                            true,
                            frame.host_now_s,
                            Some(late_epoch),
                        ) {
                            self.stats.frames_ok += 1;
                            out.push(decoded);
                        }
                    }
                    // Do not early-return here: the current low frame must go
                    // through the normal timing/restart-candidate resolution so
                    // a raw-backward origin restart is not mislabeled as
                    // current-epoch progress just because a pending late high
                    // frame was released. The pending frame was read-only and
                    // did not touch the confirmed clock/epoch/anchor above.
                } else {
                    // Normal onward low progress: the pending chain was late on the
                    // previous epoch; decode it there without moving last_raw.
                    let late_epoch = self.dev_ts_wrap_epoch.saturating_sub(1);
                    for frame in pending {
                        if let Ok(decoded) = self.unpack_body(
                            &frame.body,
                            frame.raw_bytes,
                            true,
                            frame.host_now_s,
                            Some(late_epoch),
                        ) {
                            self.stats.frames_ok += 1;
                            out.push(decoded);
                        }
                    }
                    bypass_defer = true;
                }
            } else {
                // High duplicate/rewind while a chain is pending: release it as
                // previous-epoch late frames and let normal timing resolution
                // classify the current frame (do not bypass the late-high guard).
                let late_epoch = self.dev_ts_wrap_epoch.saturating_sub(1);
                for frame in pending {
                    if let Ok(decoded) = self.unpack_body(
                        &frame.body,
                        frame.raw_bytes,
                        true,
                        frame.host_now_s,
                        Some(late_epoch),
                    ) {
                        self.stats.frames_ok += 1;
                        out.push(decoded);
                    }
                }
            }
        }

        match self.resolve_u32_timing(cur32, scale, host_now_s, !bypass_defer) {
            BinaryTimingDecision::Emit(epoch) => {
                if let Ok(frame) = self.unpack_body(body, raw_bytes, true, host_now_s, Some(epoch))
                {
                    self.stats.frames_ok += 1;
                    out.push(frame);
                }
            }
            BinaryTimingDecision::Defer => {
                self.pending_forward.push(PendingBinaryForward {
                    body: body.to_vec(),
                    raw_bytes,
                    raw_ts_u32: cur32,
                    host_now_s,
                });
            }
        }
    }

    fn allow_bad_frame_log(&mut self, host_now_s: f64) -> bool {
        if host_now_s.is_finite() {
            match self.bad_frame_window_start_s {
                None => self.bad_frame_window_start_s = Some(host_now_s),
                Some(start) if host_now_s < start => {
                    // Host clock moved backwards (reconnect): start a fresh window.
                    self.bad_frame_window_start_s = Some(host_now_s);
                    self.bad_frames_logged = 0;
                }
                Some(start) if host_now_s - start >= BAD_FRAME_LOG_WINDOW_S => {
                    self.bad_frame_window_start_s = Some(host_now_s);
                    self.bad_frames_logged = 0;
                }
                Some(_) => {}
            }
        }
        if self.bad_frames_logged < MAX_LOGGED_BAD_FRAMES_PER_WINDOW {
            self.bad_frames_logged += 1;
            true
        } else {
            false
        }
    }

    pub fn config(&self) -> &ProtocolConfig {
        &self.config
    }

    pub fn stats(&self) -> &ProtocolStats {
        &self.stats
    }

    /// Encodes field values into a valid wire-format frame according to `self.config`.
    pub fn encode_frame(&self, values: &[f64]) -> Result<Vec<u8>> {
        if values.len() != self.config.fields.len() {
            return Err(SwdScopeError::Protocol(format!(
                "expected {} field values, got {}",
                self.config.fields.len(),
                values.len()
            )));
        }
        let endian = self.config.framing.endian;
        let mut body = Vec::with_capacity(self.config.payload_with_crc_len());
        for (field, &eng_val) in self.config.fields.iter().zip(values.iter()) {
            let raw = if field.scale == 0.0 {
                eng_val - field.offset
            } else {
                (eng_val - field.offset) / field.scale
            };
            let spec = field.field_type.to_scalar_spec();
            let scalar = swdscope_core::ScalarValue::from_f64_for_spec(raw, spec);
            let encoded = spec.encode_to_bytes(scalar, endian)?;
            body.extend_from_slice(&encoded);
        }

        // Append CRC over body
        append_crc(
            &mut body,
            self.config.crc_algorithm(),
            self.config.crc_endian(),
        );

        match self.config.framing.mode {
            FramingMode::MagicHeader => {
                let mut frame =
                    Vec::with_capacity(self.config.framing.sync_bytes.len() + body.len());
                frame.extend_from_slice(&self.config.framing.sync_bytes);
                frame.extend_from_slice(&body);
                Ok(frame)
            }
            FramingMode::Cobs => {
                let mut encoded = cobs_encode(&body);
                encoded.push(0x00);
                Ok(encoded)
            }
            FramingMode::FixedLength => Ok(body),
        }
    }

    /// Feeds incoming stream bytes and returns all completely decoded frames.
    pub fn feed_bytes(&mut self, bytes: &[u8], host_now_s: f64) -> Vec<DecodedBinaryFrame> {
        self.crc_work_budget = self
            .crc_work_budget
            .saturating_add((bytes.len() as u64).saturating_mul(MAX_CRC_WORK_AMPLIFICATION))
            .min(MAX_CRC_WORK_BUDGET);
        if host_now_s.is_finite() {
            match self.last_crc_host_s {
                Some(previous) if host_now_s > previous => {
                    let elapsed = (host_now_s - previous).min(1.0);
                    let idle_tokens = (elapsed * CRC_WORK_REFILL_TOKENS_PER_S) as u64;
                    self.crc_work_budget = self
                        .crc_work_budget
                        .saturating_add(idle_tokens)
                        .min(MAX_CRC_WORK_BUDGET);
                    self.last_crc_host_s = Some(host_now_s);
                }
                Some(_) => {
                    // Keep the greatest host time seen: a wall clock that moves
                    // backwards must not let a later forward tick charge the same
                    // interval again. Non-finite samples reset the baseline below.
                }
                None => self.last_crc_host_s = Some(host_now_s),
            }
        } else {
            self.last_crc_host_s = None;
        }
        let mut frames = Vec::new();
        // Append/drain in bounded chunks so one huge library call cannot
        // transiently allocate the entire input on top of the 64 KiB streaming
        // buffer. Framing state and CRC work tokens persist across chunks, so
        // this is byte-for-byte equivalent to appending the whole slice for
        // normal chunks smaller than the buffer limit.
        const FEED_CHUNK_BYTES: usize = MAX_BINARY_STREAM_BUF_BYTES / 4;
        let mut offset = 0usize;
        loop {
            let remaining = bytes.len().saturating_sub(offset);
            let take = remaining.min(FEED_CHUNK_BYTES);
            if take > 0 {
                self.buf
                    .extend_from_slice(&bytes[offset..offset.saturating_add(take)]);
                offset += take;
            }
            // Parse with a read cursor and compact once; previous start byte
            // is never re-scanned within a chunk.
            let mut start = 0usize;
            match self.config.framing.mode {
                FramingMode::MagicHeader => {
                    self.drain_magic_header(host_now_s, &mut frames, &mut start)
                }
                FramingMode::Cobs => self.drain_cobs(host_now_s, &mut frames, &mut start),
                FramingMode::FixedLength => self.drain_fixed(host_now_s, &mut frames, &mut start),
            }
            if start > 0 {
                self.buf.drain(..start);
            }
            if self.buf.len() > MAX_BINARY_STREAM_BUF_BYTES {
                match self.config.framing.mode {
                    FramingMode::Cobs => {
                        // A delimiterless COBS fragment has no recoverable
                        // frame boundary; drop it as one framing error.
                        let dropped = self.buf.len() as u64;
                        self.buf.clear();
                        // clear() drops the entire accumulated fragment, not
                        // only the bytes above MAX; account for all of them.
                        self.stats.bytes_discarded =
                            self.stats.bytes_discarded.saturating_add(dropped);
                        self.stats.framing_errors += 1;
                    }
                    FramingMode::MagicHeader | FramingMode::FixedLength => {
                        // After draining, the head is an unverified candidate
                        // (typically retained because the CRC budget ran out).
                        // The tail may contain a complete valid frame that has
                        // not been reached yet. Both modes have a fixed frame
                        // length, so retain the unverified head candidate plus a
                        // multi-frame tail window (a maximum frame followed by
                        // trailing garbage, or two complete tail frames). This
                        // is deliberately conservative but bounded: a genuine
                        // frame in the discarded middle is counted in
                        // `bytes_compacted` rather than silently ignored.
                        let frame_len = self.config.payload_with_crc_len()
                            + if self.config.framing.mode == FramingMode::MagicHeader {
                                self.config.framing.sync_bytes.len()
                            } else {
                                0
                            };
                        let head_keep = frame_len.min(self.buf.len());
                        let tail_keep =
                            (frame_len * BINARY_TAIL_WINDOW_FRAMES).min(self.buf.len() - head_keep);
                        let tail_start = self.buf.len() - tail_keep;
                        if tail_start > head_keep {
                            let dropped = tail_start - head_keep;
                            self.buf.drain(head_keep..tail_start);
                            self.stats.bytes_discarded += dropped as u64;
                            self.stats.bytes_compacted += dropped as u64;
                        }
                        self.stats.buffer_compactions += 1;
                        self.stats.framing_errors += 1;
                    }
                }
            }
            if offset >= bytes.len() {
                break;
            }
        }
        frames
    }

    /// Idle-time poll for callers that are not receiving UART bytes right now.
    ///
    /// This feeds no bytes but lets a retained CRC resync backlog consume bounded
    /// idle-time work tokens. Applications should call it periodically with the
    /// monotonic host clock while a protocol session is open; the pipeline does
    /// this on every loop tick (roughly 5-8 ms).
    pub fn poll_idle(&mut self, host_now_s: f64) -> Vec<DecodedBinaryFrame> {
        self.feed_bytes(&[], host_now_s)
    }

    fn crc_work_len(&self) -> u64 {
        let algorithm = self.config.crc_algorithm();
        if algorithm == CrcAlgorithm::None {
            return 0;
        }
        self.config
            .payload_with_crc_len()
            .saturating_sub(algorithm.byte_len())
            .max(1) as u64
    }

    /// Charges CRC byte-work tokens; returns false when throttled.
    fn reserve_crc_work(&mut self) -> bool {
        let cost = self.crc_work_len();
        if cost == 0 {
            return true;
        }
        if self.crc_work_budget >= cost {
            self.crc_work_budget -= cost;
            true
        } else {
            false
        }
    }

    fn drain_magic_header(
        &mut self,
        host_now_s: f64,
        out: &mut Vec<DecodedBinaryFrame>,
        start: &mut usize,
    ) {
        // `sync_bytes` is validated to be at most 16 bytes. Copy it onto the
        // stack instead of cloning a Vec on every feed call.
        let sync_len = self.config.framing.sync_bytes.len();
        let mut sync_storage = [0u8; 16];
        sync_storage[..sync_len].copy_from_slice(&self.config.framing.sync_bytes);
        let sync = &sync_storage[..sync_len];
        let payload_len = self.config.payload_with_crc_len();
        let total_len = sync_len + payload_len;

        loop {
            let Some(pos) = find_subslice(&self.buf[*start..], sync) else {
                // Keep at most `sync_len - 1` trailing bytes that might be a partial sync header.
                let remaining = self.buf.len().saturating_sub(*start);
                if remaining >= sync_len {
                    let keep = sync_len.saturating_sub(1);
                    let drop_n = remaining - keep;
                    *start += drop_n;
                    self.stats.bytes_discarded += drop_n as u64;
                }
                break;
            };
            if pos > 0 {
                *start += pos;
                self.stats.bytes_discarded += pos as u64;
            }
            if self.buf.len().saturating_sub(*start) < total_len {
                break;
            }
            let frame_start = *start;
            let body_start = frame_start + sync_len;
            if !self.reserve_crc_work() {
                // Out of CRC work for this burst: stop at this candidate and
                // retain it (and everything after it) for the next feed. Never
                // skip bytes without checking them: a short sync-heavy noise
                // prefix must not cause the following valid frame to be lost.
                break;
            }
            // Verify directly on the borrowed stream buffer: rejected sync
            // candidates on a noisy/flooded stream must not allocate.
            if verify_crc(&self.buf[body_start..frame_start + total_len], &self.config) {
                let raw_frame = self.buf[frame_start..frame_start + total_len].to_vec();
                let body = self.buf[body_start..frame_start + total_len].to_vec();
                *start += total_len;
                self.decode_ready_frame(&body, raw_frame, host_now_s, out);
            } else {
                // CRC mismatch: record bad frame for Hex Inspector (rate-limited) and advance 1 byte to resync.
                self.stats.crc_errors += 1;
                if self.allow_bad_frame_log(host_now_s) {
                    let raw_frame = self.buf[frame_start..frame_start + total_len].to_vec();
                    out.push(DecodedBinaryFrame {
                        timestamp_s: host_now_s,
                        device_timestamp_us: None,
                        signals: Vec::new(),
                        raw_record: RawFrameRecord {
                            timestamp_s: host_now_s,
                            protocol: format!("{:?}", self.config.framing.mode),
                            crc_ok: false,
                            bytes: raw_frame,
                            summary: "CRC mismatch (resyncing)".into(),
                        },
                    });
                }
                *start += 1;
                self.stats.bytes_discarded += 1;
            }
        }
    }

    fn drain_cobs(
        &mut self,
        host_now_s: f64,
        out: &mut Vec<DecodedBinaryFrame>,
        start: &mut usize,
    ) {
        let expected_len = self.config.payload_with_crc_len();
        while let Some(delim) = self.buf[*start..].iter().position(|&b| b == 0x00) {
            let encoded = self.buf[*start..*start + delim].to_vec();
            let wire_len = (delim + 1) as u64;
            *start += delim + 1;
            if encoded.is_empty() {
                continue;
            }
            match cobs_decode(&encoded) {
                Ok(body) if body.len() == expected_len => {
                    if verify_crc(&body, &self.config) {
                        // COBS delimiter is part of the on-wire frame and of
                        // encode_frame output; keep raw_record byte-exact.
                        let mut raw_wire = encoded;
                        raw_wire.push(0x00);
                        self.decode_ready_frame(&body, raw_wire, host_now_s, out);
                    } else {
                        self.stats.crc_errors += 1;
                        self.stats.bytes_discarded += wire_len;
                    }
                }
                _ => {
                    self.stats.framing_errors += 1;
                    self.stats.bytes_discarded += wire_len;
                }
            }
        }
    }

    fn drain_fixed(
        &mut self,
        host_now_s: f64,
        out: &mut Vec<DecodedBinaryFrame>,
        start: &mut usize,
    ) {
        let total_len = self.config.payload_with_crc_len();
        while self.buf.len().saturating_sub(*start) >= total_len {
            if !self.reserve_crc_work() {
                // Retain the unscanned tail for a future feed with fresh tokens.
                // Skipping candidates here used to leave a truncated-frame prefix
                // that permanently exhausted every subsequent feed's budget.
                break;
            }
            if !verify_crc(&self.buf[*start..*start + total_len], &self.config) {
                self.stats.crc_errors += 1;
                *start += 1;
                self.stats.bytes_discarded += 1;
            } else {
                let body = self.buf[*start..*start + total_len].to_vec();
                *start += total_len;
                self.decode_ready_frame(&body, body.clone(), host_now_s, out);
            }
        }
    }

    fn unpack_body(
        &mut self,
        body: &[u8],
        raw_bytes: Vec<u8>,
        crc_ok: bool,
        host_now_s: f64,
        forced_u32_epoch: Option<u64>,
    ) -> Result<DecodedBinaryFrame> {
        let endian = self.config.framing.endian;
        let mut cursor = 0usize;
        let mut device_ts_us: Option<u64> = None;
        let mut device_ts_s: Option<f64> = None;
        let mut signals = Vec::with_capacity(self.config.fields.len());
        let mut summary_parts = Vec::with_capacity(self.config.fields.len());

        for field in &self.config.fields {
            let spec = field.field_type.to_scalar_spec();
            let sz = spec.byte_size();
            if cursor + sz > body.len() {
                return Err(SwdScopeError::InvalidBufferLength {
                    expected: cursor + sz,
                    actual: body.len(),
                });
            }
            let val = spec.decode_from_bytes(&body[cursor..cursor + sz], endian)?;
            cursor += sz;

            let scaled = val.as_f64() * field.scale + field.offset;
            if !scaled.is_finite() {
                return Err(SwdScopeError::Protocol(format!(
                    "scaled value for field '{}' overflowed to non-finite",
                    field.name
                )));
            }
            if field.role == FieldRole::DeviceTimestamp {
                // Unwrap the 32-bit microsecond timer across its ~71.58-minute
                // rollover. `ProtocolConfig::validate` guarantees exactly one
                // u32 timestamp field with positive scale and non-negative
                // offset, so device clock and `timestamp_s` cannot diverge.
                let cur32 = val.as_f64().max(0.0).round() as u32;
                let epoch = forced_u32_epoch.unwrap_or(self.dev_ts_wrap_epoch);
                let raw_u64 = (epoch << 32) | (cur32 as u64);
                let scaled_us = (raw_u64 as f64) * field.scale + field.offset;
                if !scaled_us.is_finite()
                    || scaled_us < 0.0
                    || scaled_us > u64::MAX as f64
                    || !(scaled_us * 1e-6).is_finite()
                {
                    return Err(SwdScopeError::Protocol(format!(
                        "device_timestamp field '{}' overflows u64 microseconds at epoch {epoch}",
                        field.name
                    )));
                }
                device_ts_us = Some(scaled_us.max(0.0).round() as u64);
                device_ts_s = Some(scaled_us * 1e-6);
                summary_parts.push(format!("{}={:.0}us", field.name, scaled_us));
            } else {
                summary_parts.push(format!("{}={:.3}", field.name, scaled));
                signals.push((field.name.clone(), scaled, field.unit.clone()));
            }
        }

        let timestamp_s = device_ts_s.unwrap_or(host_now_s);

        Ok(DecodedBinaryFrame {
            timestamp_s,
            device_timestamp_us: device_ts_us,
            signals,
            raw_record: RawFrameRecord {
                timestamp_s,
                protocol: format!("{:?}", self.config.framing.mode),
                crc_ok,
                bytes: raw_bytes,
                summary: summary_parts.join(", "),
            },
        })
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn forward_elapsed_plausible(forward_ticks: u64, scale: f64, elapsed: Option<f64>) -> bool {
    let forward_s = forward_ticks as f64 * scale * 1e-6;
    elapsed.is_some_and(|elapsed| forward_s <= elapsed + (forward_s * 0.05).max(0.05))
}

fn append_crc(body: &mut Vec<u8>, algo: CrcAlgorithm, endian: Endianness) {
    match algo {
        CrcAlgorithm::None => {}
        CrcAlgorithm::Checksum8 => body.push(checksum8(body)),
        CrcAlgorithm::Crc16Ccitt => {
            let c = crc16_ccitt(body);
            let bytes = match endian {
                Endianness::Little => c.to_le_bytes(),
                Endianness::Big => c.to_be_bytes(),
            };
            body.extend_from_slice(&bytes);
        }
        CrcAlgorithm::Crc16Modbus => {
            let c = crc16_modbus(body);
            let bytes = match endian {
                Endianness::Little => c.to_le_bytes(),
                Endianness::Big => c.to_be_bytes(),
            };
            body.extend_from_slice(&bytes);
        }
        CrcAlgorithm::Crc32Ieee => {
            let c = crc32_ieee(body);
            let bytes = match endian {
                Endianness::Little => c.to_le_bytes(),
                Endianness::Big => c.to_be_bytes(),
            };
            body.extend_from_slice(&bytes);
        }
    }
}

const fn make_crc16_ccitt_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const fn make_crc16_modbus_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u16;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x0001 != 0 {
                (crc >> 1) ^ 0xA001
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const fn make_crc32_ieee_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC16_CCITT_TABLE: [u16; 256] = make_crc16_ccitt_table();
const CRC16_MODBUS_TABLE: [u16; 256] = make_crc16_modbus_table();
const CRC32_IEEE_TABLE: [u32; 256] = make_crc32_ieee_table();

/// Table-driven CRC-16/CCITT-FALSE used on the noisy-stream verify hot path.
fn crc16_ccitt_table(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        let index = ((crc >> 8) as u8 ^ byte) as usize;
        crc = (crc << 8) ^ CRC16_CCITT_TABLE[index];
    }
    crc
}

/// Table-driven CRC-16/MODBUS used on the noisy-stream verify hot path.
fn crc16_modbus_table(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        let index = ((crc ^ byte as u16) & 0x00FF) as usize;
        crc = (crc >> 8) ^ CRC16_MODBUS_TABLE[index];
    }
    crc
}

/// Table-driven IEEE 802.3 CRC-32 used on the noisy-stream verify hot path.
fn crc32_ieee_table(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let index = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_IEEE_TABLE[index];
    }
    !crc
}

fn verify_crc(body: &[u8], config: &ProtocolConfig) -> bool {
    let algo = config.crc_algorithm();
    if algo == CrcAlgorithm::None {
        return true;
    }
    let crc_len = algo.byte_len();
    let offset_from_end = config
        .framing
        .crc
        .as_ref()
        .and_then(|c| c.offset_from_end)
        .unwrap_or(crc_len);
    if body.len() < offset_from_end || offset_from_end < crc_len {
        return false;
    }
    let split = body.len() - offset_from_end;
    let payload = &body[..split];
    let crc_bytes = &body[split..split + crc_len];
    let endian = config.crc_endian();

    match algo {
        CrcAlgorithm::None => true,
        CrcAlgorithm::Checksum8 => checksum8(payload) == crc_bytes[0],
        CrcAlgorithm::Crc16Ccitt => {
            let expected = crc16_ccitt_table(payload);
            let actual = match endian {
                Endianness::Little => u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]),
                Endianness::Big => u16::from_be_bytes([crc_bytes[0], crc_bytes[1]]),
            };
            expected == actual
        }
        CrcAlgorithm::Crc16Modbus => {
            let expected = crc16_modbus_table(payload);
            let actual = match endian {
                Endianness::Little => u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]),
                Endianness::Big => u16::from_be_bytes([crc_bytes[0], crc_bytes[1]]),
            };
            expected == actual
        }
        CrcAlgorithm::Crc32Ieee => {
            let expected = crc32_ieee_table(payload);
            let actual = match endian {
                Endianness::Little => {
                    u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]])
                }
                Endianness::Big => {
                    u32::from_be_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]])
                }
            };
            expected == actual
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANUAL_YAML: &str = r#"
transport:
  type: uart
  baudrate: 2000000
framing:
  mode: magic_header
  sync_bytes: [0xAA, 0x55]
  endian: little
  crc:
    algorithm: crc16_ccitt
    offset_from_end: 2
fields:
  - name: timestamp_us
    type: u32
    role: device_timestamp
  - name: motor_iq
    type: i16
    scale: 0.001
    unit: "A"
  - name: bus_voltage
    type: u16
    scale: 0.01
    unit: "V"
  - name: fault_flags
    type: u8
"#;

    #[test]
    fn yaml_magic_header_protocol_handles_garbage_and_chunked_reads() {
        let cfg = ProtocolConfig::from_yaml_str(MANUAL_YAML).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();

        let f1 = dec.encode_frame(&[150_000.0, -3.456, 24.15, 7.0]).unwrap();
        let mut corrupted = dec.encode_frame(&[160_000.0, 1.0, 24.0, 0.0]).unwrap();
        corrupted[5] ^= 0xFF; // corrupt payload to trigger CRC failure
        let f2 = dec.encode_frame(&[170_000.0, 4.321, 23.85, 0.0]).unwrap();

        let mut wire = vec![0xDE, 0xAD, 0xAA, 0x00]; // leading noise
        wire.extend_from_slice(&f1);
        wire.extend_from_slice(&corrupted);
        wire.extend_from_slice(&f2);

        // Feed byte-by-byte to stress incremental state machine
        let mut decoded = Vec::new();
        for b in wire {
            decoded.extend(dec.feed_bytes(&[b], 0.0));
        }
        let valid: Vec<_> = decoded
            .into_iter()
            .filter(|f| f.raw_record.crc_ok)
            .collect();

        assert_eq!(valid.len(), 2);
        assert_eq!(dec.stats().frames_ok, 2);
        assert!(dec.stats().crc_errors >= 1);
        assert_eq!(valid[0].device_timestamp_us, Some(150_000));
        assert!((valid[0].timestamp_s - 0.15).abs() < 1e-6);
        assert!((valid[0].signals[0].1 - (-3.456)).abs() < 1e-3);
        assert!((valid[0].signals[1].1 - 24.15).abs() < 1e-2);
        assert!((valid[1].signals[0].1 - 4.321).abs() < 1e-3);
    }

    #[test]
    fn cobs_framing_mode_roundtrips_frames_with_zero_bytes() {
        let yaml = r#"
framing:
  mode: cobs
  endian: big
  crc:
    algorithm: crc16_modbus
fields:
  - name: iq
    type: f32
  - name: status
    type: u16
"#;
        let cfg = ProtocolConfig::from_yaml_str(yaml).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        // Values that produce lots of 0x00 bytes in binary
        let frame = dec.encode_frame(&[0.0, 0.0]).unwrap();
        let out = dec.feed_bytes(&frame, 1.25);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].signals[0].1, 0.0);
        assert_eq!(out[0].signals[1].1, 0.0);
    }

    #[test]
    fn validate_rejects_non_trailing_crc_duplicate_fields_and_oversized_frames() {
        let bad_offset = MANUAL_YAML.replace("offset_from_end: 2", "offset_from_end: 4");
        assert!(ProtocolConfig::from_yaml_str(&bad_offset).is_err());
        let none_crc_offset = MANUAL_YAML.replace(
            "    algorithm: crc16_ccitt\n    offset_from_end: 2",
            "    algorithm: none\n    offset_from_end: 2",
        );
        assert!(ProtocolConfig::from_yaml_str(&none_crc_offset).is_err());

        let duplicate = r#"
framing:
  mode: magic_header
  sync_bytes: [0xAA]
fields:
  - name: iq
    type: f32
  - name: iq
    type: u16
"#;
        assert!(ProtocolConfig::from_yaml_str(duplicate).is_err());

        let mut huge =
            String::from("framing:\n  mode: magic_header\n  sync_bytes: [0xAA]\nfields:\n");
        for i in 0..20 {
            huge.push_str(&format!("  - name: field_{i}\n    type: f64\n"));
        }
        // 20 * 8 = 160 bytes payload, still valid
        assert!(ProtocolConfig::from_yaml_str(&huge).is_ok());
        for i in 20..2100 {
            huge.push_str(&format!("  - name: field_{i}\n    type: f64\n"));
        }
        let err = ProtocolConfig::from_yaml_str(&huge).unwrap_err();
        assert!(err.to_string().contains("at most 256") || err.to_string().contains("exceeds"));
    }

    #[test]
    fn fixed_length_and_partial_cobs_frames_decode_correctly() {
        let fixed_yaml = r#"
framing:
  mode: fixed_length
  endian: little
  crc:
    algorithm: checksum8
fields:
  - name: seq
    type: u16
  - name: value
    type: f32
"#;
        let cfg = ProtocolConfig::from_yaml_str(fixed_yaml).unwrap();
        let mut enc = BinaryFrameDecoder::new(cfg).unwrap();
        let f1 = enc.encode_frame(&[1.0, 2.5]).unwrap();
        let f2 = enc.encode_frame(&[2.0, -3.25]).unwrap();
        assert_eq!(f1.len(), 2 + 4 + 1);
        let mut wire = Vec::new();
        wire.extend_from_slice(&[0x00, 0xFF]); // leading noise -> resync bytewise
        wire.extend_from_slice(&f1);
        wire.extend_from_slice(&f2);
        let mut decoded = Vec::new();
        for chunk in wire.chunks(3) {
            decoded.extend(enc.feed_bytes(chunk, 0.0));
        }
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].signals[1].1, 2.5);
        assert!((decoded[1].signals[1].1 - (-3.25)).abs() < 1e-9);

        let cobs_yaml = r#"
framing:
  mode: cobs
fields:
  - name: value
    type: u32
"#;
        let mut enc =
            BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(cobs_yaml).unwrap()).unwrap();
        let frame = enc.encode_frame(&[0x1122_3344 as f64]).unwrap();
        let split = frame.len() / 2;
        assert!(enc.feed_bytes(&frame[..split], 0.0).is_empty());
        let decoded = enc.feed_bytes(&frame[split..], 0.0);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].signals[0].1, 0x1122_3344 as f64);
        assert_eq!(enc.stats().frames_ok, 1);
    }

    #[test]
    fn device_timestamp_uses_wall_gap_to_distinguish_wrap_from_restart() {
        let yaml = r#"
framing:
  mode: fixed_length
fields:
  - name: timestamp_us
    type: u32
    role: device_timestamp
  - name: value
    type: u8
"#;
        let cfg = ProtocolConfig::from_yaml_str(yaml).unwrap();
        let mut wrap = BinaryFrameDecoder::new(cfg.clone()).unwrap();
        let first = wrap.encode_frame(&[0x7000_0000 as f64, 1.0]).unwrap();
        let second = wrap.encode_frame(&[0x0000_0010 as f64, 2.0]).unwrap();
        assert_eq!(wrap.feed_bytes(&first, 0.0).len(), 1);
        // A continuous free-running timer anchored at 0x70000000 wraps to
        // approximately 0x10 after 2415.919 s.
        let decoded = wrap.feed_bytes(&second, 2415.919);
        assert_eq!(decoded[0].device_timestamp_us, Some((1u64 << 32) | 0x10));
        // The same raw values after a much longer pause contradict the anchored
        // clock prediction and are a restart, not natural epoch-1 progress.
        let mut long_pause = BinaryFrameDecoder::new(wrap.config().clone()).unwrap();
        long_pause.feed_bytes(&first, 0.0);
        assert_eq!(
            long_pause.feed_bytes(&second, 2500.0)[0].device_timestamp_us,
            Some(0x10)
        );
        assert_eq!(
            long_pause.feed_bytes(
                &long_pause.encode_frame(&[0x100_u32 as f64, 0.0]).unwrap(),
                2500.001,
            )[0]
            .device_timestamp_us,
            Some(0x100)
        );

        let mut reset = BinaryFrameDecoder::new(cfg).unwrap();
        let first = reset.encode_frame(&[0x9000_0000_u32 as f64, 1.0]).unwrap();
        let second = reset.encode_frame(&[10.0, 2.0]).unwrap();
        assert_eq!(reset.feed_bytes(&first, 0.0).len(), 1);
        let decoded = reset.feed_bytes(&second, 1.0);
        assert_eq!(decoded[0].device_timestamp_us, Some(10));

        let mut continuous = BinaryFrameDecoder::new(
            ProtocolConfig::from_yaml_str(
                r#"
framing:
  mode: fixed_length
fields:
  - name: timestamp_us
    type: u32
    role: device_timestamp
"#,
            )
            .unwrap(),
        )
        .unwrap();
        let before_wrap = continuous.encode_frame(&[0xFFFF_FFF0_u32 as f64]).unwrap();
        let after_wrap = continuous.encode_frame(&[32.0]).unwrap();
        continuous.feed_bytes(&before_wrap, 0.0);
        let decoded = continuous.feed_bytes(&after_wrap, 0.000048);
        assert_eq!(decoded[0].device_timestamp_us, Some((1u64 << 32) | 0x20));

        let mut jitter = BinaryFrameDecoder::new(continuous.config().clone()).unwrap();
        jitter.dev_ts_wrap_epoch = 1;
        jitter.last_dev_ts_u32 = Some(100_000_000);
        jitter.last_dev_ts_host_s = Some(0.0);
        let late = jitter.encode_frame(&[99_999_000.0]).unwrap();
        let decoded = jitter.feed_bytes(&late, 0.001);
        assert_eq!(
            decoded[0].device_timestamp_us,
            Some((1u64 << 32) | 99_999_000)
        );
    }

    fn timestamp_only_decoder() -> BinaryFrameDecoder {
        let yaml = r#"
framing:
  mode: fixed_length
fields:
  - name: timestamp_us
    type: u32
    role: device_timestamp
"#;
        BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(yaml).unwrap()).unwrap()
    }

    #[test]
    fn protocol_config_denies_unknown_fields_in_every_struct() {
        let typo_algorithm = MANUAL_YAML.replace("algorithm: crc16_ccitt", "algoritm: crc16_ccitt");
        let err = ProtocolConfig::from_yaml_str(&typo_algorithm).unwrap_err();
        assert!(err.to_string().contains("algoritm"), "{err}");

        let typo_scale = MANUAL_YAML.replace("scale: 0.001", "scal: 0.001");
        let err = ProtocolConfig::from_yaml_str(&typo_scale).unwrap_err();
        assert!(err.to_string().contains("scal"), "{err}");

        let unknown_transport = MANUAL_YAML.replace(
            "  baudrate: 2000000",
            "  baudrate: 2000000\n  baudrate_typo: 1",
        );
        let err = ProtocolConfig::from_yaml_str(&unknown_transport).unwrap_err();
        assert!(err.to_string().contains("baudrate_typo"), "{err}");

        let unknown_framing = MANUAL_YAML.replace(
            "  sync_bytes: [0xAA, 0x55]",
            "  sync_bytes: [0xAA, 0x55]\n  modee: cobs",
        );
        let err = ProtocolConfig::from_yaml_str(&unknown_framing).unwrap_err();
        assert!(err.to_string().contains("modee"), "{err}");

        let unknown_crc = MANUAL_YAML.replace(
            "    offset_from_end: 2",
            "    offset_from_end: 2\n    poly: 0x1021",
        );
        let err = ProtocolConfig::from_yaml_str(&unknown_crc).unwrap_err();
        assert!(err.to_string().contains("poly"), "{err}");

        let mut unknown_top = MANUAL_YAML.to_string();
        unknown_top.push_str("extra_top_key: 1\n");
        let err = ProtocolConfig::from_yaml_str(&unknown_top).unwrap_err();
        assert!(err.to_string().contains("extra_top_key"), "{err}");

        // The complete, correctly spelled protocol still parses.
        assert!(ProtocolConfig::from_yaml_str(MANUAL_YAML).is_ok());
    }

    #[test]
    fn load_from_path_rejects_oversized_protocol_file() {
        let path = std::env::temp_dir().join(format!(
            "swdscope_protocol_oversize_{}.yaml",
            std::process::id()
        ));
        let mut content = MANUAL_YAML.to_string();
        content.push_str(&"#".repeat(1024 * 1024));
        std::fs::write(&path, content).unwrap();
        let err = ProtocolConfig::load_from_path(&path).unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(err.to_string().contains("exceeds"), "{err}");
    }

    #[test]
    fn device_timestamp_first_wrap_requires_host_proof_not_boundary_alone() {
        let mut dec = timestamp_only_decoder();
        // Regression for audit H1: a high->low transition across the classic
        // 0xC0000000/0x40000000 boundary is NOT proof of wrap. A reboot at
        // host t=1s after 0xC0000000 must stay at epoch 0 (raw=0), not jump to
        // 4294.967296 seconds.
        dec.feed_bytes(&dec.encode_frame(&[0xC000_0000_u32 as f64]).unwrap(), 0.0);
        let restarted = dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 1.0);
        assert_eq!(restarted.len(), 1);
        assert_eq!(restarted[0].device_timestamp_us, Some(0));
        assert!(restarted[0].timestamp_s.abs() < 1e-9);
        let next = dec.feed_bytes(&dec.encode_frame(&[256.0]).unwrap(), 1.01);
        assert_eq!(next[0].device_timestamp_us, Some(0x100));

        // Two frames in one batch (identical host timestamp) cannot prove a
        // multi-second forward span either; the boundary alone is not used.
        let mut wire = dec.encode_frame(&[0xFFFF_0000_u32 as f64]).unwrap();
        wire.extend_from_slice(&dec.encode_frame(&[0.0]).unwrap());
        let mut same_batch = timestamp_only_decoder();
        let decoded = same_batch.feed_bytes(&wire, 0.0);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].device_timestamp_us, Some(0xFFFF_0000));
        assert_eq!(decoded[1].device_timestamp_us, Some(0));

        // With host elapsed time covering the forward span, a real natural
        // wrap is still recognised immediately.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_0000_u32 as f64]).unwrap(), 0.0);
        let decoded = dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 0.07);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].device_timestamp_us, Some(1u64 << 32));
        assert!((decoded[0].timestamp_s - 4_294.967_296).abs() < 1e-9);

        // A multi-second natural wrap is accepted when the host gap covers it.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFF0_0000_u32 as f64]).unwrap(), 0.0);
        let decoded = dec.feed_bytes(&dec.encode_frame(&[0x0020_0000_u32 as f64]).unwrap(), 3.2);
        assert_eq!(decoded.len(), 1);
        assert_eq!(
            decoded[0].device_timestamp_us,
            Some((1u64 << 32) | 0x0020_0000)
        );
    }

    #[test]
    fn device_timestamp_epoch_one_late_frames_do_not_clear_epoch() {
        let mut dec = timestamp_only_decoder();
        assert_eq!(
            dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0)[0]
                .device_timestamp_us,
            Some(0xFFFF_F000)
        );
        assert_eq!(
            dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 0.0)[0].device_timestamp_us,
            Some(1u64 << 32)
        );
        let forward = dec.feed_bytes(&dec.encode_frame(&[0x1000_0000_u32 as f64]).unwrap(), 300.0);
        assert_eq!(
            forward[0].device_timestamp_us,
            Some((1u64 << 32) | 0x1000_0000)
        );

        // Backward jump of 134s (>50ms) after a tiny host gap: an ordinary late
        // frame, not a restart. It must remain in epoch 1.
        let late = dec.feed_bytes(
            &dec.encode_frame(&[0x0800_0000_u32 as f64]).unwrap(),
            300.001,
        );
        assert_eq!(
            late[0].device_timestamp_us,
            Some((1u64 << 32) | 0x0800_0000)
        );
        // Returning to the previous timeline must not trigger the restart
        // confirmation and must keep epoch 1.
        let normal = dec.feed_bytes(&dec.encode_frame(&[0x1000_0100_u32 as f64]).unwrap(), 500.0);
        assert_eq!(
            normal[0].device_timestamp_us,
            Some((1u64 << 32) | 0x1000_0100)
        );
    }

    #[test]
    fn device_timestamp_reset_timing_and_confirmed_device_reset() {
        // Explicit transport/session reset starts a fresh epoch immediately.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x1000_0000_u32 as f64]).unwrap(), 0.0);
        dec.reset_timing();
        let fresh = dec.feed_bytes(&dec.encode_frame(&[10.0]).unwrap(), 5.0);
        assert_eq!(fresh[0].device_timestamp_us, Some(10));

        // Without an explicit reset, a single backward frame after epoch 1 is
        // ambiguous and stays in epoch 1. Two consecutive onward-increasing
        // frames below the pre-drop timestamp confirm a device restart.
        let mut auto = timestamp_only_decoder();
        auto.feed_bytes(&auto.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        auto.feed_bytes(&auto.encode_frame(&[0.0]).unwrap(), 0.0);
        auto.feed_bytes(
            &auto.encode_frame(&[0x1000_0000_u32 as f64]).unwrap(),
            300.0,
        );
        let first = auto.feed_bytes(&auto.encode_frame(&[10.0]).unwrap(), 1.0);
        let second = auto.feed_bytes(&auto.encode_frame(&[20.0]).unwrap(), 1.01);
        let third = auto.feed_bytes(&auto.encode_frame(&[30.0]).unwrap(), 1.02);
        let fourth = auto.feed_bytes(&auto.encode_frame(&[40.0]).unwrap(), 1.03);
        assert_eq!(first[0].device_timestamp_us, Some((1u64 << 32) | 10));
        assert_eq!(second[0].device_timestamp_us, Some((1u64 << 32) | 20));
        assert_eq!(third[0].device_timestamp_us, Some(30));
        assert_eq!(fourth[0].device_timestamp_us, Some(40));
    }

    #[test]
    fn table_driven_crc_matches_reference_and_all_algorithms_roundtrip() {
        for len in [0usize, 1, 2, 3, 7, 15, 64, 255, 1024] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                .collect();
            assert_eq!(crc16_ccitt_table(&data), crc16_ccitt(&data));
            assert_eq!(crc16_modbus_table(&data), crc16_modbus(&data));
            assert_eq!(crc32_ieee_table(&data), crc32_ieee(&data));
        }
        for (algo_name, algo) in [
            ("checksum8", CrcAlgorithm::Checksum8),
            ("crc16_ccitt", CrcAlgorithm::Crc16Ccitt),
            ("crc16_modbus", CrcAlgorithm::Crc16Modbus),
            ("crc32_ieee", CrcAlgorithm::Crc32Ieee),
        ] {
            let yaml = format!(
                "framing:\n  mode: fixed_length\n  crc:\n    algorithm: {algo_name}\nfields:\n  - name: a\n    type: u32\n  - name: b\n    type: i16\n"
            );
            let mut dec =
                BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(&yaml).unwrap()).unwrap();
            assert_eq!(dec.config().crc_algorithm(), algo);
            let frame = dec
                .encode_frame(&[0x1234_5678_u32 as f64, -1234.0])
                .unwrap();
            let out = dec.feed_bytes(&frame, 0.0);
            assert_eq!(out.len(), 1, "{algo_name}");
            assert!(out[0].raw_record.crc_ok);
            assert_eq!(out[0].signals[0].1, 0x1234_5678 as f64);
            assert_eq!(out[0].signals[1].1, -1234.0);
        }
    }

    fn corrupt_manual_frame() -> Vec<u8> {
        // sync (2) + payload (9 zero bytes) + CRC16 (zero, deliberately wrong).
        let mut frame = vec![0xAA, 0x55];
        frame.extend_from_slice(&[0u8; 9]);
        frame.extend_from_slice(&[0u8; 2]);
        frame
    }

    #[test]
    fn bad_frame_log_budget_uses_pure_time_window_across_good_frames() {
        let mut dec =
            BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(MANUAL_YAML).unwrap()).unwrap();
        let corrupt = corrupt_manual_frame();
        let mut wire = Vec::new();
        for _ in 0..25 {
            wire.extend_from_slice(&corrupt);
        }
        let out = dec.feed_bytes(&wire, 0.0);
        let bad: Vec<_> = out
            .iter()
            .filter(|frame| !frame.raw_record.crc_ok)
            .collect();
        assert_eq!(bad.len(), 20);
        assert_eq!(dec.stats().frames_ok, 0);
        assert!(dec.stats().crc_errors >= 25);

        let good = dec.encode_frame(&[2000.0, 2.0, 24.0, 1.0]).unwrap();
        let good_out = dec.feed_bytes(&good, 0.0);
        assert_eq!(good_out.len(), 1);
        assert!(good_out[0].raw_record.crc_ok);
        assert_eq!(dec.stats().frames_ok, 1);

        // "20 bad -> good -> bad" within the same time window must stay capped:
        // a good frame cannot be used to bypass the bad-frame log rate limit.
        assert!(dec.feed_bytes(&corrupt, 0.0).is_empty());

        // Once the time window has elapsed, bad frames become visible again.
        let bad_again = dec.feed_bytes(&corrupt, 1.0);
        assert_eq!(bad_again.len(), 1);
        assert!(!bad_again[0].raw_record.crc_ok);
    }

    #[test]
    fn bad_frame_log_budget_refills_over_time_window() {
        let mut dec =
            BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(MANUAL_YAML).unwrap()).unwrap();
        let corrupt = corrupt_manual_frame();
        let mut wire = Vec::new();
        for _ in 0..20 {
            wire.extend_from_slice(&corrupt);
        }
        assert_eq!(dec.feed_bytes(&wire, 0.0).len(), 20);
        assert!(dec.feed_bytes(&corrupt, 0.5).is_empty());
        let refilled = dec.feed_bytes(&corrupt, 1.0);
        assert_eq!(refilled.len(), 1);
        assert!(!refilled[0].raw_record.crc_ok);
    }

    #[test]
    fn magic_header_sync_flood_stays_capped_and_bounded() {
        let yaml = r#"
framing:
  mode: magic_header
  sync_bytes: [0xAA]
  crc:
    algorithm: crc16_ccitt
fields:
  - name: a
    type: u32
  - name: b
    type: u32
"#;
        let mut dec =
            BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(yaml).unwrap()).unwrap();
        let flood = vec![0xAAu8; 64 * 1024];
        let out = dec.feed_bytes(&flood, 0.0);
        // Every offset is a CRC-failing candidate, but the bad-frame log stays
        // capped at 20 records per budget window.
        assert_eq!(out.len(), 20);
        assert!(out.iter().all(|frame| !frame.raw_record.crc_ok));
        assert_eq!(dec.stats().frames_ok, 0);
        assert!(dec.stats().crc_errors > 10_000);
        assert_eq!(dec.stats().bytes_discarded + 10, flood.len() as u64);
    }

    #[test]
    fn device_timestamp_late_high_frame_after_wrap_keeps_epoch_and_clock() {
        let mut dec = timestamp_only_decoder();
        assert_eq!(
            dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0)[0]
                .device_timestamp_us,
            Some(0xFFFF_F000)
        );
        assert_eq!(
            dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0)[0]
                .device_timestamp_us,
            Some((1u64 << 32) | 0x100)
        );

        // A late frame from before the wrap has a high raw timestamp >= 0xC
        // right after a confirmed wrapped low. It is released immediately on
        // the previous epoch and must not overwrite the current low clock.
        let late = dec.feed_bytes(&dec.encode_frame(&[0xFFFF_E000_u32 as f64]).unwrap(), 0.0);
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].device_timestamp_us, Some(0xFFFF_E000));

        // The next normal low frame stays in epoch 1 and does not bump epoch.
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));
    }

    #[test]
    fn device_timestamp_late_mid_high_frames_do_not_poison_clock() {
        // Mirrors the residual H2 reproduction with 0xA0000000 in the middle
        // of the high half after a wrapped low clock.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        for raw in [0x200u32, 0x300, 0x400] {
            let out = dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), 0.0);
            if raw == 0x200 {
                assert_eq!(out.len(), 2);
                assert_eq!(out[0].device_timestamp_us, Some(0xA000_0000));
                assert_eq!(out[1].device_timestamp_us, Some((1u64 << 32) | 0x200));
            } else {
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].device_timestamp_us, Some((1u64 << 32) | raw as u64));
            }
        }

        // A late 0x20000000 frame after a small low clock is also kept out of
        // the current epoch and does not poison last_raw.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x2000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let out = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].device_timestamp_us, Some(0x2000_0000));
        assert_eq!(out[1].device_timestamp_us, Some((1u64 << 32) | 0x200));

        // Late 0xA0000000 followed by a large normal low 0x20000000: the
        // deferred late frame is resolved first and the normal frame stays epoch 1.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let out = dec.feed_bytes(&dec.encode_frame(&[0x2000_0000_u32 as f64]).unwrap(), 0.0);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].device_timestamp_us, Some(0xA000_0000));
        assert_eq!(out[1].device_timestamp_us, Some((1u64 << 32) | 0x2000_0000));
    }

    #[test]
    fn device_timestamp_same_batch_crossing_high_boundary_is_forward() {
        // Lookahead from a low clock: A is deferred, then B > A proves A was
        // legitimate forward progress and both decode in epoch 1.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xBFFF_FF00_u32 as f64]).unwrap(), 0.002)
                .is_empty()
        );
        let out = dec.feed_bytes(&dec.encode_frame(&[0xC010_0000_u32 as f64]).unwrap(), 0.004);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].device_timestamp_us, Some((1u64 << 32) | 0xBFFF_FF00));
        assert_eq!(out[1].device_timestamp_us, Some((1u64 << 32) | 0xC010_0000));

        // Once the clock is confirmed in the high region, crossing 0xC0000000
        // with a 1.05s device gap and tiny host gap is ordinary forward progress.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        let a = dec.feed_bytes(
            &dec.encode_frame(&[0xBFFF_FF00_u32 as f64]).unwrap(),
            4000.0,
        );
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].device_timestamp_us, Some((1u64 << 32) | 0xBFFF_FF00));
        let b = dec.feed_bytes(
            &dec.encode_frame(&[0xC010_0000_u32 as f64]).unwrap(),
            4001.1,
        );
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].device_timestamp_us, Some((1u64 << 32) | 0xC010_0000));
    }

    #[test]
    fn binary_flush_pending_and_reset_timing_semantics() {
        // Pending mid-high candidate flush without host proof: tentative current
        // epoch view, no confirmed clock mutation.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let flushed = dec.flush_pending(0.0);
        assert_eq!(flushed.len(), 1);
        assert_eq!(
            flushed[0].device_timestamp_us,
            Some((1u64 << 32) | 0xA000_0000)
        );
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));

        // Single legitimate crossing with enough host time: flush commits it
        // as current-epoch forward progress.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xBFFF_FF00_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let flushed = dec.flush_pending(4000.0);
        assert_eq!(flushed.len(), 1);
        assert_eq!(
            flushed[0].device_timestamp_us,
            Some((1u64 << 32) | 0xBFFF_FF00)
        );
        let next = dec.feed_bytes(&dec.encode_frame(&[0xBFFF_FF50_u32 as f64]).unwrap(), 0.0);
        assert_eq!(
            next[0].device_timestamp_us,
            Some((1u64 << 32) | 0xBFFF_FF50)
        );

        // reset_timing discards a pending candidate from the old session.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        dec.reset_timing();
        assert!(dec.flush_pending(0.0).is_empty());
        let fresh = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(fresh[0].device_timestamp_us, Some(0x200));
    }

    #[test]
    fn increasing_late_high_chain_cannot_forge_epoch_or_poison_low_clock() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);

        for raw in [0xFFFF_E000u32, 0xFFFF_F000] {
            let late = dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), 0.0);
            assert_eq!(late.len(), 1);
            assert_eq!(late[0].device_timestamp_us, Some(raw as u64));
        }
        for raw in [0x200u32, 0x300] {
            let normal = dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), 0.0);
            assert_eq!(normal.len(), 1);
            assert_eq!(
                normal[0].device_timestamp_us,
                Some((1u64 << 32) | raw as u64)
            );
        }

        // Two increasing late mid-high frames stay pending as a chain; a
        // following normal onward low releases the whole chain as previous-epoch
        // late frames and continues epoch 1.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let chained = dec.feed_bytes(&dec.encode_frame(&[0xA000_0100_u32 as f64]).unwrap(), 0.0);
        assert!(chained.is_empty());
        let chained = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(chained.len(), 3);
        assert_eq!(chained[0].device_timestamp_us, Some(0xA000_0000));
        assert_eq!(chained[1].device_timestamp_us, Some(0xA000_0100));
        assert_eq!(chained[2].device_timestamp_us, Some((1u64 << 32) | 0x200));
        let next = dec.feed_bytes(&dec.encode_frame(&[0x300_u32 as f64]).unwrap(), 0.0);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x300));
    }

    #[test]
    fn below_old_threshold_late_forward_is_buffered_and_cannot_reset_epoch() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x1000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let resolved = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].device_timestamp_us, Some(0x1000_0000));
        assert_eq!(resolved[1].device_timestamp_us, Some((1u64 << 32) | 0x200));
        for raw in [0x300u32, 0x400] {
            let normal = dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), 0.0);
            assert_eq!(
                normal[0].device_timestamp_us,
                Some((1u64 << 32) | raw as u64)
            );
        }

        // Host-proven forward progress is immediate, while an unproven single
        // candidate flush is tentative current-epoch and leaves the low clock.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        let forward = dec.feed_bytes(&dec.encode_frame(&[0x1000_0000_u32 as f64]).unwrap(), 300.0);
        assert_eq!(
            forward[0].device_timestamp_us,
            Some((1u64 << 32) | 0x1000_0000)
        );

        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x1000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let flushed = dec.flush_pending(0.0);
        assert_eq!(flushed.len(), 1);
        assert_eq!(
            flushed[0].device_timestamp_us,
            Some((1u64 << 32) | 0x1000_0000)
        );
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));
    }

    #[test]
    fn flush_forward_candidate_is_tentative_and_discard_pending_is_side_effect_free() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xBFFF_FF00_u32 as f64]).unwrap(), 0.002)
                .is_empty()
        );
        // Silent 1.3s host gap does not prove a 3211s device jump, so flush
        // shows the candidate on the current epoch without committing it.
        let flushed = dec.flush_pending(1.3);
        assert_eq!(flushed.len(), 1);
        assert_eq!(
            flushed[0].device_timestamp_us,
            Some((1u64 << 32) | 0xBFFF_FF00)
        );
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 1.31);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));
        assert!(dec.flush_pending(10.0).is_empty());

        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        dec.discard_pending();
        assert!(dec.flush_pending(1000.0).is_empty());
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));
    }

    #[test]
    fn epoch_increment_requires_anchor_host_coverage() {
        // A second wrap is accepted only when host elapsed since the epoch
        // anchor covers the full device cycle.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        let high = dec.feed_bytes(
            &dec.encode_frame(&[0xC000_F000_u32 as f64]).unwrap(),
            4000.0,
        );
        assert_eq!(
            high[0].device_timestamp_us,
            Some((1u64 << 32) | 0xC000_F000)
        );
        // Only 4030s since anchor (< 4294.967s span minus 5%): reject fake wrap.
        let low = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 4030.0);
        assert_eq!(low[0].device_timestamp_us, Some((1u64 << 32) | 0x200));

        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        let high = dec.feed_bytes(
            &dec.encode_frame(&[0xC000_F000_u32 as f64]).unwrap(),
            4000.0,
        );
        assert_eq!(
            high[0].device_timestamp_us,
            Some((1u64 << 32) | 0xC000_F000)
        );
        let low = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 4300.0);
        assert_eq!(low[0].device_timestamp_us, Some((2u64 << 32) | 0x200));
    }

    #[test]
    fn tentative_flush_baseline_recovers_on_forward_extension() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xBFFF_FF00_u32 as f64]).unwrap(), 0.002)
                .is_empty()
        );
        let flushed = dec.flush_pending(1.3);
        assert_eq!(flushed.len(), 1);
        assert_eq!(
            flushed[0].device_timestamp_us,
            Some((1u64 << 32) | 0xBFFF_FF00)
        );
        // Repeated idle flushes with no queued frames keep the tentative baseline.
        assert!(dec.flush_pending(1.4).is_empty());

        // B > tentative A promotes A as the baseline; C/D continue epoch 1.
        for (raw, host) in [
            (0xC010_0000u32, 1.31),
            (0xC010_0100, 1.311),
            (0xC010_0200, 1.312),
        ] {
            let out = dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].device_timestamp_us, Some((1u64 << 32) | raw as u64));
        }
    }

    #[test]
    fn pending_chain_confirms_on_third_high_or_crossing_c() {
        // Three verified-increasing high frames below 0xC confirm as a chain.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x9000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x9000_0100_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let confirmed = dec.feed_bytes(&dec.encode_frame(&[0x9000_0200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(confirmed.len(), 3);
        for (i, raw) in [0x9000_0000u32, 0x9000_0100, 0x9000_0200]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                confirmed[i].device_timestamp_us,
                Some((1u64 << 32) | raw as u64)
            );
        }
        let next = dec.feed_bytes(&dec.encode_frame(&[0x9000_0300_u32 as f64]).unwrap(), 0.0);
        assert_eq!(
            next[0].device_timestamp_us,
            Some((1u64 << 32) | 0x9000_0300)
        );

        // Two mid-high pending frames followed by a frame >= 0xC confirms the
        // whole chain as current-epoch forward progress.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0100_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        let confirmed = dec.feed_bytes(&dec.encode_frame(&[0xC000_0000_u32 as f64]).unwrap(), 0.0);
        assert_eq!(confirmed.len(), 3);
        for (i, raw) in [0xA000_0000u32, 0xA000_0100, 0xC000_0000]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                confirmed[i].device_timestamp_us,
                Some((1u64 << 32) | raw as u64)
            );
        }
    }

    #[test]
    fn pending_high_followed_by_late_low_frontier_stays_epoch_one() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x2000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        // Audit H3: a low frame <= original confirmed low proves the pending
        // high was NOT confirmed current-epoch progress. Release it read-only
        // on the previous epoch and keep the confirmed low clock unchanged.
        let frontier = dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.001);
        assert_eq!(frontier.len(), 2);
        assert_eq!(frontier[0].device_timestamp_us, Some(0x2000_0000));
        assert_eq!(frontier[1].device_timestamp_us, Some((1u64 << 32) | 0x100));
        // A follow-up implausible high jump is again only pending (it must not
        // ride on the polluted frontier); the next normal low releases it as
        // previous-epoch data and continues epoch 1.
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0x2000_0100_u32 as f64]).unwrap(), 0.002)
                .is_empty()
        );
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.003);
        assert_eq!(next.len(), 2);
        assert_eq!(next[0].device_timestamp_us, Some(0x2000_0100));
        assert_eq!(next[1].device_timestamp_us, Some((1u64 << 32) | 0x200));
        let next2 = dec.feed_bytes(&dec.encode_frame(&[0x300_u32 as f64]).unwrap(), 0.004);
        assert_eq!(next2[0].device_timestamp_us, Some((1u64 << 32) | 0x300));
    }

    #[test]
    fn discard_and_reset_clear_chain_and_tentative() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0100_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        dec.discard_pending();
        assert!(dec.flush_pending(1000.0).is_empty());
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));

        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xBFFF_FF00_u32 as f64]).unwrap(), 0.002)
                .is_empty()
        );
        assert_eq!(dec.flush_pending(1.3).len(), 1);
        dec.discard_pending();
        let next = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 1.31);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));

        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_F000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x100_u32 as f64]).unwrap(), 0.0);
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0000_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        assert!(
            dec.feed_bytes(&dec.encode_frame(&[0xA000_0100_u32 as f64]).unwrap(), 0.0)
                .is_empty()
        );
        dec.reset_timing();
        assert!(dec.flush_pending(1000.0).is_empty());
        let fresh = dec.feed_bytes(&dec.encode_frame(&[0x200_u32 as f64]).unwrap(), 0.0);
        assert_eq!(fresh[0].device_timestamp_us, Some(0x200));
    }

    #[test]
    fn pending_mid_high_frame_is_not_confirmed_by_far_late_old_epoch_high_frame() {
        let mut dec = timestamp_only_decoder();
        let feed = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            let frame = dec.encode_frame(&[raw as f64]).unwrap();
            dec.feed_bytes(&frame, host)
        };
        assert_eq!(
            feed(&mut dec, 0xFFFF_F000, 0.0)[0].device_timestamp_us,
            Some(0xFFFF_F000)
        );
        assert_eq!(
            feed(&mut dec, 0x0000_0100, 0.0)[0].device_timestamp_us,
            Some((1u64 << 32) | 0x100)
        );
        // A single unproven mid-high frame is held in lookahead.
        assert!(feed(&mut dec, 0x1000_0000, 0.001).is_empty());
        // The far late old-epoch high frame must not be mistaken for proof that
        // the pending frame belongs to epoch 1. Both belong to epoch 0.
        let late = feed(&mut dec, 0xFFFF_0000, 0.002);
        let timestamps: Vec<_> = late.iter().map(|f| f.device_timestamp_us).collect();
        assert_eq!(timestamps, vec![Some(0x1000_0000), Some(0xFFFF_0000)]);
        // Confirmed clock stays on the low epoch-1 frontier.
        let next = feed(&mut dec, 0x0000_0200, 0.003);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));
    }

    #[test]
    fn flushed_tentative_baseline_is_not_promoted_by_far_late_old_epoch_high_frame() {
        let mut dec = timestamp_only_decoder();
        let feed = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            let frame = dec.encode_frame(&[raw as f64]).unwrap();
            dec.feed_bytes(&frame, host)
        };
        feed(&mut dec, 0xFFFF_F000, 0.0);
        feed(&mut dec, 0x0000_0100, 0.0);
        assert!(feed(&mut dec, 0x1000_0000, 0.001).is_empty());
        let flushed = dec.flush_pending(1.3);
        assert_eq!(flushed.len(), 1);
        assert_eq!(
            flushed[0].device_timestamp_us,
            Some((1u64 << 32) | 0x1000_0000)
        );
        // This is not a forward extension of the tentative high frame; it is a
        // late frame from epoch 0 and must not promote the tentative baseline.
        let late = feed(&mut dec, 0xFFFF_0000, 1.31);
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].device_timestamp_us, Some(0xFFFF_0000));
        let next = feed(&mut dec, 0x0000_0200, 1.32);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].device_timestamp_us, Some((1u64 << 32) | 0x200));
    }

    #[test]
    fn cobs_bad_frames_accumulate_discarded_wire_bytes() {
        let yaml = r#"
framing:
  mode: cobs
  crc:
    algorithm: checksum8
fields:
  - name: value
    type: u8
"#;
        let mut dec =
            BinaryFrameDecoder::new(ProtocolConfig::from_yaml_str(yaml).unwrap()).unwrap();
        // Valid COBS/length but wrong checksum (expected checksum is 42).
        let mut bad_crc = cobs_encode(&[42, 0]);
        bad_crc.push(0);
        assert!(dec.feed_bytes(&bad_crc, 0.0).is_empty());
        assert_eq!(dec.stats().crc_errors, 1);
        assert_eq!(dec.stats().framing_errors, 0);
        assert_eq!(dec.stats().bytes_discarded, bad_crc.len() as u64);

        // Decodes to a 1-byte body, but payload+CRC length must be 2 bytes.
        let malformed = [0x02, 0x01, 0x00];
        assert!(dec.feed_bytes(&malformed, 0.0).is_empty());
        assert_eq!(dec.stats().crc_errors, 1);
        assert_eq!(dec.stats().framing_errors, 1);
        assert_eq!(
            dec.stats().bytes_discarded,
            (bad_crc.len() + malformed.len()) as u64
        );
    }

    fn worst_case_fields_yaml(mode_line: &str) -> String {
        let mut yaml = format!(
            "framing:\n  mode: {mode_line}\n  sync_bytes: [0xAA]\n  crc:\n    algorithm: crc32_ieee\nfields:\n"
        );
        for i in 0..256 {
            yaml.push_str(&format!("  - name: f{i}\n    type: f64\n"));
        }
        yaml
    }

    #[test]
    fn magic_header_crc_work_is_bounded_on_dense_sync_flood() {
        let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("magic_header")).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let flood = vec![0xAAu8; 64 * 1024];
        let out = dec.feed_bytes(&flood, 0.0);
        // Bad-frame records remain rate limited, and full-frame CRC attempts
        // are capped by the byte-work budget (previously ~65k attempts).
        assert_eq!(out.len(), 20);
        assert!(out.iter().all(|f| !f.raw_record.crc_ok));
        assert_eq!(dec.stats().frames_ok, 0);
        assert!(
            dec.stats().crc_errors > 0
                && dec.stats().crc_errors <= MAX_CRC_WORK_BUDGET / dec.crc_work_len(),
            "crc_errors={} exceeded bounded budget",
            dec.stats().crc_errors
        );
        assert!(
            dec.stats().crc_errors < 10_000,
            "dense-sync flood must be throttled: attempts={}",
            dec.stats().crc_errors
        );
    }

    #[test]
    fn fixed_length_crc_work_and_allocation_are_bounded_on_bad_flood() {
        let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("fixed_length")).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let flood = vec![0u8; 64 * 1024];
        let out = dec.feed_bytes(&flood, 0.0);
        assert!(out.is_empty());
        assert_eq!(dec.stats().frames_ok, 0);
        assert!(
            dec.stats().crc_errors > 0
                && dec.stats().crc_errors <= MAX_CRC_WORK_BUDGET / dec.crc_work_len(),
            "crc_errors={} exceeded bounded budget",
            dec.stats().crc_errors
        );
        assert!(
            dec.stats().crc_errors < 10_000,
            "fixed-length flood must be throttled: attempts={}",
            dec.stats().crc_errors
        );
    }

    #[test]
    fn binary_high_clock_late_low_is_read_only_and_restart_resets_after_evidence() {
        let mut dec = timestamp_only_decoder();
        let ts = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)[0].device_timestamp_us
        };
        assert_eq!(ts(&mut dec, 0xFFFF_0000, 0.0), Some(0xFFFF_0000));
        assert_eq!(ts(&mut dec, 0x1000, 0.07), Some((1u64 << 32) | 0x1000));
        assert_eq!(
            ts(&mut dec, 0xC100_0000, 3241.0),
            Some((1u64 << 32) | 0xC100_0000)
        );
        let late = dec.feed_bytes(
            &dec.encode_frame(&[0x0200_0000_u32 as f64]).unwrap(),
            3241.1,
        );
        assert_eq!(
            late[0].device_timestamp_us,
            Some((1u64 << 32) | 0x0200_0000)
        );
        let next = dec.feed_bytes(
            &dec.encode_frame(&[0xC200_0000_u32 as f64]).unwrap(),
            3258.0,
        );
        assert_eq!(
            next[0].device_timestamp_us,
            Some((1u64 << 32) | 0xC200_0000)
        );

        // Restart during the proven high clock: candidate frames stay on epoch 0
        // and do not move the high frontier until two onward increases confirm.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_0000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x1000_u32 as f64]).unwrap(), 0.07);
        dec.feed_bytes(
            &dec.encode_frame(&[0xC100_0000_u32 as f64]).unwrap(),
            3241.0,
        );
        let first = dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 3242.0);
        let second = dec.feed_bytes(&dec.encode_frame(&[10.0]).unwrap(), 3242.1);
        let third = dec.feed_bytes(&dec.encode_frame(&[20.0]).unwrap(), 3242.2);
        assert_eq!(first[0].device_timestamp_us, Some(0));
        assert_eq!(second[0].device_timestamp_us, Some(10));
        assert_eq!(third[0].device_timestamp_us, Some(20));
        let fourth = dec.feed_bytes(&dec.encode_frame(&[30.0]).unwrap(), 3242.3);
        assert_eq!(fourth[0].device_timestamp_us, Some(30));
    }

    #[test]
    fn crc_budget_retains_candidates_and_short_noise_does_not_drop_valid_frames() {
        let cfg_magic =
            ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("magic_header")).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg_magic).unwrap();
        let valid_values: Vec<f64> = (0..256).map(|i| i as f64 + 0.25).collect();
        let valid = dec.encode_frame(&valid_values).unwrap();
        let mut wire = vec![0xAAu8; 400];
        wire.extend_from_slice(&valid);
        let out = dec.feed_bytes(&wire, 0.0);
        assert_eq!(dec.stats().frames_ok, 1);
        assert!(out.iter().any(|f| f.raw_record.crc_ok));
        let good = out.iter().find(|f| f.raw_record.crc_ok).unwrap();
        assert_eq!(good.signals.len(), 256);
        assert!((good.signals[255].1 - 255.25).abs() < 1e-12);

        let cfg_fixed =
            ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("fixed_length")).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg_fixed).unwrap();
        let valid = dec.encode_frame(&valid_values).unwrap();
        let mut wire = vec![0x55u8; 100];
        wire.extend_from_slice(&valid);
        let out = dec.feed_bytes(&wire, 0.0);
        assert_eq!(dec.stats().frames_ok, 1);
        assert!(out.iter().any(|f| f.raw_record.crc_ok));

        // One corrupt frame must not permanently desynchronize fixed-length mode:
        // scanning pauses when tokens run out, retains unscanned bytes, and resumes
        // as clean frames arrive until all of them decode.
        let mut dec = BinaryFrameDecoder::new(
            ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("fixed_length")).unwrap(),
        )
        .unwrap();
        let mut bad = dec.encode_frame(&valid_values).unwrap();
        bad[0] ^= 0x01;
        let _ = dec.feed_bytes(&bad, 0.0);
        let mut decoded = 0usize;
        for step in 0..8 {
            let frame = dec.encode_frame(&valid_values).unwrap();
            let out = dec.feed_bytes(&frame, 0.1 + step as f64 * 0.1);
            decoded += out.iter().filter(|f| f.raw_record.crc_ok).count();
        }
        assert_eq!(
            decoded, 8,
            "all clean frames after one CRC error must recover"
        );
        assert_eq!(dec.stats().frames_ok, 8);
    }

    #[test]
    fn binary_long_gap_restart_and_multi_wrap_origin_candidates() {
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_0000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x1000_u32 as f64]).unwrap(), 0.07);
        dec.feed_bytes(
            &dec.encode_frame(&[0xC100_0000_u32 as f64]).unwrap(),
            3241.0,
        );
        let first = dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 9000.0);
        let second = dec.feed_bytes(&dec.encode_frame(&[10.0]).unwrap(), 9001.0);
        let third = dec.feed_bytes(&dec.encode_frame(&[20.0]).unwrap(), 9002.0);
        assert_eq!(first[0].device_timestamp_us, Some(0));
        assert_eq!(second[0].device_timestamp_us, Some(10));
        assert_eq!(third[0].device_timestamp_us, Some(20));

        // Two real wraps, then a restart: origin-adjacent candidates must not be
        // emitted on epoch 1 only to jump back to epoch 0 when confirmed.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_0000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x1000_u32 as f64]).unwrap(), 0.07);
        dec.feed_bytes(
            &dec.encode_frame(&[0xC000_0000_u32 as f64]).unwrap(),
            3230.0,
        );
        dec.feed_bytes(&dec.encode_frame(&[0x2000_u32 as f64]).unwrap(), 4310.0);
        let high = dec.feed_bytes(
            &dec.encode_frame(&[0xC100_0000_u32 as f64]).unwrap(),
            7550.0,
        );
        assert_eq!(
            high[0].device_timestamp_us,
            Some((2u64 << 32) | 0xC100_0000)
        );
        let first = dec.feed_bytes(&dec.encode_frame(&[0.0]).unwrap(), 7551.0);
        let second = dec.feed_bytes(&dec.encode_frame(&[10.0]).unwrap(), 7552.0);
        let third = dec.feed_bytes(&dec.encode_frame(&[20.0]).unwrap(), 7553.0);
        assert_eq!(first[0].device_timestamp_us, Some(0));
        assert_eq!(second[0].device_timestamp_us, Some(10));
        assert_eq!(third[0].device_timestamp_us, Some(20));

        // Even when the first observed post-reboot raw value is already beyond
        // 16.7 s (or above the old anchor raw), after multiple wraps it is a
        // tentative epoch-0 candidate until two onward increases confirm.
        let mut dec = timestamp_only_decoder();
        dec.feed_bytes(&dec.encode_frame(&[0xFFFF_0000_u32 as f64]).unwrap(), 0.0);
        dec.feed_bytes(&dec.encode_frame(&[0x1000_u32 as f64]).unwrap(), 0.07);
        dec.feed_bytes(
            &dec.encode_frame(&[0xC000_0000_u32 as f64]).unwrap(),
            3230.0,
        );
        dec.feed_bytes(&dec.encode_frame(&[0x2000_u32 as f64]).unwrap(), 4310.0);
        dec.feed_bytes(
            &dec.encode_frame(&[0xC100_0000_u32 as f64]).unwrap(),
            7550.0,
        );
        let first = dec.feed_bytes(
            &dec.encode_frame(&[0x0200_0000_u32 as f64]).unwrap(),
            7551.0,
        );
        let second = dec.feed_bytes(
            &dec.encode_frame(&[0x0200_0010_u32 as f64]).unwrap(),
            7552.0,
        );
        let third = dec.feed_bytes(
            &dec.encode_frame(&[0x0200_0020_u32 as f64]).unwrap(),
            7553.0,
        );
        assert_eq!(first[0].device_timestamp_us, Some(0x0200_0000));
        assert_eq!(second[0].device_timestamp_us, Some(0x0200_0010));
        assert_eq!(third[0].device_timestamp_us, Some(0x0200_0020));
    }

    #[test]
    fn crc_idle_time_ticks_recover_a_valid_frame_after_a_dense_flood() {
        let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("magic_header")).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let values: Vec<f64> = (0..256).map(|i| i as f64 + 0.5).collect();
        let valid = dec.encode_frame(&values).unwrap();
        let mut wire = vec![0xAAu8; 64 * 1024];
        wire.extend_from_slice(&valid);
        let first = dec.feed_bytes(&wire, 0.0);
        assert!(!first.iter().any(|f| f.raw_record.crc_ok));
        assert_eq!(dec.stats().frames_ok, 0);
        let mut decoded = false;
        let mut t = 0.0;
        for _ in 0..160 {
            t += 0.05;
            let frames = dec.feed_bytes(&[], t);
            assert!(dec.crc_work_budget <= MAX_CRC_WORK_BUDGET);
            if frames.iter().any(|f| f.raw_record.crc_ok) {
                decoded = true;
                break;
            }
        }
        assert!(
            decoded,
            "idle-time CRC tokens must eventually emit the retained valid frame"
        );
        assert_eq!(dec.stats().frames_ok, 1);
        // A single huge host-time jump still refills only one capped budget.
        let before = dec.crc_work_budget;
        let _ = dec.feed_bytes(&[], t + 3600.0);
        assert!(dec.crc_work_budget <= MAX_CRC_WORK_BUDGET);
        assert!(dec.crc_work_budget >= before);

        // A backwards wall-clock step followed by a return to the old maximum
        // must not earn duplicate idle tokens.
        let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("magic_header")).unwrap();
        let mut oscillating = BinaryFrameDecoder::new(cfg).unwrap();
        let _ = oscillating.feed_bytes(&wire, 100.0);
        let errors_before = oscillating.stats().crc_errors;
        for i in 0..50 {
            let t = if i % 2 == 0 { 99.9 } else { 100.0 };
            let _ = oscillating.poll_idle(t);
        }
        assert_eq!(oscillating.stats().crc_errors, errors_before);
        assert_eq!(oscillating.stats().frames_ok, 0);
    }

    #[test]
    fn config_rejects_unsupported_transport_bad_timestamp_and_zero_scale() {
        let bad_transport = MANUAL_YAML.replace("type: uart", "type: spi");
        let err = ProtocolConfig::from_yaml_str(&bad_transport).unwrap_err();
        assert!(err.to_string().contains("uart"), "{err}");

        let yaml = "framing:\n  mode: fixed_length\nfields:\n  - name: t\n    type: f32\n    role: device_timestamp\n";
        let err = ProtocolConfig::from_yaml_str(yaml).unwrap_err();
        assert!(err.to_string().contains("must have type u32"), "{err}");

        let mut cfg = timestamp_only_decoder().config().clone();
        cfg.fields[0].scale = -1.0;
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("scale must be positive"), "{err}");

        let mut two_timestamps: ProtocolConfig = serde_yaml::from_str(MANUAL_YAML).unwrap();
        two_timestamps.fields[1].role = FieldRole::DeviceTimestamp;
        let err = two_timestamps.validate().unwrap_err();
        assert!(
            err.to_string().contains("at most one device_timestamp"),
            "{err}"
        );

        let zero_scale = MANUAL_YAML.replace("scale: 0.001", "scale: 0.0");
        let err = ProtocolConfig::from_yaml_str(&zero_scale).unwrap_err();
        assert!(err.to_string().contains("non-zero"), "{err}");

        // Tiny positive scales are valid (only exact zero is rejected). The
        // encoder must divide by it instead of treating it like zero.
        let tiny = "framing:\n  mode: fixed_length\nfields:\n  - name: v\n    type: f64\n    scale: 1e-20\n";
        let cfg = ProtocolConfig::from_yaml_str(tiny).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let wire = dec.encode_frame(&[2.5]).unwrap();
        let out = dec.feed_bytes(&wire, 0.0);
        assert_eq!(out.len(), 1);
        assert!((out[0].signals[0].1 - 2.5).abs() < 1e-9);
    }

    #[test]
    fn config_rejects_yaml_alias_amplification_before_deserialising() {
        let yaml = "_base: &base [1, 2, 3, 4]\ncopy: *base\n";
        let err = ProtocolConfig::from_yaml_str(yaml).unwrap_err();
        assert!(err.to_string().contains("anchors/aliases"), "{err}");
    }

    #[test]
    fn crc_endian_is_independent_of_field_endian_for_modbus() {
        let yaml = r#"
framing:
  mode: fixed_length
  endian: big
  crc:
    algorithm: crc16_modbus
    endian: little
fields:
  - name: value
    type: u16
"#;
        let cfg = ProtocolConfig::from_yaml_str(yaml).unwrap();
        assert_eq!(cfg.crc_endian(), Endianness::Little);
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let wire = dec.encode_frame(&[1.0]).unwrap();
        // Registers 00 01, standard Modbus CRC over them is 0x70C0 -> wire C0 70.
        assert_eq!(wire, vec![0x00, 0x01, 0xC0, 0x70]);
        let out = dec.feed_bytes(&wire, 0.0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].signals[0].1, 1.0);
        // Without an explicit crc.endian the historical inherit behaviour stays.
        let inherited = yaml.replace("    endian: little\n", "");
        let cfg = ProtocolConfig::from_yaml_str(&inherited).unwrap();
        assert_eq!(cfg.crc_endian(), Endianness::Big);
    }

    #[test]
    fn huge_single_feed_is_chunked_without_losing_frames() {
        let cfg = ProtocolConfig::from_yaml_str(MANUAL_YAML).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let mut wire = Vec::new();
        for i in 0..8000u32 {
            wire.extend_from_slice(&dec.encode_frame(&[i as f64, 1.0, 24.0, 3.0]).unwrap());
        }
        assert!(wire.len() > MAX_BINARY_STREAM_BUF_BYTES);
        let frames = dec.feed_bytes(&wire, 0.0);
        assert_eq!(frames.len(), 8000);
        assert_eq!(frames[0].device_timestamp_us, Some(0));
        assert_eq!(frames[7999].device_timestamp_us, Some(7999));
        assert_eq!(dec.stats().frames_ok, 8000);
        assert_eq!(dec.stats().framing_errors, 0);
    }

    #[test]
    fn r1_high_frontier_unproven_forward_is_deferred_not_confirmed() {
        for (frontier, late, host_in) in [
            (0x9000_0000u32, 0xA000_0000u32, 2500.0f64),
            (0xF000_0000u32, 0xFFFF_0000u32, 4200.0),
        ] {
            let ts = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
                dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)[0]
                    .device_timestamp_us
            };
            let mut dec = timestamp_only_decoder();
            assert_eq!(ts(&mut dec, 0xFFFF_0000, 0.0), Some(0xFFFF_0000));
            assert_eq!(ts(&mut dec, 0x100, 0.07), Some((1u64 << 32) | 0x100));
            assert_eq!(
                ts(&mut dec, frontier, host_in),
                Some((1u64 << 32) | frontier as u64)
            );
            // A late high frame only 10 ms later cannot be a >268 s forward
            // jump just because the confirmed frontier is in the high half.
            let out = dec.feed_bytes(&dec.encode_frame(&[late as f64]).unwrap(), host_in + 0.01);
            assert!(out.is_empty(), "late high must be deferred read-only");
            // Real low/mid continuation resolves the pending frame onto the
            // previous epoch and keeps the confirmed frontier monotonic.
            let real = frontier + 0x100;
            let out = dec.feed_bytes(&dec.encode_frame(&[real as f64]).unwrap(), host_in + 0.02);
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].device_timestamp_us, Some(late as u64));
            assert_eq!(out[1].device_timestamp_us, Some((1u64 << 32) | real as u64));
            for delta in [0x200u32, 0x300] {
                assert_eq!(
                    ts(&mut dec, frontier + delta, host_in + 0.03),
                    Some((1u64 << 32) | (frontier + delta) as u64)
                );
            }
        }
    }

    #[test]
    fn r1_first_cycle_long_pause_reboot_is_not_a_wrap() {
        for host in [3000.0, 5000.0] {
            let ts = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
                dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)[0]
                    .device_timestamp_us
            };
            let mut dec = timestamp_only_decoder();
            assert_eq!(ts(&mut dec, 0x9000_0000, 0.0), Some(0x9000_0000));
            assert_eq!(ts(&mut dec, 0, host), Some(0));
            assert_eq!(ts(&mut dec, 0x100, host + 0.001), Some(0x100));
            assert_eq!(ts(&mut dec, 0x200, host + 0.002), Some(0x200));
        }
    }

    #[test]
    fn r1_crc_budget_retains_unverified_head_past_64k_and_recovers_on_idle() {
        let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml("magic_header")).unwrap();
        let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
        let values: Vec<f64> = (0..256).map(|i| i as f64 + 0.25).collect();
        let valid = dec.encode_frame(&values).unwrap();
        // The valid frame is the unverified head candidate; hostile sync bytes
        // follow it and push the stream buffers past 64 KiB. With no CRC tokens
        // this feed can only apply overflow trimming, which must keep the head.
        dec.buf = valid.clone();
        dec.buf.resize(MAX_BINARY_STREAM_BUF_BYTES + 2048, 0xAA);
        dec.crc_work_budget = 0;
        let first = dec.feed_bytes(&[], 0.0);
        assert!(!first.iter().any(|f| f.raw_record.crc_ok));
        // The unverified head frame window plus the multi-frame tail window
        // (three maximum-frame lengths) are retained; only the middle is
        // dropped and explicitly counted.
        assert_eq!(dec.buf.len(), valid.len() * 4);
        assert!(dec.stats().bytes_compacted > 0);
        assert_eq!(dec.stats().buffer_compactions, 1);
        assert_eq!(dec.buf[..valid.len()], valid, "unverified head was cut off");
        assert_eq!(dec.crc_work_budget, 0);
        let recovered = dec.poll_idle(1.0);
        assert!(
            recovered.iter().any(|f| f.raw_record.crc_ok),
            "idle CRC refill must recover the retained valid frame"
        );
        assert_eq!(dec.stats().frames_ok, 1);
    }

    #[test]
    fn r1_protocol_yaml_accepts_utf8_bom_but_still_rejects_aliases() {
        let yaml = "\u{feff}framing:\n  mode: fixed_length\nfields:\n  - name: t\n    type: u32\n    role: device_timestamp\n  - name: iq\n    type: f32\n";
        let cfg = ProtocolConfig::from_yaml_str(yaml).expect("BOM is valid UTF-8 YAML");
        assert_eq!(cfg.fields.len(), 2);
        assert!(cfg.validate().is_ok());
        let bomb = "\u{feff}a: &x [1,1]\nb: *x\n";
        assert!(ProtocolConfig::from_yaml_str(bomb).is_err());
    }

    #[test]
    fn r3_binary_no_seq_forward_origin_reboot_is_undetectable_and_stays_epoch1() {
        let feed = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)
                .into_iter()
                .map(|f| f.device_timestamp_us)
                .collect::<Vec<_>>()
        };
        // Deliberate conservative design tradeoff: a Binary stream has no
        // sequence counter, so after a wrap a same-batch or nearby-host
        // raw-forward step in the timer origin is bit-for-bit identical to an
        // in-place forward reboot. All such steps remain on epoch 1; only a
        // raw-backward restart or reset_timing() can return to epoch 0. A
        // host-proven modular wrap enters the next epoch, not epoch 0.
        for (next_raw, next_host) in [
            (0x200u32, 0.07f64),
            (0x200, 0.93),
            (0x200, 1.0),
            (0x200, 10.07),
            (0x200, 10.14),
            (0x2100, 1.0),
        ] {
            let mut dec = timestamp_only_decoder();
            assert_eq!(feed(&mut dec, 0xFFFF_0000, 0.0), vec![Some(0xFFFF_0000)]);
            assert_eq!(
                feed(&mut dec, 0x100, 0.07),
                vec![Some((1u64 << 32) | 0x100)]
            );
            let forward = feed(&mut dec, next_raw, next_host);
            assert_eq!(
                forward,
                vec![Some((1u64 << 32) | next_raw as u64)],
                "forward step raw={next_raw:#x} host={next_host} must not infer a reboot"
            );
            for delta in [0x100u32, 0x200, 0x300] {
                assert_eq!(
                    feed(&mut dec, next_raw + delta, next_host + 0.0005),
                    vec![Some((1u64 << 32) | (next_raw + delta) as u64)],
                    "epoch 1 must persist raw={next_raw:#x} host={next_host}"
                );
            }
        }

        // Raw-backward origin movement is still treated as a restart candidate
        // and commits to epoch 0 after two onward-increasing low frames.
        let mut dec = timestamp_only_decoder();
        feed(&mut dec, 0xFFFF_0000, 0.0);
        feed(&mut dec, 0x100, 0.07);
        feed(&mut dec, 0x200, 0.071);
        assert_eq!(feed(&mut dec, 0x100, 0.072), vec![Some(0x100)]);
        assert_eq!(feed(&mut dec, 0x120, 0.073), vec![Some(0x120)]);
        assert_eq!(feed(&mut dec, 0x140, 0.074), vec![Some(0x140)]);
        assert_eq!(feed(&mut dec, 0x160, 0.075), vec![Some(0x160)]);
    }

    #[test]
    fn m2_binary_natural_wrap_host_matrix_and_long_pause_restart() {
        let feed = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)[0].device_timestamp_us
        };
        for host in [0.0, 0.004, 0.015, 0.02, 0.066, 0.1, 1.0] {
            let mut dec = timestamp_only_decoder();
            assert_eq!(feed(&mut dec, 0xFFFF_0000, 0.0), Some(0xFFFF_0000));
            assert_eq!(
                feed(&mut dec, 0x100, host),
                Some((1u64 << 32) | 0x100),
                "natural wrap host={host}"
            );
            assert_eq!(
                feed(&mut dec, 0x200, host + 0.0001),
                Some((1u64 << 32) | 0x200),
                "wrap must persist host={host}"
            );
        }
        for host in [2500.0, 5000.0, 9000.0] {
            let mut dec = timestamp_only_decoder();
            feed(&mut dec, 0xFFFF_0000, 0.0);
            assert_eq!(
                feed(&mut dec, 0x100, host),
                Some(0x100),
                "long pause host={host} is a restart"
            );
            assert_eq!(feed(&mut dec, 0x200, host + 0.0001), Some(0x200));
        }
    }

    #[test]
    fn m1_binary_fixed_and_magic_100k_noise_recover_tail_frame_on_poll() {
        for mode in ["fixed_length", "magic_header"] {
            let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml(mode)).unwrap();
            let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
            let values: Vec<f64> = (0..256).map(|i| i as f64 + 0.25).collect();
            let valid = dec.encode_frame(&values).unwrap();
            let noise_byte = if mode == "magic_header" {
                0xAAu8
            } else {
                0x55u8
            };
            let mut wire = vec![noise_byte; 100_000];
            wire.extend_from_slice(&valid);
            let first = dec.feed_bytes(&wire, 0.0);
            let mut decoded = first.iter().any(|f| f.raw_record.crc_ok);
            let mut t = 0.0;
            for _ in 0..30 {
                if decoded {
                    break;
                }
                t += 0.05;
                let out = dec.poll_idle(t);
                decoded = out.iter().any(|f| f.raw_record.crc_ok);
            }
            assert!(
                decoded,
                "mode={mode} frames_ok={} crc_errors={} framing={} bytes_discarded={}",
                dec.stats().frames_ok,
                dec.stats().crc_errors,
                dec.stats().framing_errors,
                dec.stats().bytes_discarded
            );
            assert_eq!(dec.stats().frames_ok, 1, "mode={mode}");
            assert!(
                dec.stats().bytes_discarded <= 100_000,
                "mode={mode}: valid frame bytes must not be counted as discarded: {}",
                dec.stats().bytes_discarded
            );
            let out = dec.poll_idle(t);
            assert!(
                !out.iter().any(|f| f.raw_record.crc_ok),
                "mode={mode}: frame must be emitted exactly once"
            );
        }
    }

    #[test]
    fn r3_binary_wrap_same_batch_and_small_forward_steps_stay_epoch_one() {
        let feed = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)
                .into_iter()
                .map(|f| f.device_timestamp_us)
                .collect::<Vec<_>>()
        };
        let mut dec = timestamp_only_decoder();
        assert_eq!(feed(&mut dec, 0xFFFF_0000, 0.0), vec![Some(0xFFFF_0000)]);
        assert_eq!(
            feed(&mut dec, 0x100, 0.020),
            vec![Some((1u64 << 32) | 0x100)]
        );
        // Same-batch raw-forward step in the timer origin must not be inferred
        // as an in-place forward reboot.
        assert_eq!(
            feed(&mut dec, 0x200, 0.020),
            vec![Some((1u64 << 32) | 0x200)]
        );
        assert_eq!(
            feed(&mut dec, 0x300, 0.0201),
            vec![Some((1u64 << 32) | 0x300)]
        );
        for (raw, host) in [(0x400u32, 0.0201f64), (0x401, 0.020101), (0x500, 0.5)] {
            assert_eq!(
                feed(&mut dec, raw, host),
                vec![Some((1u64 << 32) | raw as u64)],
                "forward step raw={raw:#x} host={host} remains epoch 1"
            );
        }

        // A larger low-origin forward jump delivered with zero host elapsed is
        // ordinary epoch-1 progress too (no pending/deferred or epoch-0 drop).
        let mut large = timestamp_only_decoder();
        assert_eq!(feed(&mut large, 0xFFFF_0000, 0.0), vec![Some(0xFFFF_0000)]);
        assert_eq!(
            feed(&mut large, 0x100, 0.020),
            vec![Some((1u64 << 32) | 0x100)]
        );
        assert_eq!(
            feed(&mut large, 0x0010_0000, 0.020),
            vec![Some((1u64 << 32) | 0x0010_0000)]
        );
        assert_eq!(
            feed(&mut large, 0x0010_0100, 0.020),
            vec![Some((1u64 << 32) | 0x0010_0100)]
        );
    }

    #[test]
    fn r3_m1_binary_pending_high_release_does_not_hide_low_restart() {
        let feed = |dec: &mut BinaryFrameDecoder, raw: u32, host: f64| {
            dec.feed_bytes(&dec.encode_frame(&[raw as f64]).unwrap(), host)
                .into_iter()
                .map(|f| f.device_timestamp_us)
                .collect::<Vec<_>>()
        };
        let mut dec = timestamp_only_decoder();
        assert_eq!(feed(&mut dec, 0xFFFF_0000, 0.0), vec![Some(0xFFFF_0000)]);
        assert_eq!(feed(&mut dec, 0x100, 0.0), vec![Some((1u64 << 32) | 0x100)]);
        assert_eq!(feed(&mut dec, 0x200, 0.0), vec![Some((1u64 << 32) | 0x200)]);
        assert!(feed(&mut dec, 0x2000_0000, 0.0).is_empty());
        // Releasing the pending high frame must not early-return past the
        // current raw-backward low frame's restart-candidate resolution.
        assert_eq!(
            feed(&mut dec, 0x100, 0.0001),
            vec![Some(0x2000_0000), Some(0x100)]
        );
        assert_eq!(feed(&mut dec, 0x120, 0.0002), vec![Some(0x120)]);
        assert_eq!(feed(&mut dec, 0x140, 0.0003), vec![Some(0x140)]);
        assert_eq!(feed(&mut dec, 0x160, 0.0004), vec![Some(0x160)]);
    }

    fn poll_binary_until(
        dec: &mut BinaryFrameDecoder,
        target_frames: u64,
        max_polls: usize,
    ) -> Vec<DecodedBinaryFrame> {
        let mut all = Vec::new();
        let mut t = 0.0;
        for _ in 0..max_polls {
            if dec.stats().frames_ok >= target_frames {
                break;
            }
            t += 0.05;
            all.extend(dec.poll_idle(t));
        }
        all
    }

    #[test]
    fn r3_m2_binary_max_frame_plus_trailing_garbage_recovers_in_tail_window() {
        for mode in ["fixed_length", "magic_header"] {
            let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml(mode)).unwrap();
            let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
            let values: Vec<f64> = (0..256).map(|i| i as f64 + 0.25).collect();
            let valid = dec.encode_frame(&values).unwrap();
            assert_eq!(
                valid.len(),
                if mode == "fixed_length" { 2052 } else { 2053 }
            );
            let noise_byte = if mode == "magic_header" {
                0xAAu8
            } else {
                0x55u8
            };
            let mut wire = vec![noise_byte; 73_000];
            wire.extend_from_slice(&valid);
            wire.push(0x7E); // one byte of trailing garbage
            let first = dec.feed_bytes(&wire, 0.0);
            let mut decoded = first;
            if dec.stats().frames_ok == 0 {
                decoded.extend(poll_binary_until(&mut dec, 1, 160));
            }
            assert_eq!(dec.stats().frames_ok, 1, "mode={mode}");
            let good = decoded
                .iter()
                .find(|f| f.raw_record.crc_ok)
                .unwrap_or_else(|| panic!("mode={mode}: tail frame was not recovered"));
            assert_eq!(good.signals.len(), 256, "mode={mode}");
            assert!((good.signals[255].1 - 255.25).abs() < 1e-12);
            assert!(
                dec.stats().buffer_compactions > 0 && dec.stats().bytes_compacted > 0,
                "mode={mode}: compaction must be explicitly counted"
            );
        }
    }

    #[test]
    fn r3_m2_binary_two_true_frames_recover_from_tail_window() {
        for mode in ["fixed_length", "magic_header"] {
            let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml(mode)).unwrap();
            let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
            let values_a: Vec<f64> = (0..256).map(|i| i as f64 + 0.25).collect();
            let values_b: Vec<f64> = (0..256).map(|i| i as f64 + 100.25).collect();
            let frame_a = dec.encode_frame(&values_a).unwrap();
            let frame_b = dec.encode_frame(&values_b).unwrap();
            let noise_byte = if mode == "magic_header" {
                0xAAu8
            } else {
                0x55u8
            };
            let mut wire = vec![noise_byte; 73_000];
            wire.extend_from_slice(&frame_a);
            wire.extend_from_slice(&frame_b);
            let mut decoded = dec.feed_bytes(&wire, 0.0);
            if dec.stats().frames_ok < 2 {
                decoded.extend(poll_binary_until(&mut dec, 2, 240));
            }
            assert_eq!(dec.stats().frames_ok, 2, "mode={mode}: two tail frames");
            let firsts: Vec<f64> = decoded
                .iter()
                .filter(|f| f.raw_record.crc_ok)
                .map(|f| f.signals[0].1)
                .collect();
            assert_eq!(firsts, vec![0.25, 100.25], "mode={mode}");
        }
    }

    #[test]
    fn r3_m2_binary_middle_frame_dropped_by_compaction_is_counted() {
        for mode in ["fixed_length", "magic_header"] {
            let cfg = ProtocolConfig::from_yaml_str(&worst_case_fields_yaml(mode)).unwrap();
            let mut dec = BinaryFrameDecoder::new(cfg).unwrap();
            let values_mid: Vec<f64> = (0..256).map(|i| i as f64 + 0.5).collect();
            let values_tail: Vec<f64> = (0..256).map(|i| i as f64 + 200.5).collect();
            let middle = dec.encode_frame(&values_mid).unwrap();
            let tail = dec.encode_frame(&values_tail).unwrap();
            let noise_byte = if mode == "magic_header" {
                0xAAu8
            } else {
                0x55u8
            };
            let mut wire = vec![noise_byte; 50_000];
            wire.extend_from_slice(&middle);
            wire.extend_from_slice(&vec![noise_byte; 70_000]);
            wire.extend_from_slice(&tail);
            let mut decoded = dec.feed_bytes(&wire, 0.0);
            if dec.stats().frames_ok == 0 {
                decoded.extend(poll_binary_until(&mut dec, 1, 240));
            }
            assert!(
                dec.stats().bytes_compacted >= middle.len() as u64,
                "mode={mode}: middle frame bytes must be explicitly counted: compacted={} frame={}",
                dec.stats().bytes_compacted,
                middle.len()
            );
            assert_eq!(
                dec.stats().frames_ok,
                1,
                "mode={mode}: only the retained tail window frame is recoverable"
            );
            let good: Vec<&DecodedBinaryFrame> =
                decoded.iter().filter(|f| f.raw_record.crc_ok).collect();
            assert_eq!(good.len(), 1, "mode={mode}");
            assert!((good[0].signals[0].1 - 200.5).abs() < 1e-12, "mode={mode}");
        }
    }

    #[test]
    fn fix8_reset_timing_discards_binary_framing_buffer() {
        // Half of an old frame retained in the resync buffer must not combine
        // with the first new frame into a CRC error after reset_timing().
        let mut dec = timestamp_only_decoder();
        let old = dec.encode_frame(&[123_456.0]).unwrap();
        assert!(dec.feed_bytes(&old[..old.len() - 1], 0.0).is_empty());
        assert!(!dec.buf.is_empty());
        dec.reset_timing();
        assert!(dec.buf.is_empty());
        let fresh = dec.encode_frame(&[0x200_u32 as f64]).unwrap();
        let out = dec.feed_bytes(&fresh, 1.0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].device_timestamp_us, Some(0x200));
        assert_eq!(dec.stats().crc_errors, 0);
        assert_eq!(dec.stats().frames_ok, 1);

        // A complete old frame retained unparsed (for example left at the head
        // of the buffer by CRC work-budget exhaustion) must be discarded by
        // reset_timing and never emitted with the first new frame.
        let mut dec = timestamp_only_decoder();
        let old = dec.encode_frame(&[123_456.0]).unwrap();
        dec.buf.extend_from_slice(&old);
        assert!(!dec.buf.is_empty());
        dec.reset_timing();
        assert!(dec.buf.is_empty());
        let fresh = dec.encode_frame(&[0x200_u32 as f64]).unwrap();
        let out = dec.feed_bytes(&fresh, 1.0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].device_timestamp_us, Some(0x200));
        assert_eq!(dec.stats().crc_errors, 0);
        assert_eq!(dec.stats().frames_ok, 1);
    }
}
