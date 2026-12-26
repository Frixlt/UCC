// SPDX-License-Identifier: GPL-3.0-or-later
//! Low-level safe file I/O, FNV-1a checksum encoding, schema validation, and `boot_id`
//! serialization helpers for [`crate::journal::TxJournal`] (`A1-RC-002`, `F-05`, `F-36`).

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ucc_contracts::{JournalEntry, WriteState};

use crate::journal::TX_JOURNAL_SCHEMA_VERSION;

#[cfg(unix)]
const fn o_nofollow_flag() -> i32 {
    libc::O_NOFOLLOW
}

#[cfg(unix)]
const fn o_nonblock_flag() -> i32 {
    libc::O_NONBLOCK
}

#[cfg(windows)]
const WIN_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const WIN_FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const WIN_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// Verifies via `fstat` (`File::metadata`) that an opened handle refers to a regular file
/// (rejecting FIFOs, symlinks, reparse points, directories, sockets, and device nodes — `F-36`).
pub(super) fn verify_regular_file(file: &File, path: &Path) -> io::Result<Metadata> {
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "TxJournal path '{}' is a Windows reparse point",
                    path.display()
                ),
            ));
        }
    }
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("TxJournal path '{}' is not a regular file", path.display()),
        ));
    }
    Ok(meta)
}

/// Opens an existing journal file for reading with `O_NOFOLLOW | O_NONBLOCK` (Unix) or
/// `FILE_FLAG_OPEN_REPARSE_POINT` (Windows) + regular-file verification (`F-36`, `W2-P1-13`).
pub(super) fn open_journal_read(path: &Path) -> io::Result<(File, Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(o_nofollow_flag() | o_nonblock_flag() | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC wrapper
    let file = opts.open(path)?;
    let meta = verify_regular_file(&file, path)?;
    Ok((file, meta))
}

/// Opens or creates a journal file for appending with mode `0600`, `O_NOFOLLOW | O_NONBLOCK` (Unix)
/// or `FILE_FLAG_OPEN_REPARSE_POINT` (Windows), and regular-file verification (`F-36`, `W2-P1-13`).
pub(super) fn open_journal_append(path: &Path) -> io::Result<(File, Metadata)> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(o_nofollow_flag() | o_nonblock_flag());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK wrapper
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        let mut b = fs::DirBuilder::new();
                        b.recursive(true).mode(0o700);
                        b.create(parent)?;
                    }
                    #[cfg(not(unix))]
                    {
                        fs::create_dir_all(parent)?;
                    }
                }
            }
            #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK wrapper retry after mkdir
            opts.open(path)?
        }
        Err(e) => return Err(e),
    };
    let meta = verify_regular_file(&file, path)?;
    Ok((file, meta))
}

/// Opens an existing journal file for in-place `set_len` torn-tail truncation with
/// `O_NOFOLLOW | O_NONBLOCK` (Unix) or `FILE_FLAG_OPEN_REPARSE_POINT` (Windows) (`F-36`).
pub(super) fn open_journal_write_existing(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(o_nofollow_flag() | o_nonblock_flag());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK wrapper
    let file = opts.open(path)?;
    verify_regular_file(&file, path)?;
    Ok(file)
}

/// Creates a unique sibling temporary file for atomic compaction using `create_new(true)`,
/// mode `0600`, `O_NOFOLLOW | O_NONBLOCK` (Unix) or `FILE_FLAG_OPEN_REPARSE_POINT` (Windows).
pub(super) fn create_compact_temp(path: &Path) -> io::Result<(PathBuf, File)> {
    static COMPACT_SEQ: AtomicU64 = AtomicU64::new(0);
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(o_nofollow_flag() | o_nonblock_flag());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
    }
    for _ in 0..64 {
        let seq = COMPACT_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(format!(".tmp.{}.{seq}", std::process::id()));
        let candidate = PathBuf::from(tmp_os);
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_NONBLOCK temp file creation
        match opts.open(&candidate) {
            Ok(f) => {
                verify_regular_file(&f, &candidate)?;
                return Ok((candidate, f));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique journal compaction temp file",
    ))
}

