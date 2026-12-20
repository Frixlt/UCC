// SPDX-License-Identifier: GPL-3.0-or-later
//! Formal execution, transaction journal, command port, and domain lifecycle contracts
//! per Master Plan §2.1, §2.2 and normative contracts `C01`, `C02`, `C04`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::clock::OpDeadline;

/// Unique operation identifier within a command/transaction stream.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct OpId(pub u64);

/// Stable identifier of a managed hardware or system resource.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ResourceKey(pub String);

impl ResourceKey {
    /// Creates a new `ResourceKey`.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Typed value written to or observed from a managed resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResourceValue {
    Bool(bool),
    U64(u64),
    I64(i64),
    Bytes(Vec<u8>),
    Text(String),
}

/// Provenance tag describing which actor originated a write (`C04`, Master Plan §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WriteOrigin {
    User,
    Profile(u64),
    Reconciler,
    Compensation(u64),
    SafetyP0,
}

/// Closed 11-state lifecycle of a single transactional write (`C04`, Master Plan §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WriteState {
    /// Planned in `TxJournal`, not yet sent to `CommandPort`.
    NotStarted,
    /// Accepted by `CommandPort::dispatch` (`OpReceipt` issued), outcome still unknown.
    Dispatched,
    /// Write succeeded and was confirmed by hardware readback.
    ConfirmedApplied,
    /// Rejected, unsupported, or cancelled prior to any hardware mutation (0 writes).
    ConfirmedNotApplied,
    /// Timeout, lost reply, `AlreadyInFlight`, or readback failure after dispatch.
    OutcomeUnknown,
    /// Superseded by a newer transaction (`StaleRev`); compensation must not run.
    Superseded,
    /// Conditional compensation started after retire (`C04`).
    CompensationPending,
    /// Compensation confirmed by readback (or `live == baseline_value`).
    Compensated,
    /// Timeout, lost reply, or shutdown wait expiry during compensation itself.
    CompensationUnknown,
    /// Terminal technical write/readback failure during compensation (new compensation attempt required).
    CompensationFailed,
    /// External/thermal EC override (`live != target && live != baseline`; non-retryable).
    CompensationConflict,
}

impl WriteState {
    /// All 11 variants of `WriteState` for exhaustive transition verification.
    pub const ALL: [WriteState; 11] = [
        Self::NotStarted,
        Self::Dispatched,
        Self::ConfirmedApplied,
        Self::ConfirmedNotApplied,
        Self::OutcomeUnknown,
        Self::Superseded,
        Self::CompensationPending,
        Self::Compensated,
        Self::CompensationUnknown,
        Self::CompensationFailed,
        Self::CompensationConflict,
    ];

    /// Validates whether transitioning from `self` to `next` is permitted by the closed
    /// `WriteState` transition graph (Master Plan §2.1, `B-4`).
    #[must_use]
    pub const fn can_transition_to(&self, next: WriteState) -> bool {
        matches!(
            (self, next),
            (
                Self::NotStarted,
                Self::Dispatched | Self::ConfirmedNotApplied | Self::Superseded
            ) | (
                Self::Dispatched,
                Self::ConfirmedApplied | Self::ConfirmedNotApplied | Self::OutcomeUnknown
            ) | (
                Self::ConfirmedApplied | Self::OutcomeUnknown,
                Self::CompensationPending | Self::Superseded
            ) | (
                Self::CompensationPending,
                Self::Compensated
                    | Self::CompensationUnknown
                    | Self::CompensationFailed
                    | Self::CompensationConflict
            )
        )
    }

