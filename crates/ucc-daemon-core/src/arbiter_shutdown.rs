// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker shutdown and drop isolation for [`super::HardwareArbiter`].

use crate::arbiter_queue::DomainMask;
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::{
    pack_ownership_epoch, recover_poison, unpack_ownership_epoch, ArbiterPriority, FencingToken,
    HardwareArbiter, OwnershipState, ShutdownState, CURRENT_WORKER_DOMAIN,
};
use crate::arbiter_queue::{ArbiterError, HardwareDomain, QueuedTask};
use std::borrow::Cow;

impl HardwareArbiter {
    /// Submits a synchronous closure to `domain`'s dedicated Single-Writer worker thread.
    pub fn execute_sync<T, F>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        coalesce_key: Option<String>,
        timeout: Duration,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        self.execute_sync_inner(
            domain,
            priority,
            coalesce_key.map(Cow::Owned),
            timeout,
            false,
            op,
        )
    }

    pub(crate) fn execute_sync_cow<T, F>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        coalesce_key: Option<Cow<'static, str>>,
        timeout: Duration,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        self.execute_sync_inner(domain, priority, coalesce_key, timeout, false, op)
    }

    /// Executes a mandatory lifecycle safe-state handoff (`suspend` / `shutdown`) on the
    /// dedicated `lifecycle_handoff` reserve slot (`A1-RC-001`), never blocked or starved by a
    /// saturated ordinary `P0Safety` queue.
    pub fn execute_lifecycle_handoff<T, F>(
        &self,
        domain: HardwareDomain,
        timeout: Duration,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        self.execute_sync_inner(domain, ArbiterPriority::P0Safety, None, timeout, true, op)
    }

    /// Computes the bitmask of hardware domains whose worker threads have not yet retired.
    pub(crate) fn unretired_domains_mask(&self) -> DomainMask {
        let mut unretired = DomainMask::NONE;
        for (idx, exec) in self.executors.iter().enumerate() {
            if !exec.exited.load(Ordering::Acquire) {
                unretired = unretired.union(HardwareDomain::ALL[idx].mask());
            }
        }
        unretired
    }

    /// Signals all worker threads to stop in parallel, cancels in-flight tokens, drains pending
    /// waiters, and joins non-wedged workers within a shared `<= 200 ms` total budget.
    pub fn shutdown_workers(&self) {
        let _ = self.shutdown_workers_report();
    }

    /// Signals all worker threads to stop and returns a typed per-domain retirement proof
    /// (`C01`/`C02`, `UCC-01`). Callers must NOT publish `OwnershipState::Free` while
    /// `!report.all_retired()`.
    pub fn shutdown_workers_report(&self) -> WorkerRetirementReport {
        self.fence.shutting_down.store(true, Ordering::SeqCst);
        let current_tid = thread::current().id();
        let (st_lock, st_cv) = &self.shutdown_state;
        let to_cancel_opt = {
            let mut st = st_lock
                .lock()
                .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
            match *st {
                ShutdownState::NotStarted => {
                    *st = ShutdownState::InProgress(current_tid);
                    let mut to_cancel = Vec::new();
                    for (idx, exec) in self.executors.iter().enumerate() {
                        let domain = HardwareDomain::ALL[idx];
                        let (lock, cvar) = &*exec.queue;
                        let tasks = {
                            let mut q = lock
                                .lock()
                                .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
                            q.stopped = true;
                            let (drained_p0, tasks) = q.take_all();
                            if drained_p0 > 0 {
                                self.fence.p0_pending[idx].fetch_sub(drained_p0, Ordering::AcqRel);
                            }
                            cvar.notify_all();
                            tasks
                        };
                        if !tasks.is_empty() {
                            to_cancel.push((domain.as_str(), tasks));
                        }
                    }
                    // Fence any active Claimed ownership after marking all queues stopped
                    // so concurrent claim_ownership() cannot race past shutdown fencing.
                    // Hold `ownership_tx` write lock to serialize with claim_ownership /
                    // release_ownership / engage_p0_fence / mark_domain_poisoned and prevent
                    // regressing `arbiter_epoch`.
                    {
                        let _tx = self
                            .ownership_tx
                            .write()
                            .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
                        let (cur_state, _, cur_epoch) = unpack_ownership_epoch(
                            self.fence.ownership_epoch.load(Ordering::SeqCst),
                        );
                        if matches!(cur_state, OwnershipState::Claimed(_)) {
                            self.fence.ownership_epoch.store(
                                pack_ownership_epoch(
                                    OwnershipState::Fenced(cur_epoch),
                                    true,
                                    cur_epoch,
                                ),
                                Ordering::SeqCst,
                            );
                        }
                    }
                    Some(to_cancel)
                }
                ShutdownState::InProgress(owner)
                    if owner != current_tid && CURRENT_WORKER_DOMAIN.with(Cell::get).is_none() =>
                {
                    let _ = st_cv
                        .wait_timeout_while(st, Duration::from_millis(200), |s| {
                            !matches!(*s, ShutdownState::Completed | ShutdownState::TimedOut)
                        })
                        .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
                    None
                }
                ShutdownState::InProgress(_)
                | ShutdownState::Completed
                | ShutdownState::TimedOut => None,
            }
        };
        if let Some(to_cancel) = to_cancel_opt {
            for (dom, tasks) in to_cancel {
                let err = ArbiterError::WorkerStopped { domain: dom };
                for task in tasks {
                    let _ =
                        catch_unwind(AssertUnwindSafe(|| task.cancel(&self.fence, err.clone())));
                }
            }
            let self_is_worker = self.executors.iter().any(|exec| {
                exec.handle
                    .lock()
                    .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"))
                    .as_ref()
                    .is_some_and(|h| h.thread().id() == current_tid)
            });
            let target_exited = self
                .executors
                .len()
                .saturating_sub(usize::from(self_is_worker));
            let (cnt_lock, cnt_cv) = &*self.exited_workers;
            let guard = cnt_lock
                .lock()
                .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
            let shutdown_budget = Duration::from_millis(200);
            let shutdown_clock = ucc_core::clock::MonotonicDeterministicClock::new();
            let shutdown_deadline_ns =
                ucc_core::clock::DeterministicClock::awake_now(&shutdown_clock)
                    .0
                    .saturating_add(200_000_000);
            let (guard, wait_res) = cnt_cv
                .wait_timeout_while(guard, shutdown_budget, |cnt| *cnt < target_exited)
                .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
            let all_workers_exited = *guard >= target_exited;
            drop(guard);
            let mut callers_drained = self
                .executors
                .iter()
                .all(|exec| exec.caller_in_flight.load(Ordering::Acquire) == 0);
            if !wait_res.timed_out() {
                while !callers_drained
                    && ucc_core::clock::DeterministicClock::awake_now(&shutdown_clock).0
                        < shutdown_deadline_ns
                {
                    thread::sleep(Duration::from_millis(1));
                    callers_drained = self
                        .executors
                        .iter()
                        .all(|exec| exec.caller_in_flight.load(Ordering::Acquire) == 0);
                }
            }
            let mut st = st_lock
                .lock()
                .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
            *st = if all_workers_exited && callers_drained {
                ShutdownState::Completed
            } else {
                ShutdownState::TimedOut
            };
            st_cv.notify_all();
        }
        let mut retired_domains = DomainMask::NONE;
        let mut unretired_domains = DomainMask::NONE;
        for (idx, exec) in self.executors.iter().enumerate() {
            let dom_mask = HardwareDomain::ALL[idx].mask();
            let worker_exited = exec.exited.load(Ordering::Acquire);
            let caller_drained = exec.caller_in_flight.load(Ordering::Acquire) == 0;
            if worker_exited {
                let handle = exec
                    .handle
                    .lock()
                    .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"))
                    .take();
                if let Some(handle) = handle {
                    if handle.thread().id() != current_tid {
                        let _ = handle.join();
                    }
                }
            }
            if worker_exited && caller_drained {
                retired_domains = retired_domains.union(dom_mask);
            } else {
                unretired_domains = unretired_domains.union(dom_mask);
            }
        }
        WorkerRetirementReport {
            retired_domains,
            unretired_domains,
        }
    }
}

