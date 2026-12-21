// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic ownership/epoch/latch bit-packing, `PhysicalConflictSet` bus serialization (`F-06`),
//! `TaskSlot`, admission/enqueue helpers, and RAII `in_flight` tracking (`F-02`) for
//! [`super::HardwareArbiter`].

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use ucc_contracts::OwnershipState;

use crate::arbiter::FenceState;
use crate::arbiter_queue::{
    AbortFlag, ArbiterError, ArbiterLimits, ArbiterPriority, BoxedTask, DomainMask, DomainQueue,
    HardwareDomain, QueuedTask,
};
use crate::state::HardwareHealth;

/// Bit layout of `FenceState::ownership_epoch` (`AtomicU64`):
/// - bits `62..=63`: 2-bit [`OwnershipState`] tag (`Free=0`, `Claimed=1`, `Revoking=2`, `Fenced=3`)
/// - bit `61`: `p0_latch` flag (`1` when P0 fencing is active, `0` when cleared)
/// - bits `0..=60`: 61-bit strictly monotonic fencing `epoch`
///
/// Packing `p0_latch` into the same `AtomicU64` as `(OwnershipState, epoch)` eliminates the
/// split-brain window between separate atomics (`F-02`, `A1-RC-001`) and gives exact atomic
/// isomorphism with `docs/architecture/proofs/ucc_core_arbiter_lifecycle.tla`.
pub const OWNERSHIP_TAG_SHIFT: u32 = 62;
pub const P0_LATCH_BIT: u64 = 1u64 << 61;
pub const EPOCH_MASK: u64 = P0_LATCH_BIT - 1;

const TAG_FREE: u64 = 0;
const TAG_CLAIMED: u64 = 1;
const TAG_REVOKING: u64 = 2;
const TAG_FENCED: u64 = 3;

pub(super) const HEALTH_HEALTHY: u8 = 0;
pub(super) const HEALTH_DEGRADED: u8 = 1;
pub(super) const HEALTH_POISONED: u8 = 2;

pub(super) const TASK_PENDING: u8 = 0;
pub(super) const TASK_STARTED: u8 = 1;
pub(super) const TASK_ABORTED: u8 = 2;
pub(super) const TASK_COMPLETED: u8 = 3;

#[inline]
pub(crate) fn recover_poison<T>(err: std::sync::PoisonError<T>, ctx: &str) -> T {
    eprintln!("ucc-daemon-core: recovered poisoned mutex in {ctx}");
    err.into_inner()
}

#[inline]
pub const fn pack_ownership_epoch(ownership: OwnershipState, p0_latch: bool, epoch: u64) -> u64 {
    let tag = match ownership {
        OwnershipState::Free => TAG_FREE,
        OwnershipState::Claimed(_) => TAG_CLAIMED,
        OwnershipState::Revoking(_) => TAG_REVOKING,
        OwnershipState::Fenced(_) => TAG_FENCED,
    };
    let latch_bit = if p0_latch { P0_LATCH_BIT } else { 0 };
    (tag << OWNERSHIP_TAG_SHIFT) | latch_bit | (epoch & EPOCH_MASK)
}

/// Checked increment for the 61-bit fencing epoch (`W4-13`).
/// Returns `None` at `EPOCH_MASK` so callers fail closed instead of wrapping to `0`.
#[inline]
pub(crate) fn checked_next_epoch(cur: u64) -> Option<u64> {
    (cur < EPOCH_MASK).then(|| cur + 1)
}

#[inline]
pub const fn unpack_ownership_epoch(packed: u64) -> (OwnershipState, bool, u64) {
    let epoch = packed & EPOCH_MASK;
    let p0_latch = (packed & P0_LATCH_BIT) != 0;
    let ownership = match packed >> OWNERSHIP_TAG_SHIFT {
        TAG_FREE => OwnershipState::Free,
        TAG_CLAIMED => OwnershipState::Claimed(epoch),
        TAG_REVOKING => OwnershipState::Revoking(epoch),
        _ => OwnershipState::Fenced(epoch),
    };
    (ownership, p0_latch, epoch)
}