    /// Returns `true` if `self` has no outgoing transitions in the `WriteState` graph.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::ConfirmedNotApplied
                | Self::Superseded
                | Self::Compensated
                | Self::CompensationUnknown
                | Self::CompensationFailed
                | Self::CompensationConflict
        )
    }

    /// Returns `true` only if this entry state is compatible with a `TxOutcome::RolledBack`
    /// transaction verdict.
    ///
    /// Per Master Plan §2.1, `RolledBack` is forbidden whenever any entry remains in
    /// `Dispatched`, `ConfirmedApplied`, `OutcomeUnknown`, `Superseded`, `CompensationPending`,
    /// `CompensationUnknown`, `CompensationFailed`, or `CompensationConflict`.
    #[must_use]
    pub const fn allows_rolled_back_outcome(&self) -> bool {
        matches!(
            self,
            Self::NotStarted | Self::ConfirmedNotApplied | Self::Compensated
        )
    }
}

/// Outcome of a compare-and-swap / conditional compensation step (`C04`, Master Plan §2.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CasOutcome {
    /// `live == target_value` was atomically replaced with `baseline_value`.
    Swapped,
    /// `live == baseline_value`; no write required.
    AlreadyBaseline,
    /// `live != target_value && live != baseline_value` (external/firmware override).
    Conflict { observed: ResourceValue },
    /// Superseded by a newer transaction (`expected_resource_rev` is stale).
    StaleRev { actual_rev: u64 },
    /// Underlying hardware or transport failure.
    Failed(String),
}

/// Single write intent and its current `WriteState` inside `TxJournal` (Master Plan §2.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub op_id: OpId,
    pub resource: ResourceKey,
    pub expected_resource_rev: u64,
    pub baseline_value: ResourceValue,
    pub target_value: ResourceValue,
    pub state: WriteState,
}

/// Aggregate outcome of a multi-entry hardware transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TxOutcome {
    /// Every journal entry was confirmed applied.
    Committed,
    /// Every applied or uncertain write was verified compensated (or never started/applied).
    RolledBack,
    /// Some writes remain applied or failed/conflicted during compensation, with no unknown states.
    PartiallyApplied,
    /// At least one entry is in an unknown or unresolved in-flight state.
    Unknown,
}

/// Computes the authoritative `TxOutcome` from a slice of `JournalEntry` records in a single pass.
///
/// Safety invariants (Master Plan §2.1, `P0-01`):
/// - Never returns `TxOutcome::RolledBack` if any entry is in `OutcomeUnknown`,
///   `CompensationUnknown`, `CompensationFailed`, `CompensationConflict`, `Dispatched`,
///   `ConfirmedApplied`, or `CompensationPending`.
/// - Never falsely returns `TxOutcome::RolledBack` when any entry is `Superseded`
///   (returns `TxOutcome::PartiallyApplied`), or when every entry is still `NotStarted`
///   (returns `TxOutcome::Unknown`).
#[must_use]
pub fn compute_tx_outcome(entries: &[JournalEntry]) -> TxOutcome {
    if entries.is_empty() {
        return TxOutcome::Committed;
    }

    let mut all_confirmed_applied = true;
    let mut all_allow_rolled_back = true;
    let mut has_compensated = false;
    let mut has_confirmed_not_applied = false;
    let mut has_superseded = false;

    for entry in entries {
        match entry.state {
            WriteState::ConfirmedApplied => {
                all_allow_rolled_back = false;
            }
            WriteState::Dispatched
            | WriteState::OutcomeUnknown
            | WriteState::CompensationPending
            | WriteState::CompensationUnknown => {
                return TxOutcome::Unknown;
            }
            WriteState::CompensationFailed | WriteState::CompensationConflict => {
                all_confirmed_applied = false;
                all_allow_rolled_back = false;
            }
            WriteState::Compensated => {
                all_confirmed_applied = false;
                has_compensated = true;
            }
            WriteState::ConfirmedNotApplied => {
                all_confirmed_applied = false;
                has_confirmed_not_applied = true;
            }
            WriteState::Superseded => {
                all_confirmed_applied = false;
                has_superseded = true;
            }
            WriteState::NotStarted => {
                all_confirmed_applied = false;
            }
        }
    }

    if all_confirmed_applied {
        return TxOutcome::Committed;
    }

    if all_allow_rolled_back {
        if has_superseded {
            return TxOutcome::PartiallyApplied;
        }
        if !has_compensated && !has_confirmed_not_applied {
            return TxOutcome::Unknown;
        }
        return TxOutcome::RolledBack;
    }

    TxOutcome::PartiallyApplied
}

