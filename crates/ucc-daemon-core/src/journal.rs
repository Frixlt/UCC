// SPDX-License-Identifier: GPL-3.0-or-later
//! Durable append-only `TxJournal` with FNV-1a checksum (covering `schema_version`, `tx_id`,
//! and entry), safe `set_len` torn-tail recovery (never in-place `O_TRUNC`), ENOSPC rollback,
//! parent directory `fsync`, fail-closed downgrade guard, and atomic compaction (`M16.TRANS`, `C05`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use ucc_contracts::{
    compute_tx_outcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
};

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

fn entry_checksum(schema_version: u16, tx_id: u64, entry: &JournalEntry) -> io::Result<u64> {
    let mut hasher = Fnv1a64::new();
    hasher.update(&schema_version.to_le_bytes());
    hasher.update(&tx_id.to_le_bytes());
    serde_json::to_writer(&mut hasher, entry)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(hasher.finish())
}

fn encode_record_line(
    tx_id: u64,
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
    hasher.update(entry_buf);
    let checksum = hasher.finish();
    write!(
        out_buf,
        "{{\"schema_version\":{TX_JOURNAL_SCHEMA_VERSION},\"tx_id\":{tx_id},\"checksum_fnv64\":{checksum},\"entry\":"
    )?;
    out_buf.extend_from_slice(entry_buf);
    out_buf.extend_from_slice(b"}\n");
    Ok(())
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

#[derive(Default)]
struct AppendScratch {
    entry_buf: Vec<u8>,
    batch_buf: Vec<u8>,
}

/// Durable append-only `TxJournal` with per-record checksum, safe torn-tail recovery, and ENOSPC
/// simulation hook (`C05`).
pub struct TxJournal {
    path: PathBuf,
    inject_enospc: AtomicBool,
    lock: Mutex<AppendScratch>,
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
            lock: Mutex::new(AppendScratch::default()),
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
            encode_record_line(tx_id, entry, entry_buf, batch_buf)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = match opts.open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = self.path.parent() {
                    if !parent.as_os_str().is_empty() {
                        fs::create_dir_all(parent)?;
                    }
                }
                opts.open(&self.path)?
            }
            Err(e) => return Err(e),
        };
        let prev_len = file.metadata()?.len();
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
                    sync_parent_dir(&self.path)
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
    /// and `max_tx_id` extraction (`C05`).
    pub fn replay_and_recover(&self) -> io::Result<JournalReplayReport> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.replay_and_recover_locked()
    }

    #[allow(clippy::type_complexity)]
    fn replay_and_recover_with_unresolved_locked(
        &self,
    ) -> io::Result<(
        JournalReplayReport,
        BTreeMap<u64, BTreeSet<String>>,
        BTreeMap<u64, Vec<u64>>,
    )> {
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((
                    JournalReplayReport {
                        valid_entries: Vec::new(),
                        unresolved_tx_ids: Vec::new(),
                        max_tx_id: 0,
                        truncated_torn_tail: false,
                    },
                    BTreeMap::new(),
                    BTreeMap::new(),
                ));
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

        let mut reader = BufReader::new(std::io::Read::take(file, MAX_JOURNAL_BYTES as u64 + 1));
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
            if next_offset > MAX_JOURNAL_BYTES as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "TxJournal read offset {next_offset} exceeds MAX_JOURNAL_BYTES ({MAX_JOURNAL_BYTES})"
                    ),
                ));
            }
            let at_eof = next_offset >= file_len;

            // Trim trailing \r\n for parsing; ignore pure whitespace lines.
            let line_str = match std::str::from_utf8(&buf) {
                Ok(s) => s.trim(),
                Err(e) if at_eof && !buf.ends_with(b"\n") => {
                    if let Ok(prefix) = std::str::from_utf8(&buf[..e.valid_up_to()]) {
                        check_incompatible_schema_prefix(prefix)?;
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

            // A record at EOF without a trailing newline is an uncommitted/torn tail; still check
            // schema_version (both complete JSON and partial prefix) so downgrade fails closed.
            if at_eof && !buf.ends_with(b"\n") {
                check_incompatible_schema_prefix(line_str)?;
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
                    let expected_ck = entry_checksum(rec.schema_version, rec.tx_id, &rec.entry)?;
                    if rec.checksum_fnv64 != expected_ck {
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
                Err(err) => {
                    check_incompatible_schema_value(line_str)?;
                    // A complete newline-terminated line that parses as valid JSON but violates
                    // the v1 schema (e.g. unknown fields or non-u16 schema_version) fails closed.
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

        drop(reader);

        if truncated_torn_tail {
            // Safe in-place tail truncation: never calls O_TRUNC on the valid prefix.
            let file = OpenOptions::new().write(true).open(&self.path)?;
            file.set_len(valid_end_offset)?;
            file.sync_all()?;
        }

        // Collapse latest WriteState per (tx_id, op_id) while tracking whether an op ever
        // mutated hardware (`ConfirmedApplied` / `OutcomeUnknown`) before ending in `Superseded`.
        let mut latest: BTreeMap<(u64, u64), (WriteState, bool, &str, u64)> = BTreeMap::new();
        for (tx_id, entry) in &valid_entries {
            let key = (*tx_id, entry.op_id.0);
            let is_mut = matches!(
                entry.state,
                WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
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
                    if *st != entry.state && !write_state_reachable(*st, entry.state) {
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
                                WriteState::ConfirmedNotApplied | WriteState::Compensated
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
        let unresolved_tx_ids: Vec<u64> = unresolved_resources.keys().copied().collect();

        Ok((
            JournalReplayReport {
                valid_entries,
                unresolved_tx_ids,
                max_tx_id,
                truncated_torn_tail,
            },
            unresolved_resources,
            covering_txs,
        ))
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
        self.compact_locked(&report, &retain, None)
    }

    /// Atomically compacts `exclude_tx_id` (along with any earlier unresolved transactions
    /// whose resources were all cleanly `ConfirmedApplied` by `exclude_tx_id`) when `entries`
    /// contains dynamically skipped (`ConfirmedNotApplied`) steps, retaining all remaining
    /// unresolved transactions (and any intermediate `Committed` transactions providing
    /// incremental resource coverage) under one journal lock acquisition.
    pub fn compact_skipped(&self, exclude_tx_id: u64, entries: &[JournalEntry]) -> io::Result<()> {
        if !entries
            .iter()
            .any(|e| e.state == WriteState::ConfirmedNotApplied)
        {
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
        )
    }

    fn compact_locked(
        &self,
        report: &JournalReplayReport,
        retain: &BTreeSet<u64>,
        retain_applied_only_tx: Option<u64>,
    ) -> io::Result<()> {
        if self.inject_enospc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected ENOSPC on TxJournal::compact",
            ));
        }
        if report.valid_entries.is_empty() && !self.path.exists() {
            return Ok(());
        }
        static COMPACT_SEQ: AtomicU64 = AtomicU64::new(0);
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let (tmp_path, tmp) = loop {
            let seq = COMPACT_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut tmp_os = self.path.as_os_str().to_os_string();
            tmp_os.push(format!(".tmp.{}.{seq}", std::process::id()));
            let candidate = PathBuf::from(tmp_os);
            match opts.open(&candidate) {
                Ok(f) => break (candidate, f),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let write_and_rename = || -> io::Result<()> {
            let mut writer = BufWriter::new(tmp);
            let mut entry_buf = Vec::with_capacity(256);
            let mut line_buf = Vec::with_capacity(320);
            for (tx_id, entry) in &report.valid_entries {
                let keep = retain.contains(tx_id)
                    || (retain_applied_only_tx == Some(*tx_id)
                        && entry.state == WriteState::ConfirmedApplied
                        && entry.resource.0.as_str() != "__tx_persisted__");
                if keep {
                    line_buf.clear();
                    encode_record_line(*tx_id, entry, &mut entry_buf, &mut line_buf)?;
                    writer.write_all(&line_buf)?;
                }
            }
            let tmp = writer
                .into_inner()
                .map_err(io::IntoInnerError::into_error)?;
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

fn check_incompatible_schema_value(line_str: &str) -> io::Result<()> {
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

fn check_incompatible_schema_prefix(line_str: &str) -> io::Result<()> {
    check_incompatible_schema_value(line_str)?;
    const KEY: &str = "\"schema_version\"";
    if let Some(pos) = line_str.find(KEY) {
        let rest = line_str[pos + KEY.len()..].trim_start();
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
                if digits.parse::<u16>().ok() != Some(TX_JOURNAL_SCHEMA_VERSION) {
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
/// `WriteState::can_transition_to` (transitive closure of the 11-state write DAG).
fn write_state_reachable(from: WriteState, target: WriteState) -> bool {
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
