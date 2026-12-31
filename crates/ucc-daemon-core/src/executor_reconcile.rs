// SPDX-License-Identifier: GPL-3.0-or-later
//! TempProfile and TempFanCurves cross-domain reconciliation helpers for `ActionExecutor`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use ucc_contracts::{
    validate_pump_voltage_code, ActionError, ActionErrorCode, ActionOutcome, CoreCommand,
    LeaseResource,
};
use ucc_core::clock::BootTimestamp;

use crate::executor::ActionExecutor;
use crate::executor_dispatch::DispatchContext;
use crate::executor_helpers::{
    effective_temp_or_base, hardware_unavailable_error, journal_recovery_blocked_error,
    lease_temp_profile_id, temp_fan_lease_key, unbound_hw_error, FanReconcileOutcome,
    ReconcileProfileOutcome, DEGRADED_TEMP_FAN_CURVES, DEGRADED_TEMP_PROFILE,
};
use crate::state::{ThermalSafetyState, TransitionStatus};

impl ActionExecutor {
    fn commit_reconcile_profile_degraded(&self, applied_any: bool, now_ns: u64) {
        self.degraded_resources
            .fetch_or(DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
        if !applied_any {
            self.mark_reconcile_partial_degraded();
            return;
        }
        let mut active_id = String::new();
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.mark_reconcile_partial_degraded();
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
            active_id = st.desired.active_profile_id.clone();
        });
        self.publish_profile_applied(active_id, rev);
    }

    /// Reconciles `TempProfile` hardware + `StateStore` state under per-domain
    /// `profile_io_lock` WITHOUT holding `dispatch_lock` across blocking I/O (`R5-5`, `F-11`).
    pub(crate) fn reconcile_temp_profile_io_locked(
        &self,
        mut now_ns: u64,
        mut now_boot: BootTimestamp,
        degrade_on_error: bool,
        converge: Option<bool>,
        pre_applied: Option<String>,
        mut switched: Option<&mut bool>,
    ) -> Result<ReconcileProfileOutcome, ActionError> {
        const MAX_PASSES: usize = 8;
        let mut applied_any: Option<String> = pre_applied;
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
                    self.commit_reconcile_profile_degraded(true, now_ns);
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(ReconcileProfileOutcome {
                            applied: applied_any,
                            degraded: true,
                        })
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
                drop(snap);
                self.degraded_resources
                    .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
                if let Some(applied_id) = applied_any.clone() {
                    let (rev, _) = self.state_store.commit_transition(|st| {
                        st.desired.revisions.profile_gen =
                            st.desired.revisions.profile_gen.saturating_add(1);
                        if let Some(allow_clear_degraded) = converge {
                            self.maybe_mark_converged(st, allow_clear_degraded);
                        }
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                    });
                    self.publish_profile_applied(applied_id, rev);
                }
                return Ok(ReconcileProfileOutcome {
                    applied: applied_any,
                    degraded: false,
                });
            }
            let target_profile = target_profile.to_owned();
            drop(snap);

            let Some(port) = self.hardware_port.as_ref() else {
                let err = ActionError::non_retryable(
                    ActionErrorCode::CapabilityUnavailable,
                    "ActionHardwarePort is not bound on ActionExecutor",
                );
                if applied_any.is_some() {
                    self.commit_reconcile_profile_degraded(true, now_ns);
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(ReconcileProfileOutcome {
                            applied: applied_any,
                            degraded: true,
                        })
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
                    self.commit_reconcile_profile_degraded(applied_any.is_some(), now_ns);
                }
                return if applied_any.is_some() && !degrade_on_error {
                    Ok(ReconcileProfileOutcome {
                        applied: applied_any,
                        degraded: true,
                    })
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
                    self.degraded_resources
                        .fetch_and(!DEGRADED_TEMP_PROFILE, Ordering::AcqRel);
                    if let Some(allow_clear_degraded) = converge {
                        self.maybe_mark_converged(st, allow_clear_degraded);
                    }
                    committed = true;
                }
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
            });
            if let Some(flag) = switched.as_deref_mut() {
                *flag = true;
            }
            applied_any = Some(target_profile.clone());
            if committed {
                self.publish_profile_applied(target_profile.clone(), rev);
                return Ok(ReconcileProfileOutcome {
                    applied: Some(target_profile),
                    degraded: false,
                });
            }
            now_ns = post_io_now_ns;
            now_boot = post_io_now_boot;
        }
        self.commit_reconcile_profile_degraded(applied_any.is_some(), now_ns);
        Ok(ReconcileProfileOutcome {
            applied: applied_any,
            degraded: true,
        })
    }

    pub(crate) fn try_clear_reconcile_partial_degraded(
        &self,
        start_degrade_epoch: u64,
        was_partial_degraded: bool,
    ) {
        if !was_partial_degraded
            || self.state_store.partial_degraded_epoch() != start_degrade_epoch
            || !self.state_store.is_partial_degraded_by_reconcile()
        {
            return;
        }
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        if let Ok((rev, _, ())) = self.state_store.try_commit_transition_result(None, |st| {
            if *st.transition_status != TransitionStatus::PartialDegraded
                || self.state_store.partial_degraded_epoch() != start_degrade_epoch
                || !self.state_store.is_partial_degraded_by_reconcile()
            {
                return Err(());
            }
            let eff_temp = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
            );
            if effective_temp_or_base(eff_temp.as_ref(), &st.desired.base_profile_id)
                != st.desired.active_profile_id
            {
                return Err(());
            }
            let eff_fan = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                now_ns,
                now_boot,
            );
            if self.applied_temp_fan_key() != temp_fan_lease_key(eff_fan.as_ref()) {
                return Err(());
            }
            self.maybe_mark_converged(st, true);
            if *st.transition_status == TransitionStatus::Converged {
                Ok(())
            } else {
                Err(())
            }
        }) {
            self.event_bus.notify_stream(rev);
        }
    }

    pub(crate) fn reconcile_temp_profile_and_fan_io(
        &self,
        needs_temp: bool,
        needs_fan: bool,
    ) -> (Result<Option<String>, ActionError>, Result<(), ActionError>) {
        let start_degrade_epoch = self.state_store.partial_degraded_epoch();
        let was_partial_degraded =
            self.state_store.load().transition_status == TransitionStatus::PartialDegraded;
        let temp_was_degraded =
            (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_PROFILE) != 0;
        let run_temp = needs_temp || temp_was_degraded;
        let (pre_key, pre_epoch) = if run_temp {
            self.applied_temp_fan_snapshot()
        } else {
            (None, 0)
        };
        let mut profile_switched = false;
        let temp_raw = if run_temp {
            let _profile_io = self
                .profile_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            self.reconcile_temp_profile_io_locked(
                now_ns,
                now_boot,
                true,
                Some(false),
                None,
                Some(&mut profile_switched),
            )
        } else {
            Ok(ReconcileProfileOutcome {
                applied: None,
                degraded: false,
            })
        };
        let profile_degraded = temp_raw.is_err() || matches!(&temp_raw, Ok(r) if r.degraded);
        let temp_res = match temp_raw {
            Ok(r) if r.degraded => Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "TempProfile reconciliation exhausted retry passes",
            )),
            Ok(r) => Ok(r.applied),
            Err(e) => Err(e),
        };
        let mut fan_did_io = false;
        let fan_res = if profile_switched {
            let out = self.reconcile_temp_fan_after_profile_switch(
                pre_key,
                pre_epoch,
                (!profile_degraded).then_some(false),
            );
            if out.degraded {
                Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "post-switch TempFanCurves reconciliation degraded",
                ))
            } else {
                Ok(())
            }
        } else if needs_fan
            || self.needs_temp_fan_curves_reconcile()
            || (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_FAN_CURVES) != 0
        {
            let fan_was_degraded =
                (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_FAN_CURVES) != 0;
            let _fan_io = self
                .fan_curves_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match self.reconcile_temp_fan_curves_io_locked(
                true,
                fan_was_degraded,
                (!profile_degraded).then_some(false),
                false,
            ) {
                Ok(out) if out.degraded => Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "TempFanCurves reconciliation exhausted retry passes",
                )),
                Ok(out) => {
                    fan_did_io = out.did_io;
                    Ok(())
                }
                Err(e) => Err(e),
            }
        } else {
            Ok(())
        };
        if profile_degraded && !profile_switched && fan_did_io {
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            if let Ok((rev, _, ())) = self.state_store.try_commit_transition_result(None, |st| {
                if !matches!(
                    *st.transition_status,
                    TransitionStatus::Converged | TransitionStatus::InProgress
                ) {
                    return Err(());
                }
                let eff_temp = self.lease_manager.effective_lease_dual(
                    &LeaseResource::TempProfile,
                    now_ns,
                    now_boot,
                );
                if effective_temp_or_base(eff_temp.as_ref(), &st.desired.base_profile_id)
                    == st.desired.active_profile_id
                {
                    return Err(());
                }
                st.mark_reconcile_partial_degraded();
                Ok(())
            }) {
                self.event_bus.notify_stream(rev);
            }
        }
        if !profile_degraded && fan_res.is_ok() {
            self.try_clear_reconcile_partial_degraded(start_degrade_epoch, was_partial_degraded);
        }
        (temp_res, fan_res)
    }

    pub(crate) fn reconcile_temp_fan_after_profile_switch(
        &self,
        pre_switch_applied_key: Option<(u64, u64)>,
        pre_switch_clear_epoch: u64,
        converge: Option<bool>,
    ) -> FanReconcileOutcome {
        let _fan_io = self
            .fan_curves_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (revoked_any, has_remaining_fan_lease, post_ns) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let post_ns = self.clock.awake_now().as_nanos();
            let post_boot = self.clock.boot_now();
            let revoked = self.lease_manager.revoke_profile_bound_with_snapshots_dual(
                &LeaseResource::TempFanCurves,
                post_ns,
                post_boot,
            );
            let remaining = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                post_ns,
                post_boot,
            );
            (!revoked.is_empty(), remaining.is_some(), post_ns)
        };
        let (current_applied_key, current_clear_epoch) = self.applied_temp_fan_snapshot();
        let concurrent_fan_write = current_applied_key.is_some()
            && (current_applied_key != pre_switch_applied_key
                || current_clear_epoch != pre_switch_clear_epoch);
        if !concurrent_fan_write {
            self.clear_applied_temp_fan_lease();
        }
        let cooling_gen_before = self.state_store.load().desired.revisions.cooling_gen;
        let out = if has_remaining_fan_lease || concurrent_fan_write {
            match self.reconcile_temp_fan_curves_io_locked(
                true,
                concurrent_fan_write,
                converge,
                true,
            ) {
                Ok(out) => out,
                Err(_) => FanReconcileOutcome {
                    degraded: true,
                    did_io: false,
                },
            }
        } else {
            FanReconcileOutcome {
                degraded: false,
                did_io: false,
            }
        };
        if !out.degraded
            && (revoked_any || (!concurrent_fan_write && current_applied_key.is_some()))
            && self.state_store.load().desired.revisions.cooling_gen == cooling_gen_before
        {
            let (rev, _) = self.state_store.commit_transition(|st| {
                st.desired.revisions.cooling_gen =
                    st.desired.revisions.cooling_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_ns);
            });
            self.event_bus.notify_stream(rev);
        }
        out
    }

    /// Clears the cached applied `TempFanCurves` lease key when external hardware paths
    /// (suspend, profile switch, or legacy `RevertFanProfiles`) clear temporary fan curves directly.
    pub fn clear_applied_temp_fan_lease(&self) {
        let mut guard = self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.0 = None;
        guard.1 = guard.1.wrapping_add(1);
    }

    pub(crate) fn applied_temp_fan_snapshot(&self) -> (Option<(u64, u64)>, u64) {
        *self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns `true` when `TempFanCurves` hardware state differs from the currently effective
    /// `TempFanCurves` lease (after pruning expired leases at the current dual clock).
    #[must_use]
    pub fn needs_temp_fan_curves_reconcile(&self) -> bool {
        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        self.needs_temp_fan_reconcile(false, now_ns, now_boot)
    }

    /// Reconciles `TempFanCurves` hardware state against the currently effective lease without
    /// touching `TempProfile` state (for callers like `uccd` that reconcile `TempProfile` through
    /// a dedicated two-phase transaction path).
    pub fn reconcile_temp_fan_curves_only(&self) -> Result<(), ActionError> {
        let _in_flight = self.enter_non_cas_in_flight();
        let start_degrade_epoch = self.state_store.partial_degraded_epoch();
        let was_partial_degraded =
            self.state_store.load().transition_status == TransitionStatus::PartialDegraded;
        let (needs_fan, fan_was_degraded) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let fan_was_degraded =
                (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_FAN_CURVES) != 0;
            let needs_fan = self.needs_temp_fan_reconcile(false, now_ns, now_boot);
            (needs_fan, fan_was_degraded)
        };
        if !needs_fan && !fan_was_degraded {
            self.try_clear_reconcile_partial_degraded(start_degrade_epoch, was_partial_degraded);
            return Ok(());
        }
        let _did_io = self.reconcile_temp_fan_curves_io_with_flag(true, fan_was_degraded)?;
        self.try_clear_reconcile_partial_degraded(start_degrade_epoch, was_partial_degraded);
        Ok(())
    }

    /// Reconciles `TempProfile` hardware + `StateStore` state under per-domain `profile_io_lock`
    /// WITHOUT holding `dispatch_lock` across blocking hardware I/O (`F-11`, `R5-3`).
    pub(crate) fn mark_reconcile_partial_degraded(&self) {
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.mark_reconcile_partial_degraded();
        });
        self.event_bus.notify_stream(rev);
    }

    pub(crate) fn dispatch_domain_command(
        &self,
        ctx: DispatchContext,
        cmd: CoreCommand,
        deadline_awake_ns: Option<u64>,
        _now_ns: u64,
    ) -> ActionOutcome {
        let Some(port) = self.hardware_port.as_ref() else {
            return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
        };
        if let CoreCommand::SetWaterCoolerPumpVoltage { voltage_code } = &cmd {
            if let Err(msg) = validate_pump_voltage_code(*voltage_code) {
                return ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    msg,
                ));
            }
        }
        let is_manual_wc_cmd = matches!(
            cmd,
            CoreCommand::SetWaterCoolerPumpVoltage { .. }
                | CoreCommand::SetWaterCoolerFanSpeed { .. }
                | CoreCommand::SetWaterCoolerAutoControl { enabled: false }
                | CoreCommand::EnableWaterCooler { .. }
        );
        let is_profile_cmd = matches!(
            cmd,
            CoreCommand::AddCustomProfile { .. }
                | CoreCommand::SaveCustomProfile { .. }
                | CoreCommand::UpdateCustomProfile { .. }
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::SetStateMap { .. }
                | CoreCommand::SetBatchStateMap { .. }
        );
        let is_display_cmd = matches!(cmd, CoreCommand::SetMuxBootMode { .. });
        let _io_guard = if is_profile_cmd {
            self.profile_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        } else if is_display_cmd {
            self.display_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        } else {
            self.misc_io_lock.lock().unwrap_or_else(|e| e.into_inner())
        };
        {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, is_profile_cmd, false)
            {
                return rej;
            }
            if is_manual_wc_cmd {
                let safety = self.state_store.load().observed.thermal_safety;
                if matches!(
                    safety,
                    ThermalSafetyState::Emergency | ThermalSafetyState::SensorInvalid
                ) {
                    return ActionOutcome::Rejected(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        format!(
                            "manual water cooler command blocked by Safety Plane (thermal_safety={})",
                            safety.as_str()
                        ),
                    ));
                }
            }
        }
        let prev_unknown = self.snapshot_unknown_cursor();
        let exec_now_ns = self.clock.awake_now().as_nanos();
        match port.execute_domain_command(
            &cmd,
            &ctx.auth,
            ctx.session.as_ref(),
            ctx.lease.as_ref(),
            exec_now_ns,
        ) {
            Ok(data) => {
                let commit_ns = self.clock.awake_now().as_nanos();
                let (rev, _) = self.state_store.commit_transition(|st| {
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
                            st.desired.revisions.power_devices_gen =
                                st.desired.revisions.power_devices_gen.saturating_add(1);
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
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(commit_ns);
                });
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

pub(crate) struct IdemGuard<'a> {
    pub(crate) exec: &'a ActionExecutor,
    pub(crate) principal: Arc<str>,
    pub(crate) key: Arc<str>,
    pub(crate) correlation_id: u64,
    pub(crate) armed: bool,
}

impl Drop for IdemGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let (persist_err, notify) = {
                let mut cache = self
                    .exec
                    .idempotency
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let res = cache.abort_in_flight(&self.principal, &self.key);
                let is_err = res.is_err();
                if is_err {
                    cache.promote_in_flight_to_pinned_unknown(
                        &self.principal,
                        &self.key,
                        self.correlation_id,
                    );
                }
                (is_err, cache.has_waiters())
            };
            if persist_err {
                let _dispatch_scope = crate::executor_helpers::ActionDispatchScope::enter();
                let (rev, _) = self.exec.state_store.commit_transition(|st| {
                    st.applied.durability_unknown = true;
                    st.mark_unknown_outcome();
                });
                self.exec.event_bus.notify_stream(rev);
            }
            if notify {
                self.exec.idempotency_cv.notify_all();
            }
        }
    }
}
