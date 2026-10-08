use serde::{Deserialize, Serialize};

use crate::types::{ScalarValue, VariableId, WatchVariable};

/// An active watched variable bound to a compact runtime `VariableId`.
#[derive(Debug, Clone)]
pub struct ActiveVar {
    pub id: VariableId,
    pub var: WatchVariable,
}

/// High-priority write command sent from UI / MCP to the I/O worker thread.
#[derive(Debug, Clone)]
pub struct WriteCommand {
    pub var: WatchVariable,
    pub value: ScalarValue,
}

/// Control commands sent from UI / coordinator thread to the I/O worker thread.
#[derive(Debug, Clone)]
pub enum ControlCmd {
    /// Replace the active watched variable set and recompute coalesced read chunks.
    SetWatchedVars(Vec<ActiveVar>),
    /// Update target memory safety regions (e.g. after ELF reload or project config load).
    SetMemoryRegions(Vec<crate::MemoryRegion>),
    /// Immediately schedule a Live Tuning memory write before the next read cycle.
    Write(WriteCommand),
    /// Adjust target polling frequency in Hz (best-effort).
    SetPollRateHz(u32),
    /// Pause polling without disconnecting.
    Pause,
    /// Resume polling.
    Resume,
    /// Demo-mode helper: trigger a motor current step response.
    TriggerStepResponse { target_iq: f32 },
    /// Demo-mode helper: reset simulated physics state.
    ResetSimulation,
    /// Gracefully shut down the I/O worker thread.
    Shutdown,
}

/// One decoded variable sample inside a `SampleBatch`.
#[derive(Debug, Clone, Copy)]
pub struct SamplePoint {
    pub var_id: VariableId,
    /// Engineering value (scaled).
    pub value: f64,
    /// Raw unscaled typed value (useful for enum/bitfield display).
    pub raw: ScalarValue,
}

/// Timestamped batch of samples emitted by the I/O or protocol worker.
#[derive(Debug, Clone)]
pub struct SampleBatch {
    /// Host monotonic timestamp in seconds since session start (or device-derived seconds).
    pub timestamp_s: f64,
    /// Optional target hardware timer timestamp in microseconds.
    pub device_timestamp_us: Option<u64>,
    pub samples: Vec<SamplePoint>,
}

/// Plain text log line from RTT Channel 0, UART, or virtual simulator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalLine {
    pub timestamp_s: f64,
    pub source: String,
    pub text: String,
}

/// Raw frame record for the Hex Frame Inspector panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawFrameRecord {
    pub timestamp_s: f64,
    pub protocol: String,
    pub crc_ok: bool,
    pub bytes: Vec<u8>,
    pub summary: String,
}

/// RTOS / ISR Trace event kind (compatible with Perfetto TrackEvent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceEventKind {
    SliceBegin,
    SliceEnd,
    Instant,
    Counter,
}

/// A lightweight RTOS / ISR / counter trace event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    /// Timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// Track identifier (e.g. RTOS task ID or ISR vector).
    pub track_id: u64,
    /// Human-readable track name.
    pub track_name: String,
    /// Event / slice label.
    pub name: String,
    pub kind: TraceEventKind,
    /// Optional numeric value (used for `Counter` tracks).
    pub value: Option<f64>,
}

/// Live telemetry counters reported by the I/O worker for the bottom status bar.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransportStats {
    pub connected: bool,
    pub paused: bool,
    pub probe_name: String,
    pub target_name: String,
    pub swd_speed_khz: u32,
    pub watched_vars: usize,
    pub coalesced_chunks: usize,
    pub sample_rate_hz: f64,
    pub dropped_packets: u64,
    pub total_samples: u64,
    pub write_count: u64,
    pub last_error: Option<String>,
}
