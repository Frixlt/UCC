// SPDX-License-Identifier: GPL-3.0-or-later
//! Fan control orchestrator operating strictly against [`PlatformBackend`].

use crate::platform::{PlatformBackend, PlatformError, ThermalPolicyVerdict};
use crate::RealClock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use ucc_core::{FanControlLogic, FanLogicType, FanProfile, TemporaryFanCurves};

/// Initial backoff before retrying manual fan writes after consecutive write failures.
pub const WRITE_FAILSAFE_INITIAL_BACKOFF_MS: i64 = 5_000;

/// Maximum exponential backoff cap for write-failsafe auto-recovery attempts.
pub const WRITE_FAILSAFE_MAX_BACKOFF_MS: i64 = 60_000;

/// Output of a single cooling control tick.
///
/// `speeds_percent` strictly reflects *confirmed applied* speeds (measured readback when available,
/// falling back to the confirmed target) or hardware readback speeds (auto mode), never unconfirmed
/// targets whose write failed (`W1-02`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanTickSnapshot {
    pub timestamp_ms: i64,
    pub temps_c: Vec<Option<i32>>,
    pub speeds_percent: Vec<Option<u8>>,
    pub calculated_speeds: Vec<Option<u8>>,
    pub fallback_auto: bool,
}

/// Manages per-fan [`FanControlLogic`] instances, `sameSpeed` sync, temporary curves,
/// and sensor/curve fail-safe fallback to automatic firmware control.
pub struct FanController {
    base_profile: FanProfile,
    fan_logics: Vec<FanControlLogic>,
    seen_valid_sensor: Vec<bool>,
    same_speed: bool,
    temporary_curves: Option<TemporaryFanCurves>,
    was_control_enabled: bool,
    in_failsafe_auto: bool,
    consecutive_write_failures: u32,
    write_failsafe_active: bool,
    write_failsafe_retry_after_ms: Option<i64>,
    thermal_cycle_seq: u64,
    last_deadman_owner_gen: Option<u64>,
    thermal_handoff: bool,
    write_failsafe_backoff_level: u32,
}
impl FanController {
    /// Initializes fan control logic from [`PlatformBackend`] capabilities.
    pub fn new(backend: &dyn PlatformBackend, profile: FanProfile, same_speed: bool) -> Self {
        let caps = backend.capabilities();
        let mut fan_count = caps.device.number_of_fans;
        // Match C++ FanControlWorker fallback when fan count query yields 0 but fan 0 sensor responds.
        let mut probed_valid = [false; 2];
        if fan_count == 0 && backend.is_available() {
            if let Ok(temp) = backend.read_fan_temp(0) {
                if (1..=150).contains(&temp) {
                    probed_valid[0] = true;
                    fan_count = match backend.read_fan_temp(1) {
                        Ok(t1) if (1..=150).contains(&t1) => {
                            probed_valid[1] = true;
                            2
                        }
                        _ => 1,
                    };
                }
            }
        }
        let mut fan_logics = Vec::with_capacity(fan_count);
        for i in 0..fan_count {
            let logic_type = if i == 0 {
                FanLogicType::Cpu
            } else {
                FanLogicType::Gpu
            };
            let mut logic = FanControlLogic::new(profile.clone(), logic_type);
            logic.set_fans_min_speed_hw_limit(caps.device.fans_min_speed);
            logic.set_fans_off_available(caps.device.fans_off_available);
            fan_logics.push(logic);
        }
        let mut seen_valid_sensor = vec![false; fan_logics.len()];
        for (dst, &probed) in seen_valid_sensor.iter_mut().zip(probed_valid.iter()) {
            *dst = probed;
        }
        Self {
            base_profile: profile,
            seen_valid_sensor,
            fan_logics,
            same_speed,
            temporary_curves: None,
            was_control_enabled: false,
            in_failsafe_auto: false,
            consecutive_write_failures: 0,
            write_failsafe_active: false,
            write_failsafe_retry_after_ms: None,
            thermal_cycle_seq: 0,
            last_deadman_owner_gen: None,
            thermal_handoff: false,
            write_failsafe_backoff_level: 0,
        }
    }
    pub fn fan_count(&self) -> usize {
        self.fan_logics.len()
    }
    pub fn same_speed(&self) -> bool {
        self.same_speed
    }
    pub fn set_same_speed(&mut self, same: bool) {
        self.same_speed = same;
    }
    pub fn set_profile(&mut self, profile: FanProfile) {
        if self.base_profile == profile {
            return;
        }
        self.base_profile = profile;
        self.reset_write_failsafe();
        self.sync_profiles();
    }
    pub fn apply_temporary_curves(&mut self, curves: TemporaryFanCurves) {
        if self.temporary_curves.as_ref() == Some(&curves) {
            return;
        }
        self.temporary_curves = Some(curves);
        self.reset_write_failsafe();
        self.sync_profiles();
    }
    pub fn clear_temporary_curves(&mut self) {
        if self.temporary_curves.is_none() {
            return;
        }
        self.temporary_curves = None;
        self.reset_write_failsafe();
        self.sync_profiles();
    }
    fn update_profile_and_temporary_curves(
        &mut self,
        profile: FanProfile,
        temporary_curves: Option<TemporaryFanCurves>,
    ) {
        let mut changed = false;
        if self.base_profile != profile {
            self.base_profile = profile;
            changed = true;
        }
        if self.temporary_curves != temporary_curves {
            self.temporary_curves = temporary_curves;
            changed = true;
        }
        if changed {
            self.reset_write_failsafe();
            self.sync_profiles();
        }
    }
    pub fn has_temporary_curves(&self) -> bool {
        self.temporary_curves.is_some()
    }
    fn reset_write_failsafe(&mut self) {
        self.consecutive_write_failures = 0;
        self.write_failsafe_active = false;
        self.write_failsafe_retry_after_ms = None;
        self.write_failsafe_backoff_level = 0;
    }
    fn arm_write_failsafe(&mut self, timestamp_ms: i64) {
        let shift = self.write_failsafe_backoff_level.min(4);
        let backoff_ms = WRITE_FAILSAFE_INITIAL_BACKOFF_MS
            .saturating_mul(1i64 << shift)
            .min(WRITE_FAILSAFE_MAX_BACKOFF_MS);
        self.write_failsafe_active = true;
        self.write_failsafe_retry_after_ms = Some(timestamp_ms.saturating_add(backoff_ms));
        self.write_failsafe_backoff_level =
            self.write_failsafe_backoff_level.saturating_add(1).min(4);
    }

