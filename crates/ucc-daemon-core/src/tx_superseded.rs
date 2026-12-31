// SPDX-License-Identifier: GPL-3.0-or-later
//! StateStore commit helpers and reconciliation of transactions superseded by a newer profile
//! generation or cancelled by P0 safety fencing / external cancellation (`F-09`, `F-10`).

use super::*;

impl ProfileTxEngine {
    pub(super) fn clear_resolved_resources(&self, entries: &[JournalEntry]) {
        let mut guard = self
            .unresolved_resources
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "tx"));
        if guard.is_empty() {
            return;
        }
        for e in entries {
            if e.state == WriteState::ConfirmedApplied && e.resource.0 != "__tx_persisted__" {
                guard.remove(&e.resource.0);
            }
        }
    }

    /// Records unresolved resources with fail-closed barrier tracking when journal durability
    /// degraded or a transaction with hardware steps failed without leaving a non-terminal entry
    /// in memory (`W9-02`, `W10-03`, `W11-02`).
    pub(super) fn record_unresolved_resources_checked(
        &self,
        tx_id: u64,
        entries: &[JournalEntry],
        has_hw_steps: bool,
        journal_write_degraded: bool,
    ) {
        self.record_unresolved_resources_filtered(
            tx_id,
            entries,
            has_hw_steps,
            journal_write_degraded,
            true,
            |_| false,
        );
    }

    pub(super) fn record_unresolved_resources_filtered<F>(
        &self,
        tx_id: u64,
        entries: &[JournalEntry],
        has_hw_steps: bool,
        journal_write_degraded: bool,
        allow_barrier_sentinel: bool,
        exclude_entry: F,
    ) where
        F: Fn(usize) -> bool,
    {
        let mut guard = self
            .unresolved_resources
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "tx"));
        let mut inserted_any = false;
        for (idx, e) in entries.iter().enumerate() {
            if e.resource.0 != "__tx_persisted__"
                && (journal_write_degraded
                    || (!exclude_entry(idx)
                        && !matches!(
                            e.state,
                            WriteState::NotStarted
                                | WriteState::ConfirmedNotApplied
                                | WriteState::Compensated
                        )))
            {
                guard.insert(e.resource.0.clone());
                inserted_any = true;
            }
        }
        if has_hw_steps && !inserted_any && (journal_write_degraded || allow_barrier_sentinel) {
            guard.insert(format!("__tx_barrier_unclosed__:{tx_id}"));
        }
    }

    fn can_claim_unknown_ownership(
        &self,
        st: &crate::state::StateTransition<'_>,
        prev_durability_unknown: bool,
    ) -> bool {
        let cur_owned = self.owned_unknown_epoch.load(Ordering::Acquire);
        let has_preexisting_unknown = st.has_latched_unknown() || prev_durability_unknown;
        !has_preexisting_unknown || (cur_owned > 0 && st.unknown_outcome_epoch() == cur_owned)
    }

    pub(super) fn mark_tx_unknown_outcome(
        &self,
        st: &mut crate::state::StateTransition<'_>,
        prev_durability_unknown: bool,
    ) {
        let claim = self.can_claim_unknown_ownership(st, prev_durability_unknown);
        st.mark_unknown_outcome();
        if claim {
            self.owned_unknown_epoch.store(
                st.unknown_outcome_epoch().saturating_add(1),
                Ordering::Release,
            );
        } else {
            self.owned_unknown_epoch.store(0, Ordering::Release);
        }
    }

    pub(super) fn claim_durability_unknown_if_latched(
        &self,
        st: &crate::state::StateTransition<'_>,
        prev_durability_unknown: bool,
    ) {
        if !prev_durability_unknown && st.applied.durability_unknown {
            // StateStore::commit_transition will advance unknown_outcome_epoch by +1 on false->true.
            let claim = self.can_claim_unknown_ownership(st, prev_durability_unknown);
            if claim {
                self.owned_unknown_epoch.store(
                    st.unknown_outcome_epoch().saturating_add(1),
                    Ordering::Release,
                );
            } else {
                self.owned_unknown_epoch.store(0, Ordering::Release);
            }
        }
    }

    pub(super) fn commit_persist_state(
        &self,
        req: &TxRequest,
        any_hw_applied: bool,
        update_base_profile: bool,
        degraded: bool,
        force_durability_unknown: bool,
    ) -> (bool, bool) {
        let all_unresolved_cleared = self
            .unresolved_resources
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "tx"))
            .is_empty();
        let mut pending = false;
        let mut dur_unknown = degraded || force_durability_unknown;
        self.state_store.commit_transition(|st| {
            let lg = self.latest_profile_gen.load(Ordering::Acquire);
            let is_newest_desired = req.generation >= st.desired.revisions.profile_gen.max(lg);
            let is_newest_committed = req.generation >= st.applied.committed_profile_gen.max(lg);
            if is_newest_desired {
                if update_base_profile {
                    st.desired.base_profile_id = req.target_profile_id.clone();
                }
                st.desired.active_profile_id = req.target_profile_id.clone();
            }
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.max(req.generation);
            if any_hw_applied {
                if is_newest_committed {
                    st.applied.committed_profile_id = Some(req.target_profile_id.clone());
                }
                st.applied.committed_profile_gen =
                    st.applied.committed_profile_gen.max(req.generation);
            }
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
            } else if any_hw_applied && all_unresolved_cleared {
                st.applied.mode_reapply_pending = false;
            }
            let tx_owned_epoch = self.owned_unknown_epoch.load(Ordering::Acquire);
            let own_unknown_reconciled = all_unresolved_cleared
                && any_hw_applied
                && tx_owned_epoch > 0
                && st.unknown_outcome_epoch() == tx_owned_epoch;
            let prev_durability_unknown = st.applied.durability_unknown;
            if force_durability_unknown {
                st.applied.durability_unknown = true;
                self.mark_tx_unknown_outcome(st, prev_durability_unknown);
            } else if any_hw_applied
                && is_newest_desired
                && is_newest_committed
                && all_unresolved_cleared
                && (!prev_durability_unknown || own_unknown_reconciled)
            {
                st.applied.durability_unknown = degraded;
                self.claim_durability_unknown_if_latched(st, prev_durability_unknown);
            } else {
                st.applied.durability_unknown |= degraded;
                self.claim_durability_unknown_if_latched(st, prev_durability_unknown);
            }
            pending = st.applied.mode_reapply_pending;
            dur_unknown = st.applied.durability_unknown;
            let thermal_unhealthy = matches!(
                st.observed.thermal_safety,
                crate::state::ThermalSafetyState::SensorInvalid
                    | crate::state::ThermalSafetyState::Emergency
            );
            let domain_unhealthy = st
                .observed
                .domain_health
                .values()
                .any(|h| matches!(h, HardwareHealth::Poisoned | HardwareHealth::Degraded));
            if !force_durability_unknown && (dur_unknown || thermal_unhealthy || domain_unhealthy) {
                if matches!(
                    *st.transition_status,
                    TransitionStatus::Converged | TransitionStatus::InProgress
                ) {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
            } else if !force_durability_unknown
                && st.observed.lifecycle == ucc_contracts::LifecycleState::Running
                && !st.applied.startup_degraded
                && !pending
                && (!st.has_latched_unknown() || own_unknown_reconciled)
                && (any_hw_applied
                    || matches!(
                        *st.transition_status,
                        TransitionStatus::Converged | TransitionStatus::InProgress
                    ))
            {
                *st.transition_status = TransitionStatus::Converged;
                if own_unknown_reconciled {
                    self.owned_unknown_epoch.store(0, Ordering::Release);
                }
            }
        });
        (pending, dur_unknown)
    }

    /// Halts an in-flight transaction immediately when `p0_latch` or cancellation fires (`F-10`)
    /// without dispatching any further hardware mutations or compensation writes.
    pub(super) fn reconcile_cancelled(
        &self,
        tx_id: u64,
        mut entries: Vec<JournalEntry>,
        mut journal_write_degraded: bool,
        prior_degraded_domains: &[HardwareDomain],
        prior_unknown_domains: &[HardwareDomain],
    ) -> TxExecutionReport {
        let any_comp_unknown = !prior_unknown_domains.is_empty()
            || entries.iter().any(|e| {
                matches!(
                    e.state,
                    WriteState::Dispatched
                        | WriteState::OutcomeUnknown
                        | WriteState::CompensationPending
                        | WriteState::CompensationUnknown
                )
            });
        let has_superseded = entries.iter().any(|e| e.state == WriteState::Superseded);
        // Treat every `WriteState::Superseded` entry conservatively as needing reapply rather
        // than relying on a tx-wide `any(Compensated)` check, which masks mixed multi-step
        // transactions where Step 0 is `Compensated` and Step 1 is `Superseded`.
        // Invariant: a Phase-4 `Superseded` barrier alone does not mark a tx unresolved on
        // replay unless preceded by a journaled mutation record (`Dispatched |
        // ConfirmedApplied | OutcomeUnknown`); see `journal.rs`.
        let has_uncompensated_superseded = has_superseded;
        let any_direct_mutated = entries.iter().any(|e| {
            matches!(
                e.state,
                WriteState::ConfirmedApplied
                    | WriteState::OutcomeUnknown
                    | WriteState::CompensationPending
                    | WriteState::CompensationFailed
                    | WriteState::CompensationConflict
                    | WriteState::CompensationUnknown
            )
        });
        let any_mutated = has_uncompensated_superseded || any_direct_mutated;
        let mut cancel_batch: Vec<JournalEntry> = Vec::new();
        let mut cancel_indices: Vec<usize> = Vec::new();
        for (idx, entry) in entries.iter().enumerate() {
            if entry.state == WriteState::NotStarted {
                let mut candidate = entry.clone();
                candidate.state = WriteState::ConfirmedNotApplied;
                cancel_indices.push(idx);
                cancel_batch.push(candidate);
            }
        }
        let pre_outcome = if journal_write_degraded || any_comp_unknown {
            TxOutcome::Unknown
        } else if any_mutated {
            TxOutcome::PartiallyApplied
        } else {
            TxOutcome::RolledBack
        };
        if !journal_write_degraded {
            if !entries.is_empty() {
                let barrier_state = match pre_outcome {
                    TxOutcome::PartiallyApplied if has_superseded && !any_direct_mutated => {
                        WriteState::Superseded
                    }
                    TxOutcome::RolledBack => WriteState::ConfirmedNotApplied,
                    TxOutcome::Unknown => WriteState::OutcomeUnknown,
                    _ => WriteState::CompensationFailed,
                };
                cancel_batch.push(Self::phase4_barrier_entry(barrier_state));
            }
            if !cancel_batch.is_empty() {
                if self
                    .journal
                    .append_durable_batch(tx_id, &cancel_batch)
                    .is_err()
                {
                    journal_write_degraded = true;
                } else {
                    for &idx in &cancel_indices {
                        entries[idx].state = WriteState::ConfirmedNotApplied;
                    }
                }
            }
        }
        let outcome = if (journal_write_degraded
            && (!cancel_indices.is_empty() || pre_outcome == TxOutcome::RolledBack))
            || any_comp_unknown
        {
            TxOutcome::Unknown
        } else {
            pre_outcome
        };
        let mode_reapply_pending = any_mutated || any_comp_unknown || outcome == TxOutcome::Unknown;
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
        if mode_reapply_pending
            || journal_write_degraded
            || !prior_degraded_domains.is_empty()
            || !prior_unknown_domains.is_empty()
        {
            self.state_store.commit_transition(|st| {
                let prev_dur = st.applied.durability_unknown;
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
                for dom in prior_unknown_domains {
                    st.observed
                        .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Unknown);
                }
                if outcome == TxOutcome::Unknown {
                    self.mark_tx_unknown_outcome(st, prev_dur);
                } else {
                    self.claim_durability_unknown_if_latched(st, prev_dur);
                    if any_mutated
                        && matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        )
                    {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                }
                effective_dur_unknown = st.applied.durability_unknown;
                effective_pending = st.applied.mode_reapply_pending;
            });
        } else {
            let snap = self.state_store.load();
            effective_dur_unknown = snap.applied.durability_unknown;
            effective_pending = snap.applied.mode_reapply_pending;
        }
        TxExecutionReport {
            tx_id,
            outcome,
            superseded: has_superseded,
            durability_unknown: effective_dur_unknown,
            mode_reapply_pending: effective_pending,
            entries,
            detail: "cancelled mid-transaction (p0_latch / cancellation)".to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn reconcile_superseded(
        &self,
        tx_id: u64,
        steps: &[&dyn TxStep],
        mut entries: Vec<JournalEntry>,
        mut journal_write_degraded: bool,
        prior_comp_failure: bool,
        prior_degraded_domains: &[HardwareDomain],
        prior_unknown_domains: &[HardwareDomain],
    ) -> TxExecutionReport {
        let winner_gen = self.latest_profile_gen.load(Ordering::Acquire);
        let prior_superseded = entries.iter().any(|e| e.state == WriteState::Superseded);
        // Treat every `WriteState::Superseded` entry conservatively as needing reapply rather
        // than relying on a tx-wide `any(Compensated)` check, which masks mixed multi-step
        // transactions where Step 0 is `Compensated` and Step 1 is `Superseded`.
        // Invariant: a Phase-4 `Superseded` barrier alone does not mark a tx unresolved on
        // replay unless preceded by a journaled mutation record (`Dispatched |
        // ConfirmedApplied | OutcomeUnknown`); see `journal.rs`.
        let prior_uncompensated_superseded = prior_superseded;
        let mut repair_failed = false;
        let mut failed_domains: Vec<HardwareDomain> = Vec::new();
        let mut reconcile_indices: Vec<usize> = Vec::new();
        let mut superseded_indices: Vec<usize> = Vec::new();
        let mut superseded_batch: Vec<JournalEntry> = Vec::new();
        let mut unmutated_or_reconciled = vec![false; entries.len()];

        for (idx, entry) in entries.iter().enumerate() {
            if matches!(
                entry.state,
                WriteState::NotStarted
                    | WriteState::ConfirmedNotApplied
                    | WriteState::Compensated
                    | WriteState::Superseded
            ) {
                unmutated_or_reconciled[idx] = true;
            }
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

        let outcome = if repair_failed || !prior_unknown_domains.is_empty() {
            TxOutcome::Unknown
        } else if has_reconcile_work || prior_uncompensated_superseded {
            TxOutcome::PartiallyApplied
        } else if entries.is_empty() || (!prior_comp_failure && !journal_write_degraded) {
            TxOutcome::RolledBack
        } else {
            compute_tx_outcome(&entries)
        };
        if !entries.is_empty() && !journal_blocked {
            let barrier_state = match outcome {
                TxOutcome::RolledBack => WriteState::ConfirmedNotApplied,
                TxOutcome::Unknown => WriteState::OutcomeUnknown,
                _ => WriteState::Superseded,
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

        let mode_reapply_pending = repair_failed
            || prior_comp_failure
            || has_reconcile_work
            || prior_uncompensated_superseded
            || outcome == TxOutcome::Unknown;
        if mode_reapply_pending || journal_write_degraded {
            self.record_unresolved_resources_filtered(
                tx_id,
                &entries,
                !steps.is_empty(),
                journal_write_degraded,
                outcome == TxOutcome::Unknown,
                |idx| unmutated_or_reconciled[idx],
            );
        }
        let mut effective_dur_unknown = journal_write_degraded;
        let mut effective_pending = mode_reapply_pending;
        if mode_reapply_pending
            || journal_write_degraded
            || !prior_degraded_domains.is_empty()
            || !prior_unknown_domains.is_empty()
        {
            self.state_store.commit_transition(|st| {
                let prev_dur = st.applied.durability_unknown;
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
                for dom in prior_unknown_domains {
                    st.observed
                        .set_domain_health_preserving_poison(dom.as_str(), HardwareHealth::Unknown);
                }
                if repair_failed || outcome == TxOutcome::Unknown {
                    for dom in &failed_domains {
                        st.observed.set_domain_health_preserving_poison(
                            dom.as_str(),
                            HardwareHealth::Unknown,
                        );
                    }
                    self.mark_tx_unknown_outcome(st, prev_dur);
                } else {
                    self.claim_durability_unknown_if_latched(st, prev_dur);
                    if (prior_comp_failure || has_reconcile_work || prior_uncompensated_superseded)
                        && matches!(
                            *st.transition_status,
                            TransitionStatus::Converged | TransitionStatus::InProgress
                        )
                    {
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    }
                }
                effective_dur_unknown = st.applied.durability_unknown;
                effective_pending = st.applied.mode_reapply_pending;
            });
        } else {
            let snap = self.state_store.load();
            effective_dur_unknown = snap.applied.durability_unknown;
            effective_pending = snap.applied.mode_reapply_pending;
        }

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

    pub(super) fn finalize_persist(
        &self,
        tx_id: u64,
        req: &TxRequest,
        update_base_profile: bool,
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
                P::StaleRevision { .. } | P::NotApplied { .. } => WriteState::OutcomeUnknown,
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
                let (pending, dur_unknown) = self.commit_persist_state(
                    req,
                    any_hw_applied,
                    update_base_profile,
                    degraded,
                    degraded,
                );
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
                self.record_unresolved_resources_checked(tx_id, &entries, has_hw_steps, degraded);
                let (pending, _) = self.commit_persist_state(
                    req,
                    any_hw_applied,
                    update_base_profile,
                    degraded,
                    true,
                );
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use ucc_contracts::{LifecycleState, ResourceKey, ResourceValue};

    fn mixed_entries() -> Vec<JournalEntry> {
        vec![
            JournalEntry {
                op_id: OpId(1),
                resource: ResourceKey::new("ec.step0_compensated"),
                expected_resource_rev: 1,
                baseline_value: ResourceValue::U64(1),
                target_value: ResourceValue::U64(2),
                state: WriteState::Compensated,
            },
            JournalEntry {
                op_id: OpId(2),
                resource: ResourceKey::new("ec.step1_superseded"),
                expected_resource_rev: 1,
                baseline_value: ResourceValue::U64(10),
                target_value: ResourceValue::U64(20),
                state: WriteState::Superseded,
            },
        ]
    }

    fn running_converged_store() -> Arc<StateStore> {
        let store = Arc::new(StateStore::new(crate::state::StateSnapshot::default()));
        store.commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Running;
            *st.transition_status = TransitionStatus::Converged;
        });
        store
    }

    #[test]
    fn mixed_compensated_and_superseded_reconcile_cancelled_stays_partial_degraded() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let jpath = dir.path().join("mixed_cancel.jsonl");
        let store = running_converged_store();
        let journal = Arc::new(TxJournal::new(&jpath));
        let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

        let rep = engine.reconcile_cancelled(1, mixed_entries(), false, &[], &[]);
        assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);
        assert!(rep.superseded);
        assert!(rep.mode_reapply_pending);

        let snap = store.load();
        assert!(snap.applied.mode_reapply_pending);
        assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);
    }

    #[test]
    fn mixed_compensated_and_superseded_reconcile_superseded_stays_partial_degraded() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let jpath = dir.path().join("mixed_sup.jsonl");
        let store = running_converged_store();
        let journal = Arc::new(TxJournal::new(&jpath));
        let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

        let rep = engine.reconcile_superseded(1, &[], mixed_entries(), false, false, &[], &[]);
        assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);
        assert!(rep.superseded);
        assert!(rep.mode_reapply_pending);

        let snap = store.load();
        assert!(snap.applied.mode_reapply_pending);
        assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);
    }
}
