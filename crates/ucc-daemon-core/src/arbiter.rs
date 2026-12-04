// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous `HardwareArbiter` with 6 independent per-domain Single-Writer workers,
//! P0–P4 priority lanes, `DomainMask`, `arbiter_epoch` fencing, P0 safety latch, and
//! `Poisoned` degradation without spawning a second EC writer (`M16.ARBITER`, `ADR-09`, `C01`, `C02`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;
use ucc_contracts::OwnershipState;

use crate::state::HardwareHealth;

/// Physical hardware domain executed by a dedicated Single-Writer worker (`M16 §1.4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HardwareDomain {
    Ec = 0,
    SysfsCpu = 1,
    SysfsDevice = 2,
    Nvml = 3,
    HidLighting = 4,
    BleCooler = 5,
}

impl HardwareDomain {
    /// All 6 physical domains in canonical order.
    pub const ALL: [HardwareDomain; 6] = [
        Self::Ec,
        Self::SysfsCpu,
        Self::SysfsDevice,
        Self::Nvml,
        Self::HidLighting,
        Self::BleCooler,
    ];

    /// Stable lowercase domain key for diagnostics and `StateStore::domain_health`.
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

    /// Single-bit `DomainMask` for this domain.
    #[must_use]
    pub const fn mask(self) -> DomainMask {
        DomainMask(1u8 << (self as u8))
    }
}

/// Declarative bitmask of hardware domains involved in an operation (`M16 §1.4`).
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

    /// Returns the union of `self` and `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` if `self` includes `domain`.
    #[must_use]
    pub const fn contains(self, domain: HardwareDomain) -> bool {
        (self.0 & domain.mask().0) != 0
    }
}

/// Five arbiter priority lanes (`P0` highest .. `P4` lowest; `M16 §1.4`, `C02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArbiterPriority {
    P0Safety = 0,
    P1ProfileTx = 1,
    P2Interactive = 2,
    P3Periodic = 3,
    P4Telemetry = 4,
}

/// Per-lane bounded queue capacities (`M16 §1.4`).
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

/// Cancellation/fencing token checked inside domain closures before every hardware write.
#[derive(Clone)]
pub struct FencingToken {
    issued_epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    p0_latch: Arc<AtomicBool>,
}

impl FencingToken {
    /// Returns the epoch at which this command was issued.
    #[must_use]
    pub const fn issued_epoch(&self) -> u64 {
        self.issued_epoch
    }

    /// Returns `true` if a P0 event occurred or `arbiter_epoch` advanced since issuance.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.p0_latch.load(Ordering::Acquire)
            || self.epoch_ref.load(Ordering::Acquire) != self.issued_epoch
    }
}

