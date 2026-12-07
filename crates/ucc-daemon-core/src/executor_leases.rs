// SPDX-License-Identifier: GPL-3.0-or-later
//! Lease and `SetActiveProfile` command handlers extracted from `executor_dispatch.rs`
//! (`F-11`, `F-12`, `F-05`).
//!
//! Guarantees:
//! 1. `dispatch_lock` is released BEFORE any blocking `ActionHardwarePort` I/O (`F-11`).
//! 2. ALL `LeaseResource` mutations (`TempProfile`, `TempFanCurves`, `PowerInhibit`, `Custom`)
//!    commit a `StateStore` revision so `published_revision` strictly advances (`F-12`, `C05`).
//! 3. `TempFanCurves` leases apply/revert fan profiles on `ActionHardwarePort` (`F-12`).
//! 4. `SetActiveProfile` resolves overriding `SessionBound`/`Safety` `TempProfile` leases
//!    BEFORE touching hardware, eliminating double-writes (`F-12`).

use serde_json::{json, Value};
use ucc_contracts::{
    ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, AuthContext, CoreCommand,
    LeaseHandle, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, LeaseSpec,
    SessionIdentity, TrustZone,
};
use ucc_core::clock::BootTimestamp;

use crate::executor::ActionExecutor;
use crate::executor_helpers::{
    effective_temp_or_base, journal_recovery_blocked_error, lease_temp_profile_id, map_lease_error,
    unbound_hw_error,
};
use crate::lease::{LeaseError, LeaseManager};
use crate::state::TransitionStatus;

pub(super) struct DispatchContext {
    pub(super) correlation_id: u64,
    pub(super) action_id: String,
    pub(super) origin: ActionOrigin,
    pub(super) auth: AuthContext,
    pub(super) session: Option<SessionIdentity>,
    pub(super) lease: Option<LeaseSpec>,
    pub(super) now_ns: u64,
    pub(super) now_boot: BootTimestamp,
    pub(super) prev_unknown_epoch: u64,
}

fn fan_profiles_json_from_lease(lease: &LeaseHandle) -> String {
    if let Some(raw) = lease
        .payload
        .get("fan_profiles_json")
        .and_then(Value::as_str)
    {
        return raw.to_owned();
    }
    serde_json::to_string(&lease.payload).unwrap_or_else(|_| "{}".to_owned())
}

