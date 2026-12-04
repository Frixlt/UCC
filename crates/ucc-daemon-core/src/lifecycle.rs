// SPDX-License-Identifier: GPL-3.0-or-later
//! `LifecycleCoordinator` managing the 7-state `LifecycleState` machine, `Suspending -> ShuttingDown`,
//! and the P0 EC safety triad (`set_pwup(false, 0)` + `set_fans_auto()` + `set_mode_enable(false)`)
//! (`M16 §1.6`, `C02`, `C03`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use ucc_contracts::{LifecycleState, OwnershipState};

use crate::arbiter::{ArbiterError, ArbiterPriority, HardwareArbiter, HardwareDomain};
use crate::state::{StateStore, TransitionStatus};

/// Hardware port invoked exclusively on `HardwareDomain::Ec` for the P0 safety triad (`M16 §1.6`).
pub trait P0SafetyHardwarePort: Send + Sync + 'static {
    fn set_pwup(&self, enable: bool, level: u8) -> Result<(), String>;
    fn set_fans_auto(&self) -> Result<(), String>;
    fn set_mode_enable(&self, enable: bool) -> Result<(), String>;
}

/// Outcome of executing the P0 EC safety triad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P0TriadReport {
    pub pwup_ok: bool,
    pub fans_auto_ok: bool,
    pub mode_enable_ok: bool,
    pub ec_poisoned: bool,
    pub errors: Vec<String>,
}

impl P0TriadReport {
    /// Returns `true` iff all 3 P0 EC calls succeeded.
    #[must_use]
    pub const fn all_ok(&self) -> bool {
        self.pwup_ok && self.fans_auto_ok && self.mode_enable_ok && !self.ec_poisoned
    }
}

/// Lifecycle transition error.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LifecycleError {
    #[error("illegal lifecycle transition {from:?} -> {to:?}")]
    IllegalTransition {
        from: LifecycleState,
        to: LifecycleState,
    },
}

#[derive(Debug)]
struct LifecycleInner {
    phase: LifecycleState,
    sleep_inhibitor_held: bool,
    startup_degraded: bool,
}

/// Coordinates daemon lifecycle transitions and P0 EC handoff (`M16 §1.6`, `C02`).
pub struct LifecycleCoordinator {
    inner: Mutex<LifecycleInner>,
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    p0_timeout: Duration,
}

impl LifecycleCoordinator {
    /// Creates a new `LifecycleCoordinator` starting in `LifecycleState::Starting`.
    #[must_use]
    pub fn new(
        arbiter: Arc<HardwareArbiter>,
        state_store: Arc<StateStore>,
        p0_timeout: Duration,
    ) -> Self {
        Self {
            inner: Mutex::new(LifecycleInner {
                phase: LifecycleState::Starting,
                sleep_inhibitor_held: false,
                startup_degraded: false,
            }),
            arbiter,
            state_store,
            p0_timeout,
        }
    }

    /// Returns the current `LifecycleState`.
    #[must_use]
    pub fn phase(&self) -> LifecycleState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    /// Returns whether the logind sleep inhibitor FD is currently held.
    #[must_use]
    pub fn sleep_inhibitor_held(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sleep_inhibitor_held
    }

    /// Validates whether `from -> to` is permitted by `C02` / `M16 §1.6`.
    #[must_use]
    pub const fn is_valid_transition(from: LifecycleState, to: LifecycleState) -> bool {
        matches!(
            (from, to),
            (
                LifecycleState::Starting,
                LifecycleState::Running | LifecycleState::ShuttingDown
            ) | (
                LifecycleState::Running,
                LifecycleState::Suspending | LifecycleState::ShuttingDown
            ) | (
                LifecycleState::Suspending,
                LifecycleState::Suspended | LifecycleState::ShuttingDown
            ) | (
                LifecycleState::Suspended,
                LifecycleState::Resuming | LifecycleState::ShuttingDown
            ) | (
                LifecycleState::Resuming,
                LifecycleState::Running | LifecycleState::ShuttingDown
            ) | (
                LifecycleState::ShuttingDown,
                LifecycleState::ShuttingDown | LifecycleState::Stopped
            )
        )
    }

    /// Transitions `Starting -> Running` (or `Resuming -> Running`), claiming ownership and
    /// acquiring the sleep inhibitor.
    pub fn mark_running(&self, degraded: bool) -> Result<u64, LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !Self::is_valid_transition(inner.phase, LifecycleState::Running) {
            return Err(LifecycleError::IllegalTransition {
                from: inner.phase,
                to: LifecycleState::Running,
            });
        }
        let epoch = self.arbiter.claim_ownership();
        inner.phase = LifecycleState::Running;
        inner.sleep_inhibitor_held = true;
        inner.startup_degraded = degraded;
        drop(inner);

