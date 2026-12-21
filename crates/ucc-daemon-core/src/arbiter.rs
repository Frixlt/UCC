// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous Single-Writer `HardwareArbiter` with P0–P4 priority queues, `DomainMask`,
//! `PhysicalConflictSet` bus serialization (`F-06`), packed atomic `(OwnershipState, p0_latch,
//! arbiter_epoch)` fencing (`F-02`), `catch_unwind` panic isolation, bounded worker shutdown,
//! reentrancy guard, and fail-closed `Poisoned` domain handling (`M16.ARBITER`, `C01`, `C02`, `C03`).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ucc_contracts::OwnershipState;
use ucc_core::clock::DeterministicClock;

use crate::arbiter_queue::{AbortFlag, BoxedTask, DomainQueue};
pub use crate::arbiter_queue::{
    ArbiterError, ArbiterLimits, ArbiterPriority, DomainMask, HardwareDomain,
};
use crate::state::HardwareHealth;

#[path = "arbiter_conflict.rs"]
pub(crate) mod arbiter_conflict;
use arbiter_conflict::{
    check_admission, checked_next_epoch, enqueue_into_queue, u8_to_health, ConflictLocks,
    EnqueueOutcome, InFlightGuard, TaskSlot, HEALTH_DEGRADED, HEALTH_HEALTHY, HEALTH_POISONED,
    TASK_ABORTED, TASK_PENDING, TASK_STARTED,
};
#[cfg(kani)]
pub(crate) use arbiter_conflict::{
    pack_ownership_epoch as pack_ownership_epoch_for_proof,
    unpack_ownership_epoch as unpack_ownership_epoch_for_proof, EPOCH_MASK as EPOCH_MASK_FOR_PROOF,
};
#[doc(hidden)]
pub use arbiter_conflict::{
    pack_ownership_epoch, unpack_ownership_epoch, EPOCH_MASK, OWNERSHIP_TAG_SHIFT, P0_LATCH_BIT,
};
pub use arbiter_conflict::{PhysicalBus, PhysicalConflictSet};

thread_local! {
    static CURRENT_WORKER_DOMAIN: Cell<Option<HardwareDomain>> = const { Cell::new(None) };
}

thread_local! {
    static WORKER_P0_RELEASED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Debug)]
#[repr(align(64))]
pub(crate) struct FenceState {
    /// Atomically packs `(OwnershipState tag, p0_latch bit, 61-bit epoch)` (`F-02`).
    pub(super) ownership_epoch: AtomicU64,
    pub(super) shutting_down: AtomicBool,
    pub(super) p0_pending: [AtomicUsize; 6],
    pub(super) health: [AtomicU8; 6],
}

impl FenceState {
    fn new() -> Self {
        Self {
            ownership_epoch: AtomicU64::new(pack_ownership_epoch(OwnershipState::Free, false, 1)),
            shutting_down: AtomicBool::new(false),
            p0_pending: std::array::from_fn(|_| AtomicUsize::new(0)),
            health: std::array::from_fn(|_| AtomicU8::new(HEALTH_HEALTHY)),
        }
    }

    fn new_fenced_fallback() -> Self {
        Self {
            ownership_epoch: AtomicU64::new(pack_ownership_epoch(
                OwnershipState::Fenced(0),
                true,
                0,
            )),
            shutting_down: AtomicBool::new(true),
            p0_pending: std::array::from_fn(|_| AtomicUsize::new(0)),
            health: std::array::from_fn(|_| AtomicU8::new(HEALTH_DEGRADED)),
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
        let (ownership, p0_latch, epoch) =
            unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire));
        if epoch != self.issued_epoch {
            return true;
        }
        if self.is_p0 {
            return matches!(ownership, OwnershipState::Free);
        }
        !matches!(ownership, OwnershipState::Claimed(_))
            || p0_latch
            || self.fence.p0_pending[self.domain as usize].load(Ordering::Acquire) > 0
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
    ownership_tx: RwLock<()>,
    limits: ArbiterLimits,
    executors: [DomainExecutor; 6],
    exited_workers: Arc<(Mutex<usize>, Condvar)>,
    shutdown_state: (Mutex<ShutdownState>, Condvar),
}

