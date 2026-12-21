// SPDX-License-Identifier: GPL-3.0-or-later
//! 7-state `LifecycleCoordinator` with P0 EC safety triad (`set_pwup(false, 0)` +
//! `set_mode_enable(false)` + `set_fans_auto()`), `Suspending -> ShuttingDown` handling,
//! idempotent concurrent `shutdown()`, sleep inhibitor release, `< 250 ms` P0 handoff,
//! C02 resume preconditions, and non-destructive `TransitionStatus` preservation (`C02`, `C03`, `F-13`).

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use thiserror::Error;
use ucc_contracts::{LifecycleState, OwnershipState};
use ucc_core::clock::{AwakeInstant, BootTimestamp};

use crate::arbiter::arbiter_conflict::recover_poison;
use crate::arbiter::{ArbiterError, HardwareArbiter, HardwareDomain};
use crate::state::{HardwareHealth, StateStore, ThermalSafetyState, TransitionStatus};

/// Minimum allowed P0 handoff timeout (prevents accidental `Duration::ZERO` self-poisoning).
pub const MIN_P0_TIMEOUT: Duration = Duration::from_millis(10);
/// Maximum allowed P0 handoff timeout enforcing the `< 250 ms` budget (`M16 §6.6`).
pub const MAX_P0_TIMEOUT: Duration = Duration::from_millis(250);

/// Hardware port invoked exclusively during P0 safety handoff (`Suspend` / `Shutdown`).
pub trait P0SafetyHardwarePort: Send + Sync + 'static {
    fn set_pwup(&self, enable: bool, level: u8) -> Result<(), String>;
    fn set_mode_enable(&self, enable: bool) -> Result<(), String>;
    fn set_fans_auto(&self) -> Result<(), String>;
}

/// C02 resume thermal-safety verification state required before claiming `Running` ownership (`F-13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeSafetyCheck {
    /// Hardware/EC auto-control or safe thermal baseline is verified (`AutoVerified`).
    AutoVerified,
    /// Platform does not require thermal auto-verification (`NotApplicable`).
    NotApplicable,
    /// Safety baseline has not yet been verified after suspend (blocks `Resuming -> Running`).
    SafetyPending,
}

/// Verified C02 preconditions required before transitioning `Resuming -> Running` (`F-13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumePreconditions {
    /// Thermal safety verification status (`AutoVerified` or `NotApplicable` required).
    pub safety_check: ResumeSafetyCheck,
    /// Whether `OpDeadline::Boot` leases have been expired against the post-resume `BootTimestamp`.
    pub boot_leases_expired: bool,
    /// Monotonic awake clock timestamp observed at resume.
    pub awake_now: AwakeInstant,
    /// Reboot-safe boot clock timestamp observed at resume (non-zero `boot_id`, monotonic).
    pub boot_now: BootTimestamp,
}

/// Result of executing the P0 EC safety triad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P0TriadReport {
    pub pwup_ok: bool,
    pub mode_enable_ok: bool,
    pub fans_auto_ok: bool,
    pub ec_poisoned: bool,
    pub errors: Vec<String>,
}

impl P0TriadReport {
    /// Returns `true` iff all three EC safety calls succeeded without EC poisoning.
    #[must_use]
    pub const fn all_ok(&self) -> bool {
        self.pwup_ok && self.mode_enable_ok && self.fans_auto_ok && !self.ec_poisoned
    }
}

/// Errors returned by `LifecycleCoordinator`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LifecycleError {
    #[error("invalid lifecycle transition from {from:?} to {to:?}")]
    InvalidTransition {
        from: LifecycleState,
        to: LifecycleState,
    },
    #[error("cannot claim Running ownership while EC domain is Poisoned")]
    EcPoisoned,
    #[error("C02 resume precondition failed: {reason}")]
    ResumePreconditionFailed { reason: String },
    #[error("cannot mark transition reconciled: {reason}")]
    ReconciliationBlocked { reason: String },
}

struct LifecycleInner {
    phase: LifecycleState,
    sleep_inhibitor_held: bool,
    startup_degraded: bool,
    p0_in_flight: bool,
    p0_report: Option<P0TriadReport>,
    shutdown_report: Option<P0TriadReport>,
    last_suspend_awake: Option<AwakeInstant>,
    last_suspend_boot: Option<BootTimestamp>,
    resume_safety_check: Option<ResumeSafetyCheck>,
    resume_preconditions_verified: Option<ResumePreconditions>,
    shutdown_waiters: usize,
}

