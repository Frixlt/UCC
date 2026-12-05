// SPDX-License-Identifier: GPL-3.0-or-later
//! Step 6 & 7 command dispatch and helper predicates for [`crate::ActionExecutor`].

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    CoreCommand, LeaseRequest, LeaseResource, LeaseScope, LifecycleState, OwnershipState,
    SystemEvent,
};

use crate::executor::ActionExecutor;
use crate::lease::{LeaseError, LeaseManager};
use crate::state::{HardwareHealth, Observation, TransitionStatus};

impl ActionExecutor {
    pub(crate) fn dispatch_command(&self, env: ActionEnvelope, now_ns: u64) -> ActionOutcome {
        // Step 6 & 7: Explicit dispatch for all 34 CoreCommand variants (zero wildcard no-ops!).
        let expected_rev = env.request.expected_revision;
        let outcome = match env.request.payload {
            ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        st.desired.sensor_data_collection = enabled;
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "sensor_data_collection": enabled }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetModeButtonAction { action }) => {
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        st.desired.mode_button_action = action.clone();
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "mode_button_action": action }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        port.set_display_brightness(percent)?;
                        st.desired.display_brightness_overlay = Some(percent);
                        st.desired.revisions.display_gen =
                            st.desired.revisions.display_gen.saturating_add(1);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        st.observed.ec_live.display_brightness = Observation::write_through(
                            percent,
                            now_ns,
                            "write_through",
                            st.desired.revisions.display_gen,
                        );
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "percent": percent }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetWebcam { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        port.set_webcam(enabled)?;
                        st.desired.webcam_overlay = Some(enabled);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        st.observed.ec_live.webcam_enabled =
                            Observation::write_through(enabled, now_ns, "write_through", 0);
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "webcam_enabled": enabled }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::SetFnLockStatus { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(env.request.id.as_str()));
                };
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        port.set_fn_lock_status(enabled)?;
                        st.desired.fn_lock_overlay = Some(enabled);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        st.observed.ec_live.fn_lock_enabled =
                            Observation::write_through(enabled, now_ns, "write_through", 0);
                        Ok(())
                    }) {
                    Ok((rev, _, ())) => ActionOutcome::Applied {
                        generation: rev,
                        data: json!({ "fn_lock_enabled": enabled }),
                    },
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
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
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        if st.applied.durability_unknown {
                            return Err(journal_recovery_blocked_error());
                        }
                        let had_temp_lease = self
                            .lease_manager
                            .effective_lease(&LeaseResource::TempProfile, now_ns)
                            .is_some();
                        if !had_temp_lease
                            && st.desired.base_profile_id.is_empty()
                            && !st.desired.active_profile_id.is_empty()
                        {
                            st.desired.base_profile_id = st.desired.active_profile_id.clone();
                        }
                        let handle = self
                            .lease_manager
                            .acquire(lease_req, now_ns)
                            .map_err(map_lease_error)?;
                        let effective = self
                            .lease_manager
                            .effective_lease(&LeaseResource::TempProfile, now_ns);
                        let effective_id =
                            effective_temp_or_base(effective.as_ref(), &st.desired.base_profile_id);
                        if let Some(port) = self.hardware_port.as_ref() {
                            if let Err(err) = port.apply_temp_profile(&effective_id) {
                                let _ = self.lease_manager.release_authorized(
                                    handle.lease_id,
                                    &env.auth,
                                    now_ns,
                                );
                                return Err(err);
                            }
                        }
                        st.desired.active_profile_id = effective_id.clone();
                        st.desired.revisions.profile_gen =
                            st.desired.revisions.profile_gen.saturating_add(1);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        *st.transition_status = TransitionStatus::Converged;
                        Ok((handle.lease_id, effective_id))
                    }) {
                    Ok((rev, _, (lease_id, effective_id))) => {
                        self.event_bus.emit_state(SystemEvent::ProfileApplied {
                            profile_id: effective_id.clone(),
                            keyboard_profile_id: String::new(),
                            fan_profile_id: String::new(),
                            generation: rev,
                        });
                        ActionOutcome::Applied {
                            generation: rev,
                            data: json!({
                                "lease_id": lease_id,
                                "effective_profile_id": effective_id,
                            }),
                        }
                    }
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                let mut rollback_err: Option<ActionError> = None;
                match self
                    .state_store
                    .try_commit_transition_result(expected_rev, |st| {
                        if is_state_blocked(st.observed.lifecycle, st.observed.ownership) {
                            return Err(hardware_unavailable_error());
                        }
                        if st.applied.durability_unknown {
                            return Err(journal_recovery_blocked_error());
                        }
                        let revoked = self
                            .lease_manager
                            .revoke_profile_bound(&LeaseResource::TempProfile);
                        let changed = match self.reconcile_temp_profile_in_tx(st, now_ns) {
                            Ok(c) => c,
                            Err(err) => {
                                *st.transition_status = TransitionStatus::PartialDegraded;
                                rollback_err = Some(err);
                                None
                            }
                        };
                        if changed.is_none() && rollback_err.is_none() {
                            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                        }
                        Ok((revoked.len(), changed, st.desired.active_profile_id.clone()))
                    }) {
                    Ok((rev, _, (revoked_count, changed, effective_id))) => {
                        if let Some(err) = rollback_err {
                            ActionOutcome::Rejected(err)
                        } else {
                            if let Some(profile_id) = changed {
                                self.event_bus.emit_state(SystemEvent::ProfileApplied {
                                    profile_id,
                                    keyboard_profile_id: String::new(),
                                    fan_profile_id: String::new(),
                                    generation: rev,
                                });
                            }
                            ActionOutcome::Applied {
                                generation: rev,
                                data: json!({
                                    "revoked_count": revoked_count,
                                    "effective_profile_id": effective_id,
                                }),
                            }
                        }
                    }
                    Err(Ok(actual)) => stale_rev_outcome(expected_rev.unwrap_or(0), actual),
                    Err(Err(err)) => ActionOutcome::Rejected(err),
                }
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => {
                let pub_rev = self.state_store.load().published_revision;
                if let Some(exp) = expected_rev {
                    if pub_rev != exp {
                        return stale_rev_outcome(exp, pub_rev);
                    }
                }
                let is_hw_key = matches!(env.origin, ActionOrigin::HardwareKey { .. });
                let priority =
                    LeaseManager::resolve_server_priority(env.auth.trust_zone, is_hw_key);
                let lease_req = LeaseRequest {
                    resource,
                    scope,
                    priority,
                    principal: env.auth.principal,
                    session: env.session,
                    ttl_ms,
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload,
                };
                match self.lease_manager.acquire(lease_req, now_ns) {
                    Ok(handle) => ActionOutcome::Applied {
                        generation: pub_rev,
                        data: json!({ "lease_id": handle.lease_id }),
                    },
                    Err(e) => ActionOutcome::Rejected(map_lease_error(e)),
                }
            }
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                let pub_rev = self.state_store.load().published_revision;
                if let Some(exp) = expected_rev {
                    if pub_rev != exp {
                        return stale_rev_outcome(exp, pub_rev);
                    }
                }
                match self
                    .lease_manager
                    .release_authorized(lease_id, &env.auth, now_ns)
                {
                    Ok(handle) => {
                        if handle.resource == LeaseResource::TempProfile {
                            match self.reconcile_temp_profile_commit(now_ns) {
                                Ok(_) => {
                                    let snap = self.state_store.load();
                                    ActionOutcome::Applied {
                                        generation: snap.published_revision,
                                        data: json!({
                                            "released_lease_id": handle.lease_id,
                                            "effective_profile_id": snap.desired.active_profile_id,
                                        }),
                                    }
                                }
                                Err(err) => ActionOutcome::Rejected(err),
                            }
                        } else {
                            ActionOutcome::Applied {
                                generation: pub_rev,
                                data: json!({ "released_lease_id": handle.lease_id }),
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
                let snap = self.state_store.load();
                let pub_rev = snap.published_revision;
                if let Some(exp) = expected_rev {
                    if pub_rev != exp {
                        return stale_rev_outcome(exp, pub_rev);
                    }
                }
                if is_state_blocked(snap.observed.lifecycle, snap.observed.ownership) {
                    return ActionOutcome::Rejected(hardware_unavailable_error());
                }
                if snap.applied.durability_unknown && is_profile_command(&cmd) {
                    return ActionOutcome::Rejected(journal_recovery_blocked_error());
                }
                drop(snap);
                match port.execute_domain_command(
                    &cmd,
                    &env.auth,
                    env.session.as_ref(),
                    env.request.lease.as_ref(),
                    now_ns,
                ) {
                    Ok(data) => {
                        if let CoreCommand::SetActiveProfile { ref profile_id } = cmd {
                            self.set_base_profile_id(profile_id.clone());
                        }
                        ActionOutcome::Applied {
                            generation: self.state_store.load().published_revision,
                            data,
                        }
                    }
                    Err(err) => ActionOutcome::Rejected(err),
                }
            }
        };

        outcome
    }
}

pub(crate) fn effective_temp_or_base(
    lease: Option<&ucc_contracts::LeaseHandle>,
    base_profile_id: &str,
) -> String {
    lease
        .and_then(|h| h.payload.get("profile_id").and_then(|v| v.as_str()))
        .map_or_else(|| base_profile_id.to_string(), ToString::to_string)
}

pub(crate) fn effective_domain_health(
    observed: HardwareHealth,
    worker: HardwareHealth,
) -> HardwareHealth {
    match worker {
        HardwareHealth::Poisoned => HardwareHealth::Poisoned,
        HardwareHealth::Degraded if observed == HardwareHealth::Healthy => HardwareHealth::Degraded,
        _ => observed,
    }
}

pub(crate) fn effective_ownership(
    observed: OwnershipState,
    arbiter: OwnershipState,
) -> OwnershipState {
    match arbiter {
        OwnershipState::Fenced(_) | OwnershipState::Revoking(_) => arbiter,
        _ => match observed {
            OwnershipState::Claimed(_) => arbiter,
            other => other,
        },
    }
}

pub(crate) fn is_profile_mutation(payload: &ActionPayload) -> bool {
    match payload {
        ActionPayload::Core(cmd) => is_profile_command(cmd),
    }
}

fn is_profile_command(cmd: &CoreCommand) -> bool {
    matches!(
        cmd,
        CoreCommand::SetActiveProfile { .. }
            | CoreCommand::ApplyProfile { .. }
            | CoreCommand::SetTempProfile { .. }
            | CoreCommand::ClearTempProfile
            | CoreCommand::AddCustomProfile { .. }
            | CoreCommand::SaveCustomProfile { .. }
            | CoreCommand::UpdateCustomProfile { .. }
            | CoreCommand::DeleteCustomProfile { .. }
    )
}

fn is_state_blocked(lifecycle: LifecycleState, ownership: OwnershipState) -> bool {
    matches!(
        lifecycle,
        LifecycleState::Suspending
            | LifecycleState::Suspended
            | LifecycleState::Resuming
            | LifecycleState::ShuttingDown
            | LifecycleState::Stopped
    ) || matches!(
        ownership,
        OwnershipState::Fenced(_) | OwnershipState::Revoking(_)
    )
}

fn unbound_hw_error(action_id: &str) -> ActionError {
    ActionError::non_retryable(
        ActionErrorCode::CapabilityUnavailable,
        format!("action '{action_id}' requires hardware controller binding in facade"),
    )
}

fn hardware_unavailable_error() -> ActionError {
    ActionError::retryable(
        ActionErrorCode::HardwareUnavailable,
        "daemon is fenced, suspending/stopping, or EC domain is poisoned",
    )
}

pub(crate) fn journal_recovery_blocked_error() -> ActionError {
    ActionError::retryable(
        ActionErrorCode::HardwareUnavailable,
        "profile mutations blocked until durable TxJournal recovery completes",
    )
}

fn stale_rev_outcome(expected: u64, actual: u64) -> ActionOutcome {
    ActionOutcome::Rejected(ActionError::retryable(
        ActionErrorCode::StaleRevision,
        format!("stale revision: expected {expected}, actual {actual}"),
    ))
}

fn map_lease_error(err: LeaseError) -> ActionError {
    match err {
        LeaseError::GlobalQuotaExceeded { .. } | LeaseError::PrincipalQuotaExceeded { .. } => {
            ActionError::retryable(ActionErrorCode::LeaseLimitExceeded, err.to_string())
        }
        LeaseError::NotOwner { .. } | LeaseError::SessionPrincipalMismatch { .. } => {
            ActionError::non_retryable(ActionErrorCode::AuthDenied, err.to_string())
        }
        other => ActionError::non_retryable(ActionErrorCode::ValidationError, other.to_string()),
    }
}