impl HardwareArbiter {
    /// Creates a new `HardwareArbiter` and spawns the 6 dedicated Single-Writer OS worker threads.
    ///
    /// If the OS refuses to spawn any worker thread, returns a fail-closed fenced fallback
    /// instance (all 6 domains marked exited/stopped, `shutting_down = true`, ownership
    /// `Fenced(0)` with `p0_latch = true`) so no submission can execute and no thread panics.
    /// Prefer [`Self::try_new`] in production call sites that need fallible startup handling.
    #[must_use]
    pub fn new(limits: ArbiterLimits) -> Self {
        Self::try_new(limits).unwrap_or_else(|_| Self::new_fenced_fallback(limits))
    }

    /// Constructs a fail-closed, already-stopped `HardwareArbiter` with no OS worker threads.
    fn new_fenced_fallback(limits: ArbiterLimits) -> Self {
        let executors: [DomainExecutor; 6] = std::array::from_fn(|_| {
            let mut queue = DomainQueue::new();
            queue.stopped = true;
            DomainExecutor {
                queue: Arc::new((Mutex::new(queue), Condvar::new())),
                exited: Arc::new(AtomicBool::new(true)),
                in_flight: Arc::new(AtomicBool::new(false)),
                aborted_hint: AtomicBool::new(false),
                handle: Mutex::new(None),
            }
        });
        Self {
            fence: Arc::new(FenceState::new_fenced_fallback()),
            ownership_tx: RwLock::new(()),
            limits,
            executors,
            exited_workers: Arc::new((Mutex::new(HardwareDomain::ALL.len()), Condvar::new())),
            shutdown_state: (Mutex::new(ShutdownState::Completed), Condvar::new()),
        }
    }

    /// Fallible constructor spawning the 6 dedicated Single-Writer OS worker threads.
    pub fn try_new(limits: ArbiterLimits) -> io::Result<Self> {
        let fence = Arc::new(FenceState::new());
        let conflict_locks = Arc::new(ConflictLocks::new());
        let exited_workers = Arc::new((Mutex::new(0usize), Condvar::new()));
        let mut built: Vec<DomainExecutor> = Vec::with_capacity(6);
        for domain in HardwareDomain::ALL {
            let queue = Arc::new((Mutex::new(DomainQueue::new()), Condvar::new()));
            let exited = Arc::new(AtomicBool::new(false));
            let in_flight = Arc::new(AtomicBool::new(false));
            let q_clone = Arc::clone(&queue);
            let f_clone = Arc::clone(&fence);
            let cl_clone = Arc::clone(&conflict_locks);
            let ex_clone = Arc::clone(&exited);
            let if_clone = Arc::clone(&in_flight);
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
                Self::worker_loop(domain, &q_clone, &f_clone, &cl_clone, &if_clone);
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
        let executors: [DomainExecutor; 6] = built.try_into().map_err(|_| {
            std::io::Error::other("expected exactly 6 HardwareDomain executor workers")
        })?;

        Ok(Self {
            fence,
            ownership_tx: RwLock::new(()),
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
        conflict_locks: &ConflictLocks,
        in_flight: &Arc<AtomicBool>,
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
                        // F-02: Publish `in_flight = true` BEFORE releasing queue lock, BEFORE
                        // checking epoch, and BEFORE `TASK_PENDING -> TASK_STARTED` so
                        // `claim_ownership()` cannot observe a quiescent gap across any domain.
                        in_flight.store(true, Ordering::SeqCst);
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
            let _in_flight_guard = InFlightGuard::new(in_flight);
            WORKER_P0_RELEASED.with(|c| c.set(false));
            struct P0PendingGuard<'a> {
                is_p0: bool,
                fence: &'a FenceState,
                dom_idx: usize,
            }
            impl Drop for P0PendingGuard<'_> {
                fn drop(&mut self) {
                    if self.is_p0 && !WORKER_P0_RELEASED.with(|c| c.replace(false)) {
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
                item.run(fence, conflict_locks, in_flight, token);
            }));
        }
    }