/// Coordinates daemon lifecycle transitions, P0 fencing, and sleep inhibitor release (`C02`, `C03`).
pub struct LifecycleCoordinator {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    p0_timeout: Duration,
    inner: Mutex<LifecycleInner>,
    shutdown_cv: Condvar,
}

impl LifecycleCoordinator {
    /// Creates a new `LifecycleCoordinator` starting in `LifecycleState::Starting`.
    /// `p0_timeout` is clamped into `10 ms..=250 ms` (`M16 §6.6`).
    #[must_use]
    pub fn new(
        arbiter: Arc<HardwareArbiter>,
        state_store: Arc<StateStore>,
        p0_timeout: Duration,
    ) -> Self {
        let clamped_timeout = p0_timeout.clamp(MIN_P0_TIMEOUT, MAX_P0_TIMEOUT);
        Self {
            arbiter,
            state_store,
            p0_timeout: clamped_timeout,
            inner: Mutex::new(LifecycleInner {
                phase: LifecycleState::Starting,
                sleep_inhibitor_held: false,
                startup_degraded: false,
                p0_in_flight: false,
                p0_report: None,
                shutdown_report: None,
                last_suspend_awake: None,
                last_suspend_boot: None,
                resume_safety_check: None,
                resume_preconditions_verified: None,
                shutdown_waiters: 0,
            }),
            shutdown_cv: Condvar::new(),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, LifecycleInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub fn phase(&self) -> LifecycleState {
        self.inner
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "lifecycle"))
            .phase
    }

    /// Returns the number of concurrent callers currently waiting for an in-flight shutdown to complete.
    #[must_use]
    pub fn shutdown_waiter_count(&self) -> usize {
        self.lock_inner().shutdown_waiters
    }

    /// Returns whether the sleep inhibitor is currently held.
    #[must_use]
    pub fn sleep_inhibitor_held(&self) -> bool {
        self.lock_inner().sleep_inhibitor_held
    }

    /// Returns whether the most recent `Running` transition completed in degraded mode.
    #[must_use]
    pub fn startup_degraded(&self) -> bool {
        self.lock_inner().startup_degraded
    }