/// Execution offload lanes used for backpressure and quiescence budgets (Master Plan §2.2, §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OffloadLane {
    Read,
    Misc,
    Lighting,
    Display,
    Charging,
    Profile,
    PowerGpu,
    Cooler,
}

/// Structured rejection returned by `CommandPort::dispatch` (Master Plan §2.2, `P0-05`).
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum DispatchReject {
    #[error("backpressure on lane {lane:?} (limit {limit})")]
    Backpressure { lane: OffloadLane, limit: usize },
    #[error("stale owner generation: expected {expected}, actual {actual}")]
    StaleGeneration { expected: u64, actual: u64 },
    #[error("unauthorized command dispatch")]
    Unauthorized,
    #[error("runtime is suspending")]
    Suspending,
    #[error("runtime is resuming")]
    Resuming,
    #[error("runtime is shutting down")]
    RuntimeShuttingDown,
}

/// Receipt returned when `CommandPort::dispatch` accepts an `EffectCommand` (Master Plan §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OpReceipt {
    pub op_id: OpId,
    pub owner_generation: u64,
    pub deadline: OpDeadline,
}

/// Result of attempting to cancel an operation via `CommandPort::cancel` (Master Plan §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CancelOutcome {
    CancelledBeforeStart,
    InFlightCancelRequested,
    AlreadyCompleted,
    NotFound,
}

/// Authorization token binding a principal to an owner generation (`C01`, `C06`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AuthToken {
    pub principal: String,
    pub generation: u64,
}

/// Hardware effect command submitted to a `CommandPort` (Master Plan §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectCommand {
    pub op_id: OpId,
    pub lane: OffloadLane,
    pub resource: ResourceKey,
    pub target: ResourceValue,
    pub deadline: OpDeadline,
}

/// Formal command execution port (`C01`, Master Plan §2.2).
///
/// `dispatch` never returns `()`: it must either issue an `OpReceipt` or a typed `DispatchReject`.
pub trait CommandPort: Send + Sync {
    fn dispatch(&self, cmd: EffectCommand, auth: AuthToken) -> Result<OpReceipt, DispatchReject>;
    fn cancel(&self, op_id: OpId) -> CancelOutcome;
}

/// Domain/process lifecycle state (`C02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LifecycleState {
    Starting,
    Running,
    Suspending,
    Suspended,
    Resuming,
    ShuttingDown,
    Stopped,
}

/// Physical domain ownership and fencing state (`C01`, `C02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OwnershipState {
    Free,
    Claimed(u64),
    Revoking(u64),
    Fenced(u64),
}

impl OwnershipState {
    /// Returns the owner generation associated with this state, if any.
    #[must_use]
    pub const fn generation(&self) -> Option<u64> {
        match *self {
            Self::Free => None,
            Self::Claimed(g) | Self::Revoking(g) | Self::Fenced(g) => Some(g),
        }
    }
}

/// Hardware/executor health state (`C02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HealthState {
    Ready,
    Suspect,
    Poisoned,
    Recovering,
    Unsupported,
}

