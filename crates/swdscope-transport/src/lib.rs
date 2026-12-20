pub mod coalescer;
mod lease;
pub mod mock_foc;
pub mod probe_backend;
pub mod serial_backend;
pub mod worker;
mod write_guard;

pub use coalescer::{
    ChunkExtraction, PlannedReadChunk, build_read_plan, extract_samples_from_chunk,
};
pub use mock_foc::MockFocMotorTarget;
pub use probe_backend::{ProbeInfoSummary, ProbeRsBackend, TargetTransport, list_available_probes};
pub use serial_backend::{
    SerialPortSummary, SerialReaderWorker, list_serial_ports, try_list_serial_ports,
};
pub use worker::{
    AuxEvent, TransportWorkerConfig, TransportWorkerDiagnostics, TransportWorkerHandle,
};