/// Typed per-domain worker retirement proof returned by [`HardwareArbiter::shutdown_workers_report`]
/// (`C01`/`C02`, `UCC-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerRetirementReport {
    /// Bitmask of hardware domains whose worker threads exited and retired cleanly.
    pub retired_domains: DomainMask,
    /// Bitmask of hardware domains whose worker threads had NOT retired within the shutdown budget.
    pub unretired_domains: DomainMask,
}

impl WorkerRetirementReport {
    /// Returns `true` iff every hardware domain worker retired cleanly.
    #[must_use]
    pub const fn all_retired(&self) -> bool {
        self.unretired_domains.is_empty()
    }
}

pub(super) fn drop_tasks_safely(tasks: Vec<QueuedTask>) {
    for task in tasks {
        let _ = catch_unwind(AssertUnwindSafe(move || drop(task)));
    }
}

impl HardwareArbiter {
    pub(super) fn scan_domains_idle(
        &self,
        aborted_to_drop: &mut Vec<QueuedTask>,
    ) -> (Option<HardwareDomain>, Option<HardwareDomain>) {
        let (mut stopped, mut busy) = (None, None);
        for domain in HardwareDomain::ALL {
            let dom_idx = domain as usize;
            let exec = &self.executors[dom_idx];
            let (lock, _) = &*exec.queue;
            let mut q = lock
                .lock()
                .unwrap_or_else(|e| recover_poison(e, "arbiter_shutdown"));
            let (pruned_p0, aborted) = q.prune_aborted();
            if pruned_p0 > 0 {
                self.fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
            }
            aborted_to_drop.extend(aborted);
            if q.stopped {
                stopped = Some(domain);
                break;
            }
            if q.total_len() > 0
                || exec.in_flight.load(Ordering::SeqCst)
                || exec.caller_in_flight.load(Ordering::SeqCst) > 0
                || self.fence.p0_pending[dom_idx].load(Ordering::Acquire) > 0
            {
                busy = Some(domain);
                break;
            }
        }
        (stopped, busy)
    }

    pub(super) fn poison_on_timeout(
        &self,
        prev: u8,
        domain: HardwareDomain,
        priority: ArbiterPriority,
    ) {
        if prev == super::TASK_STARTED
            || (prev == super::TASK_PENDING
                && domain == HardwareDomain::Ec
                && priority == ArbiterPriority::P0Safety)
        {
            for d in HardwareDomain::ALL {
                if super::PhysicalConflictSet::conflicts_with(domain, d) {
                    self.mark_domain_poisoned(d);
                }
            }
        }
    }
}

impl Drop for HardwareArbiter {
    fn drop(&mut self) {
        self.shutdown_workers();
    }
}
