// SPDX-License-Identifier: GPL-3.0-or-later
//! Types, quota configuration, errors, and internal state for [`crate::lease::LeaseManager`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use thiserror::Error;
use ucc_contracts::{LeaseHandle, MAX_LEASE_TTL_MS};

/// Configurable quota limits enforced by `LeaseManager` (`M16 §4.4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseQuotas {
    /// Maximum active non-core leases across all principals per quota pool
    /// (`PowerInhibit` is isolated in its own pool from other non-core lease resources).
    pub max_total_leases: usize,
    /// Maximum active non-core leases per `CallerPrincipal::quota_key` per quota pool
    /// (`PowerInhibit` is isolated in its own pool from other non-core lease resources).
    pub max_leases_per_principal: usize,
    /// Dedicated reserved slots for `Zone1Core` (`Safety` / `HardwareKey`) immune to user DoS.
    pub core_reserved_slots: usize,
    /// Maximum allowed TTL in milliseconds (`<= MAX_LEASE_TTL_MS` = 24 h).
    pub max_ttl_ms: u64,
}

/// Single-use rollback token for an overwritten lease returned by
/// [`crate::lease::LeaseManager::acquire_with_previous`], carrying its original core-slot
/// membership and the replacing `acquired_seq` so rollback cannot spoof core slots or resurrect
/// revoked leases.
#[derive(Debug, PartialEq)]
pub struct LeaseSnapshot {
    pub(crate) handle: LeaseHandle,
    pub(crate) is_core: bool,
    pub(crate) replaced_by_seq: u64,
}

impl LeaseSnapshot {
    /// Returns a read-only view of the overwritten lease handle.
    #[must_use]
    pub fn handle(&self) -> &LeaseHandle {
        &self.handle
    }
}

impl Default for LeaseQuotas {
    fn default() -> Self {
        Self {
            max_total_leases: 64,
            max_leases_per_principal: 8,
            core_reserved_slots: 8,
            max_ttl_ms: MAX_LEASE_TTL_MS,
        }
    }
}

/// Errors returned by `LeaseManager` operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LeaseError {
    #[error("SessionBound lease requires a verified SessionIdentity")]
    MissingSessionIdentity,
    #[error("session principal `{session_principal}` does not match caller `{caller_principal}`")]
    SessionPrincipalMismatch {
        session_principal: String,
        caller_principal: String,
    },
    #[error("session `{connection_id}` generation {generation} was already revoked (revoked_gen={revoked_gen})")]
    SessionRevoked {
        connection_id: String,
        generation: u64,
        revoked_gen: u64,
    },
    #[error("invalid lease TTL {ttl_ms} ms (must be 1..={max_ttl_ms})")]
    InvalidTtl { ttl_ms: u64, max_ttl_ms: u64 },
    #[error("global lease quota exceeded (max={max})")]
    GlobalQuotaExceeded { max: usize },
    #[error("per-principal lease quota exceeded for `{principal}` (max={max})")]
    PrincipalQuotaExceeded { principal: String, max: usize },
    #[error("lease {lease_id} not found")]
    NotFound { lease_id: u64 },
    #[error("principal `{caller}` is not authorized to release lease {lease_id}")]
    NotOwner { caller: String, lease_id: u64 },
}

pub(crate) struct LeaseState {
    pub(crate) next_lease_id: u64,
    pub(crate) next_seq: u64,
    pub(crate) generation: u64,
    /// Conservative lower bound on active lease expiries (`u64::MAX` when none have TTL).
    pub(crate) min_expiry_awake_ns: u64,
    pub(crate) leases: BTreeMap<u64, LeaseHandle>,
    /// Lease IDs granted true `Zone1Core` status (prevents spoofed `internal:*` from consuming core slots).
    pub(crate) core_lease_ids: BTreeSet<u64>,
    /// Bounded highest revoked generation per `connection_id` with LRU ticket (`ADR-11`).
    pub(crate) revoked_sessions: BTreeMap<Arc<str>, (u64, u64)>,
    pub(crate) revoked_order: BTreeMap<u64, Arc<str>>,
    pub(crate) next_revoked_ticket: u64,
}

impl Default for LeaseState {
    fn default() -> Self {
        Self {
            next_lease_id: 1,
            next_seq: 1,
            generation: 0,
            min_expiry_awake_ns: u64::MAX,
            leases: BTreeMap::new(),
            core_lease_ids: BTreeSet::new(),
            revoked_sessions: BTreeMap::new(),
            revoked_order: BTreeMap::new(),
            next_revoked_ticket: 1,
        }
    }
}
