// SPDX-License-Identifier: GPL-3.0-or-later
//! Step 6 & 7 command dispatch and helper predicates for [`crate::ActionExecutor`].
//!
//! All mutating commands serialize under `ActionExecutor::dispatch_lock` and execute
//! `ActionHardwarePort` I/O strictly OUTSIDE `StateStore::writer_lock` to preserve the
//! global lock order `dispatch_lock -> HardwareArbiter -> StateStore::writer_lock -> LeaseManager`.

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    CoreCommand, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, TrustZone,
};

use crate::executor::ActionExecutor;
use std::sync::atomic::Ordering;

use crate::executor_helpers::{
    effective_temp_or_base, hardware_unavailable_error, is_profile_mutation,
    journal_recovery_blocked_error, lease_temp_profile_id, map_lease_error, stale_rev_outcome,
    unbound_hw_error,
};
use crate::lease::{LeaseError, LeaseManager};
use crate::state::{Observation, TransitionStatus};

impl ActionExecutor {
    pub(crate) fn dispatch_command(
        &self,
        env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = self.check_deadline(deadline_awake_ns, "start") {
            return ActionOutcome::Rejected(err);
        }
        if self.read_only_preview.load(Ordering::Acquire)
            && !env.request.payload.is_read_only_preview_exempt()
        {
            return ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "mutations are blocked in ReadOnlyPreview mode",
            ));
        }

        let now_ns = self.clock.awake_now().as_nanos();
        let expected_rev = env.request.expected_revision;
        let snap = self.state_store.load();
        if let Some(exp) = expected_rev {
            if snap.published_revision != exp {
                return stale_rev_outcome(exp, snap.published_revision);
            }
        }
        if self.is_exec_blocked(&snap) {
            return ActionOutcome::Rejected(hardware_unavailable_error());
        }
        if snap.applied.durability_unknown && is_profile_mutation(&env.request.payload) {
            return ActionOutcome::Rejected(journal_recovery_blocked_error());
        }
        let pub_rev = snap.published_revision;
        let needs_profile_ids = matches!(
            env.request.payload,
            ActionPayload::Core(
                CoreCommand::SetTempProfile { .. }
                    | CoreCommand::AcquireLease {
                        resource: LeaseResource::TempProfile,
                        ..
                    }
            )
        );
        let (cur_active_profile, cur_base_profile) = if needs_profile_ids {
            (
                snap.desired.active_profile_id.clone(),
                snap.desired.base_profile_id.clone(),
            )
        } else {
            (String::new(), String::new())
        };
        let durability_unknown = snap.applied.durability_unknown;
        let prev_unknown_epoch = snap.unknown_outcome_epoch;
        drop(snap);
        let became_unknown = || self.state_store.load().unknown_outcome_epoch > prev_unknown_epoch;

        match env.request.payload {
            ActionPayload::Core(cmd @ CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &env.auth,
                    env.session.as_ref(),
                    env.request.lease.as_ref(),
                    now_ns,
                ) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: env.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.sensor_data_collection = enabled;
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st
                        .applied
                        .committed_at_ns
                        .max(self.clock.awake_now().as_nanos());
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "sensor_data_collection": enabled }),
                }
            }
            ActionPayload::Core(cmd @ CoreCommand::SetModeButtonAction { .. }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &env.auth,
                    env.session.as_ref(),
                    env.request.lease.as_ref(),
                    now_ns,
                ) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: env.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let action = match cmd {
                    CoreCommand::SetModeButtonAction { action } => action,
                    _ => unreachable!(),
                };
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.mode_button_action = action.clone();
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st
                        .applied
                        .committed_at_ns
                        .max(self.clock.awake_now().as_nanos());
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "mode_button_action": action }),
                }
            }
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                if let Err(err) = port.set_display_brightness(percent) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: env.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.display_brightness_overlay = Some(percent);
                    st.desired.revisions.display_gen =
                        st.desired.revisions.display_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st
                        .applied
                        .committed_at_ns
                        .max(self.clock.awake_now().as_nanos());
                    st.observed.ec_live.display_brightness = Observation::write_through(
                        percent,
                        now_ns,
                        "write_through",
                        st.desired.revisions.display_gen,
                    );
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "percent": percent }),
                }
            }
            ActionPayload::Core(CoreCommand::SetWebcam { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                if let Err(err) = port.set_webcam(enabled) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: env.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.webcam_overlay = Some(enabled);
                    st.desired.revisions.power_devices_gen =
                        st.desired.revisions.power_devices_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st
                        .applied
                        .committed_at_ns
                        .max(self.clock.awake_now().as_nanos());
                    st.observed.ec_live.webcam_enabled = Observation::write_through(
                        enabled,
                        now_ns,
                        "write_through",
                        st.desired.revisions.power_devices_gen,
                    );
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "webcam_enabled": enabled }),
                }
            }
            ActionPayload::Core(CoreCommand::SetFnLockStatus { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                if let Err(err) = port.set_fn_lock_status(enabled) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: env.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.fn_lock_overlay = Some(enabled);
                    st.desired.revisions.power_devices_gen =
                        st.desired.revisions.power_devices_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st
                        .applied
                        .committed_at_ns
                        .max(self.clock.awake_now().as_nanos());
                    st.observed.ec_live.fn_lock_enabled = Observation::write_through(
                        enabled,
                        now_ns,
                        "write_through",
                        st.desired.revisions.power_devices_gen,
                    );
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "fn_lock_enabled": enabled }),
                }
            }
            ActionPayload::Core(CoreCommand::SetTempProfile { profile_id }) => {
                let scope = env
                    .request
                    .lease
                    .as_ref()
                    .map_or(LeaseScope::ExplicitOrProfileBound, |l| l.scope);
                let ttl_ms = env.request.lease.as_ref().and_then(|l| l.ttl_ms);
                let is_hw_key = matches!(env.origin, ActionOrigin::HardwareKey { .. });
                let priority =
                    LeaseManager::resolve_server_priority(env.auth.trust_zone, is_hw_key);
                let had_temp_lease = self
                    .lease_manager
                    .effective_lease(&LeaseResource::TempProfile, now_ns)
                    .is_some();
                let base_to_preserve = if !had_temp_lease
                    && cur_base_profile.is_empty()
                    && !cur_active_profile.is_empty()
                {
                    Some(cur_active_profile.clone())
                } else {
                    None
                };
                let lease_req = LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope,
                    priority,
                    principal: env.auth.principal.clone(),
                    session: env.session,
                    ttl_ms,
                    revoke_on_power_state_change: true,
                    is_active_console: false,
                    payload: json!({ "profile_id": profile_id }),
                };
                let (handle, prev_snapshot) =
                    match self.lease_manager.acquire_with_previous(lease_req, now_ns) {
                        Ok(pair) => pair,
                        Err(e) => return ActionOutcome::Rejected(map_lease_error(e)),
                    };
                let effective = self
                    .lease_manager
                    .effective_lease(&LeaseResource::TempProfile, now_ns);
                let fallback_base = base_to_preserve.as_deref().unwrap_or(&cur_base_profile);
                let effective_id =
                    effective_temp_or_base(effective.as_ref(), fallback_base).to_owned();
                let profile_changed = effective_id != cur_active_profile;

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
                                correlation_id: env.correlation_id,
                            };
                        }
                        let post_io_now_ns = self.clock.awake_now().as_nanos();
                        if let Some(prev) = prev_snapshot {
                            self.lease_manager.restore_snapshot_at(prev, post_io_now_ns);
                        } else {
                            let _ = self.lease_manager.release_authorized(
                                handle.lease_id,
                                &env.auth,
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
                        if !st.applied.mode_reapply_pending
                            && !st.applied.durability_unknown
                            && (self.hardware_port.is_some()
                                || *st.transition_status != TransitionStatus::Unknown)
                        {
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
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                let revoked = self
                    .lease_manager
                    .revoke_profile_bound_authorized_with_snapshots_at(
                        &LeaseResource::TempProfile,
                        &env.auth,
                        Some(now_ns),
                    );
                match self.reconcile_temp_profile_locked(now_ns, false) {
                    Ok(changed) => {
                        let rev = if changed.is_some() {
                            self.state_store.load().published_revision
                        } else {
                            let (r, _) = self.state_store.commit_transition(|st| {
                                st.applied.committed_gen =
                                    st.applied.committed_gen.saturating_add(1);
                                st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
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
                                correlation_id: env.correlation_id,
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
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => {
                let is_temp_profile = resource == LeaseResource::TempProfile;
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
                let had_temp_lease = is_temp_profile
                    && self
                        .lease_manager
                        .effective_lease(&LeaseResource::TempProfile, now_ns)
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
                let is_hw_key = matches!(env.origin, ActionOrigin::HardwareKey { .. });
                let priority =
                    LeaseManager::resolve_server_priority(env.auth.trust_zone, is_hw_key);
                let lease_req = LeaseRequest {
                    resource,
                    scope,
                    priority,
                    principal: env.auth.principal.clone(),
                    session: env.session,
                    ttl_ms,
                    revoke_on_power_state_change: is_temp_profile,
                    is_active_console: false,
                    payload,
                };
                match self.lease_manager.acquire_with_previous(lease_req, now_ns) {
                    Ok((handle, prev_snapshot)) => {
                        if is_temp_profile {
                            let effective = self
                                .lease_manager
                                .effective_lease(&LeaseResource::TempProfile, now_ns);
                            let fallback_base =
                                base_to_preserve.as_deref().unwrap_or(&cur_base_profile);
                            let effective_id_str =
                                effective_temp_or_base(effective.as_ref(), fallback_base);
                            let profile_changed = effective_id_str != cur_active_profile;
                            let effective_id = if profile_changed {
                                effective_id_str.to_owned()
                            } else {
                                String::new()
                            };
                            if profile_changed {
                                let io_res = if let Some(port) = self.hardware_port.as_ref() {
                                    if let Some(temp_id) = lease_temp_profile_id(effective.as_ref())
                                    {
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
                                            correlation_id: env.correlation_id,
                                        };
                                    }
                                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                                    if let Some(prev) = prev_snapshot {
                                        self.lease_manager
                                            .restore_snapshot_at(prev, post_io_now_ns);
                                    } else {
                                        let _ = self.lease_manager.release_authorized(
                                            handle.lease_id,
                                            &env.auth,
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
                                    if !st.applied.mode_reapply_pending
                                        && !st.applied.durability_unknown
                                        && (self.hardware_port.is_some()
                                            || *st.transition_status != TransitionStatus::Unknown)
                                    {
                                        *st.transition_status = TransitionStatus::Converged;
                                    }
                                }
                                let commit_ns = self.clock.awake_now().as_nanos();
                                st.applied.committed_gen =
                                    st.applied.committed_gen.saturating_add(1);
                                st.applied.committed_at_ns =
                                    st.applied.committed_at_ns.max(commit_ns);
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
                        ActionOutcome::Applied {
                            generation: pub_rev,
                            data: json!({ "lease_id": handle.lease_id }),
                        }
                    }
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                if durability_unknown {
                    let (_, active) = self.lease_manager.active_leases(now_ns);
                    if let Some(h) = active.iter().find(|h| {
                        h.lease_id == lease_id && h.resource == LeaseResource::TempProfile
                    }) {
                        let safety_denied = h.priority == LeasePriority::Safety
                            && env.auth.trust_zone != TrustZone::Zone1Core;
                        let is_owner = h.principal == env.auth.principal.quota_key;
                        let is_admin = env.auth.trust_zone == TrustZone::Zone1Core
                            || env.auth.principal.is_privileged_admin();
                        if safety_denied || (!is_owner && !is_admin) {
                            return ActionOutcome::Rejected(map_lease_error(
                                LeaseError::NotOwner {
                                    caller: env.auth.principal.quota_key.clone(),
                                    lease_id,
                                },
                            ));
                        }
                        return ActionOutcome::Rejected(journal_recovery_blocked_error());
                    }
                }
                match self
                    .lease_manager
                    .release_authorized_with_snapshot(lease_id, &env.auth, now_ns)
                {
                    Ok(lease_snap) => {
                        let handle_id = lease_snap.handle().lease_id;
                        if lease_snap.handle().resource == LeaseResource::TempProfile {
                            match self.reconcile_temp_profile_locked(now_ns, false) {
                                Ok(changed) => {
                                    let snap = self.state_store.load();
                                    let data = json!({
                                        "released_lease_id": handle_id,
                                        "effective_profile_id": snap.desired.active_profile_id,
                                    });
                                    if changed.is_some() && snap.applied.mode_reapply_pending {
                                        ActionOutcome::PartiallyApplied {
                                            details: json!({
                                                "generation": snap.published_revision,
                                                "mode_reapply_pending": true,
                                                "transition_status": snap.transition_status.as_str(),
                                                "data": data,
                                            }),
                                        }
                                    } else {
                                        ActionOutcome::Applied {
                                            generation: snap.published_revision,
                                            data,
                                        }
                                    }
                                }
                                Err(err) => {
                                    if became_unknown() {
                                        ActionOutcome::OutcomeUnknown {
                                            correlation_id: env.correlation_id,
                                        }
                                    } else {
                                        let post_io_now_ns = self.clock.awake_now().as_nanos();
                                        self.lease_manager.restore_removed_snapshots_at(
                                            vec![lease_snap],
                                            Some(post_io_now_ns),
                                        );
                                        ActionOutcome::Rejected(err)
                                    }
                                }
                            }
                        } else {
                            ActionOutcome::Applied {
                                generation: pub_rev,
                                data: json!({ "released_lease_id": handle_id }),
                            }
                        }
                    }
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ManagePluginReserved { .. }) => {
                ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::UnsupportedInVersion,
                    "ManagePlugins is reserved in v1.1/v1.2",
                ))
            }
            // Hardware/HAL/config domain commands route through ActionHardwarePort (issues #34/#35).
            ActionPayload::Core(
                cmd @ (CoreCommand::SetActiveProfile { .. }
                | CoreCommand::ApplyProfile { .. }
                | CoreCommand::AddCustomProfile { .. }
                | CoreCommand::SaveCustomProfile { .. }
                | CoreCommand::UpdateCustomProfile { .. }
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::SetManualPowerMode { .. }
                | CoreCommand::SetStateMap { .. }
                | CoreCommand::SetBatchStateMap { .. }
                | CoreCommand::ApplyFanProfiles { .. }
                | CoreCommand::RevertFanProfiles
                | CoreCommand::SetNvidiaPowerOffset { .. }
                | CoreCommand::SetMuxBootMode { .. }
                | CoreCommand::SetChargeThresholds { .. }
                | CoreCommand::SetChargeProfile { .. }
                | CoreCommand::SetPowerDeviceSettings { .. }
                | CoreCommand::SetKeyboardBacklightStates { .. }
                | CoreCommand::SetLightbarSettings { .. }
                | CoreCommand::SetWaterCoolerFanSpeed { .. }
                | CoreCommand::SetWaterCoolerPumpVoltage { .. }
                | CoreCommand::SetWaterCoolerAutoControl { .. }
                | CoreCommand::EnableWaterCooler { .. }
                | CoreCommand::RegisterPowerRequest { .. }
                | CoreCommand::UnregisterPowerRequest { .. }),
            ) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match port.execute_domain_command(
                    &cmd,
                    &env.auth,
                    env.session.as_ref(),
                    env.request.lease.as_ref(),
                    now_ns,
                ) {
                    Ok(data) => {
                        if let CoreCommand::SetActiveProfile { ref profile_id } = cmd {
                            let post_io_now_ns = self.clock.awake_now().as_nanos();
                            // Profile switch revokes ExplicitOrProfileBound TempProfile leases (M16 §4.4).
                            let _ = self.lease_manager.revoke_profile_bound_at(
                                &LeaseResource::TempProfile,
                                post_io_now_ns,
                            );
                            self.set_base_profile_id_locked(profile_id.clone());
                            let remaining_temp = self
                                .lease_manager
                                .effective_lease(&LeaseResource::TempProfile, post_io_now_ns);
                            if let Some(temp_id) = lease_temp_profile_id(remaining_temp.as_ref()) {
                                if let Err(err) = port.apply_temp_profile(temp_id) {
                                    if became_unknown() {
                                        return ActionOutcome::OutcomeUnknown {
                                            correlation_id: env.correlation_id,
                                        };
                                    }
                                    let (rev, post) = self.state_store.commit_transition(|st| {
                                        if matches!(
                                            *st.transition_status,
                                            TransitionStatus::Converged
                                                | TransitionStatus::InProgress
                                        ) {
                                            *st.transition_status =
                                                TransitionStatus::PartialDegraded;
                                        }
                                    });
                                    self.event_bus.notify_stream(rev);
                                    return ActionOutcome::PartiallyApplied {
                                        details: serde_json::json!({
                                            "generation": rev,
                                            "mode_reapply_pending": post.applied.mode_reapply_pending,
                                            "transition_status": post.transition_status.as_str(),
                                            "error": err.message,
                                            "data": data,
                                        }),
                                    };
                                }
                                let temp_owned = temp_id.to_owned();
                                let (rev, _) = self.state_store.commit_transition(|st| {
                                    st.desired.active_profile_id = temp_owned.clone();
                                    st.desired.revisions.profile_gen =
                                        st.desired.revisions.profile_gen.saturating_add(1);
                                    let commit_ns = self.clock.awake_now().as_nanos();
                                    st.applied.committed_gen =
                                        st.applied.committed_gen.saturating_add(1);
                                    st.applied.committed_at_ns =
                                        st.applied.committed_at_ns.max(commit_ns);
                                });
                                self.publish_profile_applied(temp_owned, rev);
                            }
                        }
                        let post_snap = self.state_store.load();
                        if matches!(
                            cmd,
                            CoreCommand::SetActiveProfile { .. } | CoreCommand::ApplyProfile { .. }
                        ) && post_snap.applied.mode_reapply_pending
                        {
                            ActionOutcome::PartiallyApplied {
                                details: serde_json::json!({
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
                                correlation_id: env.correlation_id,
                            }
                        } else {
                            ActionOutcome::Rejected(err)
                        }
                    }
                }
            }
        }
    }
}
