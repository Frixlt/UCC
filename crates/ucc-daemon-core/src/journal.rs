// SPDX-License-Identifier: GPL-3.0-or-later
//! Durable append-only `TxJournal` with FNV-1a checksum, schema version, torn-tail recovery,
//! and deterministic ENOSPC fault injection (`M16.TRANS`, `C05`).

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use ucc_contracts::{compute_tx_outcome, JournalEntry, TxOutcome};

/// Schema version embedded in every `TxJournal` JSONL record (`C05`).
pub const TX_JOURNAL_SCHEMA_VERSION: u16 = 1;

/// Durable journal record persisted as a checksummed JSONL line (`C05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct JournalRecordLine {
    schema_version: u16,
    tx_id: u64,
    checksum_fnv64: u64,
    entry: JournalEntry,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn entry_checksum(tx_id: u64, entry: &JournalEntry) -> Result<u64, io::Error> {
    let mut payload = tx_id.to_le_bytes().to_vec();
    let json = serde_json::to_vec(entry)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.extend_from_slice(&json);
    Ok(fnv1a_64(&payload))
}

/// Durable append-only `TxJournal` with per-record checksum, torn-tail recovery, and ENOSPC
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
    pub fn append_durable(&self, tx_id: u64, entry: &JournalEntry) -> io::Result<()> {
        if self.inject_enospc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected ENOSPC on TxJournal::append_durable",
            ));
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let record = JournalRecordLine {
            schema_version: TX_JOURNAL_SCHEMA_VERSION,
            tx_id,
            checksum_fnv64: entry_checksum(tx_id, entry)?,
            entry: entry.clone(),
        };
        let mut line = serde_json::to_string(&record)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        line.push('\n');

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.sync_data()?;
        Ok(())
    }

    /// Replays the journal, validating schema version and checksums, truncating a single torn tail
    /// line, and identifying any unresolved transactions (`C05`).
    pub fn replay_and_recover(&self) -> io::Result<JournalReplayReport> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.path.exists() {
            return Ok(JournalReplayReport {
                valid_entries: Vec::new(),
                unresolved_tx_ids: Vec::new(),
                truncated_torn_tail: false,
            });
        }
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let raw_lines: Vec<String> = reader.lines().collect::<io::Result<Vec<_>>>()?;

        let mut valid_entries = Vec::new();
        let mut clean_lines = Vec::new();
        let mut truncated_torn_tail = false;

        for (idx, line) in raw_lines.iter().enumerate() {
            let is_last = idx + 1 == raw_lines.len();
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<JournalRecordLine>(line) {
                Ok(rec) => {
                    if rec.schema_version != TX_JOURNAL_SCHEMA_VERSION {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "unsupported TxJournal schema_version {}",
                                rec.schema_version
                            ),
                        ));
                    }
                    let expected_ck = entry_checksum(rec.tx_id, &rec.entry)?;
                    if rec.checksum_fnv64 != expected_ck {
                        if is_last {
                            truncated_torn_tail = true;
                            break;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("corrupt TxJournal checksum at line {}", idx + 1),
                        ));
                    }
                    valid_entries.push((rec.tx_id, rec.entry));
                    clean_lines.push(line.clone());
                }
                Err(_) if is_last => {
                    truncated_torn_tail = true;
                    break;
                }
                Err(err) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("corrupt TxJournal line {}: {err}", idx + 1),
                    ));
                }
            }
        }

        if truncated_torn_tail {
            let mut file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.path)?;
            for l in &clean_lines {
                writeln!(file, "{l}")?;
            }
            file.sync_data()?;
        }

        // Collapse latest WriteState per (tx_id, op_id) to detect unresolved transactions.
        let mut latest: std::collections::BTreeMap<(u64, u64), JournalEntry> =
            std::collections::BTreeMap::new();
        for (tx_id, entry) in &valid_entries {
            latest.insert((*tx_id, entry.op_id.0), entry.clone());
        }
        let mut by_tx: std::collections::BTreeMap<u64, Vec<JournalEntry>> =
            std::collections::BTreeMap::new();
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
            truncated_torn_tail,
        })
    }
}
