// SPDX-License-Identifier: GPL-3.0-or-later
//! Step 6 & 7 command dispatch for [`crate::ActionExecutor`].
//!
//! `dispatch_lock` is acquired ONLY for short in-memory admission/CAS checks and is released
//! BEFORE any blocking `ActionHardwarePort` I/O (`F-11`, `C02`). Domain serialization is
//! provided by `HardwareArbiter` and per-domain I/O locks (`profile_io_lock`, `fan_curves_io_lock`).

#[path = "executor_leases.rs"]
mod executor_leases;

use std::sync::atomic::Ordering;

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOutcome, ActionPayload, AuthContext,
    CallerPrincipal, CoreCommand, LeaseResource, PrivilegeLevel, TrustZone,
};
use ucc_core::clock::BootTimestamp;

use self::executor_leases::{fan_profiles_json_from_lease, DispatchContext};
use crate::executor::ActionExecutor;
use crate::executor_helpers::{
    effective_temp_or_base, hardware_unavailable_error, is_profile_mutation,
    journal_recovery_blocked_error, lease_temp_profile_id, stale_rev_outcome, unbound_hw_error,
};
use crate::state::{Observation, TransitionStatus};

/// Returns `true` only for error codes that can arise from an ambiguous/partial hardware I/O
/// failure (`R5-1`). Deterministic pre-execution rejections (`ValidationError`,
/// `CapabilityUnavailable`, `AuthDenied`, `StaleRevision`, `QueueFull`, `SafetyRejected`,
/// `UnsupportedInVersion`, etc.) MUST NEVER be promoted to `ActionOutcome::OutcomeUnknown`.
#[inline]
pub(crate) fn is_ambiguous_io_error(err: &ActionError) -> bool {
    matches!(
        err.code,
        ActionErrorCode::HardwareUnavailable
            | ActionErrorCode::DeadlineExceeded
            | ActionErrorCode::Unknown
    )
}

struct DispatchInFlightGuard<'a> {
    exec: &'a ActionExecutor,
    reserved_cas: Option<u64>,
}

impl Drop for DispatchInFlightGuard<'_> {
    fn drop(&mut self) {
        let notify = {
            let mut in_flight = self
                .exec
                .dispatch_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(rev) = self.reserved_cas {
                if in_flight.active_cas_rev == Some(rev) {
                    in_flight.active_cas_rev = None;
                }
            } else {
                in_flight.active_non_cas = in_flight.active_non_cas.saturating_sub(1);
            }
            in_flight.waiters > 0
        };
        if notify {
            self.exec.dispatch_cv.notify_all();
        }
    }
}

impl ActionExecutor {
    /// Checks whether a hardware I/O error corresponds to an ambiguous/unknown outcome (`R5-1`).
    #[inline]
    pub(crate) fn is_outcome_unknown(&self, err: &ActionError, prev_unknown_epoch: u64) -> bool {
        is_ambiguous_io_error(err)
            && self.state_store.load().unknown_outcome_epoch > prev_unknown_epoch
    }

    /// Reconciles `TempFanCurves` hardware + `StateStore` state under per-domain
    /// `fan_curves_io_lock` WITHOUT holding `dispatch_lock` across blocking I/O (`R5-5`, `F-11`).
    pub(crate) fn reconcile_temp_profile_io_locked(
        &self,
        mut now_ns: u64,
        mut now_boot: BootTimestamp,
        degrade_on_error: bool,
    ) -> Result<Option<String>, ActionError> {
        const MAX_PASSES: usize = 8;
        let mut applied_any: Option<String> = None;
        for _ in 0..MAX_PASSES {
            let pre_err = if self.read_only_preview.load(Ordering::Acquire) {
                Some(ActionError::non_retryable(
                    ActionErrorCode::ReadOnlyPreview,
                    "TempProfile reconciliation blocked in ReadOnlyPreview mode",
                ))
            } else {
                let snap = self.state_store.load();
                if self.is_exec_blocked(&snap) {
                    Some(hardware_unavailable_error())
                } else if snap.applied.durability_unknown {
                    Some(journal_recovery_blocked_error())
                } else {
                    None
                }
            };
            if let Some(err) = pre_err {
                if applied_any.is_some() {
                    self.mark_reconcile_partial_degraded();
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(applied_any)
                    };
                }
                return Err(err);
            }
            let snap = self.state_store.load();
            let next_lease = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
            );
            let target_profile =
                effective_temp_or_base(next_lease.as_ref(), &snap.desired.base_profile_id);
            if snap.desired.active_profile_id == target_profile {
                return Ok(applied_any);
            }
            let target_profile = target_profile.to_owned();
            drop(snap);

