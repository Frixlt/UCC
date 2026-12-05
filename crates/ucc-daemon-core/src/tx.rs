// SPDX-License-Identifier: GPL-3.0-or-later
//! `ProfileTxEngine` Saga FSM, `TxStep`, composite `OdmTdpStep`, and conditional compensation
//! (`M16.TRANS`, `ADR-10`, `C04`, `C05`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_contracts::{
    compute_tx_outcome, CasOutcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome,
    WriteState,
};

use crate::arbiter::HardwareDomain;
pub use crate::journal::{
    JournalReplayReport, TxJournal, MAX_JOURNAL_BYTES, TX_JOURNAL_SCHEMA_VERSION,
};
pub use crate::odm_tdp::{OdmTdpHardwarePort, OdmTdpStep};
use crate::state::{HardwareHealth, StateStore, TransitionStatus};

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
    #[error("hardware apply failed before mutation: {0}")]
    ApplyError(String),
    #[error("hardware readback mismatch: expected {expected:?}, observed {observed:?}")]
    ReadbackMismatch {
        expected: ResourceValue,
        observed: ResourceValue,
    },
    #[error("step timed out or partially applied (outcome unknown): {0}")]
    Timeout(String),
    #[error("rollback failed: {0}")]
    RollbackError(String),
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

/// Serialized 1-at-a-time Saga transaction engine (`M16.TRANS`, `ADR-10`).
pub struct ProfileTxEngine {
    state_store: Arc<StateStore>,
    journal: Arc<TxJournal>,
    tx_lock: Mutex<()>,
    next_tx_id: AtomicU64,
    latest_profile_gen: AtomicU64,
    startup_journal_error: Option<String>,
}

