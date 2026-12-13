// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual HID/Input/BLE Peripherals & Bounded 8000 Hz Input Pipeline (`STAND.PERIPH`, `STAND.INPUT`, `G-INPUT`).
//!
//! Pure-Rust, deterministic (`#![forbid(unsafe_code)]`, 0 `HashMap`/`HashSet`):
//! - Models Linux (`evdev`/HID/BLE) and Windows (HID/BLE) virtual peripherals with
//!   reproducible disconnect/unplug, BLE link-drop/reconnect, buffer overflow, and
//!   stuck-key release synthesis (`STAND.PERIPH-AC01`).
//! - Implements a bounded 8000 Hz (`125 µs` period) input data plane with explicit drop
//!   accounting, monotonic sequence-gap detection, clock-regression detection, synthesized-release
//!   priority under saturation, and bounded-memory tail-latency (`p50`/`p95`/`p99`/`p999`/`max`)
//!   reporting (`STAND.INPUT-AC01`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Nominal 8000 Hz input sampling rate (`STAND.INPUT`).
pub const INPUT_TARGET_HZ: u64 = 8_000;
/// Nominal 8000 Hz frame period in nanoseconds (`125 µs`).
pub const INPUT_PERIOD_NS: u64 = 125_000;
/// Hard bound on retained latency samples (`8192 * 8 B = 64 KiB`) so continuous 8000 Hz runs
/// never leak heap memory (`STAND.INPUT`).
pub const MAX_LATENCY_WINDOW: usize = 8_192;
const _: () = assert!(MAX_LATENCY_WINDOW.is_power_of_two());
/// Maximum permitted queue capacity to avoid unbounded pre-allocation.
pub const MAX_PIPELINE_CAPACITY: usize = 65_536;
/// Hard bound on distinct tracked `device_id`s to preserve C07 bounded-memory guarantees.
pub const MAX_TRACKED_DEVICES: usize = 1_024;

/// Target OS semantics for virtual peripheral fault modeling (`STAND.PERIPH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TargetOs {
    Linux,
    Windows,
}

/// Virtual peripheral transport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PeripheralTransport {
    UsbHid,
    InputEvdev,
    BleGatt,
}

/// Lifecycle state of a virtual peripheral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtualPeripheralState {
    Connected,
    Disconnected,
    Reconnecting { attempt: u32 },
}

/// Reproducible peripheral faults (`STAND.PERIPH-AC01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PeripheralFault {
    Unplug,
    BleLinkDrop,
    BufferOverflow { dropped_frames: u32 },
    Reconnect,
}

/// Outcome of injecting a peripheral fault, including synthesized key-release recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultReaction {
    pub device_id: u32,
    pub os: TargetOs,
    pub new_state: VirtualPeripheralState,
    pub synthesized_releases: Vec<u16>,
    pub synthesized_frames: Vec<InputEventFrame>,
    pub dropped_frames: u32,
}

/// Errors returned by [`VirtualPeripheral::try_new`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PeripheralConfigError {
    #[error("peripheral name must be non-empty")]
    EmptyName,
    #[error("InputEvdev transport is only supported on TargetOs::Linux")]
    UnsupportedOsTransport,
}

/// Deterministic virtual peripheral with stuck-key release tracking across OS/transport faults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualPeripheral {
    pub device_id: u32,
    pub name: String,
    pub transport: PeripheralTransport,
    pub os: TargetOs,
    pub state: VirtualPeripheralState,
    pub pressed_codes: BTreeSet<u16>,
    pub next_seq: u64,
    pub unplug_count: u64,
    pub link_drop_count: u64,
    pub reconnect_count: u64,
    pub overflow_drops: u64,
    pub release_recoveries: u64,
}

