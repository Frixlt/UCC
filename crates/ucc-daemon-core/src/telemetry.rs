// SPDX-License-Identifier: GPL-3.0-or-later
//! `CapabilityRegistry` and `TelemetryStore` (P4 sensor ingestion & 3-second sensor watchdog
//! with `Awake` and `BootTimestamp` / `OpDeadline` tracking) (`M16.CORE`, `M16 §1.3`, `§1.4`, `F-05`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use ucc_contracts::{CapabilityAvailability, CapabilityDescriptor, CapabilitySnapshot};
use ucc_core::clock::{AwakeDeadline, AwakeInstant, BootTimestamp, CalendarTimestamp, OpDeadline};

use crate::state::{Observation, StateStore, TelemetryPatchOutcome, ThermalSafetyState};

/// Maximum elapsed awake time without a valid `1..=150 °C` temperature before sensor watchdog trips (`M16 §1.4`).
pub const SENSOR_WATCHDOG_TIMEOUT_NS: u64 = 3_000_000_000;

/// Safe recovery threshold (°C) to exit `ThermalSafetyState::SensorInvalid` (`M16 §1.4`).
pub const SENSOR_RECOVERY_MAX_TEMP_C: f64 = 80.0;

/// Validates whether a temperature reading is physically plausible (`1..=150 °C`, finite).
#[must_use]
pub fn is_valid_temperature_c(temp_c: f64) -> bool {
    temp_c.is_finite() && (1.0..=150.0).contains(&temp_c)
}

/// Lock-free readable registry of dynamic `CapabilityDescriptor` entries (`ArcSwap<CapabilitySnapshot>`).
pub struct CapabilityRegistry {
    inner: ArcSwap<CapabilitySnapshot>,
    writer_lock: Mutex<()>,
}

impl Default for CapabilityRegistry {
    fn default() -> Self {
        Self::new(CapabilitySnapshot::default())
    }
}

impl CapabilityRegistry {
    /// Creates a new `CapabilityRegistry` from an initial snapshot.
    #[must_use]
    pub fn new(initial: CapabilitySnapshot) -> Self {
        Self {
            inner: ArcSwap::from_pointee(initial),
            writer_lock: Mutex::new(()),
        }
    }

    /// Lock-free snapshot of all capabilities (`GetCapabilitiesJSON`).
    #[must_use]
    pub fn snapshot(&self) -> Arc<CapabilitySnapshot> {
        self.inner.load_full()
    }

    /// Registers or updates a capability descriptor and publishes a new generation.
    pub fn upsert(&self, descriptor: CapabilityDescriptor) -> u64 {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.inner.load_full();
        let mut next = (*cur).clone();
        next.entries.insert(descriptor.id.0.clone(), descriptor);
        next.generation = next.generation.saturating_add(1);
        let gen = next.generation;
        self.inner.store(Arc::new(next));
        gen
    }

    /// Marks an existing capability as `Degraded` with `reason`.
    pub fn mark_degraded(&self, id: &str, reason: impl Into<String>) -> Option<u64> {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.inner.load_full();
        if !cur.entries.contains_key(id) {
            return None;
        }
        let mut next = (*cur).clone();
        if let Some(entry) = next.entries.get_mut(id) {
            entry.availability = CapabilityAvailability::Degraded {
                reason: reason.into(),
            };
        }
        next.generation = next.generation.saturating_add(1);
        let gen = next.generation;
        self.inner.store(Arc::new(next));
        Some(gen)
    }
}

#[derive(Debug, Default)]
struct TelemetryBootClockState {
    last_boot_timestamp: Option<BootTimestamp>,
    watchdog_boot_deadline: Option<OpDeadline>,
    watchdog_tripped_boot_ts: Option<BootTimestamp>,
    last_cpu_boot_ts: Option<BootTimestamp>,
    last_gpu_boot_ts: Option<BootTimestamp>,
}

