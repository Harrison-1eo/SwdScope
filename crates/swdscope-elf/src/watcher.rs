use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use swdscope_core::{Result, SwdScopeError, SymbolTable};

use crate::parser::parse_elf_bytes;

/// Events emitted by the ELF file hot-reloader background worker.
#[derive(Debug, Clone)]
pub enum ElfReloadEvent {
    Reloaded {
        table: Arc<SymbolTable>,
        elapsed_ms: f64,
    },
    Error(String),
}

/// Watches an `.elf` binary on disk with debounce + ELF header integrity verification,
/// emitting freshly parsed `Arc<SymbolTable>` snapshots whenever the firmware is rebuilt.
pub struct ElfHotReloader {
    stop_flag: Arc<AtomicBool>,
    events_rx: Receiver<ElfReloadEvent>,
    watcher: Option<RecommendedWatcher>,
    worker: Option<JoinHandle<()>>,
}

impl ElfHotReloader {
    /// Starts watching `elf_path` with the given debounce window (default 250ms per design manual).
    pub fn watch(elf_path: PathBuf, debounce: Duration) -> Result<Self> {
        let canonical_target = elf_path.canonicalize().unwrap_or_else(|_| elf_path.clone());
        let parent_dir = canonical_target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let file_name = canonical_target
            .file_name()
            .map(|n| n.to_os_string())
            .ok_or_else(|| SwdScopeError::ElfParse("ELF path has no file name".into()))?;

        let (raw_tx, raw_rx): (Sender<()>, Receiver<()>) = unbounded();
        let (events_tx, events_rx) = unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));

        let watched_name = file_name.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                let relevant_kind = matches!(
                    event.kind,
                    EventKind::Modify(_) | EventKind::Create(_) | EventKind::Any
                );
                if relevant_kind
                    && event
                        .paths
                        .iter()
                        .any(|p| p.file_name() == Some(watched_name.as_os_str()))
                {
                    let _ = raw_tx.send(());
                }
            }
        })
        .map_err(|e| SwdScopeError::ElfParse(format!("failed to start file watcher: {e}")))?;

        watcher
            .watch(&parent_dir, RecursiveMode::NonRecursive)
            .map_err(|e| SwdScopeError::ElfParse(format!("failed to watch directory: {e}")))?;

        let worker_stop = Arc::clone(&stop_flag);
        let target_for_worker = canonical_target.clone();
        let worker = thread::Builder::new()
            .name("swdscope-elf-reloader".into())
            .spawn(move || {
                reloader_loop(target_for_worker, debounce, raw_rx, events_tx, worker_stop);
            })?;

        Ok(Self {
            stop_flag,
            events_rx,
            watcher: Some(watcher),
            worker: Some(worker),
        })
    }

    pub fn receiver(&self) -> &Receiver<ElfReloadEvent> {
        &self.events_rx
    }

    pub fn try_recv(&self) -> Option<ElfReloadEvent> {
        self.events_rx.try_recv().ok()
    }
}

impl Drop for ElfHotReloader {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        // Drop the file watcher FIRST so `raw_tx` disconnects and wakes `raw_rx` immediately!
        self.watcher.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn reloader_loop(
    target_path: PathBuf,
    debounce: Duration,
    raw_rx: Receiver<()>,
    events_tx: Sender<ElfReloadEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    while !stop_flag.load(Ordering::Relaxed) {
        // Wait for first change notification with periodic stop-flag check.
        match raw_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }

        // Debounce burst of write events from linker (`ld` / `lld`).
        let mut deadline = Instant::now() + debounce;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match raw_rx.recv_timeout(remaining) {
                Ok(()) => deadline = Instant::now() + debounce,
                Err(_) => break,
            }
        }
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        // Retry briefly if linker is still finishing writing the ELF file.
        let mut last_err = None;
        let mut reloaded = None;
        for attempt in 0..5 {
            if stop_flag.load(Ordering::Relaxed) {
                return;
            }
            if attempt > 0 {
                thread::sleep(Duration::from_millis(60));
            }
            let start = Instant::now();
            match std::fs::read(&target_path) {
                Ok(bytes) => {
                    // `parse_elf_bytes` calls `validate_elf_bytes` internally (single validation pass).
                    match parse_elf_bytes(&bytes) {
                        Ok(mut table) => {
                            table.elf_path = Some(target_path.clone());
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            reloaded = Some((Arc::new(table), elapsed_ms));
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                        }
                    }
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
        }

        if let Some((table, elapsed_ms)) = reloaded {
            let _ = events_tx.send(ElfReloadEvent::Reloaded { table, elapsed_ms });
        } else if let Some(err) = last_err {
            let _ = events_tx.send(ElfReloadEvent::Error(err));
        }
    }
}