impl ActionExecutor {
    pub(super) fn dispatch_set_temp_profile(
        &self,
        ctx: DispatchContext,
        profile_id: String,
        cur_active_profile: String,
        cur_base_profile: String,
    ) -> ActionOutcome {
        let became_unknown =
            || self.state_store.load().unknown_outcome_epoch > ctx.prev_unknown_epoch;
        let (handle, prev_snapshot, base_to_preserve, effective, effective_id, profile_changed) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let scope = ctx
                .lease
                .as_ref()
                .map_or(LeaseScope::ExplicitOrProfileBound, |l| l.scope);
            let ttl_ms = ctx.lease.as_ref().and_then(|l| l.ttl_ms);
            let is_hw_key = matches!(ctx.origin, ActionOrigin::HardwareKey { .. });
            let priority = LeaseManager::resolve_server_priority(ctx.auth.trust_zone, is_hw_key);
            let had_temp_lease = self
                .lease_manager
                .effective_lease_dual(&LeaseResource::TempProfile, ctx.now_ns, ctx.now_boot)
                .is_some();
            let base_to_preserve =
                if !had_temp_lease && cur_base_profile.is_empty() && !cur_active_profile.is_empty()
                {
                    Some(cur_active_profile.clone())
                } else {
                    None
                };
            let lease_req = LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope,
                priority,
                principal: ctx.auth.principal.clone(),
                session: ctx.session.clone(),
                ttl_ms,
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({ "profile_id": profile_id }),
            };
            let (handle, prev_snapshot) = match self.lease_manager.acquire_with_deadline(
                lease_req,
                ctx.now_ns,
                ctx.now_boot,
                true,
            ) {
                Ok(pair) => pair,
                Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
            };
            let effective = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                ctx.now_ns,
                ctx.now_boot,
            );
            let fallback_base = base_to_preserve.as_deref().unwrap_or(&cur_base_profile);
            let effective_id = effective_temp_or_base(effective.as_ref(), fallback_base).to_owned();
            let profile_changed = effective_id != cur_active_profile;
            (
                handle,
                prev_snapshot,
                base_to_preserve,
                effective,
                effective_id,
                profile_changed,
            )
        };

        // Hardware I/O executes strictly OUTSIDE dispatch_lock (F-11).
        if profile_changed {
            let io_res = if let Some(port) = self.hardware_port.as_ref() {
                if let Some(temp_id) = lease_temp_profile_id(effective.as_ref()) {
                    port.apply_temp_profile(temp_id)
                } else {
                    port.clear_temp_profile()
                }
            } else {
                Err(ActionError::non_retryable(
                    ActionErrorCode::CapabilityUnavailable,
                    "ActionHardwarePort is not bound on ActionExecutor",
                ))
            };
            if let Err(err) = io_res {
                if became_unknown() {
                    let _ = self.state_store.commit_transition(|st| {
                        if let Some(base) = base_to_preserve {
                            if st.desired.base_profile_id.is_empty() {
                                st.desired.base_profile_id = base;
                            }
                        }
                        st.mark_unknown_outcome();
                    });
                    return ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    };
                }
                let post_io_now_ns = self.clock.awake_now().as_nanos();
                if let Some(prev) = prev_snapshot {
                    self.lease_manager.restore_snapshot_at(prev, post_io_now_ns);
                } else {
                    let _ = self.lease_manager.release_authorized(
                        handle.lease_id,
                        &ctx.auth,
                        post_io_now_ns,
                    );
                }
                return ActionOutcome::Rejected(err);
            }
        }

        let post_io_now_ns = self.clock.awake_now().as_nanos();
        let (rev, _) = self.state_store.commit_transition(|st| {
            if let Some(base) = base_to_preserve {
                if st.desired.base_profile_id.is_empty() {
                    st.desired.base_profile_id = base;
                }
            }
            if profile_changed {
                st.desired.active_profile_id = effective_id.clone();
                st.desired.revisions.profile_gen =
                    st.desired.revisions.profile_gen.saturating_add(1);
                if !st.applied.mode_reapply_pending && !st.applied.durability_unknown {
                    *st.transition_status = TransitionStatus::Converged;
                }
            }
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
        });
        if profile_changed {
            self.publish_profile_applied(effective_id.clone(), rev);
        }
        let data = json!({
            "lease_id": handle.lease_id,
            "effective_profile_id": effective_id,
        });
        let post_snap = self.state_store.load();
        if profile_changed && post_snap.applied.mode_reapply_pending {
            ActionOutcome::PartiallyApplied {
                details: json!({
                    "generation": rev,
                    "mode_reapply_pending": true,
                    "transition_status": post_snap.transition_status.as_str(),
                    "data": data,
                }),
            }
        } else {
            ActionOutcome::Applied {
                generation: rev,
                data,
            }
        }
    }

    pub(super) fn dispatch_clear_temp_profile(&self, ctx: DispatchContext) -> ActionOutcome {
        let became_unknown =
            || self.state_store.load().unknown_outcome_epoch > ctx.prev_unknown_epoch;
        let revoked = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.lease_manager
                .revoke_profile_bound_authorized_with_snapshots_at(
                    &LeaseResource::TempProfile,
                    &ctx.auth,
                    Some(ctx.now_ns),
                )
        };
        match self.reconcile_temp_profile_io(ctx.now_ns, ctx.now_boot, false) {
            Ok(changed) => {
                let rev = if changed.is_some() {
                    self.state_store.load().published_revision
                } else {
                    let (r, _) = self.state_store.commit_transition(|st| {
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(ctx.now_ns);
                    });
                    r
                };
                let post_snap = self.state_store.load();
                let effective_id = post_snap.desired.active_profile_id.clone();
                let data = json!({
                    "revoked_count": revoked.len(),
                    "effective_profile_id": effective_id,
                });
                if changed.is_some() && post_snap.applied.mode_reapply_pending {
                    ActionOutcome::PartiallyApplied {
                        details: json!({
                            "generation": rev,
                            "mode_reapply_pending": true,
                            "transition_status": post_snap.transition_status.as_str(),
                            "data": data,
                        }),
                    }
                } else {
                    ActionOutcome::Applied {
                        generation: rev,
                        data,
                    }
                }
            }
            Err(err) => {
                if became_unknown() {
                    ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    }
                } else {
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    self.lease_manager
                        .restore_removed_snapshots_at(revoked, Some(post_io_now_ns));
                    ActionOutcome::Rejected(err)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_acquire_lease(
        &self,
        ctx: DispatchContext,
        resource: LeaseResource,
        scope: LeaseScope,
        ttl_ms: Option<u64>,
        payload: Value,
        cur_active_profile: String,
        cur_base_profile: String,
    ) -> ActionOutcome {
        let became_unknown =
            || self.state_store.load().unknown_outcome_epoch > ctx.prev_unknown_epoch;
        let is_temp_profile = resource == LeaseResource::TempProfile;
        let is_temp_fan = resource == LeaseResource::TempFanCurves;
        if is_temp_profile
            && payload
                .get("profile_id")
                .and_then(|v| v.as_str())
                .is_none_or(str::is_empty)
        {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "TempProfile lease requires non-empty string payload.profile_id",
            ));
        }

        let (handle, prev_snapshot, base_to_preserve, effective) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let had_temp_lease = is_temp_profile
                && self
                    .lease_manager
                    .effective_lease_dual(&LeaseResource::TempProfile, ctx.now_ns, ctx.now_boot)
                    .is_some();
            let base_to_preserve = if is_temp_profile
                && !had_temp_lease
                && cur_base_profile.is_empty()
                && !cur_active_profile.is_empty()
            {
                Some(cur_active_profile.clone())
            } else {
                None
            };
            let is_hw_key = matches!(ctx.origin, ActionOrigin::HardwareKey { .. });
            let priority = LeaseManager::resolve_server_priority(ctx.auth.trust_zone, is_hw_key);
            let lease_req = LeaseRequest {
                resource: resource.clone(),
                scope,
                priority,
                principal: ctx.auth.principal.clone(),
                session: ctx.session.clone(),
                ttl_ms,
                revoke_on_power_state_change: is_temp_profile,
                is_active_console: false,
                payload,
            };
            let (handle, prev_snapshot) = match self.lease_manager.acquire_with_deadline(
                lease_req,
                ctx.now_ns,
                ctx.now_boot,
                true,
            ) {
                Ok(pair) => pair,
                Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
            };
            let effective = if is_temp_profile || is_temp_fan {
                self.lease_manager
                    .effective_lease_dual(&resource, ctx.now_ns, ctx.now_boot)
            } else {
                None
            };
            (handle, prev_snapshot, base_to_preserve, effective)
        };

        // Hardware I/O executes strictly OUTSIDE dispatch_lock (F-11).
        if is_temp_profile {
            let fallback_base = base_to_preserve.as_deref().unwrap_or(&cur_base_profile);
            let effective_id_str = effective_temp_or_base(effective.as_ref(), fallback_base);
            let profile_changed = effective_id_str != cur_active_profile;
            let effective_id = if profile_changed {
                effective_id_str.to_owned()
            } else {
                String::new()
            };
            if profile_changed {
                let io_res = if let Some(port) = self.hardware_port.as_ref() {
                    if let Some(temp_id) = lease_temp_profile_id(effective.as_ref()) {
                        port.apply_temp_profile(temp_id)
                    } else {
                        port.clear_temp_profile()
                    }
                } else {
                    Err(ActionError::non_retryable(
                        ActionErrorCode::CapabilityUnavailable,
                        "ActionHardwarePort is not bound on ActionExecutor",
                    ))
                };
                if let Err(err) = io_res {
                    if became_unknown() {
                        let _ = self.state_store.commit_transition(|st| {
                            if let Some(base) = base_to_preserve {
                                if st.desired.base_profile_id.is_empty() {
                                    st.desired.base_profile_id = base;
                                }
                            }
                            st.mark_unknown_outcome();
                        });
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    if let Some(prev) = prev_snapshot {
                        self.lease_manager.restore_snapshot_at(prev, post_io_now_ns);
                    } else {
                        let _ = self.lease_manager.release_authorized(
                            handle.lease_id,
                            &ctx.auth,
                            post_io_now_ns,
                        );
                    }
                    return ActionOutcome::Rejected(err);
                }
            }
            let (rev, _) = self.state_store.commit_transition(|st| {
                if let Some(base) = base_to_preserve {
                    if st.desired.base_profile_id.is_empty() {
                        st.desired.base_profile_id = base;
                    }
                }
                if profile_changed {
                    st.desired.active_profile_id = effective_id.clone();
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.saturating_add(1);
                    if !st.applied.mode_reapply_pending && !st.applied.durability_unknown {
                        *st.transition_status = TransitionStatus::Converged;
                    }
                }
                let commit_ns = self.clock.awake_now().as_nanos();
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
            });
            if profile_changed {
                self.publish_profile_applied(effective_id, rev);
            }
            let data = json!({ "lease_id": handle.lease_id });
            let post_snap = self.state_store.load();
            if profile_changed && post_snap.applied.mode_reapply_pending {
                return ActionOutcome::PartiallyApplied {
                    details: json!({
                        "generation": rev,
                        "mode_reapply_pending": true,
                        "transition_status": post_snap.transition_status.as_str(),
                        "data": data,
                    }),
                };
            }
            return ActionOutcome::Applied {
                generation: rev,
                data,
            };
        }

        // F-12: Connect TempFanCurves lease to hardware port (ApplyFanProfiles).
        if is_temp_fan {
            if let Some(eff_fan) = effective.as_ref() {
                let cmd = CoreCommand::ApplyFanProfiles {
                    fan_profiles_json: fan_profiles_json_from_lease(eff_fan),
                };
                let io_res = if let Some(port) = self.hardware_port.as_ref() {
                    port.execute_domain_command(
                        &cmd,
                        &ctx.auth,
                        ctx.session.as_ref(),
                        ctx.lease.as_ref(),
                        ctx.now_ns,
                    )
                } else {
                    Err(unbound_hw_error(&ctx.action_id))
                };
                if let Err(err) = io_res {
                    if became_unknown() {
                        let _ = self.state_store.commit_transition(|st| {
                            st.mark_unknown_outcome();
                        });
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    if let Some(prev) = prev_snapshot {
                        self.lease_manager.restore_snapshot_at(prev, post_io_now_ns);
                    } else {
                        let _ = self.lease_manager.release_authorized(
                            handle.lease_id,
                            &ctx.auth,
                            post_io_now_ns,
                        );
                    }
                    return ActionOutcome::Rejected(err);
                }
            }
        }

        // F-12: Commit StateStore revision for ALL LeaseResource mutations (TempFanCurves,
        // PowerInhibit, Custom).
        let (rev, _) = self.state_store.commit_transition(|st| {
            match resource {
                LeaseResource::TempFanCurves => {
                    st.desired.revisions.cooling_gen =
                        st.desired.revisions.cooling_gen.saturating_add(1);
                }
                LeaseResource::PowerInhibit => {
                    st.desired.revisions.power_devices_gen =
                        st.desired.revisions.power_devices_gen.saturating_add(1);
                }
                LeaseResource::TempProfile | LeaseResource::Custom(_) => {}
            }
            let commit_ns = self.clock.awake_now().as_nanos();
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
        });
        ActionOutcome::Applied {
            generation: rev,
            data: json!({ "lease_id": handle.lease_id }),
        }
    }

    pub(super) fn dispatch_release_lease(
        &self,
        ctx: DispatchContext,
        lease_id: u64,
        durability_unknown: bool,
    ) -> ActionOutcome {
        let became_unknown =
            || self.state_store.load().unknown_outcome_epoch > ctx.prev_unknown_epoch;
        let lease_snap = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            if durability_unknown {
                let (_, active) = self
                    .lease_manager
                    .active_leases_dual(ctx.now_ns, ctx.now_boot);
                if let Some(h) = active
                    .iter()
                    .find(|h| h.lease_id == lease_id && h.resource == LeaseResource::TempProfile)
                {
                    let safety_denied = h.priority == LeasePriority::Safety
                        && ctx.auth.trust_zone != TrustZone::Zone1Core;
                    let is_owner = h.principal == ctx.auth.principal.quota_key;
                    let is_admin = ctx.auth.trust_zone == TrustZone::Zone1Core
                        || ctx.auth.principal.is_privileged_admin();
                    if safety_denied || (!is_owner && !is_admin) {
                        return ActionOutcome::Rejected(map_lease_error(LeaseError::NotOwner {
                            caller: ctx.auth.principal.quota_key.clone(),
                            lease_id,
                        }));
                    }
                    return ActionOutcome::Rejected(journal_recovery_blocked_error());
                }
            }
            match self.lease_manager.release_authorized_with_snapshot_dual(
                lease_id,
                &ctx.auth,
                ctx.now_ns,
                ctx.now_boot,
            ) {
                Ok(snap) => snap,
                Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
            }
        };

        let handle_id = lease_snap.handle().lease_id;
        let resource = lease_snap.handle().resource.clone();

        if resource == LeaseResource::TempProfile {
            return match self.reconcile_temp_profile_io(ctx.now_ns, ctx.now_boot, false) {
                Ok(changed) => {
                    let rev = if changed.is_some() {
                        self.state_store.load().published_revision
                    } else {
                        let (r, _) = self.state_store.commit_transition(|st| {
                            let commit_ns = self.clock.awake_now().as_nanos();
                            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                            st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
                        });
                        r
                    };
                    let snap = self.state_store.load();
                    let data = json!({
                        "released_lease_id": handle_id,
                        "effective_profile_id": snap.desired.active_profile_id,
                    });
                    if changed.is_some() && snap.applied.mode_reapply_pending {
                        ActionOutcome::PartiallyApplied {
                            details: json!({
                                "generation": rev,
                                "mode_reapply_pending": true,
                                "transition_status": snap.transition_status.as_str(),
                                "data": data,
                            }),
                        }
                    } else {
                        ActionOutcome::Applied {
                            generation: rev,
                            data,
                        }
                    }
                }
                Err(err) => {
                    if became_unknown() {
                        ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        }
                    } else {
                        let post_io_now_ns = self.clock.awake_now().as_nanos();
                        self.lease_manager
                            .restore_removed_snapshots_at(vec![lease_snap], Some(post_io_now_ns));
                        ActionOutcome::Rejected(err)
                    }
                }
            };
        }

        // F-12: Reconcile TempFanCurves release against hardware port (next lease or RevertFanProfiles).
        if resource == LeaseResource::TempFanCurves {
            let next_fan = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                ctx.now_ns,
                ctx.now_boot,
            );
            let cmd = if let Some(eff) = next_fan.as_ref() {
                CoreCommand::ApplyFanProfiles {
                    fan_profiles_json: fan_profiles_json_from_lease(eff),
                }
            } else {
                CoreCommand::RevertFanProfiles
            };
            let io_res = if let Some(port) = self.hardware_port.as_ref() {
                port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    ctx.now_ns,
                )
            } else {
                Err(unbound_hw_error(&ctx.action_id))
            };
            if let Err(err) = io_res {
                if became_unknown() {
                    let _ = self.state_store.commit_transition(|st| {
                        st.mark_unknown_outcome();
                    });
                    return ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    };
                }
                let post_io_now_ns = self.clock.awake_now().as_nanos();
                self.lease_manager
                    .restore_removed_snapshots_at(vec![lease_snap], Some(post_io_now_ns));
                return ActionOutcome::Rejected(err);
            }
        }

        // F-12: Commit StateStore revision for ALL released LeaseResource mutations.
        let (rev, _) = self.state_store.commit_transition(|st| {
            match resource {
                LeaseResource::TempFanCurves => {
                    st.desired.revisions.cooling_gen =
                        st.desired.revisions.cooling_gen.saturating_add(1);
                }
                LeaseResource::PowerInhibit => {
                    st.desired.revisions.power_devices_gen =
                        st.desired.revisions.power_devices_gen.saturating_add(1);
                }
                LeaseResource::TempProfile | LeaseResource::Custom(_) => {}
            }
            let commit_ns = self.clock.awake_now().as_nanos();
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
        });
        ActionOutcome::Applied {
            generation: rev,
            data: json!({ "released_lease_id": handle_id }),
        }
    }

    /// F-12 + F-11: Resolves effective overriding `SessionBound`/`Safety` `TempProfile` lease
    /// BEFORE writing to hardware, eliminating double-writes (`0` hardware writes when overridden).
    pub(super) fn dispatch_set_active_profile(
        &self,
        ctx: DispatchContext,
        profile_id: String,
    ) -> ActionOutcome {
        let became_unknown =
            || self.state_store.load().unknown_outcome_epoch > ctx.prev_unknown_epoch;
        let Some(port) = self.hardware_port.as_ref() else {
            return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
        };

        let (revoked_profile_bound, overriding_temp_id) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let revoked = self.lease_manager.revoke_profile_bound_with_snapshots_dual(
                &LeaseResource::TempProfile,
                ctx.now_ns,
                ctx.now_boot,
            );
            let remaining = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                ctx.now_ns,
                ctx.now_boot,
            );
            let overriding = lease_temp_profile_id(remaining.as_ref()).map(ToOwned::to_owned);
            (revoked, overriding)
        };

        // If a SessionBound or Safety TempProfile lease is active, update base_profile_id ONLY
        // without issuing a redundant hardware write (0 double-writes, F-12).
        if let Some(temp_id) = overriding_temp_id {
            let (rev, _) = self.state_store.commit_transition(|st| {
                st.desired.base_profile_id = profile_id.clone();
                if st.desired.active_profile_id.is_empty() {
                    st.desired.active_profile_id = temp_id.clone();
                }
                let commit_ns = self.clock.awake_now().as_nanos();
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
            });
            return ActionOutcome::Applied {
                generation: rev,
                data: json!({
                    "profile_id": profile_id,
                    "effective_profile_id": temp_id,
                    "deferred_by_temp_lease": true,
                }),
            };
        }

        // No overriding lease: execute single hardware write OUTSIDE dispatch_lock (F-11).
        let cmd = CoreCommand::SetActiveProfile {
            profile_id: profile_id.clone(),
        };
        match port.execute_domain_command(
            &cmd,
            &ctx.auth,
            ctx.session.as_ref(),
            ctx.lease.as_ref(),
            ctx.now_ns,
        ) {
            Ok(data) => {
                self.set_base_profile_id(profile_id);
                let post_snap = self.state_store.load();
                if post_snap.applied.mode_reapply_pending {
                    ActionOutcome::PartiallyApplied {
                        details: json!({
                            "generation": post_snap.published_revision,
                            "mode_reapply_pending": true,
                            "transition_status": post_snap.transition_status.as_str(),
                            "data": data,
                        }),
                    }
                } else {
                    ActionOutcome::Applied {
                        generation: post_snap.published_revision,
                        data,
                    }
                }
            }
            Err(err) => {
                if became_unknown() {
                    ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    }
                } else {
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    self.lease_manager
                        .restore_removed_snapshots_at(revoked_profile_bound, Some(post_io_now_ns));
                    ActionOutcome::Rejected(err)
                }
            }
        }
    }
}
