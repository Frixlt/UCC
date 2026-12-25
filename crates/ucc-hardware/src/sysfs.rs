// SPDX-License-Identifier: GPL-3.0-or-later
//! Sysfs and Procfs abstraction layer with type safety, path sandbox isolation,
//! and write journaling for non-destructive testing and hardware resilience.

#[cfg(unix)]
use nix::libc;
use std::borrow::Cow;
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::io::RawFd;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// Error conditions encountered during sysfs/procfs operations.
#[derive(Debug, thiserror::Error)]
pub enum SysfsError {
    #[error("Sysfs node not found: {0}")]
    NotFound(PathBuf),

    #[error("Permission denied accessing sysfs node: {0}")]
    PermissionDenied(PathBuf),

    #[error("Parse error on sysfs node {path}: {reason}")]
    ParseError { path: PathBuf, reason: String },

    #[error("Unsafe path traversal or out-of-sandbox path: {0}")]
    UnsafePath(PathBuf),

    #[error("Sysfs IO error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl SysfsError {
    pub fn from_io(err: io::Error, path: impl Into<PathBuf>) -> Self {
        let p = path.into();
        match err.kind() {
            io::ErrorKind::NotFound => SysfsError::NotFound(p),
            io::ErrorKind::PermissionDenied => SysfsError::PermissionDenied(p),
            _ => SysfsError::Io {
                path: p,
                source: err,
            },
        }
    }
}

impl From<SysfsError> for io::Error {
    fn from(err: SysfsError) -> Self {
        match err {
            SysfsError::NotFound(_) => io::Error::new(io::ErrorKind::NotFound, err),
            SysfsError::PermissionDenied(_) | SysfsError::UnsafePath(_) => {
                io::Error::new(io::ErrorKind::PermissionDenied, err)
            }
            SysfsError::ParseError { .. } => io::Error::new(io::ErrorKind::InvalidData, err),
            SysfsError::Io { source, .. } => source,
        }
    }
}

/// A recorded entry in the sysfs write journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsJournalEntry {
    pub timestamp: SystemTime,
    pub path: PathBuf,
    pub payload: String,
    pub success: bool,
}

/// Default maximum number of entries retained in [`SysfsWriteJournal`].
pub const DEFAULT_MAX_JOURNAL_ENTRIES: usize = 1024;

/// Thread-safe bounded journal tracking recent sysfs write operations for audit and verification.
#[derive(Debug, Clone)]
pub struct SysfsWriteJournal {
    entries: Arc<Mutex<VecDeque<SysfsJournalEntry>>>,
    max_entries: usize,
}

impl Default for SysfsWriteJournal {
    fn default() -> Self {
        Self::new()
    }
}

