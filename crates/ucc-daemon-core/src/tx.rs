// SPDX-License-Identifier: GPL-3.0-or-later
//! `ProfileTxEngine` Saga FSM, `TxStep`, composite `OdmTdpStep`, and conditional compensation
//! (`M16.TRANS`, `ADR-10`, `C04`, `C05`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ucc_contracts::{compute_tx_outcome, CasOutcome, JournalEntry, OpId, TxOutcome, WriteState};

use crate::arbiter::HardwareDomain;
pub use crate::journal::{
    JournalReplayReport, TxJournal, MAX_JOURNAL_BYTES, TX_JOURNAL_SCHEMA_VERSION,
};
pub use crate::odm_tdp::{OdmTdpHardwarePort, OdmTdpStep};
use crate::state::{HardwareHealth, StateStore, TransitionStatus};

#[path = "tx_types.rs"]
mod tx_types;
pub use tx_types::{
    PersistOutcome, StepApplyOutcome, StepError, TxExecutionReport, TxRequest, TxStep,
};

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
                        st.applied.durability_unknown = true;
                        st.mark_unknown_outcome();
                    });
                }
                match report.max_tx_id.checked_add(1) {
                    Some(next) => (next.max(1), None),
                    None => {
                        state_store.commit_transition(|st| {
                            st.applied.mode_reapply_pending = true;
                            st.applied.durability_unknown = true;
                            st.mark_unknown_outcome();
                        });
                        (u64::MAX, Some("journal tx_id space exhausted".to_owned()))
                    }
                }
            }
            Err(err) => {
                state_store.commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    st.applied.durability_unknown = true;
                    st.mark_unknown_outcome();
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
        let has_hw_steps = !req.software_only && !active_steps.is_empty();
        let mut entries: Vec<JournalEntry> =
            Vec::with_capacity(active_steps.len() + usize::from(has_hw_steps));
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
        if has_hw_steps {
            entries.push(Self::phase4_barrier_entry(WriteState::NotStarted));
        }
        let batch_res = self.journal.append_durable_batch(tx_id, &entries);
        if has_hw_steps {
            entries.pop();
        }
        if let Err(io_err) = batch_res {
            let mut pending = false;
            self.state_store.commit_transition(|st| {
                st.applied.durability_unknown = true;
                pending = st.applied.mode_reapply_pending;
            });
            return TxExecutionReport {
                tx_id,
                outcome: TxOutcome::RolledBack,
                superseded: false,
                durability_unknown: true,
                mode_reapply_pending: pending,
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
                Err(StepError::ApplyError(msg)) => {
                    entries[idx].state = WriteState::ConfirmedNotApplied;
                    if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                        journal_write_degraded = true;
                    }
                    failed_reason = Some(msg);
                    break;
                }
                Err(err @ StepError::ReadbackMismatch { .. }) => {
                    entries[idx].state = WriteState::OutcomeUnknown;
                    if self.journal.append_durable(tx_id, &entries[idx]).is_err() {
                        journal_write_degraded = true;
                    }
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
                st.mark_unknown_outcome();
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
        let has_hw_steps = !req.software_only && !entries.is_empty();
        let any_hw_applied = !req.software_only
            && entries
                .iter()
                .any(|e| e.state == WriteState::ConfirmedApplied);
        use PersistOutcome as P;
        let durable = matches!(persist, P::Durable);
        let mut degraded = journal_write_degraded;
        let has_skipped = entries
            .iter()
            .any(|e| e.state == WriteState::ConfirmedNotApplied);
        if has_hw_steps && (!durable || any_hw_applied) {
            let barrier_state = match &persist {
                P::Durable => WriteState::ConfirmedApplied,
                P::AppliedButDurabilityUnknown { .. } | P::RecoveryRequired { .. } => {
                    WriteState::OutcomeUnknown
                }
                P::StaleRevision { .. } | P::NotApplied { .. } => {
                    unreachable!("non-committed persist outcomes handled before finalize_persist")
                }
            };
            if self
                .journal
                .append_durable(tx_id, &Self::phase4_barrier_entry(barrier_state))
                .is_err()
            {
                degraded = true;
            }
        }
        let compact_ok = !durable || !has_skipped || degraded;
        degraded |= !compact_ok && self.journal.compact_skipped(tx_id, &entries).is_err();
        match persist {
            PersistOutcome::Durable => {
                let (pending, dur_unknown) =
                    self.commit_persist_state(req, any_hw_applied, degraded, false);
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
                let (pending, _) = self.commit_persist_state(req, any_hw_applied, degraded, true);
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
                    st.mark_unknown_outcome();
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

    pub(crate) fn phase4_barrier_entry(state: WriteState) -> JournalEntry {
        JournalEntry {
            op_id: OpId(u64::MAX),
            resource: ucc_contracts::ResourceKey::new("__tx_persisted__"),
            expected_resource_rev: 0,
            baseline_value: ucc_contracts::ResourceValue::Bool(false),
            target_value: ucc_contracts::ResourceValue::Bool(false),
            state,
        }
    }

    fn commit_persist_state(
        &self,
        req: &TxRequest,
        any_hw_applied: bool,
        degraded: bool,
        force_durability_unknown: bool,
    ) -> (bool, bool) {
        let mut pending = false;
        let mut dur_unknown = degraded || force_durability_unknown;
        self.state_store.commit_transition(|st| {
            let lg = self.latest_profile_gen.load(Ordering::Acquire);
            let is_newest_desired = req.generation >= st.desired.revisions.profile_gen.max(lg);
            let is_newest_committed = req.generation >= st.applied.committed_profile_gen.max(lg);
            if is_newest_desired {
                st.desired.base_profile_id = req.target_profile_id.clone();
                st.desired.active_profile_id = req.target_profile_id.clone();
            }
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.max(req.generation);
            if is_newest_committed {
                st.applied.committed_profile_id = Some(req.target_profile_id.clone());
            }
            st.applied.committed_profile_gen = st.applied.committed_profile_gen.max(req.generation);
            st.applied.committed_gen = st
                .applied
                .committed_gen
                .saturating_add(1)
                .max(req.generation);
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
            if force_durability_unknown {
                st.applied.durability_unknown = true;
            } else if any_hw_applied && is_newest_desired && is_newest_committed {
                st.applied.durability_unknown = degraded;
            } else {
                st.applied.durability_unknown |= degraded;
            }
            pending = st.applied.mode_reapply_pending;
            dur_unknown = st.applied.durability_unknown;
            if dur_unknown {
                if matches!(
                    *st.transition_status,
                    TransitionStatus::Converged | TransitionStatus::InProgress
                ) {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
            } else if !pending
                && (any_hw_applied
                    || matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    ))
            {
                *st.transition_status = TransitionStatus::Converged;
            }
        });
        (pending, dur_unknown)
    }

    fn run_compensation(
        &self,
        tx_id: u64,
        req: &TxRequest,
        steps: &[&dyn TxStep],
        mut entries: Vec<JournalEntry>,
        mut reason: String,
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
                reason = format!("{reason}; compensation journal write failed: {io_err}");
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
        if !entries.is_empty() && !journal_write_degraded {
            let barrier_state = match outcome {
                TxOutcome::RolledBack => WriteState::ConfirmedNotApplied,
                TxOutcome::Unknown => WriteState::OutcomeUnknown,
                _ => WriteState::CompensationFailed,
            };
            if self
                .journal
                .append_durable(tx_id, &Self::phase4_barrier_entry(barrier_state))
                .is_err()
            {
                journal_write_degraded = true;
            }
        }
        let outcome = if journal_write_degraded && outcome == TxOutcome::RolledBack {
            TxOutcome::Unknown
        } else {
            outcome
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
            match outcome {
                TxOutcome::Unknown => st.mark_unknown_outcome(),
                TxOutcome::PartiallyApplied => {
                    if matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    ) {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                }
                TxOutcome::RolledBack | TxOutcome::Committed => {
                    if !st.applied.mode_reapply_pending
                        && matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        )
                    {
                        *st.transition_status = TransitionStatus::Converged;
                    }
                }
            }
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
}

#[path = "tx_superseded.rs"]
mod superseded;
