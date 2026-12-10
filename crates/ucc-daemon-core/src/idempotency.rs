// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded per-principal and global FIFO idempotency cache for `ActionExecutor` (`M16 §4.3`, `C06`).
//!
//! Unresolved outcomes (`ActionOutcome::OutcomeUnknown` and `ActionOutcome::PartiallyApplied`)
//! are pinned against FIFO eviction and optionally persisted to a crash-durable sidecar file
//! (`O_NOFOLLOW` + atomic rename + parent directory fsync) so restarts never replay ambiguous
//! hardware mutations (`F-08`, `A1-RC-006`).

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ucc_contracts::{ActionError, ActionErrorCode, ActionOutcome, ActionPayload, LeaseSpec};

use crate::journal_guard::{ensure_parent_dir_durable, read_regular_file_bounded};

/// Bounded per-principal idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Bounded global idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;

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
    outcome: ActionOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdempotencySidecar {
    schema_version: u32,
    entries: Vec<PersistedIdempotencyRecord>,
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
    pub(crate) fn attach_sidecar(&mut self, path: PathBuf) -> io::Result<usize> {
        let loaded = match Self::read_sidecar(&path) {
            Ok(records) => records,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        let mut staged_entries: HashMap<Arc<str>, HashMap<Arc<str>, IdempotencyEntry>> =
            HashMap::new();
        let mut staged_pinned_per_principal: HashMap<Arc<str>, usize> = HashMap::new();
        let mut staged_pinned_global = 0usize;
        let mut restored = 0usize;
        for rec in loaded {
            if !is_unresolved_outcome(&rec.outcome) {
                continue;
            }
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
                        outcome: rec.outcome,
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
        self.sidecar_path = Some(path);
        Ok(restored)
    }

    fn read_sidecar(path: &Path) -> io::Result<Vec<PersistedIdempotencyRecord>> {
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
        Ok(parsed.entries)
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
        let mut records = Vec::with_capacity(self.pinned_global);
        for (principal, map) in &self.entries {
            for (key, entry) in map {
                if exclude == Some((principal.as_ref(), key.as_ref())) {
                    continue;
                }
                if let IdempotencyEntry::Completed {
                    request_digest,
                    outcome,
                } = entry
                {
                    if is_unresolved_outcome(outcome) {
                        records.push(PersistedIdempotencyRecord {
                            principal: principal.to_string(),
                            key: key.to_string(),
                            request_digest: *request_digest,
                            outcome: outcome.clone(),
                        });
                    }
                }
            }
        }
        records.sort_by(|a, b| {
            a.principal
                .cmp(&b.principal)
                .then_with(|| a.key.cmp(&b.key))
        });
        let payload = serde_json::to_vec(&PersistedIdempotencySidecar {
            schema_version: SIDECAR_SCHEMA_VERSION,
            entries: records,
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

        ensure_parent_dir_durable(target).map_err(|e| (e, false))?;
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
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

    pub(crate) fn abort_in_flight(&mut self, principal: &str, key: &str) {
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

        if let Some(p_order) = self.per_principal_order.get_mut(principal.as_ref()) {
            while p_pinned + p_order.len() >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
                if let Some((old_seq, old_key)) = p_order.pop_first() {
                    self.global_order.remove(&old_seq);
                    if let Some(map) = self.entries.get_mut(principal.as_ref()) {
                        map.remove(old_key.as_ref());
                    }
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
        }
        Ok(())
    }
}

/// Streaming FIPS 180-4 SHA-256 hasher (zero dependencies, zero heap allocations).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    #[rustfmt::skip]
    const INIT: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
        0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
    ];
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::INIT,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&wi, &ki) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

impl std::io::Write for Sha256 {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn canonical_request_digest(
    payload: &ActionPayload,
    lease: &Option<LeaseSpec>,
) -> Result<[u8; 32], ActionError> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(&mut hasher, payload).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize action payload: {e}"),
        )
    })?;
    hasher.update(&[0x1f]);
    serde_json::to_writer(&mut hasher, lease).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize lease spec: {e}"),
        )
    })?;
    Ok(hasher.finalize())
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
                outcome: ActionOutcome::OutcomeUnknown {
                    correlation_id: i as u64,
                },
            })
            .collect();
        let payload = serde_json::to_vec(&PersistedIdempotencySidecar {
            schema_version: SIDECAR_SCHEMA_VERSION,
            entries,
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
        let valid_bytes = std::fs::read(&sidecar).expect("read valid sidecar");

        let (p_big, k_big) = cache
            .reserve_in_flight("uid:1000", "k-oversized".to_string(), [0x22; 32])
            .expect("reserve oversized");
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
            1
        );
        assert!(matches!(
            restarted.get("uid:1000", "k-valid"),
            Some(IdempotencyEntry::Completed {
                outcome: ActionOutcome::OutcomeUnknown { correlation_id: 7 },
                ..
            })
        ));
        assert!(restarted.get("uid:1000", "k-oversized").is_none());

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
        cache.abort_in_flight("p1", "k1");
        cache.abort_in_flight("p1", "missing");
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
