// SPDX-License-Identifier: GPL-3.0-or-later
//! Leaf domain controllers (`LightingController`, `CpuDomainController`,
//! `DisplayDeviceController`, `CoolingController`, `PowerThermalController`)
//! (`M16.CORE`, `M16 §1.1`, `§1.3`, `§1.4`, `§2.3`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ucc_contracts::validate_pump_voltage_code;

use crate::arbiter::{ArbiterError, ArbiterPriority, HardwareArbiter, HardwareDomain};
use crate::state::{
    AppliedDomainStatus, HardwareHealth, Observation, StateStore, ThermalSafetyState,
    TransitionStatus,
};
pub use crate::telemetry::{
    is_valid_temperature_c, CapabilityRegistry, TelemetrySampleInput, TelemetryStore,
    SENSOR_RECOVERY_MAX_TEMP_C, SENSOR_WATCHDOG_TIMEOUT_NS,
};

/// 2. `LightingController` — splits EC power-gate (`HardwareDomain::Ec`) from USB HID I/O
///    (`HardwareDomain::HidLighting`) and enforces the 64-profile quota (`M16 §1.1`, `§1.4`).
pub struct LightingController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    hw_seq: Arc<AtomicU64>,
    ec_phase_seq: Arc<AtomicU64>,
    committed_seq: AtomicU64,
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
            hw_seq: Arc::new(AtomicU64::new(0)),
            ec_phase_seq: Arc::new(AtomicU64::new(0)),
            committed_seq: AtomicU64::new(0),
            saved_keyboard_states: Mutex::new(None),
            custom_profiles: Mutex::new(BTreeMap::new()),
        }
    }

    /// Returns a saved custom keyboard profile JSON by ID, if present.
    #[must_use]
    pub fn custom_profile(&self, id: &str) -> Option<String> {
        self.custom_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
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

    /// Split lightbar update: EC power gate on `Ec`, then HID write on `HidLighting` (`M16 §1.4`).
    pub fn apply_lightbar<
        FE: FnOnce() -> Result<(), String> + Send + 'static,
        FH: FnOnce() -> Result<(), String> + Send + 'static,
    >(
        &self,
        now_awake_ns: u64,
        ec_power_on: FE,
        hid_write: FH,
    ) -> Result<u64, String> {
        if self.arbiter.domain_health(HardwareDomain::HidLighting) == HardwareHealth::Poisoned {
            return Err(ArbiterError::DomainPoisoned {
                domain: HardwareDomain::HidLighting.as_str(),
            }
            .to_string());
        }
        let pre_seq = self.hw_seq.load(Ordering::Acquire);
        let ec_seq_counter = Arc::clone(&self.hw_seq);
        let ec_phase_counter = Arc::clone(&self.ec_phase_seq);
        let ec_task_seq = Arc::new(AtomicU64::new(0));
        let ec_task_seq_w = Arc::clone(&ec_task_seq);
        let (ec_seq, ec_phase, ec_res) = self
            .arbiter
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                Some("lightbar_ec_power".to_string()),
                Duration::from_millis(500),
                move |_| {
                    let seq = ec_seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                    ec_task_seq_w.store(seq, Ordering::Release);
                    let phase = ec_phase_counter.fetch_add(1, Ordering::AcqRel) + 1;
                    (seq, phase, ec_power_on())
                },
            )
            .map_err(|e| {
                self.mark_lighting_arbiter_error(HardwareDomain::Ec, pre_seq, &ec_task_seq, &e);
                e.to_string()
            })?;
        if let Err(err) = ec_res {
            self.mark_lighting_failed(HardwareDomain::Ec, ec_seq);
            return Err(err);
        }

        let hid_pre_seq = self.hw_seq.load(Ordering::Acquire);
        let hid_seq_counter = Arc::clone(&self.hw_seq);
        let hid_task_seq = Arc::new(AtomicU64::new(0));
        let hid_task_seq_w = Arc::clone(&hid_task_seq);
        let ec_phase_check = Arc::clone(&self.ec_phase_seq);
        let (hid_seq, hid_res) =
            self.arbiter
                .execute_sync(
                    HardwareDomain::HidLighting,
                    ArbiterPriority::P2Interactive,
                    Some("lightbar_hid".to_string()),
                    Duration::from_millis(500),
                    move |_| {
                        let seq = hid_seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                        hid_task_seq_w.store(seq, Ordering::Release);
                        if ec_phase_check.load(Ordering::Acquire) != ec_phase {
                            return (
                                seq,
                                Err("stale lightbar HID phase superseded by newer EC phase"
                                    .to_string()),
                            );
                        }
                        (seq, hid_write())
                    },
                )
                .map_err(|e| {
                    self.mark_lighting_arbiter_error(
                        HardwareDomain::HidLighting,
                        hid_pre_seq,
                        &hid_task_seq,
                        &e,
                    );
                    e.to_string()
                })?;
        if let Err(err) = hid_res {
            if self.ec_phase_seq.load(Ordering::Acquire) == ec_phase {
                self.mark_lighting_failed(HardwareDomain::HidLighting, hid_seq);
            }
            return Err(err);
        }

        if self.ec_phase_seq.load(Ordering::Acquire) != ec_phase {
            return Err("stale lightbar HID phase superseded by newer EC phase".to_string());
        }
        let ec_healthy = self.arbiter.domain_health(HardwareDomain::Ec) == HardwareHealth::Healthy;
        let rev = commit_sequenced(&self.state_store, &self.committed_seq, hid_seq, |st| {
            st.desired.revisions.lighting_gen = st.desired.revisions.lighting_gen.saturating_add(1);
            st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
            st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
            st.applied.lighting_status = AppliedDomainStatus::Applied;
            if ec_healthy {
                st.observed
                    .set_domain_health_preserving_poison("ec", HardwareHealth::Healthy);
            }
            st.observed
                .set_domain_health_preserving_poison("hid_lighting", HardwareHealth::Healthy);
            st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
        });
        Ok(rev)
    }

    fn mark_lighting_failed(&self, domain: HardwareDomain, seq: u64) {
        commit_sequenced(&self.state_store, &self.committed_seq, seq, |st| {
            st.applied.lighting_status = AppliedDomainStatus::Failed;
            st.observed
                .set_domain_health_preserving_poison(domain.as_str(), HardwareHealth::Degraded);
            degrade_transition_status(st.transition_status);
        });
    }

    fn mark_lighting_arbiter_error(
        &self,
        domain: HardwareDomain,
        pre_seq: u64,
        task_seq: &AtomicU64,
        err: &ArbiterError,
    ) {
        if let Some(health) = arbiter_error_domain_health(&self.arbiter, domain, err) {
            commit_arbiter_error(
                &self.arbiter,
                &self.state_store,
                &self.hw_seq,
                &self.committed_seq,
                pre_seq,
                task_seq,
                domain,
                health,
                |st| st.applied.lighting_status = AppliedDomainStatus::Failed,
            );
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
        let pre_seq = self.hw_seq.load(Ordering::Acquire);
        let seq_counter = Arc::clone(&self.hw_seq);
        let task_seq = Arc::new(AtomicU64::new(0));
        let task_seq_w = Arc::clone(&task_seq);
        let res = self.arbiter.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            Some("cpu_policy".to_string()),
            Duration::from_millis(500),
            move |_| {
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                task_seq_w.store(seq, Ordering::Release);
                let out = op();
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
                    degrade_transition_status(st.transition_status);
                });
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) =
                    arbiter_error_domain_health(&self.arbiter, HardwareDomain::SysfsCpu, &arb_err)
                {
                    commit_arbiter_error(
                        &self.arbiter,
                        &self.state_store,
                        &self.hw_seq,
                        &self.committed_seq,
                        pre_seq,
                        &task_seq,
                        HardwareDomain::SysfsCpu,
                        health,
                        |st| st.applied.cpu_status = AppliedDomainStatus::Failed,
                    );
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
        let pre_seq = self.hw_seq.load(Ordering::Acquire);
        let seq_counter = Arc::clone(&self.hw_seq);
        let task_seq = Arc::new(AtomicU64::new(0));
        let task_seq_w = Arc::clone(&task_seq);
        let res = self.arbiter.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            Some("display_brightness".to_string()),
            Duration::from_millis(500),
            move |_| {
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                task_seq_w.store(seq, Ordering::Release);
                let out = hw_write(percent);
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
                    st.observed.set_domain_health_preserving_poison(
                        "sysfs_device",
                        HardwareHealth::Healthy,
                    );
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
                    st.observed.set_domain_health_preserving_poison(
                        "sysfs_device",
                        HardwareHealth::Degraded,
                    );
                    degrade_transition_status(st.transition_status);
                });
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) = arbiter_error_domain_health(
                    &self.arbiter,
                    HardwareDomain::SysfsDevice,
                    &arb_err,
                ) {
                    commit_arbiter_error(
                        &self.arbiter,
                        &self.state_store,
                        &self.hw_seq,
                        &self.committed_seq,
                        pre_seq,
                        &task_seq,
                        HardwareDomain::SysfsDevice,
                        health,
                        |st| st.applied.display_status = AppliedDomainStatus::Failed,
                    );
                }
                Err(arb_err.to_string())
            }
        }
    }

    /// Updates observed lid state (lock-free no-op when unchanged).
    pub fn set_lid_closed(&self, closed: bool) -> u64 {
        let snap = self.state_store.load();
        if snap.observed.lid_closed == closed {
            return snap.published_revision;
        }
        drop(snap);
        match self.state_store.try_commit_transition_result(None, |st| {
            if st.observed.lid_closed == closed {
                return Err(());
            }
            st.observed.lid_closed = closed;
            Ok(())
        }) {
            Ok((rev, _, ())) => rev,
            Err(_) => self.state_store.load().published_revision,
        }
    }
}