impl SysfsWriteJournal {
    pub fn new() -> Self {
        Self::with_max_entries(DEFAULT_MAX_JOURNAL_ENTRIES)
    }

    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::with_capacity(max_entries.min(64)))),
            max_entries,
        }
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn record(&self, path: impl Into<PathBuf>, payload: impl Into<String>, success: bool) {
        if self.max_entries == 0 {
            return;
        }
        let mut list = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        while list.len() >= self.max_entries {
            list.pop_front();
        }
        list.push_back(SysfsJournalEntry {
            timestamp: crate::traits::RealClock::system_time_now(),
            path: path.into(),
            payload: payload.into(),
            success,
        });
    }

    pub fn entries(&self) -> Vec<SysfsJournalEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn count(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Isolated root directory for sysfs/procfs access.
///
/// In production, defaults to `/`. In test environments, points to a temporary
/// sandbox directory created with `tempfile`, ensuring zero uncontrolled writes
/// to the live host system.
#[derive(Debug, Clone)]
pub struct SysfsRoot {
    root_path: PathBuf,
    canonical_root: PathBuf,
    is_production: bool,
    journal: SysfsWriteJournal,
}

impl SysfsRoot {
    /// Creates a SysfsRoot rooted at `/` (production mode).
    pub fn production() -> Self {
        let root = PathBuf::from("/");
        let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        Self {
            root_path: root,
            canonical_root,
            is_production: true,
            journal: SysfsWriteJournal::new(),
        }
    }

    /// Creates a SysfsRoot rooted at a custom directory (test mode).
    pub fn custom(path: impl Into<PathBuf>) -> Self {
        let root_path = path.into();
        let canonical_root = fs::canonicalize(&root_path).unwrap_or_else(|_| root_path.clone());
        let is_production = root_path == Path::new("/") || canonical_root == Path::new("/");
        Self {
            root_path,
            canonical_root,
            is_production,
            journal: SysfsWriteJournal::new(),
        }
    }

    /// Returns `true` when this sysfs root targets the host root filesystem (`/`).
    pub fn is_production(&self) -> bool {
        self.is_production
    }

    /// Returns the underlying base path of this sysfs root.
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    pub(crate) fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Returns the write journal associated with this sysfs root.
    pub fn journal(&self) -> &SysfsWriteJournal {
        &self.journal
    }

    #[cfg(target_os = "linux")]
    fn format_proc_fd_path(fd: RawFd, buf: &mut [u8; 32]) -> &Path {
        let mut cursor = io::Cursor::new(&mut buf[..]);
        let _ = write!(cursor, "/proc/self/fd/{fd}");
        let len = cursor.position() as usize;
        let s = std::str::from_utf8(&buf[..len]).unwrap_or("");
        Path::new(s)
    }

    #[cfg(target_os = "linux")]
    fn verify_fd_within_root(&self, fd: RawFd) -> io::Result<()> {
        if !self.is_production {
            if let Ok(meta) = fs::symlink_metadata(&self.root_path) {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Root path is a symlink",
                    ));
                }
            }
        }
        let mut buf = [0u8; 32];
        let fd_len = Self::format_proc_fd_path(fd, &mut buf).as_os_str().len();
        let mut link_buf = [0u8; 512];
        // SAFETY: `buf` is NUL-terminated (`format_proc_fd_path` writes at most 25 bytes into a
        // zero-initialized 32-byte array) and `link_buf` is a valid writable 512-byte buffer.
        let n = unsafe {
            libc::readlink(
                buf.as_ptr().cast::<libc::c_char>(),
                link_buf.as_mut_ptr().cast::<libc::c_char>(),
                link_buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        let fallback_link;
        let proc_link: &Path = if n < link_buf.len() {
            Path::new(OsStr::from_bytes(&link_buf[..n]))
        } else {
            fallback_link = fs::read_link(Path::new(std::ffi::OsStr::from_bytes(&buf[..fd_len])))?;
            fallback_link.as_path()
        };
        if self.is_production {
            if !proc_link.starts_with("/sys") && !proc_link.starts_with("/proc") {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Symlink escape outside /sys and /proc detected via descriptor",
                ));
            }
        } else if !proc_link.starts_with(&self.canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Symlink escape detected via descriptor target",
            ));
        }
        Ok(())
    }

    fn resolve_cow<'a>(&self, target: &'a Path) -> Result<Cow<'a, Path>, SysfsError> {
        // Check for disallowed path traversal components
        for c in target.components() {
            if matches!(c, Component::ParentDir | Component::Prefix(_)) {
                return Err(SysfsError::UnsafePath(target.to_path_buf()));
            }
        }

        // If root is `/`, return the target path directly (preserving absolute paths)
        if self.is_production {
            if !target.starts_with("/sys") && !target.starts_with("/proc") {
                return Err(SysfsError::UnsafePath(target.to_path_buf()));
            }
            return Ok(Cow::Borrowed(target));
        }

        // Check if root_path was swapped with a symlink
        if let Ok(meta) = fs::symlink_metadata(&self.root_path) {
            if meta.file_type().is_symlink() {
                return Err(SysfsError::PermissionDenied(self.root_path.clone()));
            }
        }

        // Otherwise strip leading slash and join with custom root
        let relative = if target.has_root() {
            target.strip_prefix("/").unwrap_or(target)
        } else {
            target
        };

        let joined = self.root_path.join(relative);

        // Strict symlink boundary enforcement:
        // Walk ancestors so escaping symlinked parents are caught even when the leaf doesn't exist.
        if let Ok(canon_target) = fs::canonicalize(&joined) {
            if !canon_target.starts_with(&self.canonical_root) {
                return Err(SysfsError::UnsafePath(joined));
            }
        } else {
            for anc in joined.ancestors() {
                if anc == self.root_path {
                    break;
                }
                if let Ok(meta) = fs::symlink_metadata(anc) {
                    if meta.file_type().is_symlink() {
                        return Err(SysfsError::UnsafePath(joined));
                    }
                }
            }
            for anc in joined.ancestors().skip(1) {
                if let Ok(canon_anc) = fs::canonicalize(anc) {
                    if !canon_anc.starts_with(&self.canonical_root) {
                        return Err(SysfsError::UnsafePath(joined));
                    }
                    break;
                }
            }
        }

        Ok(Cow::Owned(joined))
    }

    /// Resolves and sanitizes a relative or absolute sysfs/procfs path inside this root.
    /// Rejects any path traversal attempts (e.g. containing `..`) that escape the root.
    pub fn resolve(&self, target_path: impl AsRef<Path>) -> Result<PathBuf, SysfsError> {
        self.resolve_cow(target_path.as_ref()).map(Cow::into_owned)
    }

    /// Reads a sysfs node into a stack buffer (falling back to heap for nodes >= 256 bytes)
    /// and passes the trimmed UTF-8 slice directly to `parse` without allocating a `String`.
    pub fn read_with<T>(
        &self,
        path: impl AsRef<Path>,
        parse: impl FnOnce(&str) -> T,
    ) -> Result<T, SysfsError> {
        let full_path = self.resolve_cow(path.as_ref())?;
        let res = (|| -> io::Result<T> {
            let mut opts = OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK SysfsRoot reader
            let mut file = opts.open(full_path.as_ref())?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "sysfs path is not a regular file",
                ));
            }

            #[cfg(target_os = "linux")]
            self.verify_fd_within_root(file.as_raw_fd())?;

            let mut buf = [0u8; 256];
            let mut n = 0usize;
            let mut eintr_retries = 0usize;
            while n < buf.len() {
                match file.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(read) => {
                        eintr_retries = 0;
                        n += read;
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::Interrupted
                            && eintr_retries < crate::traits::DEFAULT_MAX_EINTR_RETRIES =>
                    {
                        eintr_retries += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }

            if n < buf.len() {
                let text = std::str::from_utf8(&buf[..n])
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok(parse(text.trim_end_matches(['\r', '\n'])))
            } else {
                const MAX_SYSFS_READ_BYTES: usize = 64 * 1024;
                let mut bytes = Vec::with_capacity(512);
                bytes.extend_from_slice(&buf[..n]);
                crate::traits::read_to_end_bounded_eintr(
                    &mut file,
                    &mut bytes,
                    MAX_SYSFS_READ_BYTES - n,
                    crate::traits::DEFAULT_MAX_EINTR_RETRIES,
                )?;
                if bytes.len() > MAX_SYSFS_READ_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("sysfs node exceeds maximum {MAX_SYSFS_READ_BYTES} bytes"),
                    ));
                }
                let text = std::str::from_utf8(&bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Ok(parse(text.trim_end_matches(['\r', '\n'])))
            }
        })();
        res.map_err(|e| SysfsError::from_io(e, full_path.into_owned()))
    }

    /// Reads raw string content from a sysfs node.
    pub fn read_string(&self, path: impl AsRef<Path>) -> Result<String, SysfsError> {
        self.read_with(path, str::to_string)
    }

    /// Reads up to `max_bytes` (capped at 64 KiB) from a sysfs/procfs node without
    /// failing when the underlying file is larger than `max_bytes` (e.g. `/proc/cpuinfo`
    /// on 32+ logical CPU systems).
    pub fn read_prefix(
        &self,
        path: impl AsRef<Path>,
        max_bytes: usize,
    ) -> Result<String, SysfsError> {
        const MAX_PREFIX_BYTES: usize = 64 * 1024;
        let cap = max_bytes.min(MAX_PREFIX_BYTES);
        let full_path = self.resolve_cow(path.as_ref())?;
        let res = (|| -> io::Result<String> {
            let mut opts = OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK SysfsRoot prefix reader
            let mut file = opts.open(full_path.as_ref())?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "sysfs path is not a regular file",
                ));
            }

            #[cfg(target_os = "linux")]
            self.verify_fd_within_root(file.as_raw_fd())?;
            let mut bytes = Vec::with_capacity(cap.min(4096));
            let mut chunk = [0u8; 4096];
            let mut eintr_retries = 0usize;
            while bytes.len() < cap {
                let want = (cap - bytes.len()).min(chunk.len());
                match file.read(&mut chunk[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        eintr_retries = 0;
                        bytes.extend_from_slice(&chunk[..n]);
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::Interrupted
                            && eintr_retries < crate::traits::DEFAULT_MAX_EINTR_RETRIES =>
                    {
                        eintr_retries += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            let text = match std::str::from_utf8(&bytes) {
                Ok(s) => s,
                Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()])
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
                Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            };
            Ok(text.trim_end_matches(['\r', '\n']).to_string())
        })();
        res.map_err(|e| SysfsError::from_io(e, full_path.into_owned()))
    }

    /// Writes raw string content to a sysfs node, logging to the journal.
    pub fn write_string(&self, path: impl AsRef<Path>, data: &str) -> Result<(), SysfsError> {
        let full_path = self.resolve_cow(path.as_ref())?;
        let res = (|| -> io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true);
            #[cfg(unix)]
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK SysfsRoot writer
            let mut file = opts.open(full_path.as_ref())?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "sysfs path is not a regular file",
                ));
            }

            #[cfg(target_os = "linux")]
            self.verify_fd_within_root(file.as_raw_fd())?;

            if !self.is_production {
                // Regular files in custom test sandboxes need truncation when overwriting
                // with a shorter payload; real /sys and /proc virtual files must not be truncated.
                file.set_len(0)?;
            }
            crate::traits::write_all_bounded_eintr(
                &mut file,
                data.as_bytes(),
                crate::traits::DEFAULT_MAX_EINTR_RETRIES,
            )?;
            file.flush()?;
            Ok(())
        })();

        let success = res.is_ok();
        self.journal.record(full_path.as_ref(), data, success);

        match res {
            Ok(()) => Ok(()),
            Err(e) => Err(SysfsError::from_io(e, full_path.into_owned())),
        }
    }

    /// Checks if a sysfs node exists and verifies containment within the root.
    ///
    /// On Linux in production mode (`SysfsRoot::production()`), opens with `O_PATH` (allowing
    /// kernel `/sys` class and bus symlinks such as `/sys/class/drm/card0`,
    /// `/sys/class/hwmon/hwmon*`, and `/sys/bus/pci/devices/*`) and verifies the resolved target
    /// stays within `/sys` or `/proc` via `verify_fd_within_root`. In sandbox/custom and
    /// non-Linux modes, refuses terminal symlinks (`O_PATH | O_NOFOLLOW` + `S_IFLNK` check on
    /// Linux).
    pub fn exists(&self, path: impl AsRef<Path>) -> bool {
        let Ok(p) = self.resolve_cow(path.as_ref()) else {
            return false;
        };
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = OpenOptions::new();
            opts.read(true);
            let flags = if self.is_production {
                libc::O_PATH
            } else {
                libc::O_PATH | libc::O_NOFOLLOW
            };
            opts.custom_flags(flags);
            #[allow(clippy::disallowed_methods)] // O_PATH(+O_NOFOLLOW) SysfsRoot containment probe
            let Ok(file) = opts.open(p.as_ref()) else {
                return false;
            };
            if !self.is_production {
                // On Linux, `O_PATH | O_NOFOLLOW` opens the symlink inode itself rather than failing
                // with `ELOOP`, so verify via `fstat` that the descriptor is not a symlink.
                // SAFETY: `libc::stat` is a plain C POD struct and `file.as_raw_fd()` is a valid open fd.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                let rc = unsafe { libc::fstat(file.as_raw_fd(), &mut st) };
                if rc != 0 || (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                    return false;
                }
            }
            self.verify_fd_within_root(file.as_raw_fd()).is_ok()
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::fs::symlink_metadata(p.as_ref()).is_ok_and(|m| !m.file_type().is_symlink())
        }
    }

    /// Reads directory entries with `O_DIRECTORY` + `verify_fd_within_root` containment in
    /// Linux production mode (allowing kernel `/sys` class symlinks) and `O_DIRECTORY | O_NOFOLLOW`
    /// in sandbox/non-Linux modes.
    pub fn read_dir(&self, path: impl AsRef<Path>) -> Result<Vec<PathBuf>, SysfsError> {
        let full_path = self.resolve_cow(path.as_ref())?;
        #[cfg(unix)]
        {
            use std::ffi::CStr;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::io::IntoRawFd;

            let mut opts = OpenOptions::new();
            opts.read(true);
            #[cfg(target_os = "linux")]
            let flags = if self.is_production {
                libc::O_DIRECTORY
            } else {
                libc::O_DIRECTORY | libc::O_NOFOLLOW
            };
            #[cfg(not(target_os = "linux"))]
            let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
            opts.custom_flags(flags);
            #[allow(clippy::disallowed_methods)] // O_DIRECTORY(+O_NOFOLLOW) SysfsRoot read_dir
            let dir_file = opts
                .open(full_path.as_ref())
                .map_err(|e| SysfsError::from_io(e, full_path.as_ref().to_path_buf()))?;
            #[cfg(target_os = "linux")]
            self.verify_fd_within_root(dir_file.as_raw_fd())
                .map_err(|e| SysfsError::from_io(e, full_path.as_ref().to_path_buf()))?;

            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    if !self.0.is_null() {
                        // SAFETY: `self.0` is a valid non-null `DIR*` returned by `fdopendir`.
                        unsafe {
                            libc::closedir(self.0);
                        }
                    }
                }
            }
            let raw_fd = dir_file.into_raw_fd();
            // SAFETY: `raw_fd` is a valid owned open directory fd.
            let dir_ptr = unsafe { libc::fdopendir(raw_fd) };
            if dir_ptr.is_null() {
                let err = std::io::Error::last_os_error();
                // SAFETY: POSIX `fdopendir` does not close `raw_fd` on failure.
                unsafe {
                    libc::close(raw_fd);
                }
                return Err(SysfsError::from_io(err, full_path.into_owned()));
            }
            let dir_guard = DirGuard(dir_ptr);
            let mut entries = Vec::new();
            loop {
                nix::errno::Errno::clear();
                // SAFETY: `dir_guard.0` is valid for the duration of the loop.
                let ent = unsafe { libc::readdir(dir_guard.0) };
                if ent.is_null() {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error().unwrap_or(0) != 0 {
                        return Err(SysfsError::from_io(err, full_path.into_owned()));
                    }
                    break;
                }
                // SAFETY: `ent` is non-null and `d_name` is NUL-terminated. Using `addr_of!`
                // avoids materializing a `&[c_char; 256]` reference past the actual POSIX `dirent`
                // allocation size (Stacked/Tree Borrows sound).
                let name_c = unsafe {
                    CStr::from_ptr(std::ptr::addr_of!((*ent).d_name).cast::<libc::c_char>())
                };
                let name_bytes = name_c.to_bytes();
                if name_bytes != b"." && name_bytes != b".." {
                    entries.push(
                        full_path
                            .as_ref()
                            .join(std::ffi::OsStr::from_bytes(name_bytes)),
                    );
                }
            }
            drop(dir_guard);
            Ok(entries)
        }
        #[cfg(not(unix))]
        {
            let mut entries = Vec::new();
            for entry in fs::read_dir(full_path.as_ref())
                .map_err(|e| SysfsError::from_io(e, full_path.as_ref().to_path_buf()))?
            {
                let entry =
                    entry.map_err(|e| SysfsError::from_io(e, full_path.as_ref().to_path_buf()))?;
                entries.push(entry.path());
            }
            Ok(entries)
        }
    }
}