    /// Records the `(AwakeInstant, BootTimestamp)` observed at suspend so C02 resume
    /// precondition checks can validate monotonic clock progression (`F-13`, `C02`).
    pub fn record_suspend_clock(&self, awake_now: AwakeInstant, boot_now: BootTimestamp) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.last_suspend_awake = Some(awake_now);
        inner.last_suspend_boot = Some(boot_now);
    }

    /// Updates the pending C02 resume thermal-safety verification state (`F-13`).
    pub fn set_resume_safety_check(&self, check: ResumeSafetyCheck) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.resume_safety_check = Some(check);
        if check == ResumeSafetyCheck::SafetyPending {
            inner.resume_preconditions_verified = None;
        }
    }

    /// Returns the most recently verified C02 [`ResumePreconditions`] for the current resume
    /// cycle, or `None` if not yet verified or already consumed by transitioning to `Running`.
    #[must_use]
    pub fn resume_preconditions_verified(&self) -> Option<ResumePreconditions> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resume_preconditions_verified
    }

    /// Validates all C02 resume preconditions (`AutoVerified`/`NotApplicable`, `Boot` leases
    /// expired, non-zero & monotonic `BootTimestamp`/`AwakeInstant`, healthy thermal safety)
    /// without mutating lifecycle phase (`F-13`).
    pub fn verify_resume_preconditions(
        &self,
        pre: ResumePreconditions,
    ) -> Result<(), LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.validate_resume_preconditions_locked(&inner, pre)?;
        inner.resume_safety_check = Some(pre.safety_check);
        inner.resume_preconditions_verified = Some(pre);
        Ok(())
    }

    fn validate_resume_preconditions_locked(
        &self,
        inner: &LifecycleInner,
        pre: ResumePreconditions,
    ) -> Result<(), LifecycleError> {
        if pre.safety_check == ResumeSafetyCheck::SafetyPending {
            return Err(LifecycleError::ResumePreconditionFailed {
                reason: "thermal safety state is SafetyPending (AutoVerified required)".to_string(),
            });
        }
        if !pre.boot_leases_expired {
            return Err(LifecycleError::ResumePreconditionFailed {
                reason: "Boot-axis leases must be expired before resuming".to_string(),
            });
        }
        if pre.boot_now.boot_id == [0u8; 16] {
            return Err(LifecycleError::ResumePreconditionFailed {
                reason: "resume BootTimestamp has all-zero boot_id".to_string(),
            });
        }
        if let Some(prev_boot) = inner.last_suspend_boot {
            if prev_boot.boot_id == pre.boot_now.boot_id && pre.boot_now.boot_ns < prev_boot.boot_ns
            {
                return Err(LifecycleError::ResumePreconditionFailed {
                    reason: "resume BootTimestamp regressed relative to suspend".to_string(),
                });
            }
            if let Some(prev_awake) = inner.last_suspend_awake {
                if prev_boot.boot_id == pre.boot_now.boot_id
                    && pre.awake_now.as_nanos() < prev_awake.as_nanos()
                {
                    return Err(LifecycleError::ResumePreconditionFailed {
                        reason: "resume AwakeInstant regressed relative to suspend".to_string(),
                    });
                }
            }
        }
        let snap = self.state_store.load();
        if matches!(
            snap.observed.thermal_safety,
            ThermalSafetyState::SensorInvalid | ThermalSafetyState::Emergency
        ) {
            return Err(LifecycleError::ResumePreconditionFailed {
                reason: format!(
                    "thermal_safety is {} during resume",
                    snap.observed.thermal_safety.as_str()
                ),
            });
        }
        Ok(())
    }

    /// Returns `true` if `from -> to` is an allowed transition in the 7-state FSM (`M16 §1.6`).
    #[must_use]
    pub const fn is_valid_transition(from: LifecycleState, to: LifecycleState) -> bool {
        matches!(
            (from, to),
            (LifecycleState::Starting, LifecycleState::Running)
                | (LifecycleState::Starting, LifecycleState::ShuttingDown)
                | (
                    LifecycleState::Starting | LifecycleState::Running | LifecycleState::Resuming,
                    LifecycleState::Suspending
                )
                | (LifecycleState::Running, LifecycleState::ShuttingDown)
                | (LifecycleState::Suspending, LifecycleState::Suspended)
                | (LifecycleState::Suspending, LifecycleState::ShuttingDown)
                | (LifecycleState::Suspended, LifecycleState::Resuming)
                | (LifecycleState::Suspended, LifecycleState::ShuttingDown)
                | (LifecycleState::Resuming, LifecycleState::Running)
                | (LifecycleState::Resuming, LifecycleState::ShuttingDown)
                | (LifecycleState::ShuttingDown, LifecycleState::Stopped)
        )
    }

    /// Transitions `Starting -> Running` and claims hardware ownership.
    ///
    /// Preserves any existing `TransitionStatus::Unknown` or `TransitionStatus::PartialDegraded`
    /// state until explicit full reconciliation via [`Self::mark_reconciled`] (`F-13`).
    ///
    /// Rejects `Resuming -> Running`; callers transitioning from `Resuming` must use
    /// [`Self::mark_running_from_resume`] so full C02 resume preconditions are validated
    /// (`R4-P3-1`).
    pub fn mark_running(&self, degraded: bool) -> Result<u64, LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.phase == LifecycleState::Resuming
            || !Self::is_valid_transition(inner.phase, LifecycleState::Running)
        {
            return Err(LifecycleError::InvalidTransition {
                from: inner.phase,
                to: LifecycleState::Running,
            });
        }
        if self.arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
            return Err(LifecycleError::EcPoisoned);
        }
        self.finish_mark_running_locked(&mut inner, degraded)
    }

    /// Transitions `Resuming -> Running` after strictly validating all C02 [`ResumePreconditions`]
    /// (`AutoVerified`, `Boot` leases expired, monotonic/boot clock, thermal safety) (`F-13`).
    pub fn mark_running_from_resume(
        &self,
        degraded: bool,
        pre: ResumePreconditions,
    ) -> Result<u64, LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.phase != LifecycleState::Resuming {
            return Err(LifecycleError::InvalidTransition {
                from: inner.phase,
                to: LifecycleState::Running,
            });
        }
        if self.arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
            return Err(LifecycleError::EcPoisoned);
        }
        self.validate_resume_preconditions_locked(&inner, pre)?;
        inner.resume_safety_check = Some(pre.safety_check);
        inner.resume_preconditions_verified = Some(pre);
        self.finish_mark_running_locked(&mut inner, degraded)
    }

    fn finish_mark_running_locked(
        &self,
        inner: &mut LifecycleInner,
        degraded: bool,
    ) -> Result<u64, LifecycleError> {
        let epoch = self.arbiter.claim_ownership().map_err(|err| match err {
            ArbiterError::DomainPoisoned { .. } => LifecycleError::EcPoisoned,
            _ => LifecycleError::InvalidTransition {
                from: inner.phase,
                to: LifecycleState::Running,
            },
        })?;
        inner.phase = LifecycleState::Running;
        inner.sleep_inhibitor_held = true;
        inner.startup_degraded = degraded;
        inner.resume_safety_check = None;
        inner.resume_preconditions_verified = None;
        let status = if degraded {
            Some(TransitionStatus::PartialDegraded)
        } else {
            // Preserve Unknown / PartialDegraded until explicit full reconciliation (F-13).
            None
        };
        let ec_health = if degraded {
            None
        } else {
            Some(self.arbiter.domain_health(HardwareDomain::Ec))
        };
        self.publish_state_locked(
            LifecycleState::Running,
            OwnershipState::Claimed(epoch),
            epoch,
            ec_health,
            status,
        );
        Ok(epoch)
    }

    /// Explicitly marks the daemon `TransitionStatus::Converged` after full reconciliation
    /// confirms clean journal durability, no pending mode reapply, healthy thermal safety, and
    /// no poisoned/degraded hardware domains (`F-13`).
    pub fn mark_reconciled(&self) -> Result<(), LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.phase != LifecycleState::Running {
            return Err(LifecycleError::ReconciliationBlocked {
                reason: format!("lifecycle phase is {:?} (must be Running)", inner.phase),
            });
        }
        for domain in HardwareDomain::ALL {
            let h = self.arbiter.domain_health(domain);
            if matches!(h, HardwareHealth::Poisoned | HardwareHealth::Degraded) {
                return Err(LifecycleError::ReconciliationBlocked {
                    reason: format!("domain '{}' health is {}", domain.as_str(), h.as_str()),
                });
            }
        }
        let mut blocked_reason: Option<String> = None;
        let _ = self.state_store.try_commit_transition_result(None, |st| {
            if st.applied.durability_unknown {
                blocked_reason = Some("durability_unknown is true".to_string());
                return Err(());
            }
            if st.applied.mode_reapply_pending {
                blocked_reason = Some("mode_reapply_pending is true".to_string());
                return Err(());
            }
            if matches!(
                st.observed.thermal_safety,
                ThermalSafetyState::SensorInvalid | ThermalSafetyState::Emergency
            ) {
                blocked_reason = Some(format!(
                    "thermal_safety is {}",
                    st.observed.thermal_safety.as_str()
                ));
                return Err(());
            }
            if let Some((dom, h)) = st
                .observed
                .domain_health
                .iter()
                .find(|(_, h)| matches!(h, HardwareHealth::Poisoned | HardwareHealth::Degraded))
            {
                blocked_reason = Some(format!("observed domain '{}' is {}", dom, h.as_str()));
                return Err(());
            }
            st.applied.startup_degraded = false;
            *st.transition_status = TransitionStatus::Converged;
            Ok(())
        });
        if let Some(reason) = blocked_reason {
            return Err(LifecycleError::ReconciliationBlocked { reason });
        }
        inner.startup_degraded = false;
        Ok(())
    }

    /// Transitions `Starting | Running -> Suspending -> Suspended`, executing the P0 EC triad
    /// and releasing the sleep inhibitor.
    pub fn suspend<H: P0SafetyHardwarePort>(
        &self,
        hw: Arc<H>,
    ) -> Result<P0TriadReport, LifecycleError> {
        struct P0FlightGuard<'a> {
            coord: &'a LifecycleCoordinator,
            armed: bool,
        }
        impl Drop for P0FlightGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut inner = self.coord.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.p0_in_flight = false;
                    if inner.phase == LifecycleState::Suspending {
                        inner.phase = LifecycleState::Suspended;
                        inner.sleep_inhibitor_held = false;
                        let (own, epoch) = self
                            .coord
                            .arbiter
                            .release_ownership(OwnershipState::Fenced(0));
                        let ec_health = if self.coord.arbiter.domain_health(HardwareDomain::Ec)
                            == HardwareHealth::Poisoned
                        {
                            HardwareHealth::Poisoned
                        } else {
                            self.coord.arbiter.mark_domain_degraded(HardwareDomain::Ec);
                            HardwareHealth::Degraded
                        };
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            self.coord.publish_state_locked(
                                LifecycleState::Suspended,
                                own,
                                epoch,
                                Some(ec_health),
                                Some(TransitionStatus::Unknown),
                            );
                        }));
                    }
                    self.coord.shutdown_cv.notify_all();
                }
            }
        }
        let mut guard = P0FlightGuard {
            coord: self,
            armed: false,
        };
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !Self::is_valid_transition(inner.phase, LifecycleState::Suspending) {
                return Err(LifecycleError::InvalidTransition {
                    from: inner.phase,
                    to: LifecycleState::Suspending,
                });
            }
            guard.armed = true;
            inner.phase = LifecycleState::Suspending;
            inner.p0_in_flight = true;
            inner.p0_report = None;
            inner.resume_safety_check = None;
            inner.resume_preconditions_verified = None;
            let _ = self.arbiter.engage_p0_fence(OwnershipState::Revoking(0));
            let (own, epoch) = self.arbiter.ownership_and_epoch();
            self.publish_state_locked(LifecycleState::Suspending, own, epoch, None, None);
        }

        let mut report = self.execute_p0_triad(hw);

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sync_report_poison(&self.arbiter, &mut report);
            if inner.phase == LifecycleState::Suspending {
                let (own, epoch) = self.arbiter.release_ownership(OwnershipState::Fenced(0));
                let ec_health = Self::ec_health_for_report(&report);
                let ts = if report.all_ok() {
                    None
                } else {
                    Some(TransitionStatus::Unknown)
                };
                self.publish_state_locked(LifecycleState::Suspended, own, epoch, ec_health, ts);
                inner.phase = LifecycleState::Suspended;
                inner.sleep_inhibitor_held = false;
            }
            inner.p0_report = Some(report.clone());
            inner.p0_in_flight = false;
            guard.armed = false;
            self.shutdown_cv.notify_all();
        }

        Ok(report)
    }

    /// Transitions `Suspended -> Resuming`.
    pub fn begin_resume(&self) -> Result<(), LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !Self::is_valid_transition(inner.phase, LifecycleState::Resuming) {
            return Err(LifecycleError::InvalidTransition {
                from: inner.phase,
                to: LifecycleState::Resuming,
            });
        }
        inner.phase = LifecycleState::Resuming;
        inner.resume_safety_check = None;
        inner.resume_preconditions_verified = None;
        let (own, epoch) = self.arbiter.ownership_and_epoch();
        self.publish_state_locked(LifecycleState::Resuming, own, epoch, None, None);
        Ok(())
    }

    /// Transitions ANY active state (including `Suspending` / `Suspended`) -> `ShuttingDown -> Stopped`,
    /// releasing the sleep inhibitor immediately, executing the P0 EC triad once, and stopping workers.
    pub fn shutdown<H: P0SafetyHardwarePort>(&self, hw: Arc<H>) -> P0TriadReport {
        struct ShutdownGuard<'a> {
            coord: &'a LifecycleCoordinator,
            armed: bool,
        }
        impl Drop for ShutdownGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let retire_report = self.coord.arbiter.shutdown_workers_report();
                    let ec_poisoned = self.coord.arbiter.domain_health(HardwareDomain::Ec)
                        == HardwareHealth::Poisoned;
                    let (own, epoch) = self
                        .coord
                        .arbiter
                        .release_ownership(OwnershipState::Fenced(0));
                    let mut inner = self.coord.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.phase = LifecycleState::Stopped;
                    inner.sleep_inhibitor_held = false;
                    if inner.shutdown_report.is_none() {
                        let mut errors = vec!["shutdown panicked before completion".to_string()];
                        if !retire_report.all_retired() {
                            errors.push(format!(
                                "unretired arbiter domains on panic shutdown: {:?}",
                                retire_report.unretired_domains
                            ));
                        }
                        inner.shutdown_report = Some(P0TriadReport {
                            pwup_ok: false,
                            mode_enable_ok: false,
                            fans_auto_ok: false,
                            ec_poisoned,
                            errors,
                        });
                    }
                    let ec_health = if ec_poisoned {
                        HardwareHealth::Poisoned
                    } else {
                        self.coord.arbiter.mark_domain_degraded(HardwareDomain::Ec);
                        HardwareHealth::Degraded
                    };
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        self.coord.publish_state_locked(
                            LifecycleState::Stopped,
                            own,
                            epoch,
                            Some(ec_health),
                            Some(TransitionStatus::Unknown),
                        );
                    }));
                    self.coord.shutdown_cv.notify_all();
                }
            }
        }
        let mut guard = ShutdownGuard {
            coord: self,
            armed: false,
        };

        let (reused_report, skip_p0) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.phase == LifecycleState::Stopped {
                if let Some(ref rep) = inner.shutdown_report {
                    return rep.clone();
                }
            }
            if inner.phase == LifecycleState::ShuttingDown {
                inner.shutdown_waiters = inner.shutdown_waiters.saturating_add(1);
                while inner.phase != LifecycleState::Stopped {
                    inner = self
                        .shutdown_cv
                        .wait(inner)
                        .unwrap_or_else(|e| e.into_inner());
                }
                inner.shutdown_waiters = inner.shutdown_waiters.saturating_sub(1);
                if let Some(ref rep) = inner.shutdown_report {
                    return rep.clone();
                }
            }
            let prev_phase = inner.phase;
            let prev_ownership = self.arbiter.ownership();
            let waiting_on_suspend_p0 = inner.p0_in_flight;
            guard.armed = true;
            inner.phase = LifecycleState::ShuttingDown;
            inner.sleep_inhibitor_held = false;

            if waiting_on_suspend_p0 {
                let (own, epoch) = self.arbiter.ownership_and_epoch();
                self.publish_state_locked(LifecycleState::ShuttingDown, own, epoch, None, None);
                while inner.p0_in_flight {
                    inner = self
                        .shutdown_cv
                        .wait(inner)
                        .unwrap_or_else(|e| e.into_inner());
                }
                (inner.p0_report.clone(), false)
            } else if prev_phase == LifecycleState::Starting
                && prev_ownership == OwnershipState::Free
            {
                let (own, epoch) = self.arbiter.ownership_and_epoch();
                self.publish_state_locked(LifecycleState::ShuttingDown, own, epoch, None, None);
                (None, true)
            } else {
                let _ = self.arbiter.engage_p0_fence(OwnershipState::Revoking(0));
                let (own, epoch) = self.arbiter.ownership_and_epoch();
                self.publish_state_locked(LifecycleState::ShuttingDown, own, epoch, None, None);
                (None, false)
            }
        };

        let mut report = if let Some(rep) = reused_report {
            rep
        } else if skip_p0 {
            P0TriadReport {
                pwup_ok: true,
                mode_enable_ok: true,
                fans_auto_ok: true,
                ec_poisoned: false,
                errors: Vec::new(),
            }
        } else {
            self.execute_p0_triad(hw)
        };
        let retire_report = self.arbiter.shutdown_workers_report();

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sync_report_poison(&self.arbiter, &mut report);
            if !retire_report.all_retired() {
                let unretired_names: Vec<&'static str> = HardwareDomain::ALL
                    .iter()
                    .copied()
                    .filter(|&d| retire_report.unretired_domains.contains(d))
                    .map(HardwareDomain::as_str)
                    .collect();
                report.errors.push(format!(
                    "unretired arbiter worker domains after shutdown budget: {}",
                    unretired_names.join(", ")
                ));
            }
            let shutdown_clean = report.all_ok() && retire_report.all_retired();
            let target_own = if shutdown_clean {
                OwnershipState::Free
            } else {
                OwnershipState::Fenced(0)
            };
            let (own, epoch) = self.arbiter.release_ownership(target_own);
            let ec_health = Self::ec_health_for_report(&report);
            let ts = if shutdown_clean && own == OwnershipState::Free {
                None
            } else {
                Some(TransitionStatus::Unknown)
            };
            self.publish_state_locked(LifecycleState::Stopped, own, epoch, ec_health, ts);
            inner.phase = LifecycleState::Stopped;
            inner.sleep_inhibitor_held = false;
            inner.shutdown_report = Some(report.clone());
            guard.armed = false;
            self.shutdown_cv.notify_all();
        }

        report
    }

    fn sync_report_poison(arbiter: &HardwareArbiter, report: &mut P0TriadReport) {
        if arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned
            && !report.ec_poisoned
        {
            report.ec_poisoned = true;
            if report.errors.is_empty() {
                report
                    .errors
                    .push("EC domain poisoned during P0 handoff".to_string());
            }
        }
    }

    fn ec_health_for_report(report: &P0TriadReport) -> Option<HardwareHealth> {
        if report.ec_poisoned {
            Some(HardwareHealth::Poisoned)
        } else if !report.all_ok() {
            Some(HardwareHealth::Degraded)
        } else {
            None
        }
    }

    fn execute_p0_triad<H: P0SafetyHardwarePort>(&self, hw: Arc<H>) -> P0TriadReport {
        let res = self.arbiter.execute_lifecycle_handoff(
            HardwareDomain::Ec,
            self.p0_timeout,
            move |token| {
                let mut report = P0TriadReport {
                    pwup_ok: false,
                    mode_enable_ok: false,
                    fans_auto_ok: false,
                    ec_poisoned: false,
                    errors: Vec::new(),
                };
                if token.is_cancelled() {
                    report
                        .errors
                        .push("set_pwup: cancelled by fencing token".to_string());
                    return report;
                }
                match catch_unwind(AssertUnwindSafe(|| hw.set_pwup(false, 0))) {
                    Ok(Ok(())) => report.pwup_ok = true,
                    Ok(Err(e)) => report.errors.push(format!("set_pwup: {e}")),
                    Err(_) => report.errors.push("set_pwup: panicked".to_string()),
                }
                if token.is_cancelled() {
                    report
                        .errors
                        .push("set_mode_enable: cancelled by fencing token".to_string());
                    return report;
                }
                match catch_unwind(AssertUnwindSafe(|| hw.set_mode_enable(false))) {
                    Ok(Ok(())) => report.mode_enable_ok = true,
                    Ok(Err(e)) => report.errors.push(format!("set_mode_enable: {e}")),
                    Err(_) => report.errors.push("set_mode_enable: panicked".to_string()),
                }
                if token.is_cancelled() {
                    report
                        .errors
                        .push("set_fans_auto: cancelled by fencing token".to_string());
                    return report;
                }
                match catch_unwind(AssertUnwindSafe(|| hw.set_fans_auto())) {
                    Ok(Ok(())) => report.fans_auto_ok = true,
                    Ok(Err(e)) => report.errors.push(format!("set_fans_auto: {e}")),
                    Err(_) => report.errors.push("set_fans_auto: panicked".to_string()),
                }
                report
            },
        );

        match res {
            Ok(report) => {
                if !report.errors.is_empty() {
                    self.arbiter.mark_domain_degraded(HardwareDomain::Ec);
                }
                report
            }
            Err(ArbiterError::TimedOut { .. } | ArbiterError::DomainPoisoned { .. }) => {
                P0TriadReport {
                    pwup_ok: false,
                    mode_enable_ok: false,
                    fans_auto_ok: false,
                    ec_poisoned: true,
                    errors: vec!["EC worker wedged/poisoned during P0 handoff".to_string()],
                }
            }
            Err(other) => {
                let ec_poisoned =
                    self.arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned;
                if !ec_poisoned {
                    self.arbiter.mark_domain_degraded(HardwareDomain::Ec);
                }
                P0TriadReport {
                    pwup_ok: false,
                    mode_enable_ok: false,
                    fans_auto_ok: false,
                    ec_poisoned,
                    errors: vec![other.to_string()],
                }
            }
        }
    }

    fn publish_state_locked(
        &self,
        lifecycle: LifecycleState,
        ownership: OwnershipState,
        arbiter_epoch: u64,
        ec_health: Option<HardwareHealth>,
        transition_status: Option<TransitionStatus>,
    ) {
        self.state_store.commit_transition(|st| {
            st.observed.lifecycle = lifecycle;
            st.observed.ownership = ownership;
            st.observed.arbiter_epoch = arbiter_epoch;
            if lifecycle == LifecycleState::Running {
                st.applied.startup_degraded =
                    transition_status == Some(TransitionStatus::PartialDegraded);
            }
            if let Some(h) = ec_health {
                let effective_h = if h == HardwareHealth::Healthy {
                    self.arbiter.domain_health(HardwareDomain::Ec)
                } else {
                    h
                };
                st.observed
                    .set_domain_health_preserving_poison("ec", effective_h);
                if effective_h == HardwareHealth::Poisoned {
                    for peer in HardwareDomain::ALL {
                        if peer != HardwareDomain::Ec
                            && crate::arbiter::PhysicalConflictSet::conflicts_with(
                                HardwareDomain::Ec,
                                peer,
                            )
                            && self.arbiter.domain_health(peer) == HardwareHealth::Poisoned
                        {
                            st.observed.set_domain_health_preserving_poison(
                                peer.as_str(),
                                HardwareHealth::Poisoned,
                            );
                        }
                    }
                }
            }
            if let Some(ts) = transition_status {
                if ts == TransitionStatus::Unknown {
                    st.mark_unknown_outcome();
                } else if ts == TransitionStatus::PartialDegraded {
                    if *st.transition_status != TransitionStatus::Unknown {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                } else if !matches!(
                    *st.transition_status,
                    TransitionStatus::Unknown | TransitionStatus::PartialDegraded
                ) && !st.applied.durability_unknown
                    && !st.applied.mode_reapply_pending
                {
                    *st.transition_status = ts;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arbiter::ArbiterLimits;
    use crate::state::StateSnapshot;
    use ucc_core::clock::{AwakeInstant, BootTimestamp};

    struct TestNoopP0Port;
    impl P0SafetyHardwarePort for TestNoopP0Port {
        fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
            Ok(())
        }
        fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_fans_auto(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn rev9_p3_suspend_from_resuming_clears_resume_safety_check_directly() {
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_secs(2),
        );
        let hw = Arc::new(TestNoopP0Port);

        coord.mark_running(false).expect("Starting -> Running");
        coord
            .suspend(Arc::clone(&hw))
            .expect("Running -> Suspended");
        coord.begin_resume().expect("Suspended -> Resuming");

        let pre = ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            boot_now: BootTimestamp {
                boot_id: [0x11; 16],
                boot_ns: 1_000_000,
            },
            awake_now: AwakeInstant::from_nanos(1_000_000),
        };
        coord
            .verify_resume_preconditions(pre)
            .expect("verify preconditions while Resuming");
        {
            let inner = coord.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                inner.resume_safety_check,
                Some(ResumeSafetyCheck::AutoVerified)
            );
            assert!(inner.resume_preconditions_verified.is_some());
        }

        // Suspend directly from Resuming without calling begin_resume(): suspend() itself must
        // clear resume_safety_check and resume_preconditions_verified.
        coord
            .suspend(Arc::clone(&hw))
            .expect("Resuming -> Suspended");
        {
            let inner = coord.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(inner.phase, LifecycleState::Suspended);
            assert_eq!(
                inner.resume_safety_check, None,
                "suspend() from Resuming must clear resume_safety_check directly"
            );
            assert_eq!(
                inner.resume_preconditions_verified, None,
                "suspend() from Resuming must clear resume_preconditions_verified directly"
            );
        }
        arbiter.shutdown_workers();
    }

    #[test]
    fn mark_running_rejects_resuming_state_requiring_mark_running_from_resume() {
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_secs(2),
        );
        let hw = Arc::new(TestNoopP0Port);

        coord.mark_running(false).expect("Starting -> Running");
        coord
            .suspend(Arc::clone(&hw))
            .expect("Running -> Suspended");
        coord.begin_resume().expect("Suspended -> Resuming");

        let pre = ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            boot_now: BootTimestamp {
                boot_id: [0x11; 16],
                boot_ns: 1_000_000,
            },
            awake_now: AwakeInstant::from_nanos(1_000_000),
        };
        coord
            .verify_resume_preconditions(pre)
            .expect("verify preconditions while Resuming");

        assert!(matches!(
            coord.mark_running(false),
            Err(LifecycleError::InvalidTransition {
                from: LifecycleState::Resuming,
                to: LifecycleState::Running,
            })
        ));
        assert_eq!(coord.phase(), LifecycleState::Resuming);

        coord
            .mark_running_from_resume(false, pre)
            .expect("mark_running_from_resume succeeds with validated preconditions");
        assert_eq!(coord.phase(), LifecycleState::Running);
        arbiter.shutdown_workers();
    }
}
