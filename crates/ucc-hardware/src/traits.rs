// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware abstraction traits and test mock implementations with write journals.
//!
//! Provides `HardwareIo`, `Sysfs`, `ProcessRunner`, `Clock`, and `GpuBackend` traits
//! allowing all higher-level services to run against real Linux kernel interfaces
//! or fully recorded, deterministic in-memory mocks.

use crate::ioctl::IoctlError;
use crate::nvml::NvmlError;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

// ============================================================================
// 1. HardwareIo
// ============================================================================

/// Low-level character device / ioctl interface (e.g. `/dev/tuxedo_io`).
pub trait HardwareIo: Send + Sync {
    /// Read an `i32` value via ioctl.
    fn read_i32(&self, request: u64) -> Result<i32, IoctlError>;

    /// Write an `i32` value via ioctl.
    fn write_i32(&self, request: u64, val: i32) -> Result<(), IoctlError>;

    /// Execute an ioctl without arguments (e.g. `_IO`).
    fn call_none(&self, request: u64) -> Result<(), IoctlError>;

    /// Read a fixed-length C-string via ioctl.
    fn read_str(&self, request: u64, max_len: usize) -> Result<String, IoctlError>;

    /// Checks if the hardware interface device node is open and accessible.
    fn is_available(&self) -> bool;
}

/// A recorded write operation on the hardware character device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardwareIoWrite {
    WriteI32 {
        request: u64,
        val: i32,
        timestamp: Instant,
    },
    CallNone {
        request: u64,
        timestamp: Instant,
    },
}

/// Thread-safe mock implementation of `HardwareIo` with a write journal.
#[derive(Debug)]
pub struct MockHardwareIo {
    pub available: AtomicBool,
    pub i32_reads: Mutex<HashMap<u64, i32>>,
    pub str_reads: Mutex<HashMap<u64, String>>,
    pub error_requests: Mutex<HashSet<u64>>,
    pub journal: Arc<Mutex<Vec<HardwareIoWrite>>>,
}

impl Default for MockHardwareIo {
    fn default() -> Self {
        Self::new()
    }
}

impl MockHardwareIo {
    pub fn new() -> Self {
        Self {
            available: AtomicBool::new(true),
            i32_reads: Mutex::new(HashMap::new()),
            str_reads: Mutex::new(HashMap::new()),
            error_requests: Mutex::new(HashSet::new()),
            journal: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn set_available(&self, avail: bool) {
        self.available.store(avail, Ordering::SeqCst);
    }

    pub fn set_i32_read(&self, request: u64, val: i32) {
        self.i32_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request, val);
    }

    pub fn set_str_read(&self, request: u64, val: impl Into<String>) {
        self.str_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request, val.into());
    }

    pub fn set_error(&self, request: u64) {
        self.error_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request);
    }

    pub fn clear_error(&self, request: u64) {
        self.error_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request);
    }

    /// Returns a copy of all recorded hardware writes.
    pub fn journal(&self) -> Vec<HardwareIoWrite> {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the shared journal handle.
    pub fn journal_ref(&self) -> Arc<Mutex<Vec<HardwareIoWrite>>> {
        Arc::clone(&self.journal)
    }

    /// Clears the write journal.
    pub fn clear_journal(&self) {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl HardwareIo for MockHardwareIo {
    fn read_i32(&self, request: u64) -> Result<i32, IoctlError> {
        if !self.is_available() {
            return Err(IoctlError::DeviceUnavailable);
        }
        if self
            .error_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&request)
        {
            return Err(IoctlError::IoctlFailed {
                request,
                source: std::io::Error::other("MockHardwareIo injected EIO"),
            });
        }
        self.i32_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&request)
            .copied()
            .ok_or_else(|| IoctlError::IoctlFailed {
                request,
                source: std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "MockHardwareIo ENOTTY",
                ),
            })
    }

    fn write_i32(&self, request: u64, val: i32) -> Result<(), IoctlError> {
        if !self.is_available() {
            return Err(IoctlError::DeviceUnavailable);
        }
        if self
            .error_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&request)
        {
            return Err(IoctlError::IoctlFailed {
                request,
                source: std::io::Error::other("MockHardwareIo injected EIO"),
            });
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(HardwareIoWrite::WriteI32 {
                request,
                val,
                timestamp: RealClock::monotonic_now(),
            });
        Ok(())
    }

    fn call_none(&self, request: u64) -> Result<(), IoctlError> {
        if !self.is_available() {
            return Err(IoctlError::DeviceUnavailable);
        }
        if self
            .error_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&request)
        {
            return Err(IoctlError::IoctlFailed {
                request,
                source: std::io::Error::other("MockHardwareIo injected EIO"),
            });
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(HardwareIoWrite::CallNone {
                request,
                timestamp: RealClock::monotonic_now(),
            });
        Ok(())
    }

    fn read_str(&self, request: u64, max_len: usize) -> Result<String, IoctlError> {
        if !self.is_available() {
            return Err(IoctlError::DeviceUnavailable);
        }
        if max_len == 0 {
            return Err(IoctlError::PreconditionFailed(
                "Buffer length must be greater than zero",
            ));
        }
        if self
            .error_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&request)
        {
            return Err(IoctlError::IoctlFailed {
                request,
                source: std::io::Error::other("MockHardwareIo injected EIO"),
            });
        }
        let s = self
            .str_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&request)
            .cloned()
            .ok_or_else(|| IoctlError::IoctlFailed {
                request,
                source: std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "MockHardwareIo ENOTTY",
                ),
            })?;
        if s.len() >= max_len {
            return Err(IoctlError::PreconditionFailed(
                "String from ioctl is missing NUL terminator",
            ));
        }
        Ok(s)
    }

    fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }
}

// ============================================================================
// 2. Sysfs
// ============================================================================

/// Trait for reading and writing sysfs / procfs virtual filesystem nodes.
pub trait Sysfs: Send + Sync {
    /// Read entire content of a file to string.
    fn read(&self, path: &Path) -> Result<String, std::io::Error>;

    /// Read a sysfs file and pass its content slice to `f` without forcing a heap `String`
    /// allocation on short nodes when backed by [`crate::sysfs::SysfsRoot`].
    fn read_with_str(&self, path: &Path, f: &mut dyn FnMut(&str)) -> Result<(), std::io::Error> {
        let s = self.read(path)?;
        f(&s);
        Ok(())
    }

    /// Reads up to `max_bytes` from `path` without failing when the file is larger than
    /// `max_bytes` (or larger than the default full-read cap).
    fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<String, std::io::Error> {
        let mut s = self.read(path)?;
        if s.len() > max_bytes {
            let mut end = max_bytes;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            s.truncate(end);
        }
        Ok(s)
    }

    /// Write string content into a file.
    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error>;

    /// Check if the path exists.
    fn exists(&self, path: &Path) -> bool;

    /// Read directory entries.
    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error>;

    /// Returns `true` only when this implementation accesses the live host `/sys` and `/proc`
    /// filesystems directly (e.g. [`RealSysfs`]), allowing `TuxedoIoBackend::new` to fall back
    /// to `SysfsRoot::production()` without breaking mock/sandboxed `Sysfs` isolation.
    fn is_host_sysfs(&self) -> bool {
        false
    }
}

/// A recorded write operation into a sysfs attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsWrite {
    pub path: PathBuf,
    pub content: String,
    pub timestamp: Instant,
}

/// Production implementation of `Sysfs` accessing real Linux filesystem.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealSysfs;

/// Sandboxed `Sysfs` implementation pinned to a specific [`crate::sysfs::SysfsRoot`].
#[derive(Debug, Clone)]
pub struct ScopedSysfs {
    root: crate::sysfs::SysfsRoot,
}

impl ScopedSysfs {
    pub fn new(root: crate::sysfs::SysfsRoot) -> Self {
        Self { root }
    }

    pub fn with_root(path: impl Into<PathBuf>) -> Self {
        Self {
            root: crate::sysfs::SysfsRoot::custom(path),
        }
    }

    pub fn root(&self) -> &crate::sysfs::SysfsRoot {
        &self.root
    }