impl VirtualPeripheral {
    /// Fallible constructor enforcing OS/transport compatibility and non-empty device name.
    pub fn try_new(
        device_id: u32,
        name: impl Into<String>,
        transport: PeripheralTransport,
        os: TargetOs,
    ) -> Result<Self, PeripheralConfigError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(PeripheralConfigError::EmptyName);
        }
        if transport == PeripheralTransport::InputEvdev && os == TargetOs::Windows {
            return Err(PeripheralConfigError::UnsupportedOsTransport);
        }
        Ok(Self {
            device_id,
            name,
            transport,
            os,
            state: VirtualPeripheralState::Connected,
            pressed_codes: BTreeSet::new(),
            next_seq: 0,
            unplug_count: 0,
            link_drop_count: 0,
            reconnect_count: 0,
            overflow_drops: 0,
            release_recoveries: 0,
        })
    }

    /// Creates a connected virtual peripheral, panicking if [`Self::try_new`] rejects the config.
    #[must_use]
    pub fn new(
        device_id: u32,
        name: impl Into<String>,
        transport: PeripheralTransport,
        os: TargetOs,
    ) -> Self {
        Self::try_new(device_id, name, transport, os)
            .expect("VirtualPeripheral::new requires a valid non-empty name and OS/transport pair")
    }

    /// Records a key press/release event and emits a timestamped [`InputEventFrame`] if connected.
    pub fn emit_key_event(
        &mut self,
        produced_ns: u64,
        code: u16,
        pressed: bool,
    ) -> Option<InputEventFrame> {
        if self.state != VirtualPeripheralState::Connected {
            return None;
        }
        if pressed {
            self.pressed_codes.insert(code);
        } else {
            self.pressed_codes.remove(&code);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        Some(InputEventFrame {
            seq,
            produced_ns,
            device_id: self.device_id,
            code,
            value: i32::from(pressed),
            synthesized_release: false,
        })
    }

    /// Injects a reproducible fault at timestamp `produced_ns`, synthesizing release frames for
    /// all currently held keys with monotonic sequence numbers so stuck keys never leak.
    pub fn inject_fault_at(&mut self, fault: PeripheralFault, produced_ns: u64) -> FaultReaction {
        match fault {
            PeripheralFault::Unplug => {
                if self.state != VirtualPeripheralState::Disconnected {
                    self.unplug_count = self.unplug_count.saturating_add(1);
                    self.state = VirtualPeripheralState::Disconnected;
                }
                let (released, frames) = self.release_all_held_at(produced_ns);
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: released,
                    synthesized_frames: frames,
                    dropped_frames: 0,
                }
            }
            PeripheralFault::BleLinkDrop => {
                if self.transport != PeripheralTransport::BleGatt
                    || self.state == VirtualPeripheralState::Disconnected
                {
                    return FaultReaction {
                        device_id: self.device_id,
                        os: self.os,
                        new_state: self.state.clone(),
                        synthesized_releases: Vec::new(),
                        synthesized_frames: Vec::new(),
                        dropped_frames: 0,
                    };
                }
                self.link_drop_count = self.link_drop_count.saturating_add(1);
                let next_attempt = match self.state {
                    VirtualPeripheralState::Reconnecting { attempt } => attempt.saturating_add(1),
                    _ => 1,
                };
                self.state = VirtualPeripheralState::Reconnecting {
                    attempt: next_attempt,
                };
                let (released, frames) = self.release_all_held_at(produced_ns);
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: released,
                    synthesized_frames: frames,
                    dropped_frames: 0,
                }
            }
            PeripheralFault::BufferOverflow { dropped_frames } => {
                if self.state != VirtualPeripheralState::Connected || dropped_frames == 0 {
                    return FaultReaction {
                        device_id: self.device_id,
                        os: self.os,
                        new_state: self.state.clone(),
                        synthesized_releases: Vec::new(),
                        synthesized_frames: Vec::new(),
                        dropped_frames: 0,
                    };
                }
                self.overflow_drops = self
                    .overflow_drops
                    .saturating_add(u64::from(dropped_frames));
                self.next_seq = self.next_seq.saturating_add(u64::from(dropped_frames));
                let (released, frames) = self.release_all_held_at(produced_ns);
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: released,
                    synthesized_frames: frames,
                    dropped_frames,
                }
            }
            PeripheralFault::Reconnect => {
                if self.state != VirtualPeripheralState::Connected {
                    self.reconnect_count = self.reconnect_count.saturating_add(1);
                    self.state = VirtualPeripheralState::Connected;
                }
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: Vec::new(),
                    synthesized_frames: Vec::new(),
                    dropped_frames: 0,
                }
            }
        }
    }

    /// Injects a reproducible fault at timestamp `0`.
    pub fn inject_fault(&mut self, fault: PeripheralFault) -> FaultReaction {
        self.inject_fault_at(fault, 0)
    }

    fn release_all_held_at(&mut self, produced_ns: u64) -> (Vec<u16>, Vec<InputEventFrame>) {
        let released: Vec<u16> = self.pressed_codes.iter().copied().collect();
        let mut frames = Vec::with_capacity(released.len());
        if !released.is_empty() {
            self.pressed_codes.clear();
            self.release_recoveries = self
                .release_recoveries
                .saturating_add(released.len() as u64);
            for &code in &released {
                let seq = self.next_seq;
                self.next_seq = self.next_seq.saturating_add(1);
                frames.push(InputEventFrame {
                    seq,
                    produced_ns,
                    device_id: self.device_id,
                    code,
                    value: 0,
                    synthesized_release: true,
                });
            }
        }
        (released, frames)
    }
}

/// Single timestamped input frame flowing through the 8000 Hz data plane (`STAND.INPUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputEventFrame {
    pub seq: u64,
    pub produced_ns: u64,
    pub device_id: u32,
    pub code: u16,
    pub value: i32,
    pub synthesized_release: bool,
}

/// Configuration for [`BoundedInputPipeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputPipelineConfig {
    /// Hard queue bound (`1..=MAX_PIPELINE_CAPACITY`).
    pub capacity: usize,
    /// Target p99 latency budget in nanoseconds (must be `> 0` and `<= p999_budget_ns`).
    pub p99_budget_ns: u64,
    /// Target p99.9 latency budget in nanoseconds (must be `>= p99_budget_ns`).
    pub p999_budget_ns: u64,
}

impl Default for InputPipelineConfig {
    fn default() -> Self {
        Self {
            capacity: 256,
            p99_budget_ns: 250_000,  // 250 us
            p999_budget_ns: 500_000, // 500 us
        }
    }
}

/// Errors returned by [`BoundedInputPipeline`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum InputPipelineError {
    #[error("input pipeline capacity must be >= 1")]
    ZeroCapacity,
    #[error("input pipeline capacity exceeds maximum {MAX_PIPELINE_CAPACITY}")]
    CapacityTooLarge,
    #[error("invalid latency budgets: p99_budget_ns must be > 0 and <= p999_budget_ns")]
    InvalidBudget,
    #[error("drain_every must be >= 1")]
    InvalidDrainInterval,
    #[error("input pipeline overflow (capacity {capacity}): frame seq {seq} dropped")]
    QueueOverflow { capacity: usize, seq: u64 },
    #[error("tracked device limit exceeded (max {max_devices}): rejecting device_id {device_id}")]
    DeviceLimitExceeded { max_devices: usize, device_id: u32 },
}

