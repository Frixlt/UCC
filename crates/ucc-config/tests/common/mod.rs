// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// Process-wide mutex serializing environment variable reads and mutations
/// within each `ucc-config` integration test binary.
pub static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Acquires `ENV_LOCK`, recovering cleanly if a prior test panicked while holding it.
pub fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// RAII guard that restores an environment variable to its previous value on drop.
/// Callers must hold [`lock_env()`] for the full lifetime of this guard.
pub struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvVarGuard {
    pub fn set<V: AsRef<OsStr>>(key: &'static str, val: V) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, val);
        Self { key, prev }
    }

    pub fn remove(key: &'static str) -> Self {
        let prev = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, prev }
    }

    pub fn set_opt<V: AsRef<OsStr>>(key: &'static str, val: Option<V>) -> Self {
        match val {
            Some(v) => Self::set(key, v),
            None => Self::remove(key),
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(prev) => std::env::set_var(self.key, prev),
            None => std::env::remove_var(self.key),
        }
    }
}

/// Creates a uniquely named temporary directory managed by `tempfile::TempDir`
/// so cleanup happens automatically even on assertion panic.
pub fn temp_dir_with_prefix(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("ucc_integ_{prefix}_"))
        .tempdir()
        .expect("create temporary test directory")
}

/// RAII guard that restores Unix permissions on `path` before a `TempDir` is dropped.
/// Declare this guard *after* the owning `TempDir` so Rust drops the guard first.
#[cfg(unix)]
pub struct PermissionsGuard {
    path: PathBuf,
    restore_mode: u32,
}

#[cfg(unix)]
impl PermissionsGuard {
    pub fn new(path: impl Into<PathBuf>, restore_mode: u32) -> Self {
        Self {
            path: path.into(),
            restore_mode,
        }
    }
}

#[cfg(unix)]
impl Drop for PermissionsGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            &self.path,
            std::fs::Permissions::from_mode(self.restore_mode),
        );
    }
}

/// Returns `true` when an environment variable is set to a non-empty value
/// other than `"0"` or `"false"` (case-insensitive, trimmed).
pub fn env_is_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        let t = v.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("0") && !t.eq_ignore_ascii_case("false")
    })
}

/// Unified CI environment check (`CI` or `GITHUB_ACTIONS`).
pub fn is_ci() -> bool {
    env_is_truthy("CI") || env_is_truthy("GITHUB_ACTIONS")
}

/// Unified strict predicate for tests that require non-root EUID.
/// Never silently skips in CI (`CI` / `GITHUB_ACTIONS`) or when
/// `UCC_REQUIRE_NON_ROOT_TESTS` is truthy.
pub fn require_non_root_tests() -> bool {
    is_ci() || env_is_truthy("UCC_REQUIRE_NON_ROOT_TESTS")
}