    /// Restores firmware automatic fan control; clears active-control tracking only after success (`W1-01`).
    fn try_failsafe_auto(&mut self, backend: &dyn PlatformBackend, ctx: &str) {
        match backend.set_fans_auto() {
            Ok(()) => self.in_failsafe_auto = true,
            Err(err) => tracing::warn!(%err, ctx, "set_fans_auto failed"),
        }
    }
    pub fn restore_auto(&mut self, backend: &dyn PlatformBackend) -> Result<(), PlatformError> {
        backend.set_fans_auto()?;
        self.was_control_enabled = false;
        self.in_failsafe_auto = false;
        self.thermal_handoff = false;
        self.reset_write_failsafe();
        Ok(())
    }

    /// Runs one periodic cooling tick (~1s cadence).
    ///
    /// - Fail-safe (`M5.3` / `W1-01` / `W1-03`): when `fan_control_enabled` is `true` and either
    ///   no temperature sensors are valid OR curves are empty/absent, this NEVER commands `0%` fan speed;
    ///   instead it calls `backend.set_fans_auto()` and retries on subsequent ticks if that write fails.
    /// - Honest reporting (`W1-02`): failed `set_fan_speed_percent` writes yield `None` in
    ///   `speeds_percent` rather than pretending calculated speeds were applied.
    pub fn tick(
        &mut self,
        backend: &dyn PlatformBackend,
        fan_control_enabled: bool,
        timestamp_ms: i64,
    ) -> FanTickSnapshot {
        self.tick_cancellable(backend, fan_control_enabled, timestamp_ms, || false)
    }

    /// Runs one periodic cooling tick (~1s cadence), aborting before further hardware reads or
    /// writes if `is_cancelled()` becomes `true` (e.g. during daemon shutdown).
    pub fn tick_cancellable(
        &mut self,
        backend: &dyn PlatformBackend,
        fan_control_enabled: bool,
        timestamp_ms: i64,
        is_cancelled: impl Fn() -> bool,
    ) -> FanTickSnapshot {
        self.tick_cancellable_verified(
            backend,
            fan_control_enabled,
            timestamp_ms,
            0,
            crate::platform::DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
            ThermalPolicyVerdict::Normal,
            is_cancelled,
        )
    }

