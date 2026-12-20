use std::io::Read;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TrySendError, bounded};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use swdscope_core::{Result, SwdScopeError};

const SERIAL_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
const SERIAL_QUEUE_CAPACITY: usize = 1024;

/// Summary of an available host serial port (UART / USB-CDC).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerialPortSummary {
    pub port_name: String,
    pub description: String,
}

/// Enumerates UART/USB-CDC serial ports while preserving OS enumeration errors.
///
/// Callers that present a port picker should prefer this over `list_serial_ports`,
/// because an enumeration permission/driver failure is not the same as "no ports".
pub fn try_list_serial_ports() -> Result<Vec<SerialPortSummary>> {
    let ports = serialport::available_ports()
        .map_err(|e| SwdScopeError::Transport(format!("Failed to enumerate serial ports: {e}")))?;
    Ok(ports
        .into_iter()
        .map(|p| {
            let desc = match p.port_type {
                serialport::SerialPortType::UsbPort(info) => format!(
                    "USB {:04x}:{:04x} {}",
                    info.vid,
                    info.pid,
                    info.product.unwrap_or_default()
                ),
                serialport::SerialPortType::PciPort => "PCI".into(),
                serialport::SerialPortType::BluetoothPort => "Bluetooth".into(),
                serialport::SerialPortType::Unknown => "Serial".into(),
            };
            SerialPortSummary {
                port_name: p.port_name,
                description: desc.trim().to_string(),
            }
        })
        .collect())
}

/// Backwards-compatible best-effort listing. Returns an empty list on enumeration
/// failure; UI/MCP code should migrate to `try_list_serial_ports` so the user sees
/// the actual driver/permission error instead of a misleading "no ports" state.
pub fn list_serial_ports() -> Vec<SerialPortSummary> {
    try_list_serial_ports().unwrap_or_default()
}

struct ReaderShared {
    stop: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    dropped_bytes: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<String>>>,
}