    /// Returns current `(OwnershipState, arbiter_epoch)` atomically.
    #[must_use]
    pub fn ownership_and_epoch(&self) -> (OwnershipState, u64) {
        let (ownership, _, epoch) =
            unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire));
        (ownership, epoch)
    }

    /// Returns whether the atomic `p0_latch` bit is currently set (`F-02`).
    #[must_use]
    pub fn p0_latch_active(&self) -> bool {
        unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire)).1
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

    /// Returns the configured per-priority queue limits (`R3-W3-1`).
    #[must_use]
    pub const fn limits(&self) -> ArbiterLimits {
        self.limits
    }

    /// Returns current `OwnershipState`.
    #[must_use]
    pub fn ownership(&self) -> OwnershipState {
        self.ownership_and_epoch().0
    }

    /// Waits up to `timeout` until all domains in `HardwareDomain::ALL` have no live queued
    /// work and no in-flight task (`W9-R3`), returning `true` once quiescent or `false` if
    /// `timeout` elapses, any worker stopped, `shutting_down` is set, `HardwareDomain::Ec` is
    /// `Poisoned`, or `cancelled()` returns `true`.
    pub fn wait_quiescent_until(&self, timeout: Duration, cancelled: impl FnMut() -> bool) -> bool {
        let clock = ucc_core::clock::MonotonicDeterministicClock::new();
        self.wait_quiescent_until_with_clock(timeout, &clock, cancelled)
    }

    /// Deterministic clock-injected variant of [`Self::wait_quiescent_until`] (`CLOCK_HYGIENE`).
    pub fn wait_quiescent_until_with_clock(
        &self,
        timeout: Duration,
        clock: &dyn DeterministicClock,
        mut cancelled: impl FnMut() -> bool,
    ) -> bool {
        let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        let deadline_ns = clock.awake_now().0.saturating_add(timeout_ns);
        let wait_mu = Mutex::new(());
        let wait_cv = Condvar::new();
        loop {
            if cancelled()
                || self.fence.shutting_down.load(Ordering::SeqCst)
                || self.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned
            {
                return false;
            }
            let (all_idle, any_stopped) = self.poll_quiescence_once();
            if any_stopped {
                return false;
            }
            if all_idle {
                return true;
            }
            let now_ns = clock.awake_now().0;
            if now_ns >= deadline_ns {
                return false;
            }
            let remaining_ns = deadline_ns.saturating_sub(now_ns);
            let step = Duration::from_nanos(remaining_ns).min(Duration::from_millis(1));
            let guard = wait_mu.lock().unwrap_or_else(|e| e.into_inner());
            let _ = wait_cv.wait_timeout(guard, step);
        }
    }

    fn poll_quiescence_once(&self) -> (bool, bool) {
        let mut aborted_to_drop = Vec::new();
        let mut all_idle = true;
        let mut any_stopped = false;
        for domain in HardwareDomain::ALL {
            let dom_idx = domain as usize;
            let exec = &self.executors[dom_idx];
            let (lock, _) = &*exec.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (pruned_p0, aborted) = q.prune_aborted();
            if pruned_p0 > 0 {
                self.fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
            }
            aborted_to_drop.extend(aborted);
            if q.stopped {
                any_stopped = true;
                break;
            }
            if q.total_len() > 0
                || exec.in_flight.load(Ordering::SeqCst)
                || self.fence.p0_pending[dom_idx].load(Ordering::Acquire) > 0
            {
                all_idle = false;
                break;
            }
        }
        drop_tasks_safely(aborted_to_drop);
        (all_idle, any_stopped)
    }

    /// Claims hardware ownership (e.g., startup or resume) and increments `arbiter_epoch`.
    /// Refuses to claim if `HardwareDomain::Ec` is `Poisoned`, if shutting down, or if any
    /// domain in `HardwareDomain::ALL` has an in-flight task or live queued work (`F-02`, `C01`).
    pub fn claim_ownership(&self) -> Result<u64, ArbiterError> {
        self.claim_ownership_with_state().map(|(_, epoch)| epoch)
    }

    /// Claims hardware ownership and returns `(OwnershipState, arbiter_epoch)` atomically under
    /// the ownership lock.
    pub fn claim_ownership_with_state(&self) -> Result<(OwnershipState, u64), ArbiterError> {
        let mut aborted_to_drop = Vec::new();
        let res = {
            let _tx = self.ownership_tx.write().unwrap_or_else(|e| e.into_inner());
            if self.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
                Err(ArbiterError::DomainPoisoned { domain: "ec" })
            } else if self.fence.shutting_down.load(Ordering::SeqCst) {
                Err(ArbiterError::WorkerStopped { domain: "ec" })
            } else {
                let mut stopped_domain = None;
                let mut busy_domain = None;
                for domain in HardwareDomain::ALL {
                    let dom_idx = domain as usize;
                    let exec = &self.executors[dom_idx];
                    let (lock, _) = &*exec.queue;
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let (pruned_p0, aborted) = q.prune_aborted();
                    if pruned_p0 > 0 {
                        self.fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
                    }
                    aborted_to_drop.extend(aborted);
                    if q.stopped {
                        stopped_domain = Some(domain);
                        break;
                    }
                    if q.total_len() > 0
                        || exec.in_flight.load(Ordering::SeqCst)
                        || self.fence.p0_pending[dom_idx].load(Ordering::Acquire) > 0
                    {
                        busy_domain = Some(domain);
                        break;
                    }
                }
                if let Some(domain) = stopped_domain {
                    Err(ArbiterError::WorkerStopped {
                        domain: domain.as_str(),
                    })
                } else if let Some(domain) = busy_domain {
                    Err(ArbiterError::Fenced {
                        domain: domain.as_str(),
                        ownership: self.ownership(),
                    })
                } else if self.fence.shutting_down.load(Ordering::SeqCst) {
                    Err(ArbiterError::WorkerStopped { domain: "ec" })
                } else {
                    let (_, _, cur_epoch) =
                        unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::SeqCst));
                    if let Some(next) = checked_next_epoch(cur_epoch) {
                        let own = OwnershipState::Claimed(next);
                        self.fence
                            .ownership_epoch
                            .store(pack_ownership_epoch(own, false, next), Ordering::SeqCst);
                        Ok((own, next))
                    } else {
                        self.fence.ownership_epoch.store(
                            pack_ownership_epoch(
                                OwnershipState::Fenced(EPOCH_MASK),
                                true,
                                EPOCH_MASK,
                            ),
                            Ordering::SeqCst,
                        );
                        Err(ArbiterError::Fenced {
                            domain: "ec",
                            ownership: OwnershipState::Fenced(EPOCH_MASK),
                        })
                    }
                }
            }
        };
        drop_tasks_safely(aborted_to_drop);
        res
    }

    /// Transitions ownership after P0 handoff (`Free` on clean shutdown, `Fenced` on failure or
    /// when `HardwareDomain::Ec` is `Poisoned`).
    pub fn release_ownership(&self, target: OwnershipState) -> (OwnershipState, u64) {
        let _tx = self.ownership_tx.write().unwrap_or_else(|e| e.into_inner());
        let (_, cur_latch, cur_epoch) =
            unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::SeqCst));
        let any_poisoned = HardwareDomain::ALL
            .iter()
            .any(|&d| self.domain_health(d) == HardwareHealth::Poisoned);
        let unretired_on_shutdown = self.fence.shutting_down.load(Ordering::Acquire)
            && !self.unretired_domains_mask().is_empty();
        let (resolved, next_latch) = if any_poisoned || unretired_on_shutdown {
            (OwnershipState::Fenced(cur_epoch), true)
        } else {
            match target {
                OwnershipState::Free => (OwnershipState::Free, cur_latch),
                _ => (OwnershipState::Fenced(cur_epoch), true),
            }
        };
        self.fence.ownership_epoch.store(
            pack_ownership_epoch(resolved, next_latch, cur_epoch),
            Ordering::SeqCst,
        );
        (resolved, cur_epoch)
    }

    /// Atomically increments `arbiter_epoch`, sets `p0_latch = true`, and moves ownership to
    /// `Revoking` or `Fenced` in a single `AtomicU64` store (`F-02`).
    /// All queued P1–P4 tasks observe `FencingToken::is_cancelled() == true`.
    pub fn engage_p0_fence(&self, target_ownership: OwnershipState) -> u64 {
        self.engage_p0_fence_with_state(target_ownership).1
    }

    /// Atomically engages a P0 fence and returns `(OwnershipState, arbiter_epoch)` under the
    /// ownership lock.
    pub fn engage_p0_fence_with_state(
        &self,
        target_ownership: OwnershipState,
    ) -> (OwnershipState, u64) {
        let _tx = self.ownership_tx.write().unwrap_or_else(|e| e.into_inner());
        let (_, _, cur_epoch) =
            unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::SeqCst));
        let Some(next) = checked_next_epoch(cur_epoch) else {
            let own = OwnershipState::Fenced(EPOCH_MASK);
            self.fence.ownership_epoch.store(
                pack_ownership_epoch(own, true, EPOCH_MASK),
                Ordering::SeqCst,
            );
            return (own, EPOCH_MASK);
        };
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
            .store(pack_ownership_epoch(next_own, true, next), Ordering::SeqCst);
        (next_own, next)
    }

    /// Marks `domain` as `Poisoned` (draining queued waiters with `DomainPoisoned`).
    /// For `HardwareDomain::Ec`, atomically engages P0 fence (`OwnershipState::Fenced`) under
    /// `self.ownership_tx` before mutating `exec.queue` (matching `claim_ownership` lock order).
    pub fn mark_domain_poisoned(&self, domain: HardwareDomain) {
        let _own_guard = if domain == HardwareDomain::Ec {
            let tx = self.ownership_tx.write().unwrap_or_else(|e| e.into_inner());
            let (_, _, cur_epoch) =
                unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::SeqCst));
            let next = checked_next_epoch(cur_epoch).unwrap_or(EPOCH_MASK);
            self.fence.ownership_epoch.store(
                pack_ownership_epoch(OwnershipState::Fenced(next), true, next),
                Ordering::SeqCst,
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
        let (pre_ownership, pre_p0_latch, _) =
            unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire));
        if let Some(err) = check_admission(dom, priority, pre_ownership, pre_p0_latch) {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(op)));
            return Err(err);
        }
        if self.fence.shutting_down.load(Ordering::Acquire) {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(op)));
            return Err(ArbiterError::WorkerStopped { domain: dom });
        }

        let exec = &self.executors[dom_idx];
        let slot = Arc::new(TaskSlot::<T>::new());
        let slot_for_worker = Arc::clone(&slot);
        let slot_state_for_queue: Arc<dyn AbortFlag> = Arc::clone(&slot) as _;

        let boxed: BoxedTask = Box::new(
            move |fence: &FenceState,
                  arg: Result<(&ConflictLocks, &AtomicBool, FencingToken), ArbiterError>| {
                let out = match arg {
                    Err(err) => Err(err),
                    Ok((conflict_locks, in_flight, token)) => {
                        let res = {
                            let _bus_guard = conflict_locks.lock_for(domain);
                            let (ownership, p0_latch, current_epoch) = unpack_ownership_epoch(
                                fence.ownership_epoch.load(Ordering::SeqCst),
                            );
                            let cancelled = if priority == ArbiterPriority::P0Safety {
                                matches!(ownership, OwnershipState::Free)
                            } else {
                                !matches!(ownership, OwnershipState::Claimed(_))
                                    || p0_latch
                                    || fence.p0_pending[dom_idx].load(Ordering::Acquire) > 0
                            };
                            if fence.health[dom_idx].load(Ordering::Acquire) == HEALTH_POISONED {
                                Err(ArbiterError::DomainPoisoned { domain: dom })
                            } else if fence.shutting_down.load(Ordering::Acquire) {
                                Err(ArbiterError::WorkerStopped { domain: dom })
                            } else if current_epoch != token.issued_epoch {
                                Err(ArbiterError::StaleEpoch {
                                    issued_epoch: token.issued_epoch,
                                    current_epoch,
                                })
                            } else if cancelled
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
                                match catch_unwind(AssertUnwindSafe(move || op(token))) {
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
                                }
                            }
                        };
                        // W20-08: Release `p0_pending` BEFORE clearing `in_flight` so
                        // `InvP0PendingAccounting` holds before waking the caller or allowing
                        // `claim_ownership()` to observe quiescence.
                        if priority == ArbiterPriority::P0Safety {
                            fence.p0_pending[dom_idx].fetch_sub(1, Ordering::AcqRel);
                            WORKER_P0_RELEASED.with(|c| c.set(true));
                        }
                        // R3-1 / F-02: Only clear `in_flight` on the worker execution path
                        // (`Ok(token)`) so external `QueuedTask::cancel()` calls never clobber
                        // an active task's quiescence flag.
                        in_flight.store(false, Ordering::SeqCst);
                        res
                    }
                };
                slot_for_worker.complete(out);
            },
        );

        let (outcome, issued_epoch) = {
            let _tx = self.ownership_tx.read().unwrap_or_else(|e| e.into_inner());
            let (ownership, p0_latch, issued_epoch) =
                unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::SeqCst));
            let outcome = if let Some(err) = check_admission(dom, priority, ownership, p0_latch) {
                EnqueueOutcome::rejected(err, boxed)
            } else {
                let (lock, _) = &*exec.queue;
                let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                enqueue_into_queue(
                    &mut q,
                    &self.fence,
                    &exec.aborted_hint,
                    &self.limits,
                    domain,
                    priority,
                    issued_epoch,
                    coalesce_key,
                    is_lifecycle_handoff,
                    slot_state_for_queue,
                    boxed,
                )
            };
            (outcome, issued_epoch)
        };
        if outcome.wake_worker {
            exec.queue.1.notify_one();
        }
        drop_tasks_safely(outcome.aborted_to_drop);
        if let Some((old, err)) = outcome.evicted_to_cancel {
            let _ = catch_unwind(AssertUnwindSafe(|| old.cancel(&self.fence, err)));
        }
        for old in outcome.stale_to_cancel {
            let stale_err = ArbiterError::StaleEpoch {
                issued_epoch: old.issued_epoch,
                current_epoch: issued_epoch,
            };
            let _ = catch_unwind(AssertUnwindSafe(|| old.cancel(&self.fence, stale_err)));
        }
        if let Some(unused_task) = outcome.unused_task {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(unused_task)));
        }
        outcome.result?;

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
                for d in HardwareDomain::ALL {
                    if PhysicalConflictSet::conflicts_with(domain, d) {
                        self.mark_domain_poisoned(d);
                    }
                }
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
pub use arbiter_shutdown::WorkerRetirementReport;

