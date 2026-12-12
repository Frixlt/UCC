// SPDX-License-Identifier: GPL-3.0-or-later
//! Lease and `SetActiveProfile` command handlers extracted from `executor_dispatch.rs`
//! (`F-11`, `F-12`, `F-05`, `R5-1`, `R5-2`, `R5-3`).
//!
//! Guarantees:
//! 1. `dispatch_lock` is released BEFORE any blocking `ActionHardwarePort` I/O (`F-11`).
//! 2. Per-domain `profile_io_lock` and `fan_curves_io_lock` serialize profile/fan I/O +
//!    post-I/O `StateStore` commit without blocking unrelated hardware domains (`R5-3`).
//! 3. ALL `LeaseResource` mutations (`TempProfile`, `TempFanCurves`, `PowerInhibit`, `Custom`)
//!    commit a `StateStore` revision so `published_revision` strictly advances (`F-12`, `C05`).
//! 4. `SetActiveProfile` resolves overriding `SessionBound`/`Safety` `TempProfile` leases
//!    BEFORE touching hardware, skipping I/O when `cur_active == temp_id` and performing
//!    exactly 1 `apply_temp_profile` write when `cur_active != temp_id` (`F-12`, `R5-2`).

use std::sync::atomic::Ordering;

use serde_json::{json, Value};
use ucc_contracts::{
    ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, AuthContext, CallerPrincipal,
    CoreCommand, LeaseHandle, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, LeaseSpec,
    PrivilegeLevel, SessionIdentity, TrustZone,
};

use crate::executor::ActionExecutor;
use crate::executor_helpers::{
    effective_temp_or_base, fan_profiles_json_from_lease, journal_recovery_blocked_error,
    lease_temp_profile_id, map_lease_error, temp_fan_lease_key, unbound_hw_error,
    DEGRADED_TEMP_PROFILE,
};
use crate::lease::{LeaseError, LeaseManager, LeaseSnapshot};

pub(crate) struct DispatchContext {
    pub(crate) correlation_id: u64,
    pub(crate) action_id: String,
    pub(super) origin: ActionOrigin,
    pub(crate) auth: AuthContext,
    pub(crate) session: Option<SessionIdentity>,
    pub(crate) lease: Option<LeaseSpec>,
}

impl ActionExecutor {
    fn rollback_acquired_lease(
        &self,
        prev_snapshot: Option<LeaseSnapshot>,
        lease_id: u64,
        auth: &AuthContext,
    ) {
        let post_io_now_ns = self.clock.awake_now().as_nanos();
        let post_io_now_boot = self.clock.boot_now();
        if let Some(prev) = prev_snapshot {
            self.lease_manager
                .restore_snapshot_at_dual(prev, post_io_now_ns, post_io_now_boot);
        } else {
            let _ = self.lease_manager.release_authorized_with_snapshot_dual(
                lease_id,
                auth,
                post_io_now_ns,
                post_io_now_boot,
            );
        }
    }