#[inline]
pub(super) const fn u8_to_health(v: u8) -> HardwareHealth {
    match v {
        HEALTH_HEALTHY => HardwareHealth::Healthy,
        HEALTH_DEGRADED => HardwareHealth::Degraded,
        HEALTH_POISONED => HardwareHealth::Poisoned,
        _ => HardwareHealth::Unknown,
    }
}

/// Shared physical hardware controller / bus group requiring mutual exclusion across logical
/// [`HardwareDomain`] workers (`C01`, `F-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum PhysicalBus {
    /// Shared Uniwill EC / ACPI controller lock group (`Ec`, `HidLighting`, `SysfsDevice`).
    EcAcpi = 0,
    /// Independent CPU sysfs / RAPL / cpufreq interface (`SysfsCpu`).
    CpuSysfs = 1,
    /// Discrete GPU NVML / PCIe interface (`Nvml`).
    GpuNvml = 2,
    /// Bluetooth Low Energy GATT cooler link (`BleCooler`).
    BleGatt = 3,
}

impl PhysicalBus {
    /// Number of physical bus groups.
    pub const COUNT: usize = 4;

    /// Returns the `DomainMask` of all logical domains serialized on this physical bus.
    #[must_use]
    pub const fn domain_mask(self) -> DomainMask {
        match self {
            Self::EcAcpi => DomainMask::EC_ACPI_CONFLICT,
            Self::CpuSysfs => DomainMask::SYSFS_CPU,
            Self::GpuNvml => DomainMask::NVML,
            Self::BleGatt => DomainMask::BLE_COOLER,
        }
    }
}

/// Declarative mapping of logical [`HardwareDomain`] variants to shared physical bus conflict
/// sets (`C01`, `F-06`).
///
/// Operations targeting `Ec`, `HidLighting` (EC lightbar), and `SysfsDevice` (EC mux/charging)
/// share `PhysicalBus::EcAcpi` and are strictly serialized so they never overlap on the
/// underlying EC/ACPI controller, while `SysfsCpu`, `Nvml`, and `BleCooler` run in parallel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhysicalConflictSet;

impl PhysicalConflictSet {
    /// Returns the shared [`PhysicalBus`] governing mutual exclusion for `domain`.
    #[must_use]
    pub const fn bus_for(domain: HardwareDomain) -> PhysicalBus {
        match domain {
            HardwareDomain::Ec | HardwareDomain::HidLighting | HardwareDomain::SysfsDevice => {
                PhysicalBus::EcAcpi
            }
            HardwareDomain::SysfsCpu => PhysicalBus::CpuSysfs,
            HardwareDomain::Nvml => PhysicalBus::GpuNvml,
            HardwareDomain::BleCooler => PhysicalBus::BleGatt,
        }
    }

    /// Returns the bitmask of all domains that conflict physically with `domain`.
    #[must_use]
    pub const fn conflict_mask(domain: HardwareDomain) -> DomainMask {
        Self::bus_for(domain).domain_mask()
    }

    /// Returns `true` if `a` and `b` share a physical controller lock and must be serialized.
    #[must_use]
    pub const fn conflicts_with(a: HardwareDomain, b: HardwareDomain) -> bool {
        Self::bus_for(a) as u8 == Self::bus_for(b) as u8
    }
}

struct BusLock {
    held: Mutex<bool>,
    cv: Condvar,
}

pub struct BusGuard<'a> {
    lock: &'a BusLock,
}

impl Drop for BusGuard<'_> {
    fn drop(&mut self) {
        *self
            .lock
            .held
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "bus_lock")) = false;
        self.lock.cv.notify_one();
    }
}

/// Runtime per-[`PhysicalBus`] mutex array enforcing [`PhysicalConflictSet`] mutual exclusion.
///
/// Lock hierarchy invariant: `ConflictLocks` is ONLY acquired by worker threads after releasing
/// `DomainQueue` lock and NEVER while holding `ownership_tx` or `shutdown_state`.
pub(crate) struct ConflictLocks {
    buses: [BusLock; PhysicalBus::COUNT],
}

impl ConflictLocks {
    pub(super) fn new() -> Self {
        Self {
            buses: std::array::from_fn(|_| BusLock {
                held: Mutex::new(false),
                cv: Condvar::new(),
            }),
        }
    }

