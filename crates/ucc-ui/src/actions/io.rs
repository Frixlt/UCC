// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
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

/// Open an existing regular file with `libc::O_NOFOLLOW | libc::O_CLOEXEC` on Unix.
// RATIONALE: Single audited file-open wrapper in `ucc-ui` enforcing symlink refusal.
#[allow(clippy::disallowed_methods)]
fn open_readonly_nofollow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    opts.open(path)
}

/// Create a brand-new sibling temporary file with `O_NOFOLLOW | O_CLOEXEC` on Unix.
// RATIONALE: Single audited temp-file creation wrapper in `ucc-ui`.
#[allow(clippy::disallowed_methods)]
fn create_new_nofollow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    opts.open(path)
}

/// Read a regular file safely with `O_NOFOLLOW` and a strict payload size cap.
pub(super) fn read_file(path: &str) -> Option<String> {
    let expanded = if let Some(rest) = path.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(|h| Path::new(&h).join(rest))
            .unwrap_or_else(|| Path::new(path).to_path_buf())
    } else {
        Path::new(path).to_path_buf()
    };
    let file = open_readonly_nofollow(&expanded).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let canonical = fs::canonicalize(&expanded).ok()?;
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
/// Stages the complete payload in a sibling temporary file opened with `O_NOFOLLOW`,
/// flushes it with `sync_all()`, and atomically publishes it via `fs::hard_link`
/// (which fails with `AlreadyExists` if the target exists — no TOCTOU probe needed).
// RATIONALE: Nonce uses wall-clock nanos strictly for unique sibling temp filenames.
#[allow(clippy::disallowed_methods)]
pub(super) fn write_file_new_atomic(path: &str, bytes: &[u8]) -> Option<()> {
    let target = Path::new(path);
    if target.as_os_str().is_empty() {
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

    let mut file = create_new_nofollow(&tmp_path).ok()?;
    let guard = TempFile(tmp_path.clone());
    file.write_all(bytes).ok()?;
    file.sync_all().ok()?;
    drop(file);

    fs::hard_link(&tmp_path, target).ok()?;
    drop(guard);
    if let Ok(dir) = open_readonly_nofollow(parent) {
        let _ = dir.sync_all();
    }
    Some(())
}
