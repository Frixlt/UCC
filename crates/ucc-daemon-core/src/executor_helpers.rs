// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure helper predicates and error mappers for [`crate::ActionExecutor`].

use ucc_contracts::{
    ActionError, ActionErrorCode, ActionOutcome, ActionPayload, CoreCommand, LeaseHandle,
    LeaseResource, LifecycleState, OwnershipState,
};
use ucc_core::clock::BootTimestamp;

use crate::executor::ActionExecutor;
use crate::lease::LeaseError;
use crate::state::HardwareHealth;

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

pub(crate) fn temp_fan_lease_key(lease: Option<&LeaseHandle>) -> Option<(u64, u64)> {
    lease.map(|h| (h.lease_id, h.acquired_seq))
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
    /// Captures thread-local and cross-thread unknown-outcome epochs right before hardware I/O (`W3-01`).
    #[inline]
    pub(crate) fn snapshot_unknown_cursor(&self) -> (u64, u64) {
        (
            crate::state::thread_unknown_outcome_epoch(),
            self.state_store.external_unknown_outcome_epoch(),
        )
    }

    /// Checks whether a hardware I/O error corresponds to an ambiguous/unknown outcome (`R5-1`, `W2-02`, `W3-01`).
    #[inline]
    pub(crate) fn is_outcome_unknown(&self, err: &ActionError, prev_cursor: (u64, u64)) -> bool {
        is_ambiguous_io_error(err)
            && (crate::state::thread_unknown_outcome_epoch() != prev_cursor.0
                || self.state_store.external_unknown_outcome_epoch() != prev_cursor.1)
    }

    /// Enters the non-CAS in-flight barrier, waiting while any CAS operation is active (`W2-03`).
    /// Must NOT be called while already holding a `DispatchInFlightGuard` or `dispatch_lock`.
    pub(crate) fn enter_non_cas_in_flight(&self) -> DispatchInFlightGuard<'_> {
        let mut in_flight = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
        while in_flight.active_cas_rev.is_some() {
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
        *self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Records the `(lease_id, acquired_seq)` of the `TempFanCurves` lease actually applied to
    /// hardware after successful `ApplyFanProfiles` (`Some`) or `RevertFanProfiles` (`None`) (`W4-03`).
    #[inline]
    pub(crate) fn set_applied_temp_fan_key(&self, key: Option<(u64, u64)>) {
        *self
            .applied_temp_fan_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = key;
    }

    /// Determines whether `TempFanCurves` hardware state must be reconciled, catching both
    /// explicit expiry/revocation and silent pruning or prior transient I/O errors (`W4-03`).
    pub(crate) fn needs_temp_fan_reconcile(
        &self,
        fan_changed: bool,
        now_ns: u64,
        now_boot: BootTimestamp,
    ) -> bool {
        if fan_changed {
            return true;
        }
        let current_eff = self.lease_manager.effective_lease_dual(
            &LeaseResource::TempFanCurves,
            now_ns,
            now_boot,
        );
        self.applied_temp_fan_key() != temp_fan_lease_key(current_eff.as_ref())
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