/// Trait for types that can be parsed from and serialized to a sysfs node string.
pub trait SysfsValue: Sized {
    fn parse_sysfs(raw: &str) -> Result<Self, String>;
    fn format_sysfs(&self) -> String;
}

impl SysfsValue for bool {
    fn parse_sysfs(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        match trimmed {
            "1" | "true" | "Y" | "y" => Ok(true),
            "0" | "false" | "N" | "n" => Ok(false),
            _ => Err(format!("Invalid boolean sysfs representation: '{trimmed}'")),
        }
    }

    fn format_sysfs(&self) -> String {
        if *self {
            "1".to_string()
        } else {
            "0".to_string()
        }
    }
}

macro_rules! impl_sysfs_integer {
    ($($t:ty),*) => {
        $(
            impl SysfsValue for $t {
                fn parse_sysfs(raw: &str) -> Result<Self, String> {
                    let trimmed = raw.trim();
                    <$t>::from_str(trimmed).map_err(|e| format!("Failed to parse integer from '{trimmed}': {e}"))
                }

                fn format_sysfs(&self) -> String {
                    self.to_string()
                }
            }
        )*
    };
}

impl_sysfs_integer!(i8, u8, i16, u16, i32, u32, i64, u64, isize, usize);

impl SysfsValue for String {
    fn parse_sysfs(raw: &str) -> Result<Self, String> {
        Ok(raw.trim().to_string())
    }

