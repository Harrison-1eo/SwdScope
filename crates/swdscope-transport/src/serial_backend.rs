use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, TrySendError, bounded};
use serde::{Deserialize, Serialize};
use swdscope_core::{Result, SwdScopeError};

/// Summary of an available host serial port (UART / USB-CDC).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerialPortSummary {
    pub port_name: String,
    pub description: String,
}

/// Lists available UART/USB-CDC serial ports on the host OS.
pub fn list_serial_ports() -> Vec<SerialPortSummary> {
    serialport::available_ports()
        .unwrap_or_default()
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
        .collect()
}

/// Background UART reader pushing raw byte chunks over a bounded channel.
pub struct SerialReaderWorker {
    stop_flag: Arc<AtomicBool>,
    dropped_bytes: Arc<AtomicU64>,
    rx: Receiver<Vec<u8>>,
    thread: Option<JoinHandle<()>>,
}

impl SerialReaderWorker {
    pub fn open(port_name: &str, baudrate: u32) -> Result<Self> {
        let mut port = serialport::new(port_name, baudrate)
            .timeout(Duration::from_millis(25))
            .open()
            .map_err(|e| {
                SwdScopeError::Transport(format!(
                    "Failed to open serial port '{port_name}' @ {baudrate} baud: {e}"
                ))
            })?;

        let (tx, rx) = bounded::<Vec<u8>>(1024);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let dropped_bytes = Arc::new(AtomicU64::new(0));
        let worker_dropped = Arc::clone(&dropped_bytes);

        let thread = thread::Builder::new()
            .name("swdscope-serial-io".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                while !worker_stop.load(Ordering::Relaxed) {
                    match port.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            // Never block the sole port reader on a full queue (that lets the
                            // OS/USB-UART FIFO overflow uncounted); drop in user space and
                            // account every discarded byte instead, keeping the port drained.
                            if tx.is_full() {
                                worker_dropped.fetch_add(n as u64, Ordering::Relaxed);
                                continue;
                            }
                            match tx.try_send(buf[..n].to_vec()) {
                                Ok(()) => {}
                                Err(TrySendError::Full(chunk)) => {
                                    worker_dropped.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                }
                                Err(TrySendError::Disconnected(_)) => break,
                            }
                        }
                        Ok(_) => {}
                        Err(ref e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            stop_flag,
            dropped_bytes,
            rx,
            thread: Some(thread),
        })
    }

    pub fn receiver(&self) -> &Receiver<Vec<u8>> {
        &self.rx
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes.load(Ordering::Relaxed)
    }
}

impl Drop for SerialReaderWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
