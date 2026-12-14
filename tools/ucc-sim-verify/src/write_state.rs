// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical 11-state `ucc_core::execution::WriteState` transaction machine and stateful
//! `10..=50` operation sequence runner (`C04`, `F-21`).
//!
//! Enforces:
//! 1. Strict transition closure across the canonical 11 states of `ucc_core::execution::WriteState`
//!    (`WriteState::can_transition_to`).
//! 2. `C04` compensation semantics: after retire, `OutcomeUnknown -> CompensationPending ->
//!    Compensated` is permitted and yields `TxOutcome::RolledBack` via `compute_tx_outcome`.
//! 3. Safety invariant: `TxOutcome::RolledBack` is NEVER reported while an entry remains in
//!    `Dispatched`, `ConfirmedApplied`, `OutcomeUnknown`, `CompensationPending`,
//!    `CompensationUnknown`, `CompensationFailed`, or `CompensationConflict`.

pub use ucc_core::execution::{
    compute_tx_outcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
};

use crate::prng::{DetRng, Shrink};

/// Maps a canonical `ucc_core::execution::WriteState` to a dense `0..11` index for deterministic
/// `BTreeSet<usize>` / bitmask coverage tracking (since `WriteState` does not derive `Ord`).
#[must_use]
pub const fn write_state_index(state: WriteState) -> usize {
    match state {
        WriteState::NotStarted => 0,
        WriteState::Dispatched => 1,
        WriteState::ConfirmedApplied => 2,
        WriteState::ConfirmedNotApplied => 3,
        WriteState::OutcomeUnknown => 4,
        WriteState::Superseded => 5,
        WriteState::CompensationPending => 6,
        WriteState::Compensated => 7,
        WriteState::CompensationUnknown => 8,
        WriteState::CompensationFailed => 9,
        WriteState::CompensationConflict => 10,
    }
}

/// Outcome of a `Reconcile` step on a `CompensationPending` write (`C04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReconcileOutcome {
    /// Compensation confirmed by hardware readback (or `live == baseline_value`).
    ConfirmedCompensated,
    /// Compensation timed out / lost reply -> `CompensationUnknown`.
    StillUnknown,
    /// Technical write/readback failure during compensation -> `CompensationFailed`.
    Failed,
    /// External/thermal EC override (`live != target && live != baseline`) -> `CompensationConflict`.
    Conflict,
}

/// Stateful operations applied to the canonical `WriteState` machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WriteOp {
    Dispatch,
    Ack,
    RejectBeforeStart,
    Supersede,
    Timeout,
    ThermalOverride,
    Suspend,
    Resume,
    StartCompensation,
    Reconcile(ReconcileOutcome),
    ResetSafeAuto,
}

impl WriteOp {
    /// Generates a random operation using `DetRng`.
    pub fn random(rng: &mut DetRng) -> Self {
        match rng.gen_range_usize(14) {
            0 => Self::Dispatch,
            1 => Self::Ack,
            2 => Self::RejectBeforeStart,
            3 => Self::Supersede,
            4 => Self::Timeout,
            5 => Self::ThermalOverride,
            6 => Self::Suspend,
            7 => Self::Resume,
            8 => Self::StartCompensation,
            9 => Self::ResetSafeAuto,
            10 => Self::Reconcile(ReconcileOutcome::ConfirmedCompensated),
            11 => Self::Reconcile(ReconcileOutcome::StillUnknown),
            12 => Self::Reconcile(ReconcileOutcome::Failed),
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

/// Stateful wrapper tracking the canonical `ucc_core::execution::WriteState`, suspension flag,
/// retire status, and authoritative `TxOutcome` computed via `ucc_core::execution::compute_tx_outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteStateMachine {
    pub state: WriteState,
    pub suspended: bool,
    pub retired: bool,
    pub tx_outcome: TxOutcome,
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
            state: WriteState::NotStarted,
            suspended: false,
            retired: false,
            tx_outcome: TxOutcome::Unknown,
            steps_executed: 0,
        }
    }

    /// Builds a single-entry `JournalEntry` reflecting `self.state` for `compute_tx_outcome`.
    #[must_use]
    pub fn journal_entry(&self) -> JournalEntry {
        JournalEntry {
            op_id: OpId(self.steps_executed as u64),
            resource: ResourceKey::new("fan_duty_0"),
            expected_resource_rev: 1,
            baseline_value: ResourceValue::U64(30),
            target_value: ResourceValue::U64(75),
            state: self.state,
        }
    }

    fn compute_single_outcome(&self) -> TxOutcome {
        let entry = JournalEntry {
            op_id: OpId(self.steps_executed as u64),
            resource: ResourceKey(String::new()),
            expected_resource_rev: 1,
            baseline_value: ResourceValue::U64(30),
            target_value: ResourceValue::U64(75),
            state: self.state,
        };
        compute_tx_outcome(&[entry])
    }

    fn refresh_outcome(&mut self) {
        self.tx_outcome = self.compute_single_outcome();
    }

    /// Transitions within the current transaction epoch, enforcing `WriteState::can_transition_to`.
    fn transition_in_epoch(&mut self, next: WriteState) {
        assert!(
            self.state.can_transition_to(next),
            "illegal canonical WriteState transition {:?} -> {:?}",
            self.state,
            next
        );
        self.state = next;
    }