impl ProfileTxEngine {
    /// Creates a new `ProfileTxEngine`, resuming `next_tx_id` above any persisted journal `tx_id` (`C05`).
    /// Fails closed on corrupt/incompatible journal replay errors and flags unresolved transactions.
    #[must_use]
    pub fn new(state_store: Arc<StateStore>, journal: Arc<TxJournal>) -> Self {
        let initial_gen = state_store.load().desired.revisions.profile_gen;
        let (start_tx_id, startup_journal_error) = match journal.replay_and_recover() {
            Ok(report) => {
                if !report.unresolved_tx_ids.is_empty() {
                    state_store.commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        *st.transition_status = TransitionStatus::Unknown;
                    });
                }
                (report.max_tx_id.saturating_add(1).max(1), None)
            }
            Err(err) => {
                state_store.commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    st.applied.durability_unknown = true;
                    *st.transition_status = TransitionStatus::Unknown;
                });
                (1, Some(err.to_string()))
            }
        };
        Self {
            state_store,
            journal,
            tx_lock: Mutex::new(()),
            next_tx_id: AtomicU64::new(start_tx_id),
            latest_profile_gen: AtomicU64::new(initial_gen),
            startup_journal_error,
        }
    }

    /// Publishes a newer `profile_gen` so an in-flight older transaction detects `Superseded`.
    pub fn advance_profile_gen(&self, new_gen: u64) {
        self.latest_profile_gen.fetch_max(new_gen, Ordering::AcqRel);
    }

    /// Executes a profile transaction with durable intent logging, readback verification,
    /// conditional compensation, and `StateStore` commit.
    pub fn execute<FP>(&self, req: TxRequest, persist_fn: FP) -> TxExecutionReport
    where
        FP: FnOnce() -> PersistOutcome,
    {
        let _tx_guard = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
        let tx_id = self.next_tx_id.fetch_add(1, Ordering::AcqRel);

        // Reject ReadOnlyPreview BEFORE advancing latest_profile_gen (0 mutations).
        if req.read_only_preview {
            let snap = self.state_store.load();
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: false,
                durability_unknown: snap.applied.durability_unknown,
                mode_reapply_pending: snap.applied.mode_reapply_pending,
                entries: Vec::new(),
                detail: "rejected in ReadOnlyPreview mode (0 hardware writes)".to_string(),
            };
        }

        // Fail closed if startup journal replay detected corruption or unsupported schema_version.
        if let Some(ref err) = self.startup_journal_error {
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::Unknown,
                superseded: false,
                durability_unknown: true,
                mode_reapply_pending: true,
                entries: Vec::new(),
                detail: format!("TxJournal startup replay failed (fail-closed): {err}"),
            };
        }

        // Check Superseded BEFORE software_only, Phase 1, or fetch_max.
        if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
            let snap = self.state_store.load();
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: true,
                durability_unknown: snap.applied.durability_unknown,
                mode_reapply_pending: snap.applied.mode_reapply_pending,
                entries: Vec::new(),
                detail: "superseded before execution (0 hardware writes)".to_string(),
            };
        }
        self.latest_profile_gen
            .fetch_max(req.generation, Ordering::AcqRel);

        if req.software_only {
            let persist = persist_fn();
            return self.finalize_persist(tx_id, &req, Vec::new(), persist, false);
        }

        // Filter out unsupported optional steps before Phase 1/2 so committed transactions
        // never persist mixed ConfirmedApplied + ConfirmedNotApplied entries.
        let active_steps: Vec<&dyn TxStep> = req
            .steps
            .iter()
            .filter(|s| s.is_supported())
            .map(Box::as_ref)
            .collect();

        // Phase 1: Capture mandatory baselines directly into JournalEntry vec (0 hardware writes).
        let mut entries: Vec<JournalEntry> = Vec::with_capacity(active_steps.len());
        for (idx, step) in active_steps.iter().enumerate() {
            match step.capture_baseline() {
                Ok(base) => entries.push(JournalEntry {
                    op_id: OpId((idx + 1) as u64),
                    resource: step.resource_key(),
                    expected_resource_rev: req.expected_resource_rev,
                    baseline_value: base,
                    target_value: step.planned_target(),
                    state: WriteState::NotStarted,
                }),
                Err(err) => {
                    let snap = self.state_store.load();
                    return TxExecutionReport {
                        tx_id,
                        outcome: TxOutcome::RolledBack,
                        superseded: false,
                        durability_unknown: snap.applied.durability_unknown,
                        mode_reapply_pending: snap.applied.mode_reapply_pending,
                        entries: Vec::new(),
                        detail: format!("baseline capture failed: {err}"),
                    };
                }
            }
        }

        // Re-check Superseded after Phase 1 baseline reads to avoid 2 unnecessary fsyncs.
        if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
            let snap = self.state_store.load();
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: true,
                durability_unknown: snap.applied.durability_unknown,
                mode_reapply_pending: snap.applied.mode_reapply_pending,
                entries: Vec::new(),
                detail: "superseded during Phase 1 baseline capture (0 hardware writes)"
                    .to_string(),
            };
        }

        // Phase 2: Durable intent logging (batched single fsync) BEFORE any hardware dispatch (ENOSPC fail-closed).
        if let Err(io_err) = self.journal.append_durable_batch(tx_id, &entries) {
            let snap = self.state_store.load();
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: false,
                durability_unknown: true,
                mode_reapply_pending: snap.applied.mode_reapply_pending,
                entries: Vec::new(),
                detail: format!("TxJournal intent write failed before dispatch: {io_err}"),
            };
        }

        // Phase 3: Apply & readback verification step-by-step.
        let mut failed_reason: Option<String> = None;
        let mut has_unknown_outcome = false;
        let mut unknown_domain: Option<HardwareDomain> = None;
        let mut journal_write_degraded = false;

        for (idx, step) in active_steps.iter().enumerate() {
            if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
                return self.reconcile_superseded(
                    tx_id,
                    &active_steps,
                    entries,
                    journal_write_degraded,
                    false,
                    &[],
                );
            }

            entries[idx].state = WriteState::Dispatched;
            if let Err(io_err) = self.journal.append_durable(tx_id, &entries[idx]) {
                entries[idx].state = WriteState::ConfirmedNotApplied;
                journal_write_degraded = true;
                failed_reason = Some(format!("TxJournal dispatch record failed: {io_err}"));
                break;
            }

            match step.apply() {
                Ok(StepApplyOutcome::SkippedUnsupported) => {
                    entries[idx].state = WriteState::ConfirmedNotApplied;
                    if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                        journal_write_degraded = true;
                    }
                }
                Ok(StepApplyOutcome::Applied { target_value }) => {
                    entries[idx].target_value = target_value;
                    match step.verify_readback(&entries[idx].target_value) {
                        Ok(()) => {
                            entries[idx].state = WriteState::ConfirmedApplied;
                            if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                                journal_write_degraded = true;
                            }
                        }
                        Err(err @ StepError::ReadbackMismatch { .. }) => {
                            entries[idx].state = WriteState::OutcomeUnknown;
                            if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                                journal_write_degraded = true;
                            }
                            // ReadbackMismatch confirms EC is responsive; allow conditional rollback.
                            failed_reason = Some(err.to_string());
                            break;
                        }
                        Err(err) => {
                            entries[idx].state = WriteState::OutcomeUnknown;
                            if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                                journal_write_degraded = true;
                            }
                            has_unknown_outcome = true;
                            unknown_domain = Some(step.domain());
                            failed_reason = Some(err.to_string());
                            break;
                        }
                    }
                }
                Err(StepError::Timeout(msg)) => {
                    entries[idx].state = WriteState::OutcomeUnknown;
                    if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                        journal_write_degraded = true;
                    }
                    has_unknown_outcome = true;
                    unknown_domain = Some(step.domain());
                    failed_reason = Some(msg);
                    break;
                }
                Err(err) => {
                    entries[idx].state = WriteState::ConfirmedNotApplied;
                    if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                        journal_write_degraded = true;
                    }
                    failed_reason = Some(err.to_string());
                    break;
                }
            }
        }

        // If a step timed out (`OutcomeUnknown`), do NOT auto-compensate before retire (`C04`).
        if has_unknown_outcome {
            let reason = failed_reason.unwrap_or_else(|| "step outcome unknown".to_string());
            let mut effective_dur_unknown = journal_write_degraded;
            self.state_store.commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
                st.applied.durability_unknown |= journal_write_degraded;
                effective_dur_unknown = st.applied.durability_unknown;
                if let Some(dom) = unknown_domain {
                    st.observed
                        .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Unknown);
                }
                *st.transition_status = TransitionStatus::Unknown;
            });
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::Unknown,
                superseded: false,
                durability_unknown: effective_dur_unknown,
                mode_reapply_pending: true,
                entries,
                detail: reason,
            };
        }

        if let Some(reason) = failed_reason {
            return self.run_compensation(
                tx_id,
                &req,
                &active_steps,
                entries,
                reason,
                journal_write_degraded,
            );
        }

        // Check if superseded before Phase 4 persistence.
        if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
            return self.reconcile_superseded(
                tx_id,
                &active_steps,
                entries,
                journal_write_degraded,
                false,
                &[],
            );
        }

        // Phase 4: Persistence.
        let persist = persist_fn();
        match persist {
            PersistOutcome::StaleRevision { expected, actual } => self.run_compensation(
                tx_id,
                &req,
                &active_steps,
                entries,
                format!("persist stale revision (expected {expected}, actual {actual})"),
                journal_write_degraded,
            ),
            PersistOutcome::NotApplied { reason } => self.run_compensation(
                tx_id,
                &req,
                &active_steps,
                entries,
                format!("persist failed before publish: {reason}"),
                journal_write_degraded,
            ),
            other => self.finalize_persist(tx_id, &req, entries, other, journal_write_degraded),
        }
    }

    fn finalize_persist(
        &self,
        tx_id: u64,
        req: &TxRequest,
        entries: Vec<JournalEntry>,
        persist: PersistOutcome,
        journal_write_degraded: bool,
    ) -> TxExecutionReport {
        let any_hw_applied = !req.software_only
            && entries
                .iter()
                .any(|e| e.state == WriteState::ConfirmedApplied);
        let latest_gen = self.latest_profile_gen.load(Ordering::Acquire);
        use PersistOutcome as P;
        let committed = matches!(persist, P::Durable | P::AppliedButDurabilityUnknown { .. });
        let compact_ok = !committed || !any_hw_applied || journal_write_degraded;
        let degraded = journal_write_degraded
            || (!compact_ok && self.journal.compact_skipped(tx_id, &entries).is_err());
        match persist {
            PersistOutcome::Durable => {
                let (mut pending, mut dur_unknown) = (false, degraded);
                self.state_store.commit_transition(|st| {
                    let is_newest_desired = req.generation >= st.desired.revisions.profile_gen
                        && req.generation >= latest_gen;
                    let is_newest_committed =
                        req.generation >= st.applied.committed_gen && req.generation >= latest_gen;
                    if is_newest_desired {
                        st.desired.base_profile_id = req.target_profile_id.clone();
                        st.desired.active_profile_id = req.target_profile_id.clone();
                    }
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.max(req.generation);
                    if is_newest_committed {
                        st.applied.committed_profile_id = Some(req.target_profile_id.clone());
                    }
                    st.applied.committed_gen = st.applied.committed_gen.max(req.generation);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(req.now_awake_ns);
                    if any_hw_applied {
                        st.observed.freshness.last_successful_write_ns = Some(req.now_awake_ns);
                        st.observed.freshness.last_verified_readback_ns = Some(req.now_awake_ns);
                    }
                    if !is_newest_desired || !is_newest_committed {
                        st.applied.mode_reapply_pending = true;
                        if matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        ) {
                            *st.transition_status = TransitionStatus::PartialDegraded;
                        }
                    } else if any_hw_applied {
                        st.applied.mode_reapply_pending = false;
                    }
                    if any_hw_applied && is_newest_desired && is_newest_committed {
                        st.applied.durability_unknown = degraded;
                    } else {
                        st.applied.durability_unknown |= degraded;
                    }
                    pending = st.applied.mode_reapply_pending;
                    dur_unknown = st.applied.durability_unknown;
                    if !pending
                        && (any_hw_applied
                            || matches!(
                                *st.transition_status,
                                TransitionStatus::Converged | TransitionStatus::InProgress
                            ))
                    {
                        *st.transition_status = TransitionStatus::Converged;
                    }
                });
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Committed,
                    superseded: false,
                    durability_unknown: dur_unknown,
                    mode_reapply_pending: pending,
                    entries,
                    detail: "committed and durable".to_string(),
                }
            }
            PersistOutcome::AppliedButDurabilityUnknown { reason } => {
                let mut pending = false;
                self.state_store.commit_transition(|st| {
                    let is_newest_desired = req.generation >= st.desired.revisions.profile_gen
                        && req.generation >= latest_gen;
                    let is_newest_committed =
                        req.generation >= st.applied.committed_gen && req.generation >= latest_gen;
                    if is_newest_desired {
                        st.desired.base_profile_id = req.target_profile_id.clone();
                        st.desired.active_profile_id = req.target_profile_id.clone();
                    }
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.max(req.generation);
                    if is_newest_committed {
                        st.applied.committed_profile_id = Some(req.target_profile_id.clone());
                    }
                    st.applied.committed_gen = st.applied.committed_gen.max(req.generation);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(req.now_awake_ns);
                    if any_hw_applied {
                        st.observed.freshness.last_successful_write_ns = Some(req.now_awake_ns);
                        st.observed.freshness.last_verified_readback_ns = Some(req.now_awake_ns);
                    }
                    if !is_newest_desired || !is_newest_committed {
                        st.applied.mode_reapply_pending = true;
                        if matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        ) {
                            *st.transition_status = TransitionStatus::PartialDegraded;
                        }
                    } else if any_hw_applied {
                        st.applied.mode_reapply_pending = false;
                    }
                    st.applied.durability_unknown = true;
                    pending = st.applied.mode_reapply_pending;
                    if !pending
                        && (any_hw_applied
                            || matches!(
                                *st.transition_status,
                                TransitionStatus::Converged | TransitionStatus::InProgress
                            ))
                    {
                        *st.transition_status = TransitionStatus::Converged;
                    }
                });
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Committed,
                    superseded: false,
                    durability_unknown: true,
                    mode_reapply_pending: pending,
                    entries,
                    detail: format!("applied but durability unknown: {reason}"),
                }
            }
            PersistOutcome::RecoveryRequired { reason } => {
                self.state_store.commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    st.applied.durability_unknown = true;
                    *st.transition_status = TransitionStatus::Unknown;
                });
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Unknown,
                    superseded: false,
                    durability_unknown: true,
                    mode_reapply_pending: true,
                    entries,
                    detail: format!("recovery required: {reason}"),
                }
            }
            PersistOutcome::NotApplied { reason } => {
                let snap = self.state_store.load();
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::RolledBack,
                    superseded: false,
                    durability_unknown: snap.applied.durability_unknown || journal_write_degraded,
                    mode_reapply_pending: snap.applied.mode_reapply_pending,
                    entries,
                    detail: format!("software-only persist not applied: {reason}"),
                }
            }
            PersistOutcome::StaleRevision { expected, actual } => {
                let snap = self.state_store.load();
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::RolledBack,
                    superseded: false,
                    durability_unknown: snap.applied.durability_unknown || journal_write_degraded,
                    mode_reapply_pending: snap.applied.mode_reapply_pending,
                    entries,
                    detail: format!(
                        "software-only stale revision (expected {expected}, actual {actual})"
                    ),
                }
            }
        }
    }

    fn run_compensation(
        &self,
        tx_id: u64,
        req: &TxRequest,
        steps: &[&dyn TxStep],
        mut entries: Vec<JournalEntry>,
        reason: String,
        mut journal_write_degraded: bool,
    ) -> TxExecutionReport {
        let mut degraded_domains: Vec<HardwareDomain> = Vec::new();
        let mut any_compensation_failure = false;

        for idx in (0..entries.len()).rev() {
            // Check Superseded before each rollback step to avoid overwriting winner (`M16 §1.5`).
            if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
                return self.reconcile_superseded(
                    tx_id,
                    steps,
                    entries,
                    journal_write_degraded,
                    any_compensation_failure,
                    &degraded_domains,
                );
            }

            if !matches!(
                entries[idx].state,
                WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
            ) {
                continue;
            }

            entries[idx].state = WriteState::CompensationPending;
            if let Err(io_err) = self.journal.append_durable(tx_id, &entries[idx]) {
                // C04/C05: journal write failure blocks hardware mutation.
                entries[idx].state = WriteState::CompensationUnknown;
                journal_write_degraded = true;
                any_compensation_failure = true;
                degraded_domains.push(steps[idx].domain());
                for (j, prev_entry) in entries.iter().enumerate().take(idx) {
                    if matches!(
                        prev_entry.state,
                        WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
                    ) {
                        degraded_domains.push(steps[j].domain());
                    }
                }
                let _ = io_err;
                break;
            }

            let cas = steps[idx].compensate(
                &entries[idx].baseline_value,
                &entries[idx].target_value,
                entries[idx].expected_resource_rev,
            );

            match cas {
                CasOutcome::Swapped | CasOutcome::AlreadyBaseline => {
                    entries[idx].state = WriteState::Compensated;
                }
                CasOutcome::StaleRev { .. } => {
                    entries[idx].state = WriteState::CompensationConflict;
                    any_compensation_failure = true;
                    degraded_domains.push(steps[idx].domain());
                }
                CasOutcome::Conflict { .. } => {
                    entries[idx].state = WriteState::CompensationConflict;
                    any_compensation_failure = true;
                    degraded_domains.push(steps[idx].domain());
                }
                CasOutcome::Failed(_) => {
                    entries[idx].state = WriteState::CompensationFailed;
                    any_compensation_failure = true;
                    degraded_domains.push(steps[idx].domain());
                }
            }
            if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                journal_write_degraded = true;
            }
        }

        let outcome = if entries.is_empty() {
            TxOutcome::RolledBack
        } else {
            compute_tx_outcome(&entries)
        };
        let mode_reapply_pending = any_compensation_failure
            || matches!(outcome, TxOutcome::PartiallyApplied | TxOutcome::Unknown);

        let mut effective_dur_unknown = journal_write_degraded;
        let mut effective_pending = mode_reapply_pending;
        self.state_store.commit_transition(|st| {
            st.applied.mode_reapply_pending |= mode_reapply_pending;
            st.applied.durability_unknown |= journal_write_degraded;
            for dom in &degraded_domains {
                st.observed
                    .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Degraded);
            }
            *st.transition_status = match outcome {
                TxOutcome::Unknown => TransitionStatus::Unknown,
                TxOutcome::PartiallyApplied => {
                    if matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    ) {
                        TransitionStatus::PartialDegraded
                    } else {
                        *st.transition_status
                    }
                }
                TxOutcome::RolledBack | TxOutcome::Committed => {
                    if st.applied.mode_reapply_pending
                        || !matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        )
                    {
                        *st.transition_status
                    } else {
                        TransitionStatus::Converged
                    }
                }
            };
            effective_dur_unknown = st.applied.durability_unknown;
            effective_pending = st.applied.mode_reapply_pending;
        });

        TxExecutionReport {
            tx_id,
            outcome,
            superseded: false,
            durability_unknown: effective_dur_unknown,
            mode_reapply_pending: effective_pending,
            entries,
            detail: reason,
        }
    }

    fn reconcile_superseded(
        &self,
        tx_id: u64,
        steps: &[&dyn TxStep],
        mut entries: Vec<JournalEntry>,
        mut journal_write_degraded: bool,
        prior_comp_failure: bool,
        prior_degraded_domains: &[HardwareDomain],
    ) -> TxExecutionReport {
        let winner_gen = self.latest_profile_gen.load(Ordering::Acquire);
        let mut repair_failed = false;
        let mut failed_domains: Vec<HardwareDomain> = Vec::new();
        let mut reconcile_indices: Vec<usize> = Vec::new();
        let mut superseded_indices: Vec<usize> = Vec::new();
        let mut superseded_batch: Vec<JournalEntry> = Vec::new();

        for (idx, entry) in entries.iter().enumerate() {
            if matches!(
                entry.state,
                WriteState::ConfirmedApplied | WriteState::OutcomeUnknown
            ) {
                reconcile_indices.push(idx);
            }
            if entry.state.can_transition_to(WriteState::Superseded) {
                let mut candidate = entry.clone();
                candidate.state = WriteState::Superseded;
                superseded_indices.push(idx);
                superseded_batch.push(candidate);
            }
        }

        // C04/C05: persist Superseded intent durably BEFORE any hardware reconciliation.
        let mut journal_blocked = journal_write_degraded;
        if !journal_blocked && !superseded_batch.is_empty() {
            if self
                .journal
                .append_durable_batch(tx_id, &superseded_batch)
                .is_err()
            {
                journal_write_degraded = true;
                journal_blocked = true;
            } else {
                for &idx in &superseded_indices {
                    entries[idx].state = WriteState::Superseded;
                }
            }
        }

        let has_reconcile_work = !reconcile_indices.is_empty();
        if journal_blocked && has_reconcile_work {
            repair_failed = true;
            for &idx in &reconcile_indices {
                failed_domains.push(steps[idx].domain());
            }
        } else {
            for &idx in &reconcile_indices {
                if steps[idx]
                    .reconcile_with_winner(winner_gen, &entries[idx].baseline_value)
                    .is_err()
                {
                    repair_failed = true;
                    failed_domains.push(steps[idx].domain());
                }
            }
        }

        let mode_reapply_pending = repair_failed || prior_comp_failure || has_reconcile_work;
        let mut effective_dur_unknown = journal_write_degraded;
        let mut effective_pending = mode_reapply_pending;
        if mode_reapply_pending || journal_write_degraded || !prior_degraded_domains.is_empty() {
            self.state_store.commit_transition(|st| {
                st.applied.durability_unknown |= journal_write_degraded;
                if mode_reapply_pending {
                    st.applied.mode_reapply_pending = true;
                }
                for dom in prior_degraded_domains {
                    st.observed.set_domain_health_preserving_poison(
                        dom.as_str(),
                        HardwareHealth::Degraded,
                    );
                }
                if repair_failed {
                    for dom in &failed_domains {
                        st.observed.set_domain_health_preserving_poison(
                            dom.as_str(),
                            HardwareHealth::Unknown,
                        );
                    }
                    *st.transition_status = TransitionStatus::Unknown;
                } else if (prior_comp_failure || has_reconcile_work)
                    && matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    )
                {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
                effective_dur_unknown = st.applied.durability_unknown;
                effective_pending = st.applied.mode_reapply_pending;
            });
        } else {
            let snap = self.state_store.load();
            effective_dur_unknown = snap.applied.durability_unknown;
            effective_pending = snap.applied.mode_reapply_pending;
        }

        let outcome = if repair_failed {
            TxOutcome::Unknown
        } else if has_reconcile_work {
            TxOutcome::PartiallyApplied
        } else if entries.is_empty() {
            TxOutcome::RolledBack
        } else {
            compute_tx_outcome(&entries)
        };

        TxExecutionReport {
            tx_id,
            outcome,
            superseded: true,
            durability_unknown: effective_dur_unknown,
            mode_reapply_pending: effective_pending,
            entries,
            detail: format!("superseded by profile generation {winner_gen}"),
        }
    }
}
