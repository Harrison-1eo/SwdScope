//! Process-wide and OS-wide exclusive leases for physical debug-probe sessions.
//!
//! The in-process worker/probe registries alone cannot stop a separately launched
//! `swdscope --mcp` process from opening the same USB probe as the desktop GUI.  Every
//! lease is therefore backed by an OS-wide advisory lease keyed by a stable hash of the
//! physical identity, and is released by the kernel even if the process crashes (there is
//! no stale-PID logic):
//!
//! * Windows uses a named kernel semaphore in the `Local\` session namespace.  It is not
//!   a filesystem artifact, so it cannot be removed, replaced with a symlink, or bypassed
//!   by pointing `TEMP`/`TMP`/`USERPROFILE` at another directory.  The session namespace
//!   is shared by the desktop app and MCP server launched in the same logon session;
//!   processes in another Windows session do not contend with it.
//! * Unix uses a per-effective-uid directory under `/run/user/<uid>` when that is a
//!   verified private directory, otherwise under `/tmp`, reached via `openat` with
//!   `O_NOFOLLOW | O_DIRECTORY`, validated with `fstat` (owner/uid and 0700 mode), and an
//!   advisory `flock` on a no-follow regular lock file.  Paths are derived from
//!   `geteuid()` only, never from `TEMP`/`TMP`/`HOME`/`USER`/`XDG_RUNTIME_DIR`/
//!   `SWDSCOPE_LEASE_DIR`.
//!
//! Both mechanisms are *advisory*: a same-user process that deliberately bypasses the
//! SwdScope APIs (on Unix, by unlinking/replacing the lock file in the user-owned
//! directory; on Windows, by issuing its own kernel-object operations) is outside the
//! protection boundary, as are processes in different Windows sessions or on different
//! Unix uid namespaces.  Malicious code running with the same uid/session can also
//! attach to or terminate the owning process.  The goal is to prevent accidental dual
//! ownership by independent desktop/MCP processes, not to sandbox hostile same-user code.
//!
//! A real `ProbeRsBackend` and the desktop worker that drives it are two logical holders
//! of the *same* physical session.  They share one OS lock through reference-counted
//! roles, while a second probe or second worker for the same key in this process is
//! rejected.  Each role can hold at most one lease per key.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

#[cfg(unix)]
use std::fs::File;

#[cfg(windows)]
type OsLease = windows_lease::NamedLease;
#[cfg(unix)]
type OsLease = File;
#[cfg(not(any(unix, windows)))]
type OsLease = std::fs::File;

static NEXT_LEASE_ID: AtomicU64 = AtomicU64::new(1);
static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

#[derive(Default)]
struct Registry {
    /// Entries exist only while at least one in-process role holds the key.  Dropping
    /// the entry closes the final OS file handle and releases the advisory lock.
    entries: HashMap<String, LeaseEntry>,
    probe_keys: HashMap<u64, String>,
    worker_keys: HashMap<u64, String>,
    detached_workers: HashSet<u64>,
}

struct LeaseEntry {
    /// Held solely for its OS-kernel lease: on Windows a named semaphore handle, on Unix
    /// the locked regular file.  Unix lock files are intentionally never unlinked by the
    /// application (removing one would let a same-uid process create a new inode).
    _os_lease: OsLease,
    probes: HashSet<u64>,
    workers: HashSet<u64>,
}

/// RAII holder for the probe-backend side of a physical session.
pub(crate) struct ProbeLease {
    id: u64,
}

impl ProbeLease {
    /// Acquires the probe role for `key`, reserving the cross-process OS lock before the
    /// caller opens the probe.  Re-entrant only alongside the worker role of the same
    /// physical session; a second probe holder is rejected.
    pub(crate) fn acquire(key: &str) -> io::Result<Self> {
        let mut registry = registry().lock();
        let entry = ensure_entry_locked(&mut registry, key)?;
        if !entry.probes.is_empty() || !entry.workers.is_empty() {
            return Err(would_block(format!(
                "an I/O session for '{key}' is already active in this SwdScope process; \
                 wait for it to finish instead of opening a second probe session"
            )));
        }
        let id = NEXT_LEASE_ID.fetch_add(1, Ordering::Relaxed);
        entry.probes.insert(id);
        registry.probe_keys.insert(id, key.to_string());
        Ok(Self { id })
    }
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        release_probe_lease(self.id);
    }
}