    fn normalize<'a>(&self, path: &'a Path) -> &'a Path {
        let root_path = self.root.root_path();
        if !self.root.is_production() {
            if let Ok(rel) = path.strip_prefix(root_path) {
                return rel;
            }
            if let Ok(rel) = path.strip_prefix(self.root.canonical_root()) {
                return rel;
            }
        }
        path
    }
}

impl Sysfs for ScopedSysfs {
    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        self.root
            .read_string(self.normalize(path))
            .map_err(std::io::Error::from)
    }

    fn read_with_str(&self, path: &Path, f: &mut dyn FnMut(&str)) -> Result<(), std::io::Error> {
        self.root
            .read_with(self.normalize(path), |s| f(s))
            .map_err(std::io::Error::from)
    }

    fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<String, std::io::Error> {
        self.root
            .read_prefix(self.normalize(path), max_bytes)
            .map_err(std::io::Error::from)
    }

    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
        self.root
            .write_string(self.normalize(path), content)
            .map_err(std::io::Error::from)
    }

    fn exists(&self, path: &Path) -> bool {
        self.root.exists(self.normalize(path))
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
        self.root
            .read_dir(self.normalize(path))
            .map_err(std::io::Error::from)
    }

    fn is_host_sysfs(&self) -> bool {
        self.root.is_production()
    }
}

fn production_sysfs_root() -> &'static crate::sysfs::SysfsRoot {
    static PRODUCTION_ROOT: OnceLock<crate::sysfs::SysfsRoot> = OnceLock::new();
    PRODUCTION_ROOT.get_or_init(crate::sysfs::SysfsRoot::production)
}

#[cfg(test)]
fn temp_sysfs_root() -> (PathBuf, PathBuf, crate::sysfs::SysfsRoot) {
    static TEMP_ROOT: Mutex<Option<(PathBuf, PathBuf, crate::sysfs::SysfsRoot, bool)>> =
        Mutex::new(None);
    let temp_dir = std::env::temp_dir();
    let mut guard = TEMP_ROOT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_temp, cached_canon, cached_root, canonicalized)) = guard.as_ref() {
        if *canonicalized && *cached_temp == temp_dir {
            return (
                cached_temp.clone(),
                cached_canon.clone(),
                cached_root.clone(),
            );
        }
    }
    let (canon_temp, canonicalized) = match std::fs::canonicalize(&temp_dir) {
        Ok(canon) => (canon, true),
        Err(_) => (temp_dir.clone(), false),
    };
    let root = crate::sysfs::SysfsRoot::custom(&canon_temp);
    *guard = Some((
        temp_dir.clone(),
        canon_temp.clone(),
        root.clone(),
        canonicalized,
    ));
    (temp_dir, canon_temp, root)
}

fn with_sysfs_root<T>(
    path: &Path,
    f: impl FnOnce(&crate::sysfs::SysfsRoot, &Path) -> Result<T, std::io::Error>,
) -> Result<T, std::io::Error> {
    if path.starts_with("/sys") || path.starts_with("/proc") {
        return f(production_sysfs_root(), path);
    }
    #[cfg(test)]
    {
        let (temp_dir, canon_temp, root) = temp_sysfs_root();
        let rel = path
            .strip_prefix(&canon_temp)
            .ok()
            .or_else(|| path.strip_prefix(&temp_dir).ok())
            .filter(|rel| !rel.as_os_str().is_empty());
        if let Some(rel) = rel {
            return f(&root, rel);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "Unsafe sysfs path outside /sys and /proc: {}",
            path.display()
        ),
    ))
}

impl Sysfs for RealSysfs {
    fn is_host_sysfs(&self) -> bool {
        true
    }

    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        with_sysfs_root(path, |root, target| {
            root.read_string(target).map_err(std::io::Error::from)
        })
    }

    fn read_with_str(&self, path: &Path, f: &mut dyn FnMut(&str)) -> Result<(), std::io::Error> {
        with_sysfs_root(path, |root, target| {
            root.read_with(target, |s| f(s))
                .map_err(std::io::Error::from)
        })
    }

    fn read_prefix(&self, path: &Path, max_bytes: usize) -> Result<String, std::io::Error> {
        with_sysfs_root(path, |root, target| {
            root.read_prefix(target, max_bytes)
                .map_err(std::io::Error::from)
        })
    }

    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
        with_sysfs_root(path, |root, target| {
            root.write_string(target, content)
                .map_err(std::io::Error::from)
        })
    }

    fn exists(&self, path: &Path) -> bool {
        with_sysfs_root(path, |root, target| Ok(root.exists(target))).unwrap_or(false)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
        with_sysfs_root(path, |root, target| {
            root.read_dir(target).map_err(std::io::Error::from)
        })
    }
}

/// In-memory mock implementation of `Sysfs` with a write journal.
#[derive(Debug, Default)]
pub struct MockSysfs {
    pub files: Mutex<HashMap<PathBuf, String>>,
    pub fail_reads: Mutex<HashSet<PathBuf>>,
    pub fail_writes: Mutex<HashSet<PathBuf>>,
    pub journal: Arc<Mutex<Vec<SysfsWrite>>>,
}

impl MockSysfs {
    pub fn new() -> Self {
        Self {
            files: Mutex::new(HashMap::new()),
            fail_reads: Mutex::new(HashSet::new()),
            fail_writes: Mutex::new(HashSet::new()),
            journal: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn set_file(&self, path: impl AsRef<Path>, content: impl Into<String>) {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.as_ref().to_path_buf(), content.into());
    }

    pub fn get_file(&self, path: impl AsRef<Path>) -> Option<String> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path.as_ref())
            .cloned()
    }

    pub fn remove_file(&self, path: impl AsRef<Path>) -> Option<String> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path.as_ref())
    }

    pub fn set_read_error(&self, path: impl AsRef<Path>) {
        self.fail_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.as_ref().to_path_buf());
    }

    pub fn set_write_error(&self, path: impl AsRef<Path>) {
        self.fail_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.as_ref().to_path_buf());
    }

    pub fn clear_read_error(&self, path: impl AsRef<Path>) {
        self.fail_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path.as_ref());
    }

    pub fn clear_write_error(&self, path: impl AsRef<Path>) {
        self.fail_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path.as_ref());
    }

    pub fn journal(&self) -> Vec<SysfsWrite> {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn journal_ref(&self) -> Arc<Mutex<Vec<SysfsWrite>>> {
        Arc::clone(&self.journal)
    }

    pub fn clear_journal(&self) {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl Sysfs for MockSysfs {
    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        if self
            .fail_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Simulated read permission denied",
            ));
        }
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("File not found in MockSysfs: {}", path.display()),
                )
            })
    }

    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
        if self
            .fail_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Simulated write permission denied",
            ));
        }
        let p = path.to_path_buf();
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(p.clone(), content.to_string());
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(SysfsWrite {
                path: p,
                content: content.to_string(),
                timestamp: RealClock::monotonic_now(),
            });
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.contains_key(path)
            || files.keys().any(|k| {
                k.strip_prefix(path)
                    .is_ok_and(|rel| rel.components().next().is_some())
            })
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
        if self
            .fail_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("MockSysfs injected read_dir error on {}", path.display()),
            ));
        }
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if files.contains_key(path) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                format!("Path is not a directory: {}", path.display()),
            ));
        }
        let mut results = HashSet::new();
        for key in files.keys() {
            if let Ok(rel) = key.strip_prefix(path) {
                if let Some(first_comp) = rel.components().next() {
                    results.insert(path.join(first_comp.as_os_str()));
                }
            }
        }
        if results.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Directory not found: {}", path.display()),
            ));
        }
        Ok(results.into_iter().collect())
    }
}

// ============================================================================
// 3. ProcessRunner
// ============================================================================