    /// Executes `TempProfile` hardware I/O and post-I/O `StateStore` commit while holding
    /// `profile_io_lock` (and strictly OUTSIDE `dispatch_lock`).
    #[allow(clippy::too_many_arguments)]
    fn finish_temp_profile_acquire(
        &self,
        profile_io: Option<std::sync::MutexGuard<'_, ()>>,
        ctx: &DispatchContext,
        handle: &LeaseHandle,
        prev_snapshot: Option<LeaseSnapshot>,
        base_to_preserve: Option<String>,
        effective: Option<&LeaseHandle>,
        effective_id: String,
        profile_changed: bool,
        include_effective_in_data: bool,
    ) -> ActionOutcome {
        let (pre_switch_applied_fan_key, pre_switch_clear_epoch) = if profile_changed {
            self.applied_temp_fan_snapshot()
        } else {
            (None, 0)
        };
        if profile_changed {
            let prev_unknown = self.snapshot_unknown_cursor();
            let io_res = if let Some(port) = self.hardware_port.as_ref() {
                if let Some(temp_id) = lease_temp_profile_id(effective) {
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
                if self.is_outcome_unknown(&err, prev_unknown) {
                    if let Some(base) = base_to_preserve {
                        let (rev, _) = self.state_store.commit_transition(|st| {
                            if st.desired.base_profile_id.is_empty() {
                                st.desired.base_profile_id = base;
                            }
                        });
                        self.event_bus.notify_stream(rev);
                    }
                    return ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    };
                }
                self.rollback_acquired_lease(prev_snapshot, handle.lease_id, &ctx.auth);
                return ActionOutcome::Rejected(err);
            }
        }

        let post_io_now_ns = self.clock.awake_now().as_nanos();
        let post_io_now_boot = self.clock.boot_now();
        let mut committed_profile = false;
        let (rev, _) = self.state_store.commit_transition(|st| {
            if let Some(base) = base_to_preserve {
                if st.desired.base_profile_id.is_empty() {
                    st.desired.base_profile_id = base;
                }
            }
            if profile_changed {
                let post_eff = self.lease_manager.effective_lease_dual(
                    &LeaseResource::TempProfile,
                    post_io_now_ns,
                    post_io_now_boot,
                );
                let matches_target =
                    effective_temp_or_base(post_eff.as_ref(), &st.desired.base_profile_id)
                        == effective_id;

                st.desired.active_profile_id = effective_id.clone();

                if matches_target {
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.saturating_add(1);
                    self.degraded_resources
                        .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
                    self.maybe_mark_converged(st, false);
                    committed_profile = true;
                }
            }
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
        });
        let mut reconcile_failed = false;
        if committed_profile {
            self.publish_profile_applied(effective_id.clone(), rev);
        } else if profile_changed {
            match self.reconcile_temp_profile_io_locked(
                post_io_now_ns,
                post_io_now_boot,
                true,
                Some(false),
                Some(effective_id.clone()),
                None,
            ) {
                Err(_) => {
                    reconcile_failed = true;
                }
                Ok(rec_out) if rec_out.degraded => reconcile_failed = true,
                Ok(_) => {}
            }
        }
        drop(profile_io);
        let fan_reconcile_degraded = if profile_changed {
            self.reconcile_temp_fan_after_profile_switch(
                pre_switch_applied_fan_key,
                pre_switch_clear_epoch,
                (!reconcile_failed).then_some(false),
            )
            .degraded
        } else {
            false
        };
        let post_snap = self.state_store.load();
        let (final_rev, final_effective_id) = if !committed_profile && profile_changed {
            (
                post_snap.published_revision,
                post_snap.desired.active_profile_id.clone(),
            )
        } else if profile_changed {
            (post_snap.published_revision, effective_id)
        } else {
            (rev, effective_id)
        };
        let data = if include_effective_in_data {
            json!({
                "lease_id": handle.lease_id,
                "effective_profile_id": final_effective_id,
            })
        } else {
            json!({ "lease_id": handle.lease_id })
        };
        let partial_degraded =
            (!committed_profile && profile_changed && reconcile_failed) || fan_reconcile_degraded;
        if profile_changed && (post_snap.applied.mode_reapply_pending || partial_degraded) {
            ActionOutcome::PartiallyApplied {
                details: json!({
                    "generation": final_rev,
                    "mode_reapply_pending": post_snap.applied.mode_reapply_pending,
                    "transition_status": post_snap.transition_status.as_str(),
                    "data": data,
                }),
            }
        } else {
            ActionOutcome::Applied {
                generation: final_rev,
                data,
            }
        }
    }

    pub(super) fn dispatch_set_temp_profile(
        &self,
        ctx: DispatchContext,
        profile_id: String,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        let _profile_io = self
            .profile_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (handle, prev_snapshot, base_to_preserve, effective, effective_id, profile_changed) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, true) {
                return rej;
            }
            let snap = self.state_store.load();
            let cur_active_profile = snap.desired.active_profile_id.clone();
            let cur_base_profile = snap.desired.base_profile_id.clone();
            drop(snap);

            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let scope = ctx
                .lease
                .as_ref()
                .map_or(LeaseScope::ExplicitOrProfileBound, |l| l.scope);
            let ttl_ms = ctx.lease.as_ref().and_then(|l| l.ttl_ms);
            let is_hw_key = matches!(ctx.origin, ActionOrigin::HardwareKey { .. });
            let priority = LeaseManager::resolve_server_priority(ctx.auth.trust_zone, is_hw_key);
            let had_temp_lease = self
                .lease_manager
                .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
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
            let (handle, prev_snapshot) = match self
                .lease_manager
                .acquire_with_deadline(lease_req, now_ns, now_boot, true)
            {
                Ok(pair) => pair,
                Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
            };
            let effective = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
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

