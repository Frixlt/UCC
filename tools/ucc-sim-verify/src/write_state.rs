// SPDX-License-Identifier: GPL-3.0-or-later
//! 11-state `WriteState` transaction machine and stateful `10..=50` operation sequence runner.
//!
//! Enforces:
//! 1. Strict transition closure across the 11 states.
//! 2. Safety invariant: `WriteState::RolledBack` is NEVER reachable once any uncertain or failed
//!    compensation state (`OutcomeUnknown`, `CompensationUnknown`, `CompensationFailed`,
//!    `CompensationConflict`) has been entered in the current transaction epoch.

use crate::prng::{DetRng, Shrink};

/// All 11 states of the profile/hardware write transaction machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WriteState {
    Idle,
    Pending,
    Dispatched,
    Applied,
    OutcomeUnknown,
    RollingBack,
    RolledBack,
    CompensationUnknown,
    CompensationFailed,
    CompensationConflict,
    SafeAuto,
}

impl WriteState {
    /// Complete enumeration of all 11 states.
    pub const ALL: [Self; 11] = [
        Self::Idle,
        Self::Pending,
        Self::Dispatched,
        Self::Applied,
        Self::OutcomeUnknown,
        Self::RollingBack,
        Self::RolledBack,
        Self::CompensationUnknown,
        Self::CompensationFailed,
        Self::CompensationConflict,
        Self::SafeAuto,
    ];

    /// Returns `true` if this state represents an uncertain or failed compensation outcome
    /// that forbids claiming a clean `RolledBack` state.
    #[must_use]
    pub const fn is_uncertain_or_failed_compensation(self) -> bool {
        matches!(
            self,
            Self::OutcomeUnknown
                | Self::CompensationUnknown
                | Self::CompensationFailed
                | Self::CompensationConflict
        )
    }
}

/// Outcome of a `Reconcile` step on an uncertain or failed transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReconcileOutcome {
    /// Hardware readback confirmed the desired state was applied.
    ConfirmedApplied,
    /// Hardware readback confirmed rollback succeeded (only legal if no uncertain flag tainted epoch).
    ConfirmedRolledBack,
    /// Compensation readback timed out / remains unknown.
    StillUnknown,
    /// Compensation write failed with a transient/permanent error.
    Failed,
    /// Hardware state conflicts with both prior and target snapshots.
    Conflict,
}

/// Stateful operations applied to the `WriteState` machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WriteOp {
    Dispatch,
    Ack,
    Timeout,
    ThermalOverride,
    Suspend,
    Resume,
    StartRollback,
    Reconcile(ReconcileOutcome),
    ResetSafeAuto,
}

impl WriteOp {
    /// Generates a random operation using `DetRng`.
    pub fn random(rng: &mut DetRng) -> Self {
        match rng.gen_range_usize(13) {
            12 => Self::StartRollback,
            0 => Self::Dispatch,
            1 => Self::Ack,
            2 => Self::Timeout,
            3 => Self::ThermalOverride,
            4 => Self::Suspend,
            5 => Self::Resume,
            6 => Self::ResetSafeAuto,
            7 => Self::Reconcile(ReconcileOutcome::ConfirmedApplied),
            8 => Self::Reconcile(ReconcileOutcome::ConfirmedRolledBack),
            9 => Self::Reconcile(ReconcileOutcome::StillUnknown),
            10 => Self::Reconcile(ReconcileOutcome::Failed),
            _ => Self::Reconcile(ReconcileOutcome::Conflict),
        }
    }
}

impl Shrink for WriteOp {
    fn shrink(&self) -> Vec<Self> {
        match self {
            Self::Dispatch => Vec::new(),
            _ => vec![Self::Dispatch],
        }
    }
}

