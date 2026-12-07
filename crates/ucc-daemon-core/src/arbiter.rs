// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous Single-Writer `HardwareArbiter` with P0–P4 priority queues, `DomainMask`,
//! `arbiter_epoch` fencing, `catch_unwind` panic isolation, bounded worker shutdown,
//! reentrancy guard, and fail-closed `Poisoned` domain handling (`M16.ARBITER`, `C01`, `C02`, `C03`).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ucc_contracts::OwnershipState;

use crate::arbiter_queue::{AbortFlag, BoxedTask, DomainQueue, QueuedTask};
pub use crate::arbiter_queue::{
    ArbiterError, ArbiterLimits, ArbiterPriority, DomainMask, HardwareDomain,
};
use crate::state::HardwareHealth;

thread_local! {
    static CURRENT_WORKER_DOMAIN: Cell<Option<HardwareDomain>> = const { Cell::new(None) };
}

const OWNERSHIP_TAG_SHIFT: u32 = 62;
const EPOCH_MASK: u64 = (1u64 << OWNERSHIP_TAG_SHIFT) - 1;
const TAG_FREE: u64 = 0;
const TAG_CLAIMED: u64 = 1;
const TAG_REVOKING: u64 = 2;
const TAG_FENCED: u64 = 3;

const HEALTH_HEALTHY: u8 = 0;
const HEALTH_DEGRADED: u8 = 1;
const HEALTH_POISONED: u8 = 2;

const TASK_PENDING: u8 = 0;
const TASK_STARTED: u8 = 1;
const TASK_ABORTED: u8 = 2;

#[inline]
const fn pack_ownership_epoch(ownership: OwnershipState, epoch: u64) -> u64 {
    let tag = match ownership {
        OwnershipState::Free => TAG_FREE,
        OwnershipState::Claimed(_) => TAG_CLAIMED,
        OwnershipState::Revoking(_) => TAG_REVOKING,
        OwnershipState::Fenced(_) => TAG_FENCED,
    };
    (tag << OWNERSHIP_TAG_SHIFT) | (epoch & EPOCH_MASK)
}

#[inline]
const fn unpack_ownership_epoch(packed: u64) -> (OwnershipState, u64) {
    let epoch = packed & EPOCH_MASK;
    let ownership = match packed >> OWNERSHIP_TAG_SHIFT {
        TAG_FREE => OwnershipState::Free,
        TAG_CLAIMED => OwnershipState::Claimed(epoch),
        TAG_REVOKING => OwnershipState::Revoking(epoch),
        _ => OwnershipState::Fenced(epoch),
    };
    (ownership, epoch)
}

#[inline]
const fn u8_to_health(v: u8) -> HardwareHealth {
    match v {
        HEALTH_HEALTHY => HardwareHealth::Healthy,
        HEALTH_DEGRADED => HardwareHealth::Degraded,
        HEALTH_POISONED => HardwareHealth::Poisoned,
        _ => HardwareHealth::Unknown,
    }
}

#[derive(Debug)]
pub(crate) struct FenceState {
    ownership_epoch: AtomicU64,
    p0_latch: AtomicBool,
    shutting_down: AtomicBool,
    p0_pending: [AtomicUsize; 6],
    health: [AtomicU8; 6],
}

impl FenceState {
    fn new() -> Self {
        Self {
            ownership_epoch: AtomicU64::new(pack_ownership_epoch(OwnershipState::Free, 1)),
            p0_latch: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            p0_pending: std::array::from_fn(|_| AtomicUsize::new(0)),
            health: std::array::from_fn(|_| AtomicU8::new(HEALTH_HEALTHY)),
        }
    }
}

/// Epoch-fenced cancellation token checked before every hardware write (`M16 §1.4`, `C01`).
#[derive(Debug, Clone)]
pub struct FencingToken {
    issued_epoch: u64,
    domain: HardwareDomain,
    is_p0: bool,
    fence: Arc<FenceState>,
}

