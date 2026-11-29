// SPDX-License-Identifier: GPL-3.0-or-later

//! Volatile suspend/resume state persistence in `/run/ucc/sleep-state.json` (`ISSUE-04`).
//!
//! Ported from `uccd/inc/SleepState.hpp`. The directory (`0700`) and file (`0600`) must be owned
//! by `owner_uid` (`0` in production); `uccd` never trusts a user-owned snapshot.

use nix::libc;
use nix::sys::stat::fstat;
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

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

    fn verify_existing_file_safe(&self) -> Result<bool, String> {
        if let Err(err) = fs::symlink_metadata(&self.path) {
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(false);
            }
            return Err("Cannot inspect sleep snapshot".to_string());
        }
        self.verify_directory(false)?;

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .map_err(|_| "Cannot open sleep snapshot".to_string())?;

        let st = fstat(file.as_raw_fd()).map_err(|_| "Cannot stat sleep snapshot".to_string())?;
        let is_reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
        let bad_perms = (st.st_mode & 0o077) != 0;
        let size = u64::try_from(st.st_size).unwrap_or(u64::MAX);
        if !is_reg || st.st_uid != self.owner_uid || bad_perms || size > MAX_SLEEP_SNAPSHOT_BYTES {
            return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
        }
        Ok(true)
    }

    pub fn load(&self) -> Result<Option<SleepState>, String> {
        if !self.verify_existing_file_safe()? {
            return Ok(None);
        }

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .map_err(|_| "Cannot open sleep snapshot".to_string())?;

        let st = fstat(file.as_raw_fd()).map_err(|_| "Cannot stat sleep snapshot".to_string())?;
        let is_reg = (st.st_mode & libc::S_IFMT) == libc::S_IFREG;
        let bad_perms = (st.st_mode & 0o077) != 0;
        let size = u64::try_from(st.st_size).unwrap_or(u64::MAX);
        if !is_reg || st.st_uid != self.owner_uid || bad_perms || size > MAX_SLEEP_SNAPSHOT_BYTES {
            return Err("Unsafe sleep snapshot ownership, permissions or size".to_string());
        }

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
        if !SleepState::valid_mode(&state.manual_mode) {
            return Err("Invalid manual power mode".to_string());
        }
        self.verify_directory(true)?;
        let _ = self.verify_existing_file_safe()?;

        let parent = self
            .path
            .parent()
            .ok_or_else(|| "Invalid sleep snapshot path".to_string())?;
        let tmp_path = parent.join(format!(
            ".sleep-state.tmp.{}.{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));

        let payload = SleepStatePayload {
            version: 1,
            was_active: state.was_active,
            manual_mode: state.manual_mode.clone(),
            cooler_enabled: state.cooler_enabled,
        };
        let bytes =
            serde_json::to_vec(&payload).map_err(|_| "Cannot encode sleep snapshot".to_string())?;

        let mut tmp: File = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&tmp_path)
            .map_err(|_| "Cannot create private sleep snapshot".to_string())?;

        if let Err(err) = tmp.write_all(&bytes).and_then(|_| tmp.sync_all()) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Cannot save sleep snapshot: {err}"));
        }
        drop(tmp);

        if let Err(err) = fs::rename(&tmp_path, &self.path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Cannot commit sleep snapshot: {err}"));
        }
        Ok(())
    }

    pub fn clear(&self) -> Result<(), String> {
        if !self.verify_existing_file_safe()? {
            return Ok(());
        }
        fs::remove_file(&self.path).map_err(|_| "Cannot remove sleep snapshot".to_string())
    }

    fn verify_directory(&self, create: bool) -> Result<(), String> {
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
        let mut meta =
            fs::symlink_metadata(dir).map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
        if !meta.file_type().is_dir() || meta.uid() != self.owner_uid || (meta.mode() & 0o022) != 0
        {
            return Err("Unsafe sleep snapshot directory".to_string());
        }
        if create && (meta.mode() & 0o077) != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
            meta = fs::symlink_metadata(dir)
                .map_err(|_| "Unsafe sleep snapshot directory".to_string())?;
        }
        if !meta.file_type().is_dir() || meta.uid() != self.owner_uid || (meta.mode() & 0o077) != 0
        {
            return Err("Unsafe sleep snapshot directory".to_string());
        }
        Ok(())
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
    ops.stop_daemon()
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
