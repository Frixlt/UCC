// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const BLOCKED_PREFIXES: [&str; 3] = ["/sys", "/proc", "/dev"];
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Removes a sibling temporary file automatically on early return or failure.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Read a regular file safely with a strict payload size cap.
///
/// Opens the file descriptor first, verifies `metadata().is_file()` on the open
/// descriptor to prevent TOCTOU swaps to special files, rejects canonical paths
/// under `/sys`, `/proc`, or `/dev`, and caps the read at
/// `ucc_dbus::MAX_JSON_PAYLOAD_BYTES + 1`.
///
/// O_NOFOLLOW hook: `libc` is not currently a dependency of `ucc-ui`, so
/// `OpenOptionsExt::custom_flags` with `libc::O_NOFOLLOW` is not wired here.
/// Hardcoded octal flag literals are forbidden by architecture checks; once the
/// orchestrator adds `libc` for Unix targets, attach `libc::O_NOFOLLOW` via
/// `std::os::unix::fs::OpenOptionsExt` before opening `path`.
pub(super) fn read_file(path: &str) -> Option<String> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let canonical = fs::canonicalize(path).ok()?;
    if BLOCKED_PREFIXES.iter().any(|p| canonical.starts_with(p)) {
        return None;
    }
    let mut s = String::new();
    file.take(ucc_dbus::MAX_JSON_PAYLOAD_BYTES as u64 + 1)
        .read_to_string(&mut s)
        .ok()?;
    (s.len() <= ucc_dbus::MAX_JSON_PAYLOAD_BYTES).then_some(s)
}

/// Write bytes to a new file atomically without overwriting an existing target.
///
/// Stages the complete payload in a sibling temporary file in the same
/// directory, flushes it with `sync_all()`, and links it into place via
/// `fs::hard_link`, which fails cleanly if the destination already exists
/// (preserving `File::create_new` semantics with no partial files on disk).
pub(super) fn write_file_new_atomic(path: &str, bytes: &[u8]) -> Option<()> {
    let target = Path::new(path);
    if target.as_os_str().is_empty() || target.exists() {
        return None;
    }
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = target.file_name()?.to_string_lossy();
    let pid = std::process::id();
    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{nanos}.{nonce}.tmp"));

    let mut file = File::create_new(&tmp_path).ok()?;
    let guard = TempFile(tmp_path.clone());
    file.write_all(bytes).ok()?;
    file.sync_all().ok()?;
    drop(file);

    fs::hard_link(&tmp_path, target).ok()?;
    drop(guard);
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Some(())
}
