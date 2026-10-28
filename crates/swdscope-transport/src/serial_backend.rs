use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, bounded};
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

        let (tx, rx) = bounded::<Vec<u8>>(256);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);

        let thread = thread::Builder::new()
            .name("swdscope-serial-io".into())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                while !worker_stop.load(Ordering::Relaxed) {
                    match port.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            let _ = tx.try_send(buf[..n].to_vec());
                        }
                        Ok(_) => {}
                        Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            stop_flag,
            rx,
            thread: Some(thread),
        })
    }

    pub fn receiver(&self) -> &Receiver<Vec<u8>> {
        &self.rx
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
