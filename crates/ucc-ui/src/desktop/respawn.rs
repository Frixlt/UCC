// SPDX-License-Identifier: GPL-3.0-or-later
#[cfg(unix)]
use super::system::current_euid;
use super::system::unix_millis;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const RESPAWN_STATE_ENV: &str = "UCC_RESPAWN_STATE";
const RESPAWN_COUNT_ENV: &str = "UCC_RESPAWN_COUNT";
const RESPAWN_FILE_PREFIX: &str = "ucc-ui-respawn-";
const RESPAWN_FILE_SUFFIX: &str = ".json";
const RESPAWN_MAX_BYTES: u64 = 2 * 1024 * 1024;
const RESPAWN_STALE_AGE: Duration = Duration::from_secs(300);
static RESPAWN_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(super) struct RespawnLoad {
    pub snapshot: Option<crate::model::RespawnSnapshot>,
    pub count_floor: u8,
    pub failed: bool,
}

pub(crate) fn parse_respawn_count_env(raw: Option<&str>) -> u8 {
    raw.and_then(|s| s.trim().parse::<u8>().ok()).unwrap_or(0)
}

fn expected_runtime_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())?;
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = current_euid()?;
        if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
            return None;
        }
    }
    Some(dir)
}

fn is_respawn_filename(name: &str) -> bool {
    name.starts_with(RESPAWN_FILE_PREFIX) && name.ends_with(RESPAWN_FILE_SUFFIX)
}

fn is_in_expected_dir(path: &Path, expected_dir: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !is_respawn_filename(name) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    match (parent.canonicalize(), expected_dir.canonicalize()) {
        (Ok(p), Ok(e)) => p == e,
        _ => false,
    }
}

// RATIONALE: Creates private 0o600 respawn snapshot inside verified `XDG_RUNTIME_DIR` with `create_new`, `O_NOFOLLOW`, and `O_CLOEXEC`.
#[allow(clippy::disallowed_methods)]
fn write_respawn_snapshot(
    snap: &crate::model::RespawnSnapshot,
) -> std::io::Result<Option<PathBuf>> {
    let Some(dir) = expected_runtime_dir() else {
        if !snap.draft.dirty.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "private XDG_RUNTIME_DIR unavailable; refusing to discard unsaved draft on respawn",
            ));
        }
        eprintln!(
            "ucc-ui: private XDG_RUNTIME_DIR unavailable; proceeding with respawn count env fallback only"
        );
        return Ok(None);
    };
    let seq = RESPAWN_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(
        "{RESPAWN_FILE_PREFIX}{}-{}-{seq}{RESPAWN_FILE_SUFFIX}",
        std::process::id(),
        unix_millis(),
    ));
    let payload = serde_json::to_vec(snap)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if payload.len() as u64 > RESPAWN_MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "respawn snapshot exceeds size limit",
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(&path)?;
    use std::io::Write;
    let res = file.write_all(&payload).and_then(|()| file.sync_all());
    if let Err(err) = res {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(Some(path))
}