    pub(super) fn lock_for(&self, domain: HardwareDomain) -> Option<BusGuard<'_>> {
        if PhysicalConflictSet::conflict_mask(domain).0.count_ones() <= 1 {
            return None;
        }
        let lock = &self.buses[PhysicalConflictSet::bus_for(domain) as usize];
        let mut g = lock
            .held
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "bus_lock"));
        while *g {
            g = lock
                .cv
                .wait(g)
                .unwrap_or_else(|e| recover_poison(e, "bus_lock"));
        }
        *g = true;
        Some(BusGuard { lock })
    }

    pub(super) fn try_lock_for(
        &self,
        domain: HardwareDomain,
        timeout: std::time::Duration,
    ) -> Option<BusGuard<'_>> {
        if PhysicalConflictSet::conflict_mask(domain).0.count_ones() <= 1 {
            return None;
        }
        let lock = &self.buses[PhysicalConflictSet::bus_for(domain) as usize];
        let g = lock
            .held
            .lock()
            .unwrap_or_else(|e| recover_poison(e, "bus_lock"));
        let (mut g, res) = lock
            .cv
            .wait_timeout_while(g, timeout, |h| *h)
            .unwrap_or_else(|e| recover_poison(e, "bus_lock"));
        if res.timed_out() && *g {
            return None;
        }
        *g = true;
        Some(BusGuard { lock })
    }
}

/// Panic-safe RAII guard clearing a worker's `in_flight` flag with `SeqCst` ordering.
pub(super) struct InFlightGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> InFlightGuard<'a> {
    pub(super) fn new(flag: &'a AtomicBool) -> Self {
        Self { flag }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.flag.load(Ordering::Relaxed) {
            self.flag.store(false, Ordering::SeqCst);
        }
    }
}

pub(super) struct TaskSlot<T> {
    pub(super) state: AtomicU8,
    pub(super) result: Mutex<Option<Result<T, ArbiterError>>>,
    pub(super) cvar: Condvar,
}

impl<T: Send> AbortFlag for TaskSlot<T> {
    fn is_aborted(&self) -> bool {
        self.state.load(Ordering::Acquire) == TASK_ABORTED
    }
}

