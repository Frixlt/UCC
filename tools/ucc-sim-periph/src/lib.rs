// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual HID/input/BLE peripherals with reproducible faults (`STAND.PERIPH`) and a
//! bounded 8000 Hz input data plane with tail-latency measurement (`STAND.INPUT`, `G-INPUT`, `C12`).
//!
//! Guarantees:
//! - `#![forbid(unsafe_code)]`, zero `HashMap`/`HashSet` (only `BTreeMap`/`BTreeSet`).
//! - OS-neutral virtual peripheral state machine (`Linux` & `Windows`) with plug/unplug,
//!   overflow, BLE link drop, and automatic stuck-key release recovery (`STAND.PERIPH-AC01`).
//! - Bounded input queue supporting 8000 Hz (`125 µs` period) workloads with sequence gap tracking,
//!   overflow drop accounting, release recovery, and deterministic `p50`/`p95`/`p99`/`p999`/`max`
//!   tail-latency calculation (`STAND.INPUT-AC01`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Target polling rate for high-rate gaming peripherals (`STAND.INPUT`, 8000 Hz).
pub const INPUT_TARGET_HZ: u64 = 8_000;

/// Nominal inter-sample period at 8000 Hz in nanoseconds (`125_000 ns` = 125 µs).
pub const INPUT_PERIOD_NS: u64 = 1_000_000_000 / INPUT_TARGET_HZ;

/// Peripheral transport class (`STAND.PERIPH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PeripheralTransport {
    UsbHid,
    InputEvdev,
    BleGatt,
}

/// Target operating system profile for independent cross-OS reflection (`STAND.PERIPH-AC01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TargetOs {
    Linux,
    Windows,
}

/// Lifecycle state of a virtual peripheral.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtualPeripheralState {
    Connected,
    Disconnected,
    Reconnecting { attempt: u32 },
    Faulted { reason: String },
}

/// Reproducible fault events injectable into virtual peripherals (`STAND.PERIPH`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeripheralFault {
    Unplug,
    Reconnect,
    BufferOverflow { dropped_frames: u32 },
    BleLinkDrop,
}

/// Result of applying a fault to a virtual peripheral, including synthesized safe key releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultReaction {
    pub device_id: u32,
    pub os: TargetOs,
    pub new_state: VirtualPeripheralState,
    pub synthesized_releases: Vec<u16>,
    pub dropped_frames: u32,
}

/// Virtual HID / Input / BLE peripheral with deterministic state & stuck-key release recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualPeripheral {
    pub device_id: u32,
    pub name: String,
    pub transport: PeripheralTransport,
    pub os: TargetOs,
    pub state: VirtualPeripheralState,
    pub pressed_codes: BTreeSet<u16>,
    pub next_seq: u64,
    pub unplug_count: u64,
    pub reconnect_count: u64,
    pub overflow_drops: u64,
    pub release_recoveries: u64,
}

impl VirtualPeripheral {
    /// Creates a connected virtual peripheral.
    #[must_use]
    pub fn new(
        device_id: u32,
        name: impl Into<String>,
        transport: PeripheralTransport,
        os: TargetOs,
    ) -> Self {
        Self {
            device_id,
            name: name.into(),
            transport,
            os,
            state: VirtualPeripheralState::Connected,
            pressed_codes: BTreeSet::new(),
            next_seq: 0,
            unplug_count: 0,
            reconnect_count: 0,
            overflow_drops: 0,
            release_recoveries: 0,
        }
    }

