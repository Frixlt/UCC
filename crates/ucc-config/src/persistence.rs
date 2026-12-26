// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic file persistence with backup rotation and permission validation.
//!
//! Implements safe transactional writes via directory-anchored `openat(2)`/`renameat(2)`
//! temporary files on the same filesystem, preventing data corruption on power loss,
//! unexpected crashes, or symlink TOCTOU races.

use crate::error::ConfigError;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Environment variable indicating read-only preview mode.
pub const ENV_READ_ONLY_PREVIEW: &str = "UCC_READ_ONLY_PREVIEW";

/// Maximum allowed configuration file size (8 MiB).
pub const MAX_CONFIG_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Monotonic per-process sequence counter ensuring unique temporary file names
/// across concurrent threads and rapid sequential writes.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_temp_id() -> (u32, u64, u128) {
    #[allow(clippy::disallowed_methods)] // unique temp filename entropy
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (
        std::process::id(),
        TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed),
        nanos,
    )
}

/// Appends `suffix` to `path` losslessly via `OsString` (without `.display()`).
pub(crate) fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Maximum filename length (bytes) targeted for generated temporary files (`NAME_MAX`).
const MAX_TEMP_FILE_NAME_BYTES: usize = 255;

/// Builds a hidden temporary filename `.{stem}{suffix}` bounded to `NAME_MAX` (255 bytes).
/// Truncates the echoed stem on a UTF-8 char boundary (or falls back to `"cfg"` for oversized
/// non-UTF-8 names) so long custom config names never trigger `ENAMETOOLONG`.
pub(crate) fn bounded_temp_name(file_name: &OsStr, suffix: &str) -> OsString {
    let budget = MAX_TEMP_FILE_NAME_BYTES.saturating_sub(1 + suffix.len());
    let mut name = OsString::from(".");
    let raw_bytes = file_name.as_encoded_bytes();
    if raw_bytes.len() <= budget {
        name.push(file_name);
    } else if let Some(s) = file_name.to_str() {
        let mut end = budget.min(s.len());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        if end > 0 {
            name.push(&s[..end]);
        } else {
            name.push("cfg");
        }
    } else {
        name.push("cfg");
    }
    name.push(suffix);
    name
}

/// Appends `suffix` to an `OsStr` file name losslessly via `OsString`.
#[cfg(unix)]
pub(crate) fn append_os_suffix(name: &OsStr, suffix: &str) -> OsString {
    let mut os = name.to_os_string();
    os.push(suffix);
    os
}

#[cfg(unix)]
pub(crate) fn is_root_euid() -> bool {
    nix::unistd::geteuid().is_root()
}

/// Clamps file mode from above:
/// - root (`/etc/ucc`): at most `0o644`
/// - non-root (user config): at most `0o600`
///
/// Never preserves `0o666`, `0o777`, or any execute/special bits.
#[cfg(unix)]
pub(crate) fn clamp_file_mode(existing_mode: Option<u32>, is_root: bool) -> u32 {
    let max_mask: u32 = if is_root { 0o644 } else { 0o600 };
    match existing_mode {
        Some(m) => (m & max_mask) | 0o600,
        None => max_mask,
    }
}

/// RAII guard that removes a temporary file on drop unless disarmed after a successful rename.
#[cfg(not(unix))]
pub(crate) struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

#[cfg(not(unix))]
impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn disarm(&mut self) {
        self.active = false;
    }
}

#[cfg(not(unix))]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
pub const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[cfg(any(windows, test))]
fn classify_windows_dir_sync_error(parent: &Path, err: std::io::Error) -> std::io::Result<()> {
    // Windows FlushFileBuffers on directory handles commonly returns
    // ERROR_INVALID_FUNCTION (1), ERROR_ACCESS_DENIED (5), or
    // ERROR_NOT_SUPPORTED (50); the staged file was already flushed with
    // FILE_FLAG_WRITE_THROUGH + sync_all() prior to atomic rename.
    if matches!(err.raw_os_error(), Some(1 | 5 | 50)) {
        tracing::debug!(
            path = %parent.display(),
            error = %err,
            "Directory FlushFileBuffers unsupported on Windows; file already flushed with WRITE_THROUGH"
        );
        Ok(())
    } else {
        Err(err)
    }
}

#[cfg(any(windows, test))]
fn map_windows_dir_sync_result(
    parent: &Path,
    sync_res: std::io::Result<()>,
) -> Result<(), ConfigError> {
    match sync_res {
        Ok(()) => Ok(()),
        Err(io_err) => {
            tracing::warn!(
                path = %parent.display(),
                error = %io_err,
                "Failed to flush parent directory after atomic Windows config replace"
            );
            Err(ConfigError::DurabilityUncertain {
                path: parent.to_path_buf(),
                source: io_err,
            })
        }
    }
}

#[cfg(windows)]
pub(crate) mod windows_io {
    use super::{is_reparse_point_or_symlink, ConfigError, FILE_FLAG_OPEN_REPARSE_POINT};
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::Path;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_ACCESS_DENIED: i32 = 5;

    #[cfg(test)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum WindowsIoFault {
        None,
        DirSyncFailed,
    }

    #[cfg(test)]
    std::thread_local! {
        static WINDOWS_IO_FAULT: std::cell::Cell<WindowsIoFault> =
            const { std::cell::Cell::new(WindowsIoFault::None) };
    }

    #[cfg(test)]
    pub(super) fn set_windows_io_fault(fault: WindowsIoFault) {
        WINDOWS_IO_FAULT.with(|c| c.set(fault));
    }

    #[cfg(test)]
    fn take_windows_io_fault(expected: WindowsIoFault) -> bool {
        WINDOWS_IO_FAULT.with(|c| {
            if c.get() == expected {
                c.set(WindowsIoFault::None);
                true
            } else {
                false
            }
        })
    }

    /// Creates a new temporary file with `FILE_FLAG_WRITE_THROUGH` and `FILE_FLAG_OPEN_REPARSE_POINT`.
    pub(crate) fn open_temp_write_through(path: &Path) -> std::io::Result<fs::File> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OPEN_REPARSE_POINT);
        #[allow(clippy::disallowed_methods)]
        // create_new + FILE_FLAG_OPEN_REPARSE_POINT + WRITE_THROUGH
        opts.open(path)
    }

    /// Replaces `dst` with `src` using Windows atomic rename semantics.
    pub(crate) fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
        fs::rename(src, dst)
    }

    /// Attempts to open the parent directory via `CreateFileW` with `FILE_FLAG_BACKUP_SEMANTICS`
    /// and flush directory metadata via `FlushFileBuffers` (`File::sync_all`).
    ///
    /// Tolerates `ERROR_INVALID_FUNCTION` (1), `ERROR_ACCESS_DENIED` (5), and
    /// `ERROR_NOT_SUPPORTED` (50) on directory handles (where the staged file was already
    /// flushed with `FILE_FLAG_WRITE_THROUGH` + `sync_all()` before rename), and returns
    /// `Err(ConfigError::DurabilityUncertain)` for all other errors (`UCC-23`).
    pub(crate) fn sync_parent_dir(parent: &Path) -> Result<(), ConfigError> {
        #[cfg(test)]
        if take_windows_io_fault(WindowsIoFault::DirSyncFailed) {
            let io_err = std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected Windows parent directory FlushFileBuffers failure",
            );
            tracing::warn!(
                path = %parent.display(),
                error = %io_err,
                "Failed to flush parent directory after atomic Windows config replace"
            );
            return Err(ConfigError::DurabilityUncertain {
                path: parent.to_path_buf(),
                source: io_err,
            });
        }

        let open_dir = |access_mode: u32| {
            #[allow(clippy::disallowed_methods)]
            // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT dir sync
            fs::OpenOptions::new()
                .access_mode(access_mode)
                .share_mode(FILE_SHARE_ALL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(parent)
        };

        let sync_res = open_dir(GENERIC_READ | GENERIC_WRITE)
            .or_else(|err| {
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED)
                ) {
                    open_dir(GENERIC_READ)
                } else {
                    Err(err)
                }
            })
            .and_then(|dir_file| {
                let meta = dir_file.metadata()?;
                if is_reparse_point_or_symlink(&meta) || !meta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "Refusing to sync symlink/reparse-point or non-directory parent {}",
                            parent.display()
                        ),
                    ));
                }
                match dir_file.sync_all() {
                    Ok(()) => Ok(()),
                    Err(err) => super::classify_windows_dir_sync_error(parent, err),
                }
            });

        super::map_windows_dir_sync_result(parent, sync_res)
    }
}

/// Returns `true` if `meta` describes a symlink or (on Windows) a reparse point.
pub fn is_reparse_point_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub(crate) fn is_reparse_point(meta: &fs::Metadata) -> bool {
    is_reparse_point_or_symlink(meta)
}

#[cfg(not(unix))]
fn check_parent_and_target_non_unix(
    parent: &Path,
    target_path: &Path,
    verb: &str,
) -> Result<(), ConfigError> {
    verify_ancestors_no_reparse(parent)?;
    if is_reparse_point_or_symlink(&fs::symlink_metadata(parent)?) {
        return Err(ConfigError::PermissionDenied(format!(
            "Refusing to {verb} inside symlink/reparse-point parent directory {}",
            parent.display()
        )));
    }
    match fs::symlink_metadata(target_path) {
        Ok(meta) => {
            if is_reparse_point_or_symlink(&meta) || !meta.is_file() {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to {verb} non-regular or reparse-point target {}",
                    target_path.display()
                )));
            }
            if meta.permissions().readonly() {
                return Err(ConfigError::PermissionDenied(format!(
                    "Target file {} is read-only",
                    target_path.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(ConfigError::Io(e)),
    }
    Ok(())
}

/// Verifies that no existing ancestor component of `dir` is a symlink, Windows reparse point,
/// non-directory, or `..` traversal component.
pub fn verify_ancestors_no_reparse(dir: &Path) -> Result<(), ConfigError> {
    use std::path::Component;
    if dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ConfigError::PermissionDenied(format!(
            "Refusing to traverse parent-directory component in {}",
            dir.display()
        )));
    }
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => cur.push(comp),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to traverse parent-directory component in {}",
                    dir.display()
                )));
            }
            Component::Normal(_) => {
                cur.push(comp);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if is_reparse_point_or_symlink(&meta) || !meta.is_dir() {
                            return Err(ConfigError::PermissionDenied(format!(
                                "Refusing to traverse symlink/reparse-point or non-directory ancestor {}",
                                cur.display()
                            )));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        return Err(ConfigError::PermissionDenied(format!(
                            "Permission denied inspecting ancestor {}: {e}",
                            cur.display()
                        )));
                    }
                    Err(e) => return Err(ConfigError::Io(e)),
                }
            }
        }
    }
    Ok(())
}