/// 5. `CoolingController` — manages EC fans and BLE water cooler with `V12` ban and Safety Plane guard.
pub struct CoolingController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    hw_seq: Arc<AtomicU64>,
    committed_seq: AtomicU64,
}

impl CoolingController {
    /// Creates a new `CoolingController`.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self {
            arbiter,
            state_store,
            hw_seq: Arc::new(AtomicU64::new(0)),
            committed_seq: AtomicU64::new(0),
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

        let pre_seq = self.hw_seq.load(Ordering::Acquire);
        let seq_counter = Arc::clone(&self.hw_seq);
        let task_seq = Arc::new(AtomicU64::new(0));
        let task_seq_w = Arc::clone(&task_seq);
        let ss = Arc::clone(&self.state_store);
        let res = self.arbiter.execute_sync(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            Some("ble_pump_voltage".to_string()),
            Duration::from_millis(500),
            move |token| {
                if token.is_cancelled() {
                    return (
                        0,
                        Err("manual pump voltage cancelled by P0 fence".to_string()),
                    );
                }
                let live_safety = ss.load().observed.thermal_safety;
                if matches!(
                    live_safety,
                    ThermalSafetyState::Emergency | ThermalSafetyState::SensorInvalid
                ) {
                    return (
                        0,
                        Err(format!(
                            "manual pump voltage blocked by Safety Plane (thermal_safety={})",
                            live_safety.as_str()
                        )),
                    );
                }
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                task_seq_w.store(seq, Ordering::Release);
                let out = hw_write(voltage_code);
                (seq, out)
            },
        );
        match res {
            Ok((seq, Ok(()))) => Ok(commit_sequenced(
                &self.state_store,
                &self.committed_seq,
                seq,
                |st| {
                    st.desired.revisions.cooling_gen =
                        st.desired.revisions.cooling_gen.saturating_add(1);
                    st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_awake_ns);
                    st.observed
                        .set_domain_health_preserving_poison("ble_cooler", HardwareHealth::Healthy);
                    st.observed.freshness.last_successful_write_ns = Some(now_awake_ns);
                },
            )),
            Ok((seq, Err(err))) => {
                if seq > 0 {
                    commit_sequenced(&self.state_store, &self.committed_seq, seq, |st| {
                        st.observed.set_domain_health_preserving_poison(
                            "ble_cooler",
                            HardwareHealth::Degraded,
                        );
                        degrade_transition_status(st.transition_status);
                    });
                }
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) =
                    arbiter_error_domain_health(&self.arbiter, HardwareDomain::BleCooler, &arb_err)
                {
                    commit_arbiter_error(
                        &self.arbiter,
                        &self.state_store,
                        &self.hw_seq,
                        &self.committed_seq,
                        pre_seq,
                        &task_seq,
                        HardwareDomain::BleCooler,
                        health,
                        |_| {},
                    );
                }
                Err(arb_err.to_string())
            }
        }
    }
}