    /// Emits a key/button press (`value = 1`) or release (`value = 0`) if connected.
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
            value: if pressed { 1 } else { 0 },
            synthesized_release: false,
        })
    }

    /// Injects a reproducible peripheral fault and synthesizes safe releases for all held keys/buttons.
    pub fn inject_fault(&mut self, fault: PeripheralFault) -> FaultReaction {
        match fault {
            PeripheralFault::Unplug => {
                self.unplug_count = self.unplug_count.saturating_add(1);
                self.state = VirtualPeripheralState::Disconnected;
                let released = self.release_all_held();
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: released,
                    dropped_frames: 0,
                }
            }
            PeripheralFault::BleLinkDrop => {
                self.unplug_count = self.unplug_count.saturating_add(1);
                self.state = VirtualPeripheralState::Reconnecting { attempt: 1 };
                let released = self.release_all_held();
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: released,
                    dropped_frames: 0,
                }
            }
            PeripheralFault::BufferOverflow { dropped_frames } => {
                self.overflow_drops = self
                    .overflow_drops
                    .saturating_add(u64::from(dropped_frames));
                let released = self.release_all_held();
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: released,
                    dropped_frames,
                }
            }
            PeripheralFault::Reconnect => {
                self.reconnect_count = self.reconnect_count.saturating_add(1);
                self.state = VirtualPeripheralState::Connected;
                FaultReaction {
                    device_id: self.device_id,
                    os: self.os,
                    new_state: self.state.clone(),
                    synthesized_releases: Vec::new(),
                    dropped_frames: 0,
                }
            }
        }
    }

    fn release_all_held(&mut self) -> Vec<u16> {
        let released: Vec<u16> = self.pressed_codes.iter().copied().collect();
        if !released.is_empty() {
            self.pressed_codes.clear();
            self.release_recoveries = self
                .release_recoveries
                .saturating_add(released.len() as u64);
        }
        released
    }
}

/// Single timestamped input frame flowing through the 8000 Hz data plane (`STAND.INPUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct InputPipelineConfig {
    /// Hard queue bound (must be `>= 1`).
    pub capacity: usize,
    /// Target p99 latency budget in nanoseconds.
    pub p99_budget_ns: u64,
    /// Target p99.9 latency budget in nanoseconds.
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
    #[error("input pipeline overflow (capacity {capacity}): frame seq {seq} dropped")]
    QueueOverflow { capacity: usize, seq: u64 },
}

/// Tail-latency & reliability report for an 8000 Hz input run (`STAND.INPUT-AC01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPipelineReport {
    pub total_produced: u64,
    pub total_processed: u64,
    pub total_dropped: u64,
    pub seq_gaps: u64,
    pub release_recoveries: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
    pub max_ns: u64,
    pub within_budget: bool,
}

/// Bounded input data-plane queue with sequence-gap detection and deterministic latency stats.
#[derive(Debug, Clone)]
pub struct BoundedInputPipeline {
    config: InputPipelineConfig,
    queue: VecDeque<InputEventFrame>,
    last_seq_by_device: BTreeMap<u32, u64>,
    latencies_ns: Vec<u64>,
    total_produced: u64,
    total_processed: u64,
    total_dropped: u64,
    seq_gaps: u64,
    release_recoveries: u64,
}