/// Output of an executed external program.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ProcessOutput {
    pub fn success(stdout: impl Into<String>) -> Self {
        Self {
            status_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn failure(status_code: i32, stderr: impl Into<String>) -> Self {
        Self {
            status_code,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

/// An execution record of a process invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExecution {
    pub program: String,
    pub args: Vec<String>,
    pub timestamp: Instant,
}

/// Trait for executing child processes safely without shell string interpolation.
pub trait ProcessRunner: Send + Sync {
    fn run(&self, program: &str, args: &[&str]) -> Result<ProcessOutput, std::io::Error>;
}

/// Default allowlist of trusted absolute executable paths for [`RealProcessRunner`],
/// synchronized with `devices::controller`.
pub const DEFAULT_TRUSTED_PROCESS_ALLOWLIST: &[&str] = &[
    "/usr/bin/nvidia-smi",
    "/usr/sbin/nvidia-smi",
    "/bin/nvidia-smi",
    "/run/current-system/sw/bin/nvidia-smi",
    "/usr/bin/systemctl",
    "/bin/systemctl",
    "/run/current-system/sw/bin/systemctl",
    "/usr/bin/iw",
    "/usr/sbin/iw",
    "/sbin/iw",
    "/run/current-system/sw/bin/iw",
    "/run/current-system/sw/sbin/iw",
];

/// Production implementation of `ProcessRunner` using `std::process::Command`.
///
/// Only absolute paths present in the configured allowlist are permitted; there is
/// no open allow-all default.
#[derive(Debug, Clone, Copy)]
pub struct RealProcessRunner {
    allowlist: &'static [&'static str],
}

impl Default for RealProcessRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl RealProcessRunner {
    /// Creates a `RealProcessRunner` using [`DEFAULT_TRUSTED_PROCESS_ALLOWLIST`].
    pub const fn new() -> Self {
        Self {
            allowlist: DEFAULT_TRUSTED_PROCESS_ALLOWLIST,
        }
    }

    /// Creates a `RealProcessRunner` restricted to an explicit allowlist of trusted absolute paths.
    pub const fn with_allowlist(allowlist: &'static [&'static str]) -> Self {
        Self { allowlist }
    }

    fn validate_program(&self, program: &str) -> Result<(), std::io::Error> {
        if !std::path::Path::new(program).is_absolute() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("program path must be absolute: {program}"),
            ));
        }
        if !self.allowlist.contains(&program) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("program path is not in trusted allowlist: {program}"),
            ));
        }
        Ok(())
    }
}

