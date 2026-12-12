// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain types, priority queues, anti-starvation scheduling, and error taxonomy for
//! [`crate::HardwareArbiter`].

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::arbiter::arbiter_conflict::ConflictLocks;

use thiserror::Error;
use ucc_contracts::OwnershipState;

use crate::arbiter::{FenceState, FencingToken};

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

    /// Returns the `DomainMask` of all domains sharing the same physical conflict set (`C01`, `F-06`).
    #[must_use]
    pub const fn conflict_mask(self) -> DomainMask {
        match self {
            Self::Ec | Self::HidLighting | Self::SysfsDevice => DomainMask::EC_ACPI_CONFLICT,
            Self::SysfsCpu => DomainMask::SYSFS_CPU,
            Self::Nvml => DomainMask::NVML,
            Self::BleCooler => DomainMask::BLE_COOLER,
        }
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
    /// Shared EC/ACPI physical conflict mask (`Ec` | `HidLighting` | `SysfsDevice`, `F-06`).
    pub const EC_ACPI_CONFLICT: Self = Self::EC.union(Self::HID_LIGHTING).union(Self::SYSFS_DEVICE);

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

    /// Returns `true` if `self` and `other` share at least one domain bit.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns `true` if no domain bits are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Priority classes enforced by `HardwareArbiter` (`P0` highest urgency, `P4` lowest).
/// Note: derived `Ord` orders by numeric tier rank (`P0Safety < P4Telemetry`).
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
    pub p0_limit: usize,
    pub p1_limit: usize,
    pub p2_limit: usize,
    pub p3_limit: usize,
    pub p4_limit: usize,
}

impl ArbiterLimits {
    /// Returns the configured queue capacity limit for the given priority lane (`R3-W3-1`).
    #[must_use]
    pub const fn limit_for(self, priority: ArbiterPriority) -> usize {
        match priority {
            ArbiterPriority::P0Safety => self.p0_limit,
            ArbiterPriority::P1ProfileTx => self.p1_limit,
            ArbiterPriority::P2Interactive => self.p2_limit,
            ArbiterPriority::P3Periodic => self.p3_limit,
            ArbiterPriority::P4Telemetry => self.p4_limit,
        }
    }
}