pub fn create_dir_all_no_reparse(dir: &Path, unix_mode: u32) -> Result<(), ConfigError> {
    use std::path::Component;
    #[cfg(unix)]
    {
        use nix::errno::Errno;
        use nix::fcntl::{openat, OFlag};
        use nix::sys::stat::{fchmod, fstat, mkdirat, Mode};
        use std::os::fd::AsFd;

        if dir.as_os_str().is_empty() {
            return Ok(());
        }
        let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let start_path = if dir.is_absolute() { "/" } else { "." };
        let mut cur_fd =
            nix::dir::Dir::open(start_path, dir_flags, Mode::empty()).map_err(|e| {
                unix_io::map_errno(
                    e,
                    &format!("Failed to open root/base directory for {}", dir.display()),
                )
            })?;
        let mut cur_path = if dir.is_absolute() {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        };
        let target_norm: PathBuf = dir
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect();
        let last_normal = target_norm.components().next_back();
        for comp in dir.components() {
            match comp {
                Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
                Component::ParentDir => {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to traverse parent-directory component in {}",
                        dir.display()
                    )));
                }
                Component::Normal(name) => {
                    cur_path.push(name);
                    let is_final = cur_path == target_norm
                        || (last_normal == Some(comp)
                            && !dir.is_absolute()
                            && cur_path.strip_prefix(".").ok() == Some(target_norm.as_path()));
                    let next_fd = match openat(cur_fd.as_fd(), name, dir_flags, Mode::empty()) {
                        Ok(fd) => fd,
                        Err(Errno::ENOENT) => {
                            match mkdirat(cur_fd.as_fd(), name, Mode::from_bits_truncate(unix_mode))
                            {
                                Ok(()) | Err(Errno::EEXIST) => {}
                                Err(e) => {
                                    return Err(unix_io::map_errno(
                                        e,
                                        &format!(
                                            "Cannot create configuration directory {}",
                                            cur_path.display()
                                        ),
                                    ));
                                }
                            }
                            openat(cur_fd.as_fd(), name, dir_flags, Mode::empty()).map_err(|e| {
                                unix_io::map_errno(
                                    e,
                                    &format!(
                                        "Refusing to traverse symlink or non-directory {}",
                                        cur_path.display()
                                    ),
                                )
                            })?
                        }
                        Err(Errno::ELOOP) | Err(Errno::ENOTDIR) => {
                            return Err(ConfigError::PermissionDenied(format!(
                                "Refusing to traverse symlink/reparse-point or non-directory {}",
                                cur_path.display()
                            )));
                        }
                        Err(e) => {
                            return Err(unix_io::map_errno(
                                e,
                                &format!(
                                    "Permission denied inspecting ancestor {}",
                                    cur_path.display()
                                ),
                            ));
                        }
                    };
                    let next_dir = nix::dir::Dir::from_fd(next_fd).map_err(|e| {
                        unix_io::map_errno(
                            e,
                            &format!("Failed to wrap directory fd for {}", cur_path.display()),
                        )
                    })?;
                    if is_final && unix_mode == 0o700 {
                        let st = fstat(next_dir.as_fd()).map_err(|e| {
                            unix_io::map_errno(e, &format!("Failed to stat {}", cur_path.display()))
                        })?;
                        if (unix_io::mode_bits_u32(st.st_mode) & 0o077) != 0 {
                            fchmod(next_dir.as_fd(), Mode::from_bits_truncate(0o700)).map_err(
                                |e| {
                                    unix_io::map_errno(
                                        e,
                                        &format!("Failed to chmod {}", cur_path.display()),
                                    )
                                },
                            )?;
                        }
                    }
                    cur_fd = next_dir;
                }
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // NOTE: `#![forbid(unsafe_code)]` prevents direct Win32 `CreateFileW`/`NtCreateFile`
        // handle-pinned directory traversal here; non-Unix builds rely on path-based
        // `symlink_metadata` + `create_dir` reparse checks after `verify_ancestors_no_reparse`.
        verify_ancestors_no_reparse(dir)?;
        let mut cur = PathBuf::new();
        for comp in dir.components() {
            match comp {
                Component::Prefix(_) | Component::RootDir => cur.push(comp),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to traverse parent-directory component in {}",
                        dir.display()
                    )));
                }
                Component::Normal(_) => {
                    cur.push(comp);
                    let check_dir = |meta: &fs::Metadata| -> Result<(), ConfigError> {
                        if is_reparse_point_or_symlink(meta) || !meta.is_dir() {
                            return Err(ConfigError::PermissionDenied(format!(
                                "Refusing to traverse symlink/reparse-point or non-directory {}",
                                cur.display()
                            )));
                        }
                        Ok(())
                    };
                    let map_perm = |lbl: &str, e: std::io::Error| {
                        if e.kind() == std::io::ErrorKind::PermissionDenied {
                            ConfigError::PermissionDenied(format!("{lbl} {}: {e}", cur.display()))
                        } else {
                            ConfigError::Io(e)
                        }
                    };
                    match fs::symlink_metadata(&cur) {
                        Ok(meta) => check_dir(&meta)?,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            let _ = unix_mode;
                            match fs::create_dir(&cur) {
                                Ok(()) => {}
                                Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {
                                    let meta = fs::symlink_metadata(&cur).map_err(|me| {
                                        map_perm("Permission denied inspecting", me)
                                    })?;
                                    check_dir(&meta)?;
                                }
                                Err(ce) => {
                                    return Err(map_perm(
                                        "Cannot create configuration directory",
                                        ce,
                                    ))
                                }
                            }
                        }
                        Err(e) => return Err(map_perm("Permission denied inspecting ancestor", e)),
                    }
                }
            }
        }
        Ok(())
    }
}

/// Opens a regular file for reading without following symlinks or Windows reparse points.
///
/// On Unix, pins the parent directory with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, opens the
/// target with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY | O_CLOEXEC`, and verifies via
/// `fstat` that it is a regular file.
/// On non-Unix (including Windows), rejects symlink/reparse-point parents and targets, opens
/// with `FILE_FLAG_OPEN_REPARSE_POINT` on Windows, and verifies `is_reparse_point_or_symlink`
/// and `is_file()` on the opened handle.
///
/// TOCTOU limitation: non-Unix targets perform path-based `verify_ancestors_no_reparse` /
/// `symlink_metadata` followed by path-based `OpenOptions::open` rather than handle-relative
/// `NtCreateFile` (this crate uses `#![forbid(unsafe_code)]`), leaving an ancestor-directory-swap
/// TOCTOU window between the check and the open.
pub(crate) fn open_nofollow_read(path: &Path) -> Result<fs::File, ConfigError> {
    #[cfg(unix)]
    {
        unix_io::open_nofollow_read_unix(path)
    }

    #[cfg(not(unix))]
    {
        // TOCTOU limitation: ancestor-directory-swap window exists between
        // `verify_ancestors_no_reparse`/`symlink_metadata` and path-based `OpenOptions::open`.
        // Handle-relative `NtCreateFile` is not used under `#![forbid(unsafe_code)]`.
        let map_io_err = |e: std::io::Error, ctx: &str| -> ConfigError {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                ConfigError::PermissionDenied(format!("{ctx}: {e}"))
            } else {
                ConfigError::Io(e)
            }
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            verify_ancestors_no_reparse(parent)?;
            let pmeta = fs::symlink_metadata(parent).map_err(|e| {
                map_io_err(
                    e,
                    &format!("Permission denied inspecting parent {}", parent.display()),
                )
            })?;
            if is_reparse_point_or_symlink(&pmeta) || !pmeta.is_dir() {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to traverse symlink/reparse-point or non-directory parent {}",
                    parent.display()
                )));
            }
        }
        let lmeta = fs::symlink_metadata(path).map_err(|e| {
            map_io_err(
                e,
                &format!("Permission denied inspecting {}", path.display()),
            )
        })?;
        if is_reparse_point_or_symlink(&lmeta) || !lmeta.file_type().is_file() {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to read symlink/reparse-point or non-regular file {}",
                path.display()
            )));
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[allow(clippy::disallowed_methods)]
        // lmeta + FILE_FLAG_OPEN_REPARSE_POINT + metadata re-check
        let file = opts
            .open(path)
            .map_err(|e| map_io_err(e, &format!("Permission denied opening {}", path.display())))?;
        let meta = file.metadata().map_err(|e| {
            map_io_err(
                e,
                &format!("Permission denied inspecting {}", path.display()),
            )
        })?;
        if is_reparse_point_or_symlink(&meta) || !meta.is_file() {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to read symlink/reparse-point or non-regular file {}",
                path.display()
            )));
        }
        Ok(file)
    }
}

#[cfg(unix)]
pub(crate) use self::unix_io::open_dir_nofollow;

#[cfg(unix)]
pub(crate) mod unix_io {
    use super::{clamp_file_mode, ConfigError, MAX_CONFIG_FILE_BYTES};
    use nix::dir::Dir;
    use nix::errno::Errno;
    use nix::fcntl::{openat, renameat, AtFlags, OFlag, AT_FDCWD};
    use nix::sys::stat::{fchmod, fstatat, Mode, SFlag};
    use nix::unistd::{faccessat, fsync, linkat, read, unlinkat, AccessFlags, UnlinkatFlags};
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::Write;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::path::Path;

