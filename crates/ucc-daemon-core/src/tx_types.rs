// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared transaction types and `TxStep` trait for `ProfileTxEngine`.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_contracts::{CasOutcome, JournalEntry, ResourceKey, ResourceValue, TxOutcome};

use crate::arbiter::HardwareDomain;

/// Persistence durability outcome (`M16 §1.5`, `C05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistOutcome {
    /// Atomic rename + directory fsync succeeded.
    Durable,
    /// Atomic rename succeeded, but directory fsync failed (do NOT roll back hardware).
    AppliedButDurabilityUnknown { reason: String },
    /// Failed before publish (old config intact; safe to roll back hardware).
    NotApplied { reason: String },
    /// CAS mismatch on expected revision (safe to roll back hardware).
    StaleRevision { expected: u64, actual: u64 },
    /// Post-verification or recovery failure (do NOT blindly roll back).
    RecoveryRequired { reason: String },
}

/// Outcome of a single `TxStep::apply` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepApplyOutcome {
    Applied { target_value: ResourceValue },
    SkippedUnsupported,
}

/// Failure during `TxStep` execution.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StepError {
    #[error("mandatory baseline unreadable: {0}")]
    BaselineError(String),
    #[error("step cancelled before hardware dispatch: {0}")]
    CancelledBeforeStart(String),
    #[error("hardware apply failed before mutation: {0}")]
    ApplyError(String),
    #[error("hardware readback mismatch: expected {expected:?}, observed {observed:?}")]
    ReadbackMismatch {
        expected: ResourceValue,
        observed: ResourceValue,
    },
    #[error("step timed out or partially applied (outcome unknown): {0}")]
    Timeout(String),
}

/// Domain transaction step implemented by leaf controllers (`M16 §1.5`).
pub trait TxStep: Send + Sync {
    /// Unique resource key for journal correlation.
    fn resource_key(&self) -> ResourceKey;
    /// Physical domain this step targets.
    fn domain(&self) -> HardwareDomain;
    /// Returns `false` if this optional step is unsupported on the current hardware and should
    /// be excluded before Phase 2 intent journaling so committed transactions do not replay
    /// with mixed `ConfirmedApplied` / `ConfirmedNotApplied` entries.
    fn is_supported(&self) -> bool {
        true
    }
    /// Planned target value persisted in durable intent BEFORE hardware dispatch (`C05`).
    fn planned_target(&self) -> ResourceValue {
        ResourceValue::Bool(true)
    }
    /// Captures the pre-transaction hardware baseline (must not mutate hardware).
    fn capture_baseline(&self) -> Result<ResourceValue, StepError>;
    /// Applies the target hardware state.
    fn apply(&self) -> Result<StepApplyOutcome, StepError>;
    /// Verifies applied hardware state via readback.
    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError>;
    /// Conditionally compensates back to `baseline`, refusing to overwrite an EC thermal override
    /// (`CasOutcome::Conflict`) or a newer winner (`CasOutcome::StaleRev`).
    fn compensate(
        &self,
        baseline: &ResourceValue,
        target: &ResourceValue,
        expected_resource_rev: u64,
    ) -> CasOutcome;
    /// Reconciles with a newer winning transaction without blindly rolling back winner fields.
    fn reconcile_with_winner(
        &self,
        winner_gen: u64,
        baseline: &ResourceValue,
    ) -> Result<(), StepError>;
}

/// Request submitted to `ProfileTxEngine::execute`.
pub struct TxRequest {
    pub target_profile_id: String,
    pub generation: u64,
    pub expected_resource_rev: u64,
    pub now_awake_ns: u64,
    pub read_only_preview: bool,
    pub software_only: bool,
    pub steps: Vec<Box<dyn TxStep>>,
}

/// Detailed result returned by `ProfileTxEngine::execute`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxExecutionReport {
    pub tx_id: u64,
    pub outcome: TxOutcome,
    pub superseded: bool,
    pub durability_unknown: bool,
    pub mode_reapply_pending: bool,
    pub entries: Vec<JournalEntry>,
    pub detail: String,
}