            let Some(port) = self.hardware_port.as_ref() else {
                let err = ActionError::non_retryable(
                    ActionErrorCode::CapabilityUnavailable,
                    "ActionHardwarePort is not bound on ActionExecutor",
                );
                if applied_any.is_some() {
                    self.mark_reconcile_partial_degraded();
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(applied_any)
                    };
                }
                return Err(err);
            };
            let io_res = if let Some(temp_id) = lease_temp_profile_id(next_lease.as_ref()) {
                port.apply_temp_profile(temp_id)
            } else {
                port.clear_temp_profile()
            };
            if let Err(err) = io_res {
                if degrade_on_error || applied_any.is_some() {
                    self.mark_reconcile_partial_degraded();
                }
                return if applied_any.is_some() && !degrade_on_error {
                    Ok(applied_any)
                } else {
                    Err(err)
                };
            }

            let post_io_now_ns = self.clock.awake_now().as_nanos();
            let post_io_now_boot = self.clock.boot_now();
            let mut committed = false;
            let (rev, _) = self.state_store.commit_transition(|st| {
                let post_eff = self.lease_manager.effective_lease_dual(
                    &LeaseResource::TempProfile,
                    post_io_now_ns,
                    post_io_now_boot,
                );
                let matches_target =
                    effective_temp_or_base(post_eff.as_ref(), &st.desired.base_profile_id)
                        == target_profile;
                st.desired.active_profile_id = target_profile.clone();
                if matches_target {
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.saturating_add(1);
                    if !st.applied.mode_reapply_pending && !st.applied.durability_unknown {
                        *st.transition_status = TransitionStatus::Converged;
                    }
                    committed = true;
                }
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
            });
            applied_any = Some(target_profile.clone());
            if committed {
                self.publish_profile_applied(target_profile.clone(), rev);
                return Ok(Some(target_profile));
            }
            now_ns = post_io_now_ns;
            now_boot = post_io_now_boot;
        }
        self.mark_reconcile_partial_degraded();
        Ok(applied_any)
    }

    pub(crate) fn reconcile_temp_fan_curves_io(
        &self,
        now_ns: u64,
        now_boot: BootTimestamp,
        degrade_on_error: bool,
    ) -> Result<(), ActionError> {
        let _fan_io = self
            .fan_curves_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.read_only_preview.load(Ordering::Acquire) {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "TempFanCurves reconciliation blocked in ReadOnlyPreview mode",
            ));
        }
        let snap = self.state_store.load();
        if self.is_exec_blocked(&snap) {
            return Err(hardware_unavailable_error());
        }
        drop(snap);

        let next_fan = self.lease_manager.effective_lease_dual(
            &LeaseResource::TempFanCurves,
            now_ns,
            now_boot,
        );
        let cmd = if let Some(eff) = next_fan.as_ref() {
            CoreCommand::ApplyFanProfiles {
                fan_profiles_json: fan_profiles_json_from_lease(eff),
            }
        } else {
            CoreCommand::RevertFanProfiles
        };
        let Some(port) = self.hardware_port.as_ref() else {
            return Err(ActionError::non_retryable(
                ActionErrorCode::CapabilityUnavailable,
                "ActionHardwarePort is not bound on ActionExecutor",
            ));
        };
        let internal_auth = AuthContext {
            principal: CallerPrincipal::internal("lease_reconciler"),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone1Core,
        };
        if let Err(err) = port.execute_domain_command(&cmd, &internal_auth, None, None, now_ns) {
            if degrade_on_error {
                let (rev, _) = self.state_store.commit_transition(|st| {
                    if matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    ) {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                });
                self.event_bus.notify_stream(rev);
            }
            return Err(err);
        }

        let post_io_now_ns = self.clock.awake_now().as_nanos();
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.revisions.cooling_gen = st.desired.revisions.cooling_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
            if !st.applied.mode_reapply_pending && !st.applied.durability_unknown {
                *st.transition_status = TransitionStatus::Converged;
            }
        });
        self.event_bus.notify_stream(rev);
        Ok(())
    }

    pub(crate) fn dispatch_command(
        &self,
        env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        // Short in-memory admission & atomic CAS/non-CAS barrier reservation under dispatch_lock,
        // released BEFORE hardware I/O (F-11, R5-4, R3-02).
        let (now_ns, prev_unknown_epoch, reserved_cas) = {
            let wait_deadline_ns = deadline_awake_ns.unwrap_or_else(|| {
                self.clock
                    .awake_now()
                    .as_nanos()
                    .saturating_add(ucc_contracts::MAX_ACTION_DEADLINE_MS.saturating_mul(1_000_000))
            });
            let expected_rev = env.request.expected_revision;
            let mut in_flight = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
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

                let snap = self.state_store.load();
                if self.is_exec_blocked(&snap) {
                    return ActionOutcome::Rejected(hardware_unavailable_error());
                }
                if snap.applied.durability_unknown && is_profile_mutation(&env.request.payload) {
                    return ActionOutcome::Rejected(journal_recovery_blocked_error());
                }

                if let Some(exp) = expected_rev {
                    if in_flight.active_cas_rev.is_some() {
                        return stale_rev_outcome(exp, snap.published_revision);
                    }
                    if in_flight.active_non_cas > 0 {
                        drop(snap);
                        let now_ns = self.clock.awake_now().as_nanos();
                        if now_ns >= wait_deadline_ns {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting for in-flight mutations before CAS",
                            ));
                        }
                        let remaining = std::time::Duration::from_nanos(wait_deadline_ns - now_ns);
                        in_flight.waiters = in_flight.waiters.saturating_add(1);
                        let (mut next_guard, wait_res) = self
                            .dispatch_cv
                            .wait_timeout(in_flight, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        next_guard.waiters = next_guard.waiters.saturating_sub(1);
                        in_flight = next_guard;
                        if wait_res.timed_out() && in_flight.active_non_cas > 0 {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting for in-flight mutations before CAS",
                            ));
                        }
                        continue;
                    }
                    if snap.published_revision != exp {
                        return stale_rev_outcome(exp, snap.published_revision);
                    }
                    let now_ns = self.clock.awake_now().as_nanos();
                    let prev_unknown_epoch = snap.unknown_outcome_epoch;
                    in_flight.active_cas_rev = Some(exp);
                    break (now_ns, prev_unknown_epoch, Some(exp));
                } else {
                    if in_flight.active_cas_rev.is_some() {
                        drop(snap);
                        let now_ns = self.clock.awake_now().as_nanos();
                        if now_ns >= wait_deadline_ns {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting for in-flight CAS operation",
                            ));
                        }
                        let remaining = std::time::Duration::from_nanos(wait_deadline_ns - now_ns);
                        in_flight.waiters = in_flight.waiters.saturating_add(1);
                        let (mut next_guard, wait_res) = self
                            .dispatch_cv
                            .wait_timeout(in_flight, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        next_guard.waiters = next_guard.waiters.saturating_sub(1);
                        in_flight = next_guard;
                        if wait_res.timed_out() && in_flight.active_cas_rev.is_some() {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting for in-flight CAS operation",
                            ));
                        }
                        continue;
                    }
                    let now_ns = self.clock.awake_now().as_nanos();
                    let prev_unknown_epoch = snap.unknown_outcome_epoch;
                    in_flight.active_non_cas = in_flight.active_non_cas.saturating_add(1);
                    break (now_ns, prev_unknown_epoch, None);
                }
            }
        };
        let _dispatch_guard = DispatchInFlightGuard {
            exec: self,
            reserved_cas,
        };

        let ctx = DispatchContext {
            correlation_id: env.correlation_id,
            action_id: env.request.id.as_str().to_owned(),
            origin: env.origin,
            auth: env.auth,
            session: env.session,
            lease: env.request.lease,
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
                    if self.is_outcome_unknown(&err, prev_unknown_epoch) {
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
            ActionPayload::Core(CoreCommand::SetModeButtonAction { action }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                let cmd = CoreCommand::SetModeButtonAction {
                    action: action.clone(),
                };
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    if self.is_outcome_unknown(&err, prev_unknown_epoch) {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    return ActionOutcome::Rejected(err);
                }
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
                    if self.is_outcome_unknown(&err, prev_unknown_epoch) {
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
                    if self.is_outcome_unknown(&err, prev_unknown_epoch) {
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
                    if self.is_outcome_unknown(&err, prev_unknown_epoch) {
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
            ActionPayload::Core(CoreCommand::SetTempProfile { profile_id }) => {
                self.dispatch_set_temp_profile(ctx, profile_id)
            }
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                self.dispatch_clear_temp_profile(ctx)
            }
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource,
                scope,
                ttl_ms,
                payload,
            }) => self.dispatch_acquire_lease(ctx, resource, scope, ttl_ms, payload),
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                self.dispatch_release_lease(ctx, lease_id)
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
                let _profile_io = if matches!(cmd, CoreCommand::ApplyProfile { .. }) {
                    Some(
                        self.profile_io_lock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    )
                } else {
                    None
                };
                let _fan_io = if matches!(
                    cmd,
                    CoreCommand::ApplyFanProfiles { .. } | CoreCommand::RevertFanProfiles
                ) {
                    Some(
                        self.fan_curves_io_lock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    )
                } else {
                    None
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
                        if self.is_outcome_unknown(&err, prev_unknown_epoch) {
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

    /// F-12 + F-11 + R5-2 + R5-3: Resolves effective overriding `SessionBound`/`Safety`
    /// `TempProfile` lease BEFORE writing to hardware, serialized under `profile_io_lock`.
    /// When overridden, skips hardware I/O if `cur_active == temp_id` (0 writes) and issues a
    /// single `apply_temp_profile(&temp_id)` write if `cur_active != temp_id` (0 double-writes).
    fn dispatch_set_active_profile(
        &self,
        ctx: DispatchContext,
        profile_id: String,
    ) -> ActionOutcome {
        let Some(port) = self.hardware_port.as_ref() else {
            return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
        };

        let _profile_io = self
            .profile_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (now_ns, cur_active, revoked_profile_bound, overriding_temp_id) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let snap = self.state_store.load();
            if self.is_exec_blocked(&snap) {
                return ActionOutcome::Rejected(hardware_unavailable_error());
            }
            if snap.applied.durability_unknown {
                return ActionOutcome::Rejected(journal_recovery_blocked_error());
            }
            let cur_active = snap.desired.active_profile_id.clone();
            drop(snap);

            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let revoked = self.lease_manager.revoke_profile_bound_with_snapshots_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
            );
            let remaining = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
            );
            let overriding = lease_temp_profile_id(remaining.as_ref()).map(ToOwned::to_owned);
            (now_ns, cur_active, revoked, overriding)
        };

        if let Some(temp_id) = overriding_temp_id {
            let needs_hw_apply = cur_active != temp_id;
            if needs_hw_apply {
                if let Err(err) = port.apply_temp_profile(&temp_id) {
                    if self.is_outcome_unknown(&err, ctx.prev_unknown_epoch) {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    let post_io_now_ns = self.clock.awake_now().as_nanos();
                    self.lease_manager
                        .restore_removed_snapshots_at(revoked_profile_bound, Some(post_io_now_ns));
                    return ActionOutcome::Rejected(err);
                }
            }
            let post_io_now_ns = self.clock.awake_now().as_nanos();
            let post_io_now_boot = self.clock.boot_now();
            let mut committed_profile = false;
            let (rev, _) = self.state_store.commit_transition(|st| {
                st.desired.base_profile_id = profile_id.clone();
                if needs_hw_apply {
                    let post_eff = self.lease_manager.effective_lease_dual(
                        &LeaseResource::TempProfile,
                        post_io_now_ns,
                        post_io_now_boot,
                    );
                    let matches_target =
                        effective_temp_or_base(post_eff.as_ref(), &st.desired.base_profile_id)
                            == temp_id;

                    st.desired.active_profile_id = temp_id.clone();

                    if matches_target {
                        st.desired.revisions.profile_gen =
                            st.desired.revisions.profile_gen.saturating_add(1);
                        if !st.applied.mode_reapply_pending && !st.applied.durability_unknown {
                            *st.transition_status = TransitionStatus::Converged;
                        }
                        committed_profile = true;
                    }
                } else if st.desired.active_profile_id.is_empty() {
                    st.desired.active_profile_id = temp_id.clone();
                }
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
            });
            if committed_profile {
                self.publish_profile_applied(temp_id.clone(), rev);
            } else if needs_hw_apply
                && self
                    .reconcile_temp_profile_io_locked(post_io_now_ns, post_io_now_boot, true)
                    .is_err()
            {
                self.mark_reconcile_partial_degraded();
            }
            let data = json!({
                "profile_id": profile_id,
                "effective_profile_id": temp_id,
                "deferred_by_temp_lease": true,
            });
            let post_snap = self.state_store.load();
            if needs_hw_apply && post_snap.applied.mode_reapply_pending {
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

        // No overriding lease: execute single hardware write OUTSIDE dispatch_lock (F-11).
        let cmd = CoreCommand::SetActiveProfile {
            profile_id: profile_id.clone(),
        };
        match port.execute_domain_command(
            &cmd,
            &ctx.auth,
            ctx.session.as_ref(),
            ctx.lease.as_ref(),
            now_ns,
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
                if self.is_outcome_unknown(&err, ctx.prev_unknown_epoch) {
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
