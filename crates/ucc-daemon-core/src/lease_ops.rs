// SPDX-License-Identifier: GPL-3.0-or-later
//! Helper and query operations for [`super::LeaseManager`].

use ucc_contracts::{LeaseHandle, LeasePriority, LeaseResource, TrustZone};

use super::LeaseManager;
use crate::lease_types::LeaseState;

impl LeaseManager {
    /// Returns the maximum numeric `"rank"` across all active `PowerInhibit` leases (`M16 §4.4`).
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

    pub(super) fn prune_expired_locked(st: &mut LeaseState, now_awake_ns: u64) {
        if now_awake_ns < st.min_expiry_awake_ns {
            return;
        }
        let mut removed_any = false;
        let mut next_min = u64::MAX;
        let core_ids = &mut st.core_lease_ids;
        st.leases.retain(|&id, h| {
            if let Some(exp) = h.expires_at_awake_ns {
                if now_awake_ns >= exp {
                    core_ids.remove(&id);
                    removed_any = true;
                    return false;
                }
                next_min = next_min.min(exp);
            }
            true
        });
        st.min_expiry_awake_ns = next_min;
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
                removed.push(h);
            }
        }
        removed
    }

    pub(super) fn expire_due_locked(st: &mut LeaseState, now_awake_ns: u64) -> Vec<LeaseHandle> {
        if now_awake_ns < st.min_expiry_awake_ns {
            return Vec::new();
        }
        let mut next_min = u64::MAX;
        let removed = Self::extract_matching(st, |h| {
            if let Some(exp) = h.expires_at_awake_ns {
                if now_awake_ns >= exp {
                    return true;
                }
                next_min = next_min.min(exp);
            }
            false
        });
        st.min_expiry_awake_ns = next_min;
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