/// Acquires the worker side of a physical session before its thread starts.
///
/// This may join an existing probe-only lease for the same key (the normal desktop
/// `ProbeRsBackend` + worker pairing).  A second worker for that key, or a key whose OS
/// lock is held by another process, is rejected with `ErrorKind::WouldBlock`.
pub(crate) fn acquire_worker_lease(key: &str) -> io::Result<u64> {
    let mut registry = registry().lock();
    let entry = ensure_entry_locked(&mut registry, key)?;
    if !entry.workers.is_empty() {
        return Err(would_block(format!(
            "an I/O session for '{key}' is still active or blocked in a probe call; \
             wait for it to finish before reconnecting (do not open a second session)"
        )));
    }
    let id = NEXT_LEASE_ID.fetch_add(1, Ordering::Relaxed);
    entry.workers.insert(id);
    registry.worker_keys.insert(id, key.to_string());
    Ok(id)
}

pub(crate) fn release_worker_lease(id: u64) {
    let mut registry = registry().lock();
    registry.detached_workers.remove(&id);
    let Some(key) = registry.worker_keys.remove(&id) else {
        return;
    };
    let remove_entry = if let Some(entry) = registry.entries.get_mut(&key) {
        entry.workers.remove(&id);
        entry.probes.is_empty() && entry.workers.is_empty()
    } else {
        false
    };
    if remove_entry {
        registry.entries.remove(&key);
    }
}

fn release_probe_lease(id: u64) {
    let mut registry = registry().lock();
    let Some(key) = registry.probe_keys.remove(&id) else {
        return;
    };
    let remove_entry = if let Some(entry) = registry.entries.get_mut(&key) {
        entry.probes.remove(&id);
        entry.probes.is_empty() && entry.workers.is_empty()
    } else {
        false
    };
    if remove_entry {
        registry.entries.remove(&key);
    }
}

pub(crate) fn mark_worker_detached(id: u64) {
    let mut registry = registry().lock();
    if registry.worker_keys.contains_key(&id) {
        registry.detached_workers.insert(id);
    }
}

pub(crate) fn any_detached_worker() -> bool {
    !registry().lock().detached_workers.is_empty()
}

/// Moves a worker lease to a new physical identity during reconnect.
///
/// The new OS lock is acquired *before* the old key is released.  If the new key is
/// already held by a probe or another worker in this process, or its OS lock is held by
/// another process, the old lease is left untouched and the caller must stop the worker
/// (fail closed rather than allowing dual ownership).
pub(crate) fn rekey_worker_lease(id: u64, new_key: &str) -> Result<(), String> {
    let mut registry = registry().lock();
    let Some(old_key) = registry.worker_keys.get(&id).cloned() else {
        return Err(format!(
            "worker lease {id} is no longer registered; refusing to migrate to '{new_key}'"
        ));
    };
    if old_key == new_key {
        return Ok(());
    }

    {
        let new_entry = ensure_entry_locked(&mut registry, new_key).map_err(|error| {
            format!(
                "physical endpoint '{new_key}' is already locked by another SwdScope \
                 process or could not be reserved: {error}"
            )
        })?;
        if !new_entry.workers.is_empty() || !new_entry.probes.is_empty() {
            return Err(format!(
                "reconnect moved worker to already-owned endpoint '{new_key}'; \
                 refusing dual ownership"
            ));
        }
        new_entry.workers.insert(id);
    }
    registry.worker_keys.insert(id, new_key.to_string());
    let remove_old = if let Some(old_entry) = registry.entries.get_mut(&old_key) {
        old_entry.workers.remove(&id);
        old_entry.workers.is_empty() && old_entry.probes.is_empty()
    } else {
        false
    };
    if remove_old {
        registry.entries.remove(&old_key);
    }
    Ok(())
}

fn ensure_entry_locked<'a>(
    registry: &'a mut Registry,
    key: &str,
) -> io::Result<&'a mut LeaseEntry> {
    if !registry.entries.contains_key(key) {
        let os_lease = acquire_os_lease(key)?;
        registry.entries.insert(
            key.to_string(),
            LeaseEntry {
                _os_lease: os_lease,
                probes: HashSet::new(),
                workers: HashSet::new(),
            },
        );
    }
    registry
        .entries
        .get_mut(key)
        .ok_or_else(|| io::Error::other("lease registry entry vanished while locked"))
}

