// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous Single-Writer `HardwareArbiter` with P0–P4 priority queues, `DomainMask`,
//! `arbiter_epoch` fencing, `catch_unwind` panic isolation, bounded worker shutdown,
//! reentrancy guard, and fail-closed `Poisoned` domain handling (`M16.ARBITER`, `C01`, `C02`, `C03`).

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;
use ucc_contracts::OwnershipState;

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

/// Physical hardware domain owning an exclusive Single-Writer OS worker thread (`M16 §1.4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum HardwareDomain {
    Ec = 0,
    SysfsCpu = 1,
    SysfsDevice = 2,
    Nvml = 3,
    HidLighting = 4,
    BleCooler = 5,
}

impl HardwareDomain {
    /// All 6 physical domains managed by `HardwareArbiter`.
    pub const ALL: [HardwareDomain; 6] = [
        Self::Ec,
        Self::SysfsCpu,
        Self::SysfsDevice,
        Self::Nvml,
        Self::HidLighting,
        Self::BleCooler,
    ];

    /// Stable lowercase identifier matching `StateSnapshot::observed.domain_health`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ec => "ec",
            Self::SysfsCpu => "sysfs_cpu",
            Self::SysfsDevice => "sysfs_device",
            Self::Nvml => "nvml",
            Self::HidLighting => "hid_lighting",
            Self::BleCooler => "ble_cooler",
        }
    }

    /// Returns the single-bit `DomainMask` for this domain.
    #[must_use]
    pub const fn mask(self) -> DomainMask {
        DomainMask(1u8 << (self as u8))
    }
}

/// Bitmask of physical hardware domains required by an operation (`M16 §1.4`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DomainMask(pub u8);

impl DomainMask {
    pub const NONE: Self = Self(0);
    pub const EC: Self = HardwareDomain::Ec.mask();
    pub const SYSFS_CPU: Self = HardwareDomain::SysfsCpu.mask();
    pub const SYSFS_DEVICE: Self = HardwareDomain::SysfsDevice.mask();
    pub const NVML: Self = HardwareDomain::Nvml.mask();
    pub const HID_LIGHTING: Self = HardwareDomain::HidLighting.mask();
    pub const BLE_COOLER: Self = HardwareDomain::BleCooler.mask();

    /// Bitwise union of two masks.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` if `domain` is included in this mask.
    #[must_use]
    pub const fn contains(self, domain: HardwareDomain) -> bool {
        (self.0 & domain.mask().0) != 0
    }
}

/// Priority classes enforced by `HardwareArbiter` (`P0 > P1 > P2 > P3 > P4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ArbiterPriority {
    P0Safety = 0,
    P1ProfileTx = 1,
    P2Interactive = 2,
    P3Periodic = 3,
    P4Telemetry = 4,
}

/// Per-domain bounded queue limits (`M16 §1.4`, §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArbiterLimits {
    pub p1_limit: usize,
    pub p2_limit: usize,
    pub p3_limit: usize,
    pub p4_limit: usize,
}

impl Default for ArbiterLimits {
    fn default() -> Self {
        Self {
            p1_limit: 8,
            p2_limit: 32,
            p3_limit: 8,
            p4_limit: 4,
        }
    }
}

#[derive(Debug)]
struct FenceState {
    ownership_epoch: AtomicU64,
    p0_latch: AtomicBool,
    p0_pending: [AtomicUsize; 6],
    health: [AtomicU8; 6],
}

