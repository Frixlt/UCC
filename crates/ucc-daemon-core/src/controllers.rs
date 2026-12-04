// SPDX-License-Identifier: GPL-3.0-or-later
//! Six acyclic leaf domain controllers (`TelemetryStore`, `LightingController`,
//! `CpuDomainController`, `DisplayDeviceController`, `CoolingController`,
//! `PowerThermalController`) and dynamic `CapabilityRegistry` (`M16 §1.1`, §2.3, §5.3).
//!
//! Leaf controllers never invoke each other; all hardware writes execute through
//! `HardwareArbiter` and publish immutable read-your-writes snapshots into `StateStore`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use ucc_contracts::{
    validate_pump_voltage_code, CapabilityAvailability, CapabilityDescriptor, CapabilitySnapshot,
};

use crate::arbiter::{ArbiterError, ArbiterPriority, HardwareArbiter, HardwareDomain};
use crate::state::{
    AppliedDomainStatus, HardwareHealth, Observation, StateStore, TelemetryPatchOutcome,
    ThermalSafetyState,
};

/// Sensor validity watchdog timeout (`3 s` without a valid `1..=150 °C` reading; `M16 §1.4`).
pub const SENSOR_WATCHDOG_TIMEOUT_NS: u64 = 3_000_000_000;

/// Valid physical temperature reading range (`1..=150 °C`, `M16 §1.3`).
#[must_use]
pub fn is_valid_temperature_c(temp_c: f64) -> bool {
    temp_c.is_finite() && (1.0..=150.0).contains(&temp_c)
}

/// Dynamic versioned `CapabilityRegistry` backed by `ArcSwap<CapabilitySnapshot>` (`M16 §2.3`).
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
    /// Creates a new `CapabilityRegistry`.
    #[must_use]
    pub fn new(initial: CapabilitySnapshot) -> Self {
        Self {
            inner: ArcSwap::from_pointee(initial),
            writer_lock: Mutex::new(()),
        }
    }

    /// O(1) lock-free read of the current `CapabilitySnapshot`.
    #[must_use]
    pub fn snapshot(&self) -> Arc<CapabilitySnapshot> {
        self.inner.load_full()
    }

    /// Inserts or updates a `CapabilityDescriptor` and bumps `generation`.
    pub fn upsert(&self, descriptor: CapabilityDescriptor) -> u64 {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.inner.load_full();
        let mut entries = cur.entries.clone();
        entries.insert(descriptor.id.as_str().to_string(), descriptor);
        let next_gen = cur.generation.saturating_add(1);
        self.inner.store(Arc::new(CapabilitySnapshot {
            contract_version: cur.contract_version,
            generation: next_gen,
            entries,
        }));
        next_gen
    }

    /// Marks an existing capability as `Degraded { reason }`.
    pub fn mark_degraded(&self, id: &str, reason: impl Into<String>) -> Option<u64> {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.inner.load_full();
        let mut entries = cur.entries.clone();
        let desc = entries.get_mut(id)?;
        desc.availability = CapabilityAvailability::Degraded {
            reason: reason.into(),
        };
        let next_gen = cur.generation.saturating_add(1);
        self.inner.store(Arc::new(CapabilitySnapshot {
            contract_version: cur.contract_version,
            generation: next_gen,
            entries,
        }));
        Some(next_gen)
    }
}

/// Controller 7: `TelemetryStore` — P4 background telemetry publisher + sensor watchdog.
pub struct TelemetryStore {
    state_store: Arc<StateStore>,
}