/// Thermal safety state of a physical domain (`C02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThermalState {
    AutoVerified,
    ManualArmed,
    SafetyPending,
    FailsafeVerified,
    Unknown,
    NotApplicable,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{AwakeDeadline, AwakeInstant};

    fn make_entry(id: u64, state: WriteState) -> JournalEntry {
        JournalEntry {
            op_id: OpId(id),
            resource: ResourceKey::new(format!("res_{id}")),
            expected_resource_rev: 1,
            baseline_value: ResourceValue::U64(10),
            target_value: ResourceValue::U64(20),
            state,
        }
    }

    #[test]
    fn write_state_transition_closure_is_exact() {
        let expected_edges: &[(WriteState, &[WriteState])] = &[
            (
                WriteState::NotStarted,
                &[
                    WriteState::Dispatched,
                    WriteState::ConfirmedNotApplied,
                    WriteState::Superseded,
                ],
            ),
            (
                WriteState::Dispatched,
                &[
                    WriteState::ConfirmedApplied,
                    WriteState::ConfirmedNotApplied,
                    WriteState::OutcomeUnknown,
                ],
            ),
            (
                WriteState::ConfirmedApplied,
                &[WriteState::CompensationPending, WriteState::Superseded],
            ),
            (WriteState::ConfirmedNotApplied, &[]),
            (
                WriteState::OutcomeUnknown,
                &[WriteState::CompensationPending, WriteState::Superseded],
            ),
            (WriteState::Superseded, &[]),
            (
                WriteState::CompensationPending,
                &[
                    WriteState::Compensated,
                    WriteState::CompensationUnknown,
                    WriteState::CompensationFailed,
                    WriteState::CompensationConflict,
                ],
            ),
            (WriteState::Compensated, &[]),
            (WriteState::CompensationUnknown, &[]),
            (WriteState::CompensationFailed, &[]),
            (WriteState::CompensationConflict, &[]),
        ];

        assert_eq!(expected_edges.len(), WriteState::ALL.len());

        for &(from, allowed_targets) in expected_edges {
            assert_eq!(
                from.is_terminal(),
                allowed_targets.is_empty(),
                "is_terminal mismatch for {from:?}"
            );

            for &to in &WriteState::ALL {
                let expected = allowed_targets.contains(&to);
                assert_eq!(
                    from.can_transition_to(to),
                    expected,
                    "unexpected transition {from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn compute_tx_outcome_committed_and_rolled_back() {
        assert_eq!(compute_tx_outcome(&[]), TxOutcome::Committed);

        let all_applied = vec![
            make_entry(1, WriteState::ConfirmedApplied),
            make_entry(2, WriteState::ConfirmedApplied),
        ];
        assert_eq!(compute_tx_outcome(&all_applied), TxOutcome::Committed);

        let clean_rollback = vec![
            make_entry(1, WriteState::Compensated),
            make_entry(2, WriteState::ConfirmedNotApplied),
            make_entry(3, WriteState::NotStarted),
        ];
        assert_eq!(compute_tx_outcome(&clean_rollback), TxOutcome::RolledBack);

        // Mixed Compensated + Superseded means a concurrent winner overwrote a step, so
        // the final hardware state may not match the rollback target.
        let mixed_superseded_rollback = vec![
            make_entry(1, WriteState::Compensated),
            make_entry(2, WriteState::ConfirmedNotApplied),
            make_entry(3, WriteState::NotStarted),
            make_entry(4, WriteState::Superseded),
        ];
        assert_eq!(
            compute_tx_outcome(&mixed_superseded_rollback),
            TxOutcome::PartiallyApplied
        );

        // Cancelled before any mutation (ConfirmedNotApplied + NotStarted) is a clean rollback.
        let cancelled_before_start = vec![
            make_entry(1, WriteState::ConfirmedNotApplied),
            make_entry(2, WriteState::NotStarted),
        ];
        assert_eq!(
            compute_tx_outcome(&cancelled_before_start),
            TxOutcome::RolledBack
        );

        // Superseded without any Compensated entry must not falsely report RolledBack.
        assert_eq!(
            compute_tx_outcome(&[make_entry(1, WriteState::Superseded)]),
            TxOutcome::PartiallyApplied
        );
        assert_eq!(
            compute_tx_outcome(&[
                make_entry(1, WriteState::Superseded),
                make_entry(2, WriteState::NotStarted),
                make_entry(3, WriteState::ConfirmedNotApplied),
            ]),
            TxOutcome::PartiallyApplied
        );

        // Purely NotStarted journal has not executed or rolled back yet.
        assert_eq!(
            compute_tx_outcome(&[make_entry(1, WriteState::NotStarted)]),
            TxOutcome::Unknown
        );
    }

    #[test]
    fn compute_tx_outcome_forbids_false_rolled_back_on_unknown_and_conflict() {
        let forbidden_for_rollback = [
            (WriteState::OutcomeUnknown, TxOutcome::Unknown),
            (WriteState::CompensationUnknown, TxOutcome::Unknown),
            (WriteState::Dispatched, TxOutcome::Unknown),
            (WriteState::CompensationPending, TxOutcome::Unknown),
            (WriteState::CompensationFailed, TxOutcome::PartiallyApplied),
            (
                WriteState::CompensationConflict,
                TxOutcome::PartiallyApplied,
            ),
            (WriteState::ConfirmedApplied, TxOutcome::PartiallyApplied),
        ];

        for (bad_state, expected_outcome) in forbidden_for_rollback {
            assert!(
                !bad_state.allows_rolled_back_outcome(),
                "{bad_state:?} must not allow RolledBack"
            );

            let entries = vec![
                make_entry(1, WriteState::Compensated),
                make_entry(2, bad_state),
                make_entry(3, WriteState::ConfirmedNotApplied),
            ];
            let outcome = compute_tx_outcome(&entries);
            assert_ne!(
                outcome,
                TxOutcome::RolledBack,
                "false RolledBack produced for {bad_state:?}"
            );
            assert_eq!(outcome, expected_outcome, "wrong outcome for {bad_state:?}");
        }

        // Unknown dominates CompensationConflict/CompensationFailed
        let mixed_unknown_and_conflict = vec![
            make_entry(1, WriteState::CompensationConflict),
            make_entry(2, WriteState::OutcomeUnknown),
        ];
        assert_eq!(
            compute_tx_outcome(&mixed_unknown_and_conflict),
            TxOutcome::Unknown
        );
    }

    #[test]
    fn command_port_and_c02_state_contracts_compile_and_behave() {
        struct RejectingPort;
        impl CommandPort for RejectingPort {
            fn dispatch(
                &self,
                cmd: EffectCommand,
                auth: AuthToken,
            ) -> Result<OpReceipt, DispatchReject> {
                if auth.generation == 0 {
                    return Err(DispatchReject::StaleGeneration {
                        expected: 1,
                        actual: 0,
                    });
                }
                Ok(OpReceipt {
                    op_id: cmd.op_id,
                    owner_generation: auth.generation,
                    deadline: cmd.deadline,
                })
            }

            fn cancel(&self, _op_id: OpId) -> CancelOutcome {
                CancelOutcome::CancelledBeforeStart
            }
        }

        let port = RejectingPort;
        let cmd = EffectCommand {
            op_id: OpId(42),
            lane: OffloadLane::Profile,
            resource: ResourceKey::new("ec.tdp.pl1"),
            target: ResourceValue::U64(45),
            deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(500))),
        };

        let rejected = port.dispatch(
            cmd.clone(),
            AuthToken {
                principal: "uccd".to_string(),
                generation: 0,
            },
        );
        assert_eq!(
            rejected,
            Err(DispatchReject::StaleGeneration {
                expected: 1,
                actual: 0,
            })
        );

        let accepted = port.dispatch(
            cmd,
            AuthToken {
                principal: "uccd".to_string(),
                generation: 7,
            },
        );
        assert_eq!(
            accepted.map(|r| (r.op_id, r.owner_generation)),
            Ok((OpId(42), 7))
        );
        assert_eq!(port.cancel(OpId(42)), CancelOutcome::CancelledBeforeStart);

        // C02 state enums
        assert_eq!(OwnershipState::Free.generation(), None);
        assert_eq!(OwnershipState::Claimed(3).generation(), Some(3));
        assert_eq!(OwnershipState::Revoking(4).generation(), Some(4));
        assert_eq!(OwnershipState::Fenced(5).generation(), Some(5));
        assert_ne!(LifecycleState::Suspending, LifecycleState::Resuming);
        assert_ne!(HealthState::Ready, HealthState::Poisoned);
        assert_ne!(ThermalState::AutoVerified, ThermalState::ManualArmed);
    }
}
