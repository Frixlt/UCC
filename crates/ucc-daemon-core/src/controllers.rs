// SPDX-License-Identifier: GPL-3.0-or-later
//! `CapabilityRegistry` and the 6 leaf domain controllers (`TelemetryStore`, `LightingController`,
//! `CpuDomainController`, `DisplayDeviceController`, `CoolingController`, `PowerThermalController`)
//! (`M16.CORE`, `M16 §1.1`, `§1.3`, `§1.4`, `§2.3`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use ucc_contracts::{
    validate_pump_voltage_code, CapabilityAvailability, CapabilityDescriptor, CapabilitySnapshot,
};

use crate::arbiter::{ArbiterError, ArbiterPriority, HardwareArbiter, HardwareDomain};
use crate::state::{
    AppliedDomainStatus, HardwareHealth, Observation, StateStore, TelemetryPatchOutcome,
    ThermalSafetyState, TransitionStatus,
};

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
        next.generation = next
            .generation
            .checked_add(1)
            .expect("CapabilityRegistry generation overflow");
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
        next.generation = next
            .generation
            .checked_add(1)
            .expect("CapabilityRegistry generation overflow");
        let gen = next.generation;
        self.inner.store(Arc::new(next));
        Some(gen)
    }
}

/// 1. `TelemetryStore` — publishes P4 sensor samples and enforces the 3-second sensor watchdog (`M16 §1.3`, `§1.4`).
pub struct TelemetryStore {
    state_store: Arc<StateStore>,
    watchdog_armed_at_ns: AtomicU64,
    watchdog_tripped_at_ns: AtomicU64,
    cpu_temp_seen: AtomicBool,
    gpu_temp_seen: AtomicBool,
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
        }
    }

    /// Arms or re-arms the 3-second sensor watchdog grace window (e.g., on startup or resume).
    pub fn arm_watchdog(&self, now_awake_ns: u64) {
        self.watchdog_armed_at_ns
            .store(now_awake_ns, Ordering::Release);
    }

    /// Publishes a P4 telemetry sample into `StateStore` with stale-commit protection.
    pub fn publish_sample(&self, sample: TelemetrySampleInput) -> TelemetryPatchOutcome {
        let ts = sample.sample_started_at_ns;
        let tripped_ref = &self.watchdog_tripped_at_ns;
        if !sample.cancelled {
            if sample.cpu_temp_c.is_some() {
                self.cpu_temp_seen.store(true, Ordering::Release);
            }
            if sample.gpu_temp_c.is_some() {
                self.gpu_temp_seen.store(true, Ordering::Release);
            }
        }
        let cpu_seen = self.cpu_temp_seen.load(Ordering::Acquire);
        let gpu_seen = self.gpu_temp_seen.load(Ordering::Acquire);
        self.state_store.patch_observed(
            ts,
            sample.sampled_committed_gen,
            sample.cancelled,
            move |obs| {
                let tripped_at = tripped_ref.load(Ordering::Acquire);
                obs.freshness.last_tick_attempt_ns = Some(ts);
                let mut cpu_valid = false;
                let mut gpu_valid = false;
                let mut max_valid_temp: f64 = 0.0;

                if let Some(t) = sample.cpu_temp_c {
                    if is_valid_temperature_c(t) {
                        obs.cpu_temp_c = Observation::verified(t, ts, "telemetry_p4", 0);
                        cpu_valid = true;
                        max_valid_temp = max_valid_temp.max(t);
                    } else {
                        obs.cpu_temp_c = Observation::Unavailable;
                    }
                }
                if let Some(t) = sample.gpu_temp_c {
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
                if temp_ok {
                    let omitted_unavailable = (sample.cpu_temp_c.is_none()
                        && cpu_seen
                        && matches!(obs.cpu_temp_c, Observation::Unavailable))
                        || (sample.gpu_temp_c.is_none()
                            && gpu_seen
                            && matches!(obs.gpu_temp_c, Observation::Unavailable));
                    if !omitted_unavailable {
                        obs.freshness.last_valid_temperature_ns = Some(ts);
                    }
                    obs.freshness.last_device_contact_ns = Some(ts);
                    // Exit SensorInvalid only on a sample strictly at/after the watchdog trip with
                    // temp < 80 °C AND no previously observed omitted sensor Unavailable/Stale/pre-trip/>= 80 °C.
                    let obs_unsafe = |o: &Observation<f64>| match o {
                        Observation::Verified {
                            value,
                            measured_at_ns,
                            ..
                        } => *value >= SENSOR_RECOVERY_MAX_TEMP_C || *measured_at_ns < tripped_at,
                        Observation::UnverifiedWriteThrough {
                            value,
                            written_at_ns,
                            ..
                        } => *value >= SENSOR_RECOVERY_MAX_TEMP_C || *written_at_ns < tripped_at,
                        Observation::Unavailable
                        | Observation::Stale { .. }
                        | Observation::Unknown
                        | Observation::Unsupported => true,
                    };
                    let omitted_sensor_unsafe = (sample.cpu_temp_c.is_none()
                        && cpu_seen
                        && obs_unsafe(&obs.cpu_temp_c))
                        || (sample.gpu_temp_c.is_none() && gpu_seen && obs_unsafe(&obs.gpu_temp_c));
                    if obs.thermal_safety == ThermalSafetyState::SensorInvalid
                        && ts >= tripped_at
                        && max_valid_temp < SENSOR_RECOVERY_MAX_TEMP_C
                        && !omitted_sensor_unsafe
                    {
                        obs.thermal_safety = ThermalSafetyState::Normal;
                    }
                }
                if let Some(w) = sample.cpu_power_draw_w {
                    if w.is_finite() && w >= 0.0 {
                        obs.cpu_power_draw_w = Observation::verified(w, ts, "telemetry_p4", 0);
                    } else {
                        obs.cpu_power_draw_w = Observation::Unavailable;
                    }
                }
                if let Some(w) = sample.gpu_power_draw_w {
                    if w.is_finite() && w >= 0.0 {
                        obs.gpu_power_draw_w = Observation::verified(w, ts, "telemetry_p4", 0);
                    } else {
                        obs.gpu_power_draw_w = Observation::Unavailable;
                    }
                }
                if !sample.fan_rpms.is_empty() {
                    obs.fan_rpms = sample.fan_rpms;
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
        let expired = now_awake_ns.saturating_sub(last_ref) > SENSOR_WATCHDOG_TIMEOUT_NS;
        if !expired {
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
            if now_awake_ns.saturating_sub(cur_ref) > SENSOR_WATCHDOG_TIMEOUT_NS
                && !matches!(
                    st.observed.thermal_safety,
                    ThermalSafetyState::SensorInvalid | ThermalSafetyState::Emergency
                )
            {
                st.observed.thermal_safety = ThermalSafetyState::SensorInvalid;
                self.watchdog_tripped_at_ns
                    .fetch_max(now_awake_ns, Ordering::AcqRel);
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

/// 2. `LightingController` — splits EC power-gate (`HardwareDomain::Ec`) from USB HID I/O
///    (`HardwareDomain::HidLighting`) and enforces the 64-profile quota (`M16 §1.1`, `§1.4`).
pub struct LightingController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    seq_lock: Mutex<()>,
    saved_keyboard_states: Mutex<Option<String>>,
    custom_profiles: Mutex<BTreeMap<String, String>>,
}

impl LightingController {
    /// Maximum custom keyboard profiles retained (`M16 §4.3`).
    pub const MAX_CUSTOM_PROFILES: usize = 64;

    /// Creates a new `LightingController`.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
            seq_lock: Mutex::new(()),
            saved_keyboard_states: Mutex::new(None),
            custom_profiles: Mutex::new(BTreeMap::new()),
        }
    }

    /// Saves or updates a custom keyboard profile, enforcing `MAX_CUSTOM_PROFILES = 64`.
    pub fn save_custom_profile(&self, id: String, json: String) -> Result<(), String> {
        if id.is_empty() || id.len() > 256 {
            return Err("custom keyboard profile id must be 1..=256 bytes".to_string());
        }
        if json.len() > ucc_contracts::MAX_ACTION_REQUEST_BYTES {
            return Err(format!(
                "custom keyboard profile json exceeds {} bytes",
                ucc_contracts::MAX_ACTION_REQUEST_BYTES
            ));
        }
        let mut map = self
            .custom_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&id) && map.len() >= Self::MAX_CUSTOM_PROFILES {
            return Err(format!(
                "keyboard custom profile quota exceeded (max={})",
                Self::MAX_CUSTOM_PROFILES
            ));
        }
        map.insert(id, json);
        Ok(())
    }

    /// Executes a split lightbar update: EC power gate on `EcExecutor`, then HID write on
    /// `HidExecutor` (never holding `EcExecutor` during HID I/O; `M16 §1.4`).
    pub fn apply_lightbar<FE, FH>(
        &self,
        now_awake_ns: u64,
        ec_power_on: FE,
        hid_write: FH,
    ) -> Result<u64, String>
    where
        FE: FnOnce() -> Result<(), String> + Send + 'static,
        FH: FnOnce() -> Result<(), String> + Send + 'static,
    {
        let _seq = self.seq_lock.lock().unwrap_or_else(|e| e.into_inner());
        let ec_res = self
            .arbiter
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                Some("lightbar_ec_power".to_string()),
                Duration::from_millis(500),
                move |_| ec_power_on(),
            )
            .map_err(|e| {
                self.mark_lighting_arbiter_error(HardwareDomain::Ec, &e);
                e.to_string()
            })?;
        if let Err(err) = ec_res {
            self.mark_lighting_failed();
            return Err(err);
        }

        let hid_res = self
            .arbiter
            .execute_sync(
                HardwareDomain::HidLighting,
                ArbiterPriority::P2Interactive,
                Some("lightbar_hid".to_string()),
                Duration::from_millis(500),
                move |_| hid_write(),
            )
            .map_err(|e| {
                self.mark_lighting_arbiter_error(HardwareDomain::HidLighting, &e);
                e.to_string()
            })?;
        if let Err(err) = hid_res {
            self.mark_lighting_failed();
            return Err(err);
        }

        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.revisions.lighting_gen = st.desired.revisions.lighting_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
            st.applied.lighting_status = AppliedDomainStatus::Applied;
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
        });
        Ok(rev)
    }

    fn mark_lighting_failed(&self) {
        self.state_store.commit_transition(|st| {
            st.applied.lighting_status = AppliedDomainStatus::Failed;
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
    }

    fn mark_lighting_arbiter_error(&self, domain: HardwareDomain, err: &ArbiterError) {
        if let Some(health) = arbiter_error_domain_health(&self.arbiter, domain, err) {
            self.state_store.commit_transition(|st| {
                st.applied.lighting_status = AppliedDomainStatus::Failed;
                st.observed
                    .set_domain_health_preserving_poison(domain.as_str(), health);
                *st.transition_status = TransitionStatus::PartialDegraded;
            });
        }
    }

    /// Handles `LidStateChanged` event: saves keyboard state on lid close and returns saved state on open.
    pub fn on_lid_state_changed(
        &self,
        closed: bool,
        snapshot_state: Option<String>,
    ) -> Option<String> {
        let mut guard = self
            .saved_keyboard_states
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if closed {
            if guard.is_none() {
                if let Some(s) = snapshot_state {
                    *guard = Some(s);
                }
            }
            None
        } else {
            guard.take()
        }
    }
}

/// 3. `CpuDomainController` — manages CPU frequency/governor/EPP/online-cores on `SysfsCpu`.
pub struct CpuDomainController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    hw_seq: Arc<AtomicU64>,
    committed_seq: AtomicU64,
}

impl CpuDomainController {
    /// Creates a new `CpuDomainController`.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
            hw_seq: Arc::new(AtomicU64::new(0)),
            committed_seq: AtomicU64::new(0),
        }
    }

    /// Applies a CPU policy closure on `HardwareDomain::SysfsCpu` and propagates any I/O error.
    pub fn apply_cpu_policy<F>(&self, now_awake_ns: u64, op: F) -> Result<u64, String>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        let seq_counter = Arc::clone(&self.hw_seq);
        let res = self.arbiter.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            Some("cpu_policy".to_string()),
            Duration::from_millis(500),
            move |_| {
                let out = op();
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                (seq, out)
            },
        );
        match res {
            Ok((seq, Ok(()))) => Ok(commit_sequenced(
                &self.state_store,
                &self.committed_seq,
                seq,
                |st| {
                    st.desired.revisions.cpu_overlay_rev =
                        st.desired.revisions.cpu_overlay_rev.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
                    st.applied.cpu_status = AppliedDomainStatus::Applied;
                    st.observed
                        .set_domain_health_preserving_poison("sysfs_cpu", HardwareHealth::Healthy);
                    st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
                },
            )),
            Ok((seq, Err(err))) => {
                commit_sequenced(&self.state_store, &self.committed_seq, seq, |st| {
                    st.applied.cpu_status = AppliedDomainStatus::Failed;
                    st.observed
                        .set_domain_health_preserving_poison("sysfs_cpu", HardwareHealth::Degraded);
                    *st.transition_status = TransitionStatus::PartialDegraded;
                });
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) =
                    arbiter_error_domain_health(&self.arbiter, HardwareDomain::SysfsCpu, &arb_err)
                {
                    self.state_store.commit_transition(|st| {
                        st.applied.cpu_status = AppliedDomainStatus::Failed;
                        st.observed
                            .set_domain_health_preserving_poison("sysfs_cpu", health);
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    });
                }
                Err(arb_err.to_string())
            }
        }
    }
}