impl BoundedInputPipeline {
    /// Creates a new bounded pipeline (fail-closed on `capacity == 0`).
    pub fn new(config: InputPipelineConfig) -> Result<Self, InputPipelineError> {
        if config.capacity == 0 {
            return Err(InputPipelineError::ZeroCapacity);
        }
        Ok(Self {
            config,
            queue: VecDeque::with_capacity(config.capacity.min(4096)),
            last_seq_by_device: BTreeMap::new(),
            latencies_ns: Vec::new(),
            total_produced: 0,
            total_processed: 0,
            total_dropped: 0,
            seq_gaps: 0,
            release_recoveries: 0,
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Enqueues an input frame, detecting sequence gaps and failing closed on overflow.
    pub fn ingest(&mut self, frame: InputEventFrame) -> Result<(), InputPipelineError> {
        self.total_produced = self.total_produced.saturating_add(1);
        if let Some(&prev_seq) = self.last_seq_by_device.get(&frame.device_id) {
            if frame.seq > prev_seq.saturating_add(1) {
                self.seq_gaps = self
                    .seq_gaps
                    .saturating_add(frame.seq - prev_seq.saturating_add(1));
            }
        }
        self.last_seq_by_device.insert(frame.device_id, frame.seq);

        if self.queue.len() >= self.config.capacity {
            self.total_dropped = self.total_dropped.saturating_add(1);
            return Err(InputPipelineError::QueueOverflow {
                capacity: self.config.capacity,
                seq: frame.seq,
            });
        }
        if frame.synthesized_release {
            self.release_recoveries = self.release_recoveries.saturating_add(1);
        }
        self.queue.push_back(frame);
        Ok(())
    }

    /// Consumes up to `max_items` queued frames at `now_ns`, recording per-frame latency.
    pub fn process_batch(&mut self, now_ns: u64, max_items: usize) -> usize {
        let mut count = 0usize;
        while count < max_items {
            let Some(frame) = self.queue.pop_front() else {
                break;
            };
            let latency_ns = now_ns.saturating_sub(frame.produced_ns);
            self.latencies_ns.push(latency_ns);
            self.total_processed = self.total_processed.saturating_add(1);
            count += 1;
        }
        count
    }

    /// Synthesizes release-recovery accounting after a peripheral disconnect/overflow.
    pub fn record_release_recovery(&mut self, count: u64) {
        self.release_recoveries = self.release_recoveries.saturating_add(count);
    }

    /// Produces a deterministic tail-latency & reliability report.
    #[must_use]
    pub fn report(&self) -> InputPipelineReport {
        if self.latencies_ns.is_empty() {
            return InputPipelineReport {
                total_produced: self.total_produced,
                total_processed: self.total_processed,
                total_dropped: self.total_dropped,
                seq_gaps: self.seq_gaps,
                release_recoveries: self.release_recoveries,
                p50_ns: 0,
                p95_ns: 0,
                p99_ns: 0,
                p999_ns: 0,
                max_ns: 0,
                within_budget: true,
            };
        }
        let mut sorted = self.latencies_ns.clone();
        sorted.sort_unstable();
        let p50_ns = percentile(&sorted, 500, 1000);
        let p95_ns = percentile(&sorted, 950, 1000);
        let p99_ns = percentile(&sorted, 990, 1000);
        let p999_ns = percentile(&sorted, 999, 1000);
        let max_ns = *sorted.last().unwrap_or(&0);
        let within_budget =
            p99_ns <= self.config.p99_budget_ns && p999_ns <= self.config.p999_budget_ns;

        InputPipelineReport {
            total_produced: self.total_produced,
            total_processed: self.total_processed,
            total_dropped: self.total_dropped,
            seq_gaps: self.seq_gaps,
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

fn percentile(sorted: &[u64], num: usize, den: usize) -> u64 {
    let n = sorted.len();
    if n == 0 {
        return 0;
    }
    let idx = ((n - 1).saturating_mul(num)) / den;
    sorted[idx.min(n - 1)]
}

/// Runs a deterministic 8000 Hz synthetic input workload over `sample_count` frames (`125 µs` period).
pub fn run_8000hz_workload(
    sample_count: u64,
    config: InputPipelineConfig,
    service_delay_ns: u64,
    drain_every: u64,
) -> Result<InputPipelineReport, InputPipelineError> {
    let mut pipeline = BoundedInputPipeline::new(config)?;
    let drain_every = drain_every.max(1);
    for i in 0..sample_count {
        let produced_ns = i.saturating_mul(INPUT_PERIOD_NS);
        let frame = InputEventFrame {
            seq: i,
            produced_ns,
            device_id: 1,
            code: 0x001E,
            value: if i % 2 == 0 { 1 } else { 0 },
            synthesized_release: false,
        };
        let _ = pipeline.ingest(frame);
        if (i + 1) % drain_every == 0 || i + 1 == sample_count {
            let now_ns = produced_ns.saturating_add(service_delay_ns);
            let _ = pipeline.process_batch(now_ns, config.capacity);
        }
    }
    Ok(pipeline.report())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_peripheral_reflects_faults_and_synthesizes_releases_on_both_os() {
        for os in [TargetOs::Linux, TargetOs::Windows] {
            let mut kbd = VirtualPeripheral::new(1, "virtual-kbd", PeripheralTransport::UsbHid, os);
            let f1 = kbd.emit_key_event(1_000, 0x001E, true).unwrap();
            let f2 = kbd.emit_key_event(2_000, 0x0020, true).unwrap();
            assert_eq!(f1.seq, 0);
            assert_eq!(f2.seq, 1);
            assert_eq!(kbd.pressed_codes.len(), 2);

            let react = kbd.inject_fault(PeripheralFault::Unplug);
            assert_eq!(react.os, os);
            assert_eq!(react.new_state, VirtualPeripheralState::Disconnected);
            assert_eq!(react.synthesized_releases, vec![0x001E, 0x0020]);
            assert!(kbd.pressed_codes.is_empty());
            assert!(kbd.emit_key_event(3_000, 0x001E, true).is_none());

            let recon = kbd.inject_fault(PeripheralFault::Reconnect);
            assert_eq!(recon.new_state, VirtualPeripheralState::Connected);
            assert!(kbd.emit_key_event(4_000, 0x001E, true).is_some());

            let ov = kbd.inject_fault(PeripheralFault::BufferOverflow { dropped_frames: 5 });
            assert_eq!(ov.dropped_frames, 5);
            assert_eq!(ov.synthesized_releases, vec![0x001E]);
            assert_eq!(kbd.overflow_drops, 5);
        }

        let mut ble = VirtualPeripheral::new(
            2,
            "ble-mouse",
            PeripheralTransport::BleGatt,
            TargetOs::Linux,
        );
        ble.emit_key_event(1_000, 0x0110, true).unwrap();
        let drop = ble.inject_fault(PeripheralFault::BleLinkDrop);
        assert_eq!(
            drop.new_state,
            VirtualPeripheralState::Reconnecting { attempt: 1 }
        );
        assert_eq!(drop.synthesized_releases, vec![0x0110]);
    }

    #[test]
    fn bounded_8000hz_pipeline_tracks_tail_latency_overflow_and_seq_gaps() {
        // 8000 Hz steady workload (1 second = 8000 samples) within 250 us p99 / 500 us p99.9 budget.
        let report = run_8000hz_workload(8_000, InputPipelineConfig::default(), 40_000, 1).unwrap();
        assert_eq!(report.total_produced, 8_000);
        assert_eq!(report.total_processed, 8_000);
        assert_eq!(report.total_dropped, 0);
        assert_eq!(report.seq_gaps, 0);
        assert_eq!(report.p99_ns, 40_000);
        assert!(report.within_budget);

        // Overflow & seq gap detection on tight capacity.
        let mut p = BoundedInputPipeline::new(InputPipelineConfig {
            capacity: 2,
            p99_budget_ns: 250_000,
            p999_budget_ns: 500_000,
        })
        .unwrap();
        p.ingest(InputEventFrame {
            seq: 0,
            produced_ns: 0,
            device_id: 1,
            code: 1,
            value: 1,
            synthesized_release: false,
        })
        .unwrap();
        p.ingest(InputEventFrame {
            seq: 3, // gap of 2 (seqs 1, 2 missing)
            produced_ns: INPUT_PERIOD_NS,
            device_id: 1,
            code: 1,
            value: 0,
            synthesized_release: false,
        })
        .unwrap();
        assert!(matches!(
            p.ingest(InputEventFrame {
                seq: 4,
                produced_ns: 2 * INPUT_PERIOD_NS,
                device_id: 1,
                code: 2,
                value: 1,
                synthesized_release: false,
            }),
            Err(InputPipelineError::QueueOverflow {
                capacity: 2,
                seq: 4
            })
        ));
        let r = p.report();
        assert_eq!(r.total_dropped, 1);
        assert_eq!(r.seq_gaps, 2);
    }
}
