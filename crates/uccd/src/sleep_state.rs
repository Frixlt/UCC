// SPDX-License-Identifier: GPL-3.0-or-later

//! Volatile suspend/resume state persistence in `/run/ucc/sleep-state.json` (`ISSUE-04`).
//!
//! Ported from `uccd/inc/SleepState.hpp`. The directory (`0700`) and file (`0600`) must be owned
//! by `owner_uid` (`0` in production); `uccd` never trusts a user-owned snapshot.

#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::fcntl::{openat, renameat, OFlag};
#[cfg(unix)]
use nix::libc;
#[cfg(unix)]
use nix::sys::stat::{fchmod, fstat, Mode};
#[cfg(unix)]
use nix::unistd::{unlinkat, UnlinkatFlags};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(not(unix))]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_SLEEP_STATE_PATH: &str = "/run/ucc/sleep-state.json";
const MAX_SLEEP_SNAPSHOT_BYTES: u64 = 4096;

#[cfg(not(unix))]
use ucc_config::is_reparse_point_or_symlink;
#[cfg(windows)]
use ucc_config::FILE_FLAG_OPEN_REPARSE_POINT;

/// Returns the platform-appropriate default sleep snapshot path.
///
/// Delegates to [`ucc_config::default_runtime_dir`], yielding `/run/ucc/sleep-state.json` on Unix
/// and `%ProgramData%\ucc-rusted\run\sleep-state.json` on Windows.
pub fn default_sleep_state_path() -> PathBuf {
    ucc_config::default_runtime_dir().join("sleep-state.json")
}

#[cfg(windows)]
fn map_config_reparse_err(err: ucc_config::ConfigError) -> std::io::Error {
    match err {
        ucc_config::ConfigError::PermissionDenied(msg) => {
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg)
        }
        ucc_config::ConfigError::Io(io_err) => io_err,
        other => std::io::Error::other(other.to_string()),
    }
}

/// Walks existing ancestor components of `dir` on Windows and rejects any
/// symlink, NTFS junction / reparse point (`FILE_ATTRIBUTE_REPARSE_POINT`), or
/// non-directory component before creating or opening files beneath it (`R20-R2`).
#[cfg(windows)]
pub(crate) fn verify_windows_ancestors_no_reparse(dir: &Path) -> std::io::Result<()> {
    ucc_config::verify_ancestors_no_reparse(dir).map_err(map_config_reparse_err)
}

#[cfg(windows)]
pub(crate) fn create_windows_dir_all_no_reparse(dir: &Path) -> std::io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    ucc_config::create_dir_all_no_reparse(dir, 0o700).map_err(map_config_reparse_err)
}

#[cfg(not(unix))]
fn verify_non_unix_parent_dir(path: &Path, create_dir: bool) -> Result<Option<PathBuf>, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Invalid sleep snapshot path".to_string())?;
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    #[cfg(windows)]
    verify_windows_ancestors_no_reparse(dir)
        .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
    if create_dir {
        ucc_config::create_dir_all_no_reparse(dir, 0o700).map_err(|err| match err {
            ucc_config::ConfigError::PermissionDenied(_) => {
                "Unsafe sleep snapshot directory".to_string()
            }
            _ => "Cannot create sleep snapshot directory".to_string(),
        })?;
    }
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(err) if !create_dir && err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(_) => return Err("Unsafe sleep snapshot directory".to_string()),
    };
    if is_reparse_point_or_symlink(&meta) || !meta.is_dir() {
        return Err("Unsafe sleep snapshot directory".to_string());
    }
    Ok(Some(dir.to_path_buf()))
}

#[cfg(not(unix))]
fn open_non_unix_nofollow_read(path: &Path) -> Result<Option<File>, String> {
    let lmeta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot stat sleep snapshot".to_string()),
    };
    if is_reparse_point_or_symlink(&lmeta) || !lmeta.file_type().is_file() {
        return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[allow(clippy::disallowed_methods)]
    // symlink_metadata + FILE_FLAG_OPEN_REPARSE_POINT + metadata re-check
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot open sleep snapshot".to_string()),
    };
    let meta = file
        .metadata()
        .map_err(|_| "Cannot stat sleep snapshot".to_string())?;
    if is_reparse_point_or_symlink(&meta) || !meta.is_file() {
        return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
    }
    if meta.len() > MAX_SLEEP_SNAPSHOT_BYTES {
        return Err("Sleep snapshot exceeds maximum size".to_string());
    }
    Ok(Some(file))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepState {
    pub was_active: bool,
    pub manual_mode: String,
    pub cooler_enabled: bool,
}