/// Tail-latency & reliability report for an 8000 Hz input run (`STAND.INPUT-AC01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPipelineReport {
    pub total_produced: u64,
    pub total_processed: u64,
    pub total_dropped: u64,
    pub seq_gaps: u64,
    pub out_of_order_frames: u64,
    pub clock_regressions: u64,
    pub release_recoveries: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
    pub max_ns: u64,
    pub within_budget: bool,
}

/// Bounded input data-plane queue with sequence-gap detection and bounded-memory latency stats.
#[derive(Debug, Clone)]
pub struct BoundedInputPipeline {
    config: InputPipelineConfig,
    normal_queue: VecDeque<(u64, InputEventFrame)>,
    release_queue: VecDeque<(u64, InputEventFrame)>,
    last_device: Option<(u32, u64)>,
    last_seq_by_device: BTreeMap<u32, u64>,
    latencies_ns: Vec<u64>,
    latency_scratch: Vec<u64>,
    latency_cursor: usize,
    max_latency_ns: u64,
    worst_window_p99_ns: u64,
    worst_window_p999_ns: u64,
    total_produced: u64,
    total_processed: u64,
    total_dropped: u64,
    seq_gaps: u64,
    out_of_order_frames: u64,
    clock_regressions: u64,
    release_recoveries: u64,
}