    fn format_sysfs(&self) -> String {
        self.clone()
    }
}

/// Parses a single Linux CPU range token (`"N"` or `"A-B"`) within `0..=4096`.
pub(crate) fn parse_cpu_range_token(token: &str) -> Result<(u32, u32), String> {
    let t = token.trim();
    if t.is_empty() {
        return Err("Empty segment in range list".to_string());
    }
    if let Some((start_s, end_s)) = t.split_once('-') {
        let start = start_s
            .trim()
            .parse::<i32>()
            .map_err(|e| format!("Invalid range start '{start_s}': {e}"))?;
        let end = end_s
            .trim()
            .parse::<i32>()
            .map_err(|e| format!("Invalid range end '{end_s}': {e}"))?;
        if start > end {
            return Err(format!("Inverted range: '{start}-{end}'"));
        }
        if !(0..=4096).contains(&start) || !(0..=4096).contains(&end) {
            return Err(format!("Range out of sane CPU boundaries: '{start}-{end}'"));
        }
        Ok((start as u32, end as u32))
    } else {
        let cpu = t
            .parse::<i32>()
            .map_err(|e| format!("Invalid CPU index '{t}': {e}"))?;
        if !(0..=4096).contains(&cpu) {
            return Err(format!("CPU index out of sane boundaries: '{cpu}'"));
        }
        Ok((cpu as u32, cpu as u32))
    }
}