impl FencingToken {
    /// Epoch at which this work item was admitted.
    #[must_use]
    pub const fn issued_epoch(&self) -> u64 {
        self.issued_epoch
    }

    /// Returns `true` if the domain is poisoned, shutting down, epoch-stale, ownership-invalid,
    /// or preempted by P0 (`C01`).
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        if self.fence.health[self.domain as usize].load(Ordering::Acquire) == HEALTH_POISONED {
            return true;
        }
        if self.fence.shutting_down.load(Ordering::Acquire) {
            return true;
        }
        let (ownership, epoch) =
            unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire));
        if epoch != self.issued_epoch {
            return true;
        }
        if self.is_p0 {
            return matches!(ownership, OwnershipState::Free);
        }
        !matches!(ownership, OwnershipState::Claimed(_))
            || self.fence.p0_latch.load(Ordering::Acquire)
            || self.fence.p0_pending[self.domain as usize].load(Ordering::Acquire) > 0
    }
}

struct TaskSlot<T> {
    state: AtomicU8,
    result: Mutex<Option<Result<T, ArbiterError>>>,
    cvar: Condvar,
}

impl<T: Send> AbortFlag for TaskSlot<T> {
    fn is_aborted(&self) -> bool {
        self.state.load(Ordering::Acquire) == TASK_ABORTED
    }
}

impl<T> TaskSlot<T> {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(TASK_PENDING),
            result: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    fn complete(&self, out: Result<T, ArbiterError>) {
        {
            let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(out);
            }
        }
        self.cvar.notify_one();
    }
}

struct DomainExecutor {
    queue: Arc<(Mutex<DomainQueue>, Condvar)>,
    exited: Arc<AtomicBool>,
    in_flight: Arc<AtomicBool>,
    aborted_hint: AtomicBool,
    handle: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownState {
    NotStarted,
    InProgress(thread::ThreadId),
    Completed,
}

/// Synchronous Single-Writer `HardwareArbiter` (`M16.ARBITER`).
pub struct HardwareArbiter {
    fence: Arc<FenceState>,
    ownership_tx: Mutex<()>,
    limits: ArbiterLimits,
    executors: [DomainExecutor; 6],
    exited_workers: Arc<(Mutex<usize>, Condvar)>,
    shutdown_state: (Mutex<ShutdownState>, Condvar),
}

impl HardwareArbiter {
    /// Creates a new `HardwareArbiter` and spawns the 6 dedicated Single-Writer OS worker threads.
    ///
    /// Prefer [`Self::try_new`] in production call sites that need fallible startup handling.
    ///
    /// # Panics
    /// Panics if the OS refuses to spawn any of the 6 domain worker threads.
    #[must_use]
    pub fn new(limits: ArbiterLimits) -> Self {
        Self::try_new(limits).expect("failed to spawn HardwareArbiter worker thread")
    }