    /// Directory-anchored RAII guard that unlinks a temporary file via `unlinkat` on drop
    /// unless disarmed after a successful `renameat`.
    pub(crate) struct TempFileGuard<'a> {
        dir_fd: BorrowedFd<'a>,
        name: OsString,
        active: bool,
    }

    impl<'a> TempFileGuard<'a> {
        pub(crate) fn new(dir_fd: BorrowedFd<'a>, name: OsString) -> Self {
            Self {
                dir_fd,
                name,
                active: true,
            }
        }

        pub(crate) fn name(&self) -> &OsStr {
            &self.name
        }

        pub(crate) fn disarm(&mut self) {
            self.active = false;
        }
    }

    impl Drop for TempFileGuard<'_> {
        fn drop(&mut self) {
            if self.active {
                let _ = unlinkat(
                    self.dir_fd,
                    self.name.as_os_str(),
                    UnlinkatFlags::NoRemoveDir,
                );
            }
        }
    }

    #[cfg(test)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum UnixIoFault {
        None,
        FileSyncEio,
        RenameTargetEio,
        DirSyncEio,
    }

    #[cfg(test)]
    std::thread_local! {
        static UNIX_IO_FAULT: std::cell::Cell<UnixIoFault> =
            const { std::cell::Cell::new(UnixIoFault::None) };
    }

    #[cfg(test)]
    pub(super) fn set_unix_io_fault(fault: UnixIoFault) {
        UNIX_IO_FAULT.with(|c| c.set(fault));
    }

    #[cfg(test)]
    fn take_unix_io_fault(expected: UnixIoFault) -> bool {
        UNIX_IO_FAULT.with(|c| {
            if c.get() == expected {
                c.set(UnixIoFault::None);
                true
            } else {
                false
            }
        })
    }

    pub(crate) fn map_errno(err: Errno, context: &str) -> ConfigError {
        match err {
            Errno::EACCES | Errno::EPERM | Errno::ELOOP | Errno::EROFS => {
                ConfigError::PermissionDenied(format!("{context}: {}", std::io::Error::from(err)))
            }
            other => ConfigError::Io(std::io::Error::from(other)),
        }
    }

    /// Checks whether a pinned directory fd is writable by the effective UID/GID via
    /// `faccessat(dir_fd, ".", ..., AT_EACCESS)`.
    pub(crate) fn check_dir_writable(
        dir_fd: BorrowedFd<'_>,
        dir: &Path,
    ) -> Result<(), ConfigError> {
        if let Err(err) = faccessat(
            dir_fd,
            ".",
            AccessFlags::W_OK | AccessFlags::X_OK,
            AtFlags::AT_EACCESS,
        ) {
            return Err(map_errno(
                err,
                &format!("Directory {} is not writable", dir.display()),
            ));
        }
        Ok(())
    }

    /// Walks `dir` component-by-component with `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
    /// from `/` (for absolute paths) or `.` (for relative paths), returning the pinned final `Dir`
    /// with no ancestor-symlink TOCTOU window.
    pub(crate) fn open_dir_nofollow(dir: &Path) -> Result<Dir, ConfigError> {
        use std::path::{Component, PathBuf};
        let open_flags =
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let map_step_err = |err: Errno, step_path: &Path| match err {
            Errno::ELOOP | Errno::ENOTDIR => ConfigError::PermissionDenied(format!(
                "Refusing to traverse symlink or non-directory ancestor {}: {}",
                step_path.display(),
                std::io::Error::from(err)
            )),
            other => map_errno(
                other,
                &format!("Cannot safely open directory {}", step_path.display()),
            ),
        };
        if dir.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to traverse parent-directory component in {}",
                dir.display()
            )));
        }
        let mut cur_path = PathBuf::new();
        let mut comps = dir.components().peekable();
        let start = match comps.peek() {
            Some(Component::RootDir) => {
                comps.next();
                cur_path.push("/");
                Path::new("/")
            }
            _ => {
                cur_path.push(".");
                Path::new(".")
            }
        };
        let mut cur_dir = Dir::openat(AT_FDCWD, start, open_flags, Mode::empty())
            .map_err(|err| map_step_err(err, &cur_path))?;
        for comp in comps {
            match comp {
                Component::CurDir | Component::Prefix(_) | Component::RootDir => {}
                Component::ParentDir => {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to traverse parent-directory component in {}",
                        dir.display()
                    )));
                }
                Component::Normal(seg) => {
                    cur_path.push(seg);
                    cur_dir = Dir::openat(cur_dir.as_fd(), seg, open_flags, Mode::empty())
                        .map_err(|err| map_step_err(err, &cur_path))?;
                }
            }
        }
        Ok(cur_dir)
    }

    #[allow(clippy::unnecessary_cast)]
    #[inline]
    pub(crate) fn mode_bits_u32(mode: nix::sys::stat::mode_t) -> u32 {
        mode as u32
    }

    #[allow(clippy::unnecessary_cast)]
    #[inline]
    pub(crate) fn u32_to_mode(mode: u32) -> Mode {
        Mode::from_bits_truncate(mode as nix::sys::stat::mode_t)
    }

    pub(crate) fn is_symlink_mode(st_mode: u32) -> bool {
        (st_mode & mode_bits_u32(SFlag::S_IFMT.bits())) == mode_bits_u32(SFlag::S_IFLNK.bits())
    }

    pub(crate) fn is_regular_mode(st_mode: u32) -> bool {
        (st_mode & mode_bits_u32(SFlag::S_IFMT.bits())) == mode_bits_u32(SFlag::S_IFREG.bits())
    }

    /// Inspects `name` inside `dir_fd` without following symlinks.
    /// Returns `Ok(None)` if absent, `Err(PermissionDenied)` if it is a symlink.
    pub(crate) fn stat_regular_in_dir(
        dir_fd: BorrowedFd<'_>,
        name: &OsStr,
        display_path: &Path,
    ) -> Result<Option<u32>, ConfigError> {
        match fstatat(dir_fd, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(st) => {
                let mode = mode_bits_u32(st.st_mode);
                if is_symlink_mode(mode) {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to operate on symlink target {}",
                        display_path.display()
                    )));
                }
                if !is_regular_mode(mode) {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to operate on non-regular file {}",
                        display_path.display()
                    )));
                }
                Ok(Some(mode))
            }
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(map_errno(
                err,
                &format!("Failed to stat {}", display_path.display()),
            )),
        }
    }

    /// Reads up to `MAX_CONFIG_FILE_BYTES` from a regular file inside `dir_fd` via `openat(..., O_NOFOLLOW)`.
    /// Returns `Ok(None)` if the entry does not exist (`ENOENT`), and `Err(ConfigError::PermissionDenied)` if it is a symlink or non-regular file.
    pub(crate) fn read_bounded_in_dir(
        dir_fd: BorrowedFd<'_>,
        name: &OsStr,
        display_path: &Path,
    ) -> Result<Option<Vec<u8>>, ConfigError> {
        let owned_fd = match openat(
            dir_fd,
            name,
            OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_NONBLOCK
                | OFlag::O_NOCTTY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(Errno::ELOOP) => {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to read through symlink {}",
                    display_path.display()
                )));
            }
            Err(err) => {
                return Err(map_errno(
                    err,
                    &format!("Failed to open {}", display_path.display()),
                ));
            }
        };

        let st = nix::sys::stat::fstat(&owned_fd).map_err(|err| {
            map_errno(err, &format!("Failed to fstat {}", display_path.display()))
        })?;
        if !is_regular_mode(mode_bits_u32(st.st_mode)) {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to read non-regular file {}",
                display_path.display()
            )));
        }

        if st.st_size > MAX_CONFIG_FILE_BYTES as i64 {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Configuration file {} exceeds maximum allowed size of {} bytes",
                    display_path.display(),
                    MAX_CONFIG_FILE_BYTES
                ),
            )));
        }

        let mut buf = Vec::with_capacity((st.st_size.max(0) as usize).min(MAX_CONFIG_FILE_BYTES));
        let mut chunk = [0_u8; 32 * 1024];
        loop {
            match read(&owned_fd, &mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > MAX_CONFIG_FILE_BYTES {
                        return Err(ConfigError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "Configuration file {} exceeds maximum allowed size of {} bytes",
                                display_path.display(),
                                MAX_CONFIG_FILE_BYTES
                            ),
                        )));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(ConfigError::Io(std::io::Error::from(err))),
            }
        }
        Ok(Some(buf))
    }

    /// Opens a regular file via directory-anchored
    /// `openat(..., O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_NOCTTY)`.
    /// Rejects symlink/non-directory parents, symlink targets, and non-regular files with `PermissionDenied`.
    pub(crate) fn open_nofollow_read_unix(path: &Path) -> Result<fs::File, ConfigError> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().ok_or_else(|| {
            ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid config file path {}", path.display()),
            ))
        })?;
        let dir_handle = open_dir_nofollow(parent)?;
        let dir_fd = dir_handle.as_fd();
        let owned_fd = match openat(
            dir_fd,
            file_name,
            OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_NONBLOCK
                | OFlag::O_NOCTTY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => {
                return Err(ConfigError::Io(std::io::Error::from(Errno::ENOENT)));
            }
            Err(Errno::ELOOP) => {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to read through symlink {}",
                    path.display()
                )));
            }
            Err(err) => {
                return Err(map_errno(
                    err,
                    &format!("Failed to open {}", path.display()),
                ));
            }
        };

        let st = nix::sys::stat::fstat(&owned_fd)
            .map_err(|err| map_errno(err, &format!("Failed to fstat {}", path.display())))?;
        if !is_regular_mode(mode_bits_u32(st.st_mode)) {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to read non-regular file {}",
                path.display()
            )));
        }
        Ok(fs::File::from(owned_fd))
    }

    /// Reads a regular file via directory-anchored `openat(..., O_NOFOLLOW | O_NOCTTY | O_NONBLOCK | O_CLOEXEC)`
    /// up to `max_bytes` and returns `(bytes, mode_bits)`. Rejects symlinks and non-regular files with `PermissionDenied`.
    pub(crate) fn read_bounded_nofollow_unix_with_limit(
        path: &Path,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Option<u32>), ConfigError> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().ok_or_else(|| {
            ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid config file path {}", path.display()),
            ))
        })?;
        let dir_handle = open_dir_nofollow(parent)?;
        let dir_fd = dir_handle.as_fd();
        let owned_fd = match openat(
            dir_fd,
            file_name,
            OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_NONBLOCK
                | OFlag::O_NOCTTY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => {
                return Err(ConfigError::Io(std::io::Error::from(Errno::ENOENT)));
            }
            Err(Errno::ELOOP) => {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to read through symlink {}",
                    path.display()
                )));
            }
            Err(err) => {
                return Err(map_errno(
                    err,
                    &format!("Failed to open {}", path.display()),
                ));
            }
        };

        let st = nix::sys::stat::fstat(&owned_fd)
            .map_err(|err| map_errno(err, &format!("Failed to fstat {}", path.display())))?;
        if !is_regular_mode(mode_bits_u32(st.st_mode)) {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to read non-regular file {}",
                path.display()
            )));
        }
        if st.st_size > max_bytes.min(i64::MAX as usize) as i64 {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Configuration file {} exceeds maximum allowed size of {} bytes",
                    path.display(),
                    max_bytes
                ),
            )));
        }

        let mut buf = Vec::with_capacity((st.st_size.max(0) as usize).min(max_bytes));
        let mut chunk = [0_u8; 32 * 1024];
        loop {
            match read(&owned_fd, &mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > max_bytes {
                        return Err(ConfigError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "Configuration file {} exceeds maximum allowed size of {} bytes",
                                path.display(),
                                max_bytes
                            ),
                        )));
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(Errno::EINTR) => continue,
                Err(err) => return Err(ConfigError::Io(std::io::Error::from(err))),
            }
        }
        Ok((buf, Some(mode_bits_u32(st.st_mode) & 0o777)))
    }

    /// Shared advisory lock filename placed in `settings_path.parent()` to serialize
    /// concurrent cross-process persistence, backup rotation, restore, and migration writes.
    pub(crate) const SETTINGS_DIR_LOCK_FILENAME: &str = ".ucc-settings.lock";

    /// RAII exclusive advisory lock (`flock(LOCK_EX)`) anchored to a pinned directory fd.
    pub(crate) struct SettingsDirLock {
        _flock: nix::fcntl::Flock<std::fs::File>,
    }

    /// Acquires a blocking exclusive advisory lock on `.ucc-settings.lock` inside `dir_fd`.
    /// Uses `O_CREAT | O_NOFOLLOW | O_CLOEXEC` with `0o600` permissions.
    pub(crate) fn lock_settings_dir(
        dir_fd: BorrowedFd<'_>,
        dir: &Path,
    ) -> Result<SettingsDirLock, ConfigError> {
        let fd = openat(
            dir_fd,
            SETTINGS_DIR_LOCK_FILENAME,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|err| {
            map_errno(
                err,
                &format!("Failed to open settings lockfile in {}", dir.display()),
            )
        })?;
        let file = std::fs::File::from(fd);
        let flock = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive).map_err(
            |(_, err)| {
                map_errno(
                    err,
                    &format!("Failed to acquire advisory lock in {}", dir.display()),
                )
            },
        )?;
        Ok(SettingsDirLock { _flock: flock })
    }

    /// Creates a uniquely-named temporary file in `dir_fd` via `openat`, writes `content`,
    /// applies FD-based permissions (`fchmod`) once, syncs it directly via `fsync`, and returns
    /// an RAII guard for subsequent `renameat` (and optional `linkat`).
    pub(crate) fn write_temp_in_dir<'a>(
        dir_fd: BorrowedFd<'a>,
        temp_name: OsString,
        content: &[u8],
        mode: u32,
        context_dir: &Path,
    ) -> Result<TempFileGuard<'a>, ConfigError> {
        if content.len() > MAX_CONFIG_FILE_BYTES {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Configuration payload ({} bytes) exceeds maximum allowed size of {} bytes",
                    content.len(),
                    MAX_CONFIG_FILE_BYTES
                ),
            )));
        }

        // Create private (0o600) temp file via openat with O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC.
        let owned_fd = openat(
            dir_fd,
            temp_name.as_os_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|err| {
            map_errno(
                err,
                &format!(
                    "Permission denied creating temp file in {}",
                    context_dir.display()
                ),
            )
        })?;
        let guard = TempFileGuard::new(dir_fd, temp_name);

        {
            let mut temp_file = fs::File::from(owned_fd);
            temp_file.write_all(content)?;
            fchmod(&temp_file, u32_to_mode(mode))
                .map_err(|e| ConfigError::Io(std::io::Error::from(e)))?;
            #[cfg(test)]
            if take_unix_io_fault(UnixIoFault::FileSyncEio) {
                return Err(ConfigError::Io(std::io::Error::from(Errno::EIO)));
            }
            loop {
                match fsync(&temp_file) {
                    Ok(()) => break,
                    Err(Errno::EINTR) => continue,
                    Err(e) => return Err(ConfigError::Io(std::io::Error::from(e))),
                }
            }
        }

        Ok(guard)
    }

    /// Creates a directory-anchored hard link to an existing temp file without following symlinks.
    pub(crate) fn link_temp_in_dir<'a>(
        dir_fd: BorrowedFd<'a>,
        src_name: &OsStr,
        dst_name: OsString,
    ) -> Result<TempFileGuard<'a>, Errno> {
        linkat(
            dir_fd,
            src_name,
            dir_fd,
            dst_name.as_os_str(),
            AtFlags::empty(),
        )?;
        Ok(TempFileGuard::new(dir_fd, dst_name))
    }

    /// Updates permissions on a guarded temporary regular file inside `dir_fd`
    /// and syncs its metadata to disk.
    pub(crate) fn chmod_temp_in_dir(
        dir_fd: BorrowedFd<'_>,
        temp_name: &OsStr,
        mode: u32,
        context_dir: &Path,
    ) -> Result<(), ConfigError> {
        let fd = openat(
            dir_fd,
            temp_name,
            OFlag::O_RDONLY
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_NONBLOCK
                | OFlag::O_NOCTTY,
            Mode::empty(),
        )
        .map_err(|err| {
            map_errno(
                err,
                &format!(
                    "opening temporary file for mode update in {}",
                    context_dir.display()
                ),
            )
        })?;
        let st = nix::sys::stat::fstat(&fd).map_err(|err| {
            map_errno(
                err,
                &format!(
                    "inspecting temporary file before mode update in {}",
                    context_dir.display()
                ),
            )
        })?;
        if !is_regular_mode(mode_bits_u32(st.st_mode)) {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to update permissions on non-regular temporary file in {}",
                context_dir.display()
            )));
        }
        fchmod(&fd, u32_to_mode(mode)).map_err(|err| {
            map_errno(
                err,
                &format!(
                    "updating temporary file permissions in {}",
                    context_dir.display()
                ),
            )
        })?;
        loop {
            match fsync(&fd) {
                Ok(()) => break,
                Err(Errno::EINTR) => continue,
                Err(err) => {
                    return Err(map_errno(
                        err,
                        &format!(
                            "syncing temporary file after mode update in {}",
                            context_dir.display()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Atomically renames a guarded temporary file over `dest_name` inside `dir_fd`
    /// and disarms the cleanup guard on success.
    pub(crate) fn rename_temp_in_dir(
        dir_fd: BorrowedFd<'_>,
        guard: &mut TempFileGuard<'_>,
        dest_name: &OsStr,
        context_dir: &Path,
    ) -> Result<(), ConfigError> {
        #[cfg(test)]
        {
            let is_backup_dest = dest_name
                .to_str()
                .is_some_and(|s| s.ends_with(".bak") || s.ends_with(".backup"));
            if !is_backup_dest && take_unix_io_fault(UnixIoFault::RenameTargetEio) {
                return Err(ConfigError::Io(std::io::Error::from(Errno::EIO)));
            }
        }
        renameat(dir_fd, guard.name(), dir_fd, dest_name).map_err(|err| {
            map_errno(
                err,
                &format!("Failed to rename temp file in {}", context_dir.display()),
            )
        })?;
        guard.disarm();
        Ok(())
    }

    /// Creates a uniquely-named temporary file in `dir_fd` via `openat`, writes `content`,
    /// applies FD-based permissions (`fchmod`), syncs it, and atomically renames it over `dest_name`
    /// via `renameat`.
    pub(crate) fn write_temp_and_rename_in_dir(
        dir_fd: BorrowedFd<'_>,
        temp_name: OsString,
        dest_name: &OsStr,
        content: &[u8],
        mode: u32,
        context_dir: &Path,
    ) -> Result<(), ConfigError> {
        let mut guard = write_temp_in_dir(dir_fd, temp_name, content, mode, context_dir)?;
        rename_temp_in_dir(dir_fd, &mut guard, dest_name, context_dir)
    }

    pub(crate) fn sync_dir(dir: &Dir, parent: &Path) -> Result<(), ConfigError> {
        #[cfg(test)]
        if take_unix_io_fault(UnixIoFault::DirSyncEio) {
            let io_err = std::io::Error::from(Errno::EIO);
            tracing::warn!(
                path = %parent.display(),
                error = %io_err,
                "Failed to sync parent directory after atomic config write"
            );
            return Err(ConfigError::DurabilityUncertain {
                path: parent.to_path_buf(),
                source: io_err,
            });
        }
        loop {
            match fsync(dir) {
                Ok(()) => return Ok(()),
                Err(Errno::EINTR) => continue,
                Err(errno @ (Errno::EINVAL | Errno::EOPNOTSUPP | Errno::ENOSYS)) => {
                    let io_err = std::io::Error::from_raw_os_error(errno as i32);
                    tracing::warn!(
                        path = %parent.display(),
                        error = %io_err,
                        "Parent directory fsync unsupported on underlying filesystem; durability uncertain"
                    );
                    return Err(ConfigError::DurabilityUncertain {
                        path: parent.to_path_buf(),
                        source: io_err,
                    });
                }
                Err(err) => {
                    let io_err = std::io::Error::from(err);
                    tracing::warn!(
                        path = %parent.display(),
                        error = %io_err,
                        "Failed to sync parent directory after atomic config write"
                    );
                    return Err(ConfigError::DurabilityUncertain {
                        path: parent.to_path_buf(),
                        source: io_err,
                    });
                }
            }
        }
    }

    pub(crate) fn target_mode_from_stat(existing_mode: Option<u32>, is_root: bool) -> u32 {
        clamp_file_mode(existing_mode, is_root)
    }
}

/// Checks if read-only preview mode is active in the environment.
pub fn is_read_only_preview() -> bool {
    match std::env::var(ENV_READ_ONLY_PREVIEW) {
        Ok(val) => {
            let trimmed = val.trim();
            !trimmed.is_empty()
                && trimmed != "0"
                && !trimmed.eq_ignore_ascii_case("false")
                && !trimmed.eq_ignore_ascii_case("no")
        }
        Err(_) => false,
    }
}

/// Reads up to `max_bytes` from a regular file without following symlinks.
/// Returns `(bytes, optional_unix_mode_bits)`.
pub(crate) fn read_bounded_nofollow_with_limit(
    path: &Path,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<u32>), ConfigError> {
    #[cfg(unix)]
    {
        unix_io::read_bounded_nofollow_unix_with_limit(path, max_bytes)
    }

    #[cfg(not(unix))]
    {
        use std::io::Read as _;
        let file = open_nofollow_read(path)?;
        let meta = file.metadata()?;
        let limit = max_bytes as u64;
        if meta.len() > limit {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Configuration file {} exceeds maximum allowed size of {} bytes",
                    path.display(),
                    limit
                ),
            )));
        }
        let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
        file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
        if buf.len() as u64 > limit {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Configuration file {} exceeds maximum allowed size of {} bytes",
                    path.display(),
                    limit
                ),
            )));
        }
        Ok((buf, None))
    }
}

