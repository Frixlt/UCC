// SPDX-License-Identifier: GPL-3.0-or-later
//! Step 6 & 7 command dispatch for [`crate::ActionExecutor`].
//!
//! `dispatch_lock` is acquired ONLY for short in-memory admission/CAS checks and is released
//! BEFORE any blocking `ActionHardwarePort` I/O (`F-11`, `C02`). Domain serialization is
//! provided by `HardwareArbiter`.

#[path = "executor_leases.rs"]
mod executor_leases;

use std::sync::atomic::Ordering;

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOutcome, ActionPayload, CoreCommand,
    LeaseResource,
};

use self::executor_leases::DispatchContext;
use crate::executor::ActionExecutor;
use crate::executor_helpers::{
    hardware_unavailable_error, is_profile_mutation, journal_recovery_blocked_error,
    stale_rev_outcome, unbound_hw_error,
};
use crate::state::Observation;

impl ActionExecutor {
    pub(crate) fn dispatch_command(
        &self,
        env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        // Short in-memory admission & CAS gate under dispatch_lock, released BEFORE hardware I/O (F-11).
        let (
            now_ns,
            now_boot,
            cur_active_profile,
            cur_base_profile,
            durability_unknown,
            prev_unknown_epoch,
        ) = {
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
            let now_boot = self.clock.boot_now();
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
            (
                now_ns,
                now_boot,
                cur_active_profile,
                cur_base_profile,
                durability_unknown,
                prev_unknown_epoch,
            )
        };
        let became_unknown = || self.state_store.load().unknown_outcome_epoch > prev_unknown_epoch;

        let ctx = DispatchContext {
            correlation_id: env.correlation_id,
            action_id: env.request.id.as_str().to_owned(),
            origin: env.origin,
            auth: env.auth,
            session: env.session,
            lease: env.request.lease,
            now_ns,
            now_boot,
            prev_unknown_epoch,
        };

        match env.request.payload {
            ActionPayload::Core(cmd @ CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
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
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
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
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                if let Err(err) = port.set_display_brightness(percent) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.display_brightness_overlay = Some(percent);
                    st.desired.revisions.display_gen =
                        st.desired.revisions.display_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    let commit_ns = self.clock.awake_now().as_nanos();
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
                    st.observed.ec_live.display_brightness = Observation::write_through(
                        percent,
                        commit_ns,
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
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                if let Err(err) = port.set_webcam(enabled) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.webcam_overlay = Some(enabled);
                    st.desired.revisions.power_devices_gen =
                        st.desired.revisions.power_devices_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    let commit_ns = self.clock.awake_now().as_nanos();
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
                    st.observed.ec_live.webcam_enabled = Observation::write_through(
                        enabled,
                        commit_ns,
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
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                if let Err(err) = port.set_fn_lock_status(enabled) {
                    if became_unknown() {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.fn_lock_overlay = Some(enabled);
                    st.desired.revisions.power_devices_gen =
                        st.desired.revisions.power_devices_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    let commit_ns = self.clock.awake_now().as_nanos();
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
                    st.observed.ec_live.fn_lock_enabled = Observation::write_through(
                        enabled,
                        commit_ns,
                        "write_through",
                        st.desired.revisions.power_devices_gen,
                    );
                });
                ActionOutcome::Applied {
                    generation: rev,
                    data: json!({ "fn_lock_enabled": enabled }),
                }
            }
            ActionPayload::Core(CoreCommand::SetTempProfile { profile_id }) => self
                .dispatch_set_temp_profile(ctx, profile_id, cur_active_profile, cur_base_profile),
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                self.dispatch_clear_temp_profile(ctx)
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => self.dispatch_acquire_lease(
                ctx,
                resource,
                scope,
                ttl_ms,
                payload,
                cur_active_profile,
                cur_base_profile,
            ),
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                self.dispatch_release_lease(ctx, lease_id, durability_unknown)
            }
            ActionPayload::Core(CoreCommand::SetActiveProfile { profile_id }) => {
                self.dispatch_set_active_profile(ctx, profile_id)
            }
            ActionPayload::Core(CoreCommand::ManagePluginReserved { .. }) => {
                ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::UnsupportedInVersion,
                    "ManagePlugins is reserved in v1.1/v1.2",
                ))
            }
            ActionPayload::Core(
                cmd @ (CoreCommand::ApplyProfile { .. }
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
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                match port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    Ok(data) => {
                        let post_snap = self.state_store.load();
                        if matches!(cmd, CoreCommand::ApplyProfile { .. })
                            && post_snap.applied.mode_reapply_pending
                        {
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
                            ActionOutcome::Rejected(err)
                        }
                    }
                }
            }
        }
    }
}