        self.finish_temp_profile_acquire(
            Some(_profile_io),
            &ctx,
            &handle,
            prev_snapshot,
            base_to_preserve,
            effective.as_ref(),
            effective_id,
            profile_changed,
            true,
        )
    }

    pub(super) fn dispatch_clear_temp_profile(
        &self,
        ctx: DispatchContext,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        let _profile_io = self
            .profile_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (now_ns, now_boot, revoked) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, true) {
                return rej;
            }

            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let revoked = self
                .lease_manager
                .revoke_profile_bound_authorized_with_snapshots_at_dual(
                    &LeaseResource::TempProfile,
                    &ctx.auth,
                    Some(now_ns),
                    Some(now_boot),
                );
            (now_ns, now_boot, revoked)
        };
        let (pre_key, pre_epoch) = self.applied_temp_fan_snapshot();
        let prev_unknown = self.snapshot_unknown_cursor();
        match self.reconcile_temp_profile_io_locked(
            now_ns,
            now_boot,
            false,
            Some(false),
            None,
            None,
        ) {
            Ok(rec_out) => {
                drop(_profile_io);
                let fan_degraded = if rec_out.applied.is_some() {
                    self.reconcile_temp_fan_after_profile_switch(
                        pre_key,
                        pre_epoch,
                        (!rec_out.degraded).then_some(false),
                    )
                    .degraded
                } else {
                    false
                };
                let rev = if rec_out.applied.is_some() {
                    self.state_store.load().published_revision
                } else {
                    let (r, _) = self.state_store.commit_transition(|st| {
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                    });
                    r
                };
                let post_snap = self.state_store.load();
                let data = json!({
                    "revoked_count": revoked.len(),
                    "effective_profile_id": post_snap.desired.active_profile_id,
                });
                if rec_out.applied.is_some() {
                    self.profile_switch_outcome(rev, data, rec_out.degraded || fan_degraded)
                } else {
                    ActionOutcome::Applied {
                        generation: rev,
                        data,
                    }
                }
            }
            Err(err) => {
                if self.is_outcome_unknown(&err, prev_unknown) {
                    ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    }
                } else {
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    let post_io_now_boot = self.clock.boot_now();
                    self.lease_manager.restore_removed_snapshots_at_dual(
                        revoked,
                        Some(post_io_now_ns),
                        Some(post_io_now_boot),
                    );
                    ActionOutcome::Rejected(err)
                }
            }
        }
    }

    pub(super) fn dispatch_acquire_lease(
        &self,
        ctx: DispatchContext,
        resource: LeaseResource,
        scope: LeaseScope,
        ttl_ms: Option<u64>,
        payload: Value,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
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

        let _profile_io = if is_temp_profile {
            Some(
                self.profile_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
        } else {
            None
        };
        let _fan_io = if is_temp_fan {
            Some(
                self.fan_curves_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
        } else {
            None
        };

        let (
            now_ns,
            handle,
            prev_snapshot,
            base_to_preserve,
            effective,
            cur_active_profile,
            cur_base_profile,
        ) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, is_temp_profile) {
                return rej;
            }
            let snap = self.state_store.load();
            let (cur_active_profile, cur_base_profile) = if is_temp_profile {
                (
                    snap.desired.active_profile_id.clone(),
                    snap.desired.base_profile_id.clone(),
                )
            } else {
                (String::new(), String::new())
            };
            drop(snap);

            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let had_temp_lease = is_temp_profile
                && self
                    .lease_manager
                    .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot)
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
                revoke_on_power_state_change: is_temp_profile || is_temp_fan,
                is_active_console: false,
                payload,
            };
            let (handle, prev_snapshot) = match self
                .lease_manager
                .acquire_with_deadline(lease_req, now_ns, now_boot, true)
            {
                Ok(pair) => pair,
                Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
            };
            let effective = if is_temp_profile || is_temp_fan {
                self.lease_manager
                    .effective_lease_dual(&resource, now_ns, now_boot)
            } else {
                None
            };
            (
                now_ns,
                handle,
                prev_snapshot,
                base_to_preserve,
                effective,
                cur_active_profile,
                cur_base_profile,
            )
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
            return self.finish_temp_profile_acquire(
                _profile_io,
                &ctx,
                &handle,
                prev_snapshot,
                base_to_preserve,
                effective.as_ref(),
                effective_id,
                profile_changed,
                false,
            );
        }

        // F-12 / W5-08 / W8-03: Connect TempFanCurves lease to hardware port only when effective lease changed.
        let mut fan_reconcile_degraded = false;
        if is_temp_fan {
            if let Some(eff_fan) = effective.as_ref() {
                let target_key = temp_fan_lease_key(Some(eff_fan));
                if target_key != self.applied_temp_fan_key() {
                    let cmd = CoreCommand::ApplyFanProfiles {
                        fan_profiles_json: fan_profiles_json_from_lease(eff_fan),
                    };
                    let prev_unknown = self.snapshot_unknown_cursor();
                    let clear_epoch = self.applied_temp_fan_clear_epoch();
                    let io_res = if let Some(port) = self.hardware_port.as_ref() {
                        // W22-02: If the effective TempFanCurves lease belongs to another
                        // pre-existing lease rather than the newly acquired handle, dispatch
                        // with lease_reconciler internal_auth so a lower-privilege caller does
                        // not fail or get misattributed for another principal's privileged curve.
                        if eff_fan.lease_id == handle.lease_id {
                            port.execute_domain_command(
                                &cmd,
                                &ctx.auth,
                                ctx.session.as_ref(),
                                ctx.lease.as_ref(),
                                now_ns,
                            )
                        } else {
                            let internal_auth = AuthContext {
                                principal: CallerPrincipal::internal("lease_reconciler"),
                                granted: PrivilegeLevel::ManageHardware,
                                trust_zone: TrustZone::Zone1Core,
                            };
                            port.execute_domain_command(&cmd, &internal_auth, None, None, now_ns)
                        }
                    } else {
                        Err(unbound_hw_error(&ctx.action_id))
                    };
                    if let Err(err) = io_res {
                        if self.is_outcome_unknown(&err, prev_unknown) {
                            return ActionOutcome::OutcomeUnknown {
                                correlation_id: ctx.correlation_id,
                            };
                        }
                        self.rollback_acquired_lease(prev_snapshot, handle.lease_id, &ctx.auth);
                        return ActionOutcome::Rejected(err);
                    }
                    let committed_key =
                        self.set_applied_temp_fan_key_if_epoch(target_key, clear_epoch);
                    fan_reconcile_degraded =
                        self.post_io_reconcile_temp_fan_locked(target_key, committed_key);
                }
            }
        }

        // F-12: Commit StateStore revision for ALL LeaseResource mutations (TempFanCurves,
        // PowerInhibit, Custom).
        self.commit_lease_resource_outcome(
            resource,
            json!({ "lease_id": handle.lease_id }),
            fan_reconcile_degraded,
        )
    }

    pub(super) fn dispatch_release_lease(
        &self,
        ctx: DispatchContext,
        lease_id: u64,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        // Peek target resource under dispatch_lock so we can acquire the matching per-domain
        // I/O lock BEFORE re-entering dispatch_lock (strict lock order: domain_io -> dispatch).
        let target_resource = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let (_, active) = self.lease_manager.active_leases_dual(now_ns, now_boot);
            active
                .into_iter()
                .find(|h| h.lease_id == lease_id)
                .map(|h| h.resource)
        };
        let mut _profile_io = if target_resource == Some(LeaseResource::TempProfile) {
            Some(
                self.profile_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
        } else {
            None
        };
        let mut _fan_io = if target_resource == Some(LeaseResource::TempFanCurves) {
            Some(
                self.fan_curves_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
        } else {
            None
        };

        let (now_ns, now_boot, lease_snap) = loop {
            let missing_lock = {
                let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, false) {
                    return rej;
                }
                let durability_unknown = self.state_store.load().applied.durability_unknown;
                let now_ns = self.clock.awake_now().as_nanos();
                let now_boot = self.clock.boot_now();
                let (_, active) = self.lease_manager.active_leases_dual(now_ns, now_boot);
                if let Some(h) = active.iter().find(|h| h.lease_id == lease_id) {
                    if h.resource == LeaseResource::TempProfile && _profile_io.is_none() {
                        Some(LeaseResource::TempProfile)
                    } else if h.resource == LeaseResource::TempFanCurves && _fan_io.is_none() {
                        Some(LeaseResource::TempFanCurves)
                    } else {
                        if durability_unknown && h.resource == LeaseResource::TempProfile {
                            let safety_denied = h.priority == LeasePriority::Safety
                                && ctx.auth.trust_zone != TrustZone::Zone1Core;
                            let is_owner = h.principal == ctx.auth.principal.quota_key;
                            let is_admin = ctx.auth.trust_zone == TrustZone::Zone1Core
                                || ctx.auth.principal.is_privileged_admin();
                            if safety_denied || (!is_owner && !is_admin) {
                                return ActionOutcome::Rejected(map_lease_error(
                                    LeaseError::NotOwner {
                                        caller: ctx.auth.principal.quota_key.clone(),
                                        lease_id,
                                    },
                                ));
                            }
                            return ActionOutcome::Rejected(journal_recovery_blocked_error());
                        }
                        match self.lease_manager.release_authorized_with_snapshot_dual(
                            lease_id, &ctx.auth, now_ns, now_boot,
                        ) {
                            Ok(snap) => break (now_ns, now_boot, snap),
                            Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
                        }
                    }
                } else {
                    return ActionOutcome::Rejected(map_lease_error(LeaseError::NotFound {
                        lease_id,
                    }));
                }
            };
            match missing_lock {
                Some(LeaseResource::TempProfile) => {
                    _fan_io = None;
                    _profile_io = Some(
                        self.profile_io_lock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
                Some(LeaseResource::TempFanCurves) => {
                    _profile_io = None;
                    _fan_io = Some(
                        self.fan_curves_io_lock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
                _ => unreachable!(),
            }
        };

        let handle_id = lease_snap.handle().lease_id;
        let resource = lease_snap.handle().resource.clone();

        if resource == LeaseResource::TempProfile {
            let (pre_key, pre_epoch) = self.applied_temp_fan_snapshot();
            let prev_unknown = self.snapshot_unknown_cursor();
            let rec = self.reconcile_temp_profile_io_locked(
                now_ns,
                now_boot,
                false,
                Some(false),
                None,
                None,
            );
            return match rec {
                Ok(rec_out) => {
                    drop(_profile_io);
                    drop(_fan_io);
                    let fan_degraded = if rec_out.applied.is_some() {
                        self.reconcile_temp_fan_after_profile_switch(
                            pre_key,
                            pre_epoch,
                            (!rec_out.degraded).then_some(false),
                        )
                        .degraded
                    } else {
                        false
                    };
                    let rev = if rec_out.applied.is_some() {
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
                    if rec_out.applied.is_some() {
                        self.profile_switch_outcome(rev, data, rec_out.degraded || fan_degraded)
                    } else {
                        ActionOutcome::Applied {
                            generation: rev,
                            data,
                        }
                    }
                }
                Err(err) => {
                    if self.is_outcome_unknown(&err, prev_unknown) {
                        ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        }
                    } else {
                        let post_io_now_ns = self.clock.awake_now().as_nanos();
                        let post_io_now_boot = self.clock.boot_now();
                        self.lease_manager.restore_removed_snapshots_at_dual(
                            vec![lease_snap],
                            Some(post_io_now_ns),
                            Some(post_io_now_boot),
                        );
                        ActionOutcome::Rejected(err)
                    }
                }
            };
        }

        // F-12 / W5-08 / W8-03: Reconcile TempFanCurves release against hardware port only when effective lease changed.
        let mut fan_reconcile_degraded = false;
        if resource == LeaseResource::TempFanCurves {
            let (fan_now_ns, fan_now_boot) = (now_ns, now_boot);
            let next_fan = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                fan_now_ns,
                fan_now_boot,
            );
            let target_key = temp_fan_lease_key(next_fan.as_ref());
            if target_key != self.applied_temp_fan_key() {
                let cmd = if let Some(eff) = next_fan.as_ref() {
                    CoreCommand::ApplyFanProfiles {
                        fan_profiles_json: fan_profiles_json_from_lease(eff),
                    }
                } else {
                    CoreCommand::RevertFanProfiles
                };
                let prev_unknown = self.snapshot_unknown_cursor();
                let clear_epoch = self.applied_temp_fan_clear_epoch();
                let io_res = if let Some(port) = self.hardware_port.as_ref() {
                    // W22-02: Fallback to a remaining TempFanCurves lease (which may require
                    // ManageHardware) or revert to baseline uses lease_reconciler internal_auth,
                    // matching reconcile_temp_fan_curves_io_locked.
                    let internal_auth = AuthContext {
                        principal: CallerPrincipal::internal("lease_reconciler"),
                        granted: PrivilegeLevel::ManageHardware,
                        trust_zone: TrustZone::Zone1Core,
                    };
                    port.execute_domain_command(&cmd, &internal_auth, None, None, fan_now_ns)
                } else {
                    Err(unbound_hw_error(&ctx.action_id))
                };
                if let Err(err) = io_res {
                    if self.is_outcome_unknown(&err, prev_unknown) {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    let post_io_now_boot = self.clock.boot_now();
                    self.lease_manager.restore_removed_snapshots_at_dual(
                        vec![lease_snap],
                        Some(post_io_now_ns),
                        Some(post_io_now_boot),
                    );
                    return ActionOutcome::Rejected(err);
                }
                let committed_key = self.set_applied_temp_fan_key_if_epoch(target_key, clear_epoch);
                fan_reconcile_degraded =
                    self.post_io_reconcile_temp_fan_locked(target_key, committed_key);
            }
        }

        // F-12: Commit StateStore revision for ALL released LeaseResource mutations.
        self.commit_lease_resource_outcome(
            resource,
            json!({ "released_lease_id": handle_id }),
            fan_reconcile_degraded,
        )
    }
}