        self.publish_lifecycle(
            LifecycleState::Running,
            OwnershipState::Claimed(epoch),
            epoch,
        );
        Ok(epoch)
    }

    /// Transitions `Running -> Suspending`, fences P1–P4, executes the P0 EC safety triad,
    /// and transitions to `Suspended` (unless `ShuttingDown` preempted it).
    pub fn suspend<H: P0SafetyHardwarePort>(
        &self,
        hw: Arc<H>,
    ) -> Result<P0TriadReport, LifecycleError> {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !Self::is_valid_transition(inner.phase, LifecycleState::Suspending) {
                return Err(LifecycleError::IllegalTransition {
                    from: inner.phase,
                    to: LifecycleState::Suspending,
                });
            }
            inner.phase = LifecycleState::Suspending;
        }
        let epoch = self.arbiter.engage_p0_fence(OwnershipState::Fenced(0));
        self.publish_lifecycle(
            LifecycleState::Suspending,
            OwnershipState::Fenced(epoch),
            epoch,
        );

        let report = self.execute_p0_triad(hw);

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.phase == LifecycleState::Suspending {
            inner.phase = LifecycleState::Suspended;
            inner.sleep_inhibitor_held = false;
            drop(inner);
            self.publish_lifecycle(
                LifecycleState::Suspended,
                OwnershipState::Fenced(epoch),
                epoch,
            );
        }
        Ok(report)
    }

    /// Transitions `Suspended -> Resuming` before startup priming and `mark_running()`.
    pub fn begin_resume(&self) -> Result<(), LifecycleError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !Self::is_valid_transition(inner.phase, LifecycleState::Resuming) {
            return Err(LifecycleError::IllegalTransition {
                from: inner.phase,
                to: LifecycleState::Resuming,
            });
        }
        inner.phase = LifecycleState::Resuming;
        let epoch = self.arbiter.current_epoch();
        drop(inner);
        self.publish_lifecycle(LifecycleState::Resuming, self.arbiter.ownership(), epoch);
        Ok(())
    }

    /// Idempotent P0 shutdown (`Any active state -> ShuttingDown -> Stopped`), including
    /// `Suspending -> ShuttingDown` and `Suspended -> ShuttingDown` (releasing sleep inhibitor
    /// immediately) and executing the P0 EC triad (`set_pwup(false, 0)` + `set_fans_auto()` +
    /// `set_mode_enable(false)`).
    pub fn shutdown<H: P0SafetyHardwarePort>(&self, hw: Arc<H>) -> P0TriadReport {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.phase == LifecycleState::Stopped {
                return P0TriadReport {
                    pwup_ok: true,
                    fans_auto_ok: true,
                    mode_enable_ok: true,
                    ec_poisoned: false,
                    errors: Vec::new(),
                };
            }
            inner.phase = LifecycleState::ShuttingDown;
            // Immediately release sleep inhibitor on Suspending/Suspended -> ShuttingDown (`M16 §1.6`).
            inner.sleep_inhibitor_held = false;
        }

        let epoch = self.arbiter.engage_p0_fence(OwnershipState::Revoking(0));
        self.publish_lifecycle(
            LifecycleState::ShuttingDown,
            OwnershipState::Revoking(epoch),
            epoch,
        );

        let report = self.execute_p0_triad(hw);

        let final_ownership = if report.all_ok() {
            OwnershipState::Free
        } else {
            OwnershipState::Fenced(epoch)
        };
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.phase = LifecycleState::Stopped;
        }
        self.publish_lifecycle(LifecycleState::Stopped, final_ownership, epoch);
        report
    }

    fn execute_p0_triad<H: P0SafetyHardwarePort>(&self, hw: Arc<H>) -> P0TriadReport {
        let res = self.arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            self.p0_timeout,
            move |_token| {
                let mut errors = Vec::new();
                let pwup_ok = match hw.set_pwup(false, 0) {
                    Ok(()) => true,
                    Err(e) => {
                        errors.push(format!("set_pwup(false, 0): {e}"));
                        false
                    }
                };
                let fans_auto_ok = match hw.set_fans_auto() {
                    Ok(()) => true,
                    Err(e) => {
                        errors.push(format!("set_fans_auto(): {e}"));
                        false
                    }
                };
                let mode_enable_ok = match hw.set_mode_enable(false) {
                    Ok(()) => true,
                    Err(e) => {
                        errors.push(format!("set_mode_enable(false): {e}"));
                        false
                    }
                };
                P0TriadReport {
                    pwup_ok,
                    fans_auto_ok,
                    mode_enable_ok,
                    ec_poisoned: false,
                    errors,
                }
            },
        );

        match res {
            Ok(report) => report,
            Err(ArbiterError::DomainPoisoned { .. } | ArbiterError::TimedOut { .. }) => {
                self.state_store.commit_transition(|st| {
                    st.observed.domain_health.insert(
                        HardwareDomain::Ec.as_str().to_string(),
                        crate::state::HardwareHealth::Poisoned,
                    );
                    *st.transition_status = TransitionStatus::Unknown;
                });
                P0TriadReport {
                    pwup_ok: false,
                    fans_auto_ok: false,
                    mode_enable_ok: false,
                    ec_poisoned: true,
                    errors: vec!["EcExecutor poisoned or timed out during P0 triad".to_string()],
                }
            }
            Err(err) => P0TriadReport {
                pwup_ok: false,
                fans_auto_ok: false,
                mode_enable_ok: false,
                ec_poisoned: false,
                errors: vec![err.to_string()],
            },
        }
    }

    fn publish_lifecycle(&self, lifecycle: LifecycleState, ownership: OwnershipState, epoch: u64) {
        self.state_store.commit_transition(|st| {
            st.observed.lifecycle = lifecycle;
            st.observed.ownership = ownership;
            st.observed.arbiter_epoch = epoch;
        });
    }
}
