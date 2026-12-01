// SPDX-License-Identifier: GPL-3.0-or-later

//! Volatile suspend/resume state persistence in `/run/ucc/sleep-state.json` (`ISSUE-04`).
//!
//! Ported from `uccd/inc/SleepState.hpp`. The directory (`0700`) and file (`0600`) must be owned
//! by `owner_uid` (`0` in production); `uccd` never trusts a user-owned snapshot.

use nix::errno::Errno;
use nix::fcntl::{openat, renameat, OFlag};
use nix::libc;
use nix::sys::stat::{fchmod, fstat, Mode};
use nix::unistd::{close, unlinkat, UnlinkatFlags};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_SLEEP_STATE_PATH: &str = "/run/ucc/sleep-state.json";
const MAX_SLEEP_SNAPSHOT_BYTES: u64 = 4096;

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

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SleepStatePayload {
    version: u32,
    was_active: bool,
    manual_mode: String,
    cooler_enabled: bool,
}

#[derive(Debug, Clone)]
pub struct SleepStateStore {
    path: PathBuf,
    owner_uid: u32,
}

impl Default for SleepStateStore {
    fn default() -> Self {
        Self::new(DEFAULT_SLEEP_STATE_PATH, 0)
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

    fn file_name(&self) -> Result<&OsStr, String> {
        self.path
            .file_name()
            .ok_or_else(|| "Invalid sleep snapshot path".to_string())
    }

    fn open_verified_file_in_dir(&self, dir_file: &File) -> Result<Option<File>, String> {
        let name = self.file_name()?;
        let raw_fd = match openat(
            Some(dir_file.as_raw_fd()),
            name,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(_) => return Err("Cannot open sleep snapshot".to_string()),
        };

        let st = match fstat(raw_fd) {
            Ok(st) => st,
            Err(_) => {
                let _ = close(raw_fd);
                return Err("Cannot stat sleep snapshot".to_string());
            }
        };
        let is_reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
        let bad_perms = (st.st_mode & 0o077) != 0;
        let size = u64::try_from(st.st_size).unwrap_or(u64::MAX);
        if !is_reg || st.st_uid != self.owner_uid || bad_perms || size > MAX_SLEEP_SNAPSHOT_BYTES {
            let _ = close(raw_fd);
            return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
        }
        let file = OpenOptions::new()
            .read(true)
            .open(format!("/proc/self/fd/{raw_fd}"))
            .map_err(|_| "Cannot open sleep snapshot".to_string());
        let _ = close(raw_fd);
        Ok(Some(file?))
    }

    pub fn load(&self) -> Result<Option<SleepState>, String> {
        let Some(dir_file) = self.open_verified_directory(false)? else {
            return Ok(None);
        };
        let Some(file) = self.open_verified_file_in_dir(&dir_file)? else {
            return Ok(None);
        };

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

        Ok(Some(SleepState {
            was_active: payload.was_active,
            manual_mode: payload.manual_mode,
            cooler_enabled: payload.cooler_enabled,
        }))
    }

    pub fn save(&self, state: &SleepState) -> Result<(), String> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        if !SleepState::valid_mode(&state.manual_mode) {
            return Err("Invalid manual power mode".to_string());
        }
        let dir_file = self
            .open_verified_directory(true)?
            .ok_or_else(|| "Cannot open sleep snapshot directory".to_string())?;
        let dir_fd = dir_file.as_raw_fd();
        let _ = self.open_verified_file_in_dir(&dir_file)?;
        let target_name = self.file_name()?;

        let payload = SleepStatePayload {
            version: 1,
            was_active: state.was_active,
            manual_mode: state.manual_mode.clone(),
            cooler_enabled: state.cooler_enabled,
        };
        let bytes =
            serde_json::to_vec(&payload).map_err(|_| "Cannot encode sleep snapshot".to_string())?;

        let (tmp_name, raw_fd) = loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = format!(
                ".sleep-state.tmp.{}.{}.{}",
                std::process::id(),
                seq,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            match openat(
                Some(dir_fd),
                candidate.as_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_CLOEXEC
                    | OFlag::O_NOFOLLOW,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => break (candidate, fd),
                Err(Errno::EEXIST) => continue,
                Err(_) => return Err("Cannot create private sleep snapshot".to_string()),
            }
        };

        let write_res: Result<(), String> = (|| {
            let mut tmp = OpenOptions::new()
                .write(true)
                .open(format!("/proc/self/fd/{raw_fd}"))
                .map_err(|e| format!("Cannot save sleep snapshot: {e}"))?;
            tmp.write_all(&bytes)
                .and_then(|_| tmp.sync_all())
                .map_err(|e| format!("Cannot save sleep snapshot: {e}"))?;
            Ok(())
        })();
        let _ = close(raw_fd);

        if let Err(err) = write_res {
            let _ = unlinkat(Some(dir_fd), tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(err);
        }

        if let Err(err) = renameat(Some(dir_fd), tmp_name.as_str(), Some(dir_fd), target_name) {
            let _ = unlinkat(Some(dir_fd), tmp_name.as_str(), UnlinkatFlags::NoRemoveDir);
            return Err(format!("Cannot commit sleep snapshot: {err}"));
        }
        let _ = dir_file.sync_all();
        Ok(())
    }

    pub fn clear(&self) -> Result<(), String> {
        let Some(dir_file) = self.open_verified_directory(false)? else {
            return Ok(());
        };
        if self.open_verified_file_in_dir(&dir_file)?.is_none() {
            return Ok(());
        }
        let name = self.file_name()?;
        match unlinkat(Some(dir_file.as_raw_fd()), name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(_) => Err("Cannot remove sleep snapshot".to_string()),
        }
    }

    fn open_verified_directory(&self, create: bool) -> Result<Option<File>, String> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| "Invalid sleep snapshot path".to_string())?;
        if create {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            if let Err(err) = builder.create(dir) {
                if err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err("Cannot create sleep snapshot directory".to_string());
                }
            }
        }
        let dir_file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)
        {
            Ok(f) => f,
            Err(err) if !create && err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Unsafe sleep snapshot directory".to_string()),
        };
        let mut st = fstat(dir_file.as_raw_fd())
            .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != self.owner_uid
            || (st.st_mode & 0o022) != 0
        {
            return Err("Unsafe sleep snapshot directory".to_string());
        }
        if create && (st.st_mode & 0o077) != 0 {
            fchmod(dir_file.as_raw_fd(), Mode::from_bits_truncate(0o700))
                .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
            st = fstat(dir_file.as_raw_fd())
                .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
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
    let previous = match store.load() {
        Ok(state) => state,
        Err(err) if err == "Invalid sleep snapshot" => {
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
    for candidate in ["/usr/bin/systemctl", "/bin/systemctl"] {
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