fn would_block(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}

fn acquire_os_lease(key: &str) -> io::Result<OsLease> {
    #[cfg(windows)]
    {
        windows_lease::NamedLease::acquire(key)
    }
    #[cfg(unix)]
    {
        unix_lease::acquire(key)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = key;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "OS probe leases are implemented for Windows and Unix only",
        ))
    }
}

/// Windows lease backed by a named kernel semaphore in the `Local\` namespace.
///
/// A semaphore (rather than a mutex) is used deliberately: Win32 mutex ownership is
/// tied to the acquiring thread, while our reference-counted lease role can be released
/// on any thread (for example when a worker handle or backend is dropped during
/// shutdown).  A named semaphore has no thread affinity, can be released with
/// `ReleaseSemaphore` from any thread, and the kernel destroys it when the owning
/// process exits or crashes with no remaining handles.  Unlike a lock file it has no
/// path that a same-user process can unlink or replace.
///
/// Names include a SHA-256 of the physical probe key.  `Local\` is shared by the desktop
/// app and MCP process in one logon session; another Windows session uses a different
/// namespace and is an acknowledged advisory boundary (see module docs).
#[cfg(windows)]
mod windows_lease {
    use std::ffi::c_void;
    use std::io;
    use std::ptr;

    use super::{sha256_hex, would_block};

    type Handle = *mut c_void;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        #[link_name = "CreateSemaphoreW"]
        fn create_semaphore_w(
            attributes: *mut c_void,
            initial_count: i32,
            maximum_count: i32,
            name: *const u16,
        ) -> Handle;
        #[link_name = "WaitForSingleObject"]
        fn wait_for_single_object(handle: Handle, milliseconds: u32) -> u32;
        #[link_name = "ReleaseSemaphore"]
        fn release_semaphore(handle: Handle, release_count: i32, previous_count: *mut i32) -> i32;
        #[link_name = "CloseHandle"]
        fn close_handle(handle: Handle) -> i32;
    }

    pub(super) struct NamedLease {
        handle: Handle,
    }

    // The handle is an opaque kernel object; ownership of the lease is serialized by the
    // process-wide lease registry mutex, and ReleaseSemaphore/CloseHandle may be called
    // from any thread.
    unsafe impl Send for NamedLease {}

    impl NamedLease {
        pub(super) fn acquire(key: &str) -> io::Result<Self> {
            let name = format!(
                "Local\\SwdScopeProbeLease-v1-{}",
                sha256_hex(key.as_bytes())
            );
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is NUL-terminated and valid for the duration of the call;
            // the default security descriptor is requested with a null attributes pointer.
            let handle = unsafe { create_semaphore_w(ptr::null_mut(), 1, 1, wide.as_ptr()) };
            if handle.is_null() {
                let error = io::Error::last_os_error();
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "failed to create/open Windows kernel probe lease '{name}' for \
                         '{key}': {error}"
                    ),
                ));
            }
            // SAFETY: `handle` is a live kernel handle from CreateSemaphoreW.
            let wait = unsafe { wait_for_single_object(handle, 0) };
            match wait {
                WAIT_OBJECT_0 => Ok(Self { handle }),
                WAIT_TIMEOUT => {
                    // SAFETY: closing the handle we opened; the semaphore stays owned by
                    // the other process until it releases it or exits.
                    unsafe {
                        close_handle(handle);
                    }
                    Err(would_block(format!(
                        "another SwdScope process already owns the physical probe session \
                         '{key}' (Windows kernel lease '{name}' is held); close that \
                         session before connecting"
                    )))
                }
                other => {
                    let wait_error = io::Error::last_os_error();
                    // SAFETY: closing the handle we opened after an unexpected wait result.
                    unsafe {
                        close_handle(handle);
                    }
                    Err(io::Error::new(
                        wait_error.kind(),
                        format!(
                            "failed to acquire Windows kernel probe lease '{name}' for \
                             '{key}': WaitForSingleObject returned {other:#x}: {wait_error}"
                        ),
                    ))
                }
            }
        }
    }

    impl Drop for NamedLease {
        fn drop(&mut self) {
            // SAFETY: we own the semaphore count acquired in `acquire`, and the handle is
            // still live until `close_handle` below.
            unsafe {
                let _ = release_semaphore(self.handle, 1, ptr::null_mut());
                let _ = close_handle(self.handle);
            }
        }
    }
}