/// Single telemetry poll payload fed into `TelemetryStore`.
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
    #[must_use]
    pub fn new(state_store: Arc<StateStore>) -> Self {
        Self { state_store }
    }

    /// Publishes a P4 telemetry sample while enforcing stale-commit protection and
    /// updating `last_valid_temperature_ns` only when a finite `1..=150 °C` reading arrives.
    pub fn publish_sample(&self, sample: TelemetrySampleInput) -> TelemetryPatchOutcome {
        let ts = sample.sample_started_at_ns;
        self.state_store.patch_observed(
            ts,
            sample.sampled_committed_gen,
            sample.cancelled,
            |obs| {
                obs.freshness.last_tick_attempt_ns = Some(ts);
                let mut saw_valid_temp = false;
                if let Some(t) = sample.cpu_temp_c {
                    if is_valid_temperature_c(t) {
                        obs.cpu_temp_c = Observation::verified(t, ts, "telemetry_p4", 0);
                        saw_valid_temp = true;
                    }
                }
                if let Some(t) = sample.gpu_temp_c {
                    if is_valid_temperature_c(t) {
                        obs.gpu_temp_c = Observation::verified(t, ts, "telemetry_p4", 0);
                        saw_valid_temp = true;
                    }
                }
                if saw_valid_temp {
                    obs.freshness.last_valid_temperature_ns = Some(ts);
                    obs.freshness.last_device_contact_ns = Some(ts);
                }
                if let Some(w) = sample.cpu_power_draw_w {
                    if w.is_finite() && w >= 0.0 {
                        obs.cpu_power_draw_w = Observation::verified(w, ts, "telemetry_p4", 0);
                    }
                }
                if let Some(w) = sample.gpu_power_draw_w {
                    if w.is_finite() && w >= 0.0 {
                        obs.gpu_power_draw_w = Observation::verified(w, ts, "telemetry_p4", 0);
                    }
                }
                if !sample.fan_rpms.is_empty() {
                    obs.fan_rpms = sample.fan_rpms;
                }
            },
            |obs| {
                if let Some(pl1) = sample.pl1_w {
                    obs.ec_live.pl1_w = Observation::verified(
                        pl1,
                        ts,
                        "telemetry_p4",
                        sample.sampled_committed_gen,
                    );
                }
            },
        )
    }

    /// Evaluates the 3-second sensor-validity watchdog (`M16 §1.4`).
    pub fn evaluate_sensor_watchdog(&self, now_awake_ns: u64) -> ThermalSafetyState {
        let snap = self.state_store.snapshot();
        let expired = match snap.observed.freshness.last_valid_temperature_ns {
            None => true,
            Some(last) => now_awake_ns.saturating_sub(last) > SENSOR_WATCHDOG_TIMEOUT_NS,
        };
        if expired {
            self.state_store.commit_transition(|st| {
                st.observed.thermal_safety = ThermalSafetyState::SensorInvalid;
            });
            ThermalSafetyState::SensorInvalid
        } else {
            snap.observed.thermal_safety
        }
    }
}

/// Controller 6: `LightingController` — HID keyboard/lightbar with separate short EC power hooks
/// (never holds `EcExecutor` across USB HID I/O; `M16 §1.1`, §1.4).
pub struct LightingController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    saved_keyboard_states: Mutex<Option<String>>,
    custom_profiles: Mutex<BTreeMap<String, String>>,
}

impl LightingController {
    /// Maximum number of custom keyboard profiles (`M16 §1.1`).
    pub const MAX_CUSTOM_PROFILES: usize = 64;

    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
            saved_keyboard_states: Mutex::new(None),
            custom_profiles: Mutex::new(BTreeMap::new()),
        }
    }

    /// Saves a custom keyboard profile up to the 64-profile quota.
    pub fn save_custom_profile(&self, id: String, json: String) -> Result<(), String> {
        let mut map = self
            .custom_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&id) && map.len() >= Self::MAX_CUSTOM_PROFILES {
            return Err(format!(
                "custom keyboard profile limit ({}) exceeded",
                Self::MAX_CUSTOM_PROFILES
            ));
        }
        map.insert(id, json);
        Ok(())
    }

    /// Applies lightbar settings with split EC-before-HID and HID-only domain steps (`M16 §1.4`).
    pub fn apply_lightbar<FE, FH>(
        &self,
        now_awake_ns: u64,
        ec_power_on: FE,
        hid_write: FH,
    ) -> Result<u64, ArbiterError>
    where
        FE: FnOnce() + Send + 'static,
        FH: FnOnce() + Send + 'static,
    {
        self.arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            Some("lightbar_ec_power".to_string()),
            Duration::from_millis(500),
            move |_| ec_power_on(),
        )?;
        self.arbiter.execute_sync(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            Some("lightbar_hid".to_string()),
            Duration::from_millis(500),
            move |_| hid_write(),
        )?;
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.revisions.lighting_gen = st.desired.revisions.lighting_gen.saturating_add(1);
            st.applied.lighting_status = AppliedDomainStatus::Applied;
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
        });
        Ok(rev)
    }

    /// Handles `LidStateChanged` independently without calling `DisplayDeviceController`.
    pub fn on_lid_state_changed(&self, closed: bool, snapshot_state: Option<String>) {
        let mut saved = self
            .saved_keyboard_states
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if closed {
            *saved = snapshot_state;
        } else {
            let _ = saved.take();
        }
    }
}

/// Controller 4: `CpuDomainController` — CPU sysfs governor/frequency/online-cores domain.
pub struct CpuDomainController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
}

