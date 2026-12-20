use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use swdscope_core::{Result, SwdScopeError, SymbolTable};

use crate::parser::parse_elf_file;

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
    /// Shared with the reload worker so a retargeted symlink can add its new
    /// target directory and drop the previous one while this handle stays alive.
    watcher: Arc<Mutex<Option<RecommendedWatcher>>>,
    worker: Option<JoinHandle<()>>,
}

impl ElfHotReloader {
    /// Starts watching `elf_path` with the given debounce window (default 250ms per design manual).
    ///
    /// The handshake emits an initial `Reloaded`/`Error` event for the file as it exists
    /// when the watcher starts, closing the parse-to-subscribe race and ensuring toggling
    /// Auto-Reload back on refreshes the current firmware. Both the link directory and
    /// the resolved target directory are watched so symlink retargeting and in-place
    /// target rewrites are both observed; reparsing always follows the original link path.
    pub fn watch(elf_path: PathBuf, debounce: Duration) -> Result<Self> {
        let link_dir = elf_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let link_name: OsString = elf_path
            .file_name()
            .map(|n| n.to_os_string())
            .ok_or_else(|| SwdScopeError::ElfParse("ELF path has no file name".into()))?;
        let target = resolve_target_identity(&elf_path, &link_dir, &link_name);
        let watched_names = Arc::new(Mutex::new(names_for_identity(&link_name, &target)));

        let (raw_tx, raw_rx): (Sender<()>, Receiver<()>) = unbounded();
        let (events_tx, events_rx) = unbounded();
        let stop_flag = Arc::new(AtomicBool::new(false));

        let watched_names_callback = Arc::clone(&watched_names);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                let relevant_kind = matches!(
                    event.kind,
                    EventKind::Modify(_)
                        | EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Any
                );
                if relevant_kind && {
                    let names = watched_names_callback
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    event.paths.iter().any(|path| {
                        path.file_name().is_some_and(|name| {
                            names.iter().any(|watched| watched.as_os_str() == name)
                        })
                    })
                } {
                    let _ = raw_tx.send(());
                }
            }
        })
        .map_err(|e| SwdScopeError::ElfParse(format!("failed to start file watcher: {e}")))?;

        let mut watched_dirs: Vec<DirWatch> = Vec::new();
        for (dir, required) in [(&link_dir, true), (&target.dir, false)] {
            let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            if watched_dirs.iter().any(|existing| existing.key == key) {
                continue;
            }
            match watcher.watch(dir, RecursiveMode::NonRecursive) {
                Ok(()) => watched_dirs.push(DirWatch {
                    registered: dir.clone(),
                    identity: directory_identity(&key),
                    key,
                }),
                Err(e) if required => {
                    return Err(SwdScopeError::ElfParse(format!(
                        "failed to watch directory '{}': {e}",
                        dir.display()
                    )));
                }
                // The target directory may not exist yet (clean build tree, dangling
                // symlink). The link/parent directory is still watched and the
                // periodic refresh below registers the target as soon as it appears.
                Err(_) => {}
            }
        }
        let watcher = Arc::new(Mutex::new(Some(watcher)));

        let worker_stop = Arc::clone(&stop_flag);
        // Reparse through the original link path, never the initial canonical target.
        let target_for_worker = elf_path;
        let watcher_for_worker = Arc::clone(&watcher);
        let worker = thread::Builder::new()
            .name("swdscope-elf-reloader".into())
            .spawn(move || {
                reloader_loop(
                    target_for_worker,
                    link_dir,
                    link_name,
                    watched_dirs,
                    watched_names,
                    watcher_for_worker,
                    debounce,
                    raw_rx,
                    events_tx,
                    worker_stop,
                );
            })?;

        Ok(Self {
            stop_flag,
            events_rx,
            watcher,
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
        if let Ok(mut guard) = self.watcher.lock() {
            guard.take();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
struct TargetIdentity {
    dir: PathBuf,
    name: Option<OsString>,
}

/// One successfully registered directory watch plus the filesystem identity that was
/// watched at registration time. A delete+recreate of the same path yields a new
/// directory identity and is therefore detectable without relying on path names.
#[derive(Clone)]
struct DirWatch {
    registered: PathBuf,
    key: PathBuf,
    identity: Option<DirectoryIdentity>,
}

type DirectoryIdentity = (u64, u64);

#[cfg(unix)]
fn directory_identity(path: &Path) -> Option<DirectoryIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn directory_identity(path: &Path) -> Option<DirectoryIdentity> {
    use std::os::windows::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    // Stable per-directory creation timestamp survives ordinary writes inside the
    // directory but changes when the directory is removed and recreated.
    Some((metadata.creation_time(), 0))
}

#[cfg(not(any(unix, windows)))]
fn directory_identity(_path: &Path) -> Option<DirectoryIdentity> {
    None
}

fn resolve_target_identity(
    link_path: &std::path::Path,
    link_dir: &std::path::Path,
    link_name: &OsString,
) -> TargetIdentity {
    match std::fs::canonicalize(link_path) {
        Ok(resolved) => TargetIdentity {
            dir: resolved
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| link_dir.to_path_buf()),
            name: resolved.file_name().map(|name| name.to_os_string()),
        },
        Err(_) => {
            // A retargeted link may temporarily dangle while the new firmware
            // file is still being produced. Follow the link text ourselves so
            // the intended target directory can be watched before it exists.
            let intended = std::fs::read_link(link_path).ok().map(|target| {
                if target.is_absolute() {
                    target
                } else {
                    link_dir.join(target)
                }
            });
            match intended {
                Some(target) => TargetIdentity {
                    dir: target
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| link_dir.to_path_buf()),
                    name: target
                        .file_name()
                        .map(|name| name.to_os_string())
                        .or_else(|| Some(link_name.clone())),
                },
                None => TargetIdentity {
                    dir: link_dir.to_path_buf(),
                    name: Some(link_name.clone()),
                },
            }
        }
    }
}

fn names_for_identity(link_name: &OsString, target: &TargetIdentity) -> Vec<OsString> {
    let mut names = vec![link_name.clone()];
    if let Some(target_name) = &target.name
        && target_name != link_name
    {
        names.push(target_name.clone());
    }
    names
}

/// Updates the target directory watch after a symlink retarget. The link directory
/// is permanent; any previous target directory is unwatched and the new one added.
fn refresh_target_watch(
    target_path: &Path,
    link_dir: &Path,
    link_name: &OsString,
    watched_dirs: &mut Vec<DirWatch>,
    watched_names: &Arc<Mutex<Vec<OsString>>>,
    watcher: &Arc<Mutex<Option<RecommendedWatcher>>>,
) -> bool {
    let target = resolve_target_identity(target_path, link_dir, link_name);
    let new_dir = std::fs::canonicalize(&target.dir).unwrap_or_else(|_| target.dir.clone());
    let new_key = new_dir.clone();
    let link_key = std::fs::canonicalize(link_dir).unwrap_or_else(|_| link_dir.to_path_buf());
    let mut guard = watcher.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = guard.as_mut() else {
        return false;
    };
    let mut changed = false;

    // Health-check every registered directory. `notify` watches are bound to the
    // original directory object: deleting a build directory and recreating the same
    // path leaves the old watch dead forever if we only compare path strings.
    let existing = std::mem::take(watched_dirs);
    for entry in existing {
        let Some(expected_identity) = entry.identity else {
            watched_dirs.push(entry);
            continue;
        };
        let current_identity = directory_identity(&entry.key);
        if current_identity == Some(expected_identity) {
            watched_dirs.push(entry);
            continue;
        }
        // The watched directory disappeared or was replaced by a new object.
        let _ = w.unwatch(&entry.registered);
        changed = true;
        if current_identity.is_some() && w.watch(&entry.key, RecursiveMode::NonRecursive).is_ok() {
            watched_dirs.push(DirWatch {
                registered: entry.key.clone(),
                identity: directory_identity(&entry.key),
                key: entry.key,
            });
        }
    }

    let already_watched = watched_dirs.iter().any(|entry| entry.key == new_key);
    if !already_watched
        && directory_identity(&new_key).is_some()
        && w.watch(&new_dir, RecursiveMode::NonRecursive).is_ok()
    {
        watched_dirs.push(DirWatch {
            registered: new_dir.clone(),
            identity: directory_identity(&new_key),
            key: new_key.clone(),
        });
        changed = true;
    }

    let names_changed = {
        let mut names = watched_names.lock().unwrap_or_else(|e| e.into_inner());
        let new_names = names_for_identity(link_name, &target);
        let changed = *names != new_names;
        *names = new_names;
        changed
    };
    // The new target directory may already be watched (for example the link moved
    // back into the link directory). Drop only stale target directories so they cannot
    // generate duplicate reloads; keep a not-yet-created target path out of the list
    // so the one-second retry runs again until registration succeeds.
    let old_dirs = std::mem::take(watched_dirs);
    for entry in old_dirs {
        if entry.key == link_key || entry.key == new_key {
            watched_dirs.push(entry);
        } else {
            let _ = w.unwatch(&entry.registered);
            changed = true;
        }
    }
    changed || names_changed
}

#[allow(clippy::too_many_arguments)]
fn reloader_loop(
    target_path: PathBuf,
    link_dir: PathBuf,
    link_name: OsString,
    mut watched_dirs: Vec<DirWatch>,
    watched_names: Arc<Mutex<Vec<OsString>>>,
    watcher: Arc<Mutex<Option<RecommendedWatcher>>>,
    debounce: Duration,
    raw_rx: Receiver<()>,
    events_tx: Sender<ElfReloadEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    // Initial handshake: emit the current on-disk snapshot immediately after the OS
    // watcher is registered. Events produced while this parse runs stay queued in raw_rx.
    if !stop_flag.load(Ordering::Relaxed) {
        let start = Instant::now();
        match parse_elf_file(&target_path) {
            Ok(table) => {
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                let _ = events_tx.send(ElfReloadEvent::Reloaded {
                    table: Arc::new(table),
                    elapsed_ms,
                });
            }
            Err(e) => {
                let _ = events_tx.send(ElfReloadEvent::Error(e.to_string()));
            }
        }
        refresh_target_watch(
            &target_path,
            &link_dir,
            &link_name,
            &mut watched_dirs,
            &watched_names,
            &watcher,
        );
    }
    let mut last_periodic_refresh = Instant::now();
    while !stop_flag.load(Ordering::Relaxed) {
        // Wait for first change notification with periodic stop-flag check.
        match raw_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                // A retargeted link may point into a build directory that does not
                // exist yet. Watch registration fails until that directory appears;
                // retry periodically and, if the target already exists by the time
                // registration succeeds, synthesize a reload without waiting for
                // another write notification.
                if last_periodic_refresh.elapsed() >= Duration::from_secs(1) {
                    last_periodic_refresh = Instant::now();
                    let newly_watched = refresh_target_watch(
                        &target_path,
                        &link_dir,
                        &link_name,
                        &mut watched_dirs,
                        &watched_names,
                        &watcher,
                    );
                    if !(newly_watched && target_path.exists()) {
                        continue;
                    }
                } else {
                    continue;
                }
            }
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
            match parse_elf_file(&target_path) {
                Ok(table) => {
                    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                    reloaded = Some((Arc::new(table), elapsed_ms));
                    break;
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
        // Even a parse error can follow a symlink retarget (target still being
        // linked). Watch its new directory now so the final write triggers a retry.
        refresh_target_watch(
            &target_path,
            &link_dir,
            &link_name,
            &mut watched_dirs,
            &watched_names,
            &watcher,
        );
        last_periodic_refresh = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_rewatches_a_replaced_directory_object() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("build");
        std::fs::create_dir(&build).unwrap();
        let elf = build.join("firmware.elf");
        std::fs::write(&elf, b"placeholder").unwrap();

        let link_dir = root.path().to_path_buf();
        let link_name = OsString::from("firmware.elf");
        let link_key = std::fs::canonicalize(&link_dir).unwrap();
        let old_build_key = std::fs::canonicalize(&build).unwrap();
        let old_build_identity = directory_identity(&old_build_key);
        let target = resolve_target_identity(&elf, &link_dir, &link_name);
        let mut raw_watcher: RecommendedWatcher =
            notify::recommended_watcher(|_: notify::Result<Event>| {}).unwrap();
        raw_watcher
            .watch(&link_dir, RecursiveMode::NonRecursive)
            .unwrap();
        raw_watcher
            .watch(&build, RecursiveMode::NonRecursive)
            .unwrap();
        let mut watched_dirs = vec![
            DirWatch {
                registered: link_dir.clone(),
                key: link_key.clone(),
                identity: directory_identity(&link_key),
            },
            DirWatch {
                registered: build.clone(),
                key: old_build_key.clone(),
                identity: old_build_identity,
            },
        ];
        let watched_names = Arc::new(Mutex::new(names_for_identity(&link_name, &target)));
        let shared = Arc::new(Mutex::new(Some(raw_watcher)));

        std::fs::remove_dir_all(&build).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        std::fs::create_dir(&build).unwrap();
        std::fs::write(&elf, b"replacement").unwrap();

        let changed = refresh_target_watch(
            &elf,
            &link_dir,
            &link_name,
            &mut watched_dirs,
            &watched_names,
            &shared,
        );
        assert!(changed, "a replaced directory must force re-registration");
        assert_eq!(watched_dirs.len(), 2);
        let refreshed = watched_dirs
            .iter()
            .find(|entry| entry.key == old_build_key)
            .expect("target directory must remain watched");
        assert_ne!(
            refreshed.identity, old_build_identity,
            "watch identity must be refreshed to the recreated directory"
        );
        assert_eq!(refreshed.identity, directory_identity(&old_build_key));
    }
}
