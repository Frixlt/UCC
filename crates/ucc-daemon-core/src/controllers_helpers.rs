// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared sequencing and arbiter-error commit helpers for [`crate::controllers`].

use std::sync::atomic::{AtomicU64, Ordering};

use crate::arbiter::{ArbiterError, HardwareArbiter, HardwareDomain};
use crate::state::{HardwareHealth, StateStore, StateTransition, TransitionStatus};

pub(crate) fn arbiter_error_domain_health(
    arbiter: &HardwareArbiter,
    domain: HardwareDomain,
    err: &ArbiterError,
) -> Option<HardwareHealth> {
    match err {
        ArbiterError::DomainPoisoned { .. } => Some(HardwareHealth::Poisoned),
        ArbiterError::TimedOut { .. } => Some(match arbiter.domain_health(domain) {
            HardwareHealth::Poisoned => HardwareHealth::Poisoned,
            _ => HardwareHealth::Degraded,
        }),
        ArbiterError::TaskPanicked { .. } => Some(HardwareHealth::Degraded),
        _ => None,
    }
}

pub(crate) fn degrade_transition_status(status: &mut TransitionStatus) {
    if matches!(
        *status,
        TransitionStatus::Converged | TransitionStatus::InProgress
    ) {
        *status = TransitionStatus::PartialDegraded;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn commit_arbiter_error<F>(
    arbiter: &HardwareArbiter,
    state_store: &StateStore,
    hw_seq: &AtomicU64,
    committed_seq: &AtomicU64,
    pre_seq: u64,
    task_seq: &AtomicU64,
    domain: HardwareDomain,
    health: HardwareHealth,
    mark_failed: F,
) where
    F: FnOnce(&mut StateTransition<'_>),
{
    if health != HardwareHealth::Poisoned {
        let ran_seq = task_seq.load(Ordering::Acquire);
        let effective_seq = if ran_seq > 0 { ran_seq } else { pre_seq };
        if hw_seq.load(Ordering::Acquire) > effective_seq
            || committed_seq.load(Ordering::Acquire) > effective_seq
        {
            return;
        }
    }
    let _ = state_store.try_commit_transition_result(None, |st| {
        let ran_seq = task_seq.load(Ordering::Acquire);
        let effective_seq = if ran_seq > 0 { ran_seq } else { pre_seq };
        if health != HardwareHealth::Poisoned
            && (hw_seq.load(Ordering::Acquire) > effective_seq
                || committed_seq.load(Ordering::Acquire) > effective_seq)
        {
            return Err(());
        }
        mark_failed(st);
        st.observed
            .set_domain_health_preserving_poison(domain.as_str(), health);
        if domain == HardwareDomain::Ec && health == HardwareHealth::Poisoned {
            let (own, epoch) = arbiter.ownership_and_epoch();
            st.observed.ownership = own;
            st.observed.arbiter_epoch = st.observed.arbiter_epoch.max(epoch);
        }
        degrade_transition_status(st.transition_status);
        let floor = if health == HardwareHealth::Poisoned {
            u64::MAX
        } else {
            effective_seq
        };
        committed_seq.fetch_max(floor, Ordering::AcqRel);
        Ok(())
    });
}

pub(crate) fn commit_sequenced<F>(
    state_store: &StateStore,
    committed_seq: &AtomicU64,
    seq: u64,
    mutate: F,
) -> u64
where
    F: FnOnce(&mut StateTransition<'_>),
{
    if seq <= committed_seq.load(Ordering::Acquire) {
        return state_store.load().published_revision;
    }
    match state_store.try_commit_transition_result(None, |st| {
        if seq <= committed_seq.load(Ordering::Acquire) {
            return Err(());
        }
        mutate(st);
        committed_seq.store(seq, Ordering::Release);
        Ok(())
    }) {
        Ok((rev, _, ())) => rev,
        Err(_) => state_store.load().published_revision,
    }
}