impl CpuDomainController {
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
        }
    }

    /// Executes a CPU sysfs write on `HardwareDomain::SysfsCpu` and bumps `cpu_overlay_rev`.
    pub fn apply_cpu_policy<F>(&self, now_awake_ns: u64, op: F) -> Result<u64, ArbiterError>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        let res = self.arbiter.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            Some("cpu_policy".to_string()),
            Duration::from_millis(500),
            move |_| op(),
        )?;
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.revisions.cpu_overlay_rev =
                st.desired.revisions.cpu_overlay_rev.saturating_add(1);
            st.applied.cpu_status = if res.is_ok() {
                AppliedDomainStatus::Applied
            } else {
                AppliedDomainStatus::Failed
            };
            if res.is_ok() {
                st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
            }
        });
        Ok(rev)
    }
}

/// Controller 5: `DisplayDeviceController` — backlight, webcam, Fn-lock, lid state, MUX.
pub struct DisplayDeviceController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
}

impl DisplayDeviceController {
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
        }
    }

    /// Sets display brightness with synchronous write-through to `ObservedState` (`M16 §1.3`).
    pub fn set_brightness<F>(
        &self,
        percent: u8,
        now_awake_ns: u64,
        hw_write: F,
    ) -> Result<u64, ArbiterError>
    where
        F: FnOnce(u8) + Send + 'static,
    {
        let clamped = percent.min(100);
        self.arbiter.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            Some("display_brightness".to_string()),
            Duration::from_millis(500),
            move |_| hw_write(clamped),
        )?;
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.display_brightness_overlay = Some(clamped);
            st.desired.revisions.display_gen = st.desired.revisions.display_gen.saturating_add(1);
            st.applied.display_status = AppliedDomainStatus::Applied;
            st.observed.ec_live.display_brightness = Observation::verified(
                clamped,
                now_awake_ns,
                "write_through",
                st.desired.revisions.display_gen,
            );
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
            st.observed.freshness.last_verified_readback_ns = Some(now_awake_ns);
        });
        Ok(rev)
    }

    /// Publishes lid closed/open state to `ObservedState` (breaks `Display <-> Lighting` cycle).
    pub fn set_lid_closed(&self, closed: bool) -> u64 {
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.observed.lid_closed = closed;
        });
        rev
    }
}

/// Controller 3: `CoolingController` — fans, RamFan, and BLE water-cooler (`M16 §1.1`).
pub struct CoolingController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
}

impl CoolingController {
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
        }
    }

    /// Sets manual water-cooler pump voltage on `HardwareDomain::BleCooler`, rejecting `V12` (`1`).
    pub fn set_water_cooler_pump_voltage<F>(
        &self,
        voltage_code: i32,
        now_awake_ns: u64,
        hw_write: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(i32) + Send + 'static,
    {
        validate_pump_voltage_code(voltage_code)?;
        self.arbiter
            .execute_sync(
                HardwareDomain::BleCooler,
                ArbiterPriority::P2Interactive,
                Some("wc_pump_voltage".to_string()),
                Duration::from_millis(500),
                move |_| hw_write(voltage_code),
            )
            .map_err(|e| e.to_string())?;
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.revisions.cooling_gen = st.desired.revisions.cooling_gen.saturating_add(1);
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
        });
        Ok(rev)
    }
}

/// Controller 2: `PowerThermalController` — TDP/ODM/TCC, battery charging, NVIDIA cTGP/DB.
pub struct PowerThermalController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
}

impl PowerThermalController {
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
        }
    }

    /// Sets charge thresholds with write-through to `Desired`, `Applied`, and `Observed` (`M16 §1.3`).
    pub fn set_charge_thresholds<F>(
        &self,
        start_percent: u8,
        end_percent: u8,
        now_awake_ns: u64,
        hw_write: F,
    ) -> Result<u64, String>
    where
        F: FnOnce(u8, u8) + Send + 'static,
    {
        if !(20..=100).contains(&end_percent) || start_percent >= end_percent {
            return Err(format!(
                "invalid charge thresholds start={start_percent}, end={end_percent}"
            ));
        }
        self.arbiter
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                Some("charge_thresholds".to_string()),
                Duration::from_millis(500),
                move |_| hw_write(start_percent, end_percent),
            )
            .map_err(|e| e.to_string())?;
        let (rev, _) = self.state_store.commit_transition(|st| {
            st.desired.charge_thresholds_overlay = Some((start_percent, end_percent));
            st.desired.revisions.charging_gen = st.desired.revisions.charging_gen.saturating_add(1);
            st.applied.charging_status = AppliedDomainStatus::Applied;
            st.observed.ec_live.charge_thresholds = Observation::verified(
                (start_percent, end_percent),
                now_awake_ns,
                "write_through",
                st.desired.revisions.charging_gen,
            );
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
            st.observed.freshness.last_verified_readback_ns = Some(now_awake_ns);
            st.observed
                .domain_health
                .insert("ec".to_string(), HardwareHealth::Healthy);
        });
        Ok(rev)
    }
}