/// Errors returned by `HardwareArbiter`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ArbiterError {
    #[error("domain `{domain}` is fenced (ownership {ownership:?})")]
    Fenced {
        domain: &'static str,
        ownership: OwnershipState,
    },
    #[error("domain `{domain}` is poisoned; refusing to spawn a second writer")]
    DomainPoisoned { domain: &'static str },
    #[error("stale arbiter epoch: issued {issued}, current {current}")]
    StaleEpoch { issued: u64, current: u64 },
    #[error("arbiter queue full on domain `{domain}` lane {priority:?}")]
    QueueFull {
        domain: &'static str,
        priority: ArbiterPriority,
    },
    #[error("operation cancelled before start by P0 safety/lifecycle fence")]
    CancelledBeforeStart,
    #[error("operation timed out after {timeout_ms} ms on domain `{domain}`")]
    TimedOut {
        domain: &'static str,
        timeout_ms: u64,
    },
    #[error("arbiter worker for domain `{domain}` shut down")]
    WorkerStopped { domain: &'static str },
}

type BoxedTask = Box<dyn FnOnce(FencingToken) + Send + 'static>;
type ResultSlot<T> = Arc<(Mutex<Option<Result<T, ArbiterError>>>, Condvar)>;

struct QueuedTask {
    issued_epoch: u64,
    coalesce_key: Option<String>,
    task: BoxedTask,
}

struct DomainQueue {
    p0: VecDeque<QueuedTask>,
    p1: VecDeque<QueuedTask>,
    p2: VecDeque<QueuedTask>,
    p3: VecDeque<QueuedTask>,
    p4: VecDeque<QueuedTask>,
    health: HardwareHealth,
    stopped: bool,
}

impl DomainQueue {
    fn new() -> Self {
        Self {
            p0: VecDeque::new(),
            p1: VecDeque::new(),
            p2: VecDeque::new(),
            p3: VecDeque::new(),
            p4: VecDeque::new(),
            health: HardwareHealth::Healthy,
            stopped: false,
        }
    }

    fn pop_next(&mut self) -> Option<(ArbiterPriority, QueuedTask)> {
        if let Some(t) = self.p0.pop_front() {
            return Some((ArbiterPriority::P0Safety, t));
        }
        if let Some(t) = self.p1.pop_front() {
            return Some((ArbiterPriority::P1ProfileTx, t));
        }
        if let Some(t) = self.p2.pop_front() {
            return Some((ArbiterPriority::P2Interactive, t));
        }
        if let Some(t) = self.p3.pop_front() {
            return Some((ArbiterPriority::P3Periodic, t));
        }
        if let Some(t) = self.p4.pop_front() {
            return Some((ArbiterPriority::P4Telemetry, t));
        }
        None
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
    handle: Mutex<Option<JoinHandle<()>>>,
}

/// Synchronous hardware arbiter managing 6 independent Single-Writer domain workers (`ADR-09`).
pub struct HardwareArbiter {
    limits: ArbiterLimits,
    epoch: Arc<AtomicU64>,
    p0_latch: Arc<AtomicBool>,
    ownership: Mutex<OwnershipState>,
    executors: BTreeMap<HardwareDomain, DomainExecutor>,
}

impl HardwareArbiter {
    /// Creates and starts all 6 domain Single-Writer worker threads.
    #[must_use]
    pub fn new(limits: ArbiterLimits) -> Self {
        let epoch = Arc::new(AtomicU64::new(1));
        let p0_latch = Arc::new(AtomicBool::new(false));
        let mut executors = BTreeMap::new();

        for domain in HardwareDomain::ALL {
            let queue = Arc::new((Mutex::new(DomainQueue::new()), Condvar::new()));
            let q_clone = Arc::clone(&queue);
            let epoch_clone = Arc::clone(&epoch);
            let p0_clone = Arc::clone(&p0_latch);
            let name = format!("ucc-arb-{}", domain.as_str());
            let handle = thread::Builder::new()
                .name(name)
                .spawn(move || {
                    Self::worker_loop(q_clone, epoch_clone, p0_clone);
                })
                .expect("spawn arbiter domain worker");
            executors.insert(
                domain,
                DomainExecutor {
                    queue,
                    handle: Mutex::new(Some(handle)),
                },
            );
        }

        Self {
            limits,
            epoch,
            p0_latch,
            ownership: Mutex::new(OwnershipState::Free),
            executors,
        }
    }

    fn worker_loop(
        queue: Arc<(Mutex<DomainQueue>, Condvar)>,
        epoch: Arc<AtomicU64>,
        p0_latch: Arc<AtomicBool>,
    ) {
        let (lock, cv) = &*queue;
        loop {
            let item = {
                let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                while q.is_empty() && !q.stopped {
                    q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                if let Some(next) = q.pop_next() {
                    next
                } else if q.stopped {
                    break;
                } else {
                    continue;
                }
            };
            let (_prio, queued) = item;
            let token = FencingToken {
                issued_epoch: queued.issued_epoch,
                epoch_ref: Arc::clone(&epoch),
                p0_latch: Arc::clone(&p0_latch),
            };
            (queued.task)(token);
        }
    }

    /// Returns the current monotonic `arbiter_epoch`.
    #[must_use]
    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Returns the current `OwnershipState`.
    #[must_use]
    pub fn ownership(&self) -> OwnershipState {
        *self.ownership.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Transitions `OwnershipState` to `Claimed(new_epoch)` and clears the P0 latch.
    pub fn claim_ownership(&self) -> u64 {
        let mut own = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.p0_latch.store(false, Ordering::Release);
        *own = OwnershipState::Claimed(next);
        next
    }

    /// Engages the P0 safety latch, increments `arbiter_epoch`, and transitions ownership
    /// (`Claimed -> Revoking` for shutdown or `Fenced` for suspend/poison).
    pub fn engage_p0_fence(&self, target_ownership: OwnershipState) -> u64 {
        let mut own = self.ownership.lock().unwrap_or_else(|e| e.into_inner());
        self.p0_latch.store(true, Ordering::Release);
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        *own = match target_ownership {
            OwnershipState::Revoking(_) => OwnershipState::Revoking(next),
            OwnershipState::Fenced(_) => OwnershipState::Fenced(next),
            other => other,
        };
        next
    }

    /// Marks `domain` as `HardwareHealth::Poisoned` (e.g., hung EC `D-state` ioctl).
    ///
    /// Per `C01` / `ADR-09`, no second parallel writer is ever spawned for a poisoned domain.
    pub fn mark_domain_poisoned(&self, domain: HardwareDomain) {
        if let Some(exec) = self.executors.get(&domain) {
            let (lock, _cv) = &*exec.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.health = HardwareHealth::Poisoned;
        }
        if domain == HardwareDomain::Ec {
            let _ = self.engage_p0_fence(OwnershipState::Fenced(0));
        }
    }

    /// Returns the current `HardwareHealth` of `domain`.
    #[must_use]
    pub fn domain_health(&self, domain: HardwareDomain) -> HardwareHealth {
        self.executors
            .get(&domain)
            .map_or(HardwareHealth::Unknown, |exec| {
                let (lock, _) = &*exec.queue;
                lock.lock().unwrap_or_else(|e| e.into_inner()).health
            })
    }

    /// Returns a snapshot of health across all 6 domains.
    #[must_use]
    pub fn all_domain_health(&self) -> BTreeMap<String, HardwareHealth> {
        let mut out = BTreeMap::new();
        for domain in HardwareDomain::ALL {
            out.insert(domain.as_str().to_string(), self.domain_health(domain));
        }
        out
    }

    /// Synchronously executes `op` on `domain`'s Single-Writer worker with bounded wait `timeout`.
    ///
    /// - P1–P4 require `OwnershipState::Claimed` and matching `arbiter_epoch`.
    /// - P0 bypasses queue limits and executes under `Claimed` or `Revoking` in the current epoch.
    /// - If `domain` is `Poisoned`, fails closed immediately without spawning a second writer.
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
        if self.domain_health(domain) == HardwareHealth::Poisoned {
            return Err(ArbiterError::DomainPoisoned {
                domain: domain.as_str(),
            });
        }
        let ownership = self.ownership();
        let issued_epoch = self.current_epoch();

        if priority != ArbiterPriority::P0Safety {
            if !matches!(ownership, OwnershipState::Claimed(_)) {
                return Err(ArbiterError::Fenced {
                    domain: domain.as_str(),
                    ownership,
                });
            }
            if self.p0_latch.load(Ordering::Acquire) {
                return Err(ArbiterError::CancelledBeforeStart);
            }
        } else if !matches!(
            ownership,
            OwnershipState::Claimed(_) | OwnershipState::Revoking(_) | OwnershipState::Fenced(_)
        ) {
            return Err(ArbiterError::Fenced {
                domain: domain.as_str(),
                ownership,
            });
        }

        let exec = self
            .executors
            .get(&domain)
            .ok_or(ArbiterError::WorkerStopped {
                domain: domain.as_str(),
            })?;

        let result_slot: ResultSlot<T> = Arc::new((Mutex::new(None), Condvar::new()));
        let slot_for_worker = Arc::clone(&result_slot);
        let p0_for_worker = priority == ArbiterPriority::P0Safety;

        let boxed: BoxedTask = Box::new(move |token: FencingToken| {
            let out = if !p0_for_worker && token.is_cancelled() {
                Err(ArbiterError::CancelledBeforeStart)
            } else {
                Ok(op(token))
            };
            let (rlock, rcv) = &*slot_for_worker;
            let mut guard = rlock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(out);
            rcv.notify_all();
        });

        {
            let (lock, cv) = &*exec.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.stopped {
                return Err(ArbiterError::WorkerStopped {
                    domain: domain.as_str(),
                });
            }
            if q.health == HardwareHealth::Poisoned {
                return Err(ArbiterError::DomainPoisoned {
                    domain: domain.as_str(),
                });
            }

            let queued = QueuedTask {
                issued_epoch,
                coalesce_key: coalesce_key.clone(),
                task: boxed,
            };

            match priority {
                ArbiterPriority::P0Safety => q.p0.push_back(queued),
                ArbiterPriority::P1ProfileTx => {
                    if q.p1.len() >= self.limits.p1_limit {
                        return Err(ArbiterError::QueueFull {
                            domain: domain.as_str(),
                            priority,
                        });
                    }
                    q.p1.push_back(queued);
                }
                ArbiterPriority::P2Interactive => {
                    if let Some(ref key) = coalesce_key {
                        if let Some(pos) =
                            q.p2.iter()
                                .position(|t| t.coalesce_key.as_deref() == Some(key.as_str()))
                        {
                            q.p2.remove(pos);
                        }
                    }
                    if q.p2.len() >= self.limits.p2_limit {
                        return Err(ArbiterError::QueueFull {
                            domain: domain.as_str(),
                            priority,
                        });
                    }
                    q.p2.push_back(queued);
                }
                ArbiterPriority::P3Periodic => {
                    if q.p3.len() >= self.limits.p3_limit {
                        let _ = q.p3.pop_front();
                    }
                    q.p3.push_back(queued);
                }
                ArbiterPriority::P4Telemetry => {
                    if q.p4.len() >= self.limits.p4_limit {
                        return Err(ArbiterError::QueueFull {
                            domain: domain.as_str(),
                            priority,
                        });
                    }
                    q.p4.push_back(queued);
                }
            }
            cv.notify_one();
        }

        let (rlock, rcv) = &*result_slot;
        let mut guard = rlock.lock().unwrap_or_else(|e| e.into_inner());
        let (g, wait_res) = rcv
            .wait_timeout_while(guard, timeout, |slot| slot.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard = g;
        if let Some(res) = guard.take() {
            return res;
        }
        if wait_res.timed_out() {
            if domain == HardwareDomain::Ec {
                self.mark_domain_poisoned(HardwareDomain::Ec);
            }
            return Err(ArbiterError::TimedOut {
                domain: domain.as_str(),
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            });
        }
        Err(ArbiterError::WorkerStopped {
            domain: domain.as_str(),
        })
    }

    /// Signals all 6 workers to stop and joins them cleanly (best-effort for poisoned workers).
    pub fn shutdown_workers(&self) {
        for exec in self.executors.values() {
            let (lock, cv) = &*exec.queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.stopped = true;
            cv.notify_all();
        }
        for (domain, exec) in &self.executors {
            let is_poisoned = self.domain_health(*domain) == HardwareHealth::Poisoned;
            if !is_poisoned {
                if let Some(handle) = exec.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = handle.join();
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
