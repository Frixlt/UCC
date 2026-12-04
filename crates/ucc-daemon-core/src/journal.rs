// SPDX-License-Identifier: GPL-3.0-or-later
//! Durable append-only `TxJournal` with FNV-1a checksum (covering `schema_version`, `tx_id`,
//! and entry), safe `set_len` torn-tail recovery (never in-place `O_TRUNC`), ENOSPC rollback,
//! parent directory `fsync`, fail-closed downgrade guard, and atomic compaction (`M16.TRANS`, `C05`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use ucc_contracts::{compute_tx_outcome, JournalEntry, TxOutcome};

/// Schema version embedded in every `TxJournal` JSONL record (`C05`).
pub const TX_JOURNAL_SCHEMA_VERSION: u16 = 1;

/// Maximum journal size scanned during bounded startup replay (`C05`: 4 MiB).
pub const MAX_JOURNAL_BYTES: usize = 4 * 1024 * 1024;

/// Durable journal record persisted as a checksummed JSONL line (`C05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalRecordLine {
    schema_version: u16,
    tx_id: u64,
    checksum_fnv64: u64,
    entry: JournalEntry,
}

/// Minimal header used to detect future `schema_version` before full deserialization (fail-closed downgrade).
#[derive(Debug, Deserialize)]
struct SchemaHeader {
    schema_version: u16,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn entry_checksum(schema_version: u16, tx_id: u64, entry: &JournalEntry) -> io::Result<u64> {
    let mut payload = Vec::with_capacity(10);
    payload.extend_from_slice(&schema_version.to_le_bytes());
    payload.extend_from_slice(&tx_id.to_le_bytes());
    let json = serde_json::to_vec(entry)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.extend_from_slice(&json);
    Ok(fnv1a_64(&payload))
}

fn sync_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let dir = File::open(parent)?;
        dir.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Durable append-only `TxJournal` with per-record checksum, safe torn-tail recovery, and ENOSPC
/// simulation hook (`C05`).
pub struct TxJournal {
    path: PathBuf,
    inject_enospc: AtomicBool,
    lock: Mutex<()>,
}

/// Result of replaying `TxJournal` on startup (`C05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalReplayReport {
    pub valid_entries: Vec<(u64, JournalEntry)>,
    pub unresolved_tx_ids: Vec<u64>,
    pub max_tx_id: u64,
    pub truncated_torn_tail: bool,
}