/// 4. `DisplayDeviceController` — manages display brightness, webcam, Fn-lock, and lid state.
pub struct DisplayDeviceController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    hw_seq: Arc<AtomicU64>,
    committed_seq: AtomicU64,
}

impl DisplayDeviceController {
    /// Creates a new `DisplayDeviceController`.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
            hw_seq: Arc::new(AtomicU64::new(0)),
            committed_seq: AtomicU64::new(0),
        }
    }

    /// Sets display brightness (`0..=100`, rejecting `> 100`) on `SysfsDevice` with write-through.
    pub fn set_brightness<F>(
        &self,
        percent: u8,
        now_awake_ns: u64,
        hw_write: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(u8) -> Result<(), String> + Send + 'static,
    {
        if percent > 100 {
            return Err(format!("display brightness percent={percent} exceeds 100"));
        }
        let seq_counter = Arc::clone(&self.hw_seq);
        let res = self.arbiter.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            Some("display_brightness".to_string()),
            Duration::from_millis(500),
            move |_| {
                let out = hw_write(percent);
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                (seq, out)
            },
        );
        match res {
            Ok((seq, Ok(()))) => Ok(commit_sequenced(
                &self.state_store,
                &self.committed_seq,
                seq,
                |st| {
                    st.desired.display_brightness_overlay = Some(percent);
                    st.desired.revisions.display_gen =
                        st.desired.revisions.display_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
                    st.applied.display_status = AppliedDomainStatus::Applied;
                    st.observed.ec_live.display_brightness = Observation::write_through(
                        percent,
                        now_awake_ns,
                        "write_through",
                        st.desired.revisions.display_gen,
                    );
                    st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
                },
            )),
            Ok((seq, Err(err))) => {
                commit_sequenced(&self.state_store, &self.committed_seq, seq, |st| {
                    st.applied.display_status = AppliedDomainStatus::Failed;
                });
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) = arbiter_error_domain_health(
                    &self.arbiter,
                    HardwareDomain::SysfsDevice,
                    &arb_err,
                ) {
                    self.state_store.commit_transition(|st| {
                        st.applied.display_status = AppliedDomainStatus::Failed;
                        st.observed
                            .set_domain_health_preserving_poison("sysfs_device", health);
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    });
                }
                Err(arb_err.to_string())
            }
        }
    }

    /// Updates observed lid state.
    pub fn set_lid_closed(&self, closed: bool) -> u64 {
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.observed.lid_closed = closed;
        });
        rev
    }
}