/// Reads up to `MAX_CONFIG_FILE_BYTES` from a regular file without following symlinks.
/// Returns `(bytes, optional_unix_mode_bits)`.
pub(crate) fn read_bounded_nofollow(path: &Path) -> Result<(Vec<u8>, Option<u32>), ConfigError> {
    read_bounded_nofollow_with_limit(path, MAX_CONFIG_FILE_BYTES)
}

/// Atomically writes content to `target_path`.
///
/// Workflow:
/// 1. Validates `UCC_READ_ONLY_PREVIEW` and `MAX_CONFIG_FILE_BYTES`.
/// 2. Resolves in-directory symlinks safely; rejects broken or escaping symlinks.
/// 3. Ensures parent directory exists and opens it with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
/// 4. Inspects target via `fstatat(..., AT_SYMLINK_NOFOLLOW)` and clamps mode to `0o644` (root) / `0o600` (user).
/// 5. Writes content to a uniquely-named hidden temporary file via `openat(..., O_NOFOLLOW)`,
///    applies FD-based permissions (`fchmod`), and syncs the FD (`nix::unistd::fsync` with `EINTR`
///    retry on Unix; `flush()` + `sync_all()` on non-Unix).
/// 6. If `target_path` already exists, atomically rotates `.bak` and `.backup` copies (using
///    `linkat` + `renameat` with `openat`/`renameat` fallback on Unix).
/// 7. Atomically replaces `target_path` using `renameat`.
/// 8. Syncs the parent directory once; all non-`EINTR` parent-directory `fsync` failures (including `EINVAL`/`EOPNOTSUPP`/`ENOSYS` on filesystems that don't support directory fsync) are logged via `tracing::warn!` and returned as `ConfigError::DurabilityUncertain`.
pub fn write_atomic(target_path: impl AsRef<Path>, content: &[u8]) -> Result<(), ConfigError> {
    write_atomic_with_gate(target_path, content, || true).map(|_| ())
}

/// Atomically writes content to `target_path`, invoking `commit_gate` after the temporary
/// file is staged and synced and before backups are rotated or `target_path` is replaced.
///
/// If `commit_gate()` returns `false`, the staged temporary file is unlinked without modifying
/// `target_path` or its backups, and `Ok(false)` is returned.
pub fn write_atomic_with_gate(
    target_path: impl AsRef<Path>,
    content: &[u8],
    commit_gate: impl FnOnce() -> bool,
) -> Result<bool, ConfigError> {
    write_atomic_with_gate_inner(target_path.as_ref(), content, commit_gate, true)
}

/// Atomically writes content to `target_path` without following any symlink or reparse-point
/// target (including in-directory symlinks), matching `read_bounded_nofollow` semantics for
/// `ConfigManager::save*` / `load*` symmetry.
pub(crate) fn write_atomic_with_gate_nofollow(
    target_path: impl AsRef<Path>,
    content: &[u8],
    commit_gate: impl FnOnce() -> bool,
) -> Result<bool, ConfigError> {
    write_atomic_with_gate_inner(target_path.as_ref(), content, commit_gate, false)
}