// RATIONALE: Reads respawn snapshot inside verified `XDG_RUNTIME_DIR` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`.
#[allow(clippy::disallowed_methods)]
fn read_and_validate_respawn_file(path: &Path, expected_dir: &Path) -> Option<Vec<u8>> {
    if !is_in_expected_dir(path, expected_dir) {
        eprintln!(
            "ucc-ui: respawn snapshot rejected (outside runtime dir or bad name): {}",
            path.display()
        );
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(err) => {
            eprintln!(
                "ucc-ui: respawn snapshot rejected (open failed / symlink): {}: {err}",
                path.display()
            );
            return None;
        }
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            eprintln!(
                "ucc-ui: respawn snapshot rejected (metadata failed): {}: {err}",
                path.display()
            );
            return None;
        }
    };
    if !meta.is_file() {
        eprintln!(
            "ucc-ui: respawn snapshot rejected (not a regular file / FIFO): {}",
            path.display()
        );
        return None;
    }
    if meta.len() > RESPAWN_MAX_BYTES {
        eprintln!(
            "ucc-ui: respawn snapshot rejected (exceeds {RESPAWN_MAX_BYTES} bytes): {}",
            path.display()
        );
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(euid) = current_euid() else {
            eprintln!("ucc-ui: respawn snapshot rejected (cannot determine euid)");
            return None;
        };
        if meta.uid() != euid {
            eprintln!(
                "ucc-ui: respawn snapshot rejected (wrong uid {} != {euid}): {}",
                meta.uid(),
                path.display()
            );
            return None;
        }
        if (meta.mode() & 0o077) != 0 {
            eprintln!(
                "ucc-ui: respawn snapshot rejected (insecure permissions {:o}): {}",
                meta.mode() & 0o777,
                path.display()
            );
            return None;
        }
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    if let Err(err) = file
        .take(RESPAWN_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
    {
        eprintln!(
            "ucc-ui: respawn snapshot rejected (read failed): {}: {err}",
            path.display()
        );
        return None;
    }
    if buf.len() as u64 > RESPAWN_MAX_BYTES {
        eprintln!(
            "ucc-ui: respawn snapshot rejected (read exceeds {RESPAWN_MAX_BYTES} bytes): {}",
            path.display()
        );
        return None;
    }
    let _ = std::fs::remove_file(path);
    Some(buf)
}

pub(super) fn take_respawn_snapshot() -> RespawnLoad {
    let raw_count = std::env::var(RESPAWN_COUNT_ENV).ok();
    std::env::remove_var(RESPAWN_COUNT_ENV);
    let env_count = parse_respawn_count_env(raw_count.as_deref());

    let Some(raw) = std::env::var_os(RESPAWN_STATE_ENV) else {
        return RespawnLoad {
            snapshot: None,
            count_floor: env_count,
            failed: false,
        };
    };
    std::env::remove_var(RESPAWN_STATE_ENV);

    let Some(expected_dir) = expected_runtime_dir() else {
        eprintln!("ucc-ui: respawn snapshot rejected (private XDG_RUNTIME_DIR unavailable)");
        return RespawnLoad {
            snapshot: None,
            count_floor: env_count,
            failed: true,
        };
    };
    let path = PathBuf::from(raw);
    let Some(bytes) = read_and_validate_respawn_file(&path, &expected_dir) else {
        return RespawnLoad {
            snapshot: None,
            count_floor: env_count,
            failed: true,
        };
    };
    match serde_json::from_slice::<crate::model::RespawnSnapshot>(&bytes) {
        Ok(snapshot) => {
            let count_floor = snapshot.respawn_count.max(env_count);
            RespawnLoad {
                snapshot: Some(snapshot),
                count_floor,
                failed: false,
            }
        }
        Err(err) => {
            eprintln!(
                "ucc-ui: failed to parse respawn snapshot {}: {err}",
                path.display()
            );
            RespawnLoad {
                snapshot: None,
                count_floor: env_count,
                failed: true,
            }
        }
    }
}

pub(super) fn sweep_stale_respawn_snapshots() {
    let Some(dir) = expected_runtime_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    // Comparing respawn snapshot mtime against current wall clock to expire stale files.
    #[allow(clippy::disallowed_methods)]
    let now = SystemTime::now();
    #[cfg(unix)]
    let euid = current_euid();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_respawn_filename(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Some(uid) = euid {
                if meta.uid() != uid {
                    continue;
                }
            } else {
                continue;
            }
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > RESPAWN_STALE_AGE);
        if is_stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub(super) fn respawn_process(
    snap: &crate::model::RespawnSnapshot,
) -> std::io::Result<std::process::Child> {
    let snap_path = write_respawn_snapshot(snap)?;
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut child = std::process::Command::new(exe);
        child.args(std::env::args_os().skip(1));
        for key in [
            "DRI_PRIME",
            "__NV_PRIME_RENDER_OFFLOAD",
            "__GLX_VENDOR_LIBRARY_NAME",
            "__EGL_VENDOR_LIBRARY_FILENAMES",
        ] {
            child.env_remove(key);
        }
        child.env(RESPAWN_COUNT_ENV, snap.respawn_count.to_string());
        if let Some(ref path) = snap_path {
            child.env(RESPAWN_STATE_ENV, path);
        } else {
            child.env_remove(RESPAWN_STATE_ENV);
        }
        child.spawn()
    });
    if spawned.is_err() {
        if let Some(ref path) = snap_path {
            let _ = std::fs::remove_file(path);
        }
    }
    spawned
}
