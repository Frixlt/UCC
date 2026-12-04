// SPDX-License-Identifier: GPL-3.0-or-later
//! 7-state `LifecycleCoordinator` with P0 EC safety triad (`set_pwup(false, 0)` +
//! `set_mode_enable(false)` + `set_fans_auto()`), `Suspending -> ShuttingDown` handling,
//! idempotent concurrent `shutdown()`, sleep inhibitor release, and `< 250 ms` P0 handoff (`C02`, `C03`).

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

    /// Returns whether startup completed in degraded mode.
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
                | (LifecycleState::Running, LifecycleState::Suspending)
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
    pub fn mark_running(&self, degraded: bool) -> Result<u64, LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !Self::is_valid_transition(inner.phase, LifecycleState::Running) {
            return Err(LifecycleError::InvalidTransition {
                from: inner.phase,
                to: LifecycleState::Running,
            });
        }
        let epoch = self
            .arbiter
            .claim_ownership()
            .map_err(|_| LifecycleError::EcPoisoned)?;
        inner.phase = LifecycleState::Running;
        inner.sleep_inhibitor_held = true;
        inner.startup_degraded = degraded;
        let status = if degraded {
            TransitionStatus::PartialDegraded
        } else {
            TransitionStatus::Converged
        };
        self.publish_state_locked(
            LifecycleState::Running,
            OwnershipState::Claimed(epoch),
            epoch,
            None,
            Some(status),
        );
        Ok(epoch)
    }

    /// Transitions `Running -> Suspending -> Suspended`, executing the P0 EC triad and
    /// releasing the sleep inhibitor.
    pub fn suspend<H: P0SafetyHardwarePort>(
        &self,
        hw: Arc<H>,
    ) -> Result<P0TriadReport, LifecycleError> {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !Self::is_valid_transition(inner.phase, LifecycleState::Suspending) {
                return Err(LifecycleError::InvalidTransition {
                    from: inner.phase,
                    to: LifecycleState::Suspending,
                });
            }
            inner.phase = LifecycleState::Suspending;
            let epoch = self.arbiter.engage_p0_fence(OwnershipState::Revoking(0));
            self.publish_state_locked(
                LifecycleState::Suspending,
                OwnershipState::Revoking(epoch),
                epoch,
                None,
                None,
            );
        }

        let report = self.execute_p0_triad(hw);

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Only advance to Suspended if shutdown() did not pre-empt Suspending -> ShuttingDown.
            if inner.phase == LifecycleState::Suspending {
                inner.phase = LifecycleState::Suspended;
                inner.sleep_inhibitor_held = false;
                let (own, epoch) = self.arbiter.release_ownership(OwnershipState::Fenced(0));
                let ec_health = Self::ec_health_for_report(&report);
                let ts = if report.all_ok() {
                    None
                } else {
                    Some(TransitionStatus::Unknown)
                };
                self.publish_state_locked(LifecycleState::Suspended, own, epoch, ec_health, ts);
            }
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
        let epoch = self.arbiter.current_epoch();
        let own = self.arbiter.ownership();
        self.publish_state_locked(LifecycleState::Resuming, own, epoch, None, None);
        Ok(())
    }

    /// Transitions ANY active state (including `Suspending` / `Suspended`) -> `ShuttingDown -> Stopped`,
    /// releasing the sleep inhibitor immediately, executing the P0 EC triad once, and stopping workers.
    ///
    /// Concurrent or repeated calls are idempotent and return the actual `P0TriadReport` (`C02`).
    pub fn shutdown<H: P0SafetyHardwarePort>(&self, hw: Arc<H>) -> P0TriadReport {
        {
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
            inner.phase = LifecycleState::ShuttingDown;
            inner.sleep_inhibitor_held = false;
            let epoch = self.arbiter.engage_p0_fence(OwnershipState::Revoking(0));
            self.publish_state_locked(
                LifecycleState::ShuttingDown,
                OwnershipState::Revoking(epoch),
                epoch,
                None,
                None,
            );
        }

        let report = self.execute_p0_triad(hw);
        self.arbiter.shutdown_workers();

        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.phase = LifecycleState::Stopped;
            inner.sleep_inhibitor_held = false;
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
            inner.shutdown_report = Some(report.clone());
            self.shutdown_cv.notify_all();
        }

        report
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
                match hw.set_pwup(false, 0) {
                    Ok(()) => report.pwup_ok = true,
                    Err(e) => report.errors.push(format!("set_pwup: {e}")),
                }
                match hw.set_mode_enable(false) {
                    Ok(()) => report.mode_enable_ok = true,
                    Err(e) => report.errors.push(format!("set_mode_enable: {e}")),
                }
                match hw.set_fans_auto() {
                    Ok(()) => report.fans_auto_ok = true,
                    Err(e) => report.errors.push(format!("set_fans_auto: {e}")),
                }
                report
            },
        );

        match res {
            Ok(report) => report,
            Err(ArbiterError::TimedOut { .. } | ArbiterError::DomainPoisoned { .. }) => {
                P0TriadReport {
                    pwup_ok: false,
                    mode_enable_ok: false,
                    fans_auto_ok: false,
                    ec_poisoned: true,
                    errors: vec!["EC worker wedged/poisoned during P0 handoff".to_string()],
                }
            }
            Err(other) => P0TriadReport {
                pwup_ok: false,
                mode_enable_ok: false,
                fans_auto_ok: false,
                ec_poisoned: false,
                errors: vec![other.to_string()],
            },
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
                st.observed.domain_health.insert("ec".to_string(), h);
            }
            if let Some(ts) = transition_status {
                *st.transition_status = ts;
            }
        });
    }
}
