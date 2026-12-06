// SPDX-License-Identifier: GPL-3.0-or-later
//! Reconciliation of transactions superseded by a newer profile generation.

use super::*;

impl ProfileTxEngine {
    pub(super) fn reconcile_superseded(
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

        let outcome = if repair_failed {
            TxOutcome::Unknown
        } else if has_reconcile_work {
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
            || outcome == TxOutcome::Unknown;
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
                if repair_failed || outcome == TxOutcome::Unknown {
                    for dom in &failed_domains {
                        st.observed.set_domain_health_preserving_poison(
                            dom.as_str(),
                            HardwareHealth::Unknown,
                        );
                    }
                    st.mark_unknown_outcome();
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