/// Stateful wrapper tracking the current `WriteState`, suspension flag, and epoch taint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteStateMachine {
    pub state: WriteState,
    pub suspended: bool,
    /// Set to `true` whenever `OutcomeUnknown`, `CompensationUnknown`, `CompensationFailed`,
    /// or `CompensationConflict` occurs in the current transaction epoch.
    /// Cleared only on `ResetSafeAuto` or starting a new clean transaction from `Idle`/`Applied`/`RolledBack`.
    pub epoch_uncertain_taint: bool,
    pub steps_executed: usize,
}

impl Default for WriteStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteStateMachine {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: WriteState::Idle,
            suspended: false,
            epoch_uncertain_taint: false,
            steps_executed: 0,
        }
    }

    /// Applies one operation and returns the resulting `WriteState`.
    ///
    /// Every `(WriteState, WriteOp)` pair is total and closed within `WriteState::ALL`.
    pub fn apply(&mut self, op: WriteOp) -> WriteState {
        self.steps_executed += 1;

        match op {
            WriteOp::ResetSafeAuto => {
                self.state = WriteState::SafeAuto;
                self.epoch_uncertain_taint = false;
            }
            WriteOp::ThermalOverride => {
                // Hardware thermal override immediately forces SafeAuto (fail-safe).
                self.state = WriteState::SafeAuto;
                self.epoch_uncertain_taint = false;
            }
            WriteOp::Suspend => {
                self.suspended = true;
                match self.state {
                    WriteState::Pending | WriteState::Dispatched => {
                        // In-flight write interrupted by suspend -> OutcomeUnknown.
                        self.state = WriteState::OutcomeUnknown;
                        self.epoch_uncertain_taint = true;
                    }
                    WriteState::RollingBack => {
                        self.state = WriteState::CompensationUnknown;
                        self.epoch_uncertain_taint = true;
                    }
                    _ => {}
                }
            }
            WriteOp::Resume => {
                self.suspended = false;
                if self.state == WriteState::SafeAuto {
                    self.state = WriteState::Idle;
                    self.epoch_uncertain_taint = false;
                }
            }
            WriteOp::Dispatch => {
                if !self.suspended {
                    match self.state {
                        WriteState::Idle | WriteState::Applied | WriteState::RolledBack => {
                            self.state = WriteState::Pending;
                            self.epoch_uncertain_taint = false;
                        }
                        WriteState::Pending => {
                            self.state = WriteState::Dispatched;
                        }
                        WriteState::SafeAuto => {
                            self.state = WriteState::Pending;
                            self.epoch_uncertain_taint = false;
                        }
                        _ => {
                            // Cannot dispatch over an unresolved/unknown/failed transaction.
                        }
                    }
                }
            }
            WriteOp::StartRollback => {
                if !self.suspended && self.state == WriteState::OutcomeUnknown {
                    // Transition OutcomeUnknown -> RollingBack while preserving epoch_uncertain_taint
                    // so subsequent Ack/ConfirmedRolledBack escalates to SafeAuto, never RolledBack.
                    self.state = WriteState::RollingBack;
                    self.epoch_uncertain_taint = true;
                }
            }
            WriteOp::Ack => match self.state {
                WriteState::Pending => {
                    self.state = WriteState::Dispatched;
                }
                WriteState::Dispatched => {
                    self.state = WriteState::Applied;
                }
                WriteState::RollingBack => {
                    // CRITICAL INVARIANT: never transition to RolledBack if epoch is tainted!
                    if self.epoch_uncertain_taint {
                        self.state = WriteState::SafeAuto;
                        self.epoch_uncertain_taint = false;
                    } else {
                        self.state = WriteState::RolledBack;
                    }
                }
                _ => {}
            },
            WriteOp::Timeout => match self.state {
                WriteState::Pending => {
                    // Timed out before hardware dispatch -> clean rollback path.
                    self.state = WriteState::RollingBack;
                }
                WriteState::Dispatched => {
                    // Timed out after dispatch -> hardware outcome is unknown!
                    self.state = WriteState::OutcomeUnknown;
                    self.epoch_uncertain_taint = true;
                }
                WriteState::RollingBack => {
                    self.state = WriteState::CompensationUnknown;
                    self.epoch_uncertain_taint = true;
                }
                _ => {}
            },
            WriteOp::Reconcile(outcome) if !self.suspended => match self.state {
                WriteState::CompensationConflict
                | WriteState::CompensationUnknown
                | WriteState::CompensationFailed => {
                    // C04: CompensationConflict / CompensationUnknown / CompensationFailed are
                    // terminal for Reconcile; only explicit ResetSafeAuto or ThermalOverride leaves them.
                    self.epoch_uncertain_taint = true;
                }
                WriteState::OutcomeUnknown => {
                    self.epoch_uncertain_taint = true;
                    match outcome {
                        ReconcileOutcome::ConfirmedApplied => {
                            self.state = WriteState::Applied;
                            self.epoch_uncertain_taint = false;
                        }
                        ReconcileOutcome::ConfirmedRolledBack => {
                            // Because the epoch was tainted by OutcomeUnknown/Compensation*,
                            // we MUST NOT report a clean RolledBack; escalate to SafeAuto instead.
                            self.state = WriteState::SafeAuto;
                            self.epoch_uncertain_taint = false;
                        }
                        ReconcileOutcome::StillUnknown => {
                            self.state = WriteState::CompensationUnknown;
                        }
                        ReconcileOutcome::Failed => {
                            self.state = WriteState::CompensationFailed;
                        }
                        ReconcileOutcome::Conflict => {
                            self.state = WriteState::CompensationConflict;
                        }
                    }
                }
                WriteState::RollingBack => match outcome {
                    ReconcileOutcome::ConfirmedRolledBack if !self.epoch_uncertain_taint => {
                        self.state = WriteState::RolledBack;
                    }
                    ReconcileOutcome::ConfirmedRolledBack => {
                        self.state = WriteState::SafeAuto;
                        self.epoch_uncertain_taint = false;
                    }
                    ReconcileOutcome::ConfirmedApplied => {
                        self.state = WriteState::Applied;
                        self.epoch_uncertain_taint = false;
                    }
                    ReconcileOutcome::StillUnknown => {
                        self.state = WriteState::CompensationUnknown;
                        self.epoch_uncertain_taint = true;
                    }
                    ReconcileOutcome::Failed => {
                        self.state = WriteState::CompensationFailed;
                        self.epoch_uncertain_taint = true;
                    }
                    ReconcileOutcome::Conflict => {
                        self.state = WriteState::CompensationConflict;
                        self.epoch_uncertain_taint = true;
                    }
                },
                _ => {}
            },
            WriteOp::Reconcile(_) => {}
        }

        if self.state.is_uncertain_or_failed_compensation() {
            self.epoch_uncertain_taint = true;
        }

        self.state
    }

    /// Checks the core `WriteState` safety invariants at the current step.
    pub fn check_invariants(&self) -> Result<(), String> {
        if self.suspended
            && matches!(
                self.state,
                WriteState::Pending | WriteState::Dispatched | WriteState::RollingBack
            )
        {
            return Err(format!(
                "suspended system forbids in-flight WriteState::{:?}",
                self.state
            ));
        }
        if !WriteState::ALL.contains(&self.state) {
            return Err(format!(
                "state {:?} outside closed 11-state set",
                self.state
            ));
        }
        if self.state == WriteState::RolledBack && self.epoch_uncertain_taint {
            return Err(
                "INVARIANT VIOLATION: RolledBack reached while epoch_uncertain_taint is true"
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// Generates a deterministic sequence of `10..=50` operations.
pub fn gen_op_sequence(rng: &mut DetRng) -> Vec<WriteOp> {
    let len = rng.gen_inclusive_usize(10, 50);
    (0..len).map(|_| WriteOp::random(rng)).collect()
}