/// Syncs `path`'s parent directory on Unix and Windows, propagating errors (`F-36`, `W2-P2-8`).
pub(super) fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_DIRECTORY parent dir sync
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(
                o_nofollow_flag() | libc::O_DIRECTORY | libc::O_CLOEXEC | o_nonblock_flag(),
            )
            .open(parent)?;
        if !dir.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("TxJournal parent '{}' is not a directory", parent.display()),
            ));
        }
        dir.sync_all()?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const ERROR_INVALID_FUNCTION: i32 = 1;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_NOT_SUPPORTED: i32 = 50;
        let flags = WIN_FILE_FLAG_BACKUP_SEMANTICS | WIN_FILE_FLAG_OPEN_REPARSE_POINT;
        #[allow(clippy::disallowed_methods)]
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT parent dir sync
        let dir = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(parent)
            .or_else(|err| {
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED)
                ) {
                    #[allow(clippy::disallowed_methods)]
                    // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT read-only fallback
                    OpenOptions::new()
                        .read(true)
                        .custom_flags(flags)
                        .open(parent)
                } else {
                    Err(err)
                }
            })?;
        let meta = dir.metadata()?;
        if (meta.file_attributes() & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "TxJournal parent '{}' is not a regular directory",
                    parent.display()
                ),
            ));
        }
        match dir.sync_all() {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_INVALID_FUNCTION | ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED)
                ) => {}
            Err(err) => return Err(err),
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = parent;
    }
    Ok(())
}

/// Atomically renames `from` to `to` within their shared parent directory using `dirfd` + `renameat`
/// on Unix (`O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`) to avoid path-based TOCTOU.
pub(crate) fn rename_in_parent_dir(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let parent = match to.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let from_parent = match from.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if from_parent != parent {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rename_in_parent_dir requires source and destination in the same directory",
            ));
        }
        let from_name = from.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "source path missing file name")
        })?;
        let to_name = to.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination path missing file name",
            )
        })?;
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_DIRECTORY dirfd for renameat
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(
                o_nofollow_flag() | libc::O_DIRECTORY | libc::O_CLOEXEC | o_nonblock_flag(),
            )
            .open(parent)?;
        nix::fcntl::renameat(&dir, from_name, &dir, to_name).map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        fs::rename(from, to)
    }
}

/// Removes `path` from its parent directory using `dirfd` + `unlinkat` on Unix
/// (`O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`) to avoid path-based TOCTOU.
pub(crate) fn unlink_in_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path missing file name"))?;
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_DIRECTORY dirfd for unlinkat
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(
                o_nofollow_flag() | libc::O_DIRECTORY | libc::O_CLOEXEC | o_nonblock_flag(),
            )
            .open(parent)?;
        nix::unistd::unlinkat(&dir, name, nix::unistd::UnlinkatFlags::NoRemoveDir)
            .map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        fs::remove_file(path)
    }
}

/// Encodes a 16-byte `boot_id` as 32 lowercase ASCII hex bytes.
pub(super) fn format_boot_id_hex(boot_id: &[u8; 16]) -> [u8; 32] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 32];
    for (i, &b) in boot_id.iter().enumerate() {
        out[i * 2] = HEX[usize::from(b >> 4)];
        out[i * 2 + 1] = HEX[usize::from(b & 0x0f)];
    }
    out
}

/// Serde adapter for `Option<[u8; 16]>` encoded as a 32-char lowercase hex string (`F-05`).
pub(super) mod boot_id_hex_opt {
    use serde::{de, Deserializer, Serializer};

    use super::format_boot_id_hex;

