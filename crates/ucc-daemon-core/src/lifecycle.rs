// SPDX-License-Identifier: GPL-3.0-or-later
//! 7-state `LifecycleCoordinator` with P0 EC safety triad (`set_pwup(false, 0)` +
//! `set_mode_enable(false)` + `set_fans_auto()`), `Suspending -> ShuttingDown` handling,
//! idempotent concurrent `shutdown()`, sleep inhibitor release, and `< 250 ms` P0 handoff (`C02`, `C03`).

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use thiserror::Error;
use ucc_contracts::{LifecycleState, OwnershipState};

use crate::arbiter::{ArbiterError, ArbiterPriority, HardwareArbiter, HardwareDomain};
use crate::state::{HardwareHealth, StateStore, TransitionStatus};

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
}

struct LifecycleInner {
    phase: LifecycleState,
    sleep_inhibitor_held: bool,
    startup_degraded: bool,
    p0_in_flight: bool,
    p0_report: Option<P0TriadReport>,
    shutdown_report: Option<P0TriadReport>,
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
            }),
            shutdown_cv: Condvar::new(),
        }
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub fn phase(&self) -> LifecycleState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    /// Returns whether the sleep inhibitor is currently held.
    #[must_use]
    pub fn sleep_inhibitor_held(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sleep_inhibitor_held
    }

    /// Returns whether the most recent `Running` transition completed in degraded mode.
    #[must_use]
    pub fn startup_degraded(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .startup_degraded
    }

    /// Returns `true` if `from -> to` is an allowed transition in the 7-state FSM (`M16 §1.6`).
    #[must_use]
    pub const fn is_valid_transition(from: LifecycleState, to: LifecycleState) -> bool {
        matches!(
            (from, to),
            (LifecycleState::Starting, LifecycleState::Running)
                | (LifecycleState::Starting, LifecycleState::ShuttingDown)
                | (
                    LifecycleState::Starting | LifecycleState::Running,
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

    /// Transitions `Starting -> Running` or `Resuming -> Running` and claims hardware ownership.
    ///
    /// Returns `LifecycleError::InvalidTransition` if the current FSM phase cannot transition
    /// to `Running` or if the arbiter workers have already been stopped.
    pub fn mark_running(&self, degraded: bool) -> Result<u64, LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !Self::is_valid_transition(inner.phase, LifecycleState::Running) {
            return Err(LifecycleError::InvalidTransition {
                from: inner.phase,
                to: LifecycleState::Running,
            });
        }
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
        let status = if degraded {
            TransitionStatus::PartialDegraded
        } else {
            TransitionStatus::Converged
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
            Some(status),
        );
        Ok(epoch)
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
            let _ = self.arbiter.engage_p0_fence(OwnershipState::Revoking(0));
            let (own, epoch) = self.arbiter.ownership_and_epoch();
            self.publish_state_locked(LifecycleState::Suspending, own, epoch, None, None);
        }

        let mut report = self.execute_p0_triad(hw);

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sync_report_poison(&self.arbiter, &mut report);
            // Only advance to Suspended if shutdown() did not pre-empt Suspending -> ShuttingDown.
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
        let (own, epoch) = self.arbiter.ownership_and_epoch();
        self.publish_state_locked(LifecycleState::Resuming, own, epoch, None, None);
        Ok(())
    }

    /// Transitions ANY active state (including `Suspending` / `Suspended`) -> `ShuttingDown -> Stopped`,
    /// releasing the sleep inhibitor immediately, executing the P0 EC triad once, and stopping workers.
    ///
    /// Concurrent or repeated calls are idempotent and return the actual `P0TriadReport` (`C02`).
    pub fn shutdown<H: P0SafetyHardwarePort>(&self, hw: Arc<H>) -> P0TriadReport {
        struct ShutdownGuard<'a> {
            coord: &'a LifecycleCoordinator,
            armed: bool,
        }
        impl Drop for ShutdownGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.coord.arbiter.shutdown_workers();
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
                        inner.shutdown_report = Some(P0TriadReport {
                            pwup_ok: false,
                            mode_enable_ok: false,
                            fans_auto_ok: false,
                            ec_poisoned,
                            errors: vec!["shutdown panicked before completion".to_string()],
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
                while inner.phase != LifecycleState::Stopped {
                    inner = self
                        .shutdown_cv
                        .wait(inner)
                        .unwrap_or_else(|e| e.into_inner());
                }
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
        self.arbiter.shutdown_workers();

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::sync_report_poison(&self.arbiter, &mut report);
            let target_own = if report.all_ok() {
                OwnershipState::Free
            } else {
                OwnershipState::Fenced(0)
            };
            let (own, epoch) = self.arbiter.release_ownership(target_own);
            let ec_health = Self::ec_health_for_report(&report);
            let ts = if report.all_ok() {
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
        let res = self.arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            self.p0_timeout,
            move |_token| {
                let mut report = P0TriadReport {
                    pwup_ok: false,
                    mode_enable_ok: false,
                    fans_auto_ok: false,
                    ec_poisoned: false,
                    errors: Vec::new(),
                };
                // M16 §1.4 / §1.6 order: set_pwup(false, 0) -> set_mode_enable(false) -> set_fans_auto()
                // Isolate each call with catch_unwind so a panic in step 1 never skips steps 2–3.
                match catch_unwind(AssertUnwindSafe(|| hw.set_pwup(false, 0))) {
                    Ok(Ok(())) => report.pwup_ok = true,
                    Ok(Err(e)) => report.errors.push(format!("set_pwup: {e}")),
                    Err(_) => report.errors.push("set_pwup: panicked".to_string()),
                }
                match catch_unwind(AssertUnwindSafe(|| hw.set_mode_enable(false))) {
                    Ok(Ok(())) => report.mode_enable_ok = true,
                    Ok(Err(e)) => report.errors.push(format!("set_mode_enable: {e}")),
                    Err(_) => report.errors.push("set_mode_enable: panicked".to_string()),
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
            if let Some(h) = ec_health {
                st.observed.set_domain_health_preserving_poison("ec", h);
            }
            if let Some(ts) = transition_status {
                let keep_degraded = matches!(
                    *st.transition_status,
                    TransitionStatus::Unknown | TransitionStatus::PartialDegraded
                ) && (st.applied.durability_unknown
                    || st.applied.mode_reapply_pending);
                if ts == TransitionStatus::Unknown {
                    st.mark_unknown_outcome();
                } else if !keep_degraded {
                    *st.transition_status = ts;
                }
            }
        });
    }
}
