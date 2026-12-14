// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded per-principal and global FIFO idempotency cache for `ActionExecutor` (`M16 §4.3`, `C06`).
//!
//! Unresolved outcomes (`ActionOutcome::OutcomeUnknown` and `ActionOutcome::PartiallyApplied`)
//! are pinned against FIFO eviction and optionally persisted to a crash-durable sidecar file
//! (`O_NOFOLLOW` + atomic rename + parent directory fsync) so restarts never replay ambiguous
//! hardware mutations (`F-08`, `A1-RC-006`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ucc_contracts::{ActionError, ActionErrorCode, ActionOutcome};

pub(crate) use crate::idempotency_hash::{canonical_request_digest, Sha256};

use crate::journal_guard::{ensure_parent_dir_durable, read_regular_file_bounded};

/// Bounded per-principal idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Bounded global idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;
/// Bounded ring of evicted `(principal, key)` digests retained so historical IDs cannot be
/// silently re-dispatched as fresh mutations after FIFO retention eviction (`UCC-09`, `C06`).
pub const MAX_EVICTED_IDEMPOTENCY_TOMBSTONES: usize = 4096;

const SIDECAR_SCHEMA_VERSION: u32 = 1;
const MAX_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(unix)]
const fn o_nofollow_flag() -> i32 {
    libc::O_NOFOLLOW
}