    pub fn serialize<S: Serializer>(val: &Option<[u8; 16]>, ser: S) -> Result<S::Ok, S::Error> {
        match val {
            Some(bytes) => {
                let hex = format_boot_id_hex(bytes);
                let s = std::str::from_utf8(&hex).unwrap_or("");
                ser.serialize_str(s)
            }
            None => ser.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<[u8; 16]>, D::Error> {
        let opt: Option<String> = serde::Deserialize::deserialize(de)?;
        let Some(s) = opt else {
            return Ok(None);
        };
        if s.len() != 32 {
            return Err(de::Error::custom(format!(
                "invalid boot_id hex length {} (expected 32)",
                s.len()
            )));
        }
        let mut out = [0u8; 16];
        let raw = s.as_bytes();
        for i in 0..16 {
            let hi = decode_nibble(raw[i * 2])
                .ok_or_else(|| de::Error::custom("invalid hex digit in boot_id"))?;
            let lo = decode_nibble(raw[i * 2 + 1])
                .ok_or_else(|| de::Error::custom("invalid hex digit in boot_id"))?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Some(out))
    }

    const fn decode_nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
}

/// Streaming 64-bit FNV-1a hasher for per-record journal checksums.
struct Fnv1a64(u64);

impl Fnv1a64 {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    #[inline]
    fn update(&mut self, bytes: &[u8]) {
        let mut hash = self.0;
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = hash;
    }

    #[inline]
    const fn finish(self) -> u64 {
        self.0
    }
}

impl Write for Fnv1a64 {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn entry_checksum(
    schema_version: u16,
    tx_id: u64,
    boot_id: Option<&[u8; 16]>,
    entry: &JournalEntry,
) -> io::Result<u64> {
    let mut hasher = Fnv1a64::new();
    hasher.update(&schema_version.to_le_bytes());
    hasher.update(&tx_id.to_le_bytes());
    if let Some(bid) = boot_id {
        hasher.update(bid);
    }
    serde_json::to_writer(&mut hasher, entry)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(hasher.finish())
}

pub(super) fn encode_record_line(
    tx_id: u64,
    boot_id: Option<&[u8; 16]>,
    entry: &JournalEntry,
    entry_buf: &mut Vec<u8>,
    out_buf: &mut Vec<u8>,
) -> io::Result<()> {
    entry_buf.clear();
    serde_json::to_writer(&mut *entry_buf, entry)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut hasher = Fnv1a64::new();
    hasher.update(&TX_JOURNAL_SCHEMA_VERSION.to_le_bytes());
    hasher.update(&tx_id.to_le_bytes());
    if let Some(bid) = boot_id {
        hasher.update(bid);
    }
    hasher.update(entry_buf);
    let checksum = hasher.finish();
    write!(
        out_buf,
        "{{\"schema_version\":{TX_JOURNAL_SCHEMA_VERSION},\"tx_id\":{tx_id},\"checksum_fnv64\":{checksum}"
    )?;
    if let Some(bid) = boot_id {
        let hex = format_boot_id_hex(bid);
        out_buf.extend_from_slice(b",\"boot_id\":\"");
        out_buf.extend_from_slice(&hex);
        out_buf.push(b'"');
    }
    out_buf.extend_from_slice(b",\"entry\":");
    out_buf.extend_from_slice(entry_buf);
    out_buf.extend_from_slice(b"}\n");
    Ok(())
}

pub(super) fn check_incompatible_schema_value(line_str: &str) -> io::Result<()> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(line_str) {
        if let Some(sv) = val.get("schema_version") {
            if sv.as_u64() != Some(u64::from(TX_JOURNAL_SCHEMA_VERSION)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported TxJournal schema_version {sv}"),
                ));
            }
        }
    }
    Ok(())
}

