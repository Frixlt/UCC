// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure helper predicates and error mappers for [`crate::ActionExecutor`].

use std::sync::atomic::Ordering;

use serde_json::Value;
use ucc_contracts::{
    ActionError, ActionErrorCode, ActionOutcome, ActionPayload, AuthContext, CallerPrincipal,
    CoreCommand, LeaseHandle, LeaseResource, LifecycleState, OwnershipState, PrivilegeLevel,
    TrustZone,
};
use ucc_core::clock::BootTimestamp;

use crate::executor::ActionExecutor;
use crate::executor_dispatch::DispatchContext;
use crate::lease::LeaseError;
use crate::state::{HardwareHealth, TransitionStatus};

pub(crate) fn lease_temp_profile_id(lease: Option<&ucc_contracts::LeaseHandle>) -> Option<&str> {
    lease.and_then(|h| {
        h.payload
            .get("profile_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    })
}

pub(crate) fn effective_temp_or_base<'a>(
    lease: Option<&'a LeaseHandle>,
    base_profile_id: &'a str,
) -> &'a str {
    lease_temp_profile_id(lease).unwrap_or(base_profile_id)
}

/// Per-resource degradation bit for `TempProfile` reconciliation (`UCC-12`).
pub(crate) const DEGRADED_TEMP_PROFILE: u8 = 1 << 0;
/// Per-resource degradation bit for `TempFanCurves` reconciliation (`UCC-12`).
pub(crate) const DEGRADED_TEMP_FAN_CURVES: u8 = 1 << 1;

#[derive(Debug, Clone)]
pub(crate) struct ReconcileProfileOutcome {
    pub(crate) applied: Option<String>,
    pub(crate) degraded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FanReconcileOutcome {
    pub(crate) degraded: bool,
    pub(crate) did_io: bool,
}

impl ActionExecutor {
    pub(crate) fn maybe_mark_converged(
        &self,
        st: &mut crate::state::StateTransition<'_>,
        allow_clear_degraded: bool,
    ) {
        let arbiter_unhealthy = crate::HardwareDomain::ALL.iter().any(|&d| {
            matches!(
                self.arbiter.domain_health(d),
                HardwareHealth::Degraded | HardwareHealth::Poisoned
            )
        });
        let any_resource_degraded = self.degraded_resources.load(Ordering::Acquire) != 0;
        if st.observed.lifecycle == LifecycleState::Running
            && !st.applied.startup_degraded
            && (allow_clear_degraded || *st.transition_status != TransitionStatus::PartialDegraded)
            && !any_resource_degraded
            && !st.applied.mode_reapply_pending
            && !st.applied.durability_unknown
            && !st.has_latched_unknown()
            && !arbiter_unhealthy
            && !st
                .observed
                .domain_health
                .values()
                .any(|h| matches!(h, HardwareHealth::Degraded | HardwareHealth::Poisoned))
            && !matches!(
                st.observed.thermal_safety,
                crate::ThermalSafetyState::Emergency | crate::ThermalSafetyState::SensorInvalid
            )
        {
            *st.transition_status = TransitionStatus::Converged;
        }
    }
}

pub(crate) fn temp_fan_lease_key(lease: Option<&LeaseHandle>) -> Option<(u64, u64)> {
    lease.map(|h| (h.lease_id, h.acquired_seq))
}

pub(crate) fn fan_profiles_json_from_lease(lease: &LeaseHandle) -> String {
    if let Some(raw) = lease
        .payload
        .get("fan_profiles_json")
        .and_then(Value::as_str)
    {
        return raw.to_owned();
    }
    serde_json::to_string(&lease.payload).unwrap_or_else(|_| "{}".to_owned())
}

pub(crate) fn effective_domain_health(
    observed: HardwareHealth,
    worker: HardwareHealth,
) -> HardwareHealth {
    match worker {
        HardwareHealth::Poisoned => HardwareHealth::Poisoned,
        HardwareHealth::Degraded
            if matches!(
                observed,
                HardwareHealth::Healthy | HardwareHealth::Unknown | HardwareHealth::Recovering
            ) =>
        {
            HardwareHealth::Degraded
        }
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
            | CoreCommand::SetStateMap { .. }
            | CoreCommand::SetBatchStateMap { .. }
            | CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                ..
            }
    )
}

pub(crate) fn is_state_blocked(lifecycle: LifecycleState, ownership: OwnershipState) -> bool {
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

pub(crate) fn unbound_hw_error(action_id: &str) -> ActionError {
    ActionError::non_retryable(
        ActionErrorCode::CapabilityUnavailable,
        format!("action '{action_id}' requires hardware controller binding in facade"),
    )
}

pub(crate) fn hardware_unavailable_error() -> ActionError {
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

pub(crate) fn stale_rev_outcome(expected: u64, actual: u64) -> ActionOutcome {
    ActionOutcome::Rejected(ActionError::retryable(
        ActionErrorCode::StaleRevision,
        format!("stale revision: expected {expected}, actual {actual}"),
    ))
}

pub(crate) fn map_lease_error(err: LeaseError) -> ActionError {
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

pub(crate) struct DispatchInFlightGuard<'a> {
    pub(crate) exec: &'a ActionExecutor,
    pub(crate) reserved_cas: Option<u64>,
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
    /// Re-verifies deadline, read-only preview, execution block, and (optionally)
    /// `durability_unknown` after acquiring a per-domain I/O lock to prevent TOCTOU bypass (`W10-02`).
    pub(crate) fn check_post_lock_gates(
        &self,
        deadline_awake_ns: Option<u64>,
        check_durability_unknown: bool,
        read_only_preview_exempt: bool,
    ) -> Option<ActionOutcome> {
        if let Err(err) = self.check_deadline(deadline_awake_ns, "start") {
            return Some(ActionOutcome::Rejected(err));
        }
        if self
            .read_only_preview
            .load(std::sync::atomic::Ordering::Acquire)
            && !read_only_preview_exempt
        {
            return Some(ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::ReadOnlyPreview,
                "mutations are blocked in ReadOnlyPreview mode",
            )));
        }
        let snap = self.state_store.load();
        if self.is_exec_blocked(&snap) {
            return Some(ActionOutcome::Rejected(hardware_unavailable_error()));
        }
        if check_durability_unknown && snap.applied.durability_unknown {
            return Some(ActionOutcome::Rejected(journal_recovery_blocked_error()));
        }
        None
    }

    /// Captures thread-local and cross-thread unknown-outcome epochs right before hardware I/O (`W3-01`).
    #[inline]
    pub(crate) fn snapshot_unknown_cursor(&self) -> (u64, u64) {
        (
            crate::state::thread_unknown_outcome_epoch(),
            self.state_store.external_unknown_outcome_epoch(),
        )
    }

    /// Checks whether a hardware I/O error corresponds to an ambiguous/unknown outcome (`R5-1`, `W2-02`, `W3-01`).
    ///
    /// Prefers explicit classification from [`ActionHardwarePort::classify_outcome_unknown`] when
    /// provided (`Some(is_unknown)`), falling back to the legacy epoch-cursor heuristic only when
    /// the port returns `None`.
    #[inline]
    pub(crate) fn is_outcome_unknown(&self, err: &ActionError, prev_cursor: (u64, u64)) -> bool {
        if let Some(explicit) = self
            .hardware_port
            .as_ref()
            .and_then(|port| port.classify_outcome_unknown(err))
        {
            return is_ambiguous_io_error(err) && explicit;
        }
        is_ambiguous_io_error(err)
            && (crate::state::thread_unknown_outcome_epoch() != prev_cursor.0
                || self.state_store.external_unknown_outcome_epoch() != prev_cursor.1)
    }

    /// Enters the non-CAS in-flight barrier, waiting while any CAS operation is active (`W2-03`).
    /// Must NOT be called while already holding a `DispatchInFlightGuard` or `dispatch_lock`.
    pub(crate) fn enter_non_cas_in_flight(&self) -> DispatchInFlightGuard<'_> {
        let mut in_flight = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
        while in_flight.active_cas_rev.is_some() || in_flight.pending_cas > 0 {
            in_flight.waiters = in_flight.waiters.saturating_add(1);
            let mut next_guard = self
                .dispatch_cv
                .wait(in_flight)
                .unwrap_or_else(|e| e.into_inner());
            next_guard.waiters = next_guard.waiters.saturating_sub(1);
            in_flight = next_guard;
        }
        in_flight.active_non_cas = in_flight.active_non_cas.saturating_add(1);
        drop(in_flight);
        DispatchInFlightGuard {
            exec: self,
            reserved_cas: None,
        }
    }

    /// Returns the `(lease_id, acquired_seq)` of the `TempFanCurves` lease last applied to
    /// hardware, or `None` when hardware is reverted/unmodified (`W4-03`).
    #[inline]
    pub(crate) fn applied_temp_fan_key(&self) -> Option<(u64, u64)> {
        self.applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    #[inline]
    pub(crate) fn applied_temp_fan_clear_epoch(&self) -> u64 {
        self.applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
    }

    /// Records the `(lease_id, acquired_seq)` of the `TempFanCurves` lease actually applied to
    /// hardware after successful `ApplyFanProfiles` (`Some`) or `RevertFanProfiles` (`None`) (`W4-03`).
    /// Returns `false` if an external `clear_applied_temp_fan_lease()` advanced the clear epoch
    /// while hardware I/O was in flight, preventing a lost-clear race.
    #[inline]
    pub(crate) fn set_applied_temp_fan_key_if_epoch(
        &self,
        key: Option<(u64, u64)>,
        expected_epoch: u64,
    ) -> bool {
        let mut guard = self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if key.is_none() {
            guard.0 = None;
            return true;
        }
        if guard.1 != expected_epoch {
            return false;
        }
        guard.0 = key;
        true
    }

    /// Determines whether `TempProfile` hardware/desired state must be reconciled, catching both
    /// explicit expiry/revocation and silent pruning or prior transient I/O errors (`W5-06`).
    pub(crate) fn needs_temp_profile_reconcile(
        &self,
        temp_changed: bool,
        now_ns: u64,
        now_boot: BootTimestamp,
    ) -> bool {
        if temp_changed
            || (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_PROFILE) != 0
        {
            return true;
        }
        let snap = self.state_store.load();
        let active_temp =
            self.lease_manager
                .effective_lease_dual(&LeaseResource::TempProfile, now_ns, now_boot);
        let expected = effective_temp_or_base(active_temp.as_ref(), &snap.desired.base_profile_id);
        (!expected.is_empty() && snap.desired.active_profile_id != expected)
            || (active_temp.is_none()
                && snap.desired.base_profile_id.is_empty()
                && !snap.desired.active_profile_id.is_empty())
    }

    /// Determines whether `TempFanCurves` hardware state must be reconciled, catching both
    /// explicit expiry/revocation and silent pruning or prior transient I/O errors (`W4-03`).
    pub(crate) fn needs_temp_fan_reconcile(
        &self,
        fan_changed: bool,
        now_ns: u64,
        now_boot: BootTimestamp,
    ) -> bool {
        if fan_changed
            || (self.degraded_resources.load(Ordering::Acquire) & DEGRADED_TEMP_FAN_CURVES) != 0
        {
            return true;
        }
        let current_eff = self.lease_manager.effective_lease_dual(
            &LeaseResource::TempFanCurves,
            now_ns,
            now_boot,
        );
        self.applied_temp_fan_key() != temp_fan_lease_key(current_eff.as_ref())
    }

    pub(crate) fn reconcile_temp_fan_curves_io_with_flag(
        &self,
        degrade_on_error: bool,
        force_io: bool,
    ) -> Result<bool, ActionError> {
        let _fan_io = self
            .fan_curves_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let out = self.reconcile_temp_fan_curves_io_locked(
            degrade_on_error,
            force_io,
            Some(false),
            false,
        )?;
        if out.degraded {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "TempFanCurves reconciliation exhausted retry passes",
            ));
        }
        Ok(out.did_io)
    }

    fn commit_reconcile_fan_degraded(&self, applied_any: bool, now_ns: u64) {
        self.degraded_resources
            .fetch_or(DEGRADED_TEMP_FAN_CURVES, Ordering::AcqRel);
        if !applied_any {
            self.mark_reconcile_partial_degraded();
            return;
        }
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.mark_reconcile_partial_degraded();
            st.desired.revisions.cooling_gen = st.desired.revisions.cooling_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
        });
        self.event_bus.notify_stream(rev);
    }

    /// Reconciles `TempFanCurves` under `fan_curves_io_lock`, reporting `degraded` and `did_io`.
    pub(crate) fn reconcile_temp_fan_curves_io_locked(
        &self,
        degrade_on_error: bool,
        mut force_io: bool,
        converge: Option<bool>,
        had_prior_io: bool,
    ) -> Result<FanReconcileOutcome, ActionError> {
        const MAX_PASSES: usize = 8;
        let mut cur_now_ns = self.clock.awake_now().as_nanos();
        let mut cur_now_boot = self.clock.boot_now();
        let mut applied_any = false;

        for _ in 0..MAX_PASSES {
            let pre_err = if self.read_only_preview.load(Ordering::Acquire) {
                Some(ActionError::non_retryable(
                    ActionErrorCode::ReadOnlyPreview,
                    "TempFanCurves reconciliation blocked in ReadOnlyPreview mode",
                ))
            } else {
                let snap = self.state_store.load();
                if self.is_exec_blocked(&snap) {
                    Some(hardware_unavailable_error())
                } else {
                    None
                }
            };
            if let Some(err) = pre_err {
                if force_io {
                    let eff = self.lease_manager.effective_lease_dual(
                        &LeaseResource::TempFanCurves,
                        cur_now_ns,
                        cur_now_boot,
                    );
                    let tk = temp_fan_lease_key(eff.as_ref());
                    if tk.is_some() && self.applied_temp_fan_key() == tk {
                        self.clear_applied_temp_fan_lease();
                    }
                }
                if applied_any || had_prior_io {
                    self.commit_reconcile_fan_degraded(applied_any, cur_now_ns);
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(FanReconcileOutcome {
                            degraded: true,
                            did_io: applied_any,
                        })
                    };
                }
                return Err(err);
            }

            let next_fan = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                cur_now_ns,
                cur_now_boot,
            );
            let target_key = temp_fan_lease_key(next_fan.as_ref());
            if !force_io && self.applied_temp_fan_key() == target_key {
                self.degraded_resources
                    .fetch_and(!DEGRADED_TEMP_FAN_CURVES, Ordering::AcqRel);
                if applied_any {
                    let (rev, _) = self.state_store.commit_transition(|st| {
                        st.desired.revisions.cooling_gen =
                            st.desired.revisions.cooling_gen.saturating_add(1);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(cur_now_ns);
                        if let Some(allow_clear_degraded) = converge {
                            self.maybe_mark_converged(st, allow_clear_degraded);
                        }
                    });
                    self.event_bus.notify_stream(rev);
                }
                return Ok(FanReconcileOutcome {
                    degraded: false,
                    did_io: applied_any,
                });
            }

            let cmd = if let Some(eff) = next_fan.as_ref() {
                CoreCommand::ApplyFanProfiles {
                    fan_profiles_json: fan_profiles_json_from_lease(eff),
                }
            } else {
                CoreCommand::RevertFanProfiles
            };
            let Some(port) = self.hardware_port.as_ref() else {
                if force_io && target_key.is_some() && self.applied_temp_fan_key() == target_key {
                    self.clear_applied_temp_fan_lease();
                }
                let err = ActionError::non_retryable(
                    ActionErrorCode::CapabilityUnavailable,
                    "ActionHardwarePort is not bound on ActionExecutor",
                );
                if applied_any || had_prior_io {
                    self.commit_reconcile_fan_degraded(applied_any, cur_now_ns);
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(FanReconcileOutcome {
                            degraded: true,
                            did_io: applied_any,
                        })
                    };
                }
                return Err(err);
            };
            let internal_auth = AuthContext {
                principal: CallerPrincipal::internal("lease_reconciler"),
                granted: PrivilegeLevel::ManageHardware,
                trust_zone: TrustZone::Zone1Core,
            };
            let clear_epoch = self.applied_temp_fan_clear_epoch();
            if let Err(err) =
                port.execute_domain_command(&cmd, &internal_auth, None, None, cur_now_ns)
            {
                if force_io && target_key.is_some() && self.applied_temp_fan_key() == target_key {
                    self.clear_applied_temp_fan_lease();
                }
                if degrade_on_error || applied_any || had_prior_io {
                    self.commit_reconcile_fan_degraded(applied_any, cur_now_ns);
                }
                return if applied_any && !degrade_on_error {
                    Ok(FanReconcileOutcome {
                        degraded: true,
                        did_io: true,
                    })
                } else {
                    Err(err)
                };
            }
            let committed_key = self.set_applied_temp_fan_key_if_epoch(target_key, clear_epoch);
            applied_any = true;
            force_io = !committed_key;

            let post_io_now_ns = self.clock.awake_now().as_nanos();
            let post_io_now_boot = self.clock.boot_now();
            let post_eff = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                post_io_now_ns,
                post_io_now_boot,
            );
            if !committed_key || temp_fan_lease_key(post_eff.as_ref()) != target_key {
                cur_now_ns = post_io_now_ns;
                cur_now_boot = post_io_now_boot;
                continue;
            }
            self.degraded_resources
                .fetch_and(!DEGRADED_TEMP_FAN_CURVES, Ordering::AcqRel);
            let (rev, _) = self.state_store.commit_transition(|st| {
                st.desired.revisions.cooling_gen =
                    st.desired.revisions.cooling_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
                if let Some(allow_clear_degraded) = converge {
                    self.maybe_mark_converged(st, allow_clear_degraded);
                }
            });
            self.event_bus.notify_stream(rev);
            return Ok(FanReconcileOutcome {
                degraded: false,
                did_io: true,
            });
        }
        self.commit_reconcile_fan_degraded(applied_any, cur_now_ns);
        Ok(FanReconcileOutcome {
            degraded: true,
            did_io: applied_any,
        })
    }

    pub(crate) fn post_io_reconcile_temp_fan_locked(
        &self,
        target_key: Option<(u64, u64)>,
        committed_key: bool,
    ) -> bool {
        let post_eff = self.lease_manager.effective_lease_dual(
            &LeaseResource::TempFanCurves,
            self.clock.awake_now().as_nanos(),
            self.clock.boot_now(),
        );
        if committed_key
            && temp_fan_lease_key(post_eff.as_ref()) == target_key
            && self.applied_temp_fan_key() == target_key
        {
            self.degraded_resources
                .fetch_and(!DEGRADED_TEMP_FAN_CURVES, Ordering::AcqRel);
            return false;
        }
        match self.reconcile_temp_fan_curves_io_locked(true, !committed_key, Some(false), true) {
            Ok(out) => out.degraded,
            Err(_) => true,
        }
    }

    pub(crate) fn commit_lease_resource_outcome(
        &self,
        resource: LeaseResource,
        data: serde_json::Value,
        reconcile_degraded: bool,
    ) -> ActionOutcome {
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
        if reconcile_degraded {
            let post_snap = self.state_store.load();
            return ActionOutcome::PartiallyApplied {
                details: serde_json::json!({
                    "generation": rev,
                    "mode_reapply_pending": post_snap.applied.mode_reapply_pending,
                    "transition_status": post_snap.transition_status.as_str(),
                    "data": data,
                }),
            };
        }
        ActionOutcome::Applied {
            generation: rev,
            data,
        }
    }

    /// Post-`SetActiveProfile` `TempFanCurves` synchronization (`W13-R1`):
    /// acquires `fan_curves_io_lock` strictly after `profile_io_lock` has been dropped,
    /// revokes `ProfileBound` `TempFanCurves` leases under `dispatch_lock`, clears the cached
    /// applied lease key (since `SetActiveProfile` reset hardware fan curves), and immediately
    /// reconciles any remaining `SessionBound` or `Safety` `TempFanCurves` lease back onto
    /// hardware. Returns `true` when post-switch fan reconciliation degraded or failed.
    pub(crate) fn profile_switch_outcome(
        &self,
        generation: u64,
        data: serde_json::Value,
        degraded: bool,
    ) -> ActionOutcome {
        let post_snap = self.state_store.load();
        if post_snap.applied.mode_reapply_pending || degraded {
            ActionOutcome::PartiallyApplied {
                details: serde_json::json!({
                    "generation": generation,
                    "mode_reapply_pending": post_snap.applied.mode_reapply_pending,
                    "transition_status": post_snap.transition_status.as_str(),
                    "data": data,
                }),
            }
        } else {
            ActionOutcome::Applied { generation, data }
        }
    }

    /// W6-09: Serializes direct `ApplyFanProfiles` / `RevertFanProfiles` under
    /// `fan_curves_io_lock`, rejects mutations while any `TempFanCurves` lease is active, and
    /// clears `applied_temp_fan_lease` on success so reconciliation cannot drift.
    pub(super) fn dispatch_fan_profiles_command(
        &self,
        ctx: DispatchContext,
        cmd: CoreCommand,
        deadline_awake_ns: Option<u64>,
    ) -> ActionOutcome {
        let Some(port) = self.hardware_port.as_ref() else {
            return ActionOutcome::Rejected(unbound_hw_error(&ctx.action_id));
        };
        let _fan_io = self
            .fan_curves_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(rej) = self.check_post_lock_gates(deadline_awake_ns, false, false) {
            return rej;
        }

        let now_ns = self.clock.awake_now().as_nanos();
        let now_boot = self.clock.boot_now();
        if let Some(active) =
            self.lease_manager
                .effective_lease_dual(&LeaseResource::TempFanCurves, now_ns, now_boot)
        {
            return ActionOutcome::Rejected(ActionError::retryable(
                ActionErrorCode::SafetyRejected,
                format!(
                    "direct '{}' rejected while TempFanCurves lease {} is active; release or wait for lease expiry",
                    ctx.action_id, active.lease_id
                ),
            ));
        }

        let prev_unknown = self.snapshot_unknown_cursor();
        match port.execute_domain_command(
            &cmd,
            &ctx.auth,
            ctx.session.as_ref(),
            ctx.lease.as_ref(),
            now_ns,
        ) {
            Ok(data) => {
                self.clear_applied_temp_fan_lease();
                self.degraded_resources
                    .fetch_and(!DEGRADED_TEMP_FAN_CURVES, Ordering::AcqRel);
                let commit_ns = self.clock.awake_now().as_nanos();
                let (rev, _) = self.state_store.commit_transition(|st| {
                    st.desired.revisions.cooling_gen =
                        st.desired.revisions.cooling_gen.saturating_add(1);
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

pub(crate) struct ActionDispatchScope;

impl ActionDispatchScope {
    #[inline]
    pub(crate) fn enter() -> Self {
        crate::state::set_thread_action_dispatch(true);
        Self
    }
}

impl Drop for ActionDispatchScope {
    #[inline]
    fn drop(&mut self) {
        crate::state::set_thread_action_dispatch(false);
    }
}
