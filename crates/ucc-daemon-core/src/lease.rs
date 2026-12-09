// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified `LeaseManager` (`SessionBound` + `ExplicitOrProfileBound`, server-assigned priorities,
//! per-principal & global quotas + Core reserved slots, dual-axis `OpDeadline::{Awake, Boot}` TTL
//! expiry, and monotonic `SessionIdentity` revocation) (`M16.LEASES`, `ADR-11`, `F-05`).

use std::sync::{Arc, Mutex};

use ucc_contracts::{
    AuthContext, LeaseHandle, LeasePriority, LeaseRequest, LeaseResource, LeaseScope,
    SessionIdentity, TrustZone, MAX_LEASE_TTL_MS,
};
use ucc_core::clock::{AwakeDeadline, AwakeInstant, BootTimestamp, OpDeadline};

pub use crate::lease_types::{LeaseError, LeaseQuotas, LeaseSnapshot};
use crate::lease_types::{LeaseState, SnapshotKind};

/// Upper bound on retained revoked session tombstones to prevent unbounded RSS growth.
const MAX_REVOKED_SESSIONS: usize = 4096;

/// Thread-safe unified lease manager (`M16.LEASES`).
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
    /// Creates a new `LeaseManager` with the given quotas (clamping `max_ttl_ms` to `MAX_LEASE_TTL_MS`).
    #[must_use]
    pub fn new(mut quotas: LeaseQuotas) -> Self {
        quotas.max_ttl_ms = quotas.max_ttl_ms.clamp(1, MAX_LEASE_TTL_MS);
        Self {
            quotas,
            state: Mutex::new(LeaseState::default()),
        }
    }

    /// Acquires or upserts a lease at `now_awake_ns` (monotonic awake clock).
    ///
    /// Priority is strictly server-validated: only internal core callers (`internal:*` with
    /// `uid == Some(0)` and `transport_id.is_none()`) can obtain `Safety` or `HardwareKey`.
    pub fn acquire(&self, req: LeaseRequest, now_awake_ns: u64) -> Result<LeaseHandle, LeaseError> {
        self.acquire_with_previous(req, now_awake_ns)
            .map(|(handle, _)| handle)
    }

    /// Acquires or upserts a lease and atomically returns `(new_handle, previous_snapshot)` when
    /// an existing lease matching the exact upsert key was overwritten.
    pub fn acquire_with_previous(
        &self,
        req: LeaseRequest,
        now_awake_ns: u64,
    ) -> Result<(LeaseHandle, Option<LeaseSnapshot>), LeaseError> {
        self.acquire_internal(req, now_awake_ns, None, false)
    }

    pub(crate) fn acquire_internal(
        &self,
        req: LeaseRequest,
        now_awake_ns: u64,
        now_boot: Option<BootTimestamp>,
        use_boot_clock: bool,
    ) -> Result<(LeaseHandle, Option<LeaseSnapshot>), LeaseError> {
        let is_core = req.principal.quota_key.starts_with("internal:")
            && req.principal.uid == Some(0)
            && req.principal.transport_id.is_none();
        let effective_priority = if is_core {
            req.priority
        } else {
            req.priority.min(LeasePriority::User)
        };

        if req.scope == LeaseScope::SessionBound {
            let Some(ref sess) = req.session else {
                return Err(LeaseError::MissingSessionIdentity);
            };
            if sess.connection_id.is_empty() {
                return Err(LeaseError::MissingSessionIdentity);
            }
            if sess.principal != req.principal.quota_key {
                return Err(LeaseError::SessionPrincipalMismatch {
                    session_principal: sess.principal.clone(),
                    caller_principal: req.principal.quota_key.clone(),
                });
            }
        }

        if use_boot_clock && !now_boot.is_some_and(|b| b.boot_id != [0u8; 16]) {
            return Err(LeaseError::InvalidBootClock);
        }

        let (expires_at_awake_ns, op_deadline) = match req.ttl_ms {
            Some(0) => {
                return Err(LeaseError::InvalidTtl {
                    ttl_ms: 0,
                    max_ttl_ms: self.quotas.max_ttl_ms,
                });
            }
            Some(ms) if ms > self.quotas.max_ttl_ms => {
                return Err(LeaseError::InvalidTtl {
                    ttl_ms: ms,
                    max_ttl_ms: self.quotas.max_ttl_ms,
                });
            }
            Some(ms) => {
                let ttl_ns = ms.checked_mul(1_000_000).ok_or(LeaseError::InvalidTtl {
                    ttl_ms: ms,
                    max_ttl_ms: self.quotas.max_ttl_ms,
                })?;
                let awake_exp = now_awake_ns
                    .checked_add(ttl_ns)
                    .ok_or(LeaseError::InvalidTtl {
                        ttl_ms: ms,
                        max_ttl_ms: self.quotas.max_ttl_ms,
                    })?;
                let dl = if use_boot_clock {
                    let bt = now_boot
                        .filter(|b| b.boot_id != [0u8; 16])
                        .ok_or(LeaseError::InvalidBootClock)?;
                    let boot_exp =
                        bt.boot_ns
                            .checked_add(ttl_ns)
                            .ok_or(LeaseError::InvalidTtl {
                                ttl_ms: ms,
                                max_ttl_ms: self.quotas.max_ttl_ms,
                            })?;
                    OpDeadline::Boot(BootTimestamp::new(bt.boot_id, boot_exp))
                } else {
                    OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(awake_exp)))
                };
                (Some(awake_exp), Some(dl))
            }
            None => (None, None),
        };

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, now_boot);

        if req.scope == LeaseScope::SessionBound {
            if let Some(ref sess) = req.session {
                if let Some(&(revoked_gen, _)) =
                    st.revoked_sessions.get(sess.connection_id.as_str())
                {
                    if sess.generation <= revoked_gen {
                        return Err(LeaseError::SessionRevoked {
                            connection_id: sess.connection_id.clone(),
                            generation: sess.generation,
                            revoked_gen,
                        });
                    }
                }
            }
        }

        // Upsert singleton override resources (TempProfile / TempFanCurves) to prevent leaks;
        // PowerInhibit and Custom resources may hold multiple distinct active leases per caller.
        let supports_upsert = matches!(
            req.resource,
            LeaseResource::TempProfile | LeaseResource::TempFanCurves
        );
        let existing_id = if supports_upsert {
            st.leases
                .values()
                .find(|h| {
                    st.core_lease_ids.contains(&h.lease_id) == is_core
                        && h.scope == req.scope
                        && h.principal == req.principal.quota_key
                        && h.resource == req.resource
                        && h.priority == effective_priority
                        && match req.scope {
                            LeaseScope::SessionBound => h.session == req.session,
                            LeaseScope::ExplicitOrProfileBound => true,
                        }
                })
                .map(|h| h.lease_id)
        } else {
            None
        };

        if existing_id.is_none() {
            if is_core {
                let core_count = st.core_lease_ids.len();
                if core_count >= self.quotas.core_reserved_slots {
                    return Err(LeaseError::GlobalQuotaExceeded {
                        max: self.quotas.core_reserved_slots,
                    });
                }
            } else {
                let (user_total, principal_count) = Self::non_core_pool_counts(
                    &st,
                    req.resource == LeaseResource::PowerInhibit,
                    &req.principal.quota_key,
                );
                if user_total >= self.quotas.max_total_leases {
                    return Err(LeaseError::GlobalQuotaExceeded {
                        max: self.quotas.max_total_leases,
                    });
                }
                if principal_count >= self.quotas.max_leases_per_principal {
                    return Err(LeaseError::PrincipalQuotaExceeded {
                        principal: req.principal.quota_key,
                        max: self.quotas.max_leases_per_principal,
                    });
                }
            }
        }

        let lease_id = match existing_id {
            Some(id) => id,
            None => {
                let id = st.next_lease_id;
                st.next_lease_id = st.next_lease_id.saturating_add(1);
                id
            }
        };
        let acquired_seq = st.next_seq;
        st.next_seq = st.next_seq.saturating_add(1);

        let handle = LeaseHandle {
            lease_id,
            acquired_seq,
            resource: req.resource,
            scope: req.scope,
            priority: effective_priority,
            principal: req.principal.quota_key,
            session: req.session,
            acquired_at_awake_ns: now_awake_ns,
            expires_at_awake_ns,
            revoke_on_power_state_change: req.revoke_on_power_state_change,
            is_active_console: req.is_active_console,
            payload: req.payload,
        };

        let prev_is_core = existing_id.is_some_and(|id| st.core_lease_ids.contains(&id));
        let prev_deadline = existing_id.and_then(|id| st.lease_deadlines.remove(&id));
        if let Some(exp) = expires_at_awake_ns {
            st.min_expiry_awake_ns = st.min_expiry_awake_ns.min(exp);
        }
        if let Some(dl) = op_deadline {
            if matches!(dl, OpDeadline::Boot(_)) {
                st.has_boot_deadlines = true;
            }
            st.lease_deadlines.insert(lease_id, dl);
        }
        let previous = st
            .leases
            .insert(lease_id, handle.clone())
            .filter(|_| existing_id.is_some())
            .map(|prev_handle| LeaseSnapshot {
                handle: prev_handle,
                is_core: prev_is_core,
                kind: SnapshotKind::Overwritten {
                    replaced_by_seq: acquired_seq,
                },
                deadline: prev_deadline,
            });
        if is_core {
            st.core_lease_ids.insert(lease_id);
        } else {
            st.core_lease_ids.remove(&lease_id);
        }
        st.generation = st.generation.saturating_add(1);
        Ok((handle, previous))
    }

    /// Explicitly releases a lease by ID with authorization check (`owner / root / Zone1Core`).
    /// `Safety` leases can only be released by `TrustZone::Zone1Core`.
    pub fn release_authorized(
        &self,
        lease_id: u64,
        caller: &AuthContext,
        now_awake_ns: u64,
    ) -> Result<LeaseHandle, LeaseError> {
        self.release_authorized_with_snapshot(lease_id, caller, now_awake_ns)
            .map(|snap| snap.handle)
    }

    /// Authorized release returning a [`LeaseSnapshot`] so callers can restore the lease on
    /// downstream hardware/reconcile failure.
    pub fn release_authorized_with_snapshot(
        &self,
        lease_id: u64,
        caller: &AuthContext,
        now_awake_ns: u64,
    ) -> Result<LeaseSnapshot, LeaseError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut st, now_awake_ns);
        let Some(existing) = st.leases.get(&lease_id) else {
            return Err(LeaseError::NotFound { lease_id });
        };
        if existing.priority == LeasePriority::Safety && caller.trust_zone != TrustZone::Zone1Core {
            return Err(LeaseError::NotOwner {
                caller: caller.principal.quota_key.clone(),
                lease_id,
            });
        }
        let is_owner = existing.principal == caller.principal.quota_key;
        let is_admin =
            caller.trust_zone == TrustZone::Zone1Core || caller.principal.is_privileged_admin();
        if !is_owner && !is_admin {
            return Err(LeaseError::NotOwner {
                caller: caller.principal.quota_key.clone(),
                lease_id,
            });
        }
        let removed = st
            .leases
            .remove(&lease_id)
            .ok_or(LeaseError::NotFound { lease_id })?;
        let is_core = st.core_lease_ids.remove(&lease_id);
        let deadline = st.lease_deadlines.remove(&lease_id);
        Self::finish_removal(&mut st, true);
        Ok(LeaseSnapshot {
            kind: SnapshotKind::Removed,
            handle: removed,
            is_core,
            deadline,
        })
    }

    /// Atomically revokes all active (non-expired) leases matching `predicate` for which
    /// `caller` is authorized (`owner / privileged admin / Zone1Core`; `Safety` leases require
    /// `TrustZone::Zone1Core`), under a single internal mutex acquisition.
    #[must_use]
    pub fn revoke_matching<F>(
        &self,
        caller: &AuthContext,
        now_awake_ns: u64,
        mut predicate: F,
    ) -> usize
    where
        F: FnMut(&LeaseHandle) -> bool,
    {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut st, now_awake_ns);
        let is_core_zone = caller.trust_zone == TrustZone::Zone1Core;
        let is_admin = is_core_zone || caller.principal.is_privileged_admin();
        let mut revoked = 0usize;
        {
            let LeaseState {
                leases,
                core_lease_ids,
                lease_deadlines,
                ..
            } = &mut *st;
            leases.retain(|&lease_id, existing| {
                if !predicate(existing) {
                    return true;
                }
                if existing.priority == LeasePriority::Safety && !is_core_zone {
                    return true;
                }
                let is_owner = existing.principal == caller.principal.quota_key;
                if !is_owner && !is_admin {
                    return true;
                }
                core_lease_ids.remove(&lease_id);
                lease_deadlines.remove(&lease_id);
                revoked += 1;
                false
            });
        }
        Self::finish_removal(&mut st, revoked > 0);
        revoked
    }

    fn non_core_pool_counts(
        st: &LeaseState,
        is_power_inhibit: bool,
        principal: &str,
    ) -> (usize, usize) {
        let mut total = 0usize;
        let mut principal_count = 0usize;
        for h in st.leases.values() {
            if (h.resource == LeaseResource::PowerInhibit) == is_power_inhibit
                && !st.core_lease_ids.contains(&h.lease_id)
            {
                total += 1;
                if h.principal == principal {
                    principal_count += 1;
                }
            }
        }
        (total, principal_count)
    }

    pub(crate) fn finish_removal(st: &mut LeaseState, changed: bool) {
        if changed {
            if st.leases.is_empty() {
                st.min_expiry_awake_ns = u64::MAX;
                st.has_boot_deadlines = false;
            }
            st.generation = st.generation.saturating_add(1);
        }
    }

    /// Renews TTL of an active lease (`M16 §4.4`).
    pub fn renew(
        &self,
        lease_id: u64,
        caller: &AuthContext,
        ttl_ms: u64,
        now_awake_ns: u64,
    ) -> Result<LeaseHandle, LeaseError> {
        let invalid_ttl = || LeaseError::InvalidTtl {
            ttl_ms,
            max_ttl_ms: self.quotas.max_ttl_ms,
        };
        if ttl_ms == 0 || ttl_ms > self.quotas.max_ttl_ms {
            return Err(invalid_ttl());
        }
        let ttl_ns = ttl_ms.checked_mul(1_000_000).ok_or_else(invalid_ttl)?;
        let new_exp = now_awake_ns.checked_add(ttl_ns).ok_or_else(invalid_ttl)?;

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut st, now_awake_ns);
        let Some(existing) = st.leases.get(&lease_id) else {
            return Err(LeaseError::NotFound { lease_id });
        };
        if existing.priority == LeasePriority::Safety && caller.trust_zone != TrustZone::Zone1Core {
            return Err(LeaseError::NotOwner {
                caller: caller.principal.quota_key.clone(),
                lease_id,
            });
        }
        let is_owner = existing.principal == caller.principal.quota_key;
        let is_admin =
            caller.trust_zone == TrustZone::Zone1Core || caller.principal.is_privileged_admin();
        if !is_owner && !is_admin {
            return Err(LeaseError::NotOwner {
                caller: caller.principal.quota_key.clone(),
                lease_id,
            });
        }
        if matches!(st.lease_deadlines.get(&lease_id), Some(OpDeadline::Boot(_))) {
            return Err(LeaseError::BootClockRequired { lease_id });
        }
        let Some(existing) = st.leases.get_mut(&lease_id) else {
            return Err(LeaseError::NotFound { lease_id });
        };
        existing.expires_at_awake_ns = Some(new_exp);
        let updated = existing.clone();
        st.lease_deadlines.insert(
            lease_id,
            OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(new_exp))),
        );
        st.min_expiry_awake_ns = st.min_expiry_awake_ns.min(new_exp);
        st.generation = st.generation.saturating_add(1);
        Ok(updated)
    }

    /// Revokes all `SessionBound` leases matching `session` (`connection_id` + `generation <= session.generation`)
    /// and records the bounded revocation watermark to prevent resurrection (`ADR-11`).
    pub fn revoke_session(&self, session: &SessionIdentity) -> Vec<LeaseHandle> {
        if session.connection_id.is_empty() {
            return Vec::new();
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *guard;
        let bump_ticket = |next_ticket: &mut u64| {
            let t = *next_ticket;
            *next_ticket = next_ticket.saturating_add(1);
            t
        };
        if let Some((revoked_gen, old_ticket)) =
            st.revoked_sessions.get_mut(session.connection_id.as_str())
        {
            if session.generation > *revoked_gen {
                *revoked_gen = session.generation;
                let prev_ticket = *old_ticket;
                let new_ticket = bump_ticket(&mut st.next_revoked_ticket);
                *old_ticket = new_ticket;
                if let Some(moved) = st.revoked_order.remove(&prev_ticket) {
                    st.revoked_order.insert(new_ticket, moved);
                }
            }
        } else {
            if st.revoked_sessions.len() >= MAX_REVOKED_SESSIONS {
                if let Some((_, oldest)) = st.revoked_order.pop_first() {
                    st.revoked_sessions.remove(&oldest);
                }
            }
            let ticket = bump_ticket(&mut st.next_revoked_ticket);
            let conn_id: Arc<str> = Arc::from(session.connection_id.as_str());
            st.revoked_order.insert(ticket, Arc::clone(&conn_id));
            st.revoked_sessions
                .insert(conn_id, (session.generation, ticket));
        }

        let removed = Self::extract_matching(st, |h| {
            h.scope == LeaseScope::SessionBound
                && h.priority != LeasePriority::Safety
                && h.session.as_ref().is_some_and(|s| {
                    s.connection_id == session.connection_id && s.generation <= session.generation
                })
        });
        Self::finish_removal(st, !removed.is_empty());
        removed
    }

    /// Revokes `ExplicitOrProfileBound` leases for `resource` with `priority <= HardwareKey`,
    /// NEVER revoking `LeasePriority::Safety` (`M16 §4.4`).
    pub fn revoke_profile_bound(&self, resource: &LeaseResource) -> Vec<LeaseHandle> {
        self.revoke_profile_bound_impl(resource, None)
    }

    /// Time-aware variant of [`Self::revoke_profile_bound`] that prunes expired leases at `now_awake_ns`
    /// before revoking `ExplicitOrProfileBound` leases.
    pub fn revoke_profile_bound_at(
        &self,
        resource: &LeaseResource,
        now_awake_ns: u64,
    ) -> Vec<LeaseHandle> {
        self.revoke_profile_bound_impl(resource, Some(now_awake_ns))
    }

    fn revoke_profile_bound_impl(
        &self,
        resource: &LeaseResource,
        now_awake_ns: Option<u64>,
    ) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(now) = now_awake_ns {
            Self::prune_expired_locked(&mut st, now);
        }
        let removed = Self::extract_matching(&mut st, |h| {
            h.scope == LeaseScope::ExplicitOrProfileBound
                && &h.resource == resource
                && h.priority <= LeasePriority::HardwareKey
        });
        Self::finish_removal(&mut st, !removed.is_empty());
        removed
    }

    /// Prunes TTL-expired leases at `now_awake_ns` and revokes non-`Safety` profile-bound leases
    /// authorized for `caller`, returning rollback snapshots.
    pub fn revoke_profile_bound_authorized_with_snapshots_at(
        &self,
        resource: &LeaseResource,
        caller: &AuthContext,
        now_awake_ns: Option<u64>,
    ) -> Vec<LeaseSnapshot> {
        let is_admin =
            caller.trust_zone == TrustZone::Zone1Core || caller.principal.is_privileged_admin();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(now) = now_awake_ns {
            Self::prune_expired_locked(&mut st, now);
        }
        let ids: Vec<u64> = st
            .leases
            .iter()
            .filter(|(_, h)| {
                h.scope == LeaseScope::ExplicitOrProfileBound
                    && &h.resource == resource
                    && h.priority <= LeasePriority::HardwareKey
                    && (is_admin || h.principal == caller.principal.quota_key)
            })
            .map(|(&id, _)| id)
            .collect();
        let mut removed = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(handle) = st.leases.remove(&id) {
                let is_core = st.core_lease_ids.remove(&id);
                let deadline = st.lease_deadlines.remove(&id);
                removed.push(LeaseSnapshot {
                    kind: SnapshotKind::Removed,
                    handle,
                    is_core,
                    deadline,
                });
            }
        }
        Self::finish_removal(&mut st, !removed.is_empty());
        removed
    }

    /// Time-aware restoration of removed lease snapshots when downstream hardware
    /// reconciliation fails.
    pub fn restore_removed_snapshots_at(
        &self,
        snapshots: Vec<LeaseSnapshot>,
        now_awake_ns: Option<u64>,
    ) {
        if snapshots.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(now) = now_awake_ns {
            Self::prune_expired_locked(&mut st, now);
        }
        let mut restored_any = false;
        for snap in snapshots {
            if !matches!(snap.kind, SnapshotKind::Removed) {
                continue;
            }
            if let (Some(now), Some(exp)) = (now_awake_ns, snap.handle.expires_at_awake_ns) {
                if now >= exp {
                    continue;
                }
            }
            let lease_id = snap.handle.lease_id;
            if st.leases.contains_key(&lease_id) {
                continue;
            }
            if snap.handle.scope == LeaseScope::SessionBound {
                if let Some(ref sess) = snap.handle.session {
                    if let Some(&(revoked_gen, _)) =
                        st.revoked_sessions.get(sess.connection_id.as_str())
                    {
                        if sess.generation <= revoked_gen {
                            continue;
                        }
                    }
                }
            }
            if matches!(
                snap.handle.resource,
                LeaseResource::TempProfile | LeaseResource::TempFanCurves
            ) && st.leases.values().any(|h| {
                st.core_lease_ids.contains(&h.lease_id) == snap.is_core
                    && h.scope == snap.handle.scope
                    && h.principal == snap.handle.principal
                    && h.resource == snap.handle.resource
                    && h.priority == snap.handle.priority
                    && match snap.handle.scope {
                        LeaseScope::SessionBound => h.session == snap.handle.session,
                        LeaseScope::ExplicitOrProfileBound => true,
                    }
            }) {
                continue;
            }
            if snap.is_core {
                if st.core_lease_ids.len() >= self.quotas.core_reserved_slots {
                    continue;
                }
            } else {
                let (non_core_total, p_count) = Self::non_core_pool_counts(
                    &st,
                    snap.handle.resource == LeaseResource::PowerInhibit,
                    &snap.handle.principal,
                );
                if non_core_total >= self.quotas.max_total_leases
                    || p_count >= self.quotas.max_leases_per_principal
                {
                    continue;
                }
            }
            if let Some(exp) = snap.handle.expires_at_awake_ns {
                st.min_expiry_awake_ns = st.min_expiry_awake_ns.min(exp);
            }
            if let Some(dl) = snap.deadline {
                if matches!(dl, OpDeadline::Boot(_)) {
                    st.has_boot_deadlines = true;
                }
                st.lease_deadlines.insert(lease_id, dl);
            }
            if snap.is_core {
                st.core_lease_ids.insert(lease_id);
            } else {
                st.core_lease_ids.remove(&lease_id);
            }
            st.leases.insert(lease_id, snap.handle);
            restored_any = true;
        }
        if restored_any {
            st.generation = st.generation.saturating_add(1);
        }
    }

    /// Restores a previously snapshotted lease returned by [`Self::acquire_with_previous`]
    /// after a failed upsert mutation, preserving its exact `is_core` slot membership.
    pub fn restore_snapshot(&self, snapshot: LeaseSnapshot) {
        self.restore_snapshot_impl(snapshot, None);
    }

    /// Time-aware variant of [`Self::restore_snapshot`] that skips restoring a lease whose TTL
    /// already elapsed by `now_awake_ns`.
    pub fn restore_snapshot_at(&self, snapshot: LeaseSnapshot, now_awake_ns: u64) {
        self.restore_snapshot_impl(snapshot, Some(now_awake_ns));
    }

    fn restore_snapshot_impl(&self, snapshot: LeaseSnapshot, now_awake_ns: Option<u64>) {
        let SnapshotKind::Overwritten { replaced_by_seq } = snapshot.kind else {
            return;
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(now) = now_awake_ns {
            Self::prune_expired_locked(&mut st, now);
        }
        let lease_id = snapshot.handle.lease_id;
        if !st
            .leases
            .get(&lease_id)
            .is_some_and(|cur| cur.acquired_seq == replaced_by_seq)
        {
            return;
        }
        if let Some(now) = now_awake_ns {
            if snapshot
                .handle
                .expires_at_awake_ns
                .is_some_and(|exp| now >= exp)
            {
                st.leases.remove(&lease_id);
                st.core_lease_ids.remove(&lease_id);
                st.lease_deadlines.remove(&lease_id);
                Self::finish_removal(&mut st, true);
                return;
            }
        }
        if let Some(exp) = snapshot.handle.expires_at_awake_ns {
            st.min_expiry_awake_ns = st.min_expiry_awake_ns.min(exp);
        }
        if let Some(dl) = snapshot.deadline {
            if matches!(dl, OpDeadline::Boot(_)) {
                st.has_boot_deadlines = true;
            }
            st.lease_deadlines.insert(lease_id, dl);
        } else {
            st.lease_deadlines.remove(&lease_id);
        }
        if snapshot.is_core {
            st.core_lease_ids.insert(lease_id);
        } else {
            st.core_lease_ids.remove(&lease_id);
        }
        st.leases.insert(lease_id, snapshot.handle);
        st.generation = st.generation.saturating_add(1);
    }

    /// Expires all leases whose TTL elapsed at or before `now_awake_ns`.
    pub fn expire_due(&self, now_awake_ns: u64) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::expire_due_locked(&mut st, now_awake_ns)
    }

    /// Returns `(generation, active_leases)` after pruning expired leases.
    #[must_use]
    pub fn active_leases(&self, now_awake_ns: u64) -> (u64, Vec<LeaseHandle>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut st, now_awake_ns);
        (st.generation, st.leases.values().cloned().collect())
    }

    /// Returns the number of non-expired leases at `now_awake_ns` without mutating state.
    #[must_use]
    pub fn active_count(&self, now_awake_ns: u64) -> usize {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now_awake_ns < st.min_expiry_awake_ns {
            return st.leases.len();
        }
        st.leases
            .values()
            .filter(|h| h.expires_at_awake_ns.is_none_or(|exp| now_awake_ns < exp))
            .count()
    }

    /// Resolves the highest-precedence active lease for `resource` using `(priority, is_active_console, acquired_seq)` (`ADR-11`).
    #[must_use]
    pub fn effective_lease(
        &self,
        resource: &LeaseResource,
        now_awake_ns: u64,
    ) -> Option<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut st, now_awake_ns);
        st.leases
            .values()
            .filter(|h| &h.resource == resource)
            .max_by_key(|h| (h.priority, h.is_active_console, h.acquired_seq))
            .cloned()
    }
}

#[path = "lease_ops.rs"]
mod lease_ops;