    /// Fallible constructor spawning the 6 dedicated Single-Writer OS worker threads.
    pub fn try_new(limits: ArbiterLimits) -> io::Result<Self> {
        let fence = Arc::new(FenceState::new());
        let exited_workers = Arc::new((Mutex::new(0usize), Condvar::new()));
        let mut built: Vec<DomainExecutor> = Vec::with_capacity(6);
        for domain in HardwareDomain::ALL {
            let queue = Arc::new((Mutex::new(DomainQueue::new()), Condvar::new()));
            let exited = Arc::new(AtomicBool::new(false));
            let in_flight = Arc::new(AtomicBool::new(false));
            let q_clone = Arc::clone(&queue);
            let f_clone = Arc::clone(&fence);
            let ex_clone = Arc::clone(&exited);
            let all_exited = Arc::clone(&exited_workers);
            let thread_name = format!("ucc-arbiter-{}", domain.as_str());
            let spawn_res = thread::Builder::new().name(thread_name).spawn(move || {
                struct WorkerExitGuard {
                    exited: Arc<AtomicBool>,
                    all_exited: Arc<(Mutex<usize>, Condvar)>,
                }
                impl Drop for WorkerExitGuard {
                    fn drop(&mut self) {
                        CURRENT_WORKER_DOMAIN.with(|cell| cell.set(None));
                        self.exited.store(true, Ordering::Release);
                        let (lock, cv) = &*self.all_exited;
                        let mut cnt = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *cnt = cnt.saturating_add(1);
                        cv.notify_all();
                    }
                }
                let _exit_guard = WorkerExitGuard {
                    exited: ex_clone,
                    all_exited,
                };
                CURRENT_WORKER_DOMAIN.with(|cell| cell.set(Some(domain)));
                Self::worker_loop(domain, &q_clone, &f_clone);
            });
            match spawn_res {
                Ok(handle) => built.push(DomainExecutor {
                    queue,
                    exited,
                    in_flight,
                    aborted_hint: AtomicBool::new(false),
                    handle: Mutex::new(Some(handle)),
                }),
                Err(err) => {
                    fence.shutting_down.store(true, Ordering::Release);
                    for exec in &built {
                        let (lock, cv) = &*exec.queue;
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        q.stopped = true;
                        cv.notify_all();
                    }
                    for exec in &built {
                        if let Some(h) =
                            exec.handle.lock().unwrap_or_else(|e| e.into_inner()).take()
                        {
                            let _ = h.join();
                        }
                    }
                    return Err(err);
                }
            }
        }
        let executors: [DomainExecutor; 6] = built
            .try_into()
            .unwrap_or_else(|_| unreachable!("exactly 6 HardwareDomain variants"));

        Ok(Self {
            fence,
            ownership_tx: Mutex::new(()),
            limits,
            executors,
            exited_workers,
            shutdown_state: (Mutex::new(ShutdownState::NotStarted), Condvar::new()),
        })
    }

    fn worker_loop(
        domain: HardwareDomain,
        queue: &(Mutex<DomainQueue>, Condvar),
        fence: &Arc<FenceState>,
    ) {
        let dom_idx = domain as usize;
        let (lock, cvar) = queue;
        loop {
            let (queued, aborted_to_drop, stopped) = {
                let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let (pruned_p0, aborted, next) = q.pop_next();
                    if pruned_p0 > 0 {
                        fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
                    }
                    if let Some((_pri, item)) = next {
                        break (Some(item), aborted, false);
                    }
                    if q.stopped {
                        break (None, aborted, true);
                    }
                    if !aborted.is_empty() {
                        break (None, aborted, false);
                    }
                    q.worker_waiting = true;
                    q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                    q.worker_waiting = false;
                }
            };
            drop_tasks_safely(aborted_to_drop);
            let Some(item) = queued else {
                if stopped {
                    break;
                }
                continue;
            };
            struct P0PendingGuard<'a> {
                is_p0: bool,
                fence: &'a FenceState,
                dom_idx: usize,
            }
            impl Drop for P0PendingGuard<'_> {
                fn drop(&mut self) {
                    if self.is_p0 {
                        self.fence.p0_pending[self.dom_idx].fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
            let _p0_guard = P0PendingGuard {
                is_p0: item.is_p0,
                fence,
                dom_idx,
            };
            let token = FencingToken {
                issued_epoch: item.issued_epoch,
                domain,
                is_p0: item.is_p0,
                fence: Arc::clone(fence),
            };
            let _ = catch_unwind(AssertUnwindSafe(move || {
                item.run(fence, token);
            }));
        }
    }