    /// Applies one operation and returns the resulting canonical `WriteState`.
    ///
    /// Every intra-epoch transition is checked against `ucc_core::execution::WriteState::can_transition_to`.
    pub fn apply(&mut self, op: WriteOp) -> WriteState {
        self.steps_executed += 1;

        match op {
            WriteOp::ResetSafeAuto | WriteOp::ThermalOverride => {
                // Start a fresh safe transaction epoch at NotStarted.
                self.state = WriteState::NotStarted;
                self.retired = false;
            }
            WriteOp::Suspend => {
                self.suspended = true;
                match self.state {
                    WriteState::Dispatched => {
                        self.transition_in_epoch(WriteState::OutcomeUnknown);
                        self.retired = true;
                    }
                    WriteState::CompensationPending => {
                        self.transition_in_epoch(WriteState::CompensationUnknown);
                        self.retired = true;
                    }
                    _ => {}
                }
            }
            WriteOp::Resume => {
                self.suspended = false;
            }
            WriteOp::Dispatch => {
                if !self.suspended {
                    match self.state {
                        WriteState::NotStarted => {
                            self.transition_in_epoch(WriteState::Dispatched);
                            self.retired = false;
                        }
                        s if s.is_terminal() || s == WriteState::ConfirmedApplied => {
                            // Begin a new clean transaction epoch and dispatch it.
                            self.state = WriteState::NotStarted;
                            self.retired = false;
                            self.transition_in_epoch(WriteState::Dispatched);
                        }
                        _ => {
                            // Cannot start a new dispatch over an in-flight or unresolved write.
                        }
                    }
                }
            }
            WriteOp::RejectBeforeStart => {
                if !self.suspended
                    && matches!(self.state, WriteState::NotStarted | WriteState::Dispatched)
                {
                    self.transition_in_epoch(WriteState::ConfirmedNotApplied);
                    self.retired = true;
                }
            }
            WriteOp::Supersede => {
                if matches!(
                    self.state,
                    WriteState::NotStarted
                        | WriteState::ConfirmedApplied
                        | WriteState::OutcomeUnknown
                ) {
                    self.transition_in_epoch(WriteState::Superseded);
                    self.retired = true;
                }
            }
            WriteOp::StartCompensation => {
                // C04: Conditional compensation may start after retire from ConfirmedApplied or OutcomeUnknown.
                if !self.suspended
                    && self.retired
                    && matches!(
                        self.state,
                        WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
                    )
                {
                    self.transition_in_epoch(WriteState::CompensationPending);
                }
            }
            WriteOp::Ack => {
                if !self.suspended {
                    match self.state {
                        WriteState::Dispatched => {
                            self.transition_in_epoch(WriteState::ConfirmedApplied);
                            self.retired = true;
                        }
                        WriteState::CompensationPending => {
                            // C04: CompensationPending -> Compensated yields TxOutcome::RolledBack.
                            self.transition_in_epoch(WriteState::Compensated);
                            self.retired = true;
                        }
                        _ => {}
                    }
                }
            }
            WriteOp::Timeout => match self.state {
                WriteState::NotStarted => {
                    self.transition_in_epoch(WriteState::ConfirmedNotApplied);
                    self.retired = true;
                }
                WriteState::Dispatched => {
                    self.transition_in_epoch(WriteState::OutcomeUnknown);
                    self.retired = true;
                }
                WriteState::CompensationPending => {
                    self.transition_in_epoch(WriteState::CompensationUnknown);
                    self.retired = true;
                }
                _ => {}
            },
            WriteOp::Reconcile(outcome) if !self.suspended => {
                // C04: terminal compensation outcomes accept no outgoing transitions.
                if self.state == WriteState::CompensationPending {
                    match outcome {
                        ReconcileOutcome::ConfirmedCompensated => {
                            self.transition_in_epoch(WriteState::Compensated);
                            self.retired = true;
                        }
                        ReconcileOutcome::StillUnknown => {
                            self.transition_in_epoch(WriteState::CompensationUnknown);
                            self.retired = true;
                        }
                        ReconcileOutcome::Failed => {
                            self.transition_in_epoch(WriteState::CompensationFailed);
                            self.retired = true;
                        }
                        ReconcileOutcome::Conflict => {
                            self.transition_in_epoch(WriteState::CompensationConflict);
                            self.retired = true;
                        }
                    }
                }
            }
            WriteOp::Reconcile(_) => {}
        }

        self.refresh_outcome();
        self.state
    }

    /// Checks the core `WriteState` / `C04` safety invariants at the current step.
    pub fn check_invariants(&self) -> Result<(), String> {
        if self.suspended
            && matches!(
                self.state,
                WriteState::Dispatched | WriteState::CompensationPending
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
        let expected_outcome = self.compute_single_outcome();
        if self.tx_outcome != expected_outcome {
            return Err(format!(
                "tx_outcome mismatch: stored {:?} != compute_tx_outcome {:?}",
                self.tx_outcome, expected_outcome
            ));
        }
        if self.tx_outcome == TxOutcome::RolledBack && !self.state.allows_rolled_back_outcome() {
            return Err(format!(
                "INVARIANT VIOLATION: TxOutcome::RolledBack reported for disallowed state {:?}",
                self.state
            ));
        }
        Ok(())
    }
}

/// Generates a deterministic sequence of `10..=50` operations.
pub fn gen_op_sequence(rng: &mut DetRng) -> Vec<WriteOp> {
    let len = rng.gen_inclusive_usize(10, 50);
    (0..len).map(|_| WriteOp::random(rng)).collect()
}
