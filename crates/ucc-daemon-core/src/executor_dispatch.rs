// SPDX-License-Identifier: GPL-3.0-or-later
//! Step 6 & 7 command dispatch for [`crate::ActionExecutor`].
//!
//! `dispatch_lock` is acquired ONLY for short in-memory admission/CAS checks and is released
//! BEFORE any blocking `ActionHardwarePort` I/O (`F-11`, `C02`). Domain serialization is
//! provided by `HardwareArbiter` and per-domain I/O locks (`profile_io_lock`,
//! `fan_curves_io_lock`, `display_io_lock`, `misc_io_lock`).

#[path = "executor_leases.rs"]
mod executor_leases;

use std::sync::atomic::Ordering;

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOutcome, ActionPayload, CoreCommand,
    LeaseResource,
};

pub(crate) use self::executor_leases::DispatchContext;
use crate::executor::ActionExecutor;
use crate::executor_helpers::{
    effective_temp_or_base, hardware_unavailable_error, is_profile_mutation,
    journal_recovery_blocked_error, lease_temp_profile_id, stale_rev_outcome, unbound_hw_error,
    ActionDispatchScope, DispatchInFlightGuard, DEGRADED_TEMP_PROFILE,
};
use crate::state::Observation;

impl ActionExecutor {
    pub(crate) fn dispatch_command(
        &self,
        env: ActionEnvelope,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        // Short in-memory admission & atomic CAS/non-CAS barrier reservation under dispatch_lock,
        // released BEFORE hardware I/O (F-11, R5-4, R3-02).
        let (now_ns, reserved_cas) = {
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
                    if exp < snap.published_revision {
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
                        in_flight.pending_cas = in_flight.pending_cas.saturating_add(1);
                        let (mut next_guard, wait_res) = self
                            .dispatch_cv
                            .wait_timeout(in_flight, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        next_guard.pending_cas = next_guard.pending_cas.saturating_sub(1);
                        next_guard.waiters = next_guard.waiters.saturating_sub(1);
                        in_flight = next_guard;
                        if wait_res.timed_out() && in_flight.active_non_cas > 0 {
                            if in_flight.pending_cas == 0 && in_flight.active_cas_rev.is_none() {
                                self.dispatch_cv.notify_all();
                            }
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting for in-flight mutations before CAS",
                            ));
                        }
                        if in_flight.pending_cas == 0 && in_flight.active_cas_rev.is_none() {
                            self.dispatch_cv.notify_all();
                        }
                        continue;
                    }
                    if snap.published_revision != exp {
                        return stale_rev_outcome(exp, snap.published_revision);
                    }
                    let now_ns = self.clock.awake_now().as_nanos();
                    in_flight.active_cas_rev = Some(exp);
                    break (now_ns, Some(exp));
                } else {
                    if in_flight.active_cas_rev.is_some() || in_flight.pending_cas > 0 {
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
                        if wait_res.timed_out()
                            && (in_flight.active_cas_rev.is_some() || in_flight.pending_cas > 0)
                        {
                            return ActionOutcome::Rejected(ActionError::retryable(
                                ActionErrorCode::DeadlineExceeded,
                                "action deadline expired while waiting for in-flight CAS operation",
                            ));
                        }
                        continue;
                    }
                    let now_ns = self.clock.awake_now().as_nanos();
                    in_flight.active_non_cas = in_flight.active_non_cas.saturating_add(1);
                    break (now_ns, None);
                }
            }
        };
        let _dispatch_guard = DispatchInFlightGuard {
            exec: self,
            reserved_cas,
        };
        let _dispatch_scope = ActionDispatchScope::enter();
        let ctx = DispatchContext {
            correlation_id: env.correlation_id,
            action_id: env.request.id.as_str().to_owned(),
            origin: env.origin,
            auth: env.auth,
            session: env.session,
            lease: env.request.lease,
        };

        let read_only_preview_exempt = env.request.payload.is_read_only_preview_exempt();
        match env.request.payload {
            ActionPayload::Core(cmd @ CoreCommand::SetSensorDataCollectionStatus { enabled }) => {
                let Some(port) = self.hardware_port.as_ref() else {
                    return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
                };
                let _misc_io = self.misc_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rej) =
                    self.check_post_lock_gates(deadline_awake_ns, false, read_only_preview_exempt)
                {
                    return rej;
                }
                let prev_unknown = self.snapshot_unknown_cursor();
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    if self.is_outcome_unknown(&err, prev_unknown) {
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
                let _misc_io = self.misc_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rej) =
                    self.check_post_lock_gates(deadline_awake_ns, false, read_only_preview_exempt)
                {
                    return rej;
                }
                let cmd = CoreCommand::SetModeButtonAction {
                    action: action.clone(),
                };
                let prev_unknown = self.snapshot_unknown_cursor();
                if let Err(err) = port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    if self.is_outcome_unknown(&err, prev_unknown) {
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
                let _display_io = self
                    .display_io_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(rej) =
                    self.check_post_lock_gates(deadline_awake_ns, false, read_only_preview_exempt)
                {
                    return rej;
                }
                let prev_unknown = self.snapshot_unknown_cursor();
                if let Err(err) = port.set_display_brightness(percent) {
                    if self.is_outcome_unknown(&err, prev_unknown) {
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
                let _misc_io = self.misc_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rej) =
                    self.check_post_lock_gates(deadline_awake_ns, false, read_only_preview_exempt)
                {
                    return rej;
                }
                let prev_unknown = self.snapshot_unknown_cursor();
                if let Err(err) = port.set_webcam(enabled) {
                    if self.is_outcome_unknown(&err, prev_unknown) {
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
                let _misc_io = self.misc_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(rej) =
                    self.check_post_lock_gates(deadline_awake_ns, false, read_only_preview_exempt)
                {
                    return rej;
                }
                let prev_unknown = self.snapshot_unknown_cursor();
                if let Err(err) = port.set_fn_lock_status(enabled) {
                    if self.is_outcome_unknown(&err, prev_unknown) {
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
                self.dispatch_set_temp_profile(ctx, profile_id, deadline_awake_ns)
            }
            ActionPayload::Core(CoreCommand::ClearTempProfile) => {
                self.dispatch_clear_temp_profile(ctx, deadline_awake_ns)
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
                deadline_awake_ns,
            ),
            ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }) => {
                self.dispatch_release_lease(ctx, lease_id, deadline_awake_ns)
            }
            ActionPayload::Core(CoreCommand::SetActiveProfile { profile_id }) => {
                self.dispatch_set_active_profile(ctx, profile_id, deadline_awake_ns)
            }
            ActionPayload::Core(CoreCommand::ManagePluginReserved { .. }) => {
                ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::UnsupportedInVersion,
                    "ManagePlugins is reserved in v1.1/v1.2",
                ))
            }
            ActionPayload::Core(
                cmd @ (CoreCommand::ApplyFanProfiles { .. } | CoreCommand::RevertFanProfiles),
            ) => self.dispatch_fan_profiles_command(ctx, cmd, deadline_awake_ns),
            ActionPayload::Core(cmd @ CoreCommand::ApplyProfile { .. }) => {
                self.dispatch_apply_profile(ctx, cmd, deadline_awake_ns)
            }
            ActionPayload::Core(
                cmd @ (CoreCommand::AddCustomProfile { .. }
                | CoreCommand::SaveCustomProfile { .. }
                | CoreCommand::UpdateCustomProfile { .. }
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::SetManualPowerMode { .. }
                | CoreCommand::SetStateMap { .. }
                | CoreCommand::SetBatchStateMap { .. }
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
                let pre_rev = self.state_store.load().published_revision;
                let prev_unknown = self.snapshot_unknown_cursor();
                match port.execute_domain_command(
                    &cmd,
                    &ctx.auth,
                    ctx.session.as_ref(),
                    ctx.lease.as_ref(),
                    now_ns,
                ) {
                    Ok(data) => {
                        let cur_rev = self.state_store.load().published_revision;
                        let rev = if cur_rev == pre_rev {
                            let commit_ns = self.clock.awake_now().as_nanos();
                            let (committed_rev, _) = self.state_store.commit_transition(|st| {
                                match &cmd {
                                    CoreCommand::AddCustomProfile { .. }
                                    | CoreCommand::SaveCustomProfile { .. }
                                    | CoreCommand::UpdateCustomProfile { .. }
                                    | CoreCommand::DeleteCustomProfile { .. } => {
                                        st.desired.revisions.profile_gen =
                                            st.desired.revisions.profile_gen.saturating_add(1);
                                    }
                                    CoreCommand::SetManualPowerMode { .. }
                                    | CoreCommand::SetStateMap { .. }
                                    | CoreCommand::SetBatchStateMap { .. }
                                    | CoreCommand::SetPowerDeviceSettings { .. }
                                    | CoreCommand::RegisterPowerRequest { .. }
                                    | CoreCommand::UnregisterPowerRequest { .. } => {
                                        st.desired.revisions.power_devices_gen = st
                                            .desired
                                            .revisions
                                            .power_devices_gen
                                            .saturating_add(1);
                                    }
                                    CoreCommand::SetNvidiaPowerOffset { .. } => {
                                        st.desired.revisions.gpu_ctgp_gen =
                                            st.desired.revisions.gpu_ctgp_gen.saturating_add(1);
                                    }
                                    CoreCommand::SetMuxBootMode { .. } => {
                                        st.desired.revisions.display_gen =
                                            st.desired.revisions.display_gen.saturating_add(1);
                                    }
                                    CoreCommand::SetChargeThresholds { .. }
                                    | CoreCommand::SetChargeProfile { .. } => {
                                        st.desired.revisions.charging_gen =
                                            st.desired.revisions.charging_gen.saturating_add(1);
                                    }
                                    CoreCommand::SetKeyboardBacklightStates { .. }
                                    | CoreCommand::SetLightbarSettings { .. } => {
                                        st.desired.revisions.lighting_gen =
                                            st.desired.revisions.lighting_gen.saturating_add(1);
                                    }
                                    CoreCommand::SetWaterCoolerFanSpeed { .. }
                                    | CoreCommand::SetWaterCoolerPumpVoltage { .. }
                                    | CoreCommand::SetWaterCoolerAutoControl { .. }
                                    | CoreCommand::EnableWaterCooler { .. } => {
                                        st.desired.revisions.cooling_gen =
                                            st.desired.revisions.cooling_gen.saturating_add(1);
                                    }
                                    _ => {}
                                }
                                st.applied.committed_gen =
                                    st.applied.committed_gen.saturating_add(1);
                                st.applied.committed_at_ns =
                                    st.applied.committed_at_ns.max(commit_ns);
                            });
                            committed_rev
                        } else {
                            cur_rev
                        };
                        ActionOutcome::Applied {
                            generation: rev,
                            data,
                        }
                    }
                    Err(err) => {
                        if self.is_outcome_unknown(&err, prev_unknown) {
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
        deadline_awake_ns: Option<u64>,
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
            if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, true, false) {
                return rej;
            }
            let snap = self.state_store.load();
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
            let (pre_switch_applied_fan_key, pre_switch_clear_epoch) = if needs_hw_apply {
                self.applied_temp_fan_snapshot()
            } else {
                (None, 0)
            };
            if needs_hw_apply {
                let prev_unknown = self.snapshot_unknown_cursor();
                if let Err(err) = port.apply_temp_profile(&temp_id) {
                    if self.is_outcome_unknown(&err, prev_unknown) {
                        return ActionOutcome::OutcomeUnknown {
                            correlation_id: ctx.correlation_id,
                        };
                    }
                    let (post_ns, post_boot) =
                        (self.clock.awake_now().as_nanos(), self.clock.boot_now());
                    self.lease_manager.restore_removed_snapshots_at_dual(
                        revoked_profile_bound,
                        Some(post_ns),
                        Some(post_boot),
                    );
                    return ActionOutcome::Rejected(err);
                }
            }
            let prev_unknown_persist = self.snapshot_unknown_cursor();
            if let Err(err) = port.persist_deferred_base_profile(&profile_id) {
                if self.is_outcome_unknown(&err, prev_unknown_persist) {
                    if needs_hw_apply {
                        let post_ns = self.clock.awake_now().as_nanos();
                        let (rev, _) = self.state_store.commit_transition(|st| {
                            st.desired.active_profile_id = temp_id.clone();
                            st.desired.revisions.profile_gen =
                                st.desired.revisions.profile_gen.saturating_add(1);
                            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                            st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_ns);
                        });
                        self.publish_profile_applied(temp_id.clone(), rev);
                        drop(_profile_io);
                        let _ = self.reconcile_temp_fan_after_profile_switch(
                            pre_switch_applied_fan_key,
                            pre_switch_clear_epoch,
                            None,
                        );
                    }
                    return ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    };
                }
                if !needs_hw_apply {
                    let (post_ns, post_boot) =
                        (self.clock.awake_now().as_nanos(), self.clock.boot_now());
                    self.lease_manager.restore_removed_snapshots_at_dual(
                        revoked_profile_bound,
                        Some(post_ns),
                        Some(post_boot),
                    );
                    return ActionOutcome::Rejected(err);
                }
                let (post_ns, post_boot) =
                    (self.clock.awake_now().as_nanos(), self.clock.boot_now());
                let mut committed_temp = false;
                let (rev, _) = self.state_store.commit_transition(|st| {
                    let post_eff = self.lease_manager.effective_lease_dual(
                        &LeaseResource::TempProfile,
                        post_ns,
                        post_boot,
                    );
                    let matches_target =
                        effective_temp_or_base(post_eff.as_ref(), &st.desired.base_profile_id)
                            == temp_id;
                    st.desired.active_profile_id = temp_id.clone();
                    if matches_target {
                        st.desired.revisions.profile_gen =
                            st.desired.revisions.profile_gen.saturating_add(1);
                        self.degraded_resources
                            .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
                        committed_temp = true;
                    }
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_ns);
                });
                if committed_temp {
                    self.publish_profile_applied(temp_id.clone(), rev);
                } else {
                    let _ = self.reconcile_temp_profile_io_locked(
                        post_ns,
                        post_boot,
                        true,
                        None,
                        Some(temp_id.clone()),
                        None,
                    );
                }
                let (rev, _) = self.state_store.commit_transition(|st| {
                    if *st.transition_status != crate::state::TransitionStatus::Unknown {
                        *st.transition_status = crate::state::TransitionStatus::PartialDegraded;
                    }
                });
                self.event_bus.notify_stream(rev);
                drop(_profile_io);
                let _ = self.reconcile_temp_fan_after_profile_switch(
                    pre_switch_applied_fan_key,
                    pre_switch_clear_epoch,
                    None,
                );
                let post_snap = self.state_store.load();
                return ActionOutcome::PartiallyApplied {
                    details: json!({
                        "generation": post_snap.published_revision,
                        "active_profile_id": post_snap.desired.active_profile_id,
                        "persist_error": err.message,
                        "transition_status": post_snap.transition_status.as_str(),
                    }),
                };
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
                        self.degraded_resources
                            .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
                        self.maybe_mark_converged(st, false);
                        committed_profile = true;
                    }
                } else if st.desired.active_profile_id.is_empty() {
                    st.desired.active_profile_id = temp_id.clone();
                }
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
            });
            let mut reconcile_failed = false;
            if committed_profile {
                self.publish_profile_applied(temp_id.clone(), rev);
            } else if needs_hw_apply {
                match self.reconcile_temp_profile_io_locked(
                    post_io_now_ns,
                    post_io_now_boot,
                    true,
                    Some(false),
                    Some(temp_id.clone()),
                    None,
                ) {
                    Err(_) => {
                        reconcile_failed = true;
                    }
                    Ok(rec_out) if rec_out.degraded => reconcile_failed = true,
                    Ok(_) => {}
                }
            }
            drop(_profile_io);
            let fan_reconcile_degraded = if needs_hw_apply {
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
            let (final_rev, final_effective_id) = if !committed_profile && needs_hw_apply {
                (
                    post_snap.published_revision,
                    post_snap.desired.active_profile_id.clone(),
                )
            } else if needs_hw_apply {
                (post_snap.published_revision, temp_id)
            } else {
                (rev, temp_id)
            };
            let data = json!({
                "profile_id": profile_id,
                "effective_profile_id": final_effective_id,
                "deferred_by_temp_lease": true,
            });
            let partial_degraded = (!committed_profile && needs_hw_apply && reconcile_failed)
                || fan_reconcile_degraded;
            return if needs_hw_apply {
                self.profile_switch_outcome(final_rev, data, partial_degraded)
            } else {
                ActionOutcome::Applied {
                    generation: final_rev,
                    data,
                }
            };
        }

        // No overriding lease: execute single hardware write OUTSIDE dispatch_lock (F-11).
        let cmd = CoreCommand::SetActiveProfile {
            profile_id: profile_id.clone(),
        };
        let (pre_switch_applied_fan_key, pre_switch_clear_epoch) = self.applied_temp_fan_snapshot();
        let prev_unknown = self.snapshot_unknown_cursor();
        match port.execute_domain_command(
            &cmd,
            &ctx.auth,
            ctx.session.as_ref(),
            ctx.lease.as_ref(),
            now_ns,
        ) {
            Ok(data) => {
                self.set_base_profile_id_inner(profile_id);
                drop(_profile_io);
                let fan_reconcile_degraded = self
                    .reconcile_temp_fan_after_profile_switch(
                        pre_switch_applied_fan_key,
                        pre_switch_clear_epoch,
                        Some(false),
                    )
                    .degraded;
                let rev = self.state_store.load().published_revision;
                self.profile_switch_outcome(rev, data, fan_reconcile_degraded)
            }
            Err(err) => {
                if self.is_outcome_unknown(&err, prev_unknown) {
                    ActionOutcome::OutcomeUnknown {
                        correlation_id: ctx.correlation_id,
                    }
                } else {
                    let (post_ns, post_boot) =
                        (self.clock.awake_now().as_nanos(), self.clock.boot_now());
                    self.lease_manager.restore_removed_snapshots_at_dual(
                        revoked_profile_bound,
                        Some(post_ns),
                        Some(post_boot),
                    );
                    ActionOutcome::Rejected(err)
                }
            }
        }
    }
}