fn spawn_reader<R: Read + Send + 'static>(
    port: R,
) -> Result<(Receiver<Vec<u8>>, ReaderShared, JoinHandle<()>)> {
    let (tx, rx) = bounded::<Vec<u8>>(SERIAL_QUEUE_CAPACITY);
    let shared = ReaderShared {
        stop: Arc::new(AtomicBool::new(false)),
        exited: Arc::new(AtomicBool::new(false)),
        dropped_bytes: Arc::new(AtomicU64::new(0)),
        last_error: Arc::new(Mutex::new(None)),
    };
    let worker_shared = ReaderShared {
        stop: Arc::clone(&shared.stop),
        exited: Arc::clone(&shared.exited),
        dropped_bytes: Arc::clone(&shared.dropped_bytes),
        last_error: Arc::clone(&shared.last_error),
    };
    let thread = thread::Builder::new()
        .name("swdscope-serial-io".into())
        .spawn(move || {
            let stop_for_reader = Arc::clone(&worker_shared.stop);
            let dropped_for_reader = Arc::clone(&worker_shared.dropped_bytes);
            let last_error_for_reader = Arc::clone(&worker_shared.last_error);
            let result = std::panic::catch_unwind(AssertUnwindSafe(move || {
                let mut port = port;
                let mut buf = [0u8; 4096];
                while !stop_for_reader.load(Ordering::Acquire) {
                    match port.read(&mut buf) {
                        Ok(0) => {
                            // A blocking serial read returning zero bytes is EOF, not a
                            // transient quiet period. Retrying it forever made a closed
                            // pseudo/CDC endpoint look connected; surface it as fatal.
                            *last_error_for_reader.lock() = Some(
                                "Serial read failed: port reported EOF (device disconnected or \
                                 endpoint closed)"
                                    .into(),
                            );
                            break;
                        }
                        Ok(n) => {
                            // Never block the sole port reader on a full queue (that would let
                            // the hardware FIFO overflow uncounted). Account discarded bytes
                            // and yield briefly so a permanently full consumer cannot peg a core.
                            match tx.try_send(buf[..n].to_vec()) {
                                Ok(()) => {}
                                Err(TrySendError::Full(chunk)) => {
                                    dropped_for_reader
                                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                    thread::sleep(Duration::from_millis(1));
                                }
                                Err(TrySendError::Disconnected(_)) => break,
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {
                            // Normal timeout from the blocking port; return to the stop check.
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            // Non-blocking driver: do not spin at 100% CPU when no bytes exist.
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => {
                            *last_error_for_reader.lock() = Some(format!(
                                "Serial read failed (port closed or disconnected): {e}"
                            ));
                            break;
                        }
                    }
                }
            }));
            // The inner closure owns the port. On both normal return and unwind its
            // captured port is dropped before catch_unwind returns here, so no caller can
            // observe `exited=true` (and reopen the port) while this reader still owns it.
            if let Err(payload) = result {
                *worker_shared.last_error.lock() = Some(format!(
                    "Serial reader thread panicked: {}",
                    panic_message(payload.as_ref())
                ));
            }
            worker_shared.exited.store(true, Ordering::Release);
        })
        .map_err(|e| {
            SwdScopeError::Transport(format!("Failed to start serial reader thread: {e}"))
        })?;
    Ok((rx, shared, thread))
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Background UART reader pushing raw byte chunks over a bounded channel.
pub struct SerialReaderWorker {
    shared: ReaderShared,
    rx: Receiver<Vec<u8>>,
    thread: Option<JoinHandle<()>>,
}

impl SerialReaderWorker {
    pub fn open(port_name: &str, baudrate: u32) -> Result<Self> {
        let port = serialport::new(port_name, baudrate)
            .timeout(Duration::from_millis(25))
            .open()
            .map_err(|e| {
                SwdScopeError::Transport(format!(
                    "Failed to open serial port '{port_name}' @ {baudrate} baud: {e}"
                ))
            })?;

        let (rx, shared, thread) = spawn_reader(port)?;
        Ok(Self {
            shared,
            rx,
            thread: Some(thread),
        })
    }

    pub fn receiver(&self) -> &Receiver<Vec<u8>> {
        &self.rx
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.shared.dropped_bytes.load(Ordering::Relaxed)
    }

    /// Last fatal read error; `None` while running normally or if no error occurred.
    /// Previously the reader silently exited on such errors and the UI showed only stale
    /// or empty data.
    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().clone()
    }

    /// True until the reader thread has dropped its port and published its final error.
    pub fn is_running(&self) -> bool {
        !self.shared.exited.load(Ordering::Acquire)
    }
}

impl Drop for SerialReaderWorker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            // Normal reads have a 25 ms timeout, but a wedged OS/USB driver may not
            // honour it. Never freeze the UI thread indefinitely waiting for join:
            // wait only a bounded grace, otherwise detach and let the thread release
            // the port when its blocking call finally returns.
            let deadline = Instant::now() + SERIAL_SHUTDOWN_GRACE;
            while !self.shared.exited.load(Ordering::Acquire)
                && !h.is_finished()
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(1));
            }
            if self.shared.exited.load(Ordering::Acquire) || h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::time::Instant;

    struct SlowRead(Option<Duration>);

    impl Read for SlowRead {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            if let Some(delay) = self.0.take() {
                thread::sleep(delay);
            }
            Ok(0)
        }
    }

    #[test]
    fn serial_reader_drop_is_bounded_when_driver_read_is_stuck() {
        let (rx, shared, handle) =
            spawn_reader(SlowRead(Some(Duration::from_millis(900)))).unwrap();
        let exited = Arc::clone(&shared.exited);
        let reader = SerialReaderWorker {
            shared,
            rx,
            thread: Some(handle),
        };
        let started = Instant::now();
        drop(reader);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(700),
            "Drop must not wait unboundedly for a stuck serial read: {elapsed:?}"
        );
        // The detached reader must still release its port and exit on its own.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !exited.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            exited.load(Ordering::Acquire),
            "detached reader must eventually exit"
        );
    }

    #[test]
    fn serial_reader_surfaces_fatal_error_and_exits() {
        struct FailingRead;
        impl Read for FailingRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "USB unplugged"))
            }
        }
        let (rx, shared, handle) = spawn_reader(FailingRead).unwrap();
        let reader = SerialReaderWorker {
            shared,
            rx,
            thread: Some(handle),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while reader.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!reader.is_running());
        let err = reader
            .last_error()
            .expect("fatal serial error must be kept");
        assert!(err.contains("USB unplugged"), "{err}");
        drop(reader);
    }

    #[test]
    fn serial_reader_treats_zero_byte_read_as_fatal_eof() {
        struct EofRead;
        impl Read for EofRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }
        let (rx, shared, handle) = spawn_reader(EofRead).unwrap();
        let reader = SerialReaderWorker {
            shared,
            rx,
            thread: Some(handle),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while reader.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!reader.is_running(), "EOF must terminate the reader");
        let err = reader
            .last_error()
            .expect("EOF must be reported, not retried");
        assert!(err.contains("EOF"), "{err}");
    }

    #[test]
    fn serial_reader_catches_panic_and_publishes_error() {
        struct PanickingRead;
        impl Read for PanickingRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                panic!("simulated serial driver abort");
            }
        }
        let (rx, shared, handle) = spawn_reader(PanickingRead).unwrap();
        let reader = SerialReaderWorker {
            shared,
            rx,
            thread: Some(handle),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while reader.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!reader.is_running(), "panic must publish thread exit");
        let err = reader.last_error().expect("panic must be recorded");
        assert!(err.contains("panicked"), "{err}");
        assert!(err.contains("simulated serial driver abort"), "{err}");
    }

    #[test]
    fn serial_reader_drops_port_before_publishing_exited() {
        struct DropTrackedPort {
            dropped: Arc<AtomicBool>,
            reads: usize,
        }
        impl Read for DropTrackedPort {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.reads == 1 {
                    Err(io::Error::new(io::ErrorKind::BrokenPipe, "gone"))
                } else {
                    Ok(0)
                }
            }
        }
        impl Drop for DropTrackedPort {
            fn drop(&mut self) {
                // Make a misordered `exited=true` before port drop observable.
                thread::sleep(Duration::from_millis(60));
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let (rx, shared, handle) = spawn_reader(DropTrackedPort {
            dropped: Arc::clone(&dropped),
            reads: 0,
        })
        .unwrap();
        let reader = SerialReaderWorker {
            shared,
            rx,
            thread: Some(handle),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while reader.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!reader.is_running());
        assert!(
            dropped.load(Ordering::SeqCst),
            "port must be released before is_running() reports exit"
        );
        drop(reader);
    }

    #[test]
    fn serial_reader_yields_on_would_block_and_interrupted_errors() {
        struct WakingRead {
            calls: Arc<AtomicU64>,
        }
        impl Read for WakingRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                let call = self.calls.fetch_add(1, Ordering::Relaxed);
                if call.is_multiple_of(2) {
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                } else {
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                }
            }
        }
        let calls = Arc::new(AtomicU64::new(0));
        let (rx, shared, handle) = spawn_reader(WakingRead {
            calls: Arc::clone(&calls),
        })
        .unwrap();
        let reader = SerialReaderWorker {
            shared,
            rx,
            thread: Some(handle),
        };
        thread::sleep(Duration::from_millis(40));
        let attempts = calls.load(Ordering::Relaxed);
        // With 1–2 ms yields this is roughly 20–30 attempts. Without yielding, a
        // non-blocking/Interrupted driver spins tens of thousands of times in 40 ms.
        assert!(
            attempts < 200,
            "WouldBlock/Interrupted must back off instead of busy-spinning: {attempts} calls"
        );
        drop(reader);
    }
}
