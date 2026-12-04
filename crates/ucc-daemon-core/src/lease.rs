// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified `LeaseManager` (`SessionBound` + `ExplicitOrProfileBound`, quotas, server-assigned
//! priorities, and monotonic `SessionIdentity` revocation; `M16.LEASES`, `ADR-11`, `C02`, `C06`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use thiserror::Error;
use ucc_contracts::{
    LeaseHandle, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, SessionIdentity,
};

/// Quota limits enforced by `LeaseManager`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseQuotas {
    pub max_total_leases: usize,
    pub max_leases_per_principal: usize,
    pub max_ttl_ms: u64,
}

impl Default for LeaseQuotas {
    fn default() -> Self {
        Self {
            max_total_leases: 64,
            max_leases_per_principal: 8,
            max_ttl_ms: 86_400_000, // 24 hours
        }
    }
}

/// Errors returned by `LeaseManager`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LeaseError {
    #[error("SessionBound lease requires a verified SessionIdentity")]
    MissingSessionIdentity,
    #[error("session `{connection_id}` generation {generation} has already been revoked")]
    SessionRevoked {
        connection_id: String,
        generation: u64,
    },
    #[error("lease TTL {ttl_ms} ms exceeds maximum {max_ttl_ms} ms or is zero")]
    InvalidTtl { ttl_ms: u64, max_ttl_ms: u64 },
    #[error("global lease quota exceeded (max {max})")]
    GlobalQuotaExceeded { max: usize },
    #[error("per-principal lease quota exceeded for `{principal}` (max {max})")]
    PrincipalQuotaExceeded { principal: String, max: usize },
    #[error("lease {lease_id} not found")]
    NotFound { lease_id: u64 },
    #[error("caller `{caller}` does not own lease {lease_id}")]
    NotOwner { caller: String, lease_id: u64 },
}

#[derive(Debug, Default)]
struct LeaseState {
    next_lease_id: u64,
    generation: u64,
    leases: BTreeMap<u64, LeaseHandle>,
    /// Tracks highest revoked generation per `connection_id` so a stale/reconnected
    /// `SessionIdentity` can never resurrect or acquire under an old generation.
    revoked_sessions: BTreeMap<String, u64>,
}

/// Thread-safe unified lease manager (`M16.LEASES`, `ADR-11`).
pub struct LeaseManager {
    quotas: LeaseQuotas,
    state: Mutex<LeaseState>,
}

impl Default for LeaseManager {
    fn default() -> Self {
        Self::new(LeaseQuotas::default())
    }
}

impl LeaseManager {
    /// Creates a new `LeaseManager` with the given quotas.
    #[must_use]
    pub fn new(quotas: LeaseQuotas) -> Self {
        Self {
            quotas,
            state: Mutex::new(LeaseState::default()),
        }
    }

    /// Acquires (or upserts for `ExplicitOrProfileBound` on same `(principal, resource)`) a lease.
    pub fn acquire(&self, req: LeaseRequest, now_awake_ns: u64) -> Result<LeaseHandle, LeaseError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::expire_due_locked(&mut st, now_awake_ns);

        if req.scope == LeaseScope::SessionBound && req.session.is_none() {
            return Err(LeaseError::MissingSessionIdentity);
        }

        if let Some(ref sess) = req.session {
            if let Some(&revoked_gen) = st.revoked_sessions.get(&sess.connection_id) {
                if sess.generation <= revoked_gen {
                    return Err(LeaseError::SessionRevoked {
                        connection_id: sess.connection_id.clone(),
                        generation: sess.generation,
                    });
                }
            }
        }

        let expires_at_awake_ns = match req.ttl_ms {
            None => None,
            Some(0) => {
                return Err(LeaseError::InvalidTtl {
                    ttl_ms: 0,
                    max_ttl_ms: self.quotas.max_ttl_ms,
                });
            }
            Some(ttl_ms) if ttl_ms > self.quotas.max_ttl_ms => {
                return Err(LeaseError::InvalidTtl {
                    ttl_ms,
                    max_ttl_ms: self.quotas.max_ttl_ms,
                });
            }
            Some(ttl_ms) => Some(now_awake_ns.saturating_add(ttl_ms.saturating_mul(1_000_000))),
        };

        // Upsert semantics for ExplicitOrProfileBound on the same `(principal, resource)` (`M16 §6.1`).
        let existing_id = if req.scope == LeaseScope::ExplicitOrProfileBound {
            st.leases
                .iter()
                .find(|(_, h)| {
                    h.scope == LeaseScope::ExplicitOrProfileBound
                        && h.principal == req.principal.quota_key
                        && h.resource == req.resource
                })
                .map(|(&id, _)| id)
        } else {
            None
        };

        if existing_id.is_none() {
            if st.leases.len() >= self.quotas.max_total_leases {
                return Err(LeaseError::GlobalQuotaExceeded {
                    max: self.quotas.max_total_leases,
                });
            }
            let principal_count = st
                .leases
                .values()
                .filter(|h| h.principal == req.principal.quota_key)
                .count();
            if principal_count >= self.quotas.max_leases_per_principal {
                return Err(LeaseError::PrincipalQuotaExceeded {
                    principal: req.principal.quota_key,
                    max: self.quotas.max_leases_per_principal,
                });
            }
        }

        let lease_id = match existing_id {
            Some(id) => id,
            None => {
                st.next_lease_id = st.next_lease_id.saturating_add(1);
                st.next_lease_id
            }
        };
        st.generation = st.generation.saturating_add(1);