    /// Returns current `(OwnershipState, arbiter_epoch)` atomically.
    #[must_use]
    pub fn ownership_and_epoch(&self) -> (OwnershipState, u64) {
        unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire))
    }

    /// Returns current `arbiter_epoch`.
    #[must_use]
    pub fn arbiter_epoch(&self) -> u64 {
        self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK
    }

    /// Returns the instantaneous number of queued tasks in `(domain, priority)`.
    #[must_use]
    pub fn queued_len(&self, domain: HardwareDomain, priority: ArbiterPriority) -> usize {
        let (lock, _) = &*self.executors[domain as usize].queue;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .lane_len(priority)
    }

    /// Returns current `OwnershipState`.
    #[must_use]
    pub fn ownership(&self) -> OwnershipState {
        self.ownership_and_epoch().0
    }

    /// Claims hardware ownership (e.g., startup or resume) and increments `arbiter_epoch`.
    /// Refuses to claim if `HardwareDomain::Ec` is `Poisoned` (`C01`, `M16 §1.4`).
    pub fn claim_ownership(&self) -> Result<u64, ArbiterError> {
        let _tx = self.ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
        if self.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
            return Err(ArbiterError::DomainPoisoned { domain: "ec" });
        }
        if self.fence.shutting_down.load(Ordering::Acquire) {
            return Err(ArbiterError::WorkerStopped { domain: "ec" });
        }
        if self.executors[HardwareDomain::Ec as usize]
            .in_flight
            .load(Ordering::Acquire)
        {
            return Err(ArbiterError::Fenced {
                domain: "ec",
                ownership: self.ownership(),
            });
        }
        let cur_epoch = self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
        let next = cur_epoch + 1;
        self.fence.p0_latch.store(false, Ordering::Release);
        self.fence.ownership_epoch.store(
            pack_ownership_epoch(OwnershipState::Claimed(next), next),
            Ordering::Release,
        );
        Ok(next)
    }

    /// Transitions ownership after P0 handoff (`Free` on clean shutdown, `Fenced` on failure or
    /// when `HardwareDomain::Ec` is `Poisoned`).
    pub fn release_ownership(&self, target: OwnershipState) -> (OwnershipState, u64) {
        let _tx = self.ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
        let cur_epoch = self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
        let resolved = if self.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
            OwnershipState::Fenced(cur_epoch)
        } else {
            match target {
                OwnershipState::Free => OwnershipState::Free,
                _ => OwnershipState::Fenced(cur_epoch),
            }
        };
        self.fence
            .ownership_epoch
            .store(pack_ownership_epoch(resolved, cur_epoch), Ordering::Release);
        (resolved, cur_epoch)
    }

    /// Increments `arbiter_epoch`, sets `p0_latch = true`, and moves ownership to `Revoking` or `Fenced`.
    /// All queued P1–P4 tasks observe `FencingToken::is_cancelled() == true`.
    pub fn engage_p0_fence(&self, target_ownership: OwnershipState) -> u64 {
        let _tx = self.ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
        self.fence.p0_latch.store(true, Ordering::Release);
        let cur_epoch = self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
        let next = cur_epoch + 1;
        let next_own = if self.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
            OwnershipState::Fenced(next)
        } else {
            match target_ownership {
                OwnershipState::Revoking(_) => OwnershipState::Revoking(next),
                _ => OwnershipState::Fenced(next),
            }
        };
        self.fence
            .ownership_epoch
            .store(pack_ownership_epoch(next_own, next), Ordering::Release);
        next
    }

    /// Marks `domain` as `Poisoned` (draining queued waiters with `DomainPoisoned`).
    /// For `HardwareDomain::Ec`, atomically engages P0 fence (`OwnershipState::Fenced`) under
    /// `self.ownership_tx` before mutating `exec.queue` (matching `claim_ownership` lock order).
    pub fn mark_domain_poisoned(&self, domain: HardwareDomain) {
        let _own_guard = if domain == HardwareDomain::Ec {
            let tx = self.ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
            self.fence.p0_latch.store(true, Ordering::Release);
            let cur_epoch = self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
            let next = cur_epoch + 1;
            self.fence.ownership_epoch.store(
                pack_ownership_epoch(OwnershipState::Fenced(next), next),
                Ordering::Release,
            );
            Some(tx)
        } else {
            None
        };
        let dom_idx = domain as usize;
        let exec = &self.executors[dom_idx];
        let (lock, cv) = &*exec.queue;
        let drained_tasks = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            self.fence.health[dom_idx].store(HEALTH_POISONED, Ordering::Release);
            let (drained_p0, tasks) = q.take_all();
            if drained_p0 > 0 {
                self.fence.p0_pending[dom_idx].fetch_sub(drained_p0, Ordering::AcqRel);
            }
            cv.notify_all();
            tasks
        };
        drop(_own_guard);
        let err = ArbiterError::DomainPoisoned {
            domain: domain.as_str(),
        };
        for task in drained_tasks {
            let _ = catch_unwind(AssertUnwindSafe(|| task.cancel(&self.fence, err.clone())));
        }
    }

    /// Returns the health status of `domain`.
    #[must_use]
    pub fn domain_health(&self, domain: HardwareDomain) -> HardwareHealth {
        u8_to_health(self.fence.health[domain as usize].load(Ordering::Acquire))
    }

    pub(crate) fn mark_domain_degraded(&self, domain: HardwareDomain) {
        let _ = self.fence.health[domain as usize].compare_exchange(
            HEALTH_HEALTHY,
            HEALTH_DEGRADED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Returns the total number of queued tasks currently waiting on `domain`.
    #[must_use]
    pub fn queued_count(&self, domain: HardwareDomain) -> usize {
        let (lock, _) = &*self.executors[domain as usize].queue;
        lock.lock().unwrap_or_else(|e| e.into_inner()).total_len()
    }

    /// Returns a map of all 6 domain health statuses.
    #[must_use]
    pub fn all_domain_health(&self) -> BTreeMap<String, HardwareHealth> {
        HardwareDomain::ALL
            .iter()
            .map(|&d| (d.as_str().to_string(), self.domain_health(d)))
            .collect()
    }

    pub(super) fn execute_sync_inner<T, F>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        coalesce_key: Option<Cow<'static, str>>,
        timeout: Duration,
        is_lifecycle_handoff: bool,
        op: F,
    ) -> Result<T, ArbiterError>
    where
        T: Send + 'static,
        F: FnOnce(FencingToken) -> T + Send + 'static,
    {
        let dom = domain.as_str();
        let dom_idx = domain as usize;
        if let Some(current) = CURRENT_WORKER_DOMAIN.with(Cell::get) {
            return Err(ArbiterError::ReentrantCall {
                from_domain: current.as_str(),
                target_domain: dom,
            });
        }
        if self.domain_health(domain) == HardwareHealth::Poisoned {
            return Err(ArbiterError::DomainPoisoned { domain: dom });
        }
        let (ownership, issued_epoch) = self.ownership_and_epoch();
        if priority != ArbiterPriority::P0Safety {
            if !matches!(ownership, OwnershipState::Claimed(_)) {
                return Err(ArbiterError::Fenced {
                    domain: dom,
                    ownership,
                });
            }
            if self.fence.p0_latch.load(Ordering::Acquire) {
                return Err(ArbiterError::CancelledBeforeStart);
            }
        } else if matches!(ownership, OwnershipState::Free) {
            return Err(ArbiterError::Fenced {
                domain: dom,
                ownership,
            });
        }

        let exec = &self.executors[dom_idx];
        let slot = Arc::new(TaskSlot::<T>::new());
        let slot_for_worker = Arc::clone(&slot);
        let in_flight_for_worker = Arc::clone(&exec.in_flight);
        let slot_state_for_queue: Arc<dyn AbortFlag> = Arc::clone(&slot) as _;

        let boxed: BoxedTask = Box::new(
            move |fence: &FenceState, arg: Result<FencingToken, ArbiterError>| {
                let out = match arg {
                    Err(err) => Err(err),
                    Ok(token) => {
                        let current_epoch =
                            fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
                        if fence.health[dom_idx].load(Ordering::Acquire) == HEALTH_POISONED {
                            Err(ArbiterError::DomainPoisoned { domain: dom })
                        } else if fence.shutting_down.load(Ordering::Acquire) {
                            Err(ArbiterError::WorkerStopped { domain: dom })
                        } else if current_epoch != token.issued_epoch {
                            Err(ArbiterError::StaleEpoch {
                                issued_epoch: token.issued_epoch,
                                current_epoch,
                            })
                        } else if token.is_cancelled()
                            || slot_for_worker
                                .state
                                .compare_exchange(
                                    TASK_PENDING,
                                    TASK_STARTED,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_err()
                        {
                            Err(ArbiterError::CancelledBeforeStart)
                        } else {
                            in_flight_for_worker.store(true, Ordering::Release);
                            let res = match catch_unwind(AssertUnwindSafe(move || op(token))) {
                                Ok(v) => Ok(v),
                                Err(_) => {
                                    let _ = fence.health[dom_idx].compare_exchange(
                                        HEALTH_HEALTHY,
                                        HEALTH_DEGRADED,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    );
                                    Err(ArbiterError::TaskPanicked { domain: dom })
                                }
                            };
                            in_flight_for_worker.store(false, Ordering::Release);
                            res
                        }
                    }
                };
                slot_for_worker.complete(out);
            },
        );

        let mut boxed_opt = Some(boxed);
        let (enqueue_res, wake_worker, aborted_to_drop, evicted_to_cancel, stale_to_cancel) = {
            let (lock, _) = &*exec.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.stopped || self.fence.shutting_down.load(Ordering::Acquire) {
                (
                    Err(ArbiterError::WorkerStopped { domain: dom }),
                    false,
                    Vec::new(),
                    None,
                    Vec::new(),
                )
            } else if self.fence.health[dom_idx].load(Ordering::Acquire) == HEALTH_POISONED {
                (
                    Err(ArbiterError::DomainPoisoned { domain: dom }),
                    false,
                    Vec::new(),
                    None,
                    Vec::new(),
                )
            } else {
                let lane_at_limit = match priority {
                    ArbiterPriority::P0Safety => q.p0.len() >= self.limits.p0_limit,
                    ArbiterPriority::P1ProfileTx => q.p1.len() >= self.limits.p1_limit,
                    ArbiterPriority::P2Interactive => q.p2.len() >= self.limits.p2_limit,
                    ArbiterPriority::P3Periodic => q.p3.len() >= self.limits.p3_limit,
                    ArbiterPriority::P4Telemetry => q.p4.len() >= self.limits.p4_limit,
                };
                let aborted = if lane_at_limit || exec.aborted_hint.swap(false, Ordering::AcqRel) {
                    let (pruned_p0, aborted) = q.prune_aborted();
                    if pruned_p0 > 0 {
                        self.fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
                    }
                    aborted
                } else {
                    Vec::new()
                };
                let stale_p0 = if priority == ArbiterPriority::P0Safety
                    && (is_lifecycle_handoff || q.p0.len() >= self.limits.p0_limit)
                {
                    let stale = q.prune_stale_p0(issued_epoch);
                    if !stale.is_empty() {
                        self.fence.p0_pending[dom_idx].fetch_sub(stale.len(), Ordering::AcqRel);
                    }
                    stale
                } else {
                    Vec::new()
                };

                let mut evicted: Option<(QueuedTask, ArbiterError)> = None;
                let stored_key = if priority == ArbiterPriority::P2Interactive {
                    if let Some(key) = coalesce_key.as_deref() {
                        if let Some(pos) =
                            q.p2.iter()
                                .position(|t| t.coalesce_key.as_deref() == Some(key))
                        {
                            if let Some(old) = q.p2.remove(pos) {
                                evicted = Some((old, ArbiterError::Coalesced { domain: dom }));
                            }
                        }
                    }
                    coalesce_key
                } else {
                    None
                };

                let full = if is_lifecycle_handoff {
                    false
                } else {
                    match priority {
                        ArbiterPriority::P0Safety => q.p0.len() >= self.limits.p0_limit,
                        ArbiterPriority::P1ProfileTx => q.p1.len() >= self.limits.p1_limit,
                        ArbiterPriority::P2Interactive => q.p2.len() >= self.limits.p2_limit,
                        ArbiterPriority::P3Periodic => self.limits.p3_limit == 0,
                        ArbiterPriority::P4Telemetry => q.p4.len() >= self.limits.p4_limit,
                    }
                };
                if full {
                    (
                        Err(ArbiterError::QueueFull {
                            domain: dom,
                            priority,
                        }),
                        false,
                        aborted,
                        evicted,
                        stale_p0,
                    )
                } else {
                    let item = QueuedTask {
                        issued_epoch,
                        is_p0: priority == ArbiterPriority::P0Safety,
                        coalesce_key: stored_key,
                        slot_state: slot_state_for_queue,
                        task: boxed_opt.take().expect("task present"),
                    };
                    match priority {
                        ArbiterPriority::P0Safety if is_lifecycle_handoff => {
                            if let Some(old) = q.lifecycle_handoff.replace(item) {
                                let err = if old.issued_epoch < issued_epoch {
                                    ArbiterError::StaleEpoch {
                                        issued_epoch: old.issued_epoch,
                                        current_epoch: issued_epoch,
                                    }
                                } else {
                                    ArbiterError::CancelledBeforeStart
                                };
                                evicted = Some((old, err));
                            } else {
                                self.fence.p0_pending[dom_idx].fetch_add(1, Ordering::AcqRel);
                            }
                        }
                        ArbiterPriority::P0Safety => {
                            self.fence.p0_pending[dom_idx].fetch_add(1, Ordering::AcqRel);
                            q.p0.push_back(item);
                        }
                        ArbiterPriority::P1ProfileTx => q.p1.push_back(item),
                        ArbiterPriority::P2Interactive => q.p2.push_back(item),
                        ArbiterPriority::P3Periodic => {
                            if q.p3.len() >= self.limits.p3_limit {
                                if let Some(old) = q.p3.pop_front() {
                                    evicted = Some((old, ArbiterError::CancelledBeforeStart));
                                }
                            }
                            q.p3.push_back(item);
                        }
                        ArbiterPriority::P4Telemetry => q.p4.push_back(item),
                    }
                    let wake = q.worker_waiting;
                    (Ok(()), wake, aborted, evicted, stale_p0)
                }
            }
        };
        if wake_worker {
            exec.queue.1.notify_one();
        }
        drop_tasks_safely(aborted_to_drop);
        if let Some((old, err)) = evicted_to_cancel {
            let _ = catch_unwind(AssertUnwindSafe(|| old.cancel(&self.fence, err)));
        }
        for old in stale_to_cancel {
            let stale_err = ArbiterError::StaleEpoch {
                issued_epoch: old.issued_epoch,
                current_epoch: issued_epoch,
            };
            let _ = catch_unwind(AssertUnwindSafe(|| old.cancel(&self.fence, stale_err)));
        }
        if let Some(unused_task) = boxed_opt {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(unused_task)));
        }
        enqueue_res?;

        let guard = slot.result.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, wait_res) = slot
            .cvar
            .wait_timeout_while(guard, timeout, |res| res.is_none())
            .unwrap_or_else(|e| e.into_inner());

        if let Some(res) = guard.take() {
            return res;
        }
        if wait_res.timed_out() {
            drop(guard);
            let prev = slot
                .state
                .compare_exchange(
                    TASK_PENDING,
                    TASK_ABORTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .unwrap_or_else(|actual| actual);
            if prev == TASK_PENDING {
                exec.aborted_hint.store(true, Ordering::Release);
                let aborted_to_drop = {
                    let (lock, _) = &*exec.queue;
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    exec.aborted_hint.store(false, Ordering::Release);
                    let (pruned_p0, aborted) = q.prune_aborted();
                    if pruned_p0 > 0 {
                        self.fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
                    }
                    aborted
                };
                drop_tasks_safely(aborted_to_drop);
            }
            if prev == TASK_STARTED
                || (domain == HardwareDomain::Ec && priority == ArbiterPriority::P0Safety)
            {
                self.mark_domain_poisoned(domain);
            }
            return Err(ArbiterError::TimedOut {
                domain: dom,
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            });
        }
        Err(ArbiterError::CancelledBeforeStart)
    }
}

#[path = "arbiter_shutdown.rs"]
mod arbiter_shutdown;
use arbiter_shutdown::drop_tasks_safely;