fn write_atomic_with_gate_inner(
    raw_target: &Path,
    content: &[u8],
    commit_gate: impl FnOnce() -> bool,
    allow_in_dir_symlink: bool,
) -> Result<bool, ConfigError> {
    // 1. Guard against writes during read-only preview mode
    if is_read_only_preview() {
        return Err(ConfigError::ReadOnlyPreview);
    }

    // Guard against oversized payloads
    if content.len() > MAX_CONFIG_FILE_BYTES {
        return Err(ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "Configuration payload ({} bytes) exceeds maximum allowed size of {} bytes",
                content.len(),
                MAX_CONFIG_FILE_BYTES
            ),
        )));
    }

    // When `allow_in_dir_symlink` is enabled (`write_atomic` / `write_atomic_with_gate`),
    // resolve symlink targets only when they resolve to an existing file inside the same
    // configuration directory; reject broken, escaping, or reparse-point-parent symlinks (`P0-08`).
    // When `allow_in_dir_symlink` is disabled (`ConfigManager::save*`), reject all symlink and
    // reparse-point targets so `save()` and `load()` enforce symmetric no-follow semantics.
    let resolved_storage: PathBuf;
    #[cfg(unix)]
    let mut preopened_dir: Option<nix::dir::Dir> = None;
    let target_path = match fs::symlink_metadata(raw_target) {
        Ok(meta) if is_reparse_point_or_symlink(&meta) => {
            if !allow_in_dir_symlink {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to write through symlink/reparse-point target {}",
                    raw_target.display()
                )));
            }
            let raw_parent = raw_target
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            #[cfg(not(unix))]
            verify_ancestors_no_reparse(raw_parent)?;
            #[cfg(unix)]
            {
                use std::os::fd::AsFd;
                use std::os::unix::ffi::OsStrExt;
                let dir_handle = unix_io::open_dir_nofollow(raw_parent)?;
                let dir_fd = dir_handle.as_fd();
                let mut cur_name = raw_target
                    .file_name()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ConfigError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("Invalid config file path {}", raw_target.display()),
                        ))
                    })?
                    .to_os_string();
                let mut resolved = false;
                for _ in 0..8 {
                    match nix::fcntl::readlinkat(dir_fd, cur_name.as_os_str()) {
                        Ok(link_target) => {
                            let bytes = link_target.as_bytes();
                            if bytes.is_empty()
                                || bytes.contains(&b'/')
                                || bytes == b"."
                                || bytes == b".."
                            {
                                return Err(ConfigError::PermissionDenied(format!(
                                    "Refusing to write through symlink {} escaping directory {}",
                                    raw_target.display(),
                                    raw_parent.display()
                                )));
                            }
                            cur_name = link_target;
                        }
                        Err(nix::errno::Errno::EINVAL) => {
                            resolved = true;
                            break;
                        }
                        Err(nix::errno::Errno::ENOENT) => {
                            return Err(ConfigError::PermissionDenied(format!(
                                "Refusing to write through broken symlink {}",
                                raw_target.display()
                            )));
                        }
                        Err(err) => {
                            return Err(unix_io::map_errno(
                                err,
                                &format!(
                                    "Refusing to write through symlink {}",
                                    raw_target.display()
                                ),
                            ));
                        }
                    }
                }
                if !resolved {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to write through deeply chained symlink {}",
                        raw_target.display()
                    )));
                }
                if unix_io::stat_regular_in_dir(dir_fd, cur_name.as_os_str(), raw_target)?.is_none()
                {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to write through broken symlink {}",
                        raw_target.display()
                    )));
                }
                resolved_storage = raw_parent.join(&cur_name);
                preopened_dir = Some(dir_handle);
                resolved_storage.as_path()
            }
            #[cfg(not(unix))]
            {
                if fs::symlink_metadata(raw_parent)
                    .map(|pmeta| is_reparse_point_or_symlink(&pmeta))
                    .unwrap_or(false)
                {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to write through symlink/reparse-point parent directory {}",
                        raw_parent.display()
                    )));
                }
                let canonical = fs::canonicalize(raw_target).map_err(|_| {
                    ConfigError::PermissionDenied(format!(
                        "Refusing to write through broken symlink {}",
                        raw_target.display()
                    ))
                })?;
                let canon_parent = fs::canonicalize(raw_parent).map_err(|_| {
                    ConfigError::PermissionDenied(format!(
                        "Refusing to write through symlink with unresolvable parent {}",
                        raw_target.display()
                    ))
                })?;
                if canonical.parent() != Some(canon_parent.as_path()) || canonical == canon_parent {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to write through symlink {} escaping directory {}",
                        raw_target.display(),
                        canon_parent.display()
                    )));
                }
                resolved_storage = canonical;
                resolved_storage.as_path()
            }
        }
        _ => raw_target,
    };

    let file_name = target_path
        .file_name()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid config file path {}", target_path.display()),
            ))
        })?;

    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    // 2. Ensure parent directory exists (rejecting `..`, symlink/reparse-point ancestors, and parents)
    verify_ancestors_no_reparse(parent)?;
    match fs::symlink_metadata(parent) {
        Ok(meta) if is_reparse_point_or_symlink(&meta) => {
            return Err(ConfigError::PermissionDenied(format!(
                "Refusing to write inside symlink/reparse-point parent directory {}",
                parent.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mode = 0o700;
            create_dir_all_no_reparse(parent, mode)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(ConfigError::PermissionDenied(format!(
                "Cannot inspect configuration directory {}: {}",
                parent.display(),
                e
            )));
        }
        Err(e) => return Err(ConfigError::Io(e)),
    }

    #[cfg(unix)]
    {
        use std::os::fd::AsFd;

        // Reuse fd-anchored parent directory when resolved from an in-dir symlink,
        // otherwise open parent directory with O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC.
        let dir_handle = match preopened_dir.take() {
            Some(d) => d,
            None => unix_io::open_dir_nofollow(parent)?,
        };
        let dir_fd = dir_handle.as_fd();

        // 3. Permission verification: check effective UID/GID writability on the pinned directory fd
        unix_io::check_dir_writable(dir_fd, parent)?;

        // Acquire cross-process advisory lock across stat, stage, backup rotation, rename, and fsync.
        let _settings_lock = unix_io::lock_settings_dir(dir_fd, parent)?;

        let is_root = is_root_euid();

        // Inspect existing target via fstatat without following symlinks (TOCTOU safe)
        let existing_mode = unix_io::stat_regular_in_dir(dir_fd, file_name, target_path)?;
        if !is_root {
            if let Some(m) = existing_mode {
                if (m & 0o222) == 0 {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Target file {} is read-only",
                        target_path.display()
                    )));
                }
            }
        }

        let target_mode = unix_io::target_mode_from_stat(existing_mode, is_root);

        // 4. Stage, fchmod, and fsync the new target temp file BEFORE rotating backups so an
        // ENOSPC or I/O failure while writing the new payload never clobbers healthy .bak/.backup.
        let (pid, seq, nanos) = next_temp_id();
        let temp_name = bounded_temp_name(file_name, &format!(".tmp.{pid}.{seq}.{nanos}"));
        let mut target_temp_guard =
            unix_io::write_temp_in_dir(dir_fd, temp_name, content, target_mode, parent)?;

        if !commit_gate() {
            return Ok(false);
        }

        // R20-R1-02: Re-stat target after commit_gate() so concurrent creation, replacement
        // (e.g. symlink), or chmod(0444) before the gate is caught before backup rotation/rename.
        let existing_mode = unix_io::stat_regular_in_dir(dir_fd, file_name, target_path)?;
        if !is_root {
            if let Some(m) = existing_mode {
                if (m & 0o222) == 0 {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Target file {} is read-only",
                        target_path.display()
                    )));
                }
            }
        }
        let post_gate_mode = unix_io::target_mode_from_stat(existing_mode, is_root);
        let target_mode = if post_gate_mode != target_mode {
            unix_io::chmod_temp_in_dir(dir_fd, target_temp_guard.name(), post_gate_mode, parent)?;
            post_gate_mode
        } else {
            target_mode
        };

        // 5. Rotate backup of existing target file (both canonical .bak and legacy .backup)
        if existing_mode.is_some() {
            let existing_bytes = match unix_io::read_bounded_in_dir(dir_fd, file_name, target_path)
            {
                Ok(bytes) => bytes,
                Err(ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::warn!(
                        path = %target_path.display(),
                        error = %err,
                        "Existing target exceeds maximum config size; skipping backup rotation"
                    );
                    None
                }
                Err(err) => return Err(err),
            };
            if let Some(target_bytes) = existing_bytes {
                let target_is_valid = std::str::from_utf8(&target_bytes)
                    .map(crate::manager::is_valid_settings_content_v1_or_v2)
                    .unwrap_or(false);

                let bak_name = append_os_suffix(file_name, ".bak");
                let backup_name = append_os_suffix(file_name, ".backup");

                let rotate_backup = |dest_name: &OsStr| -> Result<(), ConfigError> {
                    let (b_pid, b_seq, b_nanos) = next_temp_id();
                    let bak_tmp = bounded_temp_name(
                        dest_name,
                        &format!(".bak.tmp.{b_pid}.{b_seq}.{b_nanos}"),
                    );
                    unix_io::write_temp_and_rename_in_dir(
                        dir_fd,
                        bak_tmp,
                        dest_name,
                        &target_bytes,
                        target_mode,
                        parent,
                    )
                };

                if target_is_valid {
                    let (b_pid, b_seq, b_nanos) = next_temp_id();
                    let bak_tmp = bounded_temp_name(
                        &bak_name,
                        &format!(".bak.tmp.{b_pid}.{b_seq}.{b_nanos}"),
                    );

                    let mut bak_guard = unix_io::write_temp_in_dir(
                        dir_fd,
                        bak_tmp,
                        &target_bytes,
                        target_mode,
                        parent,
                    )?;

                    let (b2_pid, b2_seq, b2_nanos) = next_temp_id();
                    let backup_tmp = bounded_temp_name(
                        &backup_name,
                        &format!(".bak.tmp.{b2_pid}.{b2_seq}.{b2_nanos}"),
                    );

                    match unix_io::link_temp_in_dir(dir_fd, bak_guard.name(), backup_tmp) {
                        Ok(mut backup_guard) => {
                            unix_io::rename_temp_in_dir(dir_fd, &mut bak_guard, &bak_name, parent)?;
                            if let Err(err) = unix_io::rename_temp_in_dir(
                                dir_fd,
                                &mut backup_guard,
                                &backup_name,
                                parent,
                            ) {
                                tracing::warn!(
                                    path = %append_suffix(target_path, ".backup").display(),
                                    error = %err,
                                    "Failed to rotate legacy .backup copy"
                                );
                            }
                        }
                        Err(
                            nix::errno::Errno::EXDEV
                            | nix::errno::Errno::EPERM
                            | nix::errno::Errno::EOPNOTSUPP,
                        ) => {
                            unix_io::rename_temp_in_dir(dir_fd, &mut bak_guard, &bak_name, parent)?;
                            if let Err(err) = rotate_backup(&backup_name) {
                                tracing::warn!(
                                    path = %append_suffix(target_path, ".backup").display(),
                                    error = %err,
                                    "Failed to rotate legacy .backup copy"
                                );
                            }
                        }
                        Err(err) => {
                            unix_io::rename_temp_in_dir(dir_fd, &mut bak_guard, &bak_name, parent)?;
                            tracing::warn!(
                                path = %append_suffix(target_path, ".backup").display(),
                                error = %std::io::Error::from(err),
                                "Failed to rotate legacy .backup copy"
                            );
                        }
                    }
                } else {
                    // Target is corrupted or domain-invalid: do NOT overwrite valid existing backups!
                    let bak_path = append_suffix(target_path, ".bak");
                    let backup_path = append_suffix(target_path, ".backup");
                    let has_valid_backup = [(&bak_name, &bak_path), (&backup_name, &backup_path)]
                        .iter()
                        .any(|(name, full_path)| {
                            unix_io::read_bounded_in_dir(dir_fd, name, full_path)
                                .ok()
                                .flatten()
                                .and_then(|b| String::from_utf8(b).ok())
                                .map(|s| crate::manager::is_valid_settings_content_v1_or_v2(&s))
                                .unwrap_or(false)
                        });
                    if !has_valid_backup {
                        if let Err(err) = rotate_backup(&bak_name) {
                            tracing::warn!(
                                path = %bak_path.display(),
                                error = %err,
                                "Failed to write fallback .bak copy"
                            );
                        }
                    }
                }
            }
        }

        // 6. Atomically rename the pre-staged, fsynced temp file over the target
        unix_io::rename_temp_in_dir(dir_fd, &mut target_temp_guard, file_name, parent)?;

        // 7. Ensure directory durability and propagate any fsync uncertainty to callers (#72)
        unix_io::sync_dir(&dir_handle, parent)?;
        Ok(true)
    }

    #[cfg(not(unix))]
    {
        // TOCTOU limitation: non-Unix/Windows targets lack handle-relative `NtCreateFile` under
        // `#![forbid(unsafe_code)]`, so `verify_ancestors_no_reparse` / `symlink_metadata`
        // followed by path-based `OpenOptions::open` / `fs::rename` leaves an
        // ancestor-directory-swap TOCTOU window between check and use.
        use std::io::{Read as _, Write as _};

        check_parent_and_target_non_unix(parent, target_path, "write")?;

        let (pid, seq, nanos) = next_temp_id();
        let temp_name = bounded_temp_name(file_name, &format!(".tmp.{pid}.{seq}.{nanos}"));
        let temp_path = parent.join(temp_name);

        let mut temp_guard = {
            let open_res = {
                #[cfg(windows)]
                {
                    windows_io::open_temp_write_through(&temp_path)
                }
                #[cfg(not(windows))]
                {
                    let mut opts = fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    opts.open(&temp_path)
                }
            };
            let temp_file = open_res.map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    ConfigError::PermissionDenied(format!(
                        "Permission denied writing temp file {}: {}",
                        temp_path.display(),
                        e
                    ))
                } else {
                    ConfigError::Io(e)
                }
            })?;
            let guard = TempFileGuard::new(temp_path.clone());
            {
                let mut temp_file = temp_file;
                temp_file.write_all(content)?;
                temp_file.flush()?;
                temp_file.sync_all()?;
            }
            guard
        };

        if !commit_gate() {
            return Ok(false);
        }

        check_parent_and_target_non_unix(parent, target_path, "write")?;

        let rotate_backup = |src_content: &[u8], dest_path: &Path| -> Result<(), std::io::Error> {
            match fs::symlink_metadata(dest_path) {
                Ok(dest_meta)
                    if is_reparse_point_or_symlink(&dest_meta) || !dest_meta.is_file() =>
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "Refusing to overwrite non-regular or reparse-point backup {}",
                            dest_path.display()
                        ),
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let bak_parent = dest_path.parent().unwrap_or_else(|| Path::new("."));
            let (b_pid, b_seq, b_nanos) = next_temp_id();
            let bak_tmp_name = bounded_temp_name(
                dest_path.file_name().unwrap_or_default(),
                &format!(".bak.tmp.{b_pid}.{b_seq}.{b_nanos}"),
            );
            let bak_tmp_path = bak_parent.join(bak_tmp_name);
            let mut bak_guard = {
                let open_res = {
                    #[cfg(windows)]
                    {
                        windows_io::open_temp_write_through(&bak_tmp_path)
                    }
                    #[cfg(not(windows))]
                    {
                        let mut opts = fs::OpenOptions::new();
                        opts.write(true).create_new(true);
                        opts.open(&bak_tmp_path)
                    }
                };
                let f = open_res?;
                let guard = TempFileGuard::new(bak_tmp_path.clone());
                {
                    let mut f = f;
                    f.write_all(src_content)?;
                    f.flush()?;
                    f.sync_all()?;
                }
                guard
            };
            fs::rename(bak_guard.path(), dest_path)?;
            bak_guard.disarm();
            Ok(())
        };

        match open_nofollow_read(target_path) {
            Ok(f) => {
                let meta = f.metadata().map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        ConfigError::PermissionDenied(format!(
                            "Permission denied inspecting {}: {e}",
                            target_path.display()
                        ))
                    } else {
                        ConfigError::Io(e)
                    }
                })?;
                if is_reparse_point_or_symlink(&meta) {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Refusing to write symlink/reparse-point target {}",
                        target_path.display()
                    )));
                }
                let is_regular = meta.is_file();
                let mut target_bytes = Vec::new();
                let target_oversized = if is_regular {
                    if meta.len() > MAX_CONFIG_FILE_BYTES as u64 {
                        true
                    } else {
                        target_bytes.reserve((meta.len() as usize).min(MAX_CONFIG_FILE_BYTES));
                        f.take((MAX_CONFIG_FILE_BYTES + 1) as u64)
                            .read_to_end(&mut target_bytes)?;
                        target_bytes.len() > MAX_CONFIG_FILE_BYTES
                    }
                } else {
                    false
                };
                if target_oversized {
                    tracing::warn!(
                        path = %target_path.display(),
                        max_bytes = MAX_CONFIG_FILE_BYTES,
                        "Existing target exceeds maximum config size; skipping backup rotation"
                    );
                } else if is_regular {
                    let target_is_valid = std::str::from_utf8(&target_bytes)
                        .map(crate::manager::is_valid_settings_content_v1_or_v2)
                        .unwrap_or(false);
                    let bak_path = append_suffix(target_path, ".bak");
                    let backup_path = append_suffix(target_path, ".backup");
                    if target_is_valid {
                        rotate_backup(&target_bytes, &bak_path).map_err(|e| {
                            if e.kind() == std::io::ErrorKind::PermissionDenied {
                                ConfigError::PermissionDenied(format!(
                                    "Permission denied rotating backup {}: {e}",
                                    bak_path.display()
                                ))
                            } else {
                                ConfigError::Io(e)
                            }
                        })?;
                        if let Err(err) = rotate_backup(&target_bytes, &backup_path) {
                            tracing::warn!(
                                path = %backup_path.display(),
                                error = %err,
                                "Failed to rotate legacy .backup copy"
                            );
                        }
                    } else {
                        let has_valid_backup = [&bak_path, &backup_path].iter().any(|p| {
                            let Ok(lmeta) = fs::symlink_metadata(p) else {
                                return false;
                            };
                            if is_reparse_point_or_symlink(&lmeta)
                                || !lmeta.file_type().is_file()
                                || lmeta.len() > MAX_CONFIG_FILE_BYTES as u64
                            {
                                return false;
                            }
                            let Ok(f) = open_nofollow_read(p) else {
                                return false;
                            };
                            let Ok(meta) = f.metadata() else {
                                return false;
                            };
                            if !meta.is_file()
                                || is_reparse_point_or_symlink(&meta)
                                || meta.len() > MAX_CONFIG_FILE_BYTES as u64
                            {
                                return false;
                            }
                            let mut buf = Vec::with_capacity(
                                (meta.len() as usize).min(MAX_CONFIG_FILE_BYTES),
                            );
                            if f.take((MAX_CONFIG_FILE_BYTES + 1) as u64)
                                .read_to_end(&mut buf)
                                .is_err()
                                || buf.len() > MAX_CONFIG_FILE_BYTES
                            {
                                return false;
                            }
                            std::str::from_utf8(&buf)
                                .map(crate::manager::is_valid_settings_content_v1_or_v2)
                                .unwrap_or(false)
                        });
                        if !has_valid_backup {
                            if let Err(err) = rotate_backup(&target_bytes, &bak_path) {
                                tracing::warn!(
                                    path = %bak_path.display(),
                                    error = %err,
                                    "Failed to write fallback .bak copy"
                                );
                            }
                        }
                    }
                }
            }
            Err(ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        check_parent_and_target_non_unix(parent, target_path, "write")?;
        let replace_res = {
            #[cfg(windows)]
            {
                windows_io::replace_file(temp_guard.path(), target_path)
            }
            #[cfg(not(windows))]
            {
                fs::rename(temp_guard.path(), target_path)
            }
        };
        replace_res.map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                ConfigError::PermissionDenied(format!(
                    "Permission denied replacing {}: {e}",
                    target_path.display()
                ))
            } else {
                ConfigError::Io(e)
            }
        })?;
        temp_guard.disarm();
        #[cfg(windows)]
        {
            windows_io::sync_parent_dir(parent)?;
            Ok(true)
        }
        #[cfg(not(windows))]
        {
            Err(ConfigError::DurabilityUncertain {
                path: parent.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "parent directory durability cannot be verified on this target",
                ),
            })
        }
    }
}