/// 5. `CoolingController` — manages EC fans and BLE water cooler with `V12` ban and Safety Plane guard.
pub struct CoolingController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
}

impl CoolingController {
    /// Creates a new `CoolingController`.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
        }
    }

    /// Sets manual water cooler pump voltage code, enforcing the `V12` ban (`code == 1`) AND
    /// blocking manual overrides while `ThermalSafetyState::{Emergency, SensorInvalid}` is active.
    pub fn set_water_cooler_pump_voltage<F>(
        &self,
        voltage_code: i32,
        now_awake_ns: u64,
        hw_write: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(i32) -> Result<(), String> + Send + 'static,
    {
        validate_pump_voltage_code(voltage_code)?;
        let safety = self.state_store.load().observed.thermal_safety;
        if matches!(
            safety,
            ThermalSafetyState::Emergency | ThermalSafetyState::SensorInvalid
        ) {
            return Err(format!(
                "manual pump voltage blocked by Safety Plane (thermal_safety={})",
                safety.as_str()
            ));
        }

        let ss = Arc::clone(&self.state_store);
        self.arbiter
            .execute_sync(
                HardwareDomain::BleCooler,
                ArbiterPriority::P2Interactive,
                Some("ble_pump_voltage".to_string()),
                Duration::from_millis(500),
                move |token| {
                    if token.is_cancelled() {
                        return Err("manual pump voltage cancelled by P0 fence".to_string());
                    }
                    let live_safety = ss.load().observed.thermal_safety;
                    if matches!(
                        live_safety,
                        ThermalSafetyState::Emergency | ThermalSafetyState::SensorInvalid
                    ) {
                        return Err(format!(
                            "manual pump voltage blocked by Safety Plane (thermal_safety={})",
                            live_safety.as_str()
                        ));
                    }
                    hw_write(voltage_code)
                },
            )
            .map_err(|e| {
                mirror_arbiter_domain_error(
                    &self.arbiter,
                    &self.state_store,
                    HardwareDomain::BleCooler,
                    &e,
                );
                e.to_string()
            })??;
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.revisions.cooling_gen = st.desired.revisions.cooling_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
        });
        Ok(rev)
    }
}

