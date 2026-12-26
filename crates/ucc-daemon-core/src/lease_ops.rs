// SPDX-License-Identifier: GPL-3.0-or-later
//! Helper, query, and dual-clock (`OpDeadline::{Awake, Boot}` / `BootTimestamp`) operations
//! for [`super::LeaseManager`] (`F-05`, `C02`, `C08`).

use ucc_contracts::{
    AuthContext, LeaseHandle, LeasePriority, LeaseRequest, LeaseResource, TrustZone,
};
use ucc_core::clock::{AwakeDeadline, AwakeInstant, BootTimestamp, OpDeadline};

use super::LeaseManager;
use crate::lease_types::{LeaseError, LeaseSnapshot, LeaseState, SnapshotKind};

impl LeaseManager {
    /// Returns the maximum numeric `"rank"` across all active `PowerInhibit` leases (`M16 §4.4`).
    /// Prefer [`Self::effective_power_inhibit_rank_dual`] when `BootTimestamp` is available.
    #[must_use]
    pub fn effective_power_inhibit_rank(&self, now_awake_ns: u64) -> Option<u64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked(&mut st, now_awake_ns);
        st.leases
            .values()
            .filter(|h| h.resource == LeaseResource::PowerInhibit)
            .filter_map(|h| h.payload.get("rank").and_then(serde_json::Value::as_u64))
            .max()
    }

    /// Dual-clock variant of [`Self::effective_power_inhibit_rank`] that prunes both `Awake` and
    /// `Boot` expired leases at `(now_awake_ns, now_boot)` (`W3-09`).
    #[must_use]
    pub fn effective_power_inhibit_rank_dual(
        &self,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Option<u64> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
        st.leases
            .values()
            .filter(|h| h.resource == LeaseResource::PowerInhibit)
            .filter_map(|h| h.payload.get("rank").and_then(serde_json::Value::as_u64))
            .max()
    }

    /// Acquires or upserts a lease bound to either `OpDeadline::Boot` (`use_boot_clock == true`,
    /// expiring across S3/S4 sleep and reboot) or `OpDeadline::Awake` (`F-05`, `C02`, `C08`).
    pub fn acquire_with_deadline(
        &self,
        req: LeaseRequest,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
        use_boot_clock: bool,
    ) -> Result<(LeaseHandle, Option<LeaseSnapshot>), LeaseError> {
        self.acquire_internal(req, now_awake_ns, Some(now_boot), use_boot_clock)
    }

    /// Acquires or upserts a lease whose TTL is enforced on the reboot- and sleep-safe
    /// `OpDeadline::Boot` axis (`F-05`, `C02`, `C08`).
    pub fn acquire_boot(
        &self,
        req: LeaseRequest,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Result<LeaseHandle, LeaseError> {
        self.acquire_with_deadline(req, now_awake_ns, now_boot, true)
            .map(|(h, _)| h)
    }

    /// Returns the typed [`OpDeadline`] bound to `lease_id`, if active and TTL-bounded (`F-05`).
    #[must_use]
    pub fn lease_deadline(&self, lease_id: u64) -> Option<OpDeadline> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lease_deadlines
            .get(&lease_id)
            .copied()
    }

    /// Expires all leases whose `OpDeadline::Awake` or `OpDeadline::Boot` elapsed at
    /// `(now_awake_ns, now_boot)` — expiring `Boot`-axis leases across S3 sleep and reboot (`F-05`).
    pub fn expire_due_dual(&self, now_awake_ns: u64, now_boot: BootTimestamp) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::expire_due_locked_dual(&mut st, now_awake_ns, Some(now_boot))
    }

    /// Returns `(generation, active_leases)` after pruning both `Awake` and `Boot` expired leases.
    #[must_use]
    pub fn active_leases_dual(
        &self,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> (u64, Vec<LeaseHandle>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
        (st.generation, st.leases.values().cloned().collect())
    }

    /// Inspects a single active lease by `lease_id` after pruning expired leases without cloning
    /// the full lease table.
    pub(crate) fn inspect_active_lease_dual<R>(
        &self,
        lease_id: u64,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
        f: impl FnOnce(&LeaseHandle) -> R,
    ) -> Option<R> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
        st.leases.get(&lease_id).map(f)
    }

    /// Returns the number of non-expired leases at `(now_awake_ns, now_boot)` without mutating state.
    #[must_use]
    pub fn active_count_dual(&self, now_awake_ns: u64, now_boot: BootTimestamp) -> usize {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now_awake_ns < st.min_expiry_awake_ns && !st.has_boot_deadlines {
            return st.leases.len();
        }
        st.leases
            .values()
            .filter(|h| {
                !Self::is_lease_expired(
                    h,
                    st.lease_deadlines.get(&h.lease_id),
                    now_awake_ns,
                    Some(now_boot),
                )
            })
            .count()
    }

    /// Resolves the highest-precedence active lease for `resource` at `(now_awake_ns, now_boot)`.
    #[must_use]
    pub fn effective_lease_dual(
        &self,
        resource: &LeaseResource,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Option<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
        st.leases
            .values()
            .filter(|h| &h.resource == resource)
            .max_by_key(|h| (h.priority, h.is_active_console, h.acquired_seq))
            .cloned()
    }

    /// Dual-clock renewal preserving whether `lease_id` uses `OpDeadline::Boot` or `OpDeadline::Awake`.
    pub fn renew_dual(
        &self,
        lease_id: u64,
        caller: &AuthContext,
        ttl_ms: u64,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Result<LeaseHandle, LeaseError> {
        let invalid_ttl = || LeaseError::InvalidTtl {
            ttl_ms,
            max_ttl_ms: self.quotas.max_ttl_ms,
        };
        if ttl_ms == 0 || ttl_ms > self.quotas.max_ttl_ms {
            return Err(invalid_ttl());
        }
        let ttl_ns = ttl_ms.checked_mul(1_000_000).ok_or_else(invalid_ttl)?;
        let new_awake_exp = now_awake_ns.checked_add(ttl_ns).ok_or_else(invalid_ttl)?;

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.lease_deadlines.get(&lease_id), Some(OpDeadline::Boot(_)))
            && now_boot.boot_id == [0u8; 16]
        {
            return Err(LeaseError::InvalidBootClock);
        }
        Self::prune_expired_locked_dual(
            &mut st,
            now_awake_ns,
            Some(now_boot).filter(|b| b.boot_id != [0u8; 16]),
        );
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
        let was_boot = matches!(st.lease_deadlines.get(&lease_id), Some(OpDeadline::Boot(_)));
        if was_boot && now_boot.boot_id == [0u8; 16] {
            return Err(LeaseError::InvalidBootClock);
        }
        let new_deadline = if was_boot {
            let new_boot_exp = now_boot
                .boot_ns
                .checked_add(ttl_ns)
                .ok_or_else(invalid_ttl)?;
            st.has_boot_deadlines = true;
            OpDeadline::Boot(BootTimestamp::new(now_boot.boot_id, new_boot_exp))
        } else {
            OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(new_awake_exp)))
        };
        let (old_exp, updated) = {
            let entry = st
                .leases
                .get_mut(&lease_id)
                .ok_or(LeaseError::NotFound { lease_id })?;
            let old_exp = entry.expires_at_awake_ns;
            entry.expires_at_awake_ns = Some(new_awake_exp);
            (old_exp, entry.clone())
        };
        st.lease_deadlines.insert(lease_id, new_deadline);
        if old_exp == Some(st.min_expiry_awake_ns) && new_awake_exp > st.min_expiry_awake_ns {
            st.min_expiry_awake_ns = st
                .leases
                .values()
                .filter_map(|l| l.expires_at_awake_ns)
                .min()
                .unwrap_or(u64::MAX);
        } else {
            st.min_expiry_awake_ns = st.min_expiry_awake_ns.min(new_awake_exp);
        }
        st.generation = st.generation.saturating_add(1);
        Ok(updated)
    }

    /// Dual-clock authorized release returning a rollback snapshot (`F-05`).
    pub fn release_authorized_with_snapshot_dual(
        &self,
        lease_id: u64,
        caller: &AuthContext,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Result<LeaseSnapshot, LeaseError> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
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
            captured_power_epoch: st.power_state_revocation_epoch,
        })
    }

    /// Dual-clock variant of [`Self::revoke_matching`] that prunes both `Awake` and `Boot`
    /// expired leases at `(now_awake_ns, now_boot)` before revoking authorized matching leases
    /// (`W6-10`).
    #[must_use]
    pub fn revoke_matching_dual<F>(
        &self,
        caller: &AuthContext,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
        mut predicate: F,
    ) -> usize
    where
        F: FnMut(&LeaseHandle) -> bool,
    {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(
            &mut st,
            now_awake_ns,
            Some(now_boot).filter(|b| b.boot_id != [0u8; 16]),
        );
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

    /// Dual-clock profile-bound revocation with rollback snapshots (`F-05`, `F-12`).
    pub fn revoke_profile_bound_with_snapshots_dual(
        &self,
        resource: &LeaseResource,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Vec<LeaseSnapshot> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
        let ids: Vec<u64> = st
            .leases
            .iter()
            .filter(|(_, h)| {
                h.scope == ucc_contracts::LeaseScope::ExplicitOrProfileBound
                    && &h.resource == resource
                    && h.priority <= LeasePriority::HardwareKey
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
                    captured_power_epoch: st.power_state_revocation_epoch,
                });
            }
        }
        Self::finish_removal(&mut st, !removed.is_empty());
        removed
    }

    /// Dual-clock variant of [`Self::revoke_profile_bound_authorized_with_snapshots_at`]: prunes
    /// expired `Awake` and `Boot` leases before revoking authorized non-`Safety` profile-bound
    /// leases, returning rollback snapshots (`W3-09`).
    pub fn revoke_profile_bound_authorized_with_snapshots_at_dual(
        &self,
        resource: &LeaseResource,
        caller: &AuthContext,
        now_awake_ns: Option<u64>,
        now_boot: Option<BootTimestamp>,
    ) -> Vec<LeaseSnapshot> {
        let is_admin =
            caller.trust_zone == TrustZone::Zone1Core || caller.principal.is_privileged_admin();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_opt_locked_dual(&mut st, now_awake_ns, now_boot);
        let ids: Vec<u64> = st
            .leases
            .iter()
            .filter(|(_, h)| {
                h.scope == ucc_contracts::LeaseScope::ExplicitOrProfileBound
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
                    captured_power_epoch: st.power_state_revocation_epoch,
                });
            }
        }
        Self::finish_removal(&mut st, !removed.is_empty());
        removed
    }

    /// Dual-clock restoration of removed lease snapshots when downstream hardware reconciliation
    /// fails, skipping any snapshot whose `Awake` or `Boot` deadline elapsed (`W3-09`).
    pub fn restore_removed_snapshots_at_dual(
        &self,
        snapshots: Vec<LeaseSnapshot>,
        now_awake_ns: Option<u64>,
        now_boot: Option<BootTimestamp>,
    ) {
        if snapshots.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_expired_opt_locked_dual(&mut st, now_awake_ns, now_boot);
        let mut restored_any = false;
        for snap in snapshots {
            if !matches!(snap.kind, SnapshotKind::Removed) {
                continue;
            }
            if Self::is_snapshot_expired(&snap, now_awake_ns, now_boot) {
                continue;
            }
            if snap.handle.revoke_on_power_state_change
                && snap.handle.priority <= LeasePriority::HardwareKey
                && snap.captured_power_epoch < st.power_state_revocation_epoch
            {
                continue;
            }
            let lease_id = snap.handle.lease_id;
            if st.leases.contains_key(&lease_id) {
                continue;
            }
            if snap.handle.scope == ucc_contracts::LeaseScope::SessionBound
                && snap.handle.priority != LeasePriority::Safety
            {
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
                        ucc_contracts::LeaseScope::SessionBound => h.session == snap.handle.session,
                        ucc_contracts::LeaseScope::ExplicitOrProfileBound => true,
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

    /// Dual-clock variant of [`Self::restore_snapshot_at`] that skips restoring an overwritten
    /// lease whose `Awake` or `Boot` deadline already elapsed (`W3-09`).
    pub fn restore_snapshot_at_dual(
        &self,
        snapshot: LeaseSnapshot,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) {
        self.restore_snapshot_impl(snapshot, Some(now_awake_ns), Some(now_boot));
    }

    pub(super) fn restore_snapshot_impl(
        &self,
        snapshot: LeaseSnapshot,
        now_awake_ns: Option<u64>,
        now_boot: Option<BootTimestamp>,
    ) {
        let SnapshotKind::Overwritten { replaced_by_seq } = snapshot.kind else {
            return;
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let lease_id = snapshot.handle.lease_id;
        if !st
            .leases
            .get(&lease_id)
            .is_some_and(|cur| cur.acquired_seq == replaced_by_seq)
        {
            Self::prune_expired_opt_locked_dual(&mut st, now_awake_ns, now_boot);
            return;
        }
        let session_revoked = snapshot.handle.scope == ucc_contracts::LeaseScope::SessionBound
            && snapshot.handle.priority != LeasePriority::Safety
            && snapshot.handle.session.as_ref().is_some_and(|sess| {
                st.revoked_sessions
                    .get(sess.connection_id.as_str())
                    .is_some_and(|&(revoked_gen, _)| sess.generation <= revoked_gen)
            });
        let power_revoked = snapshot.handle.revoke_on_power_state_change
            && snapshot.handle.priority <= LeasePriority::HardwareKey
            && snapshot.captured_power_epoch < st.power_state_revocation_epoch;
        if Self::is_snapshot_expired(&snapshot, now_awake_ns, now_boot)
            || power_revoked
            || session_revoked
        {
            st.leases.remove(&lease_id);
            st.core_lease_ids.remove(&lease_id);
            st.lease_deadlines.remove(&lease_id);
            Self::finish_removal(&mut st, true);
            Self::prune_expired_opt_locked_dual(&mut st, now_awake_ns, now_boot);
            return;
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
        Self::prune_expired_opt_locked_dual(&mut st, now_awake_ns, now_boot);
    }

    fn is_snapshot_expired(
        snap: &LeaseSnapshot,
        now_awake_ns: Option<u64>,
        now_boot: Option<BootTimestamp>,
    ) -> bool {
        let now_boot = now_boot.filter(|b| b.boot_id != [0u8; 16]);
        if let Some(now) = now_awake_ns {
            Self::is_lease_expired(&snap.handle, snap.deadline.as_ref(), now, now_boot)
        } else if let (Some(boot), Some(OpDeadline::Boot(bt))) = (now_boot, snap.deadline) {
            bt.is_expired_relative_to(boot)
        } else {
            false
        }
    }

    fn prune_expired_opt_locked_dual(
        st: &mut LeaseState,
        now_awake_ns: Option<u64>,
        now_boot: Option<BootTimestamp>,
    ) {
        let now_boot = now_boot.filter(|b| b.boot_id != [0u8; 16]);
        if let Some(now) = now_awake_ns {
            Self::prune_expired_locked_dual(st, now, now_boot);
        } else if let Some(boot) = now_boot {
            if !st.has_boot_deadlines {
                return;
            }
            let mut removed_any = false;
            let mut next_min = u64::MAX;
            let mut any_boot = false;
            let core_ids = &mut st.core_lease_ids;
            let deadlines = &mut st.lease_deadlines;
            st.leases.retain(|&id, h| {
                let dl = deadlines.get(&id);
                if matches!(dl, Some(OpDeadline::Boot(bt)) if bt.is_expired_relative_to(boot)) {
                    core_ids.remove(&id);
                    deadlines.remove(&id);
                    removed_any = true;
                    return false;
                }
                if let Some(exp) = h.expires_at_awake_ns {
                    next_min = next_min.min(exp);
                }
                if matches!(dl, Some(OpDeadline::Boot(_))) {
                    any_boot = true;
                }
                true
            });
            st.min_expiry_awake_ns = next_min;
            st.has_boot_deadlines = any_boot;
            if removed_any {
                st.generation = st.generation.saturating_add(1);
            }
        }
    }

    /// Revokes all non-`Safety` leases marked `revoke_on_power_state_change == true` (`M16 §4.4`).
    /// Prefer [`Self::revoke_power_state_bound_at`] or [`Self::revoke_power_state_bound_dual`] so
    /// expired leases are pruned before returning revoked handles.
    pub fn revoke_power_state_bound(&self) -> Vec<LeaseHandle> {
        self.revoke_power_state_bound_impl(None)
    }

    /// Time-aware variant of [`Self::revoke_power_state_bound`] that prunes expired leases at
    /// `now_awake_ns` first.
    pub fn revoke_power_state_bound_at(&self, now_awake_ns: u64) -> Vec<LeaseHandle> {
        self.revoke_power_state_bound_impl(Some(now_awake_ns))
    }

    fn revoke_power_state_bound_impl(&self, now_awake_ns: Option<u64>) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.power_state_revocation_epoch = st.power_state_revocation_epoch.saturating_add(1);
        if let Some(now) = now_awake_ns {
            Self::prune_expired_locked(&mut st, now);
        }
        let removed = Self::extract_matching(&mut st, |h| {
            h.revoke_on_power_state_change && h.priority <= LeasePriority::HardwareKey
        });
        Self::finish_removal(&mut st, !removed.is_empty());
        removed
    }

    /// Dual-clock power-state-bound revocation (`F-05`).
    pub fn revoke_power_state_bound_dual(
        &self,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> Vec<LeaseHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.power_state_revocation_epoch = st.power_state_revocation_epoch.saturating_add(1);
        Self::prune_expired_locked_dual(&mut st, now_awake_ns, Some(now_boot));
        let removed = Self::extract_matching(&mut st, |h| {
            h.revoke_on_power_state_change && h.priority <= LeasePriority::HardwareKey
        });
        Self::finish_removal(&mut st, !removed.is_empty());
        removed
    }

    /// Returns the number of currently stored leases (unpruned; use [`Self::active_count`] for TTL-filtered queries).
    #[must_use]
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leases
            .len()
    }

    /// Returns `true` if no stored leases are present (unpruned; use `active_count(now)` for TTL-filtered queries).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn is_lease_expired(
        handle: &LeaseHandle,
        deadline: Option<&OpDeadline>,
        now_awake_ns: u64,
        now_boot: Option<BootTimestamp>,
    ) -> bool {
        let now_boot = now_boot.filter(|b| b.boot_id != [0u8; 16]);
        match deadline {
            Some(OpDeadline::Boot(bt)) => {
                let boot_expired = now_boot.is_some_and(|bn| bt.is_expired_relative_to(bn));
                let awake_expired = handle
                    .expires_at_awake_ns
                    .is_some_and(|exp| now_awake_ns >= exp);
                boot_expired || awake_expired
            }
            Some(OpDeadline::Awake(d)) => d.is_expired(AwakeInstant::from_nanos(now_awake_ns)),
            Some(OpDeadline::Calendar(_)) | None => handle
                .expires_at_awake_ns
                .is_some_and(|exp| now_awake_ns >= exp),
        }
    }

    pub(super) fn prune_expired_locked(st: &mut LeaseState, now_awake_ns: u64) {
        Self::prune_expired_locked_dual(st, now_awake_ns, None);
    }

    pub(super) fn prune_expired_locked_dual(
        st: &mut LeaseState,
        now_awake_ns: u64,
        now_boot: Option<BootTimestamp>,
    ) {
        let now_boot = now_boot.filter(|b| b.boot_id != [0u8; 16]);
        if now_awake_ns < st.min_expiry_awake_ns && !(now_boot.is_some() && st.has_boot_deadlines) {
            return;
        }
        let mut removed_any = false;
        let mut next_min = u64::MAX;
        let mut any_boot = false;
        let core_ids = &mut st.core_lease_ids;
        let deadlines = &mut st.lease_deadlines;
        st.leases.retain(|&id, h| {
            let dl = deadlines.get(&id);
            if Self::is_lease_expired(h, dl, now_awake_ns, now_boot) {
                core_ids.remove(&id);
                deadlines.remove(&id);
                removed_any = true;
                return false;
            }
            if let Some(exp) = h.expires_at_awake_ns {
                next_min = next_min.min(exp);
            }
            if matches!(dl, Some(OpDeadline::Boot(_))) {
                any_boot = true;
            }
            true
        });
        st.min_expiry_awake_ns = next_min;
        st.has_boot_deadlines = any_boot;
        if removed_any {
            st.generation = st.generation.saturating_add(1);
        }
    }

    pub(super) fn extract_matching(
        st: &mut LeaseState,
        mut pred: impl FnMut(&LeaseHandle) -> bool,
    ) -> Vec<LeaseHandle> {
        let mut to_remove: Vec<u64> = Vec::new();
        for (&id, h) in &st.leases {
            if pred(h) {
                to_remove.push(id);
            }
        }
        if to_remove.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::with_capacity(to_remove.len());
        for id in to_remove {
            if let Some(h) = st.leases.remove(&id) {
                if !st.core_lease_ids.is_empty() {
                    st.core_lease_ids.remove(&id);
                }
                st.lease_deadlines.remove(&id);
                removed.push(h);
            }
        }
        removed
    }

    pub(super) fn expire_due_locked(st: &mut LeaseState, now_awake_ns: u64) -> Vec<LeaseHandle> {
        Self::expire_due_locked_dual(st, now_awake_ns, None)
    }

    pub(super) fn expire_due_locked_dual(
        st: &mut LeaseState,
        now_awake_ns: u64,
        now_boot: Option<BootTimestamp>,
    ) -> Vec<LeaseHandle> {
        let now_boot = now_boot.filter(|b| b.boot_id != [0u8; 16]);
        if now_awake_ns < st.min_expiry_awake_ns && !(now_boot.is_some() && st.has_boot_deadlines) {
            return Vec::new();
        }
        let mut next_min = u64::MAX;
        let mut any_boot = false;
        let mut to_remove = Vec::new();
        for (&id, h) in &st.leases {
            let dl = st.lease_deadlines.get(&id);
            if Self::is_lease_expired(h, dl, now_awake_ns, now_boot) {
                to_remove.push(id);
            } else {
                if let Some(exp) = h.expires_at_awake_ns {
                    next_min = next_min.min(exp);
                }
                if matches!(dl, Some(OpDeadline::Boot(_))) {
                    any_boot = true;
                }
            }
        }
        let mut removed = Vec::with_capacity(to_remove.len());
        for id in to_remove {
            if let Some(h) = st.leases.remove(&id) {
                st.core_lease_ids.remove(&id);
                st.lease_deadlines.remove(&id);
                removed.push(h);
            }
        }
        st.min_expiry_awake_ns = next_min;
        st.has_boot_deadlines = any_boot;
        if !removed.is_empty() {
            st.generation = st.generation.saturating_add(1);
        }
        removed
    }

    /// Server-side priority assignment (`M16 §4.4`: `Safety=255 > HardwareKey=80 > User=60 > Auto=40 > Plugin=20`).
    #[must_use]
    pub const fn resolve_server_priority(
        trust_zone: TrustZone,
        is_hardware_key: bool,
    ) -> LeasePriority {
        match (trust_zone, is_hardware_key) {
            (TrustZone::Zone1Core, true) => LeasePriority::HardwareKey,
            (TrustZone::Zone1Core, false) => LeasePriority::Safety,
            (TrustZone::Zone2Extension, _) => LeasePriority::Auto,
            (TrustZone::Zone3UserSession, _) => LeasePriority::User,
        }
    }
}