#[cfg(test)]
mod tests {
    use super::{
        checked_next_epoch, pack_ownership_epoch, ArbiterError, ArbiterLimits, ArbiterPriority,
        HardwareArbiter, HardwareDomain, EPOCH_MASK,
    };
    use crate::state::HardwareHealth;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use ucc_contracts::OwnershipState;

    #[test]
    fn w2_01_fenced_fallback_is_fail_closed_and_shutdown_idempotent() {
        let arbiter = HardwareArbiter::new_fenced_fallback(ArbiterLimits::default());
        assert_eq!(
            arbiter.ownership_and_epoch(),
            (OwnershipState::Fenced(0), 0)
        );
        assert!(arbiter.p0_latch_active());
        for domain in HardwareDomain::ALL {
            assert_eq!(
                arbiter.domain_health(domain),
                HardwareHealth::Degraded,
                "W4-14: fallback domain {:?} with no worker thread must be Degraded",
                domain
            );
        }
        assert_eq!(
            arbiter.claim_ownership(),
            Err(ArbiterError::WorkerStopped { domain: "ec" })
        );
        assert_eq!(
            arbiter.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_millis(50),
                |_| 1u8,
            ),
            Err(ArbiterError::Fenced {
                domain: "ec",
                ownership: OwnershipState::Fenced(0),
            })
        );
        assert_eq!(
            arbiter.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P0Safety,
                None,
                Duration::from_millis(50),
                |_| 1u8,
            ),
            Err(ArbiterError::WorkerStopped { domain: "ec" })
        );
        arbiter.shutdown_workers();
        arbiter.shutdown_workers();
        drop(arbiter);
    }

    #[test]
    fn w4_13_checked_next_epoch_stops_at_epoch_mask() {
        assert_eq!(checked_next_epoch(0), Some(1));
        assert_eq!(checked_next_epoch(EPOCH_MASK - 1), Some(EPOCH_MASK));
        assert_eq!(checked_next_epoch(EPOCH_MASK), None);
        assert_eq!(checked_next_epoch(u64::MAX), None);
    }

    #[test]
    fn w4_13_epoch_mask_saturation_fails_closed_across_transitions() {
        let arbiter = HardwareArbiter::new(ArbiterLimits::default());
        arbiter.fence.ownership_epoch.store(
            pack_ownership_epoch(OwnershipState::Free, false, EPOCH_MASK),
            Ordering::SeqCst,
        );
        assert_eq!(
            arbiter.claim_ownership(),
            Err(ArbiterError::Fenced {
                domain: "ec",
                ownership: OwnershipState::Fenced(EPOCH_MASK),
            })
        );
        assert_eq!(
            arbiter.ownership_and_epoch(),
            (OwnershipState::Fenced(EPOCH_MASK), EPOCH_MASK)
        );
        assert!(arbiter.p0_latch_active());

        // engage_p0_fence with Revoking target must still fail closed to Fenced(EPOCH_MASK).
        arbiter.fence.ownership_epoch.store(
            pack_ownership_epoch(OwnershipState::Claimed(EPOCH_MASK), false, EPOCH_MASK),
            Ordering::SeqCst,
        );
        assert_eq!(
            arbiter.engage_p0_fence(OwnershipState::Revoking(0)),
            EPOCH_MASK
        );
        assert_eq!(
            arbiter.ownership_and_epoch(),
            (OwnershipState::Fenced(EPOCH_MASK), EPOCH_MASK)
        );
        assert!(arbiter.p0_latch_active());

        // mark_domain_poisoned(Ec) at EPOCH_MASK must latch Fenced(EPOCH_MASK) and poison Ec.
        arbiter.fence.ownership_epoch.store(
            pack_ownership_epoch(OwnershipState::Claimed(EPOCH_MASK), false, EPOCH_MASK),
            Ordering::SeqCst,
        );
        arbiter.mark_domain_poisoned(HardwareDomain::Ec);
        assert_eq!(
            arbiter.ownership_and_epoch(),
            (OwnershipState::Fenced(EPOCH_MASK), EPOCH_MASK)
        );
        assert!(arbiter.p0_latch_active());
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Poisoned
        );
        arbiter.shutdown_workers();
    }

    #[test]
    fn w6_01_claim_ownership_rejects_stopped_or_concurrently_shutting_down_arbiter() {
        // 1. After shutdown_workers(), claim_ownership() must return WorkerStopped and never Claimed.
        let arbiter = HardwareArbiter::new(ArbiterLimits::default());
        arbiter.shutdown_workers();
        assert_eq!(
            arbiter.claim_ownership(),
            Err(ArbiterError::WorkerStopped { domain: "ec" })
        );
        assert_eq!(arbiter.ownership(), OwnershipState::Free);

        // 2. Deterministic TOCTOU check on `q.stopped` inside the domain scan loop.
        let arbiter = std::sync::Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        {
            let cpu_idx = HardwareDomain::SysfsCpu as usize;
            let (lock, _) = &*arbiter.executors[cpu_idx].queue;
            let mut q_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let arb_clone = std::sync::Arc::clone(&arbiter);
            let claim_handle = std::thread::spawn(move || arb_clone.claim_ownership());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while arbiter.ownership_tx.try_write().is_ok() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for claim_ownership to acquire ownership_tx"
                );
                std::thread::yield_now();
            }
            q_guard.stopped = true;
            drop(q_guard);
            assert_eq!(
                claim_handle.join().expect("claim thread"),
                Err(ArbiterError::WorkerStopped {
                    domain: "sysfs_cpu"
                })
            );
        }
        assert_eq!(arbiter.ownership(), OwnershipState::Free);
        arbiter.shutdown_workers();

        // 3. Deterministic TOCTOU check on `shutting_down` re-read right before ownership_epoch.store.
        let arbiter = std::sync::Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        {
            let last_idx = HardwareDomain::ALL[HardwareDomain::ALL.len() - 1] as usize;
            let (lock, _) = &*arbiter.executors[last_idx].queue;
            let q_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let arb_clone = std::sync::Arc::clone(&arbiter);
            let claim_handle = std::thread::spawn(move || arb_clone.claim_ownership());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while arbiter.ownership_tx.try_write().is_ok() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for claim_ownership to acquire ownership_tx"
                );
                std::thread::yield_now();
            }
            arbiter.fence.shutting_down.store(true, Ordering::SeqCst);
            drop(q_guard);
            assert_eq!(
                claim_handle.join().expect("claim thread"),
                Err(ArbiterError::WorkerStopped { domain: "ec" })
            );
        }
        assert_eq!(arbiter.ownership(), OwnershipState::Free);
        arbiter.shutdown_workers();

        // 4. Concurrent race between shutdown_workers() and claim_ownership().
        for _ in 0..16 {
            let arbiter = std::sync::Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let a1 = std::sync::Arc::clone(&arbiter);
            let b1 = std::sync::Arc::clone(&barrier);
            let t_shutdown = std::thread::spawn(move || {
                b1.wait();
                a1.shutdown_workers();
            });
            barrier.wait();
            let claim_res = arbiter.claim_ownership();
            t_shutdown.join().expect("shutdown thread");
            if let Err(err) = claim_res {
                assert!(matches!(err, ArbiterError::WorkerStopped { .. }));
                assert_eq!(arbiter.ownership(), OwnershipState::Free);
            }
            // Once shutdown_workers() has completed, any subsequent claim_ownership() must fail closed.
            let state_after_shutdown = arbiter.ownership_and_epoch();
            assert_eq!(
                arbiter.claim_ownership(),
                Err(ArbiterError::WorkerStopped { domain: "ec" })
            );
            assert_eq!(arbiter.ownership_and_epoch(), state_after_shutdown);
        }
    }

    #[test]
    fn w9_r3_wait_quiescent_until_drains_in_flight_non_ec_before_claim() {
        let arbiter = std::sync::Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _epoch = arbiter.claim_ownership().expect("initial claim");
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let arb_worker = std::sync::Arc::clone(&arbiter);
        let worker_handle = std::thread::spawn(move || {
            arb_worker.execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_token| {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                },
            )
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("sysfs task must enter worker");

        let _ = arbiter.engage_p0_fence(OwnershipState::Revoking(0));
        let _ = arbiter.release_ownership(OwnershipState::Fenced(0));

        // Immediate non-blocking claim_ownership() fails closed while SysfsDevice is in flight.
        assert!(matches!(
            arbiter.claim_ownership(),
            Err(ArbiterError::Fenced {
                domain: "sysfs_device",
                ..
            })
        ));
        // Cancelled predicate short-circuits immediately.
        assert!(!arbiter.wait_quiescent_until(Duration::from_millis(200), || true));

        let release_handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            let _ = release_tx.send(());
        });
        assert!(
            arbiter.wait_quiescent_until(Duration::from_millis(500), || false),
            "wait_quiescent_until must observe SysfsDevice drain"
        );
        release_handle.join().expect("release thread");
        let _ = worker_handle.join().expect("worker thread");

        // Once quiescent, claim_ownership() succeeds cleanly.
        assert!(arbiter.claim_ownership().is_ok());
        arbiter.shutdown_workers();
    }
}
