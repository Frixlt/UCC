// SPDX-License-Identifier: GPL-3.0-or-later
//! `ProfileTxEngine` Saga FSM, `TxStep`, composite `OdmTdpStep`, and conditional compensation
//! (`M16.TRANS`, `ADR-10`, `C04`, `C05`).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

type CancelCheckHook = Arc<dyn Fn() -> bool + Send + Sync>;

/// Serialized 1-at-a-time Saga transaction engine (`M16.TRANS`, `ADR-10`).
pub struct ProfileTxEngine {
    state_store: Arc<StateStore>,
    journal: Arc<TxJournal>,
    /// Serializes transactions and guards the monotonic next `tx_id` (`None` when `u64::MAX` is exhausted).
    tx_lock: Mutex<Option<u64>>,
    latest_profile_gen: AtomicU64,
    p0_latch: AtomicBool,
    cancel_check: Option<CancelCheckHook>,
    startup_journal_error: Option<String>,
    unresolved_resources: Mutex<BTreeSet<String>>,
    owned_unknown_epoch: AtomicU64,
}

impl ProfileTxEngine {
    /// Creates a new `ProfileTxEngine`, resuming `next_tx_id` above any persisted journal `tx_id` (`C05`).
    /// Fails closed on corrupt/incompatible journal replay errors and flags unresolved transactions.
    #[must_use]
    pub fn new(state_store: Arc<StateStore>, journal: Arc<TxJournal>) -> Self {
        let initial_gen = state_store.load().desired.revisions.profile_gen;
        let (start_tx_id, startup_journal_error, initial_unresolved, initial_owned_unknown_epoch) =
            match journal.replay_and_recover_with_resources() {
                Ok((report, unresolved_res)) => {
                    let mut replay_owned_epoch = 0u64;
                    if !report.unresolved_tx_ids.is_empty() {
                        state_store.commit_transition(|st| {
                            let claim = !st.has_latched_unknown() && !st.applied.durability_unknown;
                            st.applied.mode_reapply_pending = true;
                            st.applied.durability_unknown = true;
                            st.mark_unknown_outcome();
                            if claim {
                                replay_owned_epoch = st.unknown_outcome_epoch().saturating_add(1);
                            }
                        });
                    }
                    match report.max_tx_id.checked_add(1) {
                        Some(next) => (Some(next.max(1)), None, unresolved_res, replay_owned_epoch),
                        None => {
                            state_store.commit_transition(|st| {
                                st.applied.mode_reapply_pending = true;
                                st.applied.durability_unknown = true;
                                st.mark_unknown_outcome();
                            });
                            (
                                None,
                                Some("journal tx_id space exhausted".to_owned()),
                                unresolved_res,
                                0u64,
                            )
                        }
                    }
                }
                Err(err) => {
                    state_store.commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        st.applied.durability_unknown = true;
                        st.mark_unknown_outcome();
                    });
                    (Some(1), Some(err.to_string()), BTreeSet::new(), 0u64)
                }
            };
        Self {
            state_store,
            journal,
            tx_lock: Mutex::new(start_tx_id),
            latest_profile_gen: AtomicU64::new(initial_gen),
            p0_latch: AtomicBool::new(false),
            cancel_check: None,
            startup_journal_error,
            unresolved_resources: Mutex::new(initial_unresolved),
            owned_unknown_epoch: AtomicU64::new(initial_owned_unknown_epoch),
        }
    }

    /// Engages or clears the P0 safety fence latch checked before every saga step (`F-10`).
    pub fn set_p0_latch(&self, fenced: bool) {
        self.p0_latch.store(fenced, Ordering::Release);
    }

    /// Returns whether the P0 safety fence latch is currently engaged (`F-10`).
    #[must_use]
    pub fn is_p0_latched(&self) -> bool {
        self.p0_latch.load(Ordering::Acquire)
    }

    /// Attaches an external cancellation predicate checked before every saga step (`F-10`).
    #[must_use]
    pub fn with_cancel_check(mut self, check: CancelCheckHook) -> Self {
        self.cancel_check = Some(check);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.p0_latch.load(Ordering::Acquire)
            || self.cancel_check.as_ref().is_some_and(|hook| hook())
    }

    /// Publishes a newer `profile_gen` so an in-flight older transaction detects `Superseded`.
    pub fn advance_profile_gen(&self, new_gen: u64) {
        self.latest_profile_gen.fetch_max(new_gen, Ordering::AcqRel);
    }

    fn early_rolled_back(&self, tx_id: u64, superseded: bool, detail: String) -> TxExecutionReport {
        let snap = self.state_store.load();
        TxExecutionReport {
            tx_id,
            outcome: TxOutcome::RolledBack,
            superseded,
            durability_unknown: snap.applied.durability_unknown,
            mode_reapply_pending: snap.applied.mode_reapply_pending,
            entries: Vec::new(),
            detail,
        }
    }

    /// Executes a profile transaction with durable intent logging, readback verification,
    /// conditional compensation, and `StateStore` commit.
    pub fn execute<FP>(&self, req: TxRequest, persist_fn: FP) -> TxExecutionReport
    where
        FP: FnOnce() -> PersistOutcome,
    {
        let mut next_tx_id = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());

        if req.read_only_preview {
            return self.early_rolled_back(
                0,
                false,
                "rejected in ReadOnlyPreview mode (0 hardware writes)".to_string(),
            );
        }
        if let Some(ref err) = self.startup_journal_error {
            return TxExecutionReport {
                tx_id: 0,
                outcome: TxOutcome::Unknown,
                superseded: false,
                durability_unknown: true,
                mode_reapply_pending: true,
                entries: Vec::new(),
                detail: format!("TxJournal startup replay failed (fail-closed): {err}"),
            };
        }
        if self.is_cancelled() {
            return self.early_rolled_back(
                0,
                false,
                "cancelled before execution (p0_latch / cancellation; 0 hardware writes)"
                    .to_string(),
            );
        }
        if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
            return self.early_rolled_back(
                0,
                true,
                "superseded before execution (0 hardware writes)".to_string(),
            );
        }
        // W22-01: Allocate tx_id with checked arithmetic so u64::MAX never wraps to 0.
        let Some(tx_id) = *next_tx_id else {
            self.state_store.commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
                st.applied.durability_unknown = true;
                st.mark_unknown_outcome();
            });
            return TxExecutionReport {
                tx_id: 0,
                outcome: TxOutcome::Unknown,
                superseded: false,
                durability_unknown: true,
                mode_reapply_pending: true,
                entries: Vec::new(),
                detail: "journal tx_id space exhausted (fail-closed)".to_string(),
            };
        };
        *next_tx_id = tx_id.checked_add(1);
        self.latest_profile_gen
            .fetch_max(req.generation, Ordering::AcqRel);

        if req.software_only {
            let persist = persist_fn();
            return self.finalize_persist(tx_id, &req, Vec::new(), persist, false);
        }

        // Filter out unsupported optional steps before Phase 1/2.
        let active_steps: Vec<&dyn TxStep> = req
            .steps
            .iter()
            .filter(|s| s.is_supported())
            .map(Box::as_ref)
            .collect();

        // Phase 1: Capture mandatory baselines (0 hardware writes).
        let has_hw_steps = !req.software_only && !active_steps.is_empty();
        let mut entries: Vec<JournalEntry> =
            Vec::with_capacity(active_steps.len() + usize::from(has_hw_steps));
        for (idx, step) in active_steps.iter().enumerate() {
            if self.is_cancelled() {
                return self.early_rolled_back(
                    tx_id,
                    false,
                    "cancelled during Phase 1 baseline capture (0 hardware writes)".to_string(),
                );
            }
            if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
                return self.early_rolled_back(
                    tx_id,
                    true,
                    "superseded during Phase 1 baseline capture (0 hardware writes)".to_string(),
                );
            }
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
                    return self.early_rolled_back(
                        tx_id,
                        false,
                        format!("baseline capture failed: {err}"),
                    );
                }
            }
        }

        if self.is_cancelled() {
            return self.early_rolled_back(
                tx_id,
                false,
                "cancelled after Phase 1 baseline capture (0 hardware writes)".to_string(),
            );
        }
        if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
            return self.early_rolled_back(
                tx_id,
                true,
                "superseded during Phase 1 baseline capture (0 hardware writes)".to_string(),
            );
        }

        // Phase 2: Durable intent logging (batched single fsync) BEFORE any hardware dispatch.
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
                let prev_dur = st.applied.durability_unknown;
                st.applied.durability_unknown = true;
                self.claim_durability_unknown_if_latched(st, prev_dur);
                if matches!(
                    *st.transition_status,
                    TransitionStatus::Converged | TransitionStatus::InProgress
                ) {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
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
            if self.is_cancelled() {
                return self.reconcile_cancelled(tx_id, entries, journal_write_degraded, &[], &[]);
            }
            if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
                return self.reconcile_superseded(
                    tx_id,
                    &active_steps,
                    entries,
                    journal_write_degraded,
                    false,
                    &[],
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
                Err(StepError::ApplyError(msg) | StepError::CancelledBeforeStart(msg)) => {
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
            self.record_unresolved_resources_checked(
                tx_id,
                &entries,
                !req.steps.is_empty(),
                journal_write_degraded,
            );
            let reason = failed_reason.unwrap_or_else(|| "step outcome unknown".to_string());
            let mut effective_dur_unknown = journal_write_degraded;
            self.state_store.commit_transition(|st| {
                let prev_dur = st.applied.durability_unknown;
                st.applied.mode_reapply_pending = true;
                st.applied.durability_unknown |= journal_write_degraded;
                effective_dur_unknown = st.applied.durability_unknown;
                if let Some(dom) = unknown_domain {
                    st.observed
                        .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Unknown);
                }
                self.mark_tx_unknown_outcome(st, prev_dur);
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

        if self.is_cancelled() {
            return self.reconcile_cancelled(tx_id, entries, journal_write_degraded, &[], &[]);
        }
        if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
            return self.reconcile_superseded(
                tx_id,
                &active_steps,
                entries,
                journal_write_degraded,
                false,
                &[],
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

        // F-03: elide SkippedUnsupported (ConfirmedNotApplied) steps BEFORE/ATOMICALLY WITH
        // writing the final ConfirmedApplied commit barrier.
        if durable && has_skipped {
            if !degraded {
                let commit_barrier = (has_hw_steps && any_hw_applied)
                    .then(|| Self::phase4_barrier_entry(WriteState::ConfirmedApplied));
                if self
                    .journal
                    .compact_skipped_with_barrier(tx_id, &entries, commit_barrier.as_ref())
                    .is_err()
                {
                    degraded = true;
                }
            }
        } else if has_hw_steps && (!durable || (any_hw_applied && !degraded)) {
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

        match persist {
            PersistOutcome::Durable => {
                if degraded {
                    self.record_unresolved_resources_checked(tx_id, &entries, has_hw_steps, true);
                } else if any_hw_applied {
                    self.clear_resolved_resources(&entries);
                }
                let (pending, dur_unknown) =
                    self.commit_persist_state(req, any_hw_applied, degraded, degraded);
                TxExecutionReport {
                    tx_id,
                    outcome: if degraded {
                        TxOutcome::Unknown
                    } else {
                        TxOutcome::Committed
                    },
                    superseded: false,
                    durability_unknown: dur_unknown,
                    mode_reapply_pending: pending,
                    entries,
                    detail: if degraded {
                        "committed with degraded journal durability".to_string()
                    } else {
                        "committed and durable".to_string()
                    },
                }
            }
            PersistOutcome::AppliedButDurabilityUnknown { reason } => {
                // F-09 / C05: AppliedButDurabilityUnknown MUST return TxOutcome::Unknown and call
                // st.mark_unknown_outcome().
                self.record_unresolved_resources_checked(tx_id, &entries, has_hw_steps, degraded);
                let (pending, _) = self.commit_persist_state(req, any_hw_applied, degraded, true);
                TxExecutionReport {
                    tx_id,
                    outcome: TxOutcome::Unknown,
                    superseded: false,
                    durability_unknown: true,
                    mode_reapply_pending: pending,
                    entries,
                    detail: format!("applied but durability unknown: {reason}"),
                }
            }
            PersistOutcome::RecoveryRequired { reason } => {
                self.record_unresolved_resources_checked(tx_id, &entries, has_hw_steps, degraded);
                self.state_store.commit_transition(|st| {
                    let prev_dur = st.applied.durability_unknown;
                    st.applied.mode_reapply_pending = true;
                    st.applied.durability_unknown = true;
                    self.mark_tx_unknown_outcome(st, prev_dur);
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
        let mut unknown_domains: Vec<HardwareDomain> = Vec::new();
        let mut any_compensation_failure = false;
        let mut any_superseded = false;

        for idx in (0..entries.len()).rev() {
            if self.is_cancelled() {
                return self.reconcile_cancelled(
                    tx_id,
                    entries,
                    journal_write_degraded,
                    &degraded_domains,
                    &unknown_domains,
                );
            }
            if self.latest_profile_gen.load(Ordering::Acquire) > req.generation {
                return self.reconcile_superseded(
                    tx_id,
                    steps,
                    entries,
                    journal_write_degraded,
                    any_compensation_failure,
                    &degraded_domains,
                    &unknown_domains,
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
                CasOutcome::StaleRev { actual_rev } => {
                    // F-09 / C04: StaleRev -> reconcile_with_winner + Superseded outcome
                    // WITHOUT falsely degrading HardwareHealth::Degraded.
                    // Reconcile BEFORE persisting the terminal op state so a crash leaves
                    // `CompensationPending` and a reconcile failure records `CompensationUnknown`.
                    any_superseded = true;
                    let winner_gen = self
                        .latest_profile_gen
                        .load(Ordering::Acquire)
                        .max(actual_rev);
                    let mut journal_entry = entries[idx].clone();
                    if steps[idx]
                        .reconcile_with_winner(winner_gen, &entries[idx].baseline_value)
                        .is_ok()
                    {
                        journal_entry.state = WriteState::Compensated;
                        entries[idx].state = WriteState::Superseded;
                    } else {
                        journal_entry.state = WriteState::CompensationUnknown;
                        entries[idx].state = WriteState::CompensationUnknown;
                        any_compensation_failure = true;
                        unknown_domains.push(steps[idx].domain());
                    }
                    if self.journal.append_durable(tx_id, &journal_entry).is_err() {
                        journal_write_degraded = true;
                    }
                    continue;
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

        let outcome = if !unknown_domains.is_empty() {
            TxOutcome::Unknown
        } else if entries.is_empty() {
            TxOutcome::RolledBack
        } else {
            compute_tx_outcome(&entries)
        };
        if !entries.is_empty() && !journal_write_degraded {
            let barrier_state = match outcome {
                TxOutcome::RolledBack | TxOutcome::PartiallyApplied
                    if any_superseded && !any_compensation_failure =>
                {
                    WriteState::Superseded
                }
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
        if mode_reapply_pending || journal_write_degraded {
            self.record_unresolved_resources_filtered(
                tx_id,
                &entries,
                !entries.is_empty(),
                journal_write_degraded,
                outcome == TxOutcome::Unknown,
                |idx| entries[idx].state == WriteState::Superseded,
            );
        }

        let mut effective_dur_unknown = journal_write_degraded;
        let mut effective_pending = mode_reapply_pending;
        self.state_store.commit_transition(|st| {
            let prev_dur = st.applied.durability_unknown;
            st.applied.mode_reapply_pending |= mode_reapply_pending;
            st.applied.durability_unknown |= journal_write_degraded;
            for dom in &degraded_domains {
                st.observed
                    .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Degraded);
            }
            for dom in &unknown_domains {
                st.observed
                    .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Unknown);
            }
            match outcome {
                TxOutcome::Unknown => self.mark_tx_unknown_outcome(st, prev_dur),
                TxOutcome::PartiallyApplied => {
                    self.claim_durability_unknown_if_latched(st, prev_dur);
                    if matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    ) {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                }
                TxOutcome::RolledBack | TxOutcome::Committed => {
                    self.claim_durability_unknown_if_latched(st, prev_dur);
                    let thermal_unhealthy = matches!(
                        st.observed.thermal_safety,
                        crate::state::ThermalSafetyState::SensorInvalid
                            | crate::state::ThermalSafetyState::Emergency
                    );
                    let domain_unhealthy =
                        st.observed.domain_health.values().any(|&h| {
                            matches!(h, HardwareHealth::Poisoned | HardwareHealth::Degraded)
                        });
                    if st.applied.durability_unknown || thermal_unhealthy || domain_unhealthy {
                        if matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        ) {
                            *st.transition_status = TransitionStatus::PartialDegraded;
                        }
                    } else if st.observed.lifecycle == ucc_contracts::LifecycleState::Running
                        && !st.applied.startup_degraded
                        && !st.applied.mode_reapply_pending
                        && !st.has_latched_unknown()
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
            superseded: any_superseded,
            durability_unknown: effective_dur_unknown,
            mode_reapply_pending: effective_pending,
            entries,
            detail: reason,
        }
    }
}

#[path = "tx_superseded.rs"]
mod superseded;