impl TelemetryBootClockState {
    fn record_boot_timestamp(&mut self, boot_ts: BootTimestamp) {
        if boot_ts.boot_id == [0u8; 16] {
            return;
        }
        self.last_boot_timestamp = Some(match self.last_boot_timestamp {
            Some(prev) if prev.boot_id == boot_ts.boot_id => {
                BootTimestamp::new(boot_ts.boot_id, prev.boot_ns.max(boot_ts.boot_ns))
            }
            _ => boot_ts,
        });
    }

    fn extend_watchdog_boot_deadline(&mut self, boot_ts: BootTimestamp) {
        if boot_ts.boot_id == [0u8; 16] {
            return;
        }
        let deadline_ns = boot_ts.boot_ns.saturating_add(SENSOR_WATCHDOG_TIMEOUT_NS);
        let next_dl = match self.watchdog_boot_deadline {
            Some(OpDeadline::Boot(prev)) if prev.boot_id == boot_ts.boot_id => {
                BootTimestamp::new(boot_ts.boot_id, prev.boot_ns.max(deadline_ns))
            }
            _ => BootTimestamp::new(boot_ts.boot_id, deadline_ns),
        };
        self.watchdog_boot_deadline = Some(OpDeadline::Boot(next_dl));
    }
}

/// `TelemetryStore` publishes P4 sensor samples and enforces the 3-second sensor watchdog
/// across both `Awake` and `BootTimestamp` (`OpDeadline::{Awake, Boot}`) axes (`M16 §1.3`, `§1.4`, `F-05`).
pub struct TelemetryStore {
    state_store: Arc<StateStore>,
    watchdog_armed_at_ns: AtomicU64,
    watchdog_tripped_at_ns: AtomicU64,
    cpu_temp_seen: AtomicBool,
    gpu_temp_seen: AtomicBool,
    boot_clock: Mutex<TelemetryBootClockState>,
}

/// Raw telemetry sample produced by background P4 polling.
#[derive(Debug, Clone, Default)]
pub struct TelemetrySampleInput {
    pub sample_started_at_ns: u64,
    pub sampled_committed_gen: u64,
    pub cancelled: bool,
    pub cpu_temp_c: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub cpu_power_draw_w: Option<f64>,
    pub gpu_power_draw_w: Option<f64>,
    pub fan_rpms: Vec<u32>,
    pub pl1_w: Option<u32>,
}

impl TelemetryStore {
    /// Creates a new `TelemetryStore` armed at `armed_at_ns = 0`.
    #[must_use]
    pub fn new(state_store: Arc<StateStore>) -> Self {
        Self {
            state_store,
            watchdog_armed_at_ns: AtomicU64::new(0),
            watchdog_tripped_at_ns: AtomicU64::new(0),
            cpu_temp_seen: AtomicBool::new(false),
            gpu_temp_seen: AtomicBool::new(false),
            boot_clock: Mutex::new(TelemetryBootClockState::default()),
        }
    }

    /// Arms or re-arms the 3-second sensor watchdog grace window (e.g., on startup or resume).
    pub fn arm_watchdog(&self, now_awake_ns: u64) {
        self.watchdog_armed_at_ns
            .fetch_max(now_awake_ns, Ordering::AcqRel);
    }

    /// Arms or re-arms the 3-second sensor watchdog across both `Awake` and `BootTimestamp` axes (`F-05`).
    pub fn arm_watchdog_boot(&self, now_awake_ns: u64, now_boot: BootTimestamp) {
        self.arm_watchdog(now_awake_ns);
        let mut guard = self.boot_clock.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_boot_timestamp(now_boot);
        guard.extend_watchdog_boot_deadline(now_boot);
    }

    /// Returns the most recent `BootTimestamp` observed by `TelemetryStore` (`F-05`).
    #[must_use]
    pub fn last_boot_timestamp(&self) -> Option<BootTimestamp> {
        self.boot_clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_boot_timestamp
    }

