// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-durable sidecar persistence for [`IdempotencyCache`] (`F-08`, `A1-RC-006`, `UCC-09`).
//!
//! Persists in-flight reservations, pinned unresolved outcomes (`OutcomeUnknown` /
//! `PartiallyApplied`), and evicted key tombstones using `O_NOFOLLOW`, atomic rename,
//! and parent directory fsync so restarts never replay ambiguous hardware mutations.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ucc_contracts::ActionOutcome;

use crate::idempotency::{
    is_unresolved_outcome, IdempotencyCache, IdempotencyEntry, MAX_EVICTED_IDEMPOTENCY_TOMBSTONES,
    MAX_IDEMPOTENCY_GLOBAL, MAX_IDEMPOTENCY_PER_PRINCIPAL,
};
use crate::journal_guard::{ensure_parent_dir_durable, read_regular_file_bounded};

pub(crate) const SIDECAR_SCHEMA_VERSION: u32 = 1;
pub(crate) const MAX_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(unix)]
const fn o_nofollow_flag() -> i32 {
    libc::O_NOFOLLOW
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedIdempotencyRecord {
    pub(crate) principal: String,
    pub(crate) key: String,
    pub(crate) request_digest: [u8; 32],
    #[serde(default)]
    pub(crate) in_flight: bool,
    #[serde(default)]
    pub(crate) outcome: Option<ActionOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedIdempotencySidecar {
    pub(crate) schema_version: u32,
    pub(crate) entries: Vec<PersistedIdempotencyRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) evicted_tombstones: Vec<[u8; 16]>,
}

impl IdempotencyCache {
    /// Attaches a durable sidecar path, loading any previously persisted unresolved
    /// (`OutcomeUnknown` / `PartiallyApplied`) entries into pinned slots (`F-08`).
    ///
    /// Stages and validates all entries before mutating `self` so any capacity or I/O error
    /// leaves the cache untouched (`W1-07`).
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

    pub(crate) fn read_sidecar(path: &Path) -> io::Result<PersistedIdempotencySidecar> {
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

    pub(crate) fn persist_sidecar_excluding(
        &mut self,
        exclude: Option<(&str, &str)>,
    ) -> io::Result<()> {
        self.persist_sidecar_excluding_inner(exclude, &[])
            .map_err(|(err, _)| err)
    }

    pub(crate) fn persist_sidecar_excluding_with_evicted(
        &mut self,
        exclude: Option<(&str, &str)>,
        extra_evicted: &[(Arc<str>, Arc<str>)],
    ) -> io::Result<()> {
        self.persist_sidecar_excluding_inner(exclude, extra_evicted)
            .map_err(|(err, _)| err)
    }

    /// Returns `Err((err, true))` specifically when serialized payload exceeds `MAX_SIDECAR_BYTES`
    /// (as opposed to real OS I/O errors such as `ENOSPC`, which return `Err((err, false))`) (`W10-01`).
    pub(crate) fn persist_sidecar_excluding_inner(
        &mut self,
        exclude: Option<(&str, &str)>,
        extra_evicted: &[(Arc<str>, Arc<str>)],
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
        let mut staged_evicted: Option<VecDeque<[u8; 16]>> = None;
        if !extra_evicted.is_empty() {
            let new_digests: Vec<[u8; 16]> = extra_evicted
                .iter()
                .map(|(ev_p, ev_k)| Self::evicted_key_digest(ev_p.as_ref(), ev_k.as_ref()))
                .filter(|digest| !self.evicted_tombstones_set.contains(digest))
                .collect();
            if !new_digests.is_empty() {
                let mut order = self.evicted_tombstones_order.clone();
                let mut seen = self.evicted_tombstones_set.clone();
                for digest in new_digests {
                    if seen.insert(digest) {
                        order.push_back(digest);
                        while order.len() > MAX_EVICTED_IDEMPOTENCY_TOMBSTONES {
                            if let Some(oldest) = order.pop_front() {
                                seen.remove(&oldest);
                            }
                        }
                    }
                }
                staged_evicted = Some(order);
            }
        }
        let evicted_ref = staged_evicted
            .as_ref()
            .unwrap_or(&self.evicted_tombstones_order);
        let payload = serde_json::to_vec(&PersistedIdempotencySidecarRef {
            schema_version: SIDECAR_SCHEMA_VERSION,
            entries: records,
            evicted_tombstones: evicted_ref,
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
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    let mut b = std::fs::DirBuilder::new();
                    b.recursive(true).mode(0o700);
                    b.create(p).map_err(|e| (e, false))?;
                }
                #[cfg(not(unix))]
                {
                    std::fs::create_dir_all(p).map_err(|e| (e, false))?;
                }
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
            opts.mode(0o600)
                .custom_flags(o_nofollow_flag() | libc::O_CLOEXEC);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const WIN_FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(WIN_FILE_FLAG_OPEN_REPARSE_POINT);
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
            #[allow(clippy::disallowed_methods)] // O_NOFOLLOW/REPARSE_POINT temp file creation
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
            let _ = crate::journal::journal_io::unlink_in_parent_dir(&tmp_path);
            return Err((err, false));
        }
        if let Err(err) = crate::journal::journal_io::rename_in_parent_dir(&tmp_path, target) {
            let _ = crate::journal::journal_io::unlink_in_parent_dir(&tmp_path);
            return Err((err, false));
        }
        ensure_parent_dir_durable(target).map_err(|e| (e, false))?;
        Ok(())
    }
}
