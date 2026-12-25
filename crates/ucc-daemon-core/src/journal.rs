// SPDX-License-Identifier: GPL-3.0-or-later
//! Durable append-only `TxJournal` with FNV-1a checksum (covering `schema_version`, `tx_id`,
//! optional `boot_id`, and entry), safe `set_len` torn-tail recovery (never in-place `O_TRUNC`),
//! `O_NOFOLLOW | O_NONBLOCK` + `fstat` regular-file verification, ENOSPC rollback, parent
//! directory `fsync`, fail-closed downgrade guard, and atomic compaction (`M16.TRANS`, `C05`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use ucc_contracts::{
    compute_tx_outcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
};

#[path = "journal_io.rs"]
pub(crate) mod journal_io;

/// Schema version embedded in every `TxJournal` JSONL record (`C05`).
pub const TX_JOURNAL_SCHEMA_VERSION: u16 = 1;

/// Maximum journal size scanned during bounded startup replay (`C05`: 4 MiB).
pub const MAX_JOURNAL_BYTES: usize = 4 * 1024 * 1024;

/// Durable journal record persisted as a checksummed JSONL line (`C05`, `F-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalRecordLine {
    schema_version: u16,
    tx_id: u64,
    checksum_fnv64: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "journal_io::boot_id_hex_opt"
    )]
    boot_id: Option<[u8; 16]>,
    entry: JournalEntry,
}

#[derive(Default)]
struct AppendScratch {
    entry_buf: Vec<u8>,
    batch_buf: Vec<u8>,
}

/// Durable append-only `TxJournal` with per-record checksum, optional `boot_id` tagging (`F-05`),
/// `O_NOFOLLOW | O_NONBLOCK` + `fstat` file safety (`F-36`), safe torn-tail recovery, and ENOSPC
/// simulation hook (`C05`).
pub struct TxJournal {
    path: PathBuf,
    boot_id: Option<[u8; 16]>,
    inject_enospc: AtomicBool,
    lock: Mutex<AppendScratch>,
}

/// Result of replaying `TxJournal` on startup (`C05`, `F-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalReplayReport {
    pub valid_entries: Vec<(u64, JournalEntry)>,
    pub unresolved_tx_ids: Vec<u64>,
    /// Unresolved transactions recorded in a different (or legacy unattributed) boot (`F-05`).
    pub unresolved_prior_boot_tx_ids: Vec<u64>,
    /// Unresolved transactions recorded in the current boot (`F-05`).
    pub unresolved_current_boot_tx_ids: Vec<u64>,
    /// Recorded `boot_id` per transaction ID (absent for legacy v1 records without `boot_id`).
    pub tx_boot_ids: BTreeMap<u64, [u8; 16]>,
    pub max_tx_id: u64,
    pub truncated_torn_tail: bool,
}