    /// Runs one periodic cooling tick with explicit `UCC-02` / `C03` dead-man verification inputs:
    /// `sample_age_ms`, `max_sample_age_ms`, and `policy` (`ThermalPolicyVerdict`).
    ///
    /// Dead-man renewal via [`ThermalCycleProof::issue_verified`] is strictly blocked unless:
    /// - all active fan writes succeed,
    /// - all active fan actuator readbacks succeed (never substituting the commanded target),
    /// - `sample_age_ms <= max_sample_age_ms` and sensors are fresh,
    /// - the external policy is Normal,
    /// - each hot channel meets its required duty floor and has a live tachometer.
    #[allow(clippy::too_many_arguments)]
    pub fn tick_cancellable_verified(
        &mut self,
        backend: &dyn PlatformBackend,
        fan_control_enabled: bool,
        timestamp_ms: i64,
        sample_age_ms: u64,
        max_sample_age_ms: u64,
        policy: ThermalPolicyVerdict,
        is_cancelled: impl Fn() -> bool,
    ) -> FanTickSnapshot {
        let cycle_started = RealClock::monotonic_now();
        let count = self.fan_logics.len();
        if count == 0 {
            return FanTickSnapshot {
                timestamp_ms,
                temps_c: Vec::new(),
                speeds_percent: Vec::new(),
                calculated_speeds: Vec::new(),
                fallback_auto: false,
            };
        }

        let mut temps_c = Vec::with_capacity(count);
        let mut calculated_speeds = vec![None; count];

        for (i, slot) in calculated_speeds.iter_mut().enumerate().take(count) {
            if is_cancelled() {
                temps_c.resize(count, None);
                return FanTickSnapshot {
                    timestamp_ms,
                    temps_c,
                    speeds_percent: vec![None; count],
                    calculated_speeds,
                    fallback_auto: false,
                };
            }
            match backend.read_fan_temp(i) {
                Ok(temp) if (1..=150).contains(&temp) => {
                    temps_c.push(Some(temp));
                    self.seen_valid_sensor[i] = true;
                    *slot = self.fan_logics[i].report_temperature_checked(temp);
                }
                _ => temps_c.push(None),
            }
            if is_cancelled() {
                temps_c.resize(count, None);
                return FanTickSnapshot {
                    timestamp_ms,
                    temps_c,
                    speeds_percent: vec![None; count],
                    calculated_speeds,
                    fallback_auto: false,
                };
            }
        }

        if !fan_control_enabled {
            self.reset_write_failsafe();
            if self.was_control_enabled && !is_cancelled() {
                if let Err(err) = backend.set_fans_auto() {
                    tracing::warn!(%err, "set_fans_auto failed when disabling fan control");
                } else {
                    self.was_control_enabled = false;
                    self.in_failsafe_auto = false;
                    self.last_deadman_owner_gen = None;
                    self.thermal_handoff = false;
                }
            }
            let mut speeds_percent = Vec::with_capacity(count);
            for (i, temp) in temps_c.iter().enumerate() {
                if temp.is_some() && !is_cancelled() {
                    speeds_percent.push(backend.read_fan_speed_percent(i).ok());
                } else {
                    speeds_percent.push(None);
                }
            }
            return FanTickSnapshot {
                timestamp_ms,
                temps_c,
                speeds_percent,
                calculated_speeds,
                fallback_auto: false,
            };
        }

        self.was_control_enabled = true;

        // Fail-safe check (`W1-03`, `TA-01`): if ANY previously active fan channel's sensor
        // failed/is out-of-range, all sensors are absent, or a monitored channel lacks a curve,
        // fall back the entire fan bank to firmware auto rather than commanding 0% to an
        // unmonitored channel or borrowing another channel's cold temperature.
        let has_failed_sensor = temps_c
            .iter()
            .zip(self.seen_valid_sensor.iter())
            .enumerate()
            .any(|(i, (t, &seen))| (i == 0 || seen) && t.is_none());
        let has_missing_curve = temps_c
            .iter()
            .zip(calculated_speeds.iter())
            .any(|(t, s)| t.is_some() && s.is_none());
        let highest_speed = if has_failed_sensor || has_missing_curve {
            None
        } else {
            calculated_speeds.iter().flatten().copied().max()
        };
        let Some(highest_speed) = highest_speed else {
            if !self.in_failsafe_auto && !is_cancelled() {
                self.try_failsafe_auto(backend, "missing curve/sensor");
            }
            return FanTickSnapshot {
                timestamp_ms,
                temps_c,
                speeds_percent: vec![None; count],
                calculated_speeds,
                fallback_auto: self.in_failsafe_auto,
            };
        };

        for (temp, calc) in temps_c.iter().zip(calculated_speeds.iter_mut()) {
            if temp.is_none() {
                // Unpopulated fan channel (never reported a valid sensor): skip manual writes.
                *calc = None;
            } else {
                let target = match *calc {
                    Some(spd) if !self.same_speed => spd,
                    _ => highest_speed,
                };
                *calc = Some(target);
            }
        }

        // A hot reading requires verified cooling. It does not by itself mean
        // the active controller failed. A revoked lease still requires cooldown.
        let hot = temps_c
            .iter()
            .zip(&self.fan_logics)
            .any(|(temp, logic)| temp.is_some_and(|t| t >= logic.safety_policy().critical_temp_c));
        let requires_cooldown = hot || policy != ThermalPolicyVerdict::Normal;

        // Once the kernel has revoked manual control during sustained heat, a new
        // CLAIM on every timeout would fight the firmware. Keep sampling the EC
        // until all monitored channels clear their normal hysteresis bands.
        if self.last_deadman_owner_gen.is_some()
            && backend.deadman_owner_generation().is_none()
            && requires_cooldown
            && !self.thermal_handoff
        {
            tracing::warn!(
                ?temps_c,
                "Fan lease lost during thermal warning, waiting for cooldown"
            );
            self.thermal_handoff = true;
        }
        if self.thermal_handoff {
            let cooled = !requires_cooldown
                && sample_age_ms <= max_sample_age_ms
                && temps_c.iter().zip(&self.fan_logics).all(|(temp, logic)| {
                    let sp = logic.safety_policy();
                    temp.is_none_or(|t| t < sp.critical_temp_c.saturating_sub(sp.hysteresis_deg))
                });
            if !cooled {
                let speeds_percent = temps_c
                    .iter()
                    .enumerate()
                    .map(|(i, temp)| {
                        if temp.is_some() && !is_cancelled() {
                            backend.read_fan_speed_percent(i).ok()
                        } else {
                            None
                        }
                    })
                    .collect();
                return FanTickSnapshot {
                    timestamp_ms,
                    temps_c,
                    speeds_percent,
                    calculated_speeds,
                    fallback_auto: true,
                };
            }
            self.thermal_handoff = false;
            tracing::info!(?temps_c, "Fan channels cooled, resuming profile control");
        }

        let probing_recovery = if self.write_failsafe_active {
            let recovery_due = self.write_failsafe_retry_after_ms.is_some_and(|retry_at| {
                timestamp_ms >= retry_at
                    || retry_at.saturating_sub(timestamp_ms) > WRITE_FAILSAFE_MAX_BACKOFF_MS
            });
            if !recovery_due {
                if !self.in_failsafe_auto && !is_cancelled() {
                    self.try_failsafe_auto(backend, "write-failsafe backoff");
                }
                return FanTickSnapshot {
                    timestamp_ms,
                    temps_c,
                    speeds_percent: vec![None; count],
                    calculated_speeds,
                    fallback_auto: self.in_failsafe_auto,
                };
            }
            true
        } else {
            false
        };

        self.in_failsafe_auto = false;

        let mut speeds_percent = Vec::with_capacity(count);
        let mut any_write_failed = false;
        let mut any_readback_failed = false;
        for (i, &target_opt) in calculated_speeds.iter().enumerate() {
            if is_cancelled() {
                speeds_percent.resize(count, None);
                return FanTickSnapshot {
                    timestamp_ms,
                    temps_c,
                    speeds_percent,
                    calculated_speeds,
                    fallback_auto: false,
                };
            }
            let Some(target) = target_opt else {
                speeds_percent.push(None);
                continue;
            };
            match backend.set_fan_speed_percent(i, target) {
                Ok(()) => match backend.read_fan_speed_percent(i) {
                    Ok(measured) => {
                        speeds_percent.push(temps_c[i].map(|_| measured));
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            fan = i,
                            target,
                            "fan speed readback failed; blocking deadman renewal for this cycle"
                        );
                        // UCC-02: Never substitute commanded `target` when actuator readback fails;
                        // report `None` and block dead-man renewal for this unverified cycle.
                        speeds_percent.push(None);
                        any_readback_failed = true;
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        %err,
                        fan = i,
                        target,
                        "fan speed write failed"
                    );
                    speeds_percent.push(None);
                    any_write_failed = true;
                    if i == 0 {
                        speeds_percent.resize(count, None);
                        break;
                    }
                }
            }
        }