/// Atomically writes restored backup content to `target_path` without overwriting backups,
/// rejecting symlink targets and enforcing clamped permissions (`0o644` root / `0o600` user).
pub(crate) fn write_atomic_restore(
    target_path: &Path,
    content: &[u8],
    fallback_mode: Option<u32>,
) -> Result<(), ConfigError> {
    if is_read_only_preview() {
        return Err(ConfigError::ReadOnlyPreview);
    }
    if content.len() > MAX_CONFIG_FILE_BYTES {
        return Err(ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "Restored payload ({} bytes) exceeds maximum allowed size of {} bytes",
                content.len(),
                MAX_CONFIG_FILE_BYTES
            ),
        )));
    }

    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target_path
        .file_name()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid config file path {}", target_path.display()),
            ))
        })?;

    #[cfg(unix)]
    {
        use std::os::fd::AsFd;

        let dir_handle = unix_io::open_dir_nofollow(parent)?;
        let dir_fd = dir_handle.as_fd();

        // Acquire cross-process advisory lock across restore stat, rename, and fsync.
        let _settings_lock = unix_io::lock_settings_dir(dir_fd, parent)?;

        // Reject symlink targets via fstatat(..., AT_SYMLINK_NOFOLLOW)
        let existing_mode = unix_io::stat_regular_in_dir(dir_fd, file_name, target_path)?;
        let is_root = is_root_euid();
        if !is_root {
            if let Some(m) = existing_mode {
                if (m & 0o222) == 0 {
                    return Err(ConfigError::PermissionDenied(format!(
                        "Target file {} is read-only",
                        target_path.display()
                    )));
                }
            }
        }
        let mode = unix_io::target_mode_from_stat(existing_mode.or(fallback_mode), is_root);

        let (pid, seq, nanos) = next_temp_id();
        let temp_name = bounded_temp_name(file_name, &format!(".tmp_restore.{pid}.{seq}.{nanos}"));

        unix_io::write_temp_and_rename_in_dir(dir_fd, temp_name, file_name, content, mode, parent)?;
        unix_io::sync_dir(&dir_handle, parent)?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        // TOCTOU limitation: non-Unix/Windows targets lack handle-relative `NtCreateFile` under
        // `#![forbid(unsafe_code)]`, so `verify_ancestors_no_reparse` / `symlink_metadata`
        // followed by path-based `OpenOptions::open` / `fs::rename` leaves an
        // ancestor-directory-swap TOCTOU window between check and use.
        use std::io::Write as _;
        let _ = fallback_mode;
        let map_io_err = |e: std::io::Error, ctx: &str| -> ConfigError {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                ConfigError::PermissionDenied(format!("{ctx}: {e}"))
            } else {
                ConfigError::Io(e)
            }
        };
        let check_parent_and_target = |parent: &Path,
                                       target_path: &Path|
         -> Result<(), ConfigError> {
            check_parent_and_target_non_unix(parent, target_path, "restore backup")?;
            match open_nofollow_read(target_path) {
                Ok(f) => {
                    let meta = f.metadata().map_err(|e| {
                        map_io_err(
                            e,
                            &format!("Permission denied inspecting {}", target_path.display()),
                        )
                    })?;
                    if is_reparse_point_or_symlink(&meta) || !meta.is_file() {
                        return Err(ConfigError::PermissionDenied(format!(
                                "Refusing to restore backup over non-regular or reparse-point target {}",
                                target_path.display()
                            )));
                    }
                    if meta.permissions().readonly() {
                        return Err(ConfigError::PermissionDenied(format!(
                            "Target file {} is read-only",
                            target_path.display()
                        )));
                    }
                }
                Err(ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            Ok(())
        };
        check_parent_and_target(parent, target_path)?;
        let (pid, seq, nanos) = next_temp_id();
        let temp_name = bounded_temp_name(file_name, &format!(".tmp_restore.{pid}.{seq}.{nanos}"));
        let temp_path = parent.join(temp_name);
        let mut guard = {
            let open_res = {
                #[cfg(windows)]
                {
                    windows_io::open_temp_write_through(&temp_path)
                }
                #[cfg(not(windows))]
                {
                    let mut opts = fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    opts.open(&temp_path)
                }
            };
            let temp_file = open_res.map_err(|e| {
                map_io_err(
                    e,
                    &format!("Permission denied creating {}", temp_path.display()),
                )
            })?;
            let guard = TempFileGuard::new(temp_path.clone());
            {
                let mut temp_file = temp_file;
                temp_file.write_all(content)?;
                temp_file.flush()?;
                temp_file.sync_all()?;
            }
            guard
        };
        check_parent_and_target(parent, target_path)?;
        let replace_res = {
            #[cfg(windows)]
            {
                windows_io::replace_file(guard.path(), target_path)
            }
            #[cfg(not(windows))]
            {
                fs::rename(guard.path(), target_path)
            }
        };
        replace_res.map_err(|e| {
            map_io_err(
                e,
                &format!("Permission denied replacing {}", target_path.display()),
            )
        })?;
        guard.disarm();
        #[cfg(windows)]
        {
            windows_io::sync_parent_dir(parent)?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err(ConfigError::DurabilityUncertain {
                path: parent.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "parent directory durability cannot be verified on this target",
                ),
            })
        }
    }
}

/// Extracts the creator PID from a temporary file name (`.*.tmp.<pid>.*` or `.*.tmp_restore.<pid>.*`).
fn extract_temp_pid(name: &str) -> Option<u32> {
    let rest = name
        .rsplit_once(".tmp_restore.")
        .map(|(_, r)| r)
        .or_else(|| name.rsplit_once(".tmp.").map(|(_, r)| r))?;
    let pid_str = rest.split('.').next()?;
    let pid = pid_str.parse::<u32>().ok()?;
    if pid == 0 {
        None
    } else {
        Some(pid)
    }
}

/// Checks whether a process with `pid` is currently alive.
#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return true;
    };
    if raw_pid <= 0 {
        return true;
    }
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw_pid), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::EPERM) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => true,
    }
}

#[cfg(not(unix))]
fn is_pid_alive(pid: u32) -> bool {
    pid == std::process::id()
}