impl<T> TaskSlot<T> {
    pub(super) fn new() -> Self {
        Self {
            state: AtomicU8::new(TASK_PENDING),
            result: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    pub(super) fn complete(&self, out: Result<T, ArbiterError>) {
        {
            let mut guard = self
                .result
                .lock()
                .unwrap_or_else(|e| recover_poison(e, "task_slot"));
            if guard.is_none() {
                *guard = Some(out);
            }
        }
        self.cvar.notify_one();
    }
}

pub(super) struct EnqueueOutcome {
    pub(super) result: Result<(), ArbiterError>,
    pub(super) wake_worker: bool,
    pub(super) aborted_to_drop: Vec<QueuedTask>,
    pub(super) evicted_to_cancel: Option<(QueuedTask, ArbiterError)>,
    pub(super) stale_to_cancel: Vec<QueuedTask>,
    pub(super) unused_task: Option<BoxedTask>,
}

impl EnqueueOutcome {
    pub(super) fn rejected(err: ArbiterError, unused_task: BoxedTask) -> Self {
        Self {
            result: Err(err),
            wake_worker: false,
            aborted_to_drop: Vec::new(),
            evicted_to_cancel: None,
            stale_to_cancel: Vec::new(),
            unused_task: Some(unused_task),
        }
    }
}

pub(super) fn check_admission(
    dom: &'static str,
    priority: ArbiterPriority,
    ownership: OwnershipState,
    p0_latch: bool,
) -> Option<ArbiterError> {
    if priority != ArbiterPriority::P0Safety {
        if !matches!(ownership, OwnershipState::Claimed(_)) {
            return Some(ArbiterError::Fenced {
                domain: dom,
                ownership,
            });
        }
        if p0_latch {
            return Some(ArbiterError::CancelledBeforeStart);
        }
    } else if matches!(ownership, OwnershipState::Free) {
        return Some(ArbiterError::Fenced {
            domain: dom,
            ownership,
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_into_queue(
    q: &mut DomainQueue,
    fence: &FenceState,
    aborted_hint: &AtomicBool,
    limits: &ArbiterLimits,
    domain: HardwareDomain,
    priority: ArbiterPriority,
    issued_epoch: u64,
    coalesce_key: Option<Cow<'static, str>>,
    is_lifecycle_handoff: bool,
    slot_state: Arc<dyn AbortFlag>,
    task: BoxedTask,
) -> EnqueueOutcome {
    let dom = domain.as_str();
    let dom_idx = domain as usize;
    if q.stopped || fence.shutting_down.load(Ordering::Acquire) {
        return EnqueueOutcome::rejected(ArbiterError::WorkerStopped { domain: dom }, task);
    }
    if fence.health[dom_idx].load(Ordering::Acquire) == HEALTH_POISONED {
        return EnqueueOutcome::rejected(ArbiterError::DomainPoisoned { domain: dom }, task);
    }

    let lane_at_limit = match priority {
        ArbiterPriority::P0Safety => q.p0.len() >= limits.p0_limit,
        ArbiterPriority::P1ProfileTx => q.p1.len() >= limits.p1_limit,
        ArbiterPriority::P2Interactive => q.p2.len() >= limits.p2_limit,
        ArbiterPriority::P3Periodic => q.p3.len() >= limits.p3_limit,
        ArbiterPriority::P4Telemetry => q.p4.len() >= limits.p4_limit,
    };
    let aborted = if lane_at_limit
        || (aborted_hint.load(Ordering::Acquire) && aborted_hint.swap(false, Ordering::AcqRel))
    {
        let (pruned_p0, aborted) = q.prune_aborted();
        if pruned_p0 > 0 {
            fence.p0_pending[dom_idx].fetch_sub(pruned_p0, Ordering::AcqRel);
        }
        aborted
    } else {
        Vec::new()
    };
    let stale_p0 = if priority == ArbiterPriority::P0Safety
        && (is_lifecycle_handoff || q.p0.len() >= limits.p0_limit)
    {
        let stale = q.prune_stale_p0(issued_epoch);
        if !stale.is_empty() {
            fence.p0_pending[dom_idx].fetch_sub(stale.len(), Ordering::AcqRel);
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
            ArbiterPriority::P0Safety => q.p0.len() >= limits.p0_limit,
            ArbiterPriority::P1ProfileTx => q.p1.len() >= limits.p1_limit,
            ArbiterPriority::P2Interactive => q.p2.len() >= limits.p2_limit,
            ArbiterPriority::P3Periodic => limits.p3_limit == 0,
            ArbiterPriority::P4Telemetry => q.p4.len() >= limits.p4_limit,
        }
    };
    if full {
        return EnqueueOutcome {
            result: Err(ArbiterError::QueueFull {
                domain: dom,
                priority,
            }),
            wake_worker: false,
            aborted_to_drop: aborted,
            evicted_to_cancel: evicted,
            stale_to_cancel: stale_p0,
            unused_task: Some(task),
        };
    }

    let item = QueuedTask {
        issued_epoch,
        is_p0: priority == ArbiterPriority::P0Safety,
        coalesce_key: stored_key,
        slot_state,
        task,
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
                fence.p0_pending[dom_idx].fetch_add(1, Ordering::AcqRel);
            }
        }
        ArbiterPriority::P0Safety => {
            fence.p0_pending[dom_idx].fetch_add(1, Ordering::AcqRel);
            q.p0.push_back(item);
        }
        ArbiterPriority::P1ProfileTx => q.p1.push_back(item),
        ArbiterPriority::P2Interactive => q.p2.push_back(item),
        ArbiterPriority::P3Periodic => {
            if q.p3.len() >= limits.p3_limit {
                if let Some(old) = q.p3.pop_front() {
                    evicted = Some((old, ArbiterError::CancelledBeforeStart));
                }
            }
            q.p3.push_back(item);
        }
        ArbiterPriority::P4Telemetry => q.p4.push_back(item),
    }

    EnqueueOutcome {
        result: Ok(()),
        wake_worker: q.worker_waiting,
        aborted_to_drop: aborted,
        evicted_to_cancel: evicted,
        stale_to_cancel: stale_p0,
        unused_task: None,
    }
}