/// Unix lease using a per-effective-uid directory and a no-follow advisory file lock.
///
/// The path is derived solely from `geteuid()`; no environment variable participates.
/// The directory is opened with `O_NOFOLLOW | O_DIRECTORY`, checked with `fstat` for
/// owner and directory type, forced to 0700 with `fchmod` on that already-open descriptor,
/// and re-checked.  Lock files are opened with `openat(..., O_NOFOLLOW)` and verified to
/// be regular files owned by this uid before `flock` is attempted.
///
/// Same-uid hostile code can still unlink/replace the lock file (or open it directly and
/// simply not cooperate), which is inherent to Unix advisory file locks; the owner-only
/// directory prevents *other* uids from doing so, and the env-independent path prevents
/// accidental bypass through differing `TEMP`/`HOME`/`XDG_RUNTIME_DIR` values.
#[cfg(unix)]
mod unix_lease {
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::PathBuf;

    use super::{sha256_hex, would_block};

    fn cstring(text: &str) -> io::Result<CString> {
        CString::new(text).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "probe lease path unexpectedly contained a NUL byte",
            )
        })
    }

    fn fstat_fd(fd: i32) -> io::Result<libc::stat> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `stat` points to valid writable memory for one libc::stat.
        let result = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstat returned success and initialized the structure.
        Ok(unsafe { stat.assume_init() })
    }

    fn open_dir_nofollow(path: &str) -> io::Result<OwnedFd> {
        let path = cstring(path)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `path` is a valid NUL-terminated string; O_CREAT is not set so no mode
        // argument is required.
        let fd = unsafe { libc::open(path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly opened descriptor owned by this function.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn verify_private_user_dir(stat: &libc::stat, uid: libc::uid_t, what: &str) -> io::Result<()> {
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{what} is not a directory; refusing to use it for probe leases"),
            ));
        }
        if stat.st_uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{what} is owned by uid {}, not the current effective uid {uid}; \
                     refusing to use a directory another user could control",
                    stat.st_uid
                ),
            ));
        }
        if (stat.st_mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{what} has mode {:o} (group/world accessible); expected private 0700",
                    stat.st_mode & 0o777
                ),
            ));
        }
        Ok(())
    }

    /// Opens the fixed, uid-derived base directory (`/run/user/<uid>` when it is a
    /// verified private runtime directory, otherwise `/tmp` with sticky/owner checks).
    fn open_base(uid: libc::uid_t) -> io::Result<(OwnedFd, String, String)> {
        let subdir = format!("swdscope-probe-leases-v1-{uid}");
        let runtime_path = format!("/run/user/{uid}");
        match open_dir_nofollow(&runtime_path) {
            Ok(fd) => {
                let stat = fstat_fd(fd.as_raw_fd()).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("failed to inspect '{runtime_path}': {error}"),
                    )
                })?;
                verify_private_user_dir(&stat, uid, &runtime_path).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "refusing insecure per-user runtime directory for probe leases: {error}"
                        ),
                    )
                })?;
                return Ok((fd, runtime_path, subdir));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "failed to inspect '{runtime_path}' for probe leases without following \
                         symlinks: {error}"
                    ),
                ));
            }
        }

        // On macOS `/tmp` is itself a symlink to `/private/tmp`; open the real directory
        // directly so O_NOFOLLOW does not reject the platform's standard temp root.
        #[cfg(target_os = "macos")]
        let tmp_path = "/private/tmp".to_string();
        #[cfg(not(target_os = "macos"))]
        let tmp_path = "/tmp".to_string();
        let fd = open_dir_nofollow(&tmp_path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to open '/tmp' for probe leases: {error}"),
            )
        })?;
        let stat = fstat_fd(fd.as_raw_fd()).map_err(|error| {
            io::Error::new(error.kind(), format!("failed to inspect '/tmp': {error}"))
        })?;
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "'/tmp' is not a directory; refusing to use it for probe leases",
            ));
        }
        if stat.st_uid != 0 && stat.st_uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "'/tmp' is owned by untrusted uid {} (expected root or {uid}); refusing \
                     to use it for probe leases",
                    stat.st_uid
                ),
            ));
        }
        let world_writable = (stat.st_mode & 0o002) != 0;
        let sticky = (stat.st_mode & 0o1000) != 0;
        if world_writable && !sticky {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "'/tmp' is world-writable without the sticky bit; refusing to use it for \
                 probe leases",
            ));
        }
        Ok((fd, tmp_path, subdir))
    }

    fn open_private_lock_dir(uid: libc::uid_t) -> io::Result<(OwnedFd, PathBuf)> {
        let (base_fd, base_path, subdir) = open_base(uid)?;
        let subdir_c = cstring(&subdir)?;
        let display_path = format!("{base_path}/{subdir}");
        // SAFETY: `base_fd` is an open directory and `subdir_c` is a single valid path
        // component with no slash or NUL.
        let mkdir_result = unsafe { libc::mkdirat(base_fd.as_raw_fd(), subdir_c.as_ptr(), 0o700) };
        if mkdir_result != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EEXIST) {
                return Err(io::Error::new(
                    error.kind(),
                    format!("failed to create probe lease directory '{display_path}': {error}"),
                ));
            }
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `base_fd` is a directory fd and `subdir_c` is a valid NUL-terminated
        // single component. O_NOFOLLOW|O_DIRECTORY makes a pre-created symlink or file
        // fail instead of being followed.
        let dir_fd = unsafe { libc::openat(base_fd.as_raw_fd(), subdir_c.as_ptr(), flags) };
        if dir_fd < 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "failed to securely open probe lease directory '{display_path}' without \
                     following symlinks: {error}"
                ),
            ));
        }
        // SAFETY: `dir_fd` was just returned as a new descriptor.
        let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_fd) };
        let stat = fstat_fd(dir_fd.as_raw_fd()).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to fstat probe lease directory '{display_path}': {error}"),
            )
        })?;
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("probe lease path '{display_path}' is not a directory"),
            ));
        }
        if stat.st_uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "probe lease directory '{display_path}' is owned by uid {}, not the \
                     current effective uid {uid}; refusing to use it",
                    stat.st_uid
                ),
            ));
        }
        // SAFETY: `dir_fd` is our verified open directory descriptor; fchmod acts on the
        // inode actually opened (not a path that could be swapped for a symlink).
        let chmod_result = unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) };
        if chmod_result != 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!("failed to chmod probe lease directory '{display_path}' to 0700: {error}"),
            ));
        }
        let stat = fstat_fd(dir_fd.as_raw_fd()).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to re-check probe lease directory '{display_path}': {error}"),
            )
        })?;
        if stat.st_uid != uid || (stat.st_mode & 0o777) != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "probe lease directory '{display_path}' failed owner/mode verification: \
                     uid={}, mode={:o} (expected uid {uid}, mode 0700)",
                    stat.st_uid,
                    stat.st_mode & 0o777
                ),
            ));
        }
        Ok((dir_fd, PathBuf::from(display_path)))
    }

    pub(super) fn acquire(key: &str) -> io::Result<File> {
        // SAFETY: geteuid has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        let (dir_fd, dir_path) = open_private_lock_dir(uid)?;
        let file_name = format!("{}.lock", sha256_hex(key.as_bytes()));
        let file_c = cstring(&file_name)?;
        let file_path = dir_path.join(&file_name);
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `dir_fd` is our verified private directory fd and `file_c` is a single
        // valid path component. O_NOFOLLOW rejects a pre-created symlink at the lock path.
        let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), file_c.as_ptr(), flags, 0o600) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "failed to securely open probe lease file '{}' without following \
                     symlinks: {error}",
                    file_path.display()
                ),
            ));
        }
        // SAFETY: `fd` was just returned as a new descriptor owned by this function.
        let file = unsafe { File::from_raw_fd(fd) };
        let stat = fstat_fd(file.as_raw_fd()).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to fstat probe lease file '{}': {error}",
                    file_path.display()
                ),
            )
        })?;
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "probe lease file '{}' is not a regular file; refusing to lock it",
                    file_path.display()
                ),
            ));
        }
        if stat.st_uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "probe lease file '{}' is owned by uid {}, not the current effective \
                     uid {uid}; refusing to lock it",
                    file_path.display(),
                    stat.st_uid
                ),
            ));
        }
        // SAFETY: `file` refers to the verified regular file owned by us; fchmod acts on
        // that descriptor rather than following a path.
        let chmod_result = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
        if chmod_result != 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "failed to chmod probe lease file '{}' to 0600: {error}",
                    file_path.display()
                ),
            ));
        }
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(would_block(format!(
                "another SwdScope process already owns the physical probe session '{key}' \
                 (OS lease is held); close that session before connecting"
            ))),
            Err(std::fs::TryLockError::Error(error)) => Err(io::Error::new(
                error.kind(),
                format!(
                    "failed to acquire OS probe lease '{}' for '{key}': {error}",
                    file_path.display()
                ),
            )),
        }
    }

    #[cfg(test)]
    pub(super) fn lock_root_for_tests() -> io::Result<PathBuf> {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        open_private_lock_dir(uid).map(|(_, path)| path)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut schedule = [0u32; 64];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            schedule[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = schedule[index - 15].rotate_right(7)
                ^ schedule[index - 15].rotate_right(18)
                ^ (schedule[index - 15] >> 3);
            let s1 = schedule[index - 2].rotate_right(17)
                ^ schedule[index - 2].rotate_right(19)
                ^ (schedule[index - 2] >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let upper_sigma1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(upper_sigma1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(schedule[index]);
            let upper_sigma0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = upper_sigma0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut digest = [0u8; 32];
    for (chunk, word) in digest.chunks_exact_mut(4).zip(state) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};

    static KEY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn unique_key(label: &str) -> String {
        let sequence = KEY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        format!(
            "lease-test:{label}:{}:{sequence}:{nanos}",
            std::process::id()
        )
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn probe_and_worker_roles_share_one_lock_but_duplicates_are_rejected() {
        let key = unique_key("roles");
        let probe = ProbeLease::acquire(&key).expect("first probe role");
        // The worker that drives this exact backend is allowed to join the same lease.
        let worker = acquire_worker_lease(&key).expect("worker joins its probe lease");
        assert_eq!(
            acquire_worker_lease(&key).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            ProbeLease::acquire(&key).map(|_| ()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Releasing only one role keeps the OS lease alive for the other.
        release_worker_lease(worker);
        assert_eq!(
            ProbeLease::acquire(&key).map(|_| ()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let worker_again = acquire_worker_lease(&key).expect("worker role is free again");
        release_worker_lease(worker_again);
        drop(probe);
        let probe_again = ProbeLease::acquire(&key).expect("last role release frees the key");
        drop(probe_again);
        let worker_only = acquire_worker_lease(&key).expect("key is free after all roles drop");
        release_worker_lease(worker_only);
    }

    #[test]
    fn worker_rekey_reserves_new_key_before_releasing_old_and_fails_closed() {
        let old_key = unique_key("rekey-old");
        let new_key = unique_key("rekey-new");
        let worker = acquire_worker_lease(&old_key).expect("old worker lease");

        // A probe role on the destination makes migration fail, and the old lease must
        // remain owned so no third session can slip into the gap.
        let destination_probe = ProbeLease::acquire(&new_key).expect("destination probe");
        let error = rekey_worker_lease(worker, &new_key).expect_err("occupied destination");
        assert!(error.contains("already-owned"), "{error}");
        assert_eq!(
            acquire_worker_lease(&old_key).unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "failed rekey must not release the old lease"
        );

        drop(destination_probe);
        rekey_worker_lease(worker, &new_key).expect("destination becomes free");
        // Old key is released only after successful migration; new key is now owned.
        let old_replacement = acquire_worker_lease(&old_key).expect("old key released");
        release_worker_lease(old_replacement);
        assert_eq!(
            acquire_worker_lease(&new_key).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            ProbeLease::acquire(&new_key)
                .map(|_| ())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock,
            "a migrated worker must also block a second probe role on its new key"
        );
        release_worker_lease(worker);
        let new_probe = ProbeLease::acquire(&new_key).expect("key released with worker");
        drop(new_probe);

        // Failed migration due to another process must be fail-closed too.
        let held_by_child = unique_key("rekey-cross-process");
        let child_holder = ProbeLease::acquire(&held_by_child).expect("simulate foreign owner");
        let migrating =
            acquire_worker_lease(&old_key).expect("fresh lease before failed migration");
        let error = rekey_worker_lease(migrating, &held_by_child).expect_err("OS busy");
        assert!(
            error.contains("another SwdScope process") || error.contains("already-owned"),
            "{error}"
        );
        assert_eq!(
            acquire_worker_lease(&old_key).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        release_worker_lease(migrating);
        drop(child_holder);
    }

    /// Child-process helper used by the real two-process lease test. Without the
    /// environment marker this is just an ordinary passing test when the suite runs.
    #[test]
    fn lease_child_helper() {
        let Ok(mode) = std::env::var("SWDSCOPE_LEASE_TEST_MODE") else {
            return;
        };
        let key = std::env::var("SWDSCOPE_LEASE_TEST_KEY").expect("helper key");
        match mode.as_str() {
            "contend" => match acquire_worker_lease(&key) {
                Ok(id) => {
                    release_worker_lease(id);
                    panic!("child unexpectedly acquired a key held by the parent process");
                }
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
                    let mut stdout = io::stdout();
                    writeln!(stdout, "LEASE_CHILD_WOULD_BLOCK").unwrap();
                    stdout.flush().unwrap();
                }
            },
            "acquire_and_exit" => {
                let id = acquire_worker_lease(&key).expect("child should acquire released key");
                let mut stdout = io::stdout();
                writeln!(stdout, "LEASE_CHILD_ACQUIRED {id}").unwrap();
                stdout.flush().unwrap();
                // Deliberately bypass destructors: the OS, not a PID file or Rust Drop,
                // must release the lease when the owning process terminates.
                std::process::exit(0);
            }
            other => panic!("unknown child mode {other}"),
        }
    }

    fn run_child_helper_with_env(
        mode: &str,
        key: &str,
        extra_env: &[(String, String)],
    ) -> std::process::Output {
        let exe = std::env::current_exe().expect("test executable");
        let mut command = Command::new(exe);
        command
            .args([
                "--exact",
                "lease::tests::lease_child_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("SWDSCOPE_LEASE_TEST_MODE", mode)
            .env("SWDSCOPE_LEASE_TEST_KEY", key);
        for (name, value) in extra_env {
            command.env(name, value);
        }
        command.output().expect("spawn independent helper process")
    }

    fn run_child_helper(mode: &str, key: &str) -> std::process::Output {
        run_child_helper_with_env(mode, key, &[])
    }

    fn assert_child_would_block(output: &std::process::Output, context: &str) {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("LEASE_CHILD_WOULD_BLOCK"),
            "{context}: independent process should be refused with WouldBlock; status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
    }

    fn assert_child_acquired(output: &std::process::Output, context: &str) {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("LEASE_CHILD_ACQUIRED"),
            "{context}: child should acquire the released key; status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
    }

    #[test]
    fn os_lock_is_held_across_processes_and_released_when_holder_exits() {
        let key = unique_key("cross-process");
        let parent_lease = ProbeLease::acquire(&key).expect("parent holds OS lease");

        let contended = run_child_helper("contend", &key);
        assert_child_would_block(&contended, "same environment");

        drop(parent_lease);
        let acquired = run_child_helper("acquire_and_exit", &key);
        assert_child_acquired(&acquired, "after parent drop");

        // The child exited without running Drop. If its OS lock were stale/PID-based this
        // acquisition would fail or require manual cleanup.
        let reacquired = ProbeLease::acquire(&key).expect("OS lock auto-released on child exit");
        drop(reacquired);
    }

    fn unrelated_env(
        alt_root: &std::path::Path,
        user: &str,
        home: &std::path::Path,
    ) -> Vec<(String, String)> {
        let mut env = Vec::new();
        for name in [
            "TEMP",
            "TMP",
            "TMPDIR",
            "XDG_RUNTIME_DIR",
            "SWDSCOPE_LEASE_DIR",
        ] {
            env.push((name.to_string(), alt_root.display().to_string()));
        }
        env.push(("HOME".to_string(), home.display().to_string()));
        env.push(("USER".to_string(), user.to_string()));
        env.push(("USERNAME".to_string(), user.to_string()));
        env.push(("LOGNAME".to_string(), user.to_string()));
        env
    }

    #[test]
    fn os_lock_is_independent_of_environment_temp_and_delete_attempts() {
        let key = unique_key("env-independent");
        let parent = ProbeLease::acquire(&key).expect("parent holds OS lease");
        let stamp = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        );
        let alt_a = std::env::temp_dir().join(format!("swdscope-lease-env-a-{stamp}"));
        let alt_b = std::env::temp_dir().join(format!("swdscope-lease-env-b-{stamp}"));
        let home = std::env::temp_dir().join(format!("swdscope-lease-home-{stamp}"));

        for (index, (alt, user)) in [(&alt_a, "lease-user-a"), (&alt_b, "lease-user-b")]
            .into_iter()
            .enumerate()
        {
            let env = unrelated_env(alt, user, &home);
            let contended = run_child_helper_with_env("contend", &key, &env);
            assert_child_would_block(
                &contended,
                &format!("child {index} with rewritten TEMP/TMP/HOME/XDG/USER env"),
            );
            // The hardened lease must not consult the rewritten environment for a lock
            // path, so no lease directory/file may appear there (the old Windows layout
            // created `swdscope-probe-leases-v1` under TEMP; the old Unix layout could
            // honor SWDSCOPE_LEASE_DIR / XDG_RUNTIME_DIR / HOME).
            let entries = std::fs::read_dir(alt).map(|dir| dir.count()).unwrap_or(0);
            assert_eq!(
                entries,
                0,
                "lease acquisition must not create artifacts under env-selected directory {}",
                alt.display()
            );
        }

        // Same-user deletion attempt, to the extent the platform exposes a deletable
        // artifact: on Windows the lease is a kernel semaphore, not a file, so deleting
        // every legacy-looking path under the alternate TEMP cannot release or bypass it.
        // On Unix an active same-uid process can unlink the advisory lock file in its own
        // 0700 directory; that inherent same-uid boundary is documented on the module.
        #[cfg(windows)]
        {
            for alt in [&alt_a, &alt_b] {
                let legacy_dir = alt.join("swdscope-probe-leases-v1");
                let legacy_file = legacy_dir.join(format!("{}.lock", sha256_hex(key.as_bytes())));
                let _ = std::fs::remove_file(&legacy_file);
                let _ = std::fs::remove_dir_all(&legacy_dir);
            }
            let contended = run_child_helper_with_env(
                "contend",
                &key,
                &unrelated_env(&alt_a, "another-same-user-process", &home),
            );
            assert_child_would_block(
                &contended,
                "after same-user filesystem delete attempts with rewritten env",
            );
        }

        drop(parent);
        let acquired = run_child_helper_with_env(
            "acquire_and_exit",
            &key,
            &unrelated_env(&alt_b, "lease-user-after-release", &home),
        );
        assert_child_acquired(&acquired, "after release with rewritten environment");
        let reacquired =
            ProbeLease::acquire(&key).expect("OS lease auto-released after child hard exit");
        drop(reacquired);
    }

    #[cfg(unix)]
    #[test]
    fn unix_lease_uses_private_uid_directory_and_rejects_symlinked_lock_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let key = unique_key("unix-symlink");
        let root = unix_lease::lock_root_for_tests().expect("stable per-uid lease directory");
        let root_meta = std::fs::symlink_metadata(&root).expect("lease dir metadata");
        assert!(root_meta.is_dir(), "lease root must be a directory");
        assert!(
            !root_meta.file_type().is_symlink(),
            "lease root must not be a symlink"
        );
        assert_eq!(root_meta.uid(), uid);
        assert_eq!(
            root_meta.mode() & 0o777,
            0o700,
            "lease root must be owner-only 0700"
        );

        let lock_path = root.join(format!("{}.lock", sha256_hex(key.as_bytes())));
        let victim = root.join(format!("victim-{}", std::process::id()));
        std::fs::write(&victim, b"must-not-be-chmod-ed-or-locked").unwrap();
        let victim_mode_before = std::fs::metadata(&victim).unwrap().mode() & 0o777;
        symlink(&victim, &lock_path).expect("place symlink at the lock-file path");

        let error = ProbeLease::acquire(&key).expect_err("symlinked lock file must be refused");
        let message = error.to_string();
        assert!(
            message.contains("without following symlinks") || message.contains("symlink"),
            "unexpected symlink rejection: {message}"
        );
        assert!(
            std::fs::symlink_metadata(&lock_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the application must not unlink/replace a foreign symlink"
        );
        assert_eq!(
            std::fs::metadata(&victim).unwrap().mode() & 0o777,
            victim_mode_before,
            "fchmod must never follow a symlink target"
        );

        std::fs::remove_file(&lock_path).unwrap();
        let lease =
            ProbeLease::acquire(&key).expect("regular lock file can be created after cleanup");
        let meta = std::fs::symlink_metadata(&lock_path).expect("lock file metadata");
        assert!(meta.file_type().is_file());
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.mode() & 0o777, 0o600);
        drop(lease);
        let _ = std::fs::remove_file(&victim);
    }
}