impl TxJournal {
    /// Opens or creates a `TxJournal` at `path` (legacy mode without `boot_id` tagging).
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            boot_id: None,
            inject_enospc: AtomicBool::new(false),
            lock: Mutex::new(AppendScratch::default()),
        }
    }

    /// Opens or creates a `TxJournal` at `path` bound to the current boot's 16-byte `boot_id` (`F-05`).
    #[must_use]
    pub fn new_with_boot_id(path: impl Into<PathBuf>, boot_id: [u8; 16]) -> Self {
        Self {
            path: path.into(),
            boot_id: (boot_id != [0u8; 16]).then_some(boot_id),
            inject_enospc: AtomicBool::new(false),
            lock: Mutex::new(AppendScratch::default()),
        }
    }

    /// Attaches a 16-byte `boot_id` to this `TxJournal` instance (`F-05`).
    #[must_use]
    pub fn with_boot_id(mut self, boot_id: [u8; 16]) -> Self {
        self.boot_id = (boot_id != [0u8; 16]).then_some(boot_id);
        self
    }

    /// Returns the configured `boot_id`, if any (`F-05`).
    #[must_use]
    pub fn boot_id(&self) -> Option<[u8; 16]> {
        self.boot_id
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
        self.append_durable_batch(tx_id, std::slice::from_ref(entry))
    }

    /// Persists a non-interleaved batch of records in a single `write_all` + `sync_all` (`C05`).
    ///
    /// Rolls back the entire batch via `set_len(prev_len)` on I/O failure.
    pub fn append_durable_batch(&self, tx_id: u64, entries: &[JournalEntry]) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        if self.inject_enospc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected ENOSPC on TxJournal::append_durable",
            ));
        }
        struct ScratchCleanup<'a>(&'a mut AppendScratch);
        impl Drop for ScratchCleanup<'_> {
            fn drop(&mut self) {
                self.0.entry_buf.clear();
                self.0.batch_buf.clear();
                if self.0.entry_buf.capacity() > 64 * 1024 {
                    self.0.entry_buf.shrink_to(64 * 1024);
                }
                if self.0.batch_buf.capacity() > 64 * 1024 {
                    self.0.batch_buf.shrink_to(64 * 1024);
                }
            }
        }
        let mut scratch_guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let cleanup = ScratchCleanup(&mut scratch_guard);
        let AppendScratch {
            entry_buf,
            batch_buf,
        } = &mut *cleanup.0;
        entry_buf.clear();
        batch_buf.clear();
        for entry in entries {
            journal_io::encode_record_line(
                tx_id,
                self.boot_id.as_ref(),
                entry,
                entry_buf,
                batch_buf,
            )?;
        }
        let (mut file, meta) = journal_io::open_journal_append(&self.path)?;
        let prev_len = meta.len();
        if prev_len.saturating_add(batch_buf.len() as u64) > MAX_JOURNAL_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!("TxJournal would exceed MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"),
            ));
        }

        if let Err(err) = file
            .write_all(batch_buf)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                if prev_len == 0 {
                    journal_io::sync_parent_dir(&self.path)
                } else {
                    Ok(())
                }
            })
        {
            let _ = file.set_len(prev_len);
            let _ = file.sync_all();
            return Err(err);
        }
        Ok(())
    }

    /// Replays the journal with bounded streaming reads, fail-closed future `schema_version`
    /// rejection, safe `set_len(valid_end_offset)` torn-tail truncation (never in-place `O_TRUNC`),
    /// `boot_id` partitioning (`F-05`), and `max_tx_id` extraction (`C05`).
    pub fn replay_and_recover(&self) -> io::Result<JournalReplayReport> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.replay_and_recover_locked()
    }

    /// Replays the journal and also returns the union of unresolved resource keys across all
    /// unresolved transactions (`W5-15`).
    pub(crate) fn replay_and_recover_with_resources(
        &self,
    ) -> io::Result<(JournalReplayReport, BTreeSet<String>)> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (report, unresolved_map, _) = self.replay_and_recover_with_unresolved_locked()?;
        let mut resources: BTreeSet<String> = BTreeSet::new();
        for (tx_id, res_set) in unresolved_map {
            if res_set.is_empty() {
                resources.insert(format!("__tx_barrier_unclosed__:{tx_id}"));
            } else {
                resources.extend(res_set);
            }
        }
        Ok((report, resources))
    }

    #[allow(clippy::type_complexity)]
    fn replay_and_recover_with_unresolved_locked(
        &self,
    ) -> io::Result<(
        JournalReplayReport,
        BTreeMap<u64, BTreeSet<String>>,
        BTreeMap<u64, Vec<u64>>,
    )> {
        let (file, meta) = match journal_io::open_journal_read(&self.path) {
            Ok(pair) => pair,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((
                    JournalReplayReport {
                        valid_entries: Vec::new(),
                        unresolved_tx_ids: Vec::new(),
                        unresolved_prior_boot_tx_ids: Vec::new(),
                        unresolved_current_boot_tx_ids: Vec::new(),
                        tx_boot_ids: BTreeMap::new(),
                        max_tx_id: 0,
                        truncated_torn_tail: false,
                    },
                    BTreeMap::new(),
                    BTreeMap::new(),
                ));
            }
            Err(e) => return Err(e),
        };

        let file_len = meta.len();
        if file_len > MAX_JOURNAL_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "TxJournal size {file_len} exceeds MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"
                ),
            ));
        }

        let mut reader = BufReader::new(std::io::Read::take(file, MAX_JOURNAL_BYTES as u64 + 1));
        let mut valid_entries = Vec::new();
        let mut tx_boot_ids: BTreeMap<u64, [u8; 16]> = BTreeMap::new();
        let mut seen_boot_ids: BTreeMap<u64, Option<[u8; 16]>> = BTreeMap::new();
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
            if next_offset > MAX_JOURNAL_BYTES as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "TxJournal read offset {next_offset} exceeds MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"
                    ),
                ));
            }
            let at_eof = next_offset >= file_len;

            let line_str = match std::str::from_utf8(&buf) {
                Ok(s) => s.trim(),
                Err(e) if at_eof && !buf.ends_with(b"\n") => {
                    if let Ok(prefix) = std::str::from_utf8(&buf[..e.valid_up_to()]) {
                        journal_io::check_incompatible_schema_prefix(prefix)?;
                    }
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

            if at_eof && !buf.ends_with(b"\n") {
                journal_io::check_incompatible_schema_prefix(line_str)?;
                truncated_torn_tail = true;
                break;
            }

            match serde_json::from_str::<JournalRecordLine>(line_str) {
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
                    let expected_ck = journal_io::entry_checksum(
                        rec.schema_version,
                        rec.tx_id,
                        rec.boot_id.as_ref(),
                        &rec.entry,
                    )?;
                    if rec.checksum_fnv64 != expected_ck {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("corrupt TxJournal checksum at line {line_num}"),
                        ));
                    }
                    if let Some(&prev_bid) = seen_boot_ids.get(&rec.tx_id) {
                        if prev_bid != rec.boot_id {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("inconsistent boot_id within TxJournal tx={}", rec.tx_id),
                            ));
                        }
                    } else {
                        seen_boot_ids.insert(rec.tx_id, rec.boot_id);
                        if let Some(bid) = rec.boot_id {
                            tx_boot_ids.insert(rec.tx_id, bid);
                        }
                    }
                    max_tx_id = max_tx_id.max(rec.tx_id);
                    valid_entries.push((rec.tx_id, rec.entry));
                    current_offset = next_offset;
                    valid_end_offset = next_offset;
                }
                Err(err) => {
                    journal_io::check_incompatible_schema_value(line_str)?;
                    if serde_json::from_str::<serde_json::Value>(line_str).is_ok() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "incompatible or corrupt TxJournal JSON at line {line_num}: {err}"
                            ),
                        ));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("corrupt TxJournal line {line_num}: {err}"),
                    ));
                }
            }
        }

        if truncated_torn_tail {
            // Safe in-place tail truncation: never calls O_TRUNC on the valid prefix.
            // On Unix, keep `reader` open across `open_journal_write_existing` and the
            // `(st_dev, st_ino)` check so the kernel pins the original inode and cannot
            // recycle `st_ino` across an unlink+create race before identity is verified.
            #[cfg(unix)]
            let file = {
                use std::os::unix::fs::MetadataExt;
                let read_meta = reader.get_ref().get_ref().metadata()?;
                let read_identity = (read_meta.dev(), read_meta.ino());
                let file = journal_io::open_journal_write_existing(&self.path)?;
                let write_meta = file.metadata()?;
                if (write_meta.dev(), write_meta.ino()) != read_identity {
                    return Err(io::Error::other(
                        "TxJournal replaced concurrently before torn-tail truncation",
                    ));
                }
                drop(reader);
                file
            };
            #[cfg(not(unix))]
            let file = {
                drop(reader);
                journal_io::open_journal_write_existing(&self.path)?
            };
            file.set_len(valid_end_offset)?;
            file.sync_all()?;
        } else {
            drop(reader);
        }

        let (unresolved_resources, covering_txs) = Self::classify_unresolved(&valid_entries)?;
        let unresolved_tx_ids: Vec<u64> = unresolved_resources.keys().copied().collect();
        let mut unresolved_prior_boot_tx_ids = Vec::new();
        let mut unresolved_current_boot_tx_ids = Vec::new();
        for &tx_id in &unresolved_tx_ids {
            let rec_boot = tx_boot_ids.get(&tx_id).copied();
            let is_current_boot = match (rec_boot, self.boot_id) {
                (Some(r), Some(s)) => r != [0u8; 16] && s != [0u8; 16] && r == s,
                (None, None) => true,
                _ => false,
            };
            if is_current_boot {
                unresolved_current_boot_tx_ids.push(tx_id);
            } else {
                unresolved_prior_boot_tx_ids.push(tx_id);
            }
        }

        Ok((
            JournalReplayReport {
                valid_entries,
                unresolved_tx_ids,
                unresolved_prior_boot_tx_ids,
                unresolved_current_boot_tx_ids,
                tx_boot_ids,
                max_tx_id,
                truncated_torn_tail,
            },
            unresolved_resources,
            covering_txs,
        ))
    }

    #[allow(clippy::type_complexity)]
    fn classify_unresolved(
        valid_entries: &[(u64, JournalEntry)],
    ) -> io::Result<(BTreeMap<u64, BTreeSet<String>>, BTreeMap<u64, Vec<u64>>)> {
        let mut latest: BTreeMap<(u64, u64), (WriteState, bool, &str, u64)> = BTreeMap::new();
        for (tx_id, entry) in valid_entries {
            let key = (*tx_id, entry.op_id.0);
            let is_mut = matches!(
                entry.state,
                WriteState::Dispatched | WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
            );
            match latest.entry(key) {
                std::collections::btree_map::Entry::Occupied(mut occ) => {
                    let (st, mutated, res, rev) = occ.get_mut();
                    if *res != entry.resource.0.as_str() || *rev != entry.expected_resource_rev {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "immutable op identity changed for tx={} op={}: ({}, rev={}) -> ({}, rev={})",
                                tx_id, entry.op_id.0, *res, *rev, entry.resource.0, entry.expected_resource_rev
                            ),
                        ));
                    }
                    if *st != entry.state && !journal_io::write_state_reachable(*st, entry.state) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "invalid WriteState transition {:?} -> {:?} for tx={} op={}",
                                *st, entry.state, tx_id, entry.op_id.0
                            ),
                        ));
                    }
                    *st = entry.state;
                    *mutated |= is_mut;
                }
                std::collections::btree_map::Entry::Vacant(vac) => {
                    vac.insert((
                        entry.state,
                        is_mut,
                        entry.resource.0.as_str(),
                        entry.expected_resource_rev,
                    ));
                }
            }
        }
        let mut unresolved_resources: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
        let mut covering_txs: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        let mut cur_tx: Option<u64> = None;
        let mut cur_has_uncompensated_superseded = false;
        let mut scratch: Vec<JournalEntry> = Vec::new();
        let flush_tx = |prev_tx: u64,
                        scratch: &[JournalEntry],
                        has_uncomp_superseded: bool,
                        unresolved_resources: &mut BTreeMap<u64, BTreeSet<String>>,
                        covering_txs: &mut BTreeMap<u64, Vec<u64>>| {
            let outcome = compute_tx_outcome(scratch);
            if has_uncomp_superseded
                || matches!(outcome, TxOutcome::Unknown | TxOutcome::PartiallyApplied)
            {
                let res_set: BTreeSet<String> = scratch
                    .iter()
                    .filter(|e| {
                        e.resource.0 != "__tx_persisted__"
                            && !matches!(
                                e.state,
                                WriteState::NotStarted
                                    | WriteState::ConfirmedNotApplied
                                    | WriteState::Compensated
                            )
                    })
                    .map(|e| e.resource.0.clone())
                    .collect();
                unresolved_resources.insert(prev_tx, res_set);
            } else if outcome == TxOutcome::Committed && !unresolved_resources.is_empty() {
                let covered: BTreeSet<&str> = scratch
                    .iter()
                    .filter(|e| {
                        e.state == WriteState::ConfirmedApplied
                            && e.resource.0 != "__tx_persisted__"
                    })
                    .map(|e| e.resource.0.as_str())
                    .collect();
                unresolved_resources.retain(|unres_tx, res_set| {
                    if res_set.is_empty() {
                        return true;
                    }
                    let before_len = res_set.len();
                    res_set.retain(|r| !covered.contains(r.as_str()));
                    if res_set.is_empty() {
                        covering_txs.remove(unres_tx);
                        false
                    } else {
                        if res_set.len() < before_len {
                            covering_txs.entry(*unres_tx).or_default().push(prev_tx);
                        }
                        true
                    }
                });
            }
        };
        for ((tx_id, op_id), (state, had_hw_mutation, resource, _rev)) in latest {
            if cur_tx != Some(tx_id) {
                if let Some(prev_tx) = cur_tx {
                    flush_tx(
                        prev_tx,
                        &scratch,
                        cur_has_uncompensated_superseded,
                        &mut unresolved_resources,
                        &mut covering_txs,
                    );
                    scratch.clear();
                    cur_has_uncompensated_superseded = false;
                }
                cur_tx = Some(tx_id);
            }
            let effective_state = if state == WriteState::Superseded {
                if had_hw_mutation {
                    cur_has_uncompensated_superseded = true;
                    state
                } else {
                    WriteState::ConfirmedNotApplied
                }
            } else {
                state
            };
            scratch.push(JournalEntry {
                op_id: OpId(op_id),
                resource: ResourceKey(resource.to_string()),
                expected_resource_rev: 0,
                baseline_value: ResourceValue::Bool(false),
                target_value: ResourceValue::Bool(false),
                state: effective_state,
            });
        }
        if let Some(prev_tx) = cur_tx {
            flush_tx(
                prev_tx,
                &scratch,
                cur_has_uncompensated_superseded,
                &mut unresolved_resources,
                &mut covering_txs,
            );
        }
        Ok((unresolved_resources, covering_txs))
    }

    fn replay_and_recover_locked(&self) -> io::Result<JournalReplayReport> {
        self.replay_and_recover_with_unresolved_locked()
            .map(|(report, _, _)| report)
    }

    /// Atomically compacts the journal to retain only `retain_tx_ids` (temp 0600 + `sync_all` + `rename` + dir `fsync`).
    pub fn compact(&self, retain_tx_ids: &[u64]) -> io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let report = self.replay_and_recover_locked()?;
        let retain: BTreeSet<u64> = retain_tx_ids.iter().copied().collect();
        self.compact_locked(&report, &retain, None, None)
    }

    /// Atomically compacts `exclude_tx_id` when `entries` contains dynamically skipped
    /// (`ConfirmedNotApplied`) steps, retaining all remaining unresolved transactions.
    pub fn compact_skipped(&self, exclude_tx_id: u64, entries: &[JournalEntry]) -> io::Result<()> {
        self.compact_skipped_with_barrier(exclude_tx_id, entries, None)
    }

    /// Atomically elides skipped (`ConfirmedNotApplied`) steps of `exclude_tx_id` and optionally
    /// appends `commit_barrier` in the same atomic rename (`F-03`), guaranteeing that no
    /// contradictory `ConfirmedApplied` barrier can ever coexist with `ConfirmedNotApplied` on disk.
    pub fn compact_skipped_with_barrier(
        &self,
        exclude_tx_id: u64,
        entries: &[JournalEntry],
        commit_barrier: Option<&JournalEntry>,
    ) -> io::Result<()> {
        if !entries
            .iter()
            .any(|e| e.state == WriteState::ConfirmedNotApplied)
        {
            if let Some(barrier) = commit_barrier {
                return self.append_durable(exclude_tx_id, barrier);
            }
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (report, unresolved_by_tx, covering_txs) =
            self.replay_and_recover_with_unresolved_locked()?;
        let applied_by_exclude: BTreeSet<&str> = entries
            .iter()
            .filter(|e| {
                e.resource.0.as_str() != "__tx_persisted__"
                    && e.state == WriteState::ConfirmedApplied
            })
            .map(|e| e.resource.0.as_str())
            .collect();
        let retained_unresolved: Vec<u64> = report
            .unresolved_tx_ids
            .iter()
            .copied()
            .filter(|&id| {
                if id == exclude_tx_id {
                    return false;
                }
                if id < exclude_tx_id && !applied_by_exclude.is_empty() {
                    let res_set = unresolved_by_tx.get(&id);
                    if res_set.is_some_and(|s| {
                        !s.is_empty() && s.iter().all(|k| applied_by_exclude.contains(k.as_str()))
                    }) {
                        return false;
                    }
                }
                true
            })
            .collect();
        let mut retain: BTreeSet<u64> = BTreeSet::new();
        let mut exclude_partially_covered = false;
        for id in retained_unresolved {
            retain.insert(id);
            if let Some(cov) = covering_txs.get(&id) {
                retain.extend(cov.iter().copied());
            }
            if id < exclude_tx_id
                && !applied_by_exclude.is_empty()
                && unresolved_by_tx
                    .get(&id)
                    .is_some_and(|s| s.iter().any(|k| applied_by_exclude.contains(k.as_str())))
            {
                exclude_partially_covered = true;
            }
        }
        self.compact_locked(
            &report,
            &retain,
            exclude_partially_covered.then_some(exclude_tx_id),
            commit_barrier.map(|b| (exclude_tx_id, b)),
        )
    }

    fn compact_locked(
        &self,
        report: &JournalReplayReport,
        retain: &BTreeSet<u64>,
        retain_applied_only_tx: Option<u64>,
        extra_barrier: Option<(u64, &JournalEntry)>,
    ) -> io::Result<()> {
        if self.inject_enospc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected ENOSPC on TxJournal::compact",
            ));
        }
        #[allow(clippy::disallowed_methods)] // skip compacting when no journal file exists yet
        if report.valid_entries.is_empty() && !self.path.exists() && extra_barrier.is_none() {
            return Ok(());
        }
        let (tmp_path, tmp) = journal_io::create_compact_temp(&self.path)?;
        let write_and_rename = || -> io::Result<()> {
            let mut writer = BufWriter::new(tmp);
            let mut entry_buf = Vec::with_capacity(256);
            let mut line_buf = Vec::with_capacity(320);
            let mut written_bytes: usize = 0;
            for (tx_id, entry) in &report.valid_entries {
                let keep = retain.contains(tx_id)
                    || (retain_applied_only_tx == Some(*tx_id)
                        && entry.state == WriteState::ConfirmedApplied
                        && entry.resource.0.as_str() != "__tx_persisted__");
                if keep {
                    line_buf.clear();
                    let rec_boot = report.tx_boot_ids.get(tx_id);
                    journal_io::encode_record_line(
                        *tx_id,
                        rec_boot,
                        entry,
                        &mut entry_buf,
                        &mut line_buf,
                    )?;
                    written_bytes = written_bytes.saturating_add(line_buf.len());
                    if written_bytes > MAX_JOURNAL_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "TxJournal compact output ({written_bytes} bytes) exceeds MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"
                            ),
                        ));
                    }
                    writer.write_all(&line_buf)?;
                }
            }
            if let Some((b_tx_id, b_entry)) = extra_barrier {
                line_buf.clear();
                let b_boot = if retain_applied_only_tx == Some(b_tx_id) || retain.contains(&b_tx_id)
                {
                    report.tx_boot_ids.get(&b_tx_id)
                } else {
                    report.tx_boot_ids.get(&b_tx_id).or(self.boot_id.as_ref())
                };
                journal_io::encode_record_line(
                    b_tx_id,
                    b_boot,
                    b_entry,
                    &mut entry_buf,
                    &mut line_buf,
                )?;
                written_bytes = written_bytes.saturating_add(line_buf.len());
                if written_bytes > MAX_JOURNAL_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "TxJournal compact output ({written_bytes} bytes) exceeds MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"
                        ),
                    ));
                }
                writer.write_all(&line_buf)?;
            }
            let tmp = writer
                .into_inner()
                .map_err(io::IntoInnerError::into_error)?;
            tmp.sync_all()?;
            drop(tmp);
            journal_io::rename_in_parent_dir(&tmp_path, &self.path)?;
            journal_io::sync_parent_dir(&self.path)?;
            Ok(())
        };
        if let Err(err) = write_and_rename() {
            let _ = journal_io::unlink_in_parent_dir(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod legacy_boot_id_tests {
    use super::*;
    use ucc_core::execution::{OpId, ResourceKey, ResourceValue};

    #[test]
    fn compact_locked_preserves_legacy_none_boot_id_on_extra_barrier() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy_boot_id.jsonl");
        let legacy = TxJournal::new(path.clone());
        let entry = JournalEntry {
            op_id: OpId(1),
            resource: ResourceKey::new("fan:0"),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::U64(10),
            target_value: ResourceValue::U64(20),
            state: WriteState::ConfirmedApplied,
        };
        legacy
            .append_durable_batch(1, std::slice::from_ref(&entry))
            .expect("append legacy record");

        let report = legacy.replay_and_recover().expect("initial replay");
        assert_eq!(report.tx_boot_ids.get(&1), None);

        let barrier = JournalEntry {
            op_id: OpId(u64::MAX),
            resource: ResourceKey::new("__tx_persisted__"),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::Text("0".into()),
            target_value: ResourceValue::Text("1".into()),
            state: WriteState::ConfirmedApplied,
        };
        let current = TxJournal::new(path).with_boot_id([7u8; 16]);
        let retain = BTreeSet::new();
        current
            .compact_locked(&report, &retain, Some(1), Some((1, &barrier)))
            .expect("compact legacy tx with barrier");

        let replayed = current.replay_and_recover().expect("replay after compact");
        assert_eq!(replayed.tx_boot_ids.get(&1), None);
    }
}