/// 6. `PowerThermalController` — manages ODM/TDP, TCC, GPU cTGP/DynamicBoost, and charging limits.
pub struct PowerThermalController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    hw_seq: Arc<AtomicU64>,
    committed_seq: AtomicU64,
}

impl PowerThermalController {
    /// Creates a new `PowerThermalController`.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
            hw_seq: Arc::new(AtomicU64::new(0)),
            committed_seq: AtomicU64::new(0),
        }
    }

    /// Sets battery charge thresholds (`start in 20..=95`, `end in 20..=100`, `start < end`) on `Ec`.
    pub fn set_charge_thresholds<F>(
        &self,
        start_percent: u8,
        end_percent: u8,
        now_awake_ns: u64,
        hw_write: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(u8, u8) -> Result<(), String> + Send + 'static,
    {
        if !(20..=95).contains(&start_percent)
            || !(20..=100).contains(&end_percent)
            || start_percent >= end_percent
        {
            return Err(format!(
                "invalid charge thresholds start={start_percent} (20..=95) end={end_percent} (20..=100)"
            ));
        }
        let seq_counter = Arc::clone(&self.hw_seq);
        let res = self.arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            Some("charge_thresholds".to_string()),
            Duration::from_millis(500),
            move |_| {
                let out = hw_write(start_percent, end_percent);
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                (seq, out)
            },
        );
        match res {
            Ok((seq, Ok(()))) => Ok(commit_sequenced(
                &self.state_store,
                &self.committed_seq,
                seq,
                |st| {
                    st.desired.revisions.charging_gen =
                        st.desired.revisions.charging_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
                    st.applied.charging_status = AppliedDomainStatus::Applied;
                    st.observed.ec_live.charge_thresholds = Observation::write_through(
                        (start_percent, end_percent),
                        now_awake_ns,
                        "write_through",
                        st.desired.revisions.charging_gen,
                    );
                    st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
                },
            )),
            Ok((seq, Err(err))) => {
                commit_sequenced(&self.state_store, &self.committed_seq, seq, |st| {
                    st.applied.charging_status = AppliedDomainStatus::Failed;
                });
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) =
                    arbiter_error_domain_health(&self.arbiter, HardwareDomain::Ec, &arb_err)
                {
                    self.state_store.commit_transition(|st| {
                        st.applied.charging_status = AppliedDomainStatus::Failed;
                        st.observed
                            .set_domain_health_preserving_poison("ec", health);
                        *st.transition_status = TransitionStatus::PartialDegraded;
                    });
                }
                Err(arb_err.to_string())
            }
        }
    }
}