        let handle = LeaseHandle {
            lease_id,
            resource: req.resource,
            scope: req.scope,
            priority: req.priority,
            principal: req.principal.quota_key,
            session: req.session,
            acquired_at_awake_ns: now_awake_ns,
            expires_at_awake_ns,
            payload: req.payload,
        };
        st.leases.insert(lease_id, handle.clone());
        Ok(handle)
    }

    /// Releases a lease by ID. If `caller_principal` is `Some`, enforces ownership.
    pub fn release(
        &self,
        lease_id: u64,
        caller_principal: Option<&str>,
    ) -> Result<LeaseHandle, LeaseError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(existing) = st.leases.get(&lease_id) else {
            return Err(LeaseError::NotFound { lease_id });
        };
        if let Some(caller) = caller_principal {
            if existing.principal != caller {
                return Err(LeaseError::NotOwner {
                    caller: caller.to_string(),
                    lease_id,
                });
            }
        }
        let removed = st
            .leases
            .remove(&lease_id)
            .ok_or(LeaseError::NotFound { lease_id })?;
        st.generation = st.generation.saturating_add(1);
        Ok(removed)
    }

    /// Revokes all `SessionBound` leases belonging to `session` (matching `connection_id` and
    /// `generation <= session.generation`) and fences that generation against resurrection.
    pub fn revoke_session(&self, session: &SessionIdentity) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = st
            .revoked_sessions
            .entry(session.connection_id.clone())
            .or_insert(0);
        if session.generation > *entry {
            *entry = session.generation;
        }

        let to_remove: Vec<u64> = st
            .leases
            .iter()
            .filter(|(_, h)| {
                h.scope == LeaseScope::SessionBound
                    && h.session.as_ref().is_some_and(|s| {
                        s.connection_id == session.connection_id
                            && s.generation <= session.generation
                    })
            })
            .map(|(&id, _)| id)
            .collect();

        let mut removed = Vec::with_capacity(to_remove.len());
        for id in to_remove {
            if let Some(h) = st.leases.remove(&id) {
                removed.push(h);
            }
        }
        if !removed.is_empty() {
            st.generation = st.generation.saturating_add(1);
        }
        removed
    }

    /// Revokes all `ExplicitOrProfileBound` leases for `resource` (e.g., on explicit profile switch).
    pub fn revoke_profile_bound(&self, resource: &LeaseResource) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let to_remove: Vec<u64> = st
            .leases
            .iter()
            .filter(|(_, h)| {
                h.scope == LeaseScope::ExplicitOrProfileBound && &h.resource == resource
            })
            .map(|(&id, _)| id)
            .collect();
        let mut removed = Vec::with_capacity(to_remove.len());
        for id in to_remove {
            if let Some(h) = st.leases.remove(&id) {
                removed.push(h);
            }
        }
        if !removed.is_empty() {
            st.generation = st.generation.saturating_add(1);
        }
        removed
    }

    /// Expires all leases whose `expires_at_awake_ns <= now_awake_ns`.
    pub fn expire_due(&self, now_awake_ns: u64) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::expire_due_locked(&mut st, now_awake_ns)
    }

    /// Returns `(generation, active_leases)` in deterministic `lease_id` order.
    #[must_use]
    pub fn active_leases(&self, now_awake_ns: u64) -> (u64, Vec<LeaseHandle>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::expire_due_locked(&mut st, now_awake_ns);
        (st.generation, st.leases.values().cloned().collect())
    }

    /// Resolves the highest-priority active lease for `resource` (tie-broken by most recent `lease_id`).
    #[must_use]
    pub fn effective_lease(
        &self,
        resource: &LeaseResource,
        now_awake_ns: u64,
    ) -> Option<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::expire_due_locked(&mut st, now_awake_ns);
        st.leases
            .values()
            .filter(|h| &h.resource == resource)
            .max_by_key(|h| (h.priority, h.lease_id))
            .cloned()
    }

    /// Returns the number of currently active leases without mutating state.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leases
            .len()
    }

    /// Returns `true` if there are no active leases.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns distinct active principals (deterministic order).
    #[must_use]
    pub fn active_principals(&self) -> BTreeSet<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leases
            .values()
            .map(|h| h.principal.clone())
            .collect()
    }

    fn expire_due_locked(st: &mut LeaseState, now_awake_ns: u64) -> Vec<LeaseHandle> {
        let expired_ids: Vec<u64> = st
            .leases
            .iter()
            .filter(|(_, h)| h.expires_at_awake_ns.is_some_and(|exp| now_awake_ns >= exp))
            .map(|(&id, _)| id)
            .collect();
        let mut removed = Vec::with_capacity(expired_ids.len());
        for id in expired_ids {
            if let Some(h) = st.leases.remove(&id) {
                removed.push(h);
            }
        }
        if !removed.is_empty() {
            st.generation = st.generation.saturating_add(1);
        }
        removed
    }

    /// Maps trust zone + interactive flag to server-assigned `LeasePriority` (`ADR-11`).
    #[must_use]
    pub const fn resolve_server_priority(
        trust_zone: ucc_contracts::TrustZone,
        interactive: bool,
    ) -> LeasePriority {
        match trust_zone {
            ucc_contracts::TrustZone::Zone1Core => LeasePriority::Safety,
            ucc_contracts::TrustZone::Zone2Extension => LeasePriority::Auto,
            ucc_contracts::TrustZone::Zone3UserSession => {
                if interactive {
                    LeasePriority::Interactive
                } else {
                    LeasePriority::User
                }
            }
        }
    }
}
