use std::path::Path;

use serde::{Deserialize, Serialize};
use swdscope_core::{Endianness, RawFrameRecord, Result, ScalarSpec, SwdScopeError};

use crate::cobs::{cobs_decode, cobs_encode};
use crate::crc::{checksum8, crc16_ccitt, crc16_modbus, crc32_ieee};

/// Binary transport metadata inside `protocol.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
pub struct CrcConfig {
    #[serde(default)]
    pub algorithm: CrcAlgorithm,
    /// Number of bytes from the end of the payload/frame where CRC starts (defaults to algorithm byte len).
    #[serde(default)]
    pub offset_from_end: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
pub struct ProtocolConfig {
    #[serde(default)]
    pub transport: ProtocolTransportConfig,
    pub framing: FramingConfig,
    pub fields: Vec<ProtocolField>,
}

impl ProtocolConfig {
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        let cfg: Self = serde_yaml::from_str(yaml)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        const MAX_PROTOCOL_YAML_BYTES: u64 = 1024 * 1024;
        let meta = std::fs::metadata(path)?;
        if meta.len() > MAX_PROTOCOL_YAML_BYTES {
            return Err(SwdScopeError::Protocol(format!(
                "protocol.yaml is too large ({} bytes, max {MAX_PROTOCOL_YAML_BYTES})",
                meta.len()
            )));
        }
        let text = std::fs::read_to_string(path)?;
        Self::from_yaml_str(&text)
    }

    pub fn validate(&self) -> Result<()> {
        if self.transport.transport_type.trim().is_empty()
            || self.transport.transport_type.len() > 32
        {
            return Err(SwdScopeError::Protocol(
                "transport.type must be a non-empty string (<= 32 bytes)".into(),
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
}

const MAX_BINARY_STREAM_BUF_BYTES: usize = 64 * 1024;
const MAX_BINARY_FRAME_BYTES: usize = 16 * 1024;

/// Streaming Tier 2 YAML declarative binary frame decoder.
pub struct BinaryFrameDecoder {
    config: ProtocolConfig,
    buf: Vec<u8>,
    stats: ProtocolStats,
    last_dev_ts_u32: Option<u32>,
    dev_ts_wrap_epoch: u64,
    bad_frame_log_budget: u32,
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
            bad_frame_log_budget: 0,
        })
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
            let raw = if field.scale.abs() < f64::EPSILON {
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
        append_crc(&mut body, self.config.crc_algorithm(), endian);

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
        self.buf.extend_from_slice(bytes);
        let mut frames = Vec::new();
        // Parse with a read cursor and compact once; the previous front-drain-per-byte
        // implementation was O(n^2) on noisy serial input.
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
            let excess = self.buf.len() - MAX_BINARY_STREAM_BUF_BYTES;
            self.buf.drain(..excess);
            self.stats.bytes_discarded += excess as u64;
            self.stats.framing_errors += 1;
        }
        frames
    }

    fn drain_magic_header(
        &mut self,
        host_now_s: f64,
        out: &mut Vec<DecodedBinaryFrame>,
        start: &mut usize,
    ) {
        let sync = self.config.framing.sync_bytes.clone();
        let sync_len = sync.len();
        let total_len = sync_len + self.config.payload_with_crc_len();

        loop {
            let Some(pos) = find_subslice(&self.buf[*start..], &sync) else {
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
            let raw_frame = self.buf[*start..*start + total_len].to_vec();
            if verify_crc(&raw_frame[sync_len..], &self.config) {
                *start += total_len;
                let body = raw_frame[sync_len..].to_vec();
                if let Ok(decoded) = self.unpack_body(&body, raw_frame, true, host_now_s) {
                    self.stats.frames_ok += 1;
                    out.push(decoded);
                }
            } else {
                // CRC mismatch: record bad frame for Hex Inspector (rate-limited) and advance 1 byte to resync.
                self.stats.crc_errors += 1;
                if self.bad_frame_log_budget < 20 {
                    self.bad_frame_log_budget += 1;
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
            *start += delim + 1;
            if encoded.is_empty() {
                continue;
            }
            match cobs_decode(&encoded) {
                Ok(body) if body.len() == expected_len => {
                    if verify_crc(&body, &self.config) {
                        if let Ok(decoded) = self.unpack_body(&body, encoded, true, host_now_s) {
                            self.stats.frames_ok += 1;
                            out.push(decoded);
                        }
                    } else {
                        self.stats.crc_errors += 1;
                    }
                }
                _ => {
                    self.stats.framing_errors += 1;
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
            let body = self.buf[*start..*start + total_len].to_vec();
            if verify_crc(&body, &self.config) {
                *start += total_len;
                if let Ok(decoded) = self.unpack_body(&body, body.clone(), true, host_now_s) {
                    self.stats.frames_ok += 1;
                    out.push(decoded);
                }
            } else {
                self.stats.crc_errors += 1;
                *start += 1;
                self.stats.bytes_discarded += 1;
            }
        }
    }

    fn unpack_body(
        &mut self,
        body: &[u8],
        raw_bytes: Vec<u8>,
        crc_ok: bool,
        host_now_s: f64,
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
            if field.role == FieldRole::DeviceTimestamp {
                // Unwrap 32-bit microsecond timers cleanly across the 71.58-minute rollover.
                let raw_u64 = if field.field_type == FieldType::U32 {
                    let cur32 = val.as_f64().max(0.0).round() as u32;
                    if let Some(prev32) = self.last_dev_ts_u32
                        && prev32 >= 0x8000_0000
                        && cur32 < 0x4000_0000
                    {
                        self.dev_ts_wrap_epoch = self.dev_ts_wrap_epoch.wrapping_add(1);
                    }
                    self.last_dev_ts_u32 = Some(cur32);
                    (self.dev_ts_wrap_epoch << 32) | (cur32 as u64)
                } else {
                    val.as_f64().max(0.0).round() as u64
                };
                let scaled_us = (raw_u64 as f64) * field.scale + field.offset;
                device_ts_us = Some(scaled_us.max(0.0).round() as u64);
                device_ts_s = Some(scaled_us * 1e-6);
                summary_parts.push(format!("{}={:.0}us", field.name, scaled_us));
            } else {
                summary_parts.push(format!("{}={:.3}", field.name, scaled));
                signals.push((field.name.clone(), scaled, field.unit.clone()));
            }
        }

        let timestamp_s = device_ts_s.unwrap_or(host_now_s);
        self.bad_frame_log_budget = 0;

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
    let endian = config.framing.endian;

    match algo {
        CrcAlgorithm::None => true,
        CrcAlgorithm::Checksum8 => checksum8(payload) == crc_bytes[0],
        CrcAlgorithm::Crc16Ccitt => {
            let expected = crc16_ccitt(payload);
            let actual = match endian {
                Endianness::Little => u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]),
                Endianness::Big => u16::from_be_bytes([crc_bytes[0], crc_bytes[1]]),
            };
            expected == actual
        }
        CrcAlgorithm::Crc16Modbus => {
            let expected = crc16_modbus(payload);
            let actual = match endian {
                Endianness::Little => u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]),
                Endianness::Big => u16::from_be_bytes([crc_bytes[0], crc_bytes[1]]),
            };
            expected == actual
        }
        CrcAlgorithm::Crc32Ieee => {
            let expected = crc32_ieee(payload);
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
}