impl BoundedInputPipeline {
    /// Creates a new bounded pipeline (fail-closed on invalid capacity or budgets).
    pub fn new(config: InputPipelineConfig) -> Result<Self, InputPipelineError> {
        if config.capacity == 0 {
            return Err(InputPipelineError::ZeroCapacity);
        }
        if config.capacity > MAX_PIPELINE_CAPACITY {
            return Err(InputPipelineError::CapacityTooLarge);
        }
        if config.p99_budget_ns == 0 || config.p999_budget_ns < config.p99_budget_ns {
            return Err(InputPipelineError::InvalidBudget);
        }
        Ok(Self {
            config,
            normal_queue: VecDeque::with_capacity(config.capacity),
            release_queue: VecDeque::new(),
            last_device: None,
            last_seq_by_device: BTreeMap::new(),
            latencies_ns: Vec::with_capacity(MAX_LATENCY_WINDOW),
            latency_scratch: Vec::new(),
            latency_cursor: 0,
            max_latency_ns: 0,
            worst_window_p99_ns: 0,
            worst_window_p999_ns: 0,
            total_produced: 0,
            total_processed: 0,
            total_dropped: 0,
            seq_gaps: 0,
            out_of_order_frames: 0,
            clock_regressions: 0,
            release_recoveries: 0,
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.normal_queue.len() + self.release_queue.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.normal_queue.is_empty() && self.release_queue.is_empty()
    }

    /// Enqueues an input frame, tracking monotonic sequence gaps and prioritizing
    /// `synthesized_release` recovery frames under queue saturation in `O(1)`.
    pub fn ingest(&mut self, frame: InputEventFrame) -> Result<(), InputPipelineError> {
        let mut evicted_normal = false;
        if self.len() >= self.config.capacity {
            if frame.synthesized_release && !self.normal_queue.is_empty() {
                evicted_normal = true;
            } else {
                self.total_produced = self.total_produced.saturating_add(1);
                self.total_dropped = self.total_dropped.saturating_add(1);
                return Err(InputPipelineError::QueueOverflow {
                    capacity: self.config.capacity,
                    seq: frame.seq,
                });
            }
        }

        let tag = match self.last_device {
            Some((dev_id, prev_seq)) if dev_id == frame.device_id => {
                let tag = self.total_produced;
                self.total_produced = self.total_produced.saturating_add(1);
                if frame.seq <= prev_seq {
                    self.out_of_order_frames = self.out_of_order_frames.saturating_add(1);
                } else {
                    if frame.seq > prev_seq.saturating_add(1) {
                        self.seq_gaps = self
                            .seq_gaps
                            .saturating_add(frame.seq - prev_seq.saturating_add(1));
                    }
                    self.last_device = Some((dev_id, frame.seq));
                }
                tag
            }
            other => {
                if let Some((prev_dev, prev_seq)) = other {
                    self.last_seq_by_device.insert(prev_dev, prev_seq);
                }
                let tracked_seq =
                    if let Some(prev_seq) = self.last_seq_by_device.get_mut(&frame.device_id) {
                        if frame.seq <= *prev_seq {
                            self.out_of_order_frames = self.out_of_order_frames.saturating_add(1);
                            *prev_seq
                        } else {
                            if frame.seq > prev_seq.saturating_add(1) {
                                self.seq_gaps = self
                                    .seq_gaps
                                    .saturating_add(frame.seq - prev_seq.saturating_add(1));
                            }
                            *prev_seq = frame.seq;
                            frame.seq
                        }
                    } else {
                        if self.last_seq_by_device.len() >= MAX_TRACKED_DEVICES {
                            self.total_produced = self.total_produced.saturating_add(1);
                            self.total_dropped = self.total_dropped.saturating_add(1);
                            return Err(InputPipelineError::DeviceLimitExceeded {
                                max_devices: MAX_TRACKED_DEVICES,
                                device_id: frame.device_id,
                            });
                        }
                        frame.seq
                    };
                let tag = self.total_produced;
                self.total_produced = self.total_produced.saturating_add(1);
                self.last_device = Some((frame.device_id, tracked_seq));
                tag
            }
        };

        if evicted_normal {
            let _ = self.normal_queue.pop_front();
            self.total_dropped = self.total_dropped.saturating_add(1);
        }
        if frame.synthesized_release {
            self.release_recoveries = self.release_recoveries.saturating_add(1);
            self.release_queue.push_back((tag, frame));
        } else {
            self.normal_queue.push_back((tag, frame));
        }
        Ok(())
    }

    #[inline]
    fn pop_next_frame(&mut self) -> Option<InputEventFrame> {
        if self.release_queue.is_empty() {
            return self.normal_queue.pop_front().map(|(_, f)| f);
        }
        if self.normal_queue.is_empty() {
            return self.release_queue.pop_front().map(|(_, f)| f);
        }
        let norm_tag = self.normal_queue.front().map_or(u64::MAX, |&(t, _)| t);
        let rel_tag = self.release_queue.front().map_or(u64::MAX, |&(t, _)| t);
        if norm_tag <= rel_tag {
            self.normal_queue.pop_front().map(|(_, f)| f)
        } else {
            self.release_queue.pop_front().map(|(_, f)| f)
        }
    }

    /// Consumes up to `max_items` queued frames at `now_ns`, recording per-frame latency
    /// inside a bounded sliding window (`<= MAX_LATENCY_WINDOW`) and detecting clock regressions.
    pub fn process_batch(&mut self, now_ns: u64, max_items: usize) -> usize {
        let mut count = 0usize;
        while count < max_items {
            let Some(frame) = self.pop_next_frame() else {
                break;
            };
            if let Some(latency_ns) = now_ns.checked_sub(frame.produced_ns) {
                if self.latencies_ns.len() < MAX_LATENCY_WINDOW {
                    self.latencies_ns.push(latency_ns);
                } else {
                    // 50%-overlapping half-window snapshots (every MAX_LATENCY_WINDOW / 2)
                    // eliminate tumbling-window boundary blind spots for contiguous bursts.
                    if (self.latency_cursor & ((MAX_LATENCY_WINDOW / 2) - 1)) == 0 {
                        self.latency_scratch.clear();
                        self.latency_scratch.extend_from_slice(&self.latencies_ns);
                        let n = self.latency_scratch.len();
                        let i99 = percentile_index(n, 990, 1000);
                        let i999 = percentile_index(n, 999, 1000);
                        let (_, r99, right99) = self.latency_scratch.select_nth_unstable(i99);
                        let win_p99 = *r99;
                        let win_p999 = if i999 == i99 {
                            win_p99
                        } else {
                            let (_, r999, _) = right99.select_nth_unstable(i999 - (i99 + 1));
                            *r999
                        };
                        self.worst_window_p99_ns = self.worst_window_p99_ns.max(win_p99);
                        self.worst_window_p999_ns = self.worst_window_p999_ns.max(win_p999);
                    }
                    self.latencies_ns[self.latency_cursor] = latency_ns;
                    self.latency_cursor = (self.latency_cursor + 1) & (MAX_LATENCY_WINDOW - 1);
                }
                self.max_latency_ns = self.max_latency_ns.max(latency_ns);
            } else {
                self.clock_regressions = self.clock_regressions.saturating_add(1);
            }
            count += 1;
        }
        self.total_processed = self.total_processed.saturating_add(count as u64);
        count
    }

    /// Synthesizes release-recovery accounting after a peripheral disconnect/overflow.
    pub fn record_release_recovery(&mut self, count: u64) {
        self.release_recoveries = self.release_recoveries.saturating_add(count);
    }

    /// Releases sequence tracking state for a permanently unplugged `device_id` so long-running
    /// hotplug soak tests do not exhaust `MAX_TRACKED_DEVICES`.
    pub fn forget_device(&mut self, device_id: u32) {
        if let Some((last_id, _)) = self.last_device {
            if last_id == device_id {
                self.last_device = None;
            }
        }
        self.last_seq_by_device.remove(&device_id);
    }

    /// Produces a deterministic tail-latency & reliability report (fail-closed when empty).
    #[must_use]
    pub fn report(&self) -> InputPipelineReport {
        if self.latencies_ns.is_empty() || self.total_processed == 0 {
            return InputPipelineReport {
                total_produced: self.total_produced,
                total_processed: self.total_processed,
                total_dropped: self.total_dropped,
                seq_gaps: self.seq_gaps,
                out_of_order_frames: self.out_of_order_frames,
                clock_regressions: self.clock_regressions,
                release_recoveries: self.release_recoveries,
                p50_ns: 0,
                p95_ns: 0,
                p99_ns: 0,
                p999_ns: 0,
                max_ns: self.max_latency_ns,
                within_budget: false,
            };
        }
        let mut scratch = self.latencies_ns.clone();
        let n = scratch.len();
        let i50 = percentile_index(n, 500, 1000);
        let i95 = percentile_index(n, 950, 1000);
        let i99 = percentile_index(n, 990, 1000);
        let i999 = percentile_index(n, 999, 1000);

        let (_, p50_ref, right50) = scratch.select_nth_unstable(i50);
        let p50_ns = *p50_ref;
        let (p95_ns, right95, base95) = if i95 == i50 {
            (p50_ns, right50, i50 + 1)
        } else {
            let (_, r, rest) = right50.select_nth_unstable(i95 - (i50 + 1));
            (*r, rest, i95 + 1)
        };
        let (p99_ns, right99, base99) = if i99 == i95 {
            (p95_ns, right95, base95)
        } else {
            let (_, r, rest) = right95.select_nth_unstable(i99 - base95);
            (*r, rest, i99 + 1)
        };
        let p999_ns = if i999 == i99 {
            p99_ns
        } else {
            let (_, r, _) = right99.select_nth_unstable(i999 - base99);
            *r
        };
        let p99_ns = p99_ns.max(self.worst_window_p99_ns);
        let p999_ns = p999_ns.max(self.worst_window_p999_ns);
        let max_ns = self.max_latency_ns;
        let within_budget = self.is_empty()
            && self.total_dropped == 0
            && self.seq_gaps == 0
            && self.out_of_order_frames == 0
            && self.clock_regressions == 0
            && p99_ns <= self.config.p99_budget_ns
            && p999_ns <= self.config.p999_budget_ns;

        InputPipelineReport {
            total_produced: self.total_produced,
            total_processed: self.total_processed,
            total_dropped: self.total_dropped,
            seq_gaps: self.seq_gaps,
            out_of_order_frames: self.out_of_order_frames,
            clock_regressions: self.clock_regressions,
            release_recoveries: self.release_recoveries,
            p50_ns,
            p95_ns,
            p99_ns,
            p999_ns,
            max_ns,
            within_budget,
        }
    }
}

#[inline]
fn percentile_index(n: usize, num: usize, den: usize) -> usize {
    let rank = ((n as u128) * (num as u128)).div_ceil(den as u128) as usize;
    rank.saturating_sub(1).min(n - 1)
}

/// Runs a deterministic 8000 Hz synthetic input workload over `sample_count` frames (`125 µs` period).
pub fn run_8000hz_workload(
    sample_count: u64,
    config: InputPipelineConfig,
    service_delay_ns: u64,
    drain_every: u64,
) -> Result<InputPipelineReport, InputPipelineError> {
    if drain_every == 0 {
        return Err(InputPipelineError::InvalidDrainInterval);
    }
    let mut pipeline = BoundedInputPipeline::new(config)?;
    let mut until_drain = drain_every;
    for i in 0..sample_count {
        let produced_ns = i.saturating_mul(INPUT_PERIOD_NS);
        let frame = InputEventFrame {
            seq: i,
            produced_ns,
            device_id: 1,
            code: 0x001E,
            value: if i & 1 == 0 { 1 } else { 0 },
            synthesized_release: false,
        };
        let _ = pipeline.ingest(frame);
        until_drain -= 1;
        if until_drain == 0 {
            let now_ns = produced_ns.saturating_add(service_delay_ns);
            pipeline.process_batch(now_ns, config.capacity);
            until_drain = drain_every;
        }
    }
    if !pipeline.is_empty() {
        let final_ns = sample_count
            .saturating_sub(1)
            .saturating_mul(INPUT_PERIOD_NS)
            .saturating_add(service_delay_ns);
        pipeline.process_batch(final_ns, config.capacity);
    }
    Ok(pipeline.report())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_peripheral_reflects_faults_and_synthesizes_releases_on_both_os() {
        // OS/transport compatibility validation.
        assert_eq!(
            VirtualPeripheral::try_new(1, "ev", PeripheralTransport::InputEvdev, TargetOs::Windows),
            Err(PeripheralConfigError::UnsupportedOsTransport)
        );
        assert_eq!(
            VirtualPeripheral::try_new(1, "  ", PeripheralTransport::UsbHid, TargetOs::Linux),
            Err(PeripheralConfigError::EmptyName)
        );

        let mut evdev = VirtualPeripheral::try_new(
            3,
            "evdev-kbd",
            PeripheralTransport::InputEvdev,
            TargetOs::Linux,
        )
        .unwrap();
        assert!(evdev.emit_key_event(1_000, 0x001E, true).is_some());
        assert!(evdev.emit_key_event(2_000, 0x001E, false).is_some());
        assert!(evdev.pressed_codes.is_empty());

        let mut win_hid =
            VirtualPeripheral::new(1, "win-kbd", PeripheralTransport::UsbHid, TargetOs::Windows);
        let f1 = win_hid.emit_key_event(1_000, 0x001E, true).unwrap();
        assert_eq!(f1.seq, 0);
        // Non-BLE transport ignores BleLinkDrop.
        let noop_ble = win_hid.inject_fault_at(PeripheralFault::BleLinkDrop, 1_500);
        assert_eq!(noop_ble.new_state, VirtualPeripheralState::Connected);
        assert!(noop_ble.synthesized_releases.is_empty());

        let react = win_hid.inject_fault_at(PeripheralFault::Unplug, 2_000);
        assert_eq!(react.os, TargetOs::Windows);
        assert_eq!(react.new_state, VirtualPeripheralState::Disconnected);
        assert_eq!(react.synthesized_releases, vec![0x001E]);
        assert_eq!(react.synthesized_frames.len(), 1);
        assert!(react.synthesized_frames[0].synthesized_release);
        assert_eq!(react.synthesized_frames[0].seq, 1);
        assert_eq!(win_hid.unplug_count, 1);
        assert!(win_hid.emit_key_event(3_000, 0x001F, true).is_none());

        // Redundant Unplug does not over-count unplug_count.
        let _ = win_hid.inject_fault(PeripheralFault::Unplug);
        assert_eq!(win_hid.unplug_count, 1);

        let rec = win_hid.inject_fault(PeripheralFault::Reconnect);
        assert_eq!(rec.new_state, VirtualPeripheralState::Connected);
        assert_eq!(win_hid.reconnect_count, 1);

        // BufferOverflow advances next_seq so downstream detects seq gaps.
        let ov =
            win_hid.inject_fault_at(PeripheralFault::BufferOverflow { dropped_frames: 4 }, 4_000);
        assert_eq!(ov.dropped_frames, 4);
        let after_ov = win_hid.emit_key_event(5_000, 0x0020, true).unwrap();
        assert_eq!(after_ov.seq, 6);

        // BLE link drop increments reconnect attempt counter and tracks link_drop_count separately.
        let mut ble = VirtualPeripheral::new(
            2,
            "ble-mouse",
            PeripheralTransport::BleGatt,
            TargetOs::Windows,
        );
        assert!(ble.emit_key_event(10_000, 0x0110, true).is_some());
        let drop1 = ble.inject_fault_at(PeripheralFault::BleLinkDrop, 11_000);
        assert_eq!(
            drop1.new_state,
            VirtualPeripheralState::Reconnecting { attempt: 1 }
        );
        assert_eq!(drop1.synthesized_releases, vec![0x0110]);
        let drop2 = ble.inject_fault_at(PeripheralFault::BleLinkDrop, 12_000);
        assert_eq!(
            drop2.new_state,
            VirtualPeripheralState::Reconnecting { attempt: 2 }
        );
        assert_eq!(ble.link_drop_count, 2);
        assert_eq!(ble.unplug_count, 0);
        let rec_ble = ble.inject_fault(PeripheralFault::Reconnect);
        assert_eq!(rec_ble.new_state, VirtualPeripheralState::Connected);
        assert_eq!(ble.reconnect_count, 1);
    }

    #[test]
    fn bounded_8000hz_pipeline_tracks_tail_latency_overflow_and_seq_gaps() {
        // Config & drain_every validation.
        assert_eq!(
            BoundedInputPipeline::new(InputPipelineConfig {
                capacity: 0,
                ..InputPipelineConfig::default()
            })
            .unwrap_err(),
            InputPipelineError::ZeroCapacity
        );
        assert_eq!(
            BoundedInputPipeline::new(InputPipelineConfig {
                capacity: 8,
                p99_budget_ns: 500_000,
                p999_budget_ns: 100_000,
            })
            .unwrap_err(),
            InputPipelineError::InvalidBudget
        );
        assert_eq!(
            run_8000hz_workload(10, InputPipelineConfig::default(), 10_000, 0).unwrap_err(),
            InputPipelineError::InvalidDrainInterval
        );

        // Empty pipeline report fails closed.
        let empty_rep = run_8000hz_workload(0, InputPipelineConfig::default(), 40_000, 1).unwrap();
        assert!(!empty_rep.within_budget);

        // Nominal 8000 Hz run passes budget.
        let rep = run_8000hz_workload(8_000, InputPipelineConfig::default(), 40_000, 1).unwrap();
        assert_eq!(rep.total_produced, 8_000);
        assert_eq!(rep.total_processed, 8_000);
        assert_eq!(rep.total_dropped, 0);
        assert_eq!(rep.seq_gaps, 0);
        assert!(rep.within_budget);

        // Tail spike is caught by nearest-rank ceiling percentile.
        let mut spike_pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).unwrap();
        for i in 0..10u64 {
            spike_pipe
                .ingest(InputEventFrame {
                    seq: i,
                    produced_ns: 1_000_000,
                    device_id: 1,
                    code: 1,
                    value: 1,
                    synthesized_release: false,
                })
                .unwrap();
        }
        spike_pipe.process_batch(1_010_000, 9);
        spike_pipe.process_batch(2_000_000, 1); // 1ms outlier
        let spike_rep = spike_pipe.report();
        assert_eq!(spike_rep.p99_ns, 1_000_000);
        assert!(!spike_rep.within_budget);

        // Clock regression fails closed.
        let mut reg_pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).unwrap();
        reg_pipe
            .ingest(InputEventFrame {
                seq: 0,
                produced_ns: 500_000,
                device_id: 1,
                code: 1,
                value: 1,
                synthesized_release: false,
            })
            .unwrap();
        reg_pipe.process_batch(100_000, 1);
        let reg_rep = reg_pipe.report();
        assert_eq!(reg_rep.clock_regressions, 1);
        assert!(!reg_rep.within_budget);

        // Out-of-order seq does not corrupt high-water mark, and synthesized_release is prioritized on overflow.
        let mut pipe = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 2,
            p99_budget_ns: 250_000,
            p999_budget_ns: 500_000,
        })
        .unwrap();
        pipe.ingest(InputEventFrame {
            seq: 10,
            produced_ns: 100,
            device_id: 7,
            code: 1,
            value: 1,
            synthesized_release: false,
        })
        .unwrap();
        pipe.ingest(InputEventFrame {
            seq: 2, // out-of-order stale frame
            produced_ns: 200,
            device_id: 7,
            code: 2,
            value: 1,
            synthesized_release: false,
        })
        .unwrap();
        // Queue is full (2/2), but synthesized_release evicts oldest non-release and succeeds.
        pipe.ingest(InputEventFrame {
            seq: 11,
            produced_ns: 300,
            device_id: 7,
            code: 1,
            value: 0,
            synthesized_release: true,
        })
        .unwrap();
        let rep_ov = pipe.report();
        assert_eq!(rep_ov.seq_gaps, 0);
        assert_eq!(rep_ov.out_of_order_frames, 1);
        assert_eq!(rep_ov.total_dropped, 1);
        assert_eq!(rep_ov.release_recoveries, 1);
    }

    #[test]
    fn linux_faults_guards_sliding_window_eviction_and_end_to_end_pipeline() {
        // Linux InputEvdev + UsbHid + BleGatt faults and guard branches.
        let mut linux_ev = VirtualPeripheral::try_new(
            10,
            "linux-evdev",
            PeripheralTransport::InputEvdev,
            TargetOs::Linux,
        )
        .unwrap();
        let f0 = linux_ev.emit_key_event(10_000, 0x001E, true).unwrap();
        let ov0 = linux_ev.inject_fault_at(
            PeripheralFault::BufferOverflow { dropped_frames: 0 },
            11_000,
        );
        assert_eq!(ov0.dropped_frames, 0);
        assert!(ov0.synthesized_releases.is_empty());
        let ov3 = linux_ev.inject_fault_at(
            PeripheralFault::BufferOverflow { dropped_frames: 3 },
            12_000,
        );
        assert_eq!(ov3.os, TargetOs::Linux);
        assert_eq!(ov3.dropped_frames, 3);
        assert_eq!(ov3.synthesized_frames.len(), 1);
        assert_eq!(ov3.synthesized_frames[0].seq, 4); // 0 emitted + 3 dropped -> 4
        assert_eq!(ov3.synthesized_frames[0].produced_ns, 12_000);
        assert_eq!(ov3.synthesized_frames[0].value, 0);

        // Feed Linux evdev frames directly into BoundedInputPipeline and verify seq_gaps == 3.
        let mut e2e = BoundedInputPipeline::new(InputPipelineConfig::default()).unwrap();
        e2e.ingest(f0).unwrap();
        e2e.ingest(ov3.synthesized_frames[0]).unwrap();
        e2e.process_batch(20_000, 8);
        let e2e_rep = e2e.report();
        assert_eq!(e2e_rep.seq_gaps, 3);
        assert_eq!(e2e_rep.release_recoveries, 1);

        // Redundant Reconnect while Connected does not increment reconnect_count.
        let _ = linux_ev.inject_fault(PeripheralFault::Reconnect);
        assert_eq!(linux_ev.reconnect_count, 0);

        // Disconnected peripheral ignores BufferOverflow and BleLinkDrop.
        let _ = linux_ev.inject_fault(PeripheralFault::Unplug);
        assert_eq!(
            linux_ev
                .inject_fault(PeripheralFault::BufferOverflow { dropped_frames: 5 })
                .dropped_frames,
            0
        );
        let mut linux_ble = VirtualPeripheral::try_new(
            11,
            "linux-ble",
            PeripheralTransport::BleGatt,
            TargetOs::Linux,
        )
        .unwrap();
        let _ = linux_ble.inject_fault(PeripheralFault::Unplug);
        let ignored_drop = linux_ble.inject_fault(PeripheralFault::BleLinkDrop);
        assert_eq!(ignored_drop.new_state, VirtualPeripheralState::Disconnected);
        assert_eq!(linux_ble.link_drop_count, 0);

        // Sliding window eviction (> MAX_LATENCY_WINDOW) retains exact max_ns & caps memory.
        let mut win_pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).unwrap();
        for i in 0..(MAX_LATENCY_WINDOW as u64 + 100) {
            let t = i * INPUT_PERIOD_NS;
            win_pipe
                .ingest(InputEventFrame {
                    seq: i,
                    produced_ns: t,
                    device_id: 1,
                    code: 1,
                    value: 1,
                    synthesized_release: false,
                })
                .unwrap();
            let delay = if i == 0 { 900_000 } else { 20_000 };
            win_pipe.process_batch(t + delay, 1);
        }
        assert_eq!(win_pipe.latencies_ns.len(), MAX_LATENCY_WINDOW);
        assert_eq!(win_pipe.report().max_ns, 900_000);

        // Normal QueueOverflow & all-synthesized_release QueueOverflow & oversized capacity / zero p99.
        assert_eq!(
            BoundedInputPipeline::new(InputPipelineConfig {
                capacity: MAX_PIPELINE_CAPACITY + 1,
                ..InputPipelineConfig::default()
            })
            .unwrap_err(),
            InputPipelineError::CapacityTooLarge
        );
        assert_eq!(
            BoundedInputPipeline::new(InputPipelineConfig {
                capacity: 4,
                p99_budget_ns: 0,
                p999_budget_ns: 100_000,
            })
            .unwrap_err(),
            InputPipelineError::InvalidBudget
        );
        let mut small = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 1,
            ..InputPipelineConfig::default()
        })
        .unwrap();
        small
            .ingest(InputEventFrame {
                seq: 0,
                produced_ns: 0,
                device_id: 1,
                code: 1,
                value: 1,
                synthesized_release: false,
            })
            .unwrap();
        assert!(matches!(
            small.ingest(InputEventFrame {
                seq: 1,
                produced_ns: 100,
                device_id: 1,
                code: 2,
                value: 1,
                synthesized_release: false,
            }),
            Err(InputPipelineError::QueueOverflow { .. })
        ));
        // Trailing drain off-by-one check: 1 sample with drain_every=2 & 200us delay stays within 250us budget.
        let trail = run_8000hz_workload(1, InputPipelineConfig::default(), 200_000, 2).unwrap();
        assert_eq!(trail.max_ns, 200_000);
        assert!(trail.within_budget);
    }

    #[test]
    fn ha3_12_hotplug_forget_device_prevents_tracked_device_exhaustion() {
        let mut pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).unwrap();
        for id in 0..(MAX_TRACKED_DEVICES as u32 + 64) {
            let mut dev = VirtualPeripheral::new(
                id,
                "hotplug-kbd",
                PeripheralTransport::UsbHid,
                TargetOs::Linux,
            );
            let frame = dev
                .emit_key_event(u64::from(id) * 125_000, 0x001E, true)
                .unwrap();
            pipe.ingest(frame).expect("ingest within cap");
            let _ = pipe.process_batch(u64::from(id) * 125_000 + 10_000, 1);
            pipe.forget_device(id);
        }
        let rep = pipe.report();
        assert_eq!(rep.total_dropped, 0);
        assert_eq!(rep.total_processed, MAX_TRACKED_DEVICES as u64 + 64);

        // Negative control: exceeding MAX_TRACKED_DEVICES without forget_device returns DeviceLimitExceeded.
        let mut cap_pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).unwrap();
        for id in 0..(MAX_TRACKED_DEVICES as u32) {
            cap_pipe
                .ingest(InputEventFrame {
                    seq: 0,
                    produced_ns: u64::from(id) * 1_000,
                    device_id: id,
                    code: 1,
                    value: 1,
                    synthesized_release: false,
                })
                .expect("within MAX_TRACKED_DEVICES");
            let _ = cap_pipe.process_batch(u64::from(id) * 1_000 + 500, 1);
        }
        assert!(matches!(
            cap_pipe.ingest(InputEventFrame {
                seq: 0,
                produced_ns: 9_000_000,
                device_id: MAX_TRACKED_DEVICES as u32,
                code: 1,
                value: 1,
                synthesized_release: false,
            }),
            Err(InputPipelineError::DeviceLimitExceeded { .. })
        ));
        assert_eq!(cap_pipe.report().total_dropped, 1);

        // All-synthesized_release QueueOverflow on capacity=1.
        let mut rel_pipe = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 1,
            ..InputPipelineConfig::default()
        })
        .unwrap();
        rel_pipe
            .ingest(InputEventFrame {
                seq: 0,
                produced_ns: 0,
                device_id: 7,
                code: 30,
                value: 0,
                synthesized_release: true,
            })
            .unwrap();
        assert!(matches!(
            rel_pipe.ingest(InputEventFrame {
                seq: 1,
                produced_ns: 100,
                device_id: 7,
                code: 31,
                value: 0,
                synthesized_release: true,
            }),
            Err(InputPipelineError::QueueOverflow { .. })
        ));

        // Mixed normal + synthesized_release FIFO merge in process_batch.
        let mut mix_pipe = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 4,
            ..InputPipelineConfig::default()
        })
        .unwrap();
        mix_pipe
            .ingest(InputEventFrame {
                seq: 0,
                produced_ns: 100,
                device_id: 9,
                code: 10,
                value: 1,
                synthesized_release: false,
            })
            .unwrap();
        mix_pipe
            .ingest(InputEventFrame {
                seq: 1,
                produced_ns: 200,
                device_id: 9,
                code: 10,
                value: 0,
                synthesized_release: true,
            })
            .unwrap();
        mix_pipe
            .ingest(InputEventFrame {
                seq: 2,
                produced_ns: 300,
                device_id: 9,
                code: 11,
                value: 1,
                synthesized_release: false,
            })
            .unwrap();
        let processed = mix_pipe.process_batch(500, 3);
        assert_eq!(processed, 3);
        assert_eq!(mix_pipe.report().total_processed, 3);
        assert_eq!(mix_pipe.report().max_ns, 400);
    }

    #[test]
    fn polish_r7_queue_overflow_does_not_leak_device_tracking_or_cause_false_ooo() {
        let mut pipe = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 1,
            p99_budget_ns: 1_000_000,
            p999_budget_ns: 2_000_000,
        })
        .expect("valid pipeline config");
        pipe.ingest(InputEventFrame {
            device_id: 1,
            seq: 1,
            produced_ns: 1_000,
            code: 30,
            value: 1,
            synthesized_release: false,
        })
        .expect("first frame fits");

        let retry_frame = InputEventFrame {
            device_id: 2,
            seq: 1,
            produced_ns: 2_000,
            code: 31,
            value: 1,
            synthesized_release: false,
        };
        assert!(matches!(
            pipe.ingest(retry_frame),
            Err(InputPipelineError::QueueOverflow { .. })
        ));
        let _ = pipe.process_batch(3_000, 4);
        pipe.ingest(retry_frame)
            .expect("retry after drain must succeed");
        let _ = pipe.process_batch(4_000, 4);
        let report = pipe.report();
        assert_eq!(report.out_of_order_frames, 0);
        assert_eq!(report.total_dropped, 1);
    }

    #[test]
    fn polish_r7_v2_historical_tail_latency_burst_is_latched_past_window() {
        let mut pipe = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 64,
            p99_budget_ns: 100_000,
            p999_budget_ns: 200_000,
        })
        .expect("valid config");
        let mut seq = 1u64;
        // Inject 200 high-latency frames (5 ms) in the first window -> p99 violates 100 us budget.
        for _ in 0..200 {
            let t = seq * 1_000;
            pipe.ingest(InputEventFrame {
                device_id: 1,
                seq,
                produced_ns: t,
                code: 30,
                value: 1,
                synthesized_release: false,
            })
            .unwrap();
            pipe.process_batch(t + 5_000_000, 1);
            seq += 1;
        }
        // Follow with MAX_LATENCY_WINDOW + 256 nominal frames (1 us latency) to completely overwrite the ring buffer.
        for _ in 0..(MAX_LATENCY_WINDOW + 256) {
            let t = seq * 1_000;
            pipe.ingest(InputEventFrame {
                device_id: 1,
                seq,
                produced_ns: t,
                code: 30,
                value: 1,
                synthesized_release: false,
            })
            .unwrap();
            pipe.process_batch(t + 1_000, 1);
            seq += 1;
        }
        let rep = pipe.report();
        assert!(
            rep.p99_ns >= 5_000_000,
            "historical p99 burst must remain latched, got {}",
            rep.p99_ns
        );
        assert!(
            !rep.within_budget,
            "within_budget must be false after historical p99 violation"
        );
    }
}
