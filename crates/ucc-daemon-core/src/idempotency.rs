// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded per-principal and global FIFO idempotency cache for `ActionExecutor` (`M16 §4.3`, `C06`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use ucc_contracts::{ActionError, ActionErrorCode, ActionOutcome, ActionPayload, LeaseSpec};

/// Bounded per-principal idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_PER_PRINCIPAL: usize = 64;
/// Bounded global idempotency cache limit (`M16 §4.3`).
pub const MAX_IDEMPOTENCY_GLOBAL: usize = 512;

#[derive(Clone)]
pub(crate) enum IdempotencyEntry {
    InFlight {
        canonical_request: Vec<u8>,
    },
    Completed {
        canonical_request: Vec<u8>,
        outcome: ActionOutcome,
    },
}

#[derive(Default)]
pub(crate) struct IdempotencyCache {
    next_seq: u64,
    in_flight_global: usize,
    in_flight_per_principal: HashMap<Arc<str>, usize>,
    entries: HashMap<Arc<str>, HashMap<Arc<str>, IdempotencyEntry>>,
    global_order: BTreeMap<u64, (Arc<str>, Arc<str>)>,
    per_principal_order: HashMap<Arc<str>, BTreeMap<u64, Arc<str>>>,
}

impl IdempotencyCache {
    pub(crate) fn get(&self, principal: &str, key: &str) -> Option<&IdempotencyEntry> {
        self.entries.get(principal)?.get(key)
    }

    pub(crate) fn reserve_in_flight(
        &mut self,
        principal: &str,
        key: String,
        canonical_request: Vec<u8>,
    ) -> Result<(Arc<str>, Arc<str>), ActionError> {
        if self.in_flight_global >= MAX_IDEMPOTENCY_GLOBAL {
            return Err(ActionError::retryable(
                ActionErrorCode::QueueFull,
                "global in-flight idempotency reservation limit reached",
            ));
        }
        let p_in_flight = self
            .in_flight_per_principal
            .get(principal)
            .copied()
            .unwrap_or(0);
        if p_in_flight >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
            return Err(ActionError::retryable(
                ActionErrorCode::QueueFull,
                "per-principal in-flight idempotency reservation limit reached",
            ));
        }
        let principal_arc = self
            .entries
            .get_key_value(principal)
            .map(|(k, _)| k)
            .or_else(|| {
                self.per_principal_order
                    .get_key_value(principal)
                    .map(|(k, _)| k)
            })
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
                IdempotencyEntry::InFlight { canonical_request },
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

    /// Commits a completed outcome with strict O(log N) per-principal & global FIFO eviction.
    pub(crate) fn commit_completed(
        &mut self,
        principal: Arc<str>,
        key: Arc<str>,
        outcome: ActionOutcome,
    ) {
        if !matches!(
            self.entries
                .get(principal.as_ref())
                .and_then(|map| map.get(key.as_ref())),
            Some(IdempotencyEntry::InFlight { .. })
        ) {
            return;
        }
        self.dec_in_flight(principal.as_ref());

        if let Some(p_order) = self.per_principal_order.get_mut(principal.as_ref()) {
            while p_order.len() >= MAX_IDEMPOTENCY_PER_PRINCIPAL {
                if let Some((old_seq, old_key)) = p_order.pop_first() {
                    self.global_order.remove(&old_seq);
                    if let Some(map) = self.entries.get_mut(principal.as_ref()) {
                        map.remove(old_key.as_ref());
                    }
                }
            }
        }

        while self.global_order.len() >= MAX_IDEMPOTENCY_GLOBAL {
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

        let seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .expect("IdempotencyCache seq overflow");

        let Some(slot) = self
            .entries
            .get_mut(principal.as_ref())
            .and_then(|map| map.get_mut(key.as_ref()))
        else {
            return;
        };
        let canonical_request = match slot {
            IdempotencyEntry::InFlight { canonical_request } => std::mem::take(canonical_request),
            IdempotencyEntry::Completed { .. } => return,
        };
        *slot = IdempotencyEntry::Completed {
            canonical_request,
            outcome,
        };
        self.global_order
            .insert(seq, (Arc::clone(&principal), Arc::clone(&key)));
        self.per_principal_order
            .entry(principal)
            .or_default()
            .insert(seq, key);
    }
}

pub(crate) fn canonical_request_bytes(
    payload: &ActionPayload,
    lease: &Option<LeaseSpec>,
) -> Result<Vec<u8>, ActionError> {
    let mut bytes = serde_json::to_vec(payload).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize action payload: {e}"),
        )
    })?;
    bytes.push(0x1f);
    serde_json::to_writer(&mut bytes, lease).map_err(|e| {
        ActionError::non_retryable(
            ActionErrorCode::ValidationError,
            format!("failed to serialize lease spec: {e}"),
        )
    })?;
    Ok(bytes)
}