        if any_write_failed {
            self.consecutive_write_failures = self.consecutive_write_failures.saturating_add(1);
            if probing_recovery || self.consecutive_write_failures >= 2 {
                self.arm_write_failsafe(timestamp_ms);
                if !is_cancelled() {
                    self.try_failsafe_auto(backend, "repeated write failures");
                }
                speeds_percent.fill(None);
                return FanTickSnapshot {
                    timestamp_ms,
                    temps_c,
                    speeds_percent,
                    calculated_speeds,
                    fallback_auto: self.in_failsafe_auto,
                };
            }
        } else {
            self.reset_write_failsafe();
            let actuator_readback_verified = !any_readback_failed
                && speeds_percent
                    .iter()
                    .zip(calculated_speeds.iter())
                    .all(|(measured, calc)| calc.is_none() || measured.is_some());
            let sensor_fresh = !has_failed_sensor && temps_c.iter().any(Option::is_some);
            if actuator_readback_verified && !is_cancelled() {
                if let Some(owner_gen) = backend.deadman_owner_generation() {
                    if self.last_deadman_owner_gen != Some(owner_gen) {
                        self.thermal_cycle_seq = 0;
                        self.last_deadman_owner_gen = Some(owner_gen);
                    }
                    let base_seq = self
                        .thermal_cycle_seq
                        .max(backend.deadman_last_proof_cycle_seq());
                    let cooling_verified = !hot
                        || (policy == ThermalPolicyVerdict::Normal
                            && self.hot_channels_verified(
                                backend,
                                &temps_c,
                                &calculated_speeds,
                                &speeds_percent,
                                &is_cancelled,
                            ));
                    // Include time spent in EC writes and tachometer reads. A
                    // stalled transaction must not renew using an old sample.
                    let elapsed =
                        RealClock::monotonic_now().saturating_duration_since(cycle_started);
                    let age = Duration::from_millis(sample_age_ms).saturating_add(elapsed);
                    if let Some(next_seq) = base_seq.checked_add(1).filter(|_| {
                        cooling_verified
                            && age <= Duration::from_millis(max_sample_age_ms)
                            && !is_cancelled()
                    }) {
                        let evidence = crate::platform::ThermalCycleEvidence {
                            owner_generation: owner_gen,
                            cycle_seq: next_seq,
                            sample_age_ms: age.as_millis() as u64,
                            max_sample_age_ms,
                            policy,
                            actuator_readback_verified,
                            sensor_fresh,
                        };
                        if let Some(proof) =
                            crate::platform::ThermalCycleProof::issue_verified(evidence)
                        {
                            match backend.heartbeat_deadman_with_proof(proof) {
                                Ok(()) => {
                                    self.thermal_cycle_seq = next_seq;
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        %err,
                                        owner_gen,
                                        cycle_seq = next_seq,
                                        "deadman heartbeat failed; keeping prior thermal_cycle_seq"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        FanTickSnapshot {
            timestamp_ms,
            temps_c,
            speeds_percent,
            calculated_speeds,
            fallback_auto: false,
        }
    }

    fn hot_channels_verified(
        &self,
        backend: &dyn PlatformBackend,
        temps: &[Option<i32>],
        targets: &[Option<u8>],
        measured: &[Option<u8>],
        is_cancelled: &impl Fn() -> bool,
    ) -> bool {
        self.fan_logics.iter().enumerate().all(|(i, logic)| {
            let Some(temp) = temps[i] else {
                // Skip unpopulated secondary channels (never reported a valid sensor),
                // matching `has_failed_sensor` above.
                return i > 0 && !self.seen_valid_sensor.get(i).copied().unwrap_or(false);
            };
            // Use the same raw-temperature floor as the speed controller.
            // At 90 °C the default policy requires full duty, even if EWMA lags.
            let Some(floor) = logic.safety_policy().evaluate_raw_emergency_floor(temp) else {
                return true;
            };
            let allowed = floor..=100;
            targets[i].is_some_and(|target| allowed.contains(&target))
                && measured[i].is_some_and(|actual| allowed.contains(&actual))
                && !is_cancelled()
                && backend.read_fan_rpm(i).is_ok_and(|rpm| rpm > 0)
        })
    }

    fn sync_profiles(&mut self) {
        for (idx, logic) in self.fan_logics.iter_mut().enumerate() {
            let effective = match &self.temporary_curves {
                Some(curves) => curves.apply_to_profile(&self.base_profile, idx),
                None => self.base_profile.clone(),
            };
            logic.update_fan_profile(effective);
        }
    }
}

/// Runtime configuration passed to the background [`spawn_fan_worker`] loop (`M5.3` / `W1-09`).
#[derive(Debug, Clone, PartialEq)]
pub struct FanWorkerConfig {
    pub profile: FanProfile,
    pub fan_control_enabled: bool,
    pub same_speed: bool,
    pub temporary_curves: Option<TemporaryFanCurves>,
}

struct SharedWorkerState {
    config: FanWorkerConfig,
    generation: u64,
    stopped: bool,
}

/// Handle controlling a running background [`FanController`] loop with guaranteed firmware-auto
/// restoration on explicit shutdown, backend errors, or worker cancellation (`W1-09`).
pub struct FanWorkerHandle {
    backend: Arc<dyn PlatformBackend>,
    shared: Arc<(Mutex<SharedWorkerState>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    io_lock: Arc<Mutex<()>>,
    latest_snapshot: Arc<Mutex<Option<FanTickSnapshot>>>,
    join_handle: Option<JoinHandle<Result<(), PlatformError>>>,
    shutdown_completed: bool,
}

impl FanWorkerHandle {
    pub fn update_config(&self, config: FanWorkerConfig) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.config == config {
            return;
        }
        guard.config = config;
        guard.generation = guard.generation.wrapping_add(1);
        cvar.notify_all();
    }

    pub fn latest_snapshot(&self) -> Option<FanTickSnapshot> {
        self.latest_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Gracefully stops the worker loop and awaits firmware-auto restoration.
    pub async fn shutdown(mut self) -> Result<(), PlatformError> {
        self.stop_flag.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.join_handle.take() {
            match handle.await {
                Ok(res) => {
                    // Worker's bounded restoration loop already ran to completion.
                    self.shutdown_completed = true;
                    res
                }
                Err(_) => {
                    let backend = Arc::clone(&self.backend);
                    let io_lock = Arc::clone(&self.io_lock);
                    let ran = tokio::task::spawn_blocking(move || {
                        let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                        if let Err(err) = backend.set_fans_auto() {
                            tracing::error!(
                                error = %err,
                                "FanWorkerHandle shutdown fallback failed to restore firmware auto control"
                            );
                        }
                    })
                    .await
                    .is_ok();
                    self.shutdown_completed = ran;
                    Err(PlatformError::Unavailable)
                }
            }
        } else {
            self.shutdown_completed = true;
            Ok(())
        }
    }
}

impl Drop for FanWorkerHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            cvar.notify_all();
        }
        if !self.shutdown_completed {
            // Avoid blocking a Tokio async worker thread if the handle is dropped without
            // awaiting `shutdown()` while the blocking worker still holds `io_lock`.
            if tokio::runtime::Handle::try_current().is_ok() {
                let io_lock = Arc::clone(&self.io_lock);
                let backend = Arc::clone(&self.backend);
                // Spawn a short-lived OS thread directly instead of `handle.spawn_blocking`,
                // because Tokio silently drops `spawn_blocking` closures during runtime teardown.
                if std::thread::Builder::new()
                    .name("ucc-fan-drop-auto".to_string())
                    .spawn(move || {
                        let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                        if let Err(err) = backend.set_fans_auto() {
                            tracing::error!(
                                error = %err,
                                "FanWorkerHandle drop thread failed to restore firmware auto control"
                            );
                        }
                    })
                    .is_err()
                {
                    let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if let Err(err) = self.backend.set_fans_auto() {
                        tracing::error!(
                            error = %err,
                            "FanWorkerHandle drop inline fallback failed to restore firmware auto control"
                        );
                    }
                }
            } else {
                let _io_guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(err) = self.backend.set_fans_auto() {
                    tracing::error!(
                        error = %err,
                        "FanWorkerHandle drop failed to restore firmware auto control"
                    );
                }
            }
        }
    }
}

fn current_epoch_ms() -> i64 {
    static MONOTONIC_BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let base = *MONOTONIC_BASE.get_or_init(RealClock::monotonic_now);
    RealClock::monotonic_now()
        .saturating_duration_since(base)
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// Spawns a periodic fan worker on Tokio's blocking thread pool (off async worker threads) that
/// applies updates, handles transient failures, and restores firmware auto control upon shutdown
/// or handle drop (`W1-09`).
pub fn spawn_fan_worker(
    backend: Arc<dyn PlatformBackend>,
    initial: FanWorkerConfig,
    interval: Duration,
) -> FanWorkerHandle {
    let shared = Arc::new((
        Mutex::new(SharedWorkerState {
            config: initial.clone(),
            generation: 0,
            stopped: false,
        }),
        Condvar::new(),
    ));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let io_lock = Arc::new(Mutex::new(()));
    let latest_snapshot = Arc::new(Mutex::new(None));

    let worker_backend = Arc::clone(&backend);
    let worker_shared = Arc::clone(&shared);
    let worker_stop = Arc::clone(&stop_flag);
    let worker_io_lock = Arc::clone(&io_lock);
    let snapshot_ref = Arc::clone(&latest_snapshot);
    let tick_interval = interval.clamp(Duration::from_millis(10), Duration::from_secs(3_600));

    let join_handle = tokio::task::spawn_blocking(move || {
        let mut controller = FanController::new(
            worker_backend.as_ref(),
            initial.profile.clone(),
            initial.same_speed,
        );
        if let Some(ref curves) = initial.temporary_curves {
            controller.apply_temporary_curves(curves.clone());
        }
        let mut current_cfg = initial;
        let mut seen_generation = 0u64;

        loop {
            if worker_stop.load(Ordering::Acquire) {
                break;
            }

            // Pick up any pending config update before ticking, dropping lock right after clone.
            let pending_cfg = {
                let (lock, _) = &*worker_shared;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if guard.generation != seen_generation {
                    seen_generation = guard.generation;
                    Some(guard.config.clone())
                } else {
                    None
                }
            };
            if let Some(next_cfg) = pending_cfg {
                controller.set_same_speed(next_cfg.same_speed);
                if next_cfg.profile != current_cfg.profile
                    || next_cfg.temporary_curves != current_cfg.temporary_curves
                {
                    controller.update_profile_and_temporary_curves(
                        next_cfg.profile.clone(),
                        next_cfg.temporary_curves.clone(),
                    );
                }
                current_cfg = next_cfg;
            }

            let snap = {
                let _io_guard = worker_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                if worker_stop.load(Ordering::Acquire) {
                    break;
                }
                controller.tick_cancellable(
                    worker_backend.as_ref(),
                    current_cfg.fan_control_enabled,
                    current_epoch_ms(),
                    || worker_stop.load(Ordering::Acquire),
                )
            };
            *snapshot_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);

            if worker_stop.load(Ordering::Acquire) {
                break;
            }

            // Sleep until next tick interval, waking immediately on stop or config update.
            let (lock, cvar) = &*worker_shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = crate::traits::RealClock::monotonic_now() + tick_interval;
            while !guard.stopped
                && !worker_stop.load(Ordering::Acquire)
                && guard.generation == seen_generation
            {
                let Some(remaining) =
                    deadline.checked_duration_since(crate::traits::RealClock::monotonic_now())
                else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, wait_res) = cvar
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }

        // Bounded restoration attempts with exponential backoff on exit (serialized with Drop via io_lock)
        let mut last_err = None;
        for attempt in 0..3u32 {
            let res = {
                let _io_guard = worker_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                controller.restore_auto(worker_backend.as_ref())
            };
            match res {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        let backoff = Duration::from_millis(25 * (1u64 << attempt));
                        std::thread::sleep(backoff);
                    }
                }
            }
        }
        Err(last_err.unwrap_or(PlatformError::Unavailable))
    });

    FanWorkerHandle {
        backend,
        shared,
        stop_flag,
        io_lock,
        latest_snapshot,
        join_handle: Some(join_handle),
        shutdown_completed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detection::DeviceCapabilities;
    use crate::platform::{PlatformBackendKind, PlatformCapabilities};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use ucc_core::FanPoint;

    struct ScriptedFanBackend {
        number_of_fans: usize,
        temps: Mutex<[Option<i32>; 2]>,
        fail_write_fan0: bool,
        writes: Mutex<Vec<(usize, u8)>>,
        auto_calls: AtomicUsize,
    }

    impl ScriptedFanBackend {
        fn new(temps: [Option<i32>; 2], fail_write_fan0: bool) -> Self {
            Self::with_fan_count(2, temps, fail_write_fan0)
        }

        fn with_fan_count(
            number_of_fans: usize,
            temps: [Option<i32>; 2],
            fail_write_fan0: bool,
        ) -> Self {
            Self {
                number_of_fans,
                temps: Mutex::new(temps),
                fail_write_fan0,
                writes: Mutex::new(Vec::new()),
                auto_calls: AtomicUsize::new(0),
            }
        }

        fn set_temps(&self, temps: [Option<i32>; 2]) {
            *self.temps.lock().unwrap() = temps;
        }
    }

    impl PlatformBackend for ScriptedFanBackend {
        fn kind(&self) -> PlatformBackendKind {
            PlatformBackendKind::Uwcc
        }

        fn is_available(&self) -> bool {
            true
        }

        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                backend: PlatformBackendKind::Uwcc,
                device: DeviceCapabilities {
                    number_of_fans: self.number_of_fans,
                    fans_min_speed: 20,
                    fans_off_available: true,
                    fan_control: true,
                    ..DeviceCapabilities::default()
                },
                tdp_channels: 0,
                perf_profiles_available: 0,
            }
        }

        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.temps
                .lock()
                .unwrap()
                .get(fan_idx)
                .copied()
                .flatten()
                .ok_or(PlatformError::SensorUnavailable(fan_idx))
        }

        fn read_fan_speed_percent(&self, _fan_idx: usize) -> Result<u8, PlatformError> {
            Err(PlatformError::Unavailable)
        }

        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.writes.lock().unwrap().push((fan_idx, percent));
            if fan_idx == 0 && self.fail_write_fan0 {
                return Err(PlatformError::Unavailable);
            }
            Ok(())
        }

        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.auto_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn read_tdp(&self, _index: usize) -> Result<i32, PlatformError> {
            Err(PlatformError::Unsupported("unused"))
        }