fn find_top_level_json_key_ends(s: &str, target_key: &str) -> Vec<usize> {
    let mut matches = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'{') {
        return matches;
    }
    i += 1;
    let mut stack: Vec<u8> = vec![b'}'];
    let mut in_string = false;
    let mut escaped = false;
    let mut expecting_key = true;
    let mut key_start: Option<usize> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
                if let Some(start) = key_start.take() {
                    let raw = &s[start..i];
                    let key_matches = if raw.as_bytes().contains(&b'\\') {
                        serde_json::from_str::<String>(&s[start - 1..=i])
                            .ok()
                            .as_deref()
                            == Some(target_key)
                    } else {
                        raw == target_key
                    };
                    if key_matches {
                        matches.push(i + 1);
                    }
                }
            }
        } else {
            match b {
                b'{' => {
                    stack.push(b'}');
                    expecting_key = false;
                }
                b'[' => {
                    stack.push(b']');
                    expecting_key = false;
                }
                b'}' | b']' => {
                    if stack.pop() != Some(b) || stack.is_empty() {
                        return matches;
                    }
                }
                b',' => {
                    if stack.len() == 1 {
                        expecting_key = true;
                    }
                }
                b':' => {
                    if stack.len() == 1 {
                        expecting_key = false;
                    }
                }
                b'"' => {
                    in_string = true;
                    if stack.len() == 1 && expecting_key {
                        key_start = Some(i + 1);
                        expecting_key = false;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    matches
}

pub(super) fn check_incompatible_schema_prefix(line_str: &str) -> io::Result<()> {
    check_incompatible_schema_value(line_str)?;
    for after_key in find_top_level_json_key_ends(line_str, "schema_version") {
        let rest = line_str[after_key..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            let val_part = after_colon.trim_start();
            if !val_part.is_empty() {
                let first = val_part.chars().next().unwrap_or_default();
                if !first.is_ascii_digit() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported non-integer TxJournal schema_version",
                    ));
                }
                let digits: String = val_part.chars().take_while(char::is_ascii_digit).collect();
                if (digits.len() > 1 && digits.starts_with('0'))
                    || digits.parse::<u16>().ok() != Some(TX_JOURNAL_SCHEMA_VERSION)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported TxJournal schema_version {digits}"),
                    ));
                }
                if let Some(next_ch) = val_part[digits.len()..].chars().next() {
                    if !matches!(next_ch, ',' | '}' | ' ' | '\t' | '\r' | '\n') {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "unsupported TxJournal schema_version token '{digits}{next_ch}'"
                            ),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Returns `true` iff `target` is reachable from `from` along 1+ directed edges of
/// `WriteState::can_transition_to` (strict 11-state C05 DAG).
pub(super) fn write_state_reachable(from: WriteState, target: WriteState) -> bool {
    const ALL: [WriteState; 11] = [
        WriteState::NotStarted,
        WriteState::Dispatched,
        WriteState::ConfirmedApplied,
        WriteState::ConfirmedNotApplied,
        WriteState::OutcomeUnknown,
        WriteState::CompensationPending,
        WriteState::Compensated,
        WriteState::CompensationUnknown,
        WriteState::CompensationFailed,
        WriteState::CompensationConflict,
        WriteState::Superseded,
    ];
    let mut visited = [false; 11];
    let mut stack = [WriteState::NotStarted; 11];
    let mut top = 1usize;
    stack[0] = from;
    while top > 0 {
        top -= 1;
        let cur = stack[top];
        for (idx, &cand) in ALL.iter().enumerate() {
            if cur.can_transition_to(cand) {
                if cand == target {
                    return true;
                }
                if !visited[idx] {
                    visited[idx] = true;
                    stack[top] = cand;
                    top += 1;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_top_level_json_key_ends_decodes_escaped_keys() {
        let escaped = r#"{"\u0073chema_version": 999}"#;
        let ends = find_top_level_json_key_ends(escaped, "schema_version");
        assert_eq!(ends.len(), 1);
        assert!(escaped[ends[0]..].starts_with(':'));
        assert!(check_incompatible_schema_prefix(escaped).is_err());
    }

    #[test]
    fn check_incompatible_schema_prefix_rejects_leading_zeros() {
        let leading_zero = format!(r#"{{"schema_version": 0{TX_JOURNAL_SCHEMA_VERSION}}}"#);
        assert!(check_incompatible_schema_prefix(&leading_zero).is_err());
        let valid = format!(r#"{{"schema_version": {TX_JOURNAL_SCHEMA_VERSION}}}"#);
        assert!(check_incompatible_schema_prefix(&valid).is_ok());
    }

    #[test]
    fn dirfd_rename_and_unlink_work_in_same_parent_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("tmp.jsonl");
        let dst = dir.path().join("final.jsonl");
        fs::write(&src, b"payload").expect("write");
        rename_in_parent_dir(&src, &dst).expect("renameat");
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).expect("read"), b"payload");
        unlink_in_parent_dir(&dst).expect("unlinkat");
        assert!(!dst.exists());
    }
}