impl Default for SleepState {
    fn default() -> Self {
        Self {
            was_active: false,
            manual_mode: "auto".to_string(),
            cooler_enabled: false,
        }
    }
}

impl SleepState {
    pub fn valid_mode(mode: &str) -> bool {
        matches!(mode, "auto" | "ac" | "type_c" | "bat")
    }
}

fn current_boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        #[allow(clippy::disallowed_methods)] // procfs boot_id read
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SleepStatePayload {
    version: u32,
    was_active: bool,
    manual_mode: String,
    cooler_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SleepStateStore {
    path: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    owner_uid: u32,
}

impl Default for SleepStateStore {
    fn default() -> Self {
        Self::new(default_sleep_state_path(), 0)
    }
}

impl SleepStateStore {
    pub fn new(path: impl Into<PathBuf>, owner_uid: u32) -> Self {
        Self {
            path: path.into(),
            owner_uid,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<SleepState>, String> {
        self.load_with_dir_create(false)
    }

    fn load_for_prepare(&self) -> Result<Option<SleepState>, String> {
        self.load_with_dir_create(true)
    }

    fn decode_snapshot(file: File) -> Result<SleepState, String> {
        Self::decode_snapshot_for_boot(file, current_boot_id().as_deref())
    }

    fn decode_snapshot_for_boot(
        file: File,
        expected_boot_id: Option<&str>,
    ) -> Result<SleepState, String> {
        let mut buf = Vec::new();
        file.take(MAX_SLEEP_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|_| "Cannot read sleep snapshot".to_string())?;
        if buf.len() as u64 > MAX_SLEEP_SNAPSHOT_BYTES {
            return Err("Sleep snapshot exceeds maximum size".to_string());
        }

        let payload: SleepStatePayload =
            serde_json::from_slice(&buf).map_err(|_| "Invalid sleep snapshot".to_string())?;
        if payload.version != 1 || !SleepState::valid_mode(&payload.manual_mode) {
            return Err("Invalid sleep snapshot".to_string());
        }

        if let (Some(saved_boot), Some(cur_boot)) = (payload.boot_id.as_deref(), expected_boot_id) {
            if saved_boot != cur_boot {
                return Ok(SleepState::default());
            }
        }

        Ok(SleepState {
            was_active: payload.was_active,
            manual_mode: payload.manual_mode,
            cooler_enabled: payload.cooler_enabled,
        })
    }

    #[cfg(unix)]
    fn file_name(&self) -> Result<&OsStr, String> {
        self.path
            .file_name()
            .ok_or_else(|| "Invalid sleep snapshot path".to_string())
    }

    #[cfg(unix)]
    fn open_verified_file_in_dir(&self, dir_file: &File) -> Result<Option<File>, String> {
        let name = self.file_name()?;
        let owned_fd = match openat(
            dir_file,
            name,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(_) => return Err("Cannot open sleep snapshot".to_string()),
        };

        let st = fstat(&owned_fd).map_err(|_| "Cannot stat sleep snapshot".to_string())?;
        let is_reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
        let bad_perms = (st.st_mode & 0o077) != 0;
        let size = u64::try_from(st.st_size).unwrap_or(u64::MAX);
        if !is_reg || st.st_uid != self.owner_uid || bad_perms {
            return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
        }
        if size > MAX_SLEEP_SNAPSHOT_BYTES {
            return Err("Sleep snapshot exceeds maximum size".to_string());
        }
        Ok(Some(File::from(owned_fd)))
    }

    #[cfg(unix)]
    fn load_with_dir_create(&self, create_dir: bool) -> Result<Option<SleepState>, String> {
        let Some(dir_file) = self.open_verified_directory(create_dir)? else {
            return Ok(None);
        };
        let Some(file) = self.open_verified_file_in_dir(&dir_file)? else {
            return Ok(None);
        };
        Self::decode_snapshot(file).map(Some)
    }

    #[cfg(not(unix))]
    fn load_with_dir_create(&self, create_dir: bool) -> Result<Option<SleepState>, String> {
        let Some(_) = verify_non_unix_parent_dir(&self.path, create_dir)? else {
            return Ok(None);
        };
        let Some(file) = open_non_unix_nofollow_read(&self.path)? else {
            return Ok(None);
        };
        Self::decode_snapshot(file).map(Some)
    }

    #[cfg(unix)]
    pub fn save(&self, state: &SleepState) -> Result<(), String> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        if !SleepState::valid_mode(&state.manual_mode) {
            return Err("Invalid manual power mode".to_string());
        }
        let dir_file = self
            .open_verified_directory(true)?
            .ok_or_else(|| "Cannot open sleep snapshot directory".to_string())?;
        match self.open_verified_file_in_dir(&dir_file) {
            Ok(_) => {}
            Err(err) if err == "Sleep snapshot exceeds maximum size" => {}
            Err(err) => return Err(err),
        }
        let target_name = self.file_name()?;

        let payload = SleepStatePayload {
            version: 1,
            was_active: state.was_active,
            manual_mode: state.manual_mode.clone(),
            cooler_enabled: state.cooler_enabled,
            boot_id: current_boot_id(),
        };
        let bytes =
            serde_json::to_vec(&payload).map_err(|_| "Cannot encode sleep snapshot".to_string())?;

        let mut created = None;
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = format!(
                ".sleep-state.tmp.{}.{}.{}",
                std::process::id(),
                seq,
                {
                    #[allow(clippy::disallowed_methods)] // unique temp filename entropy
                    std::time::SystemTime::now()
                }
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
            );
            match openat(
                &dir_file,
                candidate.as_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_CLOEXEC
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_NONBLOCK,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => {
                    created = Some((candidate, fd));
                    break;
                }
                Err(Errno::EEXIST) => continue,
                Err(_) => return Err("Cannot create private sleep snapshot".to_string()),
            }
        }
        let (tmp_name, owned_fd) =
            created.ok_or_else(|| "Cannot allocate unique sleep snapshot temp file".to_string())?;

        let write_res: Result<(), String> = (|| {
            let mut tmp = File::from(owned_fd);
            tmp.write_all(&bytes)
                .and_then(|_| tmp.sync_all())
                .map_err(|e| format!("Cannot save sleep snapshot: {e}"))?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = unlinkat(&dir_file, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(err);
        }

        if let Err(err) = renameat(&dir_file, tmp_name.as_str(), &dir_file, target_name) {
            let _ = unlinkat(&dir_file, tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(format!("Cannot commit sleep snapshot: {err}"));
        }
        loop {
            match dir_file.sync_all() {
                Ok(()) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("Cannot sync sleep snapshot directory: {err}")),
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn save(&self, state: &SleepState) -> Result<(), String> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        if !SleepState::valid_mode(&state.manual_mode) {
            return Err("Invalid manual power mode".to_string());
        }
        let dir = verify_non_unix_parent_dir(&self.path, true)?
            .ok_or_else(|| "Cannot open sleep snapshot directory".to_string())?;
        match open_non_unix_nofollow_read(&self.path) {
            Ok(_) => {}
            Err(err) if err == "Sleep snapshot exceeds maximum size" => {}
            Err(err) => return Err(err),
        }

        let payload = SleepStatePayload {
            version: 1,
            was_active: state.was_active,
            manual_mode: state.manual_mode.clone(),
            cooler_enabled: state.cooler_enabled,
            boot_id: current_boot_id(),
        };
        let bytes =
            serde_json::to_vec(&payload).map_err(|_| "Cannot encode sleep snapshot".to_string())?;

        let mut created = None;
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!(
                ".sleep-state.tmp.{}.{}.{}",
                std::process::id(),
                seq,
                {
                    #[allow(clippy::disallowed_methods)] // unique temp filename entropy
                    std::time::SystemTime::now()
                }
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
            ));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            #[allow(clippy::disallowed_methods)] // create_new + FILE_FLAG_OPEN_REPARSE_POINT
            match opts.open(&candidate) {
                Ok(file) => {
                    let meta = match file.metadata() {
                        Ok(meta) => meta,
                        Err(_) => {
                            drop(file);
                            let _ = fs::remove_file(&candidate);
                            return Err("Cannot stat private sleep snapshot".to_string());
                        }
                    };
                    if is_reparse_point_or_symlink(&meta) || !meta.is_file() {
                        drop(file);
                        let _ = fs::remove_file(&candidate);
                        return Err(
                            "Unsafe sleep snapshot ownership, permissions or size".to_string()
                        );
                    }
                    created = Some((candidate, file));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("Cannot create private sleep snapshot".to_string()),
            }
        }
        let (tmp_path, mut tmp_file) =
            created.ok_or_else(|| "Cannot allocate unique sleep snapshot temp file".to_string())?;

        let write_res: Result<(), String> = (|| {
            tmp_file
                .write_all(&bytes)
                .and_then(|_| tmp_file.sync_all())
                .map_err(|e| format!("Cannot save sleep snapshot: {e}"))?;
            Ok(())
        })();
        drop(tmp_file);

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Cannot commit sleep snapshot: {err}"));
        }
        Ok(())
    }

    #[cfg(unix)]
    pub fn clear(&self) -> Result<(), String> {
        let Some(dir_file) = self.open_verified_directory(false)? else {
            return Ok(());
        };
        let name = self.file_name()?;
        match unlinkat(&dir_file, name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) => loop {
                match dir_file.sync_all() {
                    Ok(()) => return Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(format!("Cannot sync sleep snapshot directory: {err}")),
                }
            },
            Err(Errno::ENOENT) => Ok(()),
            Err(_) => Err("Cannot remove sleep snapshot".to_string()),
        }
    }

    #[cfg(not(unix))]
    pub fn clear(&self) -> Result<(), String> {
        let Some(_) = verify_non_unix_parent_dir(&self.path, false)? else {
            return Ok(());
        };
        match fs::symlink_metadata(&self.path) {
            Ok(meta) => {
                if is_reparse_point_or_symlink(&meta) || !meta.file_type().is_file() {
                    return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err("Cannot stat sleep snapshot".to_string()),
        }
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("Cannot remove sleep snapshot".to_string()),
        }
    }

    #[cfg(unix)]
    fn open_verified_directory(&self, create: bool) -> Result<Option<File>, String> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| "Invalid sleep snapshot path".to_string())?;
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if create {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            if let Err(err) = builder.create(dir) {
                if err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err("Cannot create sleep snapshot directory".to_string());
                }
            }
        }
        #[allow(clippy::disallowed_methods)] // O_DIRECTORY|O_NOFOLLOW parent dir sync
        let dir_file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(dir)
        {
            Ok(f) => f,
            Err(err) if !create && err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Unsafe sleep snapshot directory".to_string()),
        };
        let mut st = fstat(&dir_file).map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != self.owner_uid
            || (st.st_mode & 0o022) != 0
        {
            return Err("Unsafe sleep snapshot directory".to_string());
        }
        if create && (st.st_mode & 0o077) != 0 {
            fchmod(&dir_file, Mode::from_bits_truncate(0o700))
                .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
            st = fstat(&dir_file).map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != self.owner_uid
            || (st.st_mode & 0o077) != 0
        {
            return Err("Unsafe sleep snapshot directory".to_string());
        }
        Ok(Some(dir_file))
    }
}

pub trait SleepOperations {
    fn is_daemon_active(&self) -> Result<bool, String>;
    fn capture_runtime_state(&self) -> Result<SleepState, String>;
    fn stop_daemon(&self) -> Result<(), String>;
    fn start_daemon(&self) -> Result<(), String>;
}

pub fn prepare_sleep(store: &SleepStateStore, ops: &dyn SleepOperations) -> Result<(), String> {
    let previous = match store.load_for_prepare() {
        Ok(state) => state,
        Err(err)
            if err == "Invalid sleep snapshot" || err == "Sleep snapshot exceeds maximum size" =>
        {
            tracing::warn!(
                path = %store.path().display(),
                "Ignoring corrupted sleep snapshot during prepare_sleep; will overwrite"
            );
            None
        }
        Err(err) => return Err(err),
    };
    let active = ops.is_daemon_active()?;
    if !active {
        return if previous.is_some() {
            Ok(())
        } else {
            store.save(&SleepState::default())
        };
    }
    let mut state = ops.capture_runtime_state()?;
    state.was_active = true;
    store.save(&state)?;
    if let Err(err) = ops.stop_daemon() {
        if matches!(ops.is_daemon_active(), Ok(true)) {
            let _ = store.clear();
        }
        return Err(err);
    }
    Ok(())
}

/// Runs `prepare_sleep` and invokes `restore_ec` ONLY when `prepare_sleep` (including `stop_daemon`)
/// succeeds, ensuring EC registers are never mutated concurrently with a still-running `uccd`.
pub fn prepare_sleep_with_ec_handoff<F>(
    store: &SleepStateStore,
    ops: &dyn SleepOperations,
    restore_ec: F,
) -> Result<(), String>
where
    F: FnOnce(),
{
    prepare_sleep(store, ops)?;
    restore_ec();
    Ok(())
}

/// Resolves the `systemctl` executable path.
///
/// Outside test builds (`allow_test_override == false`), `UCC_SYSTEMCTL` is strictly ignored so
/// an unprivileged or poisoned environment cannot redirect privileged root `ucc-sleep` execution.
pub fn resolve_systemctl_bin(env_override: Option<&str>, allow_test_override: bool) -> String {
    if allow_test_override {
        if let Some(custom) = env_override {
            if !custom.trim().is_empty() {
                return custom.to_string();
            }
        }
    }
    for candidate in [
        "/usr/bin/systemctl",
        "/bin/systemctl",
        "/run/current-system/sw/bin/systemctl",
    ] {
        #[allow(clippy::disallowed_methods)] // static systemctl path lookup
        if Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    "/usr/bin/systemctl".to_string()
}

pub fn resume_sleep(store: &SleepStateStore, ops: &dyn SleepOperations) -> Result<(), String> {
    let Some(state) = store.load()? else {
        return Ok(());
    };
    if state.was_active {
        // With systemd Type=dbus, `start_daemon()` finishes as soon as `BusName` is owned —
        // potentially before `uccd` reads & activates the snapshot. Leave deletion to `uccd`
        // once it has consumed the snapshot and completed hardware activation (`FULL-27-01`).
        ops.start_daemon()
    } else {
        store.clear()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_root_and_empty_snapshot_paths() {
        let uid = u32::MAX;
        for bad in ["/", ""] {
            let store = SleepStateStore::new(bad, uid);
            assert_eq!(
                store.load().unwrap_err(),
                "Invalid sleep snapshot path",
                "load should reject {bad:?}"
            );
            assert_eq!(
                store.save(&SleepState::default()).unwrap_err(),
                "Invalid sleep snapshot path",
                "save should reject {bad:?}"
            );
            assert_eq!(
                store.clear().unwrap_err(),
                "Invalid sleep snapshot path",
                "clear should reject {bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bare_relative_filename_normalizes_parent_to_dot() {
        // Use a mismatched UID so open_verified_directory(false) fails ownership
        // verification on "." without touching permissions or mutating cwd.
        let store = SleepStateStore::new("sleep-state.json", u32::MAX);
        assert_eq!(
            store.load().unwrap_err(),
            "Unsafe sleep snapshot directory",
            "bare relative filename should normalize empty parent to '.'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_overwrites_oversized_safe_snapshot_but_rejects_bad_perms() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod dir");
        let path = dir.path().join("sleep-state.json");
        let oversized = vec![b'a'; (MAX_SLEEP_SNAPSHOT_BYTES + 1) as usize];
        std::fs::write(&path, &oversized).expect("write oversized");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod file");

        let euid = nix::unistd::geteuid().as_raw();
        let store = SleepStateStore::new(&path, euid);
        assert_eq!(
            store.load().unwrap_err(),
            "Sleep snapshot exceeds maximum size"
        );
        store
            .save(&SleepState::default())
            .expect("save should overwrite oversized safe snapshot");
        assert_eq!(store.load().expect("reload"), Some(SleepState::default()));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod bad perms");
        assert_eq!(
            store.save(&SleepState::default()).unwrap_err(),
            "Unsafe sleep snapshot ownership, permissions or size"
        );
    }

    #[test]
    fn decode_snapshot_rejects_mismatched_boot_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sleep-state.json");
        let payload = serde_json::json!({
            "version": 1,
            "wasActive": true,
            "manualMode": "ac",
            "coolerEnabled": true,
            "bootId": "old-boot-1234"
        });
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).expect("write");

        let file = File::open(&path).expect("open");
        let decoded = SleepStateStore::decode_snapshot_for_boot(file, Some("new-boot-5678"))
            .expect("decode mismatch");
        assert!(!decoded.was_active);
        assert_eq!(decoded, SleepState::default());

        let file_same = File::open(&path).expect("open same");
        let decoded_same =
            SleepStateStore::decode_snapshot_for_boot(file_same, Some("old-boot-1234"))
                .expect("decode match");
        assert!(decoded_same.was_active);
        assert_eq!(decoded_same.manual_mode, "ac");
        assert!(decoded_same.cooler_enabled);
    }
}