    /// Returns the current watchdog [`OpDeadline`] (`OpDeadline::Boot` if armed/sampled with a
    /// valid `BootTimestamp`, otherwise `OpDeadline::Awake`) (`F-05`).
    #[must_use]
    pub fn watchdog_deadline(&self) -> OpDeadline {
        if let Some(dl) = self
            .boot_clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watchdog_boot_deadline
        {
            return dl;
        }
        let armed_at = self.watchdog_armed_at_ns.load(Ordering::Acquire);
        let snap = self.state_store.load();
        let last_ref = snap
            .observed
            .freshness
            .last_valid_temperature_ns
            .map_or(armed_at, |t| t.max(armed_at));
        OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(
            last_ref.saturating_add(SENSOR_WATCHDOG_TIMEOUT_NS),
        )))
    }

    /// Publishes a P4 telemetry sample alongside its reboot-safe [`BootTimestamp`] (`F-05`).
    pub fn publish_sample_with_boot(
        &self,
        sample: TelemetrySampleInput,
        boot_ts: BootTimestamp,
    ) -> TelemetryPatchOutcome {
        self.publish_sample_inner(sample, Some(boot_ts))
    }

    /// Publishes a P4 telemetry sample into `StateStore` with stale-commit protection.
    pub fn publish_sample(&self, sample: TelemetrySampleInput) -> TelemetryPatchOutcome {
        self.publish_sample_inner(sample, None)
    }

    fn publish_sample_inner(
        &self,
        sample: TelemetrySampleInput,
        boot_ts: Option<BootTimestamp>,
    ) -> TelemetryPatchOutcome {
        let ts = sample.sample_started_at_ns;
        let tripped_ref = &self.watchdog_tripped_at_ns;
        let cpu_seen_ref = &self.cpu_temp_seen;
        let gpu_seen_ref = &self.gpu_temp_seen;
        let boot_clock_ref = &self.boot_clock;
        self.state_store.patch_observed(
            ts,
            sample.sampled_committed_gen,
            sample.cancelled,
            move |obs| {
                let mut cpu_valid = false;
                let mut gpu_valid = false;
                let mut max_valid_temp: f64 = 0.0;
                let mut device_contact = false;

                if let Some(t) = sample.cpu_temp_c {
                    if !cpu_seen_ref.load(Ordering::Relaxed) {
                        cpu_seen_ref.store(true, Ordering::Release);
                    }
                    if is_valid_temperature_c(t) {
                        obs.cpu_temp_c = Observation::verified(t, ts, "telemetry_p4", 0);
                        cpu_valid = true;
                        max_valid_temp = max_valid_temp.max(t);
                    } else {
                        obs.cpu_temp_c = Observation::Unavailable;
                    }
                }
                if let Some(t) = sample.gpu_temp_c {
                    if !gpu_seen_ref.load(Ordering::Relaxed) {
                        gpu_seen_ref.store(true, Ordering::Release);
                    }
                    if is_valid_temperature_c(t) {
                        obs.gpu_temp_c = Observation::verified(t, ts, "telemetry_p4", 0);
                        gpu_valid = true;
                        max_valid_temp = max_valid_temp.max(t);
                    } else {
                        obs.gpu_temp_c = Observation::Unavailable;
                    }
                }
                // Require all sampled temperature sensors to be valid (at least one present).
                let temp_ok = match (sample.cpu_temp_c.is_some(), sample.gpu_temp_c.is_some()) {
                    (true, true) => cpu_valid && gpu_valid,
                    (true, false) => cpu_valid,
                    (false, true) => gpu_valid,
                    (false, false) => false,
                };
                if cpu_valid || gpu_valid {
                    device_contact = true;
                }
                if let Some(bts) = boot_ts {
                    let mut guard = boot_clock_ref.lock().unwrap_or_else(|e| e.into_inner());
                    guard.record_boot_timestamp(bts);
                    if bts.boot_id != [0u8; 16] {
                        let merge = |slot: &mut Option<BootTimestamp>| {
                            *slot = Some(match *slot {
                                Some(prev) if prev.boot_id == bts.boot_id => {
                                    BootTimestamp::new(bts.boot_id, prev.boot_ns.max(bts.boot_ns))
                                }
                                _ => bts,
                            });
                        };
                        if cpu_valid {
                            merge(&mut guard.last_cpu_boot_ts);
                        }
                        if gpu_valid {
                            merge(&mut guard.last_gpu_boot_ts);
                        }
                    }
                }
                if temp_ok {
                    let cpu_seen = cpu_valid || cpu_seen_ref.load(Ordering::Acquire);
                    let gpu_seen = gpu_valid || gpu_seen_ref.load(Ordering::Acquire);
                    let omitted_ts = |omitted_and_seen: bool, o: &Observation<f64>| {
                        if !omitted_and_seen {
                            Some(ts)
                        } else if let Observation::Verified { measured_at_ns, .. } = o {
                            Some(*measured_at_ns)
                        } else {
                            None
                        }
                    };
                    if let (Some(c_ts), Some(g_ts)) = (
                        omitted_ts(sample.cpu_temp_c.is_none() && cpu_seen, &obs.cpu_temp_c),
                        omitted_ts(sample.gpu_temp_c.is_none() && gpu_seen, &obs.gpu_temp_c),
                    ) {
                        obs.freshness.last_valid_temperature_ns = Some(ts.min(c_ts).min(g_ts));
                        if let Some(bts) = boot_ts {
                            let mut guard =
                                boot_clock_ref.lock().unwrap_or_else(|e| e.into_inner());
                            let c_bts = if sample.cpu_temp_c.is_none() && cpu_seen {
                                guard.last_cpu_boot_ts.filter(|p| p.boot_id == bts.boot_id)
                            } else {
                                Some(bts)
                            };
                            let g_bts = if sample.gpu_temp_c.is_none() && gpu_seen {
                                guard.last_gpu_boot_ts.filter(|p| p.boot_id == bts.boot_id)
                            } else {
                                Some(bts)
                            };
                            if let (Some(cb), Some(gb)) = (c_bts, g_bts) {
                                let min_ns = bts.boot_ns.min(cb.boot_ns).min(gb.boot_ns);
                                guard.extend_watchdog_boot_deadline(BootTimestamp::new(
                                    bts.boot_id,
                                    min_ns,
                                ));
                            }
                        }
                    }
                    // Exit SensorInvalid only on a sample strictly at/after the watchdog trip with
                    // temp < 80 °C AND no previously observed omitted sensor Unavailable/Stale/pre-trip/timed-out/>= 80 °C.
                    if obs.thermal_safety == ThermalSafetyState::SensorInvalid
                        && max_valid_temp < SENSOR_RECOVERY_MAX_TEMP_C
                    {
                        let tripped_at = tripped_ref.load(Ordering::Acquire);
                        let obs_unsafe = |o: &Observation<f64>| match o {
                            Observation::Verified {
                                value,
                                measured_at_ns,
                                ..
                            } => {
                                *value >= SENSOR_RECOVERY_MAX_TEMP_C
                                    || *measured_at_ns < tripped_at
                                    || ts.saturating_sub(*measured_at_ns)
                                        > SENSOR_WATCHDOG_TIMEOUT_NS
                            }
                            Observation::UnverifiedWriteThrough {
                                value,
                                written_at_ns,
                                ..
                            } => {
                                *value >= SENSOR_RECOVERY_MAX_TEMP_C
                                    || *written_at_ns < tripped_at
                                    || ts.saturating_sub(*written_at_ns)
                                        > SENSOR_WATCHDOG_TIMEOUT_NS
                            }
                            Observation::Unavailable
                            | Observation::Stale { .. }
                            | Observation::Unknown
                            | Observation::Unsupported => true,
                        };
                        let boot_unsafe = {
                            let guard = boot_clock_ref.lock().unwrap_or_else(|e| e.into_inner());
                            match boot_ts {
                                Some(bts) if bts.boot_id != [0u8; 16] => {
                                    let tripped_boot = guard.watchdog_tripped_boot_ts;
                                    let boot_pre_trip = tripped_boot.is_some_and(|tb| {
                                        tb.boot_id == bts.boot_id && bts.boot_ns < tb.boot_ns
                                    });
                                    let boot_sensor_unsafe =
                                        |last: Option<BootTimestamp>| match last {
                                            Some(prev) if prev.boot_id == bts.boot_id => {
                                                // Boot axis matches OpDeadline::Boot::is_expired (`>=`); Awake axis uses `>` per HA-06 D8.
                                                bts.boot_ns.saturating_sub(prev.boot_ns)
                                                    >= SENSOR_WATCHDOG_TIMEOUT_NS
                                                    || tripped_boot.is_some_and(|tb| {
                                                        tb.boot_id == bts.boot_id
                                                            && prev.boot_ns < tb.boot_ns
                                                    })
                                            }
                                            _ => true,
                                        };
                                    let omitted_boot_unsafe = (sample.cpu_temp_c.is_none()
                                        && cpu_seen
                                        && boot_sensor_unsafe(guard.last_cpu_boot_ts))
                                        || (sample.gpu_temp_c.is_none()
                                            && gpu_seen
                                            && boot_sensor_unsafe(guard.last_gpu_boot_ts));
                                    boot_pre_trip || omitted_boot_unsafe
                                }
                                Some(_) => true,
                                None => {
                                    guard.watchdog_tripped_boot_ts.is_some()
                                        || guard.watchdog_boot_deadline.is_some()
                                }
                            }
                        };
                        let omitted_sensor_unsafe = (sample.cpu_temp_c.is_none()
                            && cpu_seen
                            && obs_unsafe(&obs.cpu_temp_c))
                            || (sample.gpu_temp_c.is_none()
                                && gpu_seen
                                && obs_unsafe(&obs.gpu_temp_c));
                        if ts >= tripped_at && !omitted_sensor_unsafe && !boot_unsafe {
                            obs.thermal_safety = ThermalSafetyState::Normal;
                        }
                    }
                }
                if let Some(w) = sample.cpu_power_draw_w {
                    if w.is_finite() && w >= 0.0 {
                        obs.cpu_power_draw_w = Observation::verified(w, ts, "telemetry_p4", 0);
                        device_contact = true;
                    } else {
                        obs.cpu_power_draw_w = Observation::Unavailable;
                    }
                }
                if let Some(w) = sample.gpu_power_draw_w {
                    if w.is_finite() && w >= 0.0 {
                        obs.gpu_power_draw_w = Observation::verified(w, ts, "telemetry_p4", 0);
                        device_contact = true;
                    } else {
                        obs.gpu_power_draw_w = Observation::Unavailable;
                    }
                }
                if !sample.fan_rpms.is_empty() {
                    obs.fan_rpms = sample.fan_rpms;
                    device_contact = true;
                }
                if device_contact {
                    obs.freshness.last_device_contact_ns = Some(ts);
                }
            },
            move |obs| {
                if let Some(pl1) = sample.pl1_w {
                    obs.ec_live.pl1_w = Observation::verified(
                        pl1,
                        ts,
                        "telemetry_p4",
                        sample.sampled_committed_gen,
                    );
                    obs.freshness.last_verified_readback_ns = Some(ts);
                    obs.freshness.last_device_contact_ns = Some(ts);
                }
            },
        )
    }

    /// Atomically evaluates the 3-second sensor watchdog at `now_awake_ns` (zero TOCTOU).
    pub fn evaluate_sensor_watchdog(&self, now_awake_ns: u64) -> ThermalSafetyState {
        self.evaluate_sensor_watchdog_with(now_awake_ns, || {})
    }

    /// Evaluates the 3-second sensor watchdog and invokes `on_escalate` once on transition into
    /// `ThermalSafetyState::SensorInvalid` (for P0 fan/cooler failsafe escalation).
    pub fn evaluate_sensor_watchdog_with<F>(
        &self,
        now_awake_ns: u64,
        on_escalate: F,
    ) -> ThermalSafetyState
    where
        F: FnOnce(),
    {
        self.evaluate_sensor_watchdog_inner(now_awake_ns, None, on_escalate)
    }

    /// Dual-clock watchdog evaluation checking both `Awake` and `OpDeadline::Boot` (`BootTimestamp`)
    /// so elapsed S3/S4 sleep or boot incarnation change trips the watchdog until re-armed (`F-05`).
    pub fn evaluate_sensor_watchdog_dual(
        &self,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
    ) -> ThermalSafetyState {
        self.evaluate_sensor_watchdog_dual_with(now_awake_ns, now_boot, || {})
    }

    /// Dual-clock watchdog evaluation with `on_escalate` callback (`F-05`).
    pub fn evaluate_sensor_watchdog_dual_with<F>(
        &self,
        now_awake_ns: u64,
        now_boot: BootTimestamp,
        on_escalate: F,
    ) -> ThermalSafetyState
    where
        F: FnOnce(),
    {
        self.evaluate_sensor_watchdog_inner(now_awake_ns, Some(now_boot), on_escalate)
    }

    fn is_boot_deadline_expired(&self, now_awake_ns: u64, now_boot: Option<BootTimestamp>) -> bool {
        let Some(boot_now) = now_boot else {
            return false;
        };
        let dl = self
            .boot_clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watchdog_boot_deadline;
        // Boot axis matches OpDeadline::Boot::is_expired (`>=`); Awake axis uses `>` per HA-06 D8.
        dl.is_some_and(|d| {
            d.is_expired(
                AwakeInstant::from_nanos(now_awake_ns),
                boot_now,
                CalendarTimestamp(0),
            )
        })
    }

    fn evaluate_sensor_watchdog_inner<F>(
        &self,
        now_awake_ns: u64,
        now_boot: Option<BootTimestamp>,
        on_escalate: F,
    ) -> ThermalSafetyState
    where
        F: FnOnce(),
    {
        let armed_at = self.watchdog_armed_at_ns.load(Ordering::Acquire);
        let mut escalated = false;
        let mut result_state = ThermalSafetyState::Normal;

        // Fast read check before acquiring writer_lock if already converged.
        let snap = self.state_store.load();
        let last_ref = snap
            .observed
            .freshness
            .last_valid_temperature_ns
            .map_or(armed_at, |t| t.max(armed_at));
        let awake_expired = now_awake_ns.saturating_sub(last_ref) > SENSOR_WATCHDOG_TIMEOUT_NS;
        let boot_expired = self.is_boot_deadline_expired(now_awake_ns, now_boot);
        if !awake_expired && !boot_expired {
            return snap.observed.thermal_safety;
        }
        if matches!(
            snap.observed.thermal_safety,
            ThermalSafetyState::SensorInvalid | ThermalSafetyState::Emergency
        ) {
            return snap.observed.thermal_safety;
        }
        drop(snap);

        // Re-check atomically under writer_lock; return Err to avoid no-op revision bumps on lost races.
        let _ = self.state_store.try_commit_transition_result(None, |st| {
            let cur_armed = self.watchdog_armed_at_ns.load(Ordering::Acquire);
            let cur_ref = st
                .observed
                .freshness
                .last_valid_temperature_ns
                .map_or(cur_armed, |t| t.max(cur_armed));
            let cur_awake_expired =
                now_awake_ns.saturating_sub(cur_ref) > SENSOR_WATCHDOG_TIMEOUT_NS;
            let cur_boot_expired = self.is_boot_deadline_expired(now_awake_ns, now_boot);
            if (cur_awake_expired || cur_boot_expired)
                && !matches!(
                    st.observed.thermal_safety,
                    ThermalSafetyState::SensorInvalid | ThermalSafetyState::Emergency
                )
            {
                st.observed.thermal_safety = ThermalSafetyState::SensorInvalid;
                self.watchdog_tripped_at_ns
                    .fetch_max(now_awake_ns, Ordering::AcqRel);
                if let Some(bts) = now_boot.filter(|b| b.boot_id != [0u8; 16]) {
                    let mut guard = self.boot_clock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.watchdog_tripped_boot_ts = Some(match guard.watchdog_tripped_boot_ts {
                        Some(prev) if prev.boot_id == bts.boot_id => {
                            BootTimestamp::new(bts.boot_id, prev.boot_ns.max(bts.boot_ns))
                        }
                        _ => bts,
                    });
                }
                escalated = true;
                result_state = ThermalSafetyState::SensorInvalid;
                Ok(())
            } else {
                result_state = st.observed.thermal_safety;
                Err(())
            }
        });

        if escalated {
            on_escalate();
        }
        result_state
    }
}