/// Parser for Linux CPU range syntax (e.g. "0-7" or "0,2,4-7" or "0-3,8-11").
pub fn parse_cpu_range(s: &str) -> Result<Vec<i32>, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    // Bounded stack bitset covering valid CPU indices 0..=4096 (65 * 64 = 4160 bits) so
    // repeated overlapping ranges cannot cause quadratic/unbounded memory amplification.
    let mut seen = [0u64; 65];
    for token in trimmed.split(',') {
        let (start, end) = parse_cpu_range_token(token)?;
        for cpu in start..=end {
            seen[(cpu / 64) as usize] |= 1u64 << (cpu % 64);
        }
    }

    let mut result = Vec::new();
    for (word_idx, mut bits) in seen.into_iter().enumerate() {
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            result.push((word_idx * 64 + bit) as i32);
            bits &= bits - 1;
        }
    }
    Ok(result)
}

/// Formatter for Linux CPU lists into compact range syntax (e.g. [0,1,2,3,6,7] -> "0-3,6-7").
pub fn format_cpu_range(cpus: &[i32]) -> String {
    if cpus.is_empty() {
        return String::new();
    }

    let mut sorted = cpus.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut ranges: Vec<String> = Vec::new();
    let mut range_start = sorted[0];
    let mut prev = sorted[0];

    for &curr in &sorted[1..] {
        if curr == prev + 1 {
            prev = curr;
        } else {
            if range_start == prev {
                ranges.push(format!("{range_start}"));
            } else {
                ranges.push(format!("{range_start}-{prev}"));
            }
            range_start = curr;
            prev = curr;
        }
    }

    if range_start == prev {
        ranges.push(format!("{range_start}"));
    } else {
        ranges.push(format!("{range_start}-{prev}"));
    }

    ranges.join(",")
}