impl TxJournal {
    /// Opens or creates a `TxJournal` at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            inject_enospc: AtomicBool::new(false),
            lock: Mutex::new(()),
        }
    }

    /// Returns the journal file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Enables or disables deterministic ENOSPC fault injection (for tests & Mode A).
    pub fn set_inject_enospc(&self, enabled: bool) {
        self.inject_enospc.store(enabled, Ordering::Release);
    }

    /// Persists a durable intent or state transition record before hardware dispatch (`C05`).
    ///
    /// Rolls back partial writes via `set_len(prev_len)` on I/O failure and `fsync`s the parent
    /// directory when creating a new journal file.
    pub fn append_durable(&self, tx_id: u64, entry: &JournalEntry) -> io::Result<()> {
        if self.inject_enospc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected ENOSPC on TxJournal::append_durable",
            ));
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let created = !self.path.exists();

        let record = JournalRecordLine {
            schema_version: TX_JOURNAL_SCHEMA_VERSION,
            tx_id,
            checksum_fnv64: entry_checksum(TX_JOURNAL_SCHEMA_VERSION, tx_id, entry)?,
            entry: entry.clone(),
        };
        let mut line = serde_json::to_string(&record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        line.push('\n');

        let mut opts = OpenOptions::new();
        opts.create(true).write(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        let prev_len = file.metadata()?.len();
        if prev_len.saturating_add(line.len() as u64) > MAX_JOURNAL_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!("TxJournal would exceed MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"),
            ));
        }

        if let Err(err) = file
            .write_all(line.as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = file.set_len(prev_len);
            let _ = file.sync_all();
            return Err(err);
        }
        if created || prev_len == 0 {
            sync_parent_dir(&self.path)?;
        }
        Ok(())
    }

    /// Replays the journal with bounded streaming reads, fail-closed future `schema_version`
    /// rejection, safe `set_len(valid_end_offset)` torn-tail truncation (never in-place `O_TRUNC`),
    /// and `max_tx_id` extraction (`C05`).
    pub fn replay_and_recover(&self) -> io::Result<JournalReplayReport> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.replay_and_recover_locked()
    }

    fn replay_and_recover_locked(&self) -> io::Result<JournalReplayReport> {
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(JournalReplayReport {
                    valid_entries: Vec::new(),
                    unresolved_tx_ids: Vec::new(),
                    max_tx_id: 0,
                    truncated_torn_tail: false,
                });
            }
            Err(e) => return Err(e),
        };

        let file_len = file.metadata()?.len();
        if file_len > MAX_JOURNAL_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "TxJournal size {file_len} exceeds MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"
                ),
            ));
        }

        let mut reader = BufReader::new(file);
        let mut valid_entries = Vec::new();
        let mut max_tx_id: u64 = 0;
        let mut valid_end_offset: u64 = 0;
        let mut current_offset: u64 = 0;
        let mut truncated_torn_tail = false;
        let mut line_num: usize = 0;
        let mut buf = Vec::new();

        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            line_num += 1;
            let next_offset = current_offset + n as u64;
            let at_eof = next_offset >= file_len;

            // Trim trailing \r\n for parsing; ignore pure whitespace lines.
            let line_str = match std::str::from_utf8(&buf) {
                Ok(s) => s.trim(),
                Err(_) if at_eof => {
                    truncated_torn_tail = true;
                    break;
                }
                Err(e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("non-UTF8 bytes in TxJournal line {line_num}: {e}"),
                    ));
                }
            };

            if line_str.is_empty() {
                current_offset = next_offset;
                valid_end_offset = next_offset;
                continue;
            }

            // Check schema_version BEFORE full deserialization so downgrade fails closed even on last line.
            if let Ok(hdr) = serde_json::from_str::<SchemaHeader>(line_str) {
                if hdr.schema_version != TX_JOURNAL_SCHEMA_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "unsupported TxJournal schema_version {}",
                            hdr.schema_version
                        ),
                    ));
                }
            }

            // A record at EOF without a trailing newline is an uncommitted/torn tail; truncate it so
            // the next append_durable() never concatenates two JSON objects onto one line.
            if at_eof && !buf.ends_with(b"\n") {
                truncated_torn_tail = true;
                break;
            }

            match serde_json::from_str::<JournalRecordLine>(line_str) {
                Ok(rec) => {
                    let expected_ck = entry_checksum(rec.schema_version, rec.tx_id, &rec.entry)?;
                    if rec.checksum_fnv64 != expected_ck {
                        if at_eof {
                            truncated_torn_tail = true;
                            break;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("corrupt TxJournal checksum at line {line_num}"),
                        ));
                    }
                    max_tx_id = max_tx_id.max(rec.tx_id);
                    valid_entries.push((rec.tx_id, rec.entry));
                    current_offset = next_offset;
                    valid_end_offset = next_offset;
                }
                Err(_) if at_eof => {
                    truncated_torn_tail = true;
                    break;
                }
                Err(err) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("corrupt TxJournal line {line_num}: {err}"),
                    ));
                }
            }
        }

        drop(reader);

        if truncated_torn_tail {
            // Safe in-place tail truncation: never calls O_TRUNC on the valid prefix.
            let file = OpenOptions::new().write(true).open(&self.path)?;
            file.set_len(valid_end_offset)?;
            file.sync_all()?;
        }

        // Collapse latest WriteState per (tx_id, op_id) to detect unresolved transactions.
        let mut latest: BTreeMap<(u64, u64), JournalEntry> = BTreeMap::new();
        for (tx_id, entry) in &valid_entries {
            latest.insert((*tx_id, entry.op_id.0), entry.clone());
        }
        let mut by_tx: BTreeMap<u64, Vec<JournalEntry>> = BTreeMap::new();
        for ((tx_id, _), entry) in latest {
            by_tx.entry(tx_id).or_default().push(entry);
        }
        let mut unresolved_tx_ids = Vec::new();
        for (tx_id, entries) in by_tx {
            let outcome = compute_tx_outcome(&entries);
            if matches!(outcome, TxOutcome::Unknown | TxOutcome::PartiallyApplied) {
                unresolved_tx_ids.push(tx_id);
            }
        }

        Ok(JournalReplayReport {
            valid_entries,
            unresolved_tx_ids,
            max_tx_id,
            truncated_torn_tail,
        })
    }

    /// Atomically compacts the journal to retain only `retain_tx_ids` (temp 0600 + `sync_all` + `rename` + dir `fsync`).
    pub fn compact(&self, retain_tx_ids: &[u64]) -> io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let report = self.replay_and_recover_locked()?;
        let retain: BTreeSet<u64> = retain_tx_ids.iter().copied().collect();

        let tmp_path = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        let write_and_rename = || -> io::Result<()> {
            let _ = fs::remove_file(&tmp_path);
            let mut opts = OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut tmp = opts.open(&tmp_path)?;
            for (tx_id, entry) in &report.valid_entries {
                if retain.contains(tx_id) {
                    let rec = JournalRecordLine {
                        schema_version: TX_JOURNAL_SCHEMA_VERSION,
                        tx_id: *tx_id,
                        checksum_fnv64: entry_checksum(TX_JOURNAL_SCHEMA_VERSION, *tx_id, entry)?,
                        entry: entry.clone(),
                    };
                    let line = serde_json::to_string(&rec)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    writeln!(tmp, "{line}")?;
                }
            }
            tmp.sync_all()?;
            drop(tmp);
            fs::rename(&tmp_path, &self.path)?;
            sync_parent_dir(&self.path)?;
            Ok(())
        };
        if let Err(err) = write_and_rename() {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}