/// Scans `dir` for orphaned temporary files (`.*.tmp.*` or `.*.tmp_restore.*`)
/// left from interrupted writes, restores, or crashes, and removes them.
///
/// Skips symlinks, non-regular entries, and temporary files belonging to live PIDs.
/// Returns the number of removed temporary files.
pub fn cleanup_temp_files(dir: impl AsRef<Path>) -> Result<usize, std::io::Error> {
    if is_read_only_preview() {
        return Ok(0);
    }
    let dir = dir.as_ref();
    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(_) => return Ok(0),
    };
    if is_reparse_point_or_symlink(&dir_meta) || !dir_meta.file_type().is_dir() {
        return Ok(0);
    }

    #[cfg(unix)]
    {
        use nix::fcntl::AtFlags;
        use nix::sys::stat::fstatat;
        use nix::unistd::{unlinkat, UnlinkatFlags};
        use std::ffi::OsStr;
        use std::os::fd::AsFd;
        use std::os::unix::ffi::OsStrExt;

        if verify_ancestors_no_reparse(dir).is_err() {
            return Ok(0);
        }
        let mut dir_handle = match unix_io::open_dir_nofollow(dir) {
            Ok(d) => d,
            Err(_) => return Ok(0),
        };

        let mut count = 0;
        let mut candidates: Vec<OsString> = Vec::new();
        for entry in dir_handle.iter() {
            let Ok(entry) = entry else {
                continue;
            };
            let name_bytes = entry.file_name().to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            let name = OsStr::from_bytes(name_bytes);
            let name_str = name.to_string_lossy();
            if !(name_str.starts_with('.')
                && (name_str.contains(".tmp.") || name_str.contains(".tmp_restore.")))
            {
                continue;
            }
            let Some(pid) = extract_temp_pid(&name_str) else {
                continue;
            };
            if is_pid_alive(pid) {
                continue;
            }
            candidates.push(name.to_os_string());
        }
        let dir_fd = dir_handle.as_fd();
        for name in candidates {
            // Never follow symlinks and never remove non-regular entries.
            match fstatat(dir_fd, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(st) if unix_io::is_regular_mode(unix_io::mode_bits_u32(st.st_mode)) => {
                    if unlinkat(dir_fd, name.as_os_str(), UnlinkatFlags::NoRemoveDir).is_ok() {
                        count += 1;
                    }
                }
                _ => continue,
            }
        }
        Ok(count)
    }

    #[cfg(not(unix))]
    {
        if verify_ancestors_no_reparse(dir).is_err() {
            return Ok(0);
        }
        let mut count = 0;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !(name_str.starts_with('.')
                && (name_str.contains(".tmp.") || name_str.contains(".tmp_restore.")))
            {
                continue;
            }
            let entry_path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if is_reparse_point_or_symlink(&meta) || !meta.file_type().is_file() {
                continue;
            }
            let Some(pid) = extract_temp_pid(&name_str) else {
                continue;
            };
            if is_pid_alive(pid) {
                continue;
            }
            const FOREIGN_PID_GRACE: std::time::Duration = std::time::Duration::from_secs(300);
            let is_stale = meta
                .modified()
                .ok()
                .and_then(|mtime| {
                    #[allow(clippy::disallowed_methods)] // stale temp-file wall-clock age check
                    std::time::SystemTime::now().duration_since(mtime).ok()
                })
                .map(|age| age >= FOREIGN_PID_GRACE)
                .unwrap_or(false);
            if !is_stale {
                continue;
            }
            if fs::remove_file(&entry_path).is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }
}

/// Atomically writes `data` to `dest` using a directory-anchored `O_NOFOLLOW | O_DIRECTORY |
/// O_CLOEXEC` parent file descriptor (`openat` + `renameat` + parent `fsync` on Unix) so
/// path-based symlink swaps cannot race between creation and rename.
pub fn atomic_write_bytes_nofollow(
    dest: &Path,
    data: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    atomic_write_bytes_nofollow_with_limit(dest, data, mode, MAX_CONFIG_FILE_BYTES)
}

/// Like [`atomic_write_bytes_nofollow`], with an explicit maximum payload size in bytes
/// (e.g., for installing compiled runtime binaries via `xtask`).
pub fn atomic_write_bytes_nofollow_with_limit(
    dest: &Path,
    data: &[u8],
    mode: Option<u32>,
    max_bytes: usize,
) -> std::io::Result<()> {
    atomic_write_bytes_nofollow_impl(dest, data, mode, max_bytes, true)
}

/// Like [`atomic_write_bytes_nofollow`], for callers that already hold `.ucc-settings.lock`
/// on `dest.parent()` (e.g. `migrate_v1_to_v2` holding `MigrationLock`) to avoid self-deadlock.
pub(crate) fn atomic_write_bytes_nofollow_unlocked(
    dest: &Path,
    data: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    atomic_write_bytes_nofollow_impl(dest, data, mode, MAX_CONFIG_FILE_BYTES, false)
}

fn atomic_write_bytes_nofollow_impl(
    dest: &Path,
    data: &[u8],
    mode: Option<u32>,
    max_bytes: usize,
    #[cfg_attr(not(unix), allow(unused_variables))] acquire_lock: bool,
) -> std::io::Result<()> {
    if is_read_only_preview() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            ConfigError::ReadOnlyPreview.to_string(),
        ));
    }
    if data.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Payload ({} bytes) exceeds max {max_bytes}", data.len()),
        ));
    }
    let map_cfg_err = |e: ConfigError| match e {
        ConfigError::Io(io_err) => io_err,
        other => std::io::Error::new(std::io::ErrorKind::PermissionDenied, other.to_string()),
    };
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir_mode = if mode.is_some_and(|m| (m & 0o055) != 0) {
        0o755
    } else {
        0o700
    };
    if parent != Path::new(".") {
        create_dir_all_no_reparse(parent, dir_mode).map_err(map_cfg_err)?;
    }
    #[cfg(unix)]
    {
        use nix::fcntl::{openat, renameat, OFlag};
        use nix::sys::stat::Mode;
        use nix::unistd::{unlinkat, UnlinkatFlags};
        use std::os::fd::AsFd;
        use std::os::unix::fs::PermissionsExt as _;

        let dest_name = dest.file_name().filter(|n| !n.is_empty()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid destination file path {}", dest.display()),
            )
        })?;
        let dir_handle = unix_io::open_dir_nofollow(parent).map_err(map_cfg_err)?;
        let dir_fd = dir_handle.as_fd();
        let _settings_lock = acquire_lock
            .then(|| unix_io::lock_settings_dir(dir_fd, parent))
            .transpose()
            .map_err(map_cfg_err)?;
        let existing_mode =
            unix_io::stat_regular_in_dir(dir_fd, dest_name, dest).map_err(map_cfg_err)?;
        if !is_root_euid() && existing_mode.is_some_and(|m| (m & 0o222) == 0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Target file {} is read-only", dest.display()),
            ));
        }
        let effective_mode = mode.or_else(|| existing_mode.map(|m| m & 0o777));
        let create_flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let create_mode = Mode::from_bits_truncate(effective_mode.unwrap_or(0o600));

        let mut tmp_name = OsString::new();
        let mut file_opt = None;
        let mut last_err = None;
        for attempt in 0u64..16 {
            #[allow(clippy::disallowed_methods)] // unique temp filename entropy
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = bounded_temp_name(
                dest_name,
                &format!(".tmp.{}.{attempt}.{nanos:x}", std::process::id()),
            );
            match openat(dir_fd, candidate.as_os_str(), create_flags, create_mode) {
                Ok(owned_fd) => {
                    tmp_name = candidate;
                    file_opt = Some(fs::File::from(owned_fd));
                    break;
                }
                Err(nix::errno::Errno::EEXIST) => {
                    last_err = Some(std::io::Error::from_raw_os_error(
                        nix::errno::Errno::EEXIST as i32,
                    ));
                }
                Err(errno) => return Err(std::io::Error::from_raw_os_error(errno as i32)),
            }
        }
        let mut file = file_opt.ok_or_else(|| {
            last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::AlreadyExists, "temp file collision")
            })
        })?;
        use std::io::Write as _;
        let write_res = file.write_all(data).and_then(|()| {
            if let Some(m) = effective_mode {
                file.set_permissions(fs::Permissions::from_mode(m & 0o777))?;
            }
            file.sync_all()
        });
        drop(file);
        if let Err(e) = write_res {
            let _ = unlinkat(dir_fd, tmp_name.as_os_str(), UnlinkatFlags::NoRemoveDir);
            return Err(e);
        }
        if let Err(errno) = renameat(dir_fd, tmp_name.as_os_str(), dir_fd, dest_name) {
            let _ = unlinkat(dir_fd, tmp_name.as_os_str(), UnlinkatFlags::NoRemoveDir);
            return Err(std::io::Error::from_raw_os_error(errno as i32));
        }
        unix_io::sync_dir(&dir_handle, parent).map_err(|e| match e {
            ConfigError::Io(io_err) => io_err,
            other => std::io::Error::other(other.to_string()),
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::Write as _;

        let check_parent_and_dest = |parent: &Path, dest: &Path| -> std::io::Result<()> {
            verify_ancestors_no_reparse(parent).map_err(map_cfg_err)?;
            let meta = fs::symlink_metadata(parent)?;
            if is_reparse_point_or_symlink(&meta) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "Refusing to write inside symlink/reparse-point parent directory {}",
                        parent.display()
                    ),
                ));
            }
            match fs::symlink_metadata(dest) {
                Ok(meta) => {
                    if is_reparse_point_or_symlink(&meta)
                        || !meta.is_file()
                        || meta.permissions().readonly()
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!("Refusing to write non-regular, reparse-point, or read-only target {}", dest.display()),
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            Ok(())
        };
        check_parent_and_dest(parent, dest)?;
        let dest_name = dest.file_name().filter(|n| !n.is_empty()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid destination file path {}", dest.display()),
            )
        })?;
        let _ = mode;
        let (pid, seq, nanos) = next_temp_id();
        let tmp_name = bounded_temp_name(dest_name, &format!(".tmp.{pid}.{seq}.{nanos:x}"));
        let tmp = parent.join(tmp_name);
        let mut f = {
            #[cfg(windows)]
            {
                windows_io::open_temp_write_through(&tmp)?
            }
            #[cfg(not(windows))]
            {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?
            }
        };
        let res = f
            .write_all(data)
            .and_then(|()| f.flush())
            .and_then(|()| f.sync_all());
        drop(f);
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // Residual non-Unix TOCTOU window between re-check and path-based `rename` (no unsafe NtCreateFile).
        if let Err(e) =
            check_parent_and_dest(parent, dest).and_then(|()| check_parent_and_dest(parent, &tmp))
        {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, dest).inspect_err(|_| drop(fs::remove_file(&tmp)))?;
        #[cfg(windows)]
        {
            windows_io::sync_parent_dir(parent).map_err(|e| match e {
                ConfigError::Io(io_err) => io_err,
                ConfigError::DurabilityUncertain { source, .. } => {
                    std::io::Error::new(source.kind(), source)
                }
                other => std::io::Error::other(other.to_string()),
            })?;
        }
        Ok(())
    }
}