impl Default for ArbiterLimits {
    fn default() -> Self {
        Self {
            p0_limit: 64,
            p1_limit: 8,
            p2_limit: 32,
            p3_limit: 8,
            p4_limit: 4,
        }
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

pub(crate) type BoxedTask = Box<
    dyn FnOnce(&FenceState, Result<(&ConflictLocks, &AtomicBool, FencingToken), ArbiterError>)
        + Send
        + 'static,
>;

pub(crate) trait AbortFlag: Send + Sync {
    fn is_aborted(&self) -> bool;
}

pub(crate) struct QueuedTask {
    pub(crate) issued_epoch: u64,
    pub(crate) is_p0: bool,
    pub(crate) coalesce_key: Option<Cow<'static, str>>,
    pub(crate) slot_state: Arc<dyn AbortFlag>,
    pub(crate) task: BoxedTask,
}

impl QueuedTask {
    pub(crate) fn is_aborted(&self) -> bool {
        self.slot_state.is_aborted()
    }

    pub(crate) fn run(
        self,
        fence: &FenceState,
        conflict_locks: &ConflictLocks,
        in_flight: &AtomicBool,
        token: FencingToken,
    ) {
        (self.task)(fence, Ok((conflict_locks, in_flight, token)));
    }

    pub(crate) fn cancel(self, fence: &FenceState, err: ArbiterError) {
        (self.task)(fence, Err(err));
    }
}

pub(crate) struct DomainQueue {
    /// Dedicated reserve slot for lifecycle safe-state handoff (`A1-RC-001`),
    /// never starved or rejected by a full ordinary `p0` queue.
    pub(crate) lifecycle_handoff: Option<QueuedTask>,
    pub(crate) p0: VecDeque<QueuedTask>,
    pub(crate) p1: VecDeque<QueuedTask>,
    pub(crate) p2: VecDeque<QueuedTask>,
    pub(crate) p3: VecDeque<QueuedTask>,
    pub(crate) p4: VecDeque<QueuedTask>,
    pub(crate) stopped: bool,
    pub(crate) worker_waiting: bool,
    pub(crate) consecutive_p1: u8,
    pub(crate) consecutive_high_pri: u8,
    pub(crate) consecutive_above_p4: u8,
}

impl DomainQueue {
    pub(crate) fn new() -> Self {
        Self {
            lifecycle_handoff: None,
            p0: VecDeque::new(),
            p1: VecDeque::new(),
            p2: VecDeque::new(),
            p3: VecDeque::new(),
            p4: VecDeque::new(),
            stopped: false,
            worker_waiting: false,
            consecutive_p1: 0,
            consecutive_high_pri: 0,
            consecutive_above_p4: 0,
        }
    }

    pub(crate) fn total_len(&self) -> usize {
        usize::from(self.lifecycle_handoff.is_some())
            + self.p0.len()
            + self.p1.len()
            + self.p2.len()
            + self.p3.len()
            + self.p4.len()
    }

    fn drain_aborted_lane(q: &mut VecDeque<QueuedTask>, aborted: &mut Vec<QueuedTask>) -> usize {
        if !q.iter().any(QueuedTask::is_aborted) {
            return 0;
        }
        let mut removed = 0usize;
        let len = q.len();
        for _ in 0..len {
            if let Some(t) = q.pop_front() {
                if t.is_aborted() {
                    aborted.push(t);
                    removed += 1;
                } else {
                    q.push_back(t);
                }
            }
        }
        removed
    }

    /// Removes already-aborted timed-out entries from all priority queues without dropping
    /// them under lock, returning `(pruned_p0_count, aborted_tasks)`.
    pub(crate) fn prune_aborted(&mut self) -> (usize, Vec<QueuedTask>) {
        let mut aborted = Vec::new();
        let mut pruned_p0 = 0usize;
        if self
            .lifecycle_handoff
            .as_ref()
            .is_some_and(QueuedTask::is_aborted)
        {
            if let Some(t) = self.lifecycle_handoff.take() {
                aborted.push(t);
                pruned_p0 += 1;
            }
        }
        pruned_p0 += Self::drain_aborted_lane(&mut self.p0, &mut aborted);
        let _ = Self::drain_aborted_lane(&mut self.p1, &mut aborted);
        let _ = Self::drain_aborted_lane(&mut self.p2, &mut aborted);
        let _ = Self::drain_aborted_lane(&mut self.p3, &mut aborted);
        let _ = Self::drain_aborted_lane(&mut self.p4, &mut aborted);
        (pruned_p0, aborted)
    }

    /// Evicts stale-epoch entries from `p0` so a newer-epoch mandatory safety operation (such as
    /// `LifecycleCoordinator::shutdown` after `engage_p0_fence`) is never rejected with `QueueFull`
    /// by superseded P0 items from an older epoch.
    pub(crate) fn prune_stale_p0(&mut self, current_epoch: u64) -> Vec<QueuedTask> {
        if !self.p0.iter().any(|t| t.issued_epoch < current_epoch) {
            return Vec::new();
        }
        let mut stale = Vec::new();
        let len = self.p0.len();
        for _ in 0..len {
            if let Some(t) = self.p0.pop_front() {
                if t.issued_epoch < current_epoch {
                    stale.push(t);
                } else {
                    self.p0.push_back(t);
                }
            }
        }
        stale
    }

    pub(crate) fn lane_len(&self, priority: ArbiterPriority) -> usize {
        match priority {
            ArbiterPriority::P0Safety => {
                self.p0.len() + usize::from(self.lifecycle_handoff.is_some())
            }
            ArbiterPriority::P1ProfileTx => self.p1.len(),
            ArbiterPriority::P2Interactive => self.p2.len(),
            ArbiterPriority::P3Periodic => self.p3.len(),
            ArbiterPriority::P4Telemetry => self.p4.len(),
        }
    }

    fn pop_live(q: &mut VecDeque<QueuedTask>, aborted: &mut Vec<QueuedTask>) -> Option<QueuedTask> {
        while let Some(t) = q.pop_front() {
            if t.is_aborted() {
                aborted.push(t);
                continue;
            }
            return Some(t);
        }
        None
    }

    /// Maximum consecutive `P1ProfileTx` dispatches before a waiting `P2Interactive` task
    /// must be served (`C02` / `M16.ARBITER`, `UCC-10`). `P0Safety` always preempts unconditionally.
    pub(crate) const P1_BEFORE_P2_BUDGET: u8 = 4;

    /// Priority scheduling with anti-starvation budgets for P2 (after 4 P1), P3 (after 8 P1/P2),
    /// and P4 (after 16 non-P4). `P0Safety` always takes strict precedence.
    /// Returns `(pruned_p0_count, aborted_tasks_to_drop_outside_lock, next_live_task)`.
    pub(crate) fn pop_next(
        &mut self,
    ) -> (
        usize,
        Vec<QueuedTask>,
        Option<(ArbiterPriority, QueuedTask)>,
    ) {
        let mut pruned_p0 = 0usize;
        let mut aborted = Vec::new();
        if let Some(t) = self.lifecycle_handoff.take() {
            if t.is_aborted() {
                pruned_p0 += 1;
                aborted.push(t);
            } else {
                return (pruned_p0, aborted, Some((ArbiterPriority::P0Safety, t)));
            }
        }
        while let Some(t) = self.p0.pop_front() {
            if t.is_aborted() {
                pruned_p0 += 1;
                aborted.push(t);
                continue;
            }
            return (pruned_p0, aborted, Some((ArbiterPriority::P0Safety, t)));
        }
        if self.consecutive_above_p4 >= 16 {
            if let Some(t) = Self::pop_live(&mut self.p4, &mut aborted) {
                self.consecutive_above_p4 = 0;
                return (pruned_p0, aborted, Some((ArbiterPriority::P4Telemetry, t)));
            }
        }
        if self.consecutive_high_pri >= 8 {
            if let Some(t) = Self::pop_live(&mut self.p3, &mut aborted) {
                self.consecutive_high_pri = 0;
                self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
                return (pruned_p0, aborted, Some((ArbiterPriority::P3Periodic, t)));
            }
            if let Some(t) = Self::pop_live(&mut self.p4, &mut aborted) {
                self.consecutive_high_pri = 0;
                self.consecutive_above_p4 = 0;
                return (pruned_p0, aborted, Some((ArbiterPriority::P4Telemetry, t)));
            }
        }
        if self.consecutive_p1 >= Self::P1_BEFORE_P2_BUDGET {
            if let Some(t) = Self::pop_live(&mut self.p2, &mut aborted) {
                self.consecutive_p1 = 0;
                self.consecutive_high_pri = self.consecutive_high_pri.saturating_add(1);
                self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
                return (
                    pruned_p0,
                    aborted,
                    Some((ArbiterPriority::P2Interactive, t)),
                );
            }
        }
        if let Some(t) = Self::pop_live(&mut self.p1, &mut aborted) {
            self.consecutive_p1 = self.consecutive_p1.saturating_add(1);
            self.consecutive_high_pri = self.consecutive_high_pri.saturating_add(1);
            self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
            return (pruned_p0, aborted, Some((ArbiterPriority::P1ProfileTx, t)));
        }
        if let Some(t) = Self::pop_live(&mut self.p2, &mut aborted) {
            self.consecutive_p1 = 0;
            self.consecutive_high_pri = self.consecutive_high_pri.saturating_add(1);
            self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
            return (
                pruned_p0,
                aborted,
                Some((ArbiterPriority::P2Interactive, t)),
            );
        }
        if let Some(t) = Self::pop_live(&mut self.p3, &mut aborted) {
            self.consecutive_p1 = 0;
            self.consecutive_high_pri = 0;
            self.consecutive_above_p4 = self.consecutive_above_p4.saturating_add(1);
            return (pruned_p0, aborted, Some((ArbiterPriority::P3Periodic, t)));
        }
        if let Some(t) = Self::pop_live(&mut self.p4, &mut aborted) {
            self.consecutive_p1 = 0;
            self.consecutive_high_pri = 0;
            self.consecutive_above_p4 = 0;
            return (pruned_p0, aborted, Some((ArbiterPriority::P4Telemetry, t)));
        }
        (pruned_p0, aborted, None)
    }

    /// Removes all queued tasks from every priority lane so callers can cancel and drop
    /// closures outside the queue lock. Returns `(p0_drained, taken_tasks)`.
    pub(crate) fn take_all(&mut self) -> (usize, Vec<QueuedTask>) {
        let has_handoff = usize::from(self.lifecycle_handoff.is_some());
        let p0_drained = self.p0.len() + has_handoff;
        let total = has_handoff
            + self.p0.len()
            + self.p1.len()
            + self.p2.len()
            + self.p3.len()
            + self.p4.len();
        let mut taken = Vec::with_capacity(total);
        if let Some(t) = self.lifecycle_handoff.take() {
            taken.push(t);
        }
        for q in [
            &mut self.p0,
            &mut self.p1,
            &mut self.p2,
            &mut self.p3,
            &mut self.p4,
        ] {
            taken.extend(q.drain(..));
        }
        (p0_drained, taken)
    }
}