impl SysfsValue for Vec<i32> {
    fn parse_sysfs(raw: &str) -> Result<Self, String> {
        parse_cpu_range(raw)
    }

    fn format_sysfs(&self) -> String {
        format_cpu_range(self)
    }
}

impl SysfsValue for Vec<String> {
    fn parse_sysfs(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        Ok(trimmed.split_whitespace().map(|s| s.to_string()).collect())
    }

    fn format_sysfs(&self) -> String {
        self.join(" ")
    }
}

/// Type-safe typed sysfs node handle pointing to a specific path within a SysfsRoot.
#[derive(Debug, Clone)]
pub struct SysfsNode<T: SysfsValue> {
    root: SysfsRoot,
    path: PathBuf,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: SysfsValue> SysfsNode<T> {
    /// Creates a new typed sysfs node handle.
    pub fn new(root: &SysfsRoot, path: impl Into<PathBuf>) -> Self {
        Self {
            root: root.clone(),
            path: path.into(),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Path of this sysfs node relative or absolute.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Checks if this node exists and is accessible.
    pub fn is_available(&self) -> bool {
        self.root.exists(&self.path)
    }

    /// Reads and parses the value from this sysfs node.
    pub fn read(&self) -> Result<T, SysfsError> {
        let raw = self.root.read_string(&self.path)?;
        T::parse_sysfs(&raw).map_err(|reason| SysfsError::ParseError {
            path: self.path.clone(),
            reason,
        })
    }

    /// Formats and writes the value to this sysfs node.
    pub fn write(&self, value: &T) -> Result<(), SysfsError> {
        let formatted = value.format_sysfs();
        self.root.write_string(&self.path, &formatted)
    }
}