impl FenceState {
    fn new() -> Self {
        Self {
            ownership_epoch: AtomicU64::new(pack_ownership_epoch(OwnershipState::Free, 1)),
            p0_latch: AtomicBool::new(false),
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

    /// Returns `true` if fenced out (P0 checks epoch only; P1–P4 also check `p0_latch`/`p0_pending`).
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        if (self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK) != self.issued_epoch {
            return true;
        }
        if self.is_p0 {
            return false;
        }
        self.fence.p0_latch.load(Ordering::Acquire)
            || self.fence.p0_pending[self.domain as usize].load(Ordering::Acquire) > 0
    }
}

/// Errors returned by `HardwareArbiter`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ArbiterError {
    #[error("domain `{domain}` is poisoned; no second writer thread will be spawned")]
    DomainPoisoned { domain: &'static str },
    #[error("arbiter fenced (ownership={ownership:?}) for domain `{domain}`")]
    Fenced {
        domain: &'static str,
        ownership: OwnershipState,
    },
    #[error("stale arbiter epoch: issued {issued_epoch}, current {current_epoch}")]
    StaleEpoch {
        issued_epoch: u64,
        current_epoch: u64,
    },
    #[error("queue full for domain `{domain}` at priority {priority:?}")]
    QueueFull {
        domain: &'static str,
        priority: ArbiterPriority,
    },
    #[error("operation timed out on domain `{domain}` after {timeout_ms} ms")]
    TimedOut {
        domain: &'static str,
        timeout_ms: u64,
    },
    #[error("operation coalesced by a newer interactive request on domain `{domain}`")]
    Coalesced { domain: &'static str },
    #[error("operation cancelled before hardware write due to P0 fencing or eviction")]
    CancelledBeforeStart,
    #[error("task panicked inside worker for domain `{domain}`")]
    TaskPanicked { domain: &'static str },
    #[error("reentrant arbiter call from worker `{from_domain}` into `{target_domain}` forbidden")]
    ReentrantCall {
        from_domain: &'static str,
        target_domain: &'static str,
    },
    #[error("arbiter worker for domain `{domain}` has stopped")]
    WorkerStopped { domain: &'static str },
}

type BoxedTask = Box<dyn FnOnce(&FenceState, Result<FencingToken, ArbiterError>) + Send + 'static>;

struct TaskSlot<T> {
    state: AtomicU8,
    result: Mutex<Option<Result<T, ArbiterError>>>,
    cvar: Condvar,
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
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(out);
        }
        self.cvar.notify_all();
    }
}

struct QueuedTask {
    issued_epoch: u64,
    is_p0: bool,
    coalesce_key: Option<String>,
    task: BoxedTask,
}

impl QueuedTask {
    fn cancel(self, fence: &FenceState, err: ArbiterError) {
        (self.task)(fence, Err(err));
    }
}

struct DomainQueue {
    p0: VecDeque<QueuedTask>,
    p1: VecDeque<QueuedTask>,
    p2: VecDeque<QueuedTask>,
    p3: VecDeque<QueuedTask>,
    p4: VecDeque<QueuedTask>,
    stopped: bool,
    consecutive_high_pri: u8,
    consecutive_above_p4: u8,
}

impl DomainQueue {
    fn new() -> Self {
        Self {
            p0: VecDeque::new(),
            p1: VecDeque::new(),
            p2: VecDeque::new(),
            p3: VecDeque::new(),
            p4: VecDeque::new(),
            stopped: false,
            consecutive_high_pri: 0,
            consecutive_above_p4: 0,
        }
    }

    /// Priority scheduling with anti-starvation budgets for P3 (after 8 P1/P2) and P4 (after 16 non-P4).
    fn pop_next(&mut self) -> Option<(ArbiterPriority, QueuedTask)> {
        if let Some(t) = self.p0.pop_front() {
            return Some((ArbiterPriority::P0Safety, t));
        }
        if self.consecutive_above_p4 >= 16 {
            if let Some(t) = self.p4.pop_front() {
                self.consecutive_high_pri = 0;
                self.consecutive_above_p4 = 0;
                return Some((ArbiterPriority::P4Telemetry, t));
            }
        }
        if self.consecutive_high_pri >= 8 {
            if let Some(t) = self.p3.pop_front() {
                self.consecutive_high_pri = 0;
                self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
                return Some((ArbiterPriority::P3Periodic, t));
            }
            if let Some(t) = self.p4.pop_front() {
                self.consecutive_high_pri = 0;
                self.consecutive_above_p4 = 0;
                return Some((ArbiterPriority::P4Telemetry, t));
            }
        }
        if let Some(t) = self.p1.pop_front() {
            self.consecutive_high_pri = self.consecutive_high_pri.saturating_add(1);
            self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
            return Some((ArbiterPriority::P1ProfileTx, t));
        }
        if let Some(t) = self.p2.pop_front() {
            self.consecutive_high_pri = self.consecutive_high_pri.saturating_add(1);
            self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
            return Some((ArbiterPriority::P2Interactive, t));
        }
        if let Some(t) = self.p3.pop_front() {
            self.consecutive_high_pri = 0;
            self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
            return Some((ArbiterPriority::P3Periodic, t));
        }
        if let Some(t) = self.p4.pop_front() {
            self.consecutive_high_pri = 0;
            self.consecutive_above_p4 = 0;
            return Some((ArbiterPriority::P4Telemetry, t));
        }
        None
    }

    fn drain_all_with(&mut self, fence: &FenceState, err: ArbiterError) -> usize {
        let p0_drained = self.p0.len();
        for q in [
            &mut self.p0,
            &mut self.p1,
            &mut self.p2,
            &mut self.p3,
            &mut self.p4,
        ] {
            while let Some(t) = q.pop_front() {
                t.cancel(fence, err.clone());
            }
        }
        p0_drained
    }

    fn is_empty(&self) -> bool {
        self.p0.is_empty()
            && self.p1.is_empty()
            && self.p2.is_empty()
            && self.p3.is_empty()
            && self.p4.is_empty()
    }
}

struct DomainExecutor {
    queue: Arc<(Mutex<DomainQueue>, Condvar)>,
    exited: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

/// Synchronous Single-Writer hardware arbiter (`M16.ARBITER`).
pub struct HardwareArbiter {
    limits: ArbiterLimits,
    fence: Arc<FenceState>,
    ownership_tx: Mutex<()>,
    shutdown_completed: Mutex<bool>,
    exited_workers: Arc<(Mutex<usize>, Condvar)>,
    executors: [DomainExecutor; 6],
}

impl Default for HardwareArbiter {
    fn default() -> Self {
        Self::new(ArbiterLimits::default())
    }
}

impl HardwareArbiter {
    /// Spawns exactly 1 dedicated OS worker thread per physical hardware domain (Single Writer).
    #[must_use]
    pub fn new(limits: ArbiterLimits) -> Self {
        let fence = Arc::new(FenceState::new());
        let exited_workers = Arc::new((Mutex::new(0usize), Condvar::new()));

        let executors = std::array::from_fn(|idx| {
            let domain = HardwareDomain::ALL[idx];
            let queue = Arc::new((Mutex::new(DomainQueue::new()), Condvar::new()));
            let exited = Arc::new(AtomicBool::new(false));
            let q_clone = Arc::clone(&queue);
            let f_clone = Arc::clone(&fence);
            let ex_clone = Arc::clone(&exited);
            let all_ex_clone = Arc::clone(&exited_workers);
            let thread_name = format!("ucc-arb-{}", domain.as_str());
            let handle = thread::Builder::new()
                .name(thread_name)
                .spawn(move || {
                    CURRENT_WORKER_DOMAIN.with(|c| c.set(Some(domain)));
                    Self::worker_loop(domain, q_clone, f_clone);
                    CURRENT_WORKER_DOMAIN.with(|c| c.set(None));
                    ex_clone.store(true, Ordering::Release);
                    let (cnt_lock, cnt_cv) = &*all_ex_clone;
                    let mut cnt = cnt_lock.lock().unwrap_or_else(|e| e.into_inner());
                    *cnt = cnt.saturating_add(1);
                    cnt_cv.notify_all();
                })
                .expect("failed to spawn hardware arbiter worker thread");

            DomainExecutor {
                queue,
                exited,
                handle: Mutex::new(Some(handle)),
            }
        });

        Self {
            limits,
            fence,
            ownership_tx: Mutex::new(()),
            shutdown_completed: Mutex::new(false),
            exited_workers,
            executors,
        }
    }

    fn worker_loop(
        domain: HardwareDomain,
        queue: Arc<(Mutex<DomainQueue>, Condvar)>,
        fence: Arc<FenceState>,
    ) {
        let (lock, cvar) = &*queue;
        let dom_idx = domain as usize;
        loop {
            let (priority, queued) = {
                let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !q.stopped && q.is_empty() {
                    q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                if q.stopped {
                    break;
                }
                match q.pop_next() {
                    Some(item) => item,
                    None => continue,
                }
            };

            let token = FencingToken {
                issued_epoch: queued.issued_epoch,
                domain,
                is_p0: queued.is_p0,
                fence: Arc::clone(&fence),
            };
            (queued.task)(&fence, Ok(token));
            if priority == ArbiterPriority::P0Safety {
                fence.p0_pending[dom_idx].fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    /// Returns the current monotonic `arbiter_epoch`.
    #[must_use]
    pub fn current_epoch(&self) -> u64 {
        self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK
    }

    /// Returns the current hardware `OwnershipState`.
    #[must_use]
    pub fn ownership(&self) -> OwnershipState {
        unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire)).0
    }

    /// Atomically returns `(OwnershipState, arbiter_epoch)`.
    #[must_use]
    pub fn ownership_and_epoch(&self) -> (OwnershipState, u64) {
        unpack_ownership_epoch(self.fence.ownership_epoch.load(Ordering::Acquire))
    }

    /// Claims hardware ownership (e.g., on `Starting -> Running` or `Resuming -> Running`).
    ///
    /// Refuses to clear the P0 fence if `HardwareDomain::Ec` is `Poisoned` (`C01`, `C02`).
    pub fn claim_ownership(&self) -> Result<u64, ArbiterError> {
        let _tx = self.ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
        if self.domain_health(HardwareDomain::Ec) == HardwareHealth::Poisoned {
            return Err(ArbiterError::DomainPoisoned { domain: "ec" });
        }
        let cur_epoch = self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
        let next = cur_epoch + 1;
        debug_assert!(next <= EPOCH_MASK, "arbiter_epoch overflow");
        self.fence.p0_latch.store(false, Ordering::Release);
        self.fence.ownership_epoch.store(
            pack_ownership_epoch(OwnershipState::Claimed(next), next),
            Ordering::Release,
        );
        Ok(next)
    }

    /// Transitions ownership after P0 handoff (`Free` on clean shutdown, `Fenced` on failure).
    pub fn release_ownership(&self, target: OwnershipState) -> (OwnershipState, u64) {
        let _tx = self.ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
        let cur_epoch = self.fence.ownership_epoch.load(Ordering::Acquire) & EPOCH_MASK;
        let resolved = match target {
            OwnershipState::Free => OwnershipState::Free,
            _ => OwnershipState::Fenced(cur_epoch),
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
        let next_own = match target_ownership {
            OwnershipState::Revoking(_) => OwnershipState::Revoking(next),
            _ => OwnershipState::Fenced(next),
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
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.fence.health[dom_idx].store(HEALTH_POISONED, Ordering::Release);
        let drained_p0 = q.drain_all_with(
            &self.fence,
            ArbiterError::DomainPoisoned {
                domain: domain.as_str(),
            },
        );
        if drained_p0 > 0 {
            self.fence.p0_pending[dom_idx].fetch_sub(drained_p0, Ordering::AcqRel);
        }
        cv.notify_all();
    }

    /// Returns the health status of `domain`.
    #[must_use]
    pub fn domain_health(&self, domain: HardwareDomain) -> HardwareHealth {
        u8_to_health(self.fence.health[domain as usize].load(Ordering::Acquire))
    }

    /// Returns a snapshot of health statuses for all 6 domains.
    #[must_use]
    pub fn all_domain_health(&self) -> BTreeMap<String, HardwareHealth> {
        let mut out = BTreeMap::new();
        for domain in HardwareDomain::ALL {
            out.insert(domain.as_str().to_string(), self.domain_health(domain));
        }
        out
    }

    /// Executes `op` synchronously on the dedicated Single-Writer thread of `domain`.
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
        let dom = domain.as_str();
        if let Some(from) = CURRENT_WORKER_DOMAIN.with(Cell::get) {
            return Err(ArbiterError::ReentrantCall {
                from_domain: from.as_str(),
                target_domain: dom,
            });
        }
        let dom_idx = domain as usize;
        if self.fence.health[dom_idx].load(Ordering::Acquire) == HEALTH_POISONED {
            return Err(ArbiterError::DomainPoisoned { domain: dom });
        }

        // Lock-free atomic admission of `(ownership, epoch)`.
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

        let boxed: BoxedTask = Box::new(
            move |fence: &FenceState, arg: Result<FencingToken, ArbiterError>| {
                let out = match arg {
                    Err(err) => Err(err),
                    Ok(token) => {
                        if token.is_cancelled()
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
                    }
                };
                slot_for_worker.complete(out);
            },
        );

        // Enqueue under per-domain lock.
        {
            let (lock, cvar) = &*exec.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.stopped {
                return Err(ArbiterError::WorkerStopped { domain: dom });
            }
            if self.fence.health[dom_idx].load(Ordering::Acquire) == HEALTH_POISONED {
                return Err(ArbiterError::DomainPoisoned { domain: dom });
            }

            let stored_key = if priority == ArbiterPriority::P2Interactive {
                if let Some(key) = coalesce_key.as_deref() {
                    if let Some(pos) =
                        q.p2.iter()
                            .position(|t| t.coalesce_key.as_deref() == Some(key))
                    {
                        if let Some(evicted) = q.p2.remove(pos) {
                            evicted.cancel(&self.fence, ArbiterError::Coalesced { domain: dom });
                        }
                    }
                }
                coalesce_key
            } else {
                None
            };

            let item = QueuedTask {
                issued_epoch,
                is_p0: priority == ArbiterPriority::P0Safety,
                coalesce_key: stored_key,
                task: boxed,
            };

            match priority {
                ArbiterPriority::P0Safety => {
                    self.fence.p0_pending[dom_idx].fetch_add(1, Ordering::AcqRel);
                    q.p0.push_back(item);
                }
                ArbiterPriority::P1ProfileTx if q.p1.len() >= self.limits.p1_limit => {
                    return Err(ArbiterError::QueueFull {
                        domain: dom,
                        priority,
                    });
                }
                ArbiterPriority::P1ProfileTx => q.p1.push_back(item),
                ArbiterPriority::P2Interactive if q.p2.len() >= self.limits.p2_limit => {
                    return Err(ArbiterError::QueueFull {
                        domain: dom,
                        priority,
                    });
                }
                ArbiterPriority::P2Interactive => q.p2.push_back(item),
                ArbiterPriority::P3Periodic if self.limits.p3_limit == 0 => {
                    return Err(ArbiterError::QueueFull {
                        domain: dom,
                        priority,
                    });
                }
                ArbiterPriority::P3Periodic => {
                    if q.p3.len() >= self.limits.p3_limit {
                        if let Some(evicted) = q.p3.pop_front() {
                            evicted.cancel(&self.fence, ArbiterError::CancelledBeforeStart);
                        }
                    }
                    q.p3.push_back(item);
                }
                ArbiterPriority::P4Telemetry if q.p4.len() >= self.limits.p4_limit => {
                    return Err(ArbiterError::QueueFull {
                        domain: dom,
                        priority,
                    });
                }
                ArbiterPriority::P4Telemetry => q.p4.push_back(item),
            }
            cvar.notify_one();
        }

        // Wait bounded by `timeout`.
        let guard = slot.result.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, wait_res) = slot
            .cvar
            .wait_timeout_while(guard, timeout, |res| res.is_none())
            .unwrap_or_else(|e| e.into_inner());

        if let Some(res) = guard.take() {
            return res;
        }
        if wait_res.timed_out() {
            // Release slot.result lock BEFORE mark_domain_poisoned so drain_all_with -> cancel never self-deadlocks!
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
            // Poison the domain only when in-flight hardware I/O actually hung (or P0 EC timed out).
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

    /// Signals all worker threads to stop in parallel, drains pending waiters, and joins non-wedged
    /// workers within a shared `<= 200 ms` total budget so wedged OS I/O never deadlocks shutdown.
    pub fn shutdown_workers(&self) {
        let current_tid = thread::current().id();
        {
            let mut done = self
                .shutdown_completed
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !*done {
                for (idx, exec) in self.executors.iter().enumerate() {
                    let domain = HardwareDomain::ALL[idx];
                    let (lock, cvar) = &*exec.queue;
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    q.stopped = true;
                    let drained_p0 = q.drain_all_with(
                        &self.fence,
                        ArbiterError::WorkerStopped {
                            domain: domain.as_str(),
                        },
                    );
                    if drained_p0 > 0 {
                        self.fence.p0_pending[idx].fetch_sub(drained_p0, Ordering::AcqRel);
                    }
                    cvar.notify_all();
                }
                let total = self.executors.len();
                let (cnt_lock, cnt_cv) = &*self.exited_workers;
                let guard = cnt_lock.lock().unwrap_or_else(|e| e.into_inner());
                let _ = cnt_cv
                    .wait_timeout_while(guard, Duration::from_millis(200), |cnt| *cnt < total)
                    .unwrap_or_else(|e| e.into_inner());
                *done = true;
            }
        }
        for exec in &self.executors {
            if exec.exited.load(Ordering::Acquire) {
                if let Some(handle) = exec.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    if handle.thread().id() != current_tid {
                        let _ = handle.join();
                    }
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