fn arbiter_error_domain_health(
    arbiter: &HardwareArbiter,
    domain: HardwareDomain,
    err: &ArbiterError,
) -> Option<HardwareHealth> {
    match err {
        ArbiterError::DomainPoisoned { .. } => Some(HardwareHealth::Poisoned),
        ArbiterError::TimedOut { .. } => Some(match arbiter.domain_health(domain) {
            HardwareHealth::Poisoned => HardwareHealth::Poisoned,
            _ => HardwareHealth::Degraded,
        }),
        ArbiterError::TaskPanicked { .. } => Some(HardwareHealth::Degraded),
        _ => None,
    }
}

fn mirror_arbiter_domain_error(
    arbiter: &HardwareArbiter,
    state_store: &StateStore,
    domain: HardwareDomain,
    err: &ArbiterError,
) {
    if let Some(health) = arbiter_error_domain_health(arbiter, domain, err) {
        state_store.commit_transition(|st| {
            st.observed
                .set_domain_health_preserving_poison(domain.as_str(), health);
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
    }
}

fn commit_sequenced<F>(
    state_store: &StateStore,
    committed_seq: &AtomicU64,
    seq: u64,
    mutate: F,
) -> u64
where
    F: FnOnce(&mut crate::state::StateTransition<'_>),
{
    match state_store.try_commit_transition_result(None, |st| {
        if seq <= committed_seq.load(Ordering::Acquire) {
            return Err(());
        }
        mutate(st);
        committed_seq.store(seq, Ordering::Release);
        Ok(())
    }) {
        Ok((rev, _, ())) => rev,
        Err(_) => state_store.load().published_revision,
    }
}