/// 6. `PowerThermalController` — manages ODM/TDP, TCC, GPU cTGP/DynamicBoost, and charging limits.
pub struct PowerThermalController {
    arbiter: Arc<HardwareArbiter>,
    state_store: Arc<StateStore>,
    hw_seq: Arc<AtomicU64>,
    committed_seq: AtomicU64,
    arbiter_timeout: Duration,
}

impl PowerThermalController {
    /// Minimum arbiter timeout enforced by [`Self::with_timeout`] to prevent immediate
    /// self-poisoning of a healthy `Ec` domain (matching `LifecycleCoordinator::MIN_P0_TIMEOUT`).
    pub const MIN_ARBITER_TIMEOUT: Duration = Duration::from_millis(10);

    /// Creates a new `PowerThermalController` with the default 500 ms arbiter timeout.
    #[must_use]
    pub fn new(arbiter: Arc<HardwareArbiter>, state_store: Arc<StateStore>) -> Self {
        Self::with_timeout(arbiter, state_store, Duration::from_millis(500))
    }

    /// Creates a new `PowerThermalController` with a custom arbiter timeout (clamped to at least
    /// [`Self::MIN_ARBITER_TIMEOUT`]).
    #[must_use]
    pub fn with_timeout(
        arbiter: Arc<HardwareArbiter>,
        state_store: Arc<StateStore>,
        arbiter_timeout: Duration,
    ) -> Self {
        Self {
            arbiter,
            state_store,
            hw_seq: Arc::new(AtomicU64::new(0)),
            committed_seq: AtomicU64::new(0),
            arbiter_timeout: arbiter_timeout.max(Self::MIN_ARBITER_TIMEOUT),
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
                "invalid charge thresholds start={start_percent} (20..=95) end={end_percent} (20..=100), require start < end"
            ));
        }
        let pre_seq = self.hw_seq.load(Ordering::Acquire);
        let seq_counter = Arc::clone(&self.hw_seq);
        let task_seq = Arc::new(AtomicU64::new(0));
        let task_seq_w = Arc::clone(&task_seq);
        let res = self.arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            Some("charge_thresholds".to_string()),
            self.arbiter_timeout,
            move |_| {
                let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                task_seq_w.store(seq, Ordering::Release);
                let out = hw_write(start_percent, end_percent);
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
                    st.observed
                        .set_domain_health_preserving_poison("ec", HardwareHealth::Healthy);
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
                    st.observed
                        .set_domain_health_preserving_poison("ec", HardwareHealth::Degraded);
                    degrade_transition_status(st.transition_status);
                });
                Err(err)
            }
            Err(arb_err) => {
                if let Some(health) =
                    arbiter_error_domain_health(&self.arbiter, HardwareDomain::Ec, &arb_err)
                {
                    commit_arbiter_error(
                        &self.arbiter,
                        &self.state_store,
                        &self.hw_seq,
                        &self.committed_seq,
                        pre_seq,
                        &task_seq,
                        HardwareDomain::Ec,
                        health,
                        |st| st.applied.charging_status = AppliedDomainStatus::Failed,
                    );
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

fn degrade_transition_status(status: &mut TransitionStatus) {
    if matches!(
        *status,
        TransitionStatus::Converged | TransitionStatus::InProgress
    ) {
        *status = TransitionStatus::PartialDegraded;
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_arbiter_error<F>(
    arbiter: &HardwareArbiter,
    state_store: &StateStore,
    hw_seq: &AtomicU64,
    committed_seq: &AtomicU64,
    pre_seq: u64,
    task_seq: &AtomicU64,
    domain: HardwareDomain,
    health: HardwareHealth,
    mark_failed: F,
) where
    F: FnOnce(&mut crate::state::StateTransition<'_>),
{
    let _ = state_store.try_commit_transition_result(None, |st| {
        let ran_seq = task_seq.load(Ordering::Acquire);
        let effective_seq = if ran_seq > 0 { ran_seq } else { pre_seq };
        if health != HardwareHealth::Poisoned
            && (hw_seq.load(Ordering::Acquire) > effective_seq
                || committed_seq.load(Ordering::Acquire) > effective_seq)
        {
            return Err(());
        }
        mark_failed(st);
        st.observed
            .set_domain_health_preserving_poison(domain.as_str(), health);
        if domain == HardwareDomain::Ec && health == HardwareHealth::Poisoned {
            let (own, epoch) = arbiter.ownership_and_epoch();
            st.observed.ownership = own;
            st.observed.arbiter_epoch = st.observed.arbiter_epoch.max(epoch);
        }
        degrade_transition_status(st.transition_status);
        let floor = if health == HardwareHealth::Poisoned {
            u64::MAX
        } else {
            effective_seq
        };
        committed_seq.fetch_max(floor, Ordering::AcqRel);
        Ok(())
    });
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