/// Atomically creates or replaces a symlink at `link_path` pointing to `target` using a
/// directory-anchored `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC` parent fd (`symlinkat` + `renameat`
/// + parent `fsync`).
pub fn atomic_symlink_nofollow(target: &Path, link_path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use nix::fcntl::renameat;
        use nix::unistd::{symlinkat, unlinkat, UnlinkatFlags};
        use std::os::fd::AsFd;

        let parent = link_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if parent != Path::new(".") {
            let dir_mode = 0o700;
            create_dir_all_no_reparse(parent, dir_mode).map_err(|e| match e {
                ConfigError::Io(io_err) => io_err,
                other => {
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, other.to_string())
                }
            })?;
        }
        let link_name = link_path
            .file_name()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("Invalid symlink path {}", link_path.display()),
                )
            })?;
        let dir_handle = unix_io::open_dir_nofollow(parent).map_err(|e| match e {
            ConfigError::Io(io_err) => io_err,
            other => std::io::Error::new(std::io::ErrorKind::PermissionDenied, other.to_string()),
        })?;
        let dir_fd = dir_handle.as_fd();
        let mut tmp_name = OsString::new();
        let mut created = false;
        let mut last_err = None;
        for attempt in 0u64..16 {
            #[allow(clippy::disallowed_methods)] // unique temp symlink filename entropy
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = bounded_temp_name(
                link_name,
                &format!(".tmp.{}.{attempt}.{nanos:x}", std::process::id()),
            );
            match symlinkat(target, dir_fd, candidate.as_os_str()) {
                Ok(()) => {
                    tmp_name = candidate;
                    created = true;
                    break;
                }
                Err(nix::errno::Errno::EEXIST) => {
                    last_err = Some(std::io::Error::from_raw_os_error(
                        nix::errno::Errno::EEXIST as i32,
                    ));
                }
                Err(errno) => return Err(std::io::Error::from_raw_os_error(errno as i32)),
            }
        }
        if !created {
            return Err(last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::AlreadyExists, "temp symlink collision")
            }));
        }
        if let Err(errno) = renameat(dir_fd, tmp_name.as_os_str(), dir_fd, link_name) {
            let _ = unlinkat(dir_fd, tmp_name.as_os_str(), UnlinkatFlags::NoRemoveDir);
            return Err(std::io::Error::from_raw_os_error(errno as i32));
        }
        unix_io::sync_dir(&dir_handle, parent).map_err(|e| match e {
            ConfigError::Io(io_err) => io_err,
            other => std::io::Error::other(other.to_string()),
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link_path);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks unsupported",
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(crate) static TEST_MUTEX: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: Option<&str>) -> Self {
            let prev = std::env::var_os(key);
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn test_atomic_write_new_and_backup() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);

        let temp_dir = tempfile::tempdir().expect("create temp dir");

        let target_file = temp_dir.path().join("test_settings.json");
        let bak_file = temp_dir.path().join("test_settings.json.bak");

        // First write - creates file, no backup yet
        write_atomic(&target_file, b"{\"version\": 1}").expect("first write");
        assert!(target_file.exists());
        assert!(!bak_file.exists());
        assert_eq!(
            fs::read_to_string(&target_file).unwrap(),
            "{\"version\": 1}"
        );

        // Second write - updates file, creates backup of version 1
        write_atomic(&target_file, b"{\"version\": 2}").expect("second write");
        assert!(target_file.exists());
        assert!(bak_file.exists());
        assert_eq!(
            fs::read_to_string(&target_file).unwrap(),
            "{\"version\": 2}"
        );
        assert_eq!(fs::read_to_string(&bak_file).unwrap(), "{\"version\": 1}");

        drop(temp_dir);
    }

    #[test]
    fn test_preview_mode_blocks_write_atomic() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Set environment variable with RAII restoration
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, Some("1"));
        assert!(is_read_only_preview());

        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let target_file = temp_dir.path().join("should_not_exist.json");

        let res = write_atomic(&target_file, b"forbidden write");
        assert!(matches!(res, Err(ConfigError::ReadOnlyPreview)));
        assert!(
            !target_file.exists(),
            "Target file must not be created in preview mode"
        );

        // Clean up env
        std::env::remove_var(ENV_READ_ONLY_PREVIEW);
        assert!(!is_read_only_preview());
    }

    #[test]
    fn test_cleanup_temp_files_noop_in_preview_mode() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let stale = dir.path().join(".settings.json.tmp.999999.0.1");
        fs::write(&stale, b"stale").expect("write stale");

        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, Some("1"));
        let removed = cleanup_temp_files(dir.path()).expect("cleanup in preview mode");
        drop(_env);

        assert_eq!(removed, 0);
        assert!(
            stale.exists(),
            "Stale temp file must remain in preview mode"
        );
    }

    #[test]
    fn test_non_utf8_target_does_not_overwrite_healthy_backup() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("settings.json");
        let bak = dir.path().join("settings.json.bak");
        let healthy = crate::settings::create_default_settings()
            .to_json_pretty()
            .expect("serialize");

        fs::write(&bak, &healthy).expect("write healthy bak");
        // Valid JSON wrapper with invalid UTF-8 bytes inside a string value
        let mut corrupt = b"{\"keyboardLayout\":\"".to_vec();
        corrupt.extend_from_slice(&[0xff, 0xfe]);
        corrupt.extend_from_slice(b"\"}");
        fs::write(&target, &corrupt).expect("write non-utf8 target");

        write_atomic(&target, healthy.as_bytes()).expect("write_atomic");
        assert_eq!(
            fs::read_to_string(&bak).expect("read bak"),
            healthy,
            "Healthy backup must not be overwritten by non-UTF-8 target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_write_atomic_restore_rejects_readonly_target_for_non_root() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);

        if is_root_euid() {
            let in_ci = ["CI", "GITHUB_ACTIONS"].iter().any(|k| {
                matches!(
                    std::env::var(k).ok().as_deref().map(str::trim),
                    Some(v) if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
                )
            });
            if std::env::var("UCC_REQUIRE_NON_ROOT_TESTS").as_deref() == Ok("1") || in_ci {
                panic!(
                    "test_write_atomic_restore_rejects_readonly_target_for_non_root cannot be skipped under root when UCC_REQUIRE_NON_ROOT_TESTS=1 or in CI (CI/GITHUB_ACTIONS)"
                );
            }
            eprintln!(
                "SKIPPED (running as root): test_write_atomic_restore_rejects_readonly_target_for_non_root requires non-root EUID (set CI=1 or UCC_REQUIRE_NON_ROOT_TESTS=1 to fail)"
            );
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("settings.json");
        let file = fs::File::create(&target).expect("create target");
        file.set_permissions(fs::Permissions::from_mode(0o444))
            .expect("chmod 0444");

        let res = write_atomic_restore(&target, b"{\"restored\":true}", Some(0o600));
        assert!(
            matches!(res, Err(ConfigError::PermissionDenied(_))),
            "Expected PermissionDenied for read-only target, got {res:?}"
        );

        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }

    #[cfg(unix)]
    struct UnixIoFaultReset;

    #[cfg(unix)]
    impl Drop for UnixIoFaultReset {
        fn drop(&mut self) {
            unix_io::set_unix_io_fault(unix_io::UnixIoFault::None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn issue_72_file_sync_failure_returns_io_error_without_touching_target() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);
        let _fault_reset = UnixIoFaultReset;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let mgr = crate::manager::ConfigManager::with_custom_path(&path);

        let initial = crate::settings::create_default_settings();
        mgr.save(&initial).expect("initial save");
        let before = fs::read_to_string(&path).expect("read initial");

        let mut next = initial.clone();
        next.fan_control_enabled = Some(false);
        unix_io::set_unix_io_fault(unix_io::UnixIoFault::FileSyncEio);
        let err = mgr.save(&next).expect_err("file fsync EIO must fail save");
        assert!(
            !err.is_durability_uncertain(),
            "pre-rename file sync failure must NOT be classified as DurabilityUncertain: {err:?}"
        );
        assert!(
            matches!(err, ConfigError::Io(_)),
            "expected Io error, got {err:?}"
        );
        assert_eq!(fs::read_to_string(&path).expect("read after"), before);
    }

    #[cfg(unix)]
    #[test]
    fn issue_72_rename_failure_returns_io_error_without_touching_target() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);
        let _fault_reset = UnixIoFaultReset;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let mgr = crate::manager::ConfigManager::with_custom_path(&path);

        let initial = crate::settings::create_default_settings();
        mgr.save(&initial).expect("initial save");
        let before = fs::read_to_string(&path).expect("read initial");

        let mut next = initial.clone();
        next.fan_control_enabled = Some(false);
        unix_io::set_unix_io_fault(unix_io::UnixIoFault::RenameTargetEio);
        let err = mgr.save(&next).expect_err("renameat EIO must fail save");
        assert!(
            !err.is_durability_uncertain(),
            "rename failure must NOT be classified as DurabilityUncertain: {err:?}"
        );
        assert!(
            matches!(err, ConfigError::Io(_)),
            "expected Io error, got {err:?}"
        );
        assert_eq!(fs::read_to_string(&path).expect("read after"), before);
    }

    #[cfg(unix)]
    #[test]
    fn issue_72_post_rename_dir_sync_failure_on_save_returns_durability_uncertain() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);
        let _fault_reset = UnixIoFaultReset;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let mgr = crate::manager::ConfigManager::with_custom_path(&path);

        let initial = crate::settings::create_default_settings();
        mgr.save(&initial).expect("initial save");

        let mut next = initial.clone();
        next.fan_control_enabled = Some(false);
        unix_io::set_unix_io_fault(unix_io::UnixIoFault::DirSyncEio);
        let err = mgr
            .save(&next)
            .expect_err("post-rename dir fsync EIO must return DurabilityUncertain");
        assert!(err.is_durability_uncertain(), "got {err:?}");
        assert!(
            matches!(err, ConfigError::DurabilityUncertain { ref path, .. } if path == dir.path()),
            "expected DurabilityUncertain on {}, got {err:?}",
            dir.path().display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn issue_72_post_rename_dir_sync_failure_on_restore_returns_durability_uncertain() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);
        let _fault_reset = UnixIoFaultReset;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let mgr = crate::manager::ConfigManager::with_custom_path(&path);

        let initial = crate::settings::create_default_settings();
        mgr.save(&initial).expect("initial save");
        let mut updated = initial.clone();
        updated.fan_control_enabled = Some(false);
        mgr.save(&updated).expect("rotate backup");
        fs::write(&path, "{ invalid json").expect("corrupt target");

        unix_io::set_unix_io_fault(unix_io::UnixIoFault::DirSyncEio);
        let err = crate::manager::ConfigManager::restore_from_backup(&path)
            .expect_err("post-rename dir fsync EIO on restore must return DurabilityUncertain");
        assert!(err.is_durability_uncertain(), "got {err:?}");
    }

    #[cfg(windows)]
    struct WindowsIoFaultReset;

    #[cfg(windows)]
    impl Drop for WindowsIoFaultReset {
        fn drop(&mut self) {
            windows_io::set_windows_io_fault(windows_io::WindowsIoFault::None);
        }
    }

    #[test]
    fn ucc_23_durability_uncertain_classification_and_dir_sync_error() {
        let _guard = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvVarGuard::set(ENV_READ_ONLY_PREVIEW, None);

        let dir = tempfile::tempdir().expect("tempdir");
        let uncertain = ConfigError::DurabilityUncertain {
            path: dir.path().to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "directory flush failed",
            ),
        };
        assert!(uncertain.is_durability_uncertain());
        assert!(!ConfigError::Io(std::io::Error::other("io")).is_durability_uncertain());
        assert!(!ConfigError::PermissionDenied("denied".into()).is_durability_uncertain());

        #[cfg(any(unix, windows))]
        let target = dir.path().join("settings.json");

        #[cfg(unix)]
        {
            let _fault_reset = UnixIoFaultReset;
            unix_io::set_unix_io_fault(unix_io::UnixIoFault::DirSyncEio);
            let err = write_atomic_with_gate(&target, b"{\"ucc23\":true}", || true)
                .expect_err("post-rename dir sync failure must return DurabilityUncertain");
            assert!(err.is_durability_uncertain(), "got {err:?}");
            assert_eq!(
                fs::read_to_string(&target).expect("read target after replace"),
                "{\"ucc23\":true}"
            );
        }

        #[cfg(windows)]
        {
            let _fault_reset = WindowsIoFaultReset;
            windows_io::set_windows_io_fault(windows_io::WindowsIoFault::DirSyncFailed);
            let err = write_atomic_with_gate(&target, b"{\"ucc23\":true}", || true)
                .expect_err("Windows dir FlushFileBuffers failure must return DurabilityUncertain");
            assert!(err.is_durability_uncertain(), "got {err:?}");
            assert_eq!(
                fs::read_to_string(&target).expect("read target after replace"),
                "{\"ucc23\":true}"
            );

            windows_io::set_windows_io_fault(windows_io::WindowsIoFault::DirSyncFailed);
            let restore_err = write_atomic_restore(&target, b"{\"ucc23\":\"restored\"}", None)
                .expect_err(
                    "Windows restore dir FlushFileBuffers failure must return DurabilityUncertain",
                );
            assert!(restore_err.is_durability_uncertain(), "got {restore_err:?}");
        }
    }

    #[test]
    fn windows_dir_sync_error_classification_tolerates_expected_codes_only() {
        let parent = Path::new("/tmp/ucc-win-dir-sync");
        for code in [1, 5, 50] {
            let res = super::classify_windows_dir_sync_error(
                parent,
                std::io::Error::from_raw_os_error(code),
            );
            super::map_windows_dir_sync_result(parent, res)
                .unwrap_or_else(|e| panic!("raw_os_error {code} should be tolerated: {e}"));
        }

        for err in [
            std::io::Error::from_raw_os_error(2),
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "unexpected"),
        ] {
            let res = super::classify_windows_dir_sync_error(parent, err);
            let mapped = super::map_windows_dir_sync_result(parent, res)
                .expect_err("non-tolerated error must return DurabilityUncertain");
            assert!(mapped.is_durability_uncertain(), "got {mapped:?}");
        }
    }
}