/// Returns `true` if `outcome` represents an unresolved/ambiguous execution that MUST be
/// pinned against FIFO eviction and persisted across restarts (`F-08`, `C05`, `C06`).
#[inline]
pub(crate) fn is_unresolved_outcome(outcome: &ActionOutcome) -> bool {
    matches!(
        outcome,
        ActionOutcome::OutcomeUnknown { .. } | ActionOutcome::PartiallyApplied { .. }
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdempotencyRecord {
    principal: String,
    key: String,
    request_digest: [u8; 32],
    #[serde(default)]
    in_flight: bool,
    #[serde(default)]
    outcome: Option<ActionOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdempotencySidecar {
    schema_version: u32,
    entries: Vec<PersistedIdempotencyRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evicted_tombstones: Vec<[u8; 16]>,
}

#[derive(Clone)]
pub(crate) enum IdempotencyEntry {
    InFlight {
        request_digest: [u8; 32],
    },
    Completed {
        request_digest: [u8; 32],
        outcome: ActionOutcome,
    },
}

#[derive(Default)]
pub(crate) struct IdempotencyCache {
    next_seq: u64,
    in_flight_global: usize,
    pinned_global: usize,
    waiters: usize,
    in_flight_per_principal: HashMap<Arc<str>, usize>,
    pinned_per_principal: HashMap<Arc<str>, usize>,
    entries: HashMap<Arc<str>, HashMap<Arc<str>, IdempotencyEntry>>,
    /// FIFO eviction queue for resolved (non-pinned) entries only.
    global_order: BTreeMap<u64, (Arc<str>, Arc<str>)>,
    /// Per-principal FIFO eviction queue for resolved (non-pinned) entries only.
    per_principal_order: HashMap<Arc<str>, BTreeMap<u64, Arc<str>>>,
    /// Bounded FIFO ring of evicted `(principal, key)` digests (`UCC-09`).
    evicted_tombstones_order: VecDeque<[u8; 16]>,
    evicted_tombstones_set: HashSet<[u8; 16]>,
    sidecar_path: Option<PathBuf>,
    tmp_counter: u64,
}

impl IdempotencyCache {
    #[inline]
    pub(crate) fn inc_waiters(&mut self) {
        self.waiters = self.waiters.saturating_add(1);
    }

    #[inline]
    pub(crate) fn dec_waiters(&mut self) {
        self.waiters = self.waiters.saturating_sub(1);
    }

    #[inline]
    pub(crate) fn has_waiters(&self) -> bool {
        self.waiters > 0
    }

    pub(crate) fn waiter_count(&self) -> usize {
        self.waiters
    }

    #[inline]
    pub(crate) fn unresolved_count(&self) -> usize {
        self.pinned_global
    }

    pub(crate) fn get(&self, principal: &str, key: &str) -> Option<&IdempotencyEntry> {
        self.entries.get(principal)?.get(key)
    }

    /// Attaches a durable sidecar path, loading any previously persisted unresolved
    /// (`OutcomeUnknown` / `PartiallyApplied`) entries into pinned slots (`F-08`).
    ///
    /// Stages and validates all entries before mutating `self` so any capacity or I/O error
    /// leaves the cache untouched (`W1-07`).
    fn evicted_key_digest(principal: &str, key: &str) -> [u8; 16] {
        let mut hasher = Sha256::new();
        hasher.update(b"ucc.idempotency.evicted.v1\0");
        hasher.update(&(principal.len() as u64).to_be_bytes());
        hasher.update(principal.as_bytes());
        hasher.update(&(key.len() as u64).to_be_bytes());
        hasher.update(key.as_bytes());
        let full = hasher.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&full[..16]);
        out
    }

    fn record_evicted(&mut self, principal: &str, key: &str) {
        let digest = Self::evicted_key_digest(principal, key);
        self.record_evicted_digest(digest);
    }

    fn record_evicted_digest(&mut self, digest: [u8; 16]) {
        if self.evicted_tombstones_set.insert(digest) {
            self.evicted_tombstones_order.push_back(digest);
            while self.evicted_tombstones_order.len() > MAX_EVICTED_IDEMPOTENCY_TOMBSTONES {
                if let Some(oldest) = self.evicted_tombstones_order.pop_front() {
                    self.evicted_tombstones_set.remove(&oldest);
                }
            }
        }
    }

    #[inline]
    pub(crate) fn is_evicted(&self, principal: &str, key: &str) -> bool {
        let digest = Self::evicted_key_digest(principal, key);
        self.evicted_tombstones_set.contains(&digest)
    }

    pub(crate) fn attach_sidecar(&mut self, path: PathBuf) -> io::Result<usize> {
        let (loaded, loaded_evicted) = match Self::read_sidecar(&path) {
            Ok(parsed) => (parsed.entries, parsed.evicted_tombstones),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (Vec::new(), Vec::new()),
            Err(err) => return Err(err),
        };
        let mut staged_entries: HashMap<Arc<str>, HashMap<Arc<str>, IdempotencyEntry>> =
            HashMap::new();
        let mut staged_pinned_per_principal: HashMap<Arc<str>, usize> = HashMap::new();
        let mut staged_pinned_global = 0usize;
        let mut restored = 0usize;
        for rec in loaded {
            // UCC-09: Any `InFlight` reservation persisted before a crash is recovered as a
            // pinned `OutcomeUnknown` so retries can never re-execute an unconfirmed effect.
            let outcome = if rec.in_flight || rec.outcome.is_none() {
                let mut corr_bytes = [0u8; 8];
                corr_bytes.copy_from_slice(&rec.request_digest[..8]);
                ActionOutcome::OutcomeUnknown {
                    correlation_id: u64::from_le_bytes(corr_bytes),
                }
            } else {
                let Some(out) = rec.outcome else {
                    continue;
                };
                if !is_unresolved_outcome(&out) {
                    continue;
                }
                out
            };
            if self
                .entries
                .get(rec.principal.as_str())
                .is_some_and(|m| m.contains_key(rec.key.as_str()))
                || staged_entries
                    .get(rec.principal.as_str())
                    .is_some_and(|m| m.contains_key(rec.key.as_str()))
            {
                continue;
            }
            let existing_p_in_flight = self
                .in_flight_per_principal
                .get(rec.principal.as_str())
                .copied()
                .unwrap_or(0);
            let existing_p_pinned = self
                .pinned_per_principal
                .get(rec.principal.as_str())
                .copied()
                .unwrap_or(0);
            let staged_p_pinned = staged_pinned_per_principal
                .get(rec.principal.as_str())
                .copied()
                .unwrap_or(0);
            if self.in_flight_global + self.pinned_global + staged_pinned_global
                >= MAX_IDEMPOTENCY_GLOBAL
                || existing_p_in_flight + existing_p_pinned + staged_p_pinned
                    >= MAX_IDEMPOTENCY_PER_PRINCIPAL
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "persisted unresolved idempotency sidecar exceeds bounded capacity",
                ));
            }
            let principal_arc: Arc<str> = self
                .entries
                .get_key_value(rec.principal.as_str())
                .map(|(k, _)| Arc::clone(k))
                .or_else(|| {
                    staged_entries
                        .get_key_value(rec.principal.as_str())
                        .map(|(k, _)| Arc::clone(k))
                })
                .unwrap_or_else(|| Arc::from(rec.principal.as_str()));
            let key_arc: Arc<str> = Arc::from(rec.key.as_str());
            staged_entries
                .entry(Arc::clone(&principal_arc))
                .or_default()
                .insert(
                    key_arc,
                    IdempotencyEntry::Completed {
                        request_digest: rec.request_digest,
                        outcome,
                    },
                );
            staged_pinned_global += 1;
            *staged_pinned_per_principal
                .entry(principal_arc)
                .or_insert(0) += 1;
            restored += 1;
        }

        // All entries validated: commit staged state atomically (infallible).
        for (principal_arc, keys) in staged_entries {
            self.entries.entry(principal_arc).or_default().extend(keys);
        }
        self.pinned_global += staged_pinned_global;
        for (principal_arc, count) in staged_pinned_per_principal {
            *self.pinned_per_principal.entry(principal_arc).or_insert(0) += count;
        }
        for digest in loaded_evicted {
            self.record_evicted_digest(digest);
        }
        self.sidecar_path = Some(path);
        Ok(restored)
    }

    fn read_sidecar(path: &Path) -> io::Result<PersistedIdempotencySidecar> {
        let buf = read_regular_file_bounded(path, MAX_SIDECAR_BYTES, "idempotency sidecar")?;
        let parsed: PersistedIdempotencySidecar = serde_json::from_slice(&buf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if parsed.schema_version != SIDECAR_SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported idempotency sidecar schema_version {}",
                    parsed.schema_version
                ),
            ));
        }
        Ok(parsed)
    }

    fn persist_sidecar_excluding(&mut self, exclude: Option<(&str, &str)>) -> io::Result<()> {
        self.persist_sidecar_excluding_inner(exclude)
            .map_err(|(err, _)| err)
    }

    /// Returns `Err((err, true))` specifically when serialized payload exceeds `MAX_SIDECAR_BYTES`
    /// (as opposed to real OS I/O errors such as `ENOSPC`, which return `Err((err, false))`) (`W10-01`).
    fn persist_sidecar_excluding_inner(
        &mut self,
        exclude: Option<(&str, &str)>,
    ) -> Result<(), (io::Error, bool)> {
        let Some(ref target) = self.sidecar_path else {
            return Ok(());
        };
        #[derive(Serialize)]
        struct PersistedIdempotencyRecordRef<'a> {
            principal: &'a str,
            key: &'a str,
            request_digest: [u8; 32],
            in_flight: bool,
            outcome: Option<&'a ActionOutcome>,
        }
        #[derive(Serialize)]
        struct PersistedIdempotencySidecarRef<'a> {
            schema_version: u32,
            entries: Vec<PersistedIdempotencyRecordRef<'a>>,
            #[serde(skip_serializing_if = "VecDeque::is_empty")]
            evicted_tombstones: &'a VecDeque<[u8; 16]>,
        }
        let persist_count = self.pinned_global + self.in_flight_global;
        let mut records = Vec::with_capacity(persist_count);
        if persist_count > 0 {
            for (principal, map) in &self.entries {
                for (key, entry) in map {
                    if exclude == Some((principal.as_ref(), key.as_ref())) {
                        continue;
                    }
                    match entry {
                        IdempotencyEntry::InFlight { request_digest } => {
                            records.push(PersistedIdempotencyRecordRef {
                                principal: principal.as_ref(),
                                key: key.as_ref(),
                                request_digest: *request_digest,
                                in_flight: true,
                                outcome: None,
                            });
                        }
                        IdempotencyEntry::Completed {
                            request_digest,
                            outcome,
                        } if is_unresolved_outcome(outcome) => {
                            records.push(PersistedIdempotencyRecordRef {
                                principal: principal.as_ref(),
                                key: key.as_ref(),
                                request_digest: *request_digest,
                                in_flight: false,
                                outcome: Some(outcome),
                            });
                        }
                        IdempotencyEntry::Completed { .. } => {}
                    }
                }
            }
            records.sort_by(|a, b| a.principal.cmp(b.principal).then_with(|| a.key.cmp(b.key)));
        }
        let payload = serde_json::to_vec(&PersistedIdempotencySidecarRef {
            schema_version: SIDECAR_SCHEMA_VERSION,
            entries: records,
            evicted_tombstones: &self.evicted_tombstones_order,
        })
        .map_err(|e| (io::Error::new(io::ErrorKind::InvalidData, e), false))?;
        if (payload.len() as u64) > MAX_SIDECAR_BYTES {
            return Err((
                io::Error::new(
                    io::ErrorKind::StorageFull,
                    format!(
                        "idempotency sidecar payload {} exceeds limit {MAX_SIDECAR_BYTES}",
                        payload.len()
                    ),
                ),
                true,
            ));
        }

        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => {
                std::fs::create_dir_all(p).map_err(|e| (e, false))?;
                p
            }
            _ => Path::new("."),
        };
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("idempotency.json");

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(o_nofollow_flag());
        }
        let mut created: Option<(PathBuf, File)> = None;
        let mut last_err: Option<io::Error> = None;
        for _ in 0..16 {
            self.tmp_counter = self.tmp_counter.wrapping_add(1);
            let candidate = parent.join(format!(
                ".{file_name}.tmp.{}.{}",
                std::process::id(),
                self.tmp_counter
            ));
            match opts.open(&candidate) {
                Ok(file) => {
                    created = Some((candidate, file));
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err((err, false)),
            }
        }
        let (tmp_path, mut tmp_file) = match created {
            Some(pair) => pair,
            None => {
                return Err((
                    last_err.unwrap_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "exhausted temporary sidecar filename retries",
                        )
                    }),
                    false,
                ));
            }
        };
        let write_res = (|| -> io::Result<()> {
            tmp_file.write_all(&payload)?;
            tmp_file.sync_all()?;
            Ok(())
        })();
        drop(tmp_file);
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err((err, false));
        }
        if let Err(err) = std::fs::rename(&tmp_path, target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err((err, false));
        }
        ensure_parent_dir_durable(target).map_err(|e| (e, false))?;
        Ok(())
    }

    /// Explicitly removes a pinned unresolved (`OutcomeUnknown` / `PartiallyApplied`) entry
    /// after operator or recovery reconciliation, updating the durable sidecar if attached.
    /// Does not unpin in memory if persisting the updated sidecar fails (`R5-6`).
    pub(crate) fn reconcile_unresolved(&mut self, principal: &str, key: &str) -> io::Result<bool> {
        let is_pinned = self
            .entries
            .get(principal)
            .and_then(|map| map.get(key))
            .is_some_and(|entry| {
                matches!(
                    entry,
                    IdempotencyEntry::Completed { outcome, .. } if is_unresolved_outcome(outcome)
                )
            });
        if !is_pinned {
            return Ok(false);
        }
        self.persist_sidecar_excluding(Some((principal, key)))?;
        let prune_p = if let Some(map) = self.entries.get_mut(principal) {
            map.remove(key);
            map.is_empty()
        } else {
            false
        };
        if prune_p {
            self.entries.remove(principal);
        }
        self.pinned_global = self.pinned_global.saturating_sub(1);
        let prune_pin_cnt = if let Some(cnt) = self.pinned_per_principal.get_mut(principal) {
            *cnt = cnt.saturating_sub(1);
            *cnt == 0
        } else {
            false
        };
        if prune_pin_cnt {
            self.pinned_per_principal.remove(principal);
        }
        Ok(true)
    }

    pub(crate) fn reserve_in_flight(
        &mut self,
        principal: &str,
        key: String,
        request_digest: [u8; 32],
    ) -> Result<(Arc<str>, Arc<str>), ActionError> {
        if self
            .entries
            .get(principal)
            .is_some_and(|m| m.contains_key(key.as_str()))
        {
            return Err(ActionError::non_retryable(
                ActionErrorCode::IdempotencyConflict,
                "idempotency key already exists in cache",
            ));
        }
        if self.is_evicted(principal, key.as_str()) {
            return Err(ActionError::non_retryable(
                ActionErrorCode::IdempotencyConflict,
                format!(
                    "idempotency_key '{key}' was already executed and evicted beyond retention window"
                ),
            ));
        }
        if self.in_flight_global + self.pinned_global >= MAX_IDEMPOTENCY_GLOBAL {
            return Err(ActionError::retryable(
                ActionErrorCode::QueueFull,
                "global idempotency cache saturated by in-flight or unresolved entries",
            ));
        }
        let p_in_flight = self
            .in_flight_per_principal
            .get(principal)
            .copied()
            .unwrap_or(0);
        let p_pinned = self
            .pinned_per_principal
            .get(principal)
            .copied()
            .unwrap_or(0);
        if p_in_flight + p_pinned >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
            return Err(ActionError::retryable(
                ActionErrorCode::QueueFull,
                "per-principal idempotency cache saturated by in-flight or unresolved entries",
            ));
        }
        while p_in_flight
            + p_pinned
            + self
                .per_principal_order
                .get(principal)
                .map_or(0, BTreeMap::len)
            >= MAX_IDEMPOTENCY_PER_PRINCIPAL
        {
            let Some(p_order) = self.per_principal_order.get_mut(principal) else {
                break;
            };
            let Some((old_seq, old_key)) = p_order.pop_first() else {
                break;
            };
            if p_order.is_empty() {
                self.per_principal_order.remove(principal);
            }
            self.global_order.remove(&old_seq);
            let prune_p = if let Some(map) = self.entries.get_mut(principal) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_p {
                self.entries.remove(principal);
            }
            self.record_evicted(principal, old_key.as_ref());
        }
        while self.in_flight_global + self.pinned_global + self.global_order.len()
            >= MAX_IDEMPOTENCY_GLOBAL
        {
            let Some((old_seq, (old_principal, old_key))) = self.global_order.pop_first() else {
                break;
            };
            let prune_entries = if let Some(map) = self.entries.get_mut(old_principal.as_ref()) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_entries {
                self.entries.remove(old_principal.as_ref());
            }
            let prune_order =
                if let Some(p_order) = self.per_principal_order.get_mut(old_principal.as_ref()) {
                    p_order.remove(&old_seq);
                    p_order.is_empty()
                } else {
                    false
                };
            if prune_order {
                self.per_principal_order.remove(old_principal.as_ref());
            }
            self.record_evicted(old_principal.as_ref(), old_key.as_ref());
        }
        let principal_arc = self
            .entries
            .get_key_value(principal)
            .map(|(k, _)| k)
            .map_or_else(|| Arc::from(principal), Arc::clone);
        let key_arc: Arc<str> = Arc::from(key);
        self.in_flight_global += 1;
        *self
            .in_flight_per_principal
            .entry(Arc::clone(&principal_arc))
            .or_insert(0) += 1;
        self.entries
            .entry(Arc::clone(&principal_arc))
            .or_default()
            .insert(
                Arc::clone(&key_arc),
                IdempotencyEntry::InFlight { request_digest },
            );
        // UCC-09: Durably persist the in-flight reservation BEFORE dispatch so a crash
        // between hardware mutation and outcome commit recovers as pinned OutcomeUnknown.
        if self.sidecar_path.is_some() {
            if let Err(err) = self.persist_sidecar_excluding(None) {
                self.abort_in_flight_in_memory(principal_arc.as_ref(), key_arc.as_ref());
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    format!("failed to durably reserve idempotency key before dispatch: {err}"),
                ));
            }
        }
        Ok((principal_arc, key_arc))
    }

    fn dec_in_flight(&mut self, principal: &str) {
        self.in_flight_global = self.in_flight_global.saturating_sub(1);
        let remove_p = if let Some(cnt) = self.in_flight_per_principal.get_mut(principal) {
            *cnt = cnt.saturating_sub(1);
            *cnt == 0
        } else {
            false
        };
        if remove_p {
            self.in_flight_per_principal.remove(principal);
        }
    }

    fn abort_in_flight_in_memory(&mut self, principal: &str, key: &str) -> bool {
        let mut removed_in_flight = false;
        let should_prune = if let Some(map) = self.entries.get_mut(principal) {
            if matches!(map.get(key), Some(IdempotencyEntry::InFlight { .. })) {
                map.remove(key);
                removed_in_flight = true;
            }
            map.is_empty()
        } else {
            false
        };
        if removed_in_flight {
            self.dec_in_flight(principal);
        }
        if should_prune {
            self.entries.remove(principal);
        }
        removed_in_flight
    }

    pub(crate) fn abort_in_flight(&mut self, principal: &str, key: &str) -> io::Result<()> {
        let removed_in_flight = self.abort_in_flight_in_memory(principal, key);
        if removed_in_flight && self.sidecar_path.is_some() {
            self.persist_sidecar_excluding(None)?;
        }
        Ok(())
    }

    /// Commits a completed outcome with strict O(log N) per-principal & global FIFO eviction
    /// for resolved outcomes, while pinning and durably persisting unresolved outcomes
    /// (`OutcomeUnknown` / `PartiallyApplied`) so they are never silently evicted (`F-08`).
    pub(crate) fn commit_completed(
        &mut self,
        principal: Arc<str>,
        key: Arc<str>,
        outcome: ActionOutcome,
    ) -> io::Result<()> {
        if !matches!(
            self.entries
                .get(principal.as_ref())
                .and_then(|map| map.get(key.as_ref())),
            Some(IdempotencyEntry::InFlight { .. })
        ) {
            return Ok(());
        }
        self.dec_in_flight(principal.as_ref());

        let pinned = is_unresolved_outcome(&outcome);
        let p_pinned = self
            .pinned_per_principal
            .get(principal.as_ref())
            .copied()
            .unwrap_or(0);

        let mut evicted_keys: Vec<(Arc<str>, Arc<str>)> = Vec::new();
        if let Some(p_order) = self.per_principal_order.get_mut(principal.as_ref()) {
            while p_pinned + p_order.len() >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
                if let Some((old_seq, old_key)) = p_order.pop_first() {
                    self.global_order.remove(&old_seq);
                    if let Some(map) = self.entries.get_mut(principal.as_ref()) {
                        map.remove(old_key.as_ref());
                    }
                    evicted_keys.push((Arc::clone(&principal), old_key));
                } else {
                    break;
                }
            }
        }

        while self.pinned_global + self.global_order.len() >= MAX_IDEMPOTENCY_GLOBAL {
            let Some((old_seq, (old_principal, old_key))) = self.global_order.pop_first() else {
                break;
            };
            let prune_entries = if let Some(map) = self.entries.get_mut(old_principal.as_ref()) {
                map.remove(old_key.as_ref());
                map.is_empty()
            } else {
                false
            };
            if prune_entries {
                self.entries.remove(old_principal.as_ref());
            }
            let prune_order =
                if let Some(p_order) = self.per_principal_order.get_mut(old_principal.as_ref()) {
                    p_order.remove(&old_seq);
                    p_order.is_empty()
                } else {
                    false
                };
            if prune_order {
                self.per_principal_order.remove(old_principal.as_ref());
            }
            evicted_keys.push((old_principal, old_key));
        }
        for (ev_p, ev_k) in evicted_keys {
            self.record_evicted(ev_p.as_ref(), ev_k.as_ref());
        }

        let Some(slot) = self
            .entries
            .get_mut(principal.as_ref())
            .and_then(|map| map.get_mut(key.as_ref()))
        else {
            return Ok(());
        };
        let request_digest = match slot {
            IdempotencyEntry::InFlight { request_digest } => *request_digest,
            IdempotencyEntry::Completed { .. } => return Ok(()),
        };
        *slot = IdempotencyEntry::Completed {
            request_digest,
            outcome,
        };

        if pinned {
            self.pinned_global += 1;
            *self
                .pinned_per_principal
                .entry(Arc::clone(&principal))
                .or_insert(0) += 1;
            if let Err((err, payload_too_large)) = self.persist_sidecar_excluding_inner(None) {
                // W10-01: NEVER delete an unresolved key from live memory on persist failure
                // (including real OS ENOSPC / StorageFull), so live retries cannot replay
                // ambiguous hardware mutations. Only when `MAX_SIDECAR_BYTES` was exceeded by an
                // oversized `PartiallyApplied` payload do we compact its in-memory details to a
                // bounded tombstone so subsequent sidecar persists/reconciles can succeed.
                if payload_too_large {
                    if let Some(IdempotencyEntry::Completed {
                        outcome: out @ ActionOutcome::PartiallyApplied { .. },
                        ..
                    }) = self
                        .entries
                        .get_mut(principal.as_ref())
                        .and_then(|map| map.get_mut(key.as_ref()))
                    {
                        *out = ActionOutcome::PartiallyApplied {
                            details: serde_json::json!({
                                "truncated": true,
                                "reason": "sidecar_limit_exceeded",
                            }),
                        };
                    }
                }
                return Err(err);
            }
        } else {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            self.global_order
                .insert(seq, (Arc::clone(&principal), Arc::clone(&key)));
            self.per_principal_order
                .entry(principal)
                .or_default()
                .insert(seq, key);
            if self.sidecar_path.is_some() {
                self.persist_sidecar_excluding(None)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        IdempotencyCache, IdempotencyEntry, Sha256, MAX_IDEMPOTENCY_PER_PRINCIPAL,
        MAX_SIDECAR_BYTES,
    };
    use ucc_contracts::{ActionErrorCode, ActionOutcome};

    #[test]
    fn sha256_matches_nist_vectors() {
        let hex = |bytes: [u8; 32]| {
            let mut s = String::with_capacity(64);
            for b in bytes {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        };
        let empty = Sha256::new().finalize();
        assert_eq!(
            hex(empty),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            hex(h.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h2 = Sha256::new();
        h2.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex(h2.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn f08_pinned_outcome_unknown_survives_fifo_and_sidecar_restart() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sidecar = tmp.path().join("idem_unresolved.json");

        let mut cache = IdempotencyCache::default();
        assert_eq!(cache.attach_sidecar(sidecar.clone()).expect("attach"), 0);

        let (p0, k0) = cache
            .reserve_in_flight("uid:1000", "k0".to_string(), [0xaa; 32])
            .expect("reserve k0");
        cache
            .commit_completed(p0, k0, ActionOutcome::OutcomeUnknown { correlation_id: 42 })
            .expect("commit k0");
        assert_eq!(cache.unresolved_count(), 1);

        // Push MAX_IDEMPOTENCY_PER_PRINCIPAL + 10 resolved entries for same principal.
        for i in 1..=(MAX_IDEMPOTENCY_PER_PRINCIPAL + 10) {
            let (p, k) = cache
                .reserve_in_flight("uid:1000", format!("k{i}"), [i as u8; 32])
                .expect("reserve resolved");
            cache
                .commit_completed(
                    p,
                    k,
                    ActionOutcome::Applied {
                        generation: i as u64,
                        data: serde_json::Value::Null,
                    },
                )
                .expect("commit resolved");
        }
        assert!(matches!(
            cache.get("uid:1000", "k0"),
            Some(IdempotencyEntry::Completed {
                outcome: ActionOutcome::OutcomeUnknown { correlation_id: 42 },
                ..
            })
        ));

        // Simulate restart: new cache loads sidecar and restores k0 as pinned.
        let mut restarted = IdempotencyCache::default();
        assert_eq!(restarted.attach_sidecar(sidecar).expect("reload"), 1);
        assert_eq!(restarted.unresolved_count(), 1);
        assert!(matches!(
            restarted.get("uid:1000", "k0"),
            Some(IdempotencyEntry::Completed {
                outcome: ActionOutcome::OutcomeUnknown { correlation_id: 42 },
                ..
            })
        ));

        // Fill remaining per-principal slots with pinned entries -> next returns QueueFull.
        for i in 1..MAX_IDEMPOTENCY_PER_PRINCIPAL {
            let (p, k) = restarted
                .reserve_in_flight("uid:1000", format!("pin-{i}"), [0xbb; 32])
                .expect("reserve pin");
            restarted
                .commit_completed(
                    p,
                    k,
                    ActionOutcome::PartiallyApplied {
                        details: serde_json::json!({ "idx": i }),
                    },
                )
                .expect("commit pin");
        }
        let err = restarted
            .reserve_in_flight("uid:1000", "overflow".to_string(), [0xcc; 32])
            .unwrap_err();
        assert_eq!(err.code, ActionErrorCode::QueueFull);
        assert!(err.retryable);
    }

    #[test]
    fn w1_07_attach_sidecar_capacity_error_leaves_cache_unmodified() {
        use super::{
            PersistedIdempotencyRecord, PersistedIdempotencySidecar, SIDECAR_SCHEMA_VERSION,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let sidecar = tmp.path().join("idem_over_cap.json");
        let entries: Vec<PersistedIdempotencyRecord> = (0..=MAX_IDEMPOTENCY_PER_PRINCIPAL)
            .map(|i| PersistedIdempotencyRecord {
                principal: "uid:1000".to_string(),
                key: format!("k-{i}"),
                request_digest: [i as u8; 32],
                in_flight: false,
                outcome: Some(ActionOutcome::OutcomeUnknown {
                    correlation_id: i as u64,
                }),
            })
            .collect();
        let payload = serde_json::to_vec(&PersistedIdempotencySidecar {
            schema_version: SIDECAR_SCHEMA_VERSION,
            entries,
            evicted_tombstones: Vec::new(),
        })
        .expect("serialize sidecar");
        std::fs::write(&sidecar, payload).expect("write sidecar");

        let mut cache = IdempotencyCache::default();
        let err = cache
            .attach_sidecar(sidecar)
            .expect_err("sidecar exceeding per-principal capacity must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            cache.unresolved_count(),
            0,
            "failed attach_sidecar must not leave partially mutated pinned count"
        );
        assert!(
            cache.get("uid:1000", "k-0").is_none(),
            "failed attach_sidecar must not leave partially inserted entries"
        );
    }

    #[test]
    fn w2_11_oversized_partially_applied_sidecar_rejected_without_corrupting_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sidecar = tmp.path().join("idem_oversized.json");

        let mut cache = IdempotencyCache::default();
        assert_eq!(cache.attach_sidecar(sidecar.clone()).expect("attach"), 0);

        let (p_valid, k_valid) = cache
            .reserve_in_flight("uid:1000", "k-valid".to_string(), [0x11; 32])
            .expect("reserve valid");
        cache
            .commit_completed(
                p_valid,
                k_valid,
                ActionOutcome::OutcomeUnknown { correlation_id: 7 },
            )
            .expect("commit valid unresolved entry");
        let (p_big, k_big) = cache
            .reserve_in_flight("uid:1000", "k-oversized".to_string(), [0x22; 32])
            .expect("reserve oversized");
        // UCC-09: reserve_in_flight durably persists the InFlight marker before dispatch.
        let valid_bytes = std::fs::read(&sidecar).expect("read valid sidecar with in-flight");
        let oversized_blob = "x".repeat(MAX_SIDECAR_BYTES as usize + 1024);
        let err = cache
            .commit_completed(
                p_big,
                k_big,
                ActionOutcome::PartiallyApplied {
                    details: serde_json::json!({ "blob": oversized_blob }),
                },
            )
            .expect_err("sidecar payload exceeding MAX_SIDECAR_BYTES must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);

        let after_bytes = std::fs::read(&sidecar).expect("read sidecar after failed persist");
        assert_eq!(
            after_bytes, valid_bytes,
            "oversized persist must not overwrite previously valid sidecar on disk"
        );

        let mut restarted = IdempotencyCache::default();
        assert_eq!(
            restarted
                .attach_sidecar(sidecar)
                .expect("subsequent attach_sidecar must succeed"),
            2
        );
        assert!(matches!(
            restarted.get("uid:1000", "k-valid"),
            Some(IdempotencyEntry::Completed {
                outcome: ActionOutcome::OutcomeUnknown { correlation_id: 7 },
                ..
            })
        ));
        assert!(matches!(
            restarted.get("uid:1000", "k-oversized"),
            Some(IdempotencyEntry::Completed {
                outcome: ActionOutcome::OutcomeUnknown { .. },
                ..
            })
        ));

        // W10-01: live cache MUST retain a pinned compact tombstone for k-oversized so live
        // retries cannot replay the ambiguous mutation, while remaining functional for subsequent
        // pinned commits and reconciles.
        assert!(
            matches!(
                cache.get("uid:1000", "k-oversized"),
                Some(IdempotencyEntry::Completed {
                    outcome: ActionOutcome::PartiallyApplied { details },
                    ..
                }) if details.get("truncated").and_then(|v| v.as_bool()) == Some(true)
            ),
            "oversized key must stay pinned as compact tombstone in live cache"
        );

        let (p_next, k_next) = cache
            .reserve_in_flight("uid:1000", "k-valid-2".to_string(), [0x33; 32])
            .expect("reserve next");
        cache
            .commit_completed(
                p_next,
                k_next,
                ActionOutcome::OutcomeUnknown { correlation_id: 8 },
            )
            .expect("subsequent pinned commit must succeed after compacting oversized entry");
        assert!(
            cache
                .reconcile_unresolved("uid:1000", "k-valid")
                .expect("reconcile k-valid"),
            "reconcile_unresolved must succeed on live cache after compacting oversized entry"
        );
    }

    #[test]
    fn idempotency_cache_eviction_abort_reconcile_and_sidecar_validation() {
        use super::{MAX_IDEMPOTENCY_GLOBAL, MAX_SIDECAR_BYTES};
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");

        // 1. Sidecar validation errors: directory, oversized, bad schema_version
        let mut c_err = IdempotencyCache::default();
        assert!(c_err.attach_sidecar(tmp.path().to_path_buf()).is_err());

        let oversized = tmp.path().join("oversized.json");
        std::fs::write(&oversized, vec![b' '; (MAX_SIDECAR_BYTES as usize) + 1]).unwrap();
        assert!(c_err.attach_sidecar(oversized).is_err());

        let bad_schema = tmp.path().join("bad_schema.json");
        std::fs::write(&bad_schema, r#"{"schema_version":999,"entries":[]}"#).unwrap();
        assert!(c_err.attach_sidecar(bad_schema).is_err());

        // 2. Sidecar skips non-unresolved & duplicate entries, rejects > per-principal capacity
        let mixed = tmp.path().join("mixed.json");
        let digest = [1u8; 32];
        let rec_resolved = serde_json::json!({
            "principal": "u1", "key": "k_res", "request_digest": digest,
            "outcome": {"outcome": "applied", "generation": 1, "data": null}
        });
        let rec_unk = serde_json::json!({
            "principal": "u1", "key": "k_unk", "request_digest": digest,
            "outcome": {"outcome": "outcome_unknown", "correlation_id": 1}
        });
        std::fs::write(
            &mixed,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "entries": [rec_resolved, rec_unk, rec_unk]
            }))
            .unwrap(),
        )
        .unwrap();
        let mut c_mixed = IdempotencyCache::default();
        assert_eq!(c_mixed.attach_sidecar(mixed).unwrap(), 1);
        assert!(!c_mixed.reconcile_unresolved("u1", "missing").unwrap());
        assert!(c_mixed.reconcile_unresolved("u1", "k_unk").unwrap());
        assert_eq!(c_mixed.unresolved_count(), 0);

        let over_cap = tmp.path().join("over_cap.json");
        let many: Vec<_> = (0..=MAX_IDEMPOTENCY_PER_PRINCIPAL)
            .map(|i| {
                serde_json::json!({
                    "principal": "u1", "key": format!("k{i}"), "request_digest": digest,
                    "outcome": {"outcome": "outcome_unknown", "correlation_id": i}
                })
            })
            .collect();
        std::fs::write(
            &over_cap,
            serde_json::to_vec(&serde_json::json!({"schema_version": 1, "entries": many})).unwrap(),
        )
        .unwrap();
        let mut c_cap = IdempotencyCache::default();
        assert!(c_cap.attach_sidecar(over_cap).is_err());

        // 3. persist_sidecar without sidecar, reserve duplicate, abort_in_flight, commit_completed non-in-flight
        let mut cache = IdempotencyCache::default();
        assert!(cache.persist_sidecar_excluding(None).is_ok());
        let (p, k) = cache
            .reserve_in_flight("p1", "k1".to_string(), digest)
            .unwrap();
        let dup_err = cache
            .reserve_in_flight("p1", "k1".to_string(), digest)
            .unwrap_err();
        assert_eq!(dup_err.code, ActionErrorCode::IdempotencyConflict);
        cache.abort_in_flight("p1", "k1").unwrap();
        cache.abort_in_flight("p1", "missing").unwrap();
        // Commit on aborted/missing key is a safe no-op
        assert!(cache
            .commit_completed(
                p,
                k,
                ActionOutcome::Applied {
                    generation: 1,
                    data: serde_json::Value::Null
                }
            )
            .is_ok());

        // 4. Global FIFO eviction across > MAX_IDEMPOTENCY_GLOBAL distinct principals
        for i in 0..(MAX_IDEMPOTENCY_GLOBAL + 8) {
            let principal = format!("user:{i}");
            let (pa, ka) = cache
                .reserve_in_flight(&principal, "k".to_string(), [i as u8; 32])
                .unwrap();
            cache
                .commit_completed(
                    pa,
                    ka,
                    ActionOutcome::Applied {
                        generation: i as u64,
                        data: serde_json::Value::Null,
                    },
                )
                .unwrap();
        }
        assert!(cache.get("user:0", "k").is_none());
        assert!(cache
            .get(&format!("user:{}", MAX_IDEMPOTENCY_GLOBAL + 7), "k")
            .is_some());

        // 5. Global saturation with pinned unresolved entries returns QueueFull
        let mut sat = IdempotencyCache::default();
        for i in 0..MAX_IDEMPOTENCY_GLOBAL {
            let principal = format!("pin:{i}");
            let (pa, ka) = sat
                .reserve_in_flight(&principal, "k".to_string(), [0u8; 32])
                .unwrap();
            sat.commit_completed(
                pa,
                ka,
                ActionOutcome::OutcomeUnknown {
                    correlation_id: i as u64,
                },
            )
            .unwrap();
        }
        let sat_err = sat
            .reserve_in_flight("extra", "k".to_string(), [0u8; 32])
            .unwrap_err();
        assert_eq!(sat_err.code, ActionErrorCode::QueueFull);
        assert!(sat
            .commit_completed(
                Arc::from("missing"),
                Arc::from("k"),
                ActionOutcome::CancelledBeforeExecution
            )
            .is_ok());
    }
}