        fn read_tdp_limits(&self, _index: usize) -> Result<(i32, i32), PlatformError> {
            Err(PlatformError::Unsupported("unused"))
        }

        fn set_tdp(&self, _index: usize, _watts: i32) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported("unused"))
        }

        fn set_perf_profile(&self, _profile_code: i32) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported("unused"))
        }

        fn set_mode_enable(&self, _enable: bool) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported("unused"))
        }

        fn set_mode(&self, _mode: i32) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported("unused"))
        }
    }

    fn test_profile() -> FanProfile {
        FanProfile {
            id: "test".to_string(),
            name: "test".to_string(),
            table_cpu: vec![
                FanPoint::new(30, 20),
                FanPoint::new(70, 80),
                FanPoint::new(90, 100),
            ],
            table_gpu: vec![
                FanPoint::new(30, 20),
                FanPoint::new(70, 80),
                FanPoint::new(90, 100),
            ],
            table_pump: Vec::new(),
            table_water_cooler_fan: Vec::new(),
        }
    }

    #[test]
    fn cold_start_missing_cpu_sensor_with_cold_gpu_triggers_auto_without_writing_gpu() {
        let backend = ScriptedFanBackend::new([None, Some(35)], false);
        let mut controller = FanController::new(&backend, test_profile(), false);

        let snap = controller.tick(&backend, true, 1_000);

        assert!(snap.fallback_auto);
        assert_eq!(snap.temps_c, vec![None, Some(35)]);
        assert_eq!(snap.speeds_percent, vec![None, None]);
        assert_eq!(backend.auto_calls.load(Ordering::SeqCst), 1);
        assert!(
            backend.writes.lock().unwrap().is_empty(),
            "must never write fan 1 when CPU sensor 0 is None on cold start"
        );
    }

    #[test]
    fn cpu_fan_write_failure_aborts_secondary_fan_write_in_same_tick() {
        let backend = ScriptedFanBackend::new([Some(70), Some(45)], true);
        let mut controller = FanController::new(&backend, test_profile(), false);

        let snap = controller.tick(&backend, true, 1_000);

        assert!(!snap.fallback_auto);
        assert_eq!(snap.speeds_percent, vec![None, None]);
        let writes = backend.writes.lock().unwrap().clone();
        assert_eq!(
            writes.len(),
            1,
            "secondary fan 1 must not be written after primary CPU fan 0 write fails"
        );
        assert_eq!(writes[0].0, 0);
    }

    #[test]
    fn probed_secondary_fan_loss_on_first_tick_triggers_failsafe_auto() {
        let backend = ScriptedFanBackend::with_fan_count(0, [Some(55), Some(50)], false);
        let mut controller = FanController::new(&backend, test_profile(), false);
        assert_eq!(controller.fan_count(), 2);

        backend.set_temps([Some(55), None]);
        let snap = controller.tick(&backend, true, 1_000);

        assert!(
            snap.fallback_auto,
            "probed secondary fan sensor failure on first tick must trigger fail-safe auto"
        );
        assert_eq!(snap.temps_c, vec![Some(55), None]);
        assert_eq!(snap.speeds_percent, vec![None, None]);
        assert_eq!(backend.auto_calls.load(Ordering::SeqCst), 1);
        assert!(
            backend.writes.lock().unwrap().is_empty(),
            "must not write manual PWM to fan 0 when probed fan 1 sensor fails on first tick"
        );
    }

    struct DeadmanFailingBackend {
        inner: ScriptedFanBackend,
        fail_heartbeat: std::sync::atomic::AtomicBool,
        heartbeat_calls: AtomicUsize,
        heartbeat_proofs: Mutex<Vec<(u64, u64)>>,
    }

    impl DeadmanFailingBackend {
        fn new(temps: [Option<i32>; 2]) -> Self {
            Self {
                inner: ScriptedFanBackend::new(temps, false),
                fail_heartbeat: std::sync::atomic::AtomicBool::new(true),
                heartbeat_calls: AtomicUsize::new(0),
                heartbeat_proofs: Mutex::new(Vec::new()),
            }
        }
    }

    impl PlatformBackend for DeadmanFailingBackend {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, _fan_idx: usize) -> Result<u8, PlatformError> {
            Ok(50)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn deadman_owner_generation(&self) -> Option<u64> {
            Some(7)
        }
        fn heartbeat_deadman_with_proof(
            &self,
            proof: crate::platform::ThermalCycleProof,
        ) -> Result<(), PlatformError> {
            self.heartbeat_calls.fetch_add(1, Ordering::SeqCst);
            self.heartbeat_proofs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((proof.owner_generation(), proof.cycle_seq()));
            if self.fail_heartbeat.load(Ordering::SeqCst) {
                Err(PlatformError::Unavailable)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn wave11_deadman_heartbeat_failure_does_not_advance_thermal_cycle_seq() {
        let backend = DeadmanFailingBackend::new([Some(50), Some(50)]);
        let mut controller = FanController::new(&backend, test_profile(), false);

        let _ = controller.tick(&backend, true, 1_000);
        assert_eq!(backend.heartbeat_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            controller.thermal_cycle_seq, 0,
            "thermal_cycle_seq must not advance when heartbeat_deadman_with_proof returns Err"
        );

        backend.fail_heartbeat.store(false, Ordering::SeqCst);
        let _ = controller.tick(&backend, true, 2_000);
        assert_eq!(backend.heartbeat_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            controller.thermal_cycle_seq, 1,
            "thermal_cycle_seq must advance to 1 only after heartbeat_deadman_with_proof returns Ok"
        );
        assert_eq!(
            *backend
                .heartbeat_proofs
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            vec![(7, 1), (7, 1)],
            "retry after failed heartbeat must reuse cycle_seq=1 under owner_generation=7"
        );
    }

    struct FailingAutoBackend {
        inner: ScriptedFanBackend,
        auto_calls: AtomicUsize,
    }

    impl FailingAutoBackend {
        fn new() -> Self {
            Self {
                inner: ScriptedFanBackend::new([Some(50), Some(50)], false),
                auto_calls: AtomicUsize::new(0),
            }
        }
    }

    impl PlatformBackend for FailingAutoBackend {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, _fan_idx: usize) -> Result<u8, PlatformError> {
            Ok(40)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.auto_calls.fetch_add(1, Ordering::SeqCst);
            Err(PlatformError::Unavailable)
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
    }

    fn test_worker_config() -> FanWorkerConfig {
        FanWorkerConfig {
            profile: test_profile(),
            fan_control_enabled: false,
            same_speed: false,
            temporary_curves: None,
        }
    }

    #[test]
    fn fan_worker_handle_drop_handles_set_fans_auto_error_without_panic() {
        let backend = Arc::new(FailingAutoBackend::new());
        let handle = FanWorkerHandle {
            shared: Arc::new((
                Mutex::new(SharedWorkerState {
                    config: test_worker_config(),
                    generation: 0,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            stop_flag: Arc::new(AtomicBool::new(false)),
            io_lock: Arc::new(Mutex::new(())),
            latest_snapshot: Arc::new(Mutex::new(None)),
            backend: backend.clone(),
            join_handle: None,
            shutdown_completed: false,
        };
        drop(handle);
        assert_eq!(backend.auto_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn fan_worker_handle_shutdown_fallback_handles_set_fans_auto_error() {
        let backend = Arc::new(FailingAutoBackend::new());
        let panicked_task = tokio::task::spawn_blocking(|| -> Result<(), PlatformError> {
            panic!("simulated worker panic for shutdown fallback test");
        });
        let handle = FanWorkerHandle {
            shared: Arc::new((
                Mutex::new(SharedWorkerState {
                    config: test_worker_config(),
                    generation: 0,
                    stopped: false,
                }),
                Condvar::new(),
            )),
            stop_flag: Arc::new(AtomicBool::new(false)),
            io_lock: Arc::new(Mutex::new(())),
            latest_snapshot: Arc::new(Mutex::new(None)),
            backend: backend.clone(),
            join_handle: Some(panicked_task),
            shutdown_completed: false,
        };
        let res = handle.shutdown().await;
        assert!(matches!(res, Err(PlatformError::Unavailable)));
        assert_eq!(backend.auto_calls.load(Ordering::SeqCst), 1);
    }
}