const REAL_PROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const REAL_PROCESS_MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[cfg(not(unix))]
fn read_bounded_stream<R: std::io::Read>(mut reader: R, cap: usize) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut eintr_retries = 0usize;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                eintr_retries = 0;
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::Interrupted
                    && eintr_retries < DEFAULT_MAX_EINTR_RETRIES =>
            {
                eintr_retries += 1;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn kill_child_process_group(pid: u32) {
    if pid > 0 && pid <= i32::MAX as u32 {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as libc::pid_t),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

fn terminate_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_child_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
struct WinJobGuard {
    handle: *mut core::ffi::c_void,
}

#[cfg(windows)]
impl WinJobGuard {
    fn create_and_assign(child: &mut std::process::Child) -> Result<Option<Self>, std::io::Error> {
        use std::os::windows::io::AsRawHandle;

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }

        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateJobObjectW(
                lp_job_attributes: *const core::ffi::c_void,
                lp_name: *const u16,
            ) -> *mut core::ffi::c_void;
            fn SetInformationJobObject(
                h_job: *mut core::ffi::c_void,
                job_object_information_class: u32,
                lp_job_object_information: *const core::ffi::c_void,
                cb_job_object_information_length: u32,
            ) -> i32;
            fn AssignProcessToJobObject(
                h_job: *mut core::ffi::c_void,
                h_process: *mut core::ffi::c_void,
            ) -> i32;
        }

        // SAFETY: Passing null pointers creates an anonymous Win32 Job Object.
        let handle = unsafe { CreateJobObjectW(core::ptr::null(), core::ptr::null()) };
        if handle.is_null() {
            let err = std::io::Error::last_os_error();
            terminate_child_tree(child);
            return Err(err);
        }
        let guard = Self { handle };
        let mut info: JobObjectExtendedLimitInformation = unsafe { core::mem::zeroed() };
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` has exact Win32 ABI layout and size for JobObjectExtendedLimitInformation.
        let set_ok = unsafe {
            SetInformationJobObject(
                guard.handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast::<core::ffi::c_void>(),
                core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if set_ok == 0 {
            let err = std::io::Error::last_os_error();
            terminate_child_tree(child);
            return Err(err);
        }
        let proc_handle = child.as_raw_handle().cast::<core::ffi::c_void>();
        // SAFETY: `guard.handle` is a valid Job Object and `proc_handle` is the live child handle.
        let assign_ok = unsafe { AssignProcessToJobObject(guard.handle, proc_handle) };
        if assign_ok == 0 {
            let err = std::io::Error::last_os_error();
            // If the child already exited before assignment, allow normal try_wait/drain to proceed.
            if child.try_wait().ok().flatten().is_some() {
                drop(guard);
                return Ok(None);
            }
            terminate_child_tree(child);
            return Err(err);
        }
        Ok(Some(guard))
    }

    fn terminate_and_close(mut self) {
        self.terminate_inner();
    }

    fn terminate_inner(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn TerminateJobObject(h_job: *mut core::ffi::c_void, u_exit_code: u32) -> i32;
            fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
        }
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is a valid owned Job Object handle; nulling prevents double close.
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
                let _ = CloseHandle(self.handle);
            }
            self.handle = core::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobGuard {
    fn drop(&mut self) {
        self.terminate_inner();
    }
}

#[cfg(windows)]
fn resume_windows_process_threads(pid: u32) -> Result<(), std::io::Error> {
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0002;
    const INVALID_HANDLE_VALUE: *mut core::ffi::c_void = (-1isize) as *mut core::ffi::c_void;

    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut core::ffi::c_void;
        fn Thread32First(h_snapshot: *mut core::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        fn Thread32Next(h_snapshot: *mut core::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
        fn OpenThread(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_thread_id: u32,
        ) -> *mut core::ffi::c_void;
        fn ResumeThread(h_thread: *mut core::ffi::c_void) -> u32;
        fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
    }

    // SAFETY: Standard Win32 Toolhelp32 thread snapshot call.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let mut entry = ThreadEntry32 {
        dw_size: core::mem::size_of::<ThreadEntry32>() as u32,
        cnt_usage: 0,
        th32_thread_id: 0,
        th32_owner_process_id: 0,
        tp_base_pri: 0,
        tp_delta_pri: 0,
        dw_flags: 0,
    };
    let mut resumed_any = false;
    let mut first_err: Option<std::io::Error> = None;
    // SAFETY: `snap` is a valid snapshot handle and `entry.dw_size` is initialized.
    if unsafe { Thread32First(snap, &mut entry) } != 0 {
        loop {
            if entry.th32_owner_process_id == pid {
                // SAFETY: Valid thread ID from snapshot.
                let th = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if !th.is_null() {
                    // SAFETY: `th` is a valid thread handle with THREAD_SUSPEND_RESUME.
                    let prev_count = unsafe { ResumeThread(th) };
                    let resume_err = if prev_count == u32::MAX {
                        Some(std::io::Error::last_os_error())
                    } else {
                        None
                    };
                    // SAFETY: Closing our owned thread handle.
                    unsafe { CloseHandle(th) };
                    if prev_count != u32::MAX {
                        resumed_any = true;
                    } else if first_err.is_none() {
                        first_err = resume_err;
                    }
                } else if first_err.is_none() {
                    first_err = Some(std::io::Error::last_os_error());
                }
            }
            entry.dw_size = core::mem::size_of::<ThreadEntry32>() as u32;
            // SAFETY: Continuing iteration over `snap`.
            if unsafe { Thread32Next(snap, &mut entry) } == 0 {
                break;
            }
        }
    } else {
        first_err = Some(std::io::Error::last_os_error());
    }
    // SAFETY: Closing snapshot handle.
    unsafe { CloseHandle(snap) };
    if resumed_any {
        Ok(())
    } else {
        Err(first_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("No suspended thread found for child PID {pid}"),
            )
        }))
    }
}

#[cfg(unix)]
fn cleanup_child_tree_for_status(child: &mut std::process::Child, status_reaped: bool) {
    if status_reaped {
        kill_child_process_group(child.id());
    } else {
        terminate_child_tree(child);
    }
}

#[cfg(unix)]
fn handle_poll_result<F>(
    poll_rc: libc::c_int,
    last_os_error: F,
    eintr_retries: &mut usize,
    max_eintr_retries: usize,
) -> std::io::Result<()>
where
    F: FnOnce() -> std::io::Error,
{
    if poll_rc >= 0 {
        *eintr_retries = 0;
        return Ok(());
    }
    let err = last_os_error();
    if err.kind() == std::io::ErrorKind::Interrupted {
        *eintr_retries += 1;
        if *eintr_retries <= max_eintr_retries {
            return Ok(());
        }
    }
    Err(err)
}

/// Default maximum consecutive `EINTR` retries across native OS I/O seams (`A1-RC-005`).
pub const DEFAULT_MAX_EINTR_RETRIES: usize = 16;

/// Retries a fallible I/O operation on `ErrorKind::Interrupted` up to `max_retries` times
/// (`max_retries + 1` total attempts). Fails closed with `ErrorKind::Interrupted` on exhaustion
/// so an interrupt storm can never hang a worker thread indefinitely (`A1-RC-005`).
pub fn retry_eintr_bounded<T, F>(max_retries: usize, mut op: F) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
{
    for attempt in 0..=max_retries {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted && attempt < max_retries => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "exceeded bounded EINTR retry limit",
    ))
}

/// Reads from `reader` into `buf` up to `max_bytes.saturating_add(1)` bytes so callers can
/// detect payloads exceeding `max_bytes`, retrying each individual `read()` call on
/// `ErrorKind::Interrupted` at most `max_eintr_retries` times via [`retry_eintr_bounded`].
///
/// Returns the total number of bytes appended to `buf`.
pub fn read_to_end_bounded_eintr<R: std::io::Read>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    max_eintr_retries: usize,
) -> std::io::Result<usize> {
    let limit = max_bytes.saturating_add(1);
    let mut total_read = 0usize;
    let mut chunk = [0u8; 4096];
    while total_read < limit {
        let to_read = (limit - total_read).min(chunk.len());
        let n = retry_eintr_bounded(max_eintr_retries, || reader.read(&mut chunk[..to_read]))?;
        if n == 0 {
            break;
        }
        let n = n.min(to_read);
        buf.extend_from_slice(&chunk[..n]);
        total_read += n;
    }
    Ok(total_read)
}

/// Writes the entire `data` slice to `writer`, retrying each individual `write()` call on
/// `ErrorKind::Interrupted` at most `max_eintr_retries` times via [`retry_eintr_bounded`].
///
/// Returns `ErrorKind::WriteZero` if the underlying writer returns `Ok(0)` before all bytes
/// are written.
pub fn write_all_bounded_eintr<W: std::io::Write>(
    writer: &mut W,
    mut data: &[u8],
    max_eintr_retries: usize,
) -> std::io::Result<()> {
    while !data.is_empty() {
        let written = retry_eintr_bounded(max_eintr_retries, || writer.write(data))?;
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        let advance = written.min(data.len());
        data = &data[advance..];
    }
    Ok(())
}

#[cfg(unix)]
fn set_nonblocking_fd(fd: std::os::unix::io::RawFd) -> std::io::Result<()> {
    // SAFETY: `fcntl(F_GETFL)` and `fcntl(F_SETFL)` operate on a valid pipe descriptor owned by
    // `ChildStdout`/`ChildStderr`.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn drain_nonblocking_pipe<R: std::io::Read>(
    pipe: &mut Option<R>,
    out: &mut Vec<u8>,
    cap: usize,
    deadline: Instant,
) -> std::io::Result<()> {
    const MAX_CHUNKS_PER_DRAIN: usize = 64;
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut buf = [0u8; 4096];
    let mut eintr_retries = 0usize;
    let mut chunks = 0usize;
    loop {
        if chunks >= MAX_CHUNKS_PER_DRAIN || RealClock::monotonic_now() >= deadline {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) => {
                *pipe = None;
                break;
            }
            Ok(n) => {
                eintr_retries = 0;
                chunks += 1;
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::Interrupted
                    && eintr_retries < DEFAULT_MAX_EINTR_RETRIES =>
            {
                eintr_retries += 1;
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => {
                *pipe = None;
                return Err(e);
            }
        }
    }
    Ok(())
}

impl ProcessRunner for RealProcessRunner {
    #[cfg(unix)]
    fn run(&self, program: &str, args: &[&str]) -> Result<ProcessOutput, std::io::Error> {
        use std::os::unix::io::AsRawFd;
        use std::os::unix::process::CommandExt;

        self.validate_program(program)?;
        let mut cmd = std::process::Command::new(program);
        cmd.env_clear()
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn()?;

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        for pipe_fd in [
            stdout_pipe.as_ref().map(AsRawFd::as_raw_fd),
            stderr_pipe.as_ref().map(AsRawFd::as_raw_fd),
        ]
        .into_iter()
        .flatten()
        {
            if let Err(e) = set_nonblocking_fd(pipe_fd) {
                drop(stdout_pipe);
                drop(stderr_pipe);
                terminate_child_tree(&mut child);
                return Err(e);
            }
        }

        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        let mut status = None;
        let mut wait_eintr_retries = 0usize;
        let mut poll_eintr_retries = 0usize;
        let deadline = RealClock::monotonic_now() + REAL_PROCESS_TIMEOUT;

        loop {
            if let Err(e) = drain_nonblocking_pipe(
                &mut stdout_pipe,
                &mut stdout_bytes,
                REAL_PROCESS_MAX_OUTPUT_BYTES,
                deadline,
            ) {
                drop(stdout_pipe);
                drop(stderr_pipe);
                cleanup_child_tree_for_status(&mut child, status.is_some());
                return Err(e);
            }
            if let Err(e) = drain_nonblocking_pipe(
                &mut stderr_pipe,
                &mut stderr_bytes,
                REAL_PROCESS_MAX_OUTPUT_BYTES,
                deadline,
            ) {
                drop(stdout_pipe);
                drop(stderr_pipe);
                cleanup_child_tree_for_status(&mut child, status.is_some());
                return Err(e);
            }

            let mut wait_interrupted = false;
            if status.is_none() {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        wait_eintr_retries = 0;
                        status = Some(st);
                    }
                    Ok(None) => {
                        wait_eintr_retries = 0;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        wait_eintr_retries += 1;
                        if wait_eintr_retries > DEFAULT_MAX_EINTR_RETRIES {
                            drop(stdout_pipe);
                            drop(stderr_pipe);
                            terminate_child_tree(&mut child);
                            return Err(e);
                        }
                        wait_interrupted = true;
                    }
                    Err(e) => {
                        drop(stdout_pipe);
                        drop(stderr_pipe);
                        terminate_child_tree(&mut child);
                        return Err(e);
                    }
                }
            }

            if status.is_some() && stdout_pipe.is_none() && stderr_pipe.is_none() {
                break;
            }

            let now = RealClock::monotonic_now();
            if now >= deadline {
                drop(stdout_pipe);
                drop(stderr_pipe);
                cleanup_child_tree_for_status(&mut child, status.is_some());
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "process timed out after {}s: {program}",
                        REAL_PROCESS_TIMEOUT.as_secs()
                    ),
                ));
            }

            if wait_interrupted {
                continue;
            }

            let remaining_ms = (deadline - now).as_millis().min(20) as libc::c_int;
            let mut fds = [
                libc::pollfd {
                    fd: stdout_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stderr_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_rc =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, remaining_ms) };
            if let Err(err) = handle_poll_result(
                poll_rc,
                std::io::Error::last_os_error,
                &mut poll_eintr_retries,
                DEFAULT_MAX_EINTR_RETRIES,
            ) {
                drop(stdout_pipe);
                drop(stderr_pipe);
                cleanup_child_tree_for_status(&mut child, status.is_some());
                return Err(err);
            }
        }

        let status = status.ok_or_else(|| {
            std::io::Error::other(format!("process exited without status: {program}"))
        })?;
        Ok(ProcessOutput {
            status_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8(stdout_bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            stderr: String::from_utf8(stderr_bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
        })
    }

    #[cfg(not(unix))]
    fn run(&self, program: &str, args: &[&str]) -> Result<ProcessOutput, std::io::Error> {
        self.validate_program(program)?;
        let mut cmd = std::process::Command::new(program);
        cmd.env_clear();
        // Preserve minimal Win32 system roots so CRT/DLL/Winsock initialization works
        // without inheriting untrusted PATH or user environment variables.
        for key in ["SystemRoot", "WINDIR", "SYSTEMDRIVE"] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_SUSPENDED: prevent the child from spawning grandchildren before Job Object assignment.
            const CREATE_SUSPENDED: u32 = 0x0000_0004;
            cmd.creation_flags(CREATE_SUSPENDED);
        }
        let mut child = cmd
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;

        #[cfg(windows)]
        let mut win_job = {
            let job = WinJobGuard::create_and_assign(&mut child)?;
            if job.is_some() {
                if let Err(err) = resume_windows_process_threads(child.id()) {
                    if let Some(j) = job {
                        j.terminate_and_close();
                    }
                    terminate_child_tree(&mut child);
                    return Err(err);
                }
            }
            job
        };

        let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
        let mut stdout_handle = child.stdout.take().map(|r| {
            std::thread::spawn(move || {
                let _ = stdout_tx.send(read_bounded_stream(r, REAL_PROCESS_MAX_OUTPUT_BYTES));
            })
        });
        let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
        let mut stderr_handle = child.stderr.take().map(|r| {
            std::thread::spawn(move || {
                let _ = stderr_tx.send(read_bounded_stream(r, REAL_PROCESS_MAX_OUTPUT_BYTES));
            })
        });

        let cleanup_all =
            |child: &mut std::process::Child,
             #[cfg(windows)] win_job: &mut Option<WinJobGuard>,
             stdout_handle: &mut Option<std::thread::JoinHandle<()>>,
             stderr_handle: &mut Option<std::thread::JoinHandle<()>>| {
                #[cfg(windows)]
                let can_join_pipes = if let Some(job) = win_job.take() {
                    job.terminate_and_close();
                    true
                } else {
                    false
                };
                #[cfg(not(windows))]
                let can_join_pipes = true;
                terminate_child_tree(child);
                if can_join_pipes {
                    if let Some(h) = stdout_handle.take() {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle.take() {
                        let _ = h.join();
                    }
                } else {
                    let _ = stdout_handle.take();
                    let _ = stderr_handle.take();
                }
            };

        let deadline = RealClock::monotonic_now() + REAL_PROCESS_TIMEOUT;
        let mut wait_eintr_retries = 0usize;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    wait_eintr_retries = 0;
                    if RealClock::monotonic_now() >= deadline {
                        cleanup_all(
                            &mut child,
                            #[cfg(windows)]
                            &mut win_job,
                            &mut stdout_handle,
                            &mut stderr_handle,
                        );
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "process timed out after {}s: {program}",
                                REAL_PROCESS_TIMEOUT.as_secs()
                            ),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    wait_eintr_retries += 1;
                    if wait_eintr_retries > DEFAULT_MAX_EINTR_RETRIES {
                        cleanup_all(
                            &mut child,
                            #[cfg(windows)]
                            &mut win_job,
                            &mut stdout_handle,
                            &mut stderr_handle,
                        );
                        return Err(e);
                    }
                    if RealClock::monotonic_now() >= deadline {
                        cleanup_all(
                            &mut child,
                            #[cfg(windows)]
                            &mut win_job,
                            &mut stdout_handle,
                            &mut stderr_handle,
                        );
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "process timed out after {}s: {program}",
                                REAL_PROCESS_TIMEOUT.as_secs()
                            ),
                        ));
                    }
                }
                Err(e) => {
                    cleanup_all(
                        &mut child,
                        #[cfg(windows)]
                        &mut win_job,
                        &mut stdout_handle,
                        &mut stderr_handle,
                    );
                    return Err(e);
                }
            }
        };

        let rem = deadline.saturating_duration_since(RealClock::monotonic_now());
        let stdout_bytes = match stdout_rx.recv_timeout(rem) {
            Ok(res) => res,
            Err(_) => {
                cleanup_all(
                    &mut child,
                    #[cfg(windows)]
                    &mut win_job,
                    &mut stdout_handle,
                    &mut stderr_handle,
                );
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "stdout drain timed out after {}s: {program}",
                        REAL_PROCESS_TIMEOUT.as_secs()
                    ),
                ));
            }
        };
        let rem = deadline.saturating_duration_since(RealClock::monotonic_now());
        let stderr_bytes = match stderr_rx.recv_timeout(rem) {
            Ok(res) => res,
            Err(_) => {
                cleanup_all(
                    &mut child,
                    #[cfg(windows)]
                    &mut win_job,
                    &mut stdout_handle,
                    &mut stderr_handle,
                );
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "stderr drain timed out after {}s: {program}",
                        REAL_PROCESS_TIMEOUT.as_secs()
                    ),
                ));
            }
        };

        // Ensure any remaining grandchildren are terminated and reader threads are joined cleanly.
        #[cfg(windows)]
        if let Some(job) = win_job.take() {
            job.terminate_and_close();
        }
        if let Some(h) = stdout_handle.take() {
            let _ = h.join();
        }
        if let Some(h) = stderr_handle.take() {
            let _ = h.join();
        }

        let stdout_bytes = stdout_bytes?;
        let stderr_bytes = stderr_bytes?;

        Ok(ProcessOutput {
            status_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8(stdout_bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            stderr: String::from_utf8(stderr_bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
        })
    }
}

/// Mock process runner with configurable responses and an execution journal.
#[derive(Debug, Default)]
pub struct MockProcessRunner {
    pub responses: Mutex<HashMap<(String, Vec<String>), ProcessOutput>>,
    pub default_response: Mutex<Option<ProcessOutput>>,
    pub journal: Arc<Mutex<Vec<ProcessExecution>>>,
}

impl MockProcessRunner {
    pub fn new() -> Self {
        Self {
            responses: Mutex::new(HashMap::new()),
            default_response: Mutex::new(None),
            journal: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn set_response(&self, program: &str, args: &[&str], output: ProcessOutput) {
        let args_vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((program.to_string(), args_vec), output);
    }

    pub fn set_default_response(&self, output: ProcessOutput) {
        *self
            .default_response
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(output);
    }

    pub fn journal(&self) -> Vec<ProcessExecution> {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn journal_ref(&self) -> Arc<Mutex<Vec<ProcessExecution>>> {
        Arc::clone(&self.journal)
    }

    pub fn clear_journal(&self) {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl ProcessRunner for MockProcessRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<ProcessOutput, std::io::Error> {
        let args_vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ProcessExecution {
                program: program.to_string(),
                args: args_vec.clone(),
                timestamp: RealClock::monotonic_now(),
            });

        if let Some(resp) = self
            .responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(program.to_string(), args_vec))
        {
            return Ok(resp.clone());
        }

        if let Some(ref def) = *self
            .default_response
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Ok(def.clone());
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("No configured mock response for command: {program}"),
        ))
    }
}

// ============================================================================
// 4. Clock
// ============================================================================

/// Trait providing deterministic control over time in production and test environments
/// across three axes: awake monotonic time (`CLOCK_MONOTONIC`), boot-relative time
/// (`CLOCK_BOOTTIME`), and wall-clock `SystemTime`.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn system_time(&self) -> SystemTime;
    fn elapsed_since(&self, instant: Instant) -> Duration {
        self.now().saturating_duration_since(instant)
    }

    /// Monotonic awake time in nanoseconds (`CLOCK_MONOTONIC` on Linux; pauses during suspend).
    fn awake_now(&self) -> u64 {
        RealClock::awake_now_ns()
    }

    /// Boot-relative monotonic time in nanoseconds (`CLOCK_BOOTTIME` on Linux; advances during suspend).
    fn boot_time_ns(&self) -> u64 {
        RealClock::boot_time_ns()
    }

    /// Kernel boot identifier (16-byte UUID from `/proc/sys/kernel/random/boot_id` on Linux).
    fn boot_id(&self) -> [u8; 16] {
        RealClock::boot_id()
    }
}

/// Real monotonic system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealClock;

impl RealClock {
    /// Returns the current monotonic `Instant`.
    ///
    /// This is the single centralized `Instant::now()` call-site in `ucc-hardware` production code.
    pub fn monotonic_now() -> Instant {
        #[allow(clippy::disallowed_methods)] // centralized RealClock adapter
        Instant::now()
    }

    pub fn system_time_now() -> SystemTime {
        #[allow(clippy::disallowed_methods)] // centralized RealClock adapter
        SystemTime::now()
    }

    /// Reads monotonic awake time in nanoseconds (`CLOCK_MONOTONIC` on Linux,
    /// with a monotonic process-epoch fallback on other platforms).
    pub fn awake_now_ns() -> u64 {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `libc::timespec` is a plain C POD struct (supports musl/time64 padding).
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: `ts` is a valid mutable `libc::timespec` pointer for `clock_gettime`.
            let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
            if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
                return (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec as u64);
            }
        }
        static FALLBACK_EPOCH: OnceLock<Instant> = OnceLock::new();
        let epoch = *FALLBACK_EPOCH.get_or_init(Self::monotonic_now);
        Self::monotonic_now()
            .saturating_duration_since(epoch)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }

    /// Reads `CLOCK_BOOTTIME` in nanoseconds on Linux (advances across suspend/S0ix),
    /// with a safe monotonic fallback on non-Linux platforms.
    pub fn boot_time_ns() -> u64 {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `libc::timespec` is a plain C POD struct (supports musl/time64 padding).
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            // SAFETY: `ts` is a valid mutable `libc::timespec` pointer for `clock_gettime`.
            let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
            if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
                return (ts.tv_sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(ts.tv_nsec as u64);
            }
        }
        Self::awake_now_ns()
    }

    /// Reads the 16-byte kernel boot UUID from `/proc/sys/kernel/random/boot_id` on Linux.
    /// Falls back to a cached non-zero per-process incarnation ID on non-Linux platforms
    /// or if the procfs node cannot be read or parsed.
    pub fn boot_id() -> [u8; 16] {
        static BOOT_ID: OnceLock<[u8; 16]> = OnceLock::new();
        *BOOT_ID.get_or_init(|| {
            #[cfg(target_os = "linux")]
            if let Some(id) = production_sysfs_root()
                .read_string(std::path::Path::new("/proc/sys/kernel/random/boot_id"))
                .ok()
                .and_then(|raw| ucc_core::clock::parse_boot_id_uuid(&raw))
                .filter(|&id| id != [0u8; 16])
            {
                return id;
            }
            #[cfg(windows)]
            if let Some(id) = windows_boot_id() {
                return id;
            }
            fallback_incarnation_id()
        })
    }
}

/// Derives a stable 16-byte boot identifier on Windows from the OS kernel boot timestamp
/// so daemon restarts within the same Windows boot share the same `boot_id`.
#[cfg(windows)]
fn windows_boot_id() -> Option<[u8; 16]> {
    const SYSTEM_TIME_OF_DAY_INFORMATION: i32 = 3;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemTimeOfDayInfo {
        boot_time: i64,
        current_time: i64,
        time_zone_bias: i64,
        time_zone_id: u32,
        reserved: u32,
        boot_time_bias: u64,
        sleep_time_bias: u64,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: i32,
            system_information: *mut std::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount64() -> u64;
    }

    let boot_key: u64 = {
        let mut info = SystemTimeOfDayInfo {
            boot_time: 0,
            current_time: 0,
            time_zone_bias: 0,
            time_zone_id: 0,
            reserved: 0,
            boot_time_bias: 0,
            sleep_time_bias: 0,
        };
        let mut ret_len: u32 = 0;
        // SAFETY: `info` is properly sized and aligned for `SystemTimeOfDayInformation`.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_TIME_OF_DAY_INFORMATION,
                (&mut info as *mut SystemTimeOfDayInfo).cast(),
                std::mem::size_of::<SystemTimeOfDayInfo>() as u32,
                &mut ret_len,
            )
        };
        if status >= 0 && info.boot_time > 0 {
            info.boot_time as u64
        } else {
            // Fallback: approximate Unix-epoch boot second from `SystemTime - GetTickCount64`.
            let now_ms = RealClock::system_time_now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()?
                .as_millis() as u64;
            // SAFETY: `GetTickCount64` takes no arguments and always succeeds on Windows Vista+.
            let uptime_ms = unsafe { GetTickCount64() };
            now_ms.saturating_sub(uptime_ms) / 1000
        }
    };

    // Deterministic SplitMix64 expansion into a non-zero 16-byte ID.
    let mix = |mut x: u64| -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    };
    let lo = mix(boot_key);
    let hi = mix(lo ^ boot_key.rotate_left(19));
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&lo.to_le_bytes());
    id[8..].copy_from_slice(&hi.to_le_bytes());
    if id == [0u8; 16] {
        id[0] = 1;
    }
    Some(id)
}

fn fallback_incarnation_id() -> [u8; 16] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let pid = u64::from(std::process::id());
    let now_ns = RealClock::system_time_now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(pid);
    h1.write_u128(now_ns);
    let lo = h1.finish();

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(lo);
    h2.write_u64(pid.rotate_left(17));
    let hi = h2.finish();

    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&lo.to_le_bytes());
    id[8..].copy_from_slice(&hi.to_le_bytes());
    if id == [0u8; 16] {
        id[0] = 1;
    }
    id
}

impl Clock for RealClock {
    fn now(&self) -> Instant {
        Self::monotonic_now()
    }

    fn system_time(&self) -> SystemTime {
        Self::system_time_now()
    }

    fn awake_now(&self) -> u64 {
        Self::awake_now_ns()
    }

    fn boot_time_ns(&self) -> u64 {
        Self::boot_time_ns()
    }

    fn boot_id(&self) -> [u8; 16] {
        Self::boot_id()
    }
}

#[derive(Debug)]
struct MockClockState {
    now: Instant,
    system_time: SystemTime,
    awake_ns: u64,
    boot_time_ns: u64,
    boot_id: [u8; 16],
}

/// Controllable mock clock for deterministic rate limiting and telemetry tests.
#[derive(Debug)]
pub struct MockClock {
    state: Mutex<MockClockState>,
}

impl Default for MockClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MockClock {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MockClockState {
                now: RealClock::monotonic_now(),
                system_time: RealClock::system_time_now(),
                awake_ns: 0,
                boot_time_ns: 0,
                boot_id: [1u8; 16],
            }),
        }
    }

    pub fn advance(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ns = duration.as_nanos().min(u64::MAX as u128) as u64;
        if let Some(next_now) = state.now.checked_add(duration) {
            state.now = next_now;
        }
        if let Some(next_sys) = state.system_time.checked_add(duration) {
            state.system_time = next_sys;
        }
        state.awake_ns = state.awake_ns.saturating_add(ns);
        state.boot_time_ns = state.boot_time_ns.saturating_add(ns);
    }

    pub fn advance_boot_time(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ns = duration.as_nanos().min(u64::MAX as u128) as u64;
        state.boot_time_ns = state.boot_time_ns.saturating_add(ns);
    }

    pub fn set_now(&self, instant: Instant) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).now = instant;
    }

    pub fn set_system_time(&self, time: SystemTime) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .system_time = time;
    }

    pub fn set_awake_now(&self, awake_ns: u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .awake_ns = awake_ns;
    }

    pub fn set_boot_time_ns(&self, boot_time_ns: u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .boot_time_ns = boot_time_ns;
    }

    pub fn set_boot_id(&self, boot_id: [u8; 16]) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).boot_id = boot_id;
    }
}

impl Clock for MockClock {
    fn now(&self) -> Instant {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).now
    }

    fn system_time(&self) -> SystemTime {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .system_time
    }

    fn awake_now(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .awake_ns
    }

    fn boot_time_ns(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .boot_time_ns
    }

    fn boot_id(&self) -> [u8; 16] {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).boot_id
    }
}

// ============================================================================
// 5. GpuBackend
// ============================================================================

/// Consolidated GPU telemetry status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GpuTelemetry {
    pub temperature_c: i32,
    pub fan_speed_percent: Option<i32>,
    pub power_usage_mw: Option<u32>,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub gpu_utilization_percent: Option<u32>,
    pub memory_utilization_percent: Option<u32>,
    pub is_suspended: bool,
}

/// Recorded GPU control mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuWrite {
    SetPowerLimit {
        watts: u32,
        timestamp: Instant,
    },
    SetPowerOffset {
        offset_watts: i32,
        timestamp: Instant,
    },
}

/// Abstract trait for GPU status monitoring and control.
pub trait GpuBackend: Send + Sync {
    fn get_telemetry(&self) -> Result<GpuTelemetry, NvmlError>;
    fn is_suspended(&self) -> bool;
    fn set_power_limit(&self, watts: u32) -> Result<(), NvmlError>;
    fn set_power_offset(&self, offset_watts: i32) -> Result<(), NvmlError>;
}

/// In-memory mock GPU backend with a write journal.
#[derive(Debug, Default)]
pub struct MockGpuBackend {
    pub telemetry: Mutex<GpuTelemetry>,
    pub suspended: AtomicBool,
    pub fail_telemetry: AtomicBool,
    pub fail_power: AtomicBool,
    pub journal: Arc<Mutex<Vec<GpuWrite>>>,
}

impl MockGpuBackend {
    pub fn new() -> Self {
        Self {
            telemetry: Mutex::new(GpuTelemetry::default()),
            suspended: AtomicBool::new(false),
            fail_telemetry: AtomicBool::new(false),
            fail_power: AtomicBool::new(false),
            journal: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn set_telemetry(&self, telemetry: GpuTelemetry) {
        *self.telemetry.lock().unwrap_or_else(|e| e.into_inner()) = telemetry;
    }

    pub fn set_suspended(&self, is_susp: bool) {
        self.suspended.store(is_susp, Ordering::SeqCst);
    }

    pub fn journal(&self) -> Vec<GpuWrite> {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn journal_ref(&self) -> Arc<Mutex<Vec<GpuWrite>>> {
        Arc::clone(&self.journal)
    }

    pub fn clear_journal(&self) {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl GpuBackend for MockGpuBackend {
    fn get_telemetry(&self) -> Result<GpuTelemetry, NvmlError> {
        if self.is_suspended() {
            return Err(NvmlError::GpuSuspended);
        }
        if self.fail_telemetry.load(Ordering::SeqCst) {
            return Err(NvmlError::NvmlCall(1));
        }
        Ok(self
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::SeqCst)
    }

    fn set_power_limit(&self, watts: u32) -> Result<(), NvmlError> {
        if self.is_suspended() {
            return Err(NvmlError::GpuSuspended);
        }
        if self.fail_power.load(Ordering::SeqCst) {
            return Err(NvmlError::NvmlCall(1));
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(GpuWrite::SetPowerLimit {
                watts,
                timestamp: RealClock::monotonic_now(),
            });
        Ok(())
    }

    fn set_power_offset(&self, offset_watts: i32) -> Result<(), NvmlError> {
        if self.is_suspended() {
            return Err(NvmlError::GpuSuspended);
        }
        if self.fail_power.load(Ordering::SeqCst) {
            return Err(NvmlError::NvmlCall(1));
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(GpuWrite::SetPowerOffset {
                offset_watts,
                timestamp: RealClock::monotonic_now(),
            });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_boottime_and_boot_id_valid() {
        let clock = RealClock;
        let bt1 = RealClock::boot_time_ns();
        let awake1 = clock.awake_now();
        std::thread::sleep(Duration::from_millis(2));
        let bt2 = clock.boot_time_ns();
        let awake2 = clock.awake_now();

        assert!(
            bt2 >= bt1,
            "CLOCK_BOOTTIME must be monotonic: {bt1} -> {bt2}"
        );
        assert!(
            awake2 >= awake1,
            "CLOCK_MONOTONIC must be monotonic: {awake1} -> {awake2}"
        );

        #[cfg(target_os = "linux")]
        {
            assert!(bt1 > 0, "CLOCK_BOOTTIME should be non-zero on Linux");
            assert!(bt2 > bt1, "CLOCK_BOOTTIME should advance after sleep");
            let parsed =
                ucc_core::clock::parse_boot_id_uuid("01234567-89ab-cdef-0123-456789abcdef\n")
                    .expect("valid boot_id UUID must parse");
            assert_eq!(
                parsed,
                [
                    0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89,
                    0xab, 0xcd, 0xef
                ]
            );
            assert!(
                ucc_core::clock::parse_boot_id_uuid("01234567").is_none(),
                "truncated boot_id must be rejected"
            );
            assert!(
                ucc_core::clock::parse_boot_id_uuid("not-a-uuid").is_none(),
                "malformed boot_id must be rejected"
            );
        }
    }

    #[test]
    fn mock_clock_advance_duration_max_does_not_panic() {
        let clock = MockClock::new();
        assert_ne!(
            clock.boot_id(),
            [0u8; 16],
            "MockClock::new() must default to a non-zero boot_id"
        );
        clock.advance(Duration::MAX);
        assert_eq!(clock.awake_now(), u64::MAX);
        assert_eq!(clock.boot_time_ns(), u64::MAX);
        assert_ne!(fallback_incarnation_id(), [0u8; 16]);
    }

    #[cfg(unix)]
    #[test]
    fn handle_poll_result_bounds_eintr_and_fails_fast_on_non_eintr() {
        let mut retries = 0usize;

        for _ in 0..DEFAULT_MAX_EINTR_RETRIES {
            handle_poll_result(
                -1,
                || std::io::Error::from(std::io::ErrorKind::Interrupted),
                &mut retries,
                DEFAULT_MAX_EINTR_RETRIES,
            )
            .expect("EINTR within retry budget should retry");
        }
        assert_eq!(retries, DEFAULT_MAX_EINTR_RETRIES);

        // A successful poll resets the consecutive EINTR counter.
        handle_poll_result(
            0,
            || std::io::Error::from(std::io::ErrorKind::InvalidInput),
            &mut retries,
            DEFAULT_MAX_EINTR_RETRIES,
        )
        .expect("non-negative poll rc resets retries");
        assert_eq!(retries, 0);

        for _ in 0..DEFAULT_MAX_EINTR_RETRIES {
            handle_poll_result(
                -1,
                || std::io::Error::from(std::io::ErrorKind::Interrupted),
                &mut retries,
                DEFAULT_MAX_EINTR_RETRIES,
            )
            .expect("EINTR within retry budget should retry");
        }
        let err = handle_poll_result(
            -1,
            || std::io::Error::from(std::io::ErrorKind::Interrupted),
            &mut retries,
            DEFAULT_MAX_EINTR_RETRIES,
        )
        .expect_err("exceeding EINTR budget must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);

        // Non-EINTR errors fail immediately without consuming retry budget.
        retries = 0;
        let err = handle_poll_result(
            -1,
            || std::io::Error::from_raw_os_error(libc::EBADF),
            &mut retries,
            DEFAULT_MAX_EINTR_RETRIES,
        )
        .expect_err("non-EINTR error must fail immediately");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        assert_eq!(retries, 0);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_child_tree_for_status_kills_process_group_even_after_leader_reaped() {
        use std::io::Read;
        use std::os::unix::process::CommandExt;

        // Grandchild inherits piped stderr while redirecting stdout to /dev/null so leader
        // stdout hits EOF as soon as the leader exits, and stderr hits EOF immediately when
        // the grandchild dies (even if PID 1 delays reaping zombies — zero /proc reads).
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 >/dev/null & echo $!"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn process group leader");

        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let mut pid_buf = String::new();
        // Wait for the leader to exit while grandchild stays alive in the same process group.
        let status = child.wait().expect("reap leader");
        assert!(status.success());

        stdout
            .read_to_string(&mut pid_buf)
            .expect("read grandchild pid from leader stdout");
        let grandchild_pid: libc::pid_t = pid_buf
            .trim()
            .parse()
            .expect("shell must print grandchild pid");
        let gc = nix::unistd::Pid::from_raw(grandchild_pid);

        // Verify grandchild is alive before cleanup.
        assert!(
            nix::sys::signal::kill(gc, None).is_ok(),
            "grandchild should still be alive after leader exited"
        );

        cleanup_child_tree_for_status(&mut child, true);

        // Poll stderr pipe in non-blocking mode until kernel closes grandchild's write end (EOF).
        let stderr_fd = std::os::unix::io::AsRawFd::as_raw_fd(&stderr);
        let flags = unsafe { libc::fcntl(stderr_fd, libc::F_GETFL) };
        assert!(flags >= 0, "fcntl(F_GETFL) must succeed");
        assert_eq!(
            unsafe { libc::fcntl(stderr_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0,
            "fcntl(F_SETFL, O_NONBLOCK) must succeed"
        );

        let deadline = RealClock::monotonic_now() + Duration::from_secs(2);
        let mut drain_buf = [0u8; 64];
        let terminated = loop {
            match stderr.read(&mut drain_buf) {
                Ok(0) => break true,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break true,
            }
            if matches!(
                nix::sys::signal::kill(gc, None),
                Err(nix::errno::Errno::ESRCH)
            ) {
                break true;
            }
            if RealClock::monotonic_now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            terminated,
            "cleanup_child_tree_for_status must kill process group even when leader was already reaped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drain_nonblocking_pipe_respects_chunk_limit_and_deadline() {
        struct InfiniteReader {
            reads: usize,
        }
        impl std::io::Read for InfiniteReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                buf.fill(b'x');
                Ok(buf.len())
            }
        }

        let mut pipe = Some(InfiniteReader { reads: 0 });
        let mut out = Vec::new();
        let future_deadline = RealClock::monotonic_now() + Duration::from_secs(30);
        drain_nonblocking_pipe(&mut pipe, &mut out, 8192, future_deadline)
            .expect("chunk cap stop must return Ok");
        assert!(
            pipe.is_some(),
            "pipe must remain open when chunk cap is hit"
        );
        assert_eq!(out.len(), 8192, "output must stay capped at cap");
        assert_eq!(
            pipe.as_ref().unwrap().reads,
            64,
            "drain_nonblocking_pipe must stop after MAX_CHUNKS_PER_DRAIN reads"
        );

        let mut expired_pipe = Some(InfiniteReader { reads: 0 });
        let mut expired_out = Vec::new();
        let expired_deadline = RealClock::monotonic_now();
        drain_nonblocking_pipe(&mut expired_pipe, &mut expired_out, 8192, expired_deadline)
            .expect("deadline stop must return Ok");
        assert!(expired_pipe.is_some());
        assert!(expired_out.is_empty());
        assert_eq!(
            expired_pipe.as_ref().unwrap().reads,
            0,
            "drain_nonblocking_pipe must stop immediately when deadline is reached"
        );
    }

    #[cfg(unix)]
    #[test]
    fn w5_10_drain_nonblocking_pipe_fails_closed_on_read_error_and_eintr_exhaustion() {
        struct ErrorReader {
            kind: std::io::ErrorKind,
            reads: usize,
        }
        impl std::io::Read for ErrorReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                Err(std::io::Error::new(self.kind, "simulated read failure"))
            }
        }

        let deadline = RealClock::monotonic_now() + Duration::from_secs(30);

        // Non-WouldBlock I/O error must clear pipe and propagate Err.
        let mut io_err_pipe = Some(ErrorReader {
            kind: std::io::ErrorKind::BrokenPipe,
            reads: 0,
        });
        let mut out = Vec::new();
        let err = drain_nonblocking_pipe(&mut io_err_pipe, &mut out, 8192, deadline)
            .expect_err("non-WouldBlock read error must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(io_err_pipe.is_none());

        // Exhausting DEFAULT_MAX_EINTR_RETRIES consecutive EINTR errors must clear pipe and return Interrupted.
        let mut eintr_pipe = Some(ErrorReader {
            kind: std::io::ErrorKind::Interrupted,
            reads: 0,
        });
        let err = drain_nonblocking_pipe(&mut eintr_pipe, &mut out, 8192, deadline)
            .expect_err("exhausted EINTR retries must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(eintr_pipe.is_none());

        // WouldBlock must keep pipe open and return Ok(()).
        let mut wb_pipe = Some(ErrorReader {
            kind: std::io::ErrorKind::WouldBlock,
            reads: 0,
        });
        drain_nonblocking_pipe(&mut wb_pipe, &mut out, 8192, deadline)
            .expect("WouldBlock must not fail");
        assert!(wb_pipe.is_some());
    }

    #[cfg(not(unix))]
    #[test]
    fn w5_10_read_bounded_stream_propagates_read_error_and_eintr_exhaustion() {
        struct ErrorReader {
            kind: std::io::ErrorKind,
        }
        impl std::io::Read for ErrorReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.kind, "simulated read failure"))
            }
        }

        let err = read_bounded_stream(
            ErrorReader {
                kind: std::io::ErrorKind::BrokenPipe,
            },
            1024,
        )
        .expect_err("read error must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

        let err = read_bounded_stream(
            ErrorReader {
                kind: std::io::ErrorKind::Interrupted,
            },
            1024,
        )
        .expect_err("EINTR exhaustion must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }

    #[cfg(unix)]
    #[test]
    fn w5_11_scoped_sysfs_detects_canonical_host_root_aliases() {
        let alias = ScopedSysfs::new(crate::sysfs::SysfsRoot::custom("/."));
        assert!(
            alias.is_host_sysfs(),
            "ScopedSysfs rooted at '/.' must be treated as host sysfs"
        );
        let double_slash = ScopedSysfs::new(crate::sysfs::SysfsRoot::custom("//"));
        assert!(
            double_slash.is_host_sysfs(),
            "ScopedSysfs rooted at '//' must be treated as host sysfs"
        );

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root_link = tmp.path().join("host_root_link");
        std::os::unix::fs::symlink("/", &root_link).expect("symlink to /");
        let symlink_root = ScopedSysfs::new(crate::sysfs::SysfsRoot::custom(&root_link));
        assert!(
            symlink_root.is_host_sysfs(),
            "ScopedSysfs over symlink to '/' must be treated as host sysfs"
        );
        assert_eq!(
            symlink_root.normalize(Path::new("/sys")),
            Path::new("/sys"),
            "ScopedSysfs over symlink to '/' must preserve leading '/' on /sys"
        );
        assert_eq!(
            symlink_root.normalize(Path::new("/proc/uptime")),
            Path::new("/proc/uptime"),
            "ScopedSysfs over symlink to '/' must preserve leading '/' on /proc"
        );
        assert!(
            !symlink_root.exists(Path::new("/etc/passwd")),
            "ScopedSysfs over symlink to '/' must reject host paths outside /sys and /proc"
        );

        let fake_sys = tmp.path().join("fake_root");
        std::fs::create_dir_all(fake_sys.join("sys/class")).expect("create fake sys/class");
        let scoped_custom = ScopedSysfs::new(crate::sysfs::SysfsRoot::custom(&fake_sys));
        assert!(!scoped_custom.is_host_sysfs());
        assert!(
            scoped_custom.exists(Path::new("/sys/class")),
            "ScopedSysfs over custom TempDir must resolve /sys/class"
        );
        let entries = scoped_custom
            .read_dir(Path::new("/sys"))
            .expect("custom TempDir read_dir(/sys) must succeed");
        assert!(
            entries.iter().any(|p| p.ends_with("class")),
            "custom TempDir read_dir(/sys) must list class entry"
        );
    }
}
