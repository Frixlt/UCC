// SPDX-License-Identifier: GPL-3.0-or-later
//! Types, quota configuration, errors, and internal state for [`crate::lease::LeaseManager`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use thiserror::Error;
use ucc_contracts::{LeaseHandle, MAX_LEASE_TTL_MS};
use ucc_core::clock::OpDeadline;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotKind {
    Overwritten { replaced_by_seq: u64 },
    Removed,
}

/// Single-use rollback token for a previous lease returned by
/// [`crate::lease::LeaseManager::acquire_with_previous`],
/// [`crate::lease::LeaseManager::release_authorized_with_snapshot`], or
/// [`crate::lease::LeaseManager::revoke_profile_bound_authorized_with_snapshots_at`].
#[derive(Debug, PartialEq)]
pub struct LeaseSnapshot {
    pub(crate) handle: LeaseHandle,
    pub(crate) is_core: bool,
    pub(crate) kind: SnapshotKind,
    pub(crate) deadline: Option<OpDeadline>,
    pub(crate) captured_power_epoch: u64,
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
    #[error("lease {lease_id} requires dual-clock boot renewal (OpDeadline::Boot cannot be renewed via awake-only renew)")]
    BootClockRequired { lease_id: u64 },
    #[error("invalid boot clock timestamp (all-zero boot_id) for Boot-axis lease operation")]
    InvalidBootClock,
}

pub(crate) struct LeaseState {
    pub(crate) next_lease_id: u64,
    pub(crate) next_seq: u64,
    pub(crate) generation: u64,
    /// Conservative lower bound on active lease awake expiries (`u64::MAX` when none have TTL).
    pub(crate) min_expiry_awake_ns: u64,
    /// Whether any active lease carries an `OpDeadline::Boot` (`F-05`).
    pub(crate) has_boot_deadlines: bool,
    pub(crate) leases: BTreeMap<u64, LeaseHandle>,
    /// Per-lease typed `OpDeadline::{Awake, Boot}` for sleep- and reboot-safe expiry (`F-05`).
    pub(crate) lease_deadlines: BTreeMap<u64, OpDeadline>,
    /// Lease IDs granted true `Zone1Core` status (prevents spoofed `internal:*` from consuming core slots).
    pub(crate) core_lease_ids: BTreeSet<u64>,
    /// Bounded highest revoked generation per `connection_id` with LRU ticket (`ADR-11`).
    pub(crate) revoked_sessions: HashMap<Arc<str>, (u64, u64)>,
    pub(crate) revoked_order: BTreeMap<u64, Arc<str>>,
    pub(crate) next_revoked_ticket: u64,
    /// Monotonic counter incremented on every power-state revocation (`W10-06`).
    pub(crate) power_state_revocation_epoch: u64,
}

impl Default for LeaseState {
    fn default() -> Self {
        Self {
            next_lease_id: 1,
            next_seq: 1,
            generation: 0,
            min_expiry_awake_ns: u64::MAX,
            has_boot_deadlines: false,
            leases: BTreeMap::new(),
            lease_deadlines: BTreeMap::new(),
            core_lease_ids: BTreeSet::new(),
            revoked_sessions: HashMap::new(),
            revoked_order: BTreeMap::new(),
            next_revoked_ticket: 1,
            power_state_revocation_epoch: 0,
        }
    }
}
