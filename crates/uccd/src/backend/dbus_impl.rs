// SPDX-License-Identifier: GPL-3.0-or-later

//! `UccdBackend` D-Bus trait implementation delegating cleanly to modular services inside `LiveUccdBackend`.

use super::cooling::builtin_fan_profiles_cached;
use super::profile_readback::is_builtin_profile_id;
use super::profile_tx::TempProfileOp;
use super::{unix_ms, ApplyOutcome, DbusSignalEvent, LiveUccdBackend, MutationGatePolicy};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use ucc_config::{
    default_high_performance_profile, default_max_energy_save_profile, default_office_profile,
    default_quiet_profile,
};
use ucc_core::{ProfileState, UccProfile, VALID_MODE_BUTTON_ACTIONS};
use ucc_daemon_core::{ArbiterPriority, HardwareDomain};
use ucc_dbus::interface::MAX_DBUS_JSON_PAYLOAD_BYTES;
use ucc_dbus::UccdBackend;
use ucc_hardware::{CoolerMode, CoolerState, DeviceVendor, MetricsHistoryStore};
use zbus::zvariant::OwnedValue;

const MAX_STATE_MAP_JSON_BYTES: usize = 64 * 1024;
pub(super) const ARBITER_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

thread_local! {
    pub(super) static IN_ARBITED_WRITE: std::cell::Cell<Option<(HardwareDomain, Option<u64>)>> =
        const { std::cell::Cell::new(None) };
}

impl LiveUccdBackend {
    pub(super) fn ensure_arbiter_admitted(
        &self,
        dom: HardwareDomain,
        prio: ArbiterPriority,
    ) -> bool {
        let arb = self.facade.arbiter();
        if arb.domain_health(dom) == ucc_daemon_core::HardwareHealth::Poisoned {
            return false;
        }
        if !self.was_hardware_activated()
            && matches!(arb.ownership(), ucc_contracts::OwnershipState::Free)
        {
            return self.allows_runtime_mutation();
        }
        // If this thread already holds a conflicting physical bus lock inside
        // `run_arbited_write`, dispatching `execute_sync` to a worker thread would
        // self-deadlock on the bus mutex. Validate admission on-thread instead.
        if let Some((outer_dom, _outer_ep)) = IN_ARBITED_WRITE.with(std::cell::Cell::get) {
            if ucc_daemon_core::arbiter::PhysicalConflictSet::conflicts_with(outer_dom, dom) {
                return !self.is_runtime_fenced_for_admission()
                    && !arb.p0_latch_active()
                    && matches!(arb.ownership(), ucc_contracts::OwnershipState::Claimed(_));
            }
        }
        arb.execute_sync(dom, prio, None, ARBITER_WRITE_TIMEOUT, |t| {
            !t.is_cancelled()
        }) == Ok(true)
    }

    fn is_runtime_fenced_for_admission(&self) -> bool {
        self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
    }

    fn gate_profile_switch(&self) -> bool {
        self.facade.active_temp_profile_lease_target().is_none()
            && self.ensure_arbiter_admitted(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx)
    }

    /// Selects the `HardwareArbiter` domain matching `set_nvidia_power_offset_impl`
    /// (`sysfs` -> EC `read_ctgp_limits()` -> `Nvml`, `R3-W4-1`).
    pub fn nvidia_power_offset_domain(&self) -> HardwareDomain {
        if self.is_domain_poisoned(HardwareDomain::SysfsDevice)
            || self.nvidia_ctgp_sysfs_path().is_some()
        {
            HardwareDomain::SysfsDevice
        } else if self.is_ec_poisoned()
            || (!self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && self.platform.read_ctgp_limits().is_some())
            // Re-check poison state after the probe to catch mid-probe poisoning.
            || self.is_ec_poisoned()
        {
            HardwareDomain::Ec
        } else {
            HardwareDomain::Nvml
        }
    }

    /// Maps platform performance profile to CONTRACT.md §2.3 `pmscMode` label.
    pub(super) fn read_pmsc_mode_label(&self) -> Option<&'static str> {
        if self.is_ec_poisoned()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return None;
        }
        if let Ok(mode) = self.platform.read_pmsc_mode() {
            return Some(mode);
        }
        if self.is_ec_poisoned()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return None;
        }
        let code = self.platform.read_perf_profile().ok()?;
        match self.capabilities.device.vendor {
            DeviceVendor::Uniwill => match code {
                1 => Some("office"),
                2 => Some("gaming"),
                3 => Some("turbo"),
                4 => Some("custom"),
                _ => None,
            },
            DeviceVendor::Clevo => match code {
                0 | 1 => Some("office"),
                2 => Some("gaming"),
                3 => Some("turbo"),
                _ => None,
            },
            DeviceVendor::Unsupported => None,
        }
    }

    pub(super) fn get_mode_button_action_impl(&self) -> String {
        let settings = self.read_rw(&self.settings);
        if let Some(configured) = settings.experimental.hotkey_actions.get("mode_button") {
            let trimmed = configured.trim();
            if trimmed == "default" {
                return "firmware".to_string();
            }
            if VALID_MODE_BUTTON_ACTIONS.contains(&trimmed)
                || ucc_core::VALID_HOTKEY_ACTIONS.contains(&trimmed)
            {
                return trimmed.to_string();
            }
        }
        let action = &settings.experimental.mode_button_0x00b0_action;
        if VALID_MODE_BUTTON_ACTIONS.contains(&action.as_str()) {
            action.clone()
        } else {
            "firmware".to_string()
        }
    }

    pub(super) fn set_sensor_data_collection_status_impl(&self, status: bool) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.update_settings_with_commit(
            |s| {
                if !self.allows_runtime_mutation() || self.cooler_suspending.load(Ordering::SeqCst)
                {
                    return None;
                }
                s.sensor_data_collection = Some(status);
                Some(())
            },
            || {
                self.sensor_data_collection.store(status, Ordering::SeqCst);
                self.lock_mutex(&self.telemetry).reset_energy_baselines();
                self.notify_telemetry_wake();
            },
        )
        .is_some()
            && !self.is_tx_journal_blocked()
    }

    pub(super) fn set_mode_button_action_impl(&self, action: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let trimmed = action.trim();
        if !VALID_MODE_BUTTON_ACTIONS.contains(&trimmed) {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self
            .check_mutation_gate(MutationGatePolicy::UnderHwLock)
            .is_err()
        {
            return false;
        }
        let prev_enable = {
            let cur = self.hotkey_action_for("mode_button");
            cur != "firmware" && cur != "default"
        };
        let enable_override = trimmed != "firmware";
        if !self.is_vendor_unsupported() && self.platform.is_available() {
            match self.platform.set_mode_enable(enable_override) {
                Ok(()) | Err(ucc_hardware::PlatformError::Unsupported(_)) => {}
                Err(err) => {
                    tracing::warn!(
                        action = trimmed,
                        enable_override,
                        error = %err,
                        "set_mode_button_action: set_mode_enable failed"
                    );
                    return false;
                }
            }
        }
        let (persisted_opt, durability_unknown) = self.update_settings_with_commit_deferred(
            |s| {
                s.experimental.mode_button_0x00b0_action = trimmed.to_string();
                if trimmed == "firmware" {
                    s.experimental.hotkey_actions.remove("mode_button");
                } else {
                    s.experimental
                        .hotkey_actions
                        .insert("mode_button".to_string(), trimmed.to_string());
                }
                Some(())
            },
            || {},
        );
        let persisted = persisted_opt.is_some();
        if !persisted {
            let mut rollback_failed = false;
            if !self.is_vendor_unsupported() && self.platform.is_available() {
                if self.rollback_aborted() {
                    rollback_failed = true;
                } else if let Err(err) = self.platform.set_mode_enable(prev_enable) {
                    if !matches!(err, ucc_hardware::PlatformError::Unsupported(_)) {
                        tracing::warn!(
                            prev_enable,
                            error = %err,
                            "set_mode_button_action: failed rolling back set_mode_enable"
                        );
                        rollback_failed = true;
                    }
                }
            }
            drop(_reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            if rollback_failed
                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
            return false;
        }
        drop(_reconcile_guard);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        !self.is_tx_journal_blocked()
    }

    pub(super) fn get_hotkey_actions_json_impl(&self) -> String {
        let settings = self.read_rw(&self.settings);
        let mut map = serde_json::Map::new();
        for &key in ucc_core::VALID_HOTKEY_IDS {
            let val = if let Some(configured) = settings.experimental.hotkey_actions.get(key) {
                if ucc_core::VALID_HOTKEY_ACTIONS.contains(&configured.as_str()) {
                    configured.clone()
                } else {
                    "default".to_string()
                }
            } else if key == "mode_button" {
                let legacy = &settings.experimental.mode_button_0x00b0_action;
                if VALID_MODE_BUTTON_ACTIONS.contains(&legacy.as_str()) {
                    legacy.clone()
                } else {
                    "firmware".to_string()
                }
            } else {
                "default".to_string()
            };
            map.insert(key.to_string(), Value::String(val));
        }
        Value::Object(map).to_string()
    }

    pub(super) fn set_hotkey_action_impl(&self, key: &str, action: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        let key_t = key.trim();
        let act_t = action.trim();
        if !ucc_core::VALID_HOTKEY_IDS.contains(&key_t)
            || !ucc_core::VALID_HOTKEY_ACTIONS.contains(&act_t)
        {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        if key_t == "mode_button" {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self
                .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .is_err()
            {
                return false;
            }
            let prev_enable = {
                let cur = self.hotkey_action_for("mode_button");
                cur != "firmware" && cur != "default"
            };
            let next_enable = act_t != "firmware" && act_t != "default";
            if !self.is_vendor_unsupported() && self.platform.is_available() {
                match self.platform.set_mode_enable(next_enable) {
                    Ok(()) | Err(ucc_hardware::PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        tracing::warn!(
                            action = act_t,
                            next_enable,
                            error = %err,
                            "set_hotkey_action(mode_button): set_mode_enable failed"
                        );
                        return false;
                    }
                }
            }
            let (persisted_opt, durability_unknown) = self.update_settings_with_commit_deferred(
                |s| {
                    if act_t == "default" || act_t == "firmware" {
                        s.experimental.hotkey_actions.remove("mode_button");
                        s.experimental.mode_button_0x00b0_action = "firmware".to_string();
                    } else {
                        s.experimental
                            .hotkey_actions
                            .insert("mode_button".to_string(), act_t.to_string());
                        if VALID_MODE_BUTTON_ACTIONS.contains(&act_t) {
                            s.experimental.mode_button_0x00b0_action = act_t.to_string();
                        }
                    }
                    Some(())
                },
                || {},
            );
            let persisted = persisted_opt.is_some();
            if !persisted {
                let mut rollback_failed = false;
                if !self.is_vendor_unsupported() && self.platform.is_available() {
                    if self.rollback_aborted() {
                        rollback_failed = true;
                    } else if let Err(err) = self.platform.set_mode_enable(prev_enable) {
                        if !matches!(err, ucc_hardware::PlatformError::Unsupported(_)) {
                            tracing::warn!(
                                prev_enable,
                                error = %err,
                                "set_hotkey_action(mode_button): failed rolling back set_mode_enable"
                            );
                            rollback_failed = true;
                        }
                    }
                }
                drop(_reconcile_guard);
                if durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                if rollback_failed
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    self.set_mode_reapply_pending(true);
                    self.facade.state_store().commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                        }
                    });
                }
                return false;
            }
            drop(_reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            return !self.is_tx_journal_blocked();
        }

        self.update_settings(|s| {
            if !self.allows_runtime_mutation() || self.cooler_suspending.load(Ordering::SeqCst) {
                return None;
            }
            if act_t == "default" || act_t == "firmware" {
                s.experimental.hotkey_actions.remove(key_t);
            } else {
                s.experimental
                    .hotkey_actions
                    .insert(key_t.to_string(), act_t.to_string());
            }
            Some(())
        })
        .is_some()
            && !self.is_tx_journal_blocked()
    }
}

struct TempFanCurvesReconcileGuard<'a>(&'a LiveUccdBackend);

impl Drop for TempFanCurvesReconcileGuard<'_> {
    fn drop(&mut self) {
        if self.0.facade.needs_temp_fan_curves_reconcile() {
            self.0.notify_power_event();
        }
    }
}

impl LiveUccdBackend {
    fn get_fan_data_for_index(&self, idx: usize) -> HashMap<String, OwnedValue> {
        let cached = self.read_rw(&self.latest_fans).as_ref().map(|tick| {
            let temp = tick.temps_c.get(idx).copied().flatten().unwrap_or(-1);
            let speed = tick
                .speeds_percent
                .get(idx)
                .copied()
                .flatten()
                .map(i32::from)
                .unwrap_or(-1);
            (tick.timestamp_ms, temp, speed)
        });
        let ec_blocked = || {
            self.is_ec_poisoned()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.write_aborted_by_shutdown()
        };
        if let Some((timestamp_ms, temp, speed)) = cached {
            let rpm = {
                let rpms = self.read_rw(&self.latest_fan_rpms);
                if rpms.len() > idx {
                    rpms[idx]
                } else if ec_blocked()
                    || (idx > 0 && self.capabilities.device.number_of_fans <= idx)
                {
                    None
                } else {
                    drop(rpms);
                    if let Some(_op_guard) = self.enter_worker_hw_op() {
                        if ec_blocked() {
                            None
                        } else {
                            self.platform.read_fan_rpm(idx).ok()
                        }
                    } else {
                        None
                    }
                }
            };
            return Self::fan_map_with_rpm(timestamp_ms, temp, speed, rpm);
        }
        if ec_blocked() {
            return Self::fan_map_with_rpm(unix_ms(), -1, -1, None);
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return Self::fan_map_with_rpm(unix_ms(), -1, -1, None);
        };
        if ec_blocked() {
            return Self::fan_map_with_rpm(unix_ms(), -1, -1, None);
        }
        let temp = self.platform.read_fan_temp(idx).unwrap_or(-1);
        if ec_blocked() {
            return Self::fan_map_with_rpm(unix_ms(), temp, -1, None);
        }
        let speed = self
            .platform
            .read_fan_speed_percent(idx)
            .map(i32::from)
            .unwrap_or(-1);
        if ec_blocked() {
            return Self::fan_map_with_rpm(unix_ms(), temp, speed, None);
        }
        let rpm = self.platform.read_fan_rpm(idx).ok();
        Self::fan_map_with_rpm(unix_ms(), temp, speed, rpm)
    }
}

impl UccdBackend for LiveUccdBackend {
    fn get_device_name(&self) -> String {
        self.get_device_name_impl()
    }

    fn get_system_info_json(&self) -> String {
        self.get_system_info_json_impl()
    }

    fn is_device_supported(&self) -> bool {
        !self.is_vendor_unsupported()
    }

    fn get_display_modes_json(&self) -> String {
        self.get_display_modes_json_impl()
    }

    fn get_is_x11(&self) -> bool {
        self.get_is_x11_impl()
    }

    fn get_force_yuv420_output_switch_available(&self) -> bool {
        self.get_force_yuv420_output_switch_available_impl()
    }

    fn set_display_refresh_rate(&self, _display: &str, _refresh_rate: i32) -> bool {
        // F-16: Display refresh-rate switching is owned by `ucc-session-agent` (compositor).
        // Retained for D-Bus backward compatibility and advertised via `GetCapabilitiesJSON`
        // (`"displayRefreshRateSupported": false`).
        false
    }

    fn get_prime_state(&self) -> String {
        self.get_prime_state_impl()
    }

    fn get_driver_health_json(&self) -> String {
        self.get_driver_health_json_impl()
    }

    fn get_mux_state_json(&self) -> String {
        self.get_mux_state_json_impl()
    }

    fn set_mux_boot_mode(&self, mode: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            || self.set_mux_boot_mode_impl(mode),
        )
        .unwrap_or(false)
    }

    fn tuxedo_wmi_available(&self) -> bool {
        self.platform.is_available()
    }

    fn fan_hwmon_available(&self) -> bool {
        self.capabilities.device.number_of_fans > 0
    }

    fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
        self.get_fan_data_for_index(0)
    }

    fn get_fan_data_gpu1(&self) -> HashMap<String, OwnedValue> {
        self.get_fan_data_for_index(1)
    }

    fn get_fan_data_gpu2(&self) -> HashMap<String, OwnedValue> {
        self.get_fan_data_for_index(2)
    }

    fn webcam_sw_available(&self) -> bool {
        self.webcam_sw_available_impl()
    }

    fn get_webcam_sw_status(&self) -> bool {
        if !self.webcam_sw_available_impl()
            || self.is_ec_poisoned()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return false;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return false;
        };
        if self.is_ec_poisoned()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return false;
        }
        self.platform.read_webcam().unwrap_or(false)
    }

    fn set_webcam(&self, enabled: bool) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self
                .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .is_err()
            {
                return false;
            }
            let prev_hw = self.snapshot_unmanaged_webcam_baseline(0);
            if self
                .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .is_err()
            {
                return false;
            }
            if !self.set_webcam_internal(enabled) {
                return false;
            }
            let (persisted, durability_unknown) = self
                .persist_active_profile_and_settings_deferred(
                    |_| {},
                    |prof| {
                        prof.webcam.use_status = true;
                        prof.webcam.status = enabled;
                    },
                );
            if !persisted {
                let rollback_failed = if self.rollback_aborted() {
                    true
                } else if let Some(prev_enabled) = prev_hw {
                    self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
                    let rb_res = self.platform.set_webcam(prev_enabled);
                    self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
                    if let Err(err) = rb_res {
                        tracing::warn!(
                            prev_enabled,
                            error = %err,
                            "set_webcam: failed rolling back hardware webcam state"
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    true
                };
                {
                    let mut baselines = self.lock_mutex(&self.in_flight_webcam_baselines);
                    *self.lock_mutex(&self.last_direct_webcam) =
                        if !rollback_failed { prev_hw } else { None };
                    self.webcam_direct_commit_seq.fetch_add(1, Ordering::SeqCst);
                    if !rollback_failed {
                        if let Some(prev) = prev_hw {
                            for (_, base) in baselines.iter_mut() {
                                *base = prev;
                            }
                        } else {
                            baselines.clear();
                        }
                    } else {
                        baselines.clear();
                    }
                }
                drop(_reconcile_guard);
                if durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                if rollback_failed
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    self.set_mode_reapply_pending(true);
                    self.facade.state_store().commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                        }
                    });
                }
                return false;
            }
            let (changed, updated) = {
                let mut active = self.write_rw(&self.active_profile);
                let prev = active.webcam.clone();
                active.webcam.use_status = true;
                active.webcam.status = enabled;
                let changed = active.webcam != prev;
                (changed, active.clone())
            };
            self.sync_latest_committed_profile(&updated);
            {
                let mut latest = self.lock_mutex(&self.latest_committed_profile);
                if let Some(ref mut rec) = *latest {
                    rec.hw_webcam = Some(enabled);
                }
            }
            {
                let mut baselines = self.lock_mutex(&self.in_flight_webcam_baselines);
                *self.lock_mutex(&self.last_direct_webcam) = Some(enabled);
                self.webcam_direct_commit_seq.fetch_add(1, Ordering::SeqCst);
                for (_, base) in baselines.iter_mut() {
                    *base = enabled;
                }
            }
            if changed && !durability_unknown && !self.is_tx_journal_blocked() {
                self.emit_profile_changed(&updated);
            }
            drop(_reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            !self.is_tx_journal_blocked()
        })
        .unwrap_or(false)
    }

    fn get_display_brightness(&self) -> i32 {
        self.get_display_brightness_impl()
    }

    fn get_keyboard_backlight_control_supported(&self) -> bool {
        {
            let ctrl = self.lock_mutex(&self.keyboard_ctrl);
            if ctrl.is_available() {
                return true;
            }
        }
        if !self.is_hid_lighting_poisoned()
            && !self.is_ec_poisoned()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.write_aborted_by_shutdown()
        {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
                if !ctrl.is_available()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_ec_poisoned()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.write_aborted_by_shutdown()
                {
                    let _ = ctrl.init();
                }
                return ctrl.is_available();
            }
        }
        self.lock_mutex(&self.keyboard_ctrl).is_available()
    }

    fn set_display_brightness(&self, brightness: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                if self
                    .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                    .is_err()
                    || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                {
                    return false;
                }
                if !self.set_display_brightness_internal(brightness) {
                    return false;
                }
                {
                    let mut latest = self.lock_mutex(&self.latest_committed_profile);
                    if let Some(ref mut rec) = *latest {
                        rec.hw_brightness = Some(brightness);
                    }
                }
                {
                    let mut baselines = self.lock_mutex(&self.in_flight_brightness_baselines);
                    *self.lock_mutex(&self.last_direct_brightness) = Some(brightness);
                    self.brightness_direct_commit_seq
                        .fetch_add(1, Ordering::SeqCst);
                    for (_, base) in baselines.iter_mut() {
                        *base = brightness;
                    }
                }
                true
            },
        )
        .unwrap_or(false)
    }

    fn get_dgpu_info_values_json(&self) -> String {
        self.get_dgpu_info_values_json_impl()
    }

    fn get_igpu_info_values_json(&self) -> String {
        self.get_igpu_info_values_json_impl()
    }

    fn get_cpu_power_values_json(&self) -> String {
        const DISABLED_CPU_POWER_JSON: &str = r#"{"powerDraw":-1.0}"#;
        if !self.sensor_data_collection.load(Ordering::SeqCst) {
            return DISABLED_CPU_POWER_JSON.to_string();
        }
        #[derive(serde::Serialize)]
        struct CpuPowerValues<'a> {
            #[serde(rename = "powerDraw")]
            power_draw: f64,
            #[serde(rename = "maxPowerLimit", skip_serializing_if = "Option::is_none")]
            max_power_limit: Option<f64>,
            #[serde(rename = "pl1W", skip_serializing_if = "Option::is_none")]
            pl1_w: Option<i32>,
            #[serde(rename = "pl2W", skip_serializing_if = "Option::is_none")]
            pl2_w: Option<i32>,
            #[serde(rename = "pl4W", skip_serializing_if = "Option::is_none")]
            pl4_w: Option<i32>,
            #[serde(rename = "tccLimitC", skip_serializing_if = "Option::is_none")]
            tcc_limit_c: Option<i32>,
            #[serde(rename = "pmscMode", skip_serializing_if = "Option::is_none")]
            pmsc_mode: Option<&'a str>,
        }
        let (power_draw, max_power_limit) =
            if let Some(ref snap) = *self.read_rw(&self.latest_telemetry) {
                (
                    snap.cpu.power_w.filter(|v| v.is_finite()).unwrap_or(-1.0),
                    snap.cpu.max_power_limit_w.filter(|v| v.is_finite()),
                )
            } else {
                (-1.0, None)
            };
        let mut payload = CpuPowerValues {
            power_draw,
            max_power_limit,
            pl1_w: None,
            pl2_w: None,
            pl4_w: None,
            tcc_limit_c: None,
            pmsc_mode: None,
        };
        if self.platform.is_available()
            && !self.is_ec_poisoned()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.write_aborted_by_shutdown()
        {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                let hw_ok = || {
                    !self.is_ec_poisoned()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && !self.write_aborted_by_shutdown()
                };
                if hw_ok() {
                    let ch = self.capabilities.tdp_channels;
                    if ch > 0 {
                        payload.pl1_w = self.platform.read_tdp(0).ok();
                    }
                    if ch > 1 && hw_ok() {
                        payload.pl2_w = self.platform.read_tdp(1).ok();
                    }
                    if ch > 2 && hw_ok() {
                        payload.pl4_w = self.platform.read_tdp(2).ok();
                    }
                    if hw_ok() {
                        if let Ok(tcc_offset) = self.platform.read_tcc_offset() {
                            payload.tcc_limit_c = Some(i32::from(105u8.saturating_sub(tcc_offset)));
                        }
                    }
                    if hw_ok() {
                        payload.pmsc_mode = self.read_pmsc_mode_label();
                    }
                }
            }
        }
        serde_json::to_string(&payload).unwrap_or_else(|_| DISABLED_CPU_POWER_JSON.to_string())
    }

    fn consume_mode_reapply_pending(&self) -> bool {
        let mut notice = self.lock_mutex(&self.mode_reapply_notice_pending);
        let prev = *notice;
        if prev {
            *notice = false;
            self.emit_signal(DbusSignalEvent::ModeReapplyPendingChanged { pending: false });
        }
        prev
    }

    fn get_active_profile_json(&self) -> String {
        let p = self.read_rw(&self.active_profile);
        serde_json::to_string(&*p).unwrap_or_else(|_| "{}".to_string())
    }

    fn get_power_state(&self) -> String {
        // F-35: Keep OffloadLane::Read strictly read-only (no `hw_reconcile_lock`, no hardware
        // mutations). Prune expired power requests in memory and wake the background power worker
        // asynchronously for hardware reconciliation.
        if self.expire_due_power_requests() {
            self.notify_power_event();
        }
        self.current_decision_state_for(self.detect_physical_power_source())
            .profile_state
            .as_str()
            .to_string()
    }

    fn get_power_policy_json(&self) -> String {
        // F-35 / W3-P2-10: Strictly read-only on OffloadLane::Read and redacted so
        // unprivileged Read callers cannot see other users' owner/name/reason strings.
        if self.expire_due_power_requests() {
            self.notify_power_event();
        }
        let phys_src = self.detect_physical_power_source();
        let wc_connected = self.water_cooler_connected.load(Ordering::SeqCst);
        self.read_rw(&self.power_policy)
            .evaluate_redacted(phys_src, wc_connected)
            .status
            .to_string()
    }

    fn get_power_device_settings_json(&self) -> String {
        self.power_devices.settings().to_string()
    }

    fn get_power_device_status_json(&self) -> String {
        self.power_devices.status().to_string()
    }

    fn set_power_device_settings_json(&self, json_str: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let ok = self.set_power_device_settings_json_impl(json_str);
        if ok {
            self.client_mutated_power_devices
                .store(true, Ordering::SeqCst);
        }
        ok
    }

    fn scan_power_devices(&self) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.scan_power_devices_impl()
    }

    fn get_lightbar_settings_json(&self) -> String {
        let val = self.lock_mutex(&self.lightbar_ctrl).settings_json();
        val.to_string()
    }

    fn get_lightbar_status_json(&self) -> String {
        let val = self.lock_mutex(&self.lightbar_ctrl).status_json();
        val.to_string()
    }

    fn get_hardware_boot_lighting_json(&self) -> String {
        self.get_hardware_boot_lighting_json_impl()
    }

    fn save_hardware_boot_lighting_json(&self, json_str: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            || self.save_hardware_boot_lighting_json_impl(json_str),
        )
        .unwrap_or(false)
    }

    fn set_lightbar_settings_json(&self, json_str: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let ok = self
            .run_arbited_write(
                HardwareDomain::HidLighting,
                ArbiterPriority::P2Interactive,
                || self.set_lightbar_settings_json_impl(json_str),
            )
            .unwrap_or(false);
        if ok {
            self.client_mutated_lightbar.store(true, Ordering::SeqCst);
        }
        ok
    }

    fn trigger_lightbar_animation(&self, force: bool) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if self.is_vendor_unsupported() {
                    return false;
                }
                let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                if self
                    .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                    .is_err()
                    || self.is_hid_lighting_poisoned()
                {
                    self.lightbar_animating.store(false, Ordering::SeqCst);
                    return false;
                }
                let started = if force {
                    lb.trigger(true)
                } else {
                    lb.set_dnd_active(false);
                    match lb.trigger_notification() {
                        Ok(started) => started,
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "Desktop notification lightbar trigger failed"
                            );
                            false
                        }
                    }
                };
                self.set_lightbar_animating(lb.is_animating());
                started
            },
        )
        .unwrap_or(false)
    }

    fn trigger_lightbar_notification(&self, dnd_active: bool) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if self.is_vendor_unsupported() {
                    return false;
                }
                let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                if self
                    .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                    .is_err()
                    || self.is_hid_lighting_poisoned()
                {
                    self.lightbar_animating.store(false, Ordering::SeqCst);
                    return false;
                }
                struct DndResetGuard<'a>(&'a mut ucc_lighting::LightbarController);
                impl Drop for DndResetGuard<'_> {
                    fn drop(&mut self) {
                        self.0.set_dnd_active(false);
                    }
                }
                lb.set_dnd_active(dnd_active);
                let dnd_guard = DndResetGuard(&mut lb);
                let started = match dnd_guard.0.trigger_notification() {
                    Ok(started) => started,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Desktop notification lightbar trigger failed"
                        );
                        false
                    }
                };
                drop(dnd_guard);
                self.set_lightbar_animating(lb.is_animating());
                started
            },
        )
        .unwrap_or(false)
    }

    fn set_manual_power_mode(&self, mode_val: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            if self
                .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .is_err()
            {
                return false;
            }
            let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
            let ok = self.write_rw(&self.power_policy).set_manual_mode(mode_val);
            if ok {
                self.reconcile_power_state(false);
            }
            ok
        })
        .unwrap_or(false)
    }

    fn register_power_request(&self, name: &str, reason: &str, mode_val: &str) -> bool {
        self.register_power_request_with_sender("local", name, reason, mode_val)
    }

    fn register_power_request_with_sender(
        &self,
        sender: &str,
        name: &str,
        reason: &str,
        mode_val: &str,
    ) -> bool {
        self.register_power_request_with_sender_and_ttl(sender, name, reason, mode_val, None)
    }

    fn unregister_power_request(&self, name: &str) -> bool {
        self.unregister_power_request_with_sender("local", name)
    }

    fn unregister_power_request_with_sender(&self, sender: &str, name: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            if self
                .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .is_err()
            {
                return false;
            }
            let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
            let owner = if sender.is_empty() { "local" } else { sender };
            let ok = {
                let mut policy = self.write_rw(&self.power_policy);
                {
                    let mut expiries = self.lock_mutex(&self.power_request_expiries);
                    expiries.remove(&(owner.to_string(), name.to_string()));
                    let next = expiries.values().copied().min().unwrap_or(u64::MAX);
                    self.next_power_request_expiry_ns
                        .store(next, Ordering::Release);
                }
                policy.unregister_request(owner, name)
            };
            if ok {
                self.reconcile_power_state(false);
            }
            ok
        })
        .unwrap_or(false)
    }

    fn set_temp_profile(&self, profile_name: &str) -> bool {
        if !profile_name.trim().is_empty() && !self.is_dbus_session_lease_admitted() {
            return false;
        }
        self.set_temp_profile_with_resume(profile_name, false)
    }

    fn set_active_profile(&self, id: &str) -> bool {
        let gate = self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal);
        if gate.is_err() || !self.gate_profile_switch() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
        for _ in 0..3 {
            if self.facade.active_temp_profile_lease_target().is_some() {
                return false;
            }
            let prof = {
                let settings = self.read_rw(&self.settings);
                settings.get_profile_or_builtin(id).cloned()
            };
            let Some(prof) = prof else {
                return false;
            };
            let state_key = self.get_power_state();
            let updates = [(state_key.clone(), prof.id.clone())];
            match self.apply_profile_internal(
                &prof,
                true,
                Some(&updates),
                Some(&state_key),
                None,
                Some(&prof),
                TempProfileOp::Clear,
            ) {
                // By contract (daemon_concurrency_and_faults stress_2/stress_5): a superseded
                // profile switch that reconciled cleanly to the newer committed profile returns
                // true rather than surfacing a spurious error to clients.
                ApplyOutcome::Committed | ApplyOutcome::SupersededReconciled => return true,
                ApplyOutcome::StaleRevision => continue,
                ApplyOutcome::Failed | ApplyOutcome::OutcomeUnknown => return false,
            }
        }
        false
    }

    fn apply_profile(&self, profile_json: &str) -> bool {
        let gate = self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal);
        if gate.is_err() || !self.gate_profile_switch() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if profile_json.len() > MAX_DBUS_JSON_PAYLOAD_BYTES {
            return false;
        }
        let Ok(profile) = serde_json::from_str::<UccProfile>(profile_json) else {
            return false;
        };
        if self.facade.active_temp_profile_lease_target().is_some() {
            return false;
        }
        let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
        let initial_state = self.get_power_state();
        match self.apply_profile_internal(
            &profile,
            true,
            None,
            Some(&initial_state),
            None,
            None,
            TempProfileOp::Clear,
        ) {
            // By contract (daemon_concurrency_and_faults stress_2/stress_5): clean superseded
            // reconciliation succeeds rather than erroring.
            ApplyOutcome::Committed | ApplyOutcome::SupersededReconciled => true,
            ApplyOutcome::StaleRevision | ApplyOutcome::Failed | ApplyOutcome::OutcomeUnknown => {
                false
            }
        }
    }

    fn get_profiles_json(&self) -> String {
        let settings = self.read_rw(&self.settings);
        let mut list: Vec<&UccProfile> = settings.profiles.values().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
    }

    fn get_custom_profiles_json(&self) -> String {
        let settings = self.read_rw(&self.settings);
        let mut list: Vec<&UccProfile> = settings
            .profiles
            .values()
            .filter(|p| !is_builtin_profile_id(&p.id))
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
    }

    fn set_fan_profile_cpu(&self, points_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_legacy_fan_curves_mutation(|| self.set_fan_profile_cpu_impl(points_json))
    }

    fn set_fan_profile_dgpu(&self, points_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_legacy_fan_curves_mutation(|| self.set_fan_profile_dgpu_impl(points_json))
    }

    fn apply_fan_profiles(&self, fan_profiles_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_legacy_fan_curves_mutation(|| {
            self.apply_fan_profiles_legacy_impl(fan_profiles_json)
        })
    }

    fn revert_fan_profiles(&self) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let reverted =
            self.run_legacy_fan_curves_mutation(|| self.revert_fan_profiles_legacy_impl());
        if reverted && self.water_cooler_enabled.load(Ordering::SeqCst) {
            self.replay_active_cooler_profile();
        }
        reverted
    }

    fn has_temporary_fan_curves(&self) -> bool {
        self.has_temporary_fan_curves_impl()
    }

    fn get_default_profiles_json(&self) -> String {
        static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        CACHED
            .get_or_init(|| {
                serde_json::to_string(&[
                    default_quiet_profile(),
                    default_office_profile(),
                    default_high_performance_profile(),
                    default_max_energy_save_profile(),
                ])
                .unwrap_or_else(|_| "[]".to_string())
            })
            .clone()
    }

    fn get_cpu_frequency_limits_json(&self) -> String {
        let cpu_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsCpu)
        };
        if cpu_blocked() {
            return "{}".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "{}".to_string();
        };
        if cpu_blocked() {
            return "{}".to_string();
        }
        let Some(first) = self.first_online_cpu_dir() else {
            return "{}".to_string();
        };
        let cpufreq = first.join("cpufreq");
        let min_khz = self
            .sysfs
            .read(&cpufreq.join("cpuinfo_min_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        let max_khz = self
            .sysfs
            .read(&cpufreq.join("cpuinfo_max_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        match (min_khz, max_khz) {
            (Some(min), Some(max)) => json!({ "min": min, "max": max }).to_string(),
            (Some(min), None) => json!({ "min": min }).to_string(),
            (None, Some(max)) => json!({ "max": max }).to_string(),
            (None, None) => "{}".to_string(),
        }
    }

    fn get_default_values_profile_json(&self) -> String {
        static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        CACHED
            .get_or_init(|| {
                serde_json::to_string(&default_office_profile())
                    .unwrap_or_else(|_| "{}".to_string())
            })
            .clone()
    }

    fn add_custom_profile(&self, profile_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx, || {
            self.persist_or_reapply_custom_profile(profile_json, false)
        })
        .unwrap_or(false)
    }

    fn save_custom_profile(&self, profile_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx, || {
            self.persist_or_reapply_custom_profile(profile_json, false)
        })
        .unwrap_or(false)
    }

    fn delete_custom_profile(&self, profile_id: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        let (deleted, reconcile_leases) =
            self.delete_custom_profile_without_lease_reconcile(profile_id);
        if reconcile_leases && !self.write_aborted_by_shutdown() {
            self.reconcile_expired_temp_profile_leases();
        }
        deleted
    }

    fn update_custom_profile(&self, profile_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        // Admission-only gate: newer `update_custom_profile` must supersede in-flight updates.
        if !self.ensure_arbiter_admitted(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx) {
            return false;
        }
        self.persist_or_reapply_custom_profile(profile_json, true)
    }

    fn get_fan_profile(&self, name: &str) -> String {
        let builtins = builtin_fan_profiles_cached();
        if let Some(fp) = builtins
            .iter()
            .find(|fp| fp.id == name)
            .or_else(|| builtins.iter().find(|fp| fp.name == name))
        {
            return serde_json::to_string(fp).unwrap_or_else(|_| "{}".to_string());
        }
        let custom = self.read_rw(&self.custom_fan_profiles);
        custom
            .get(name)
            .or_else(|| custom.values().find(|fp| fp.name == name))
            .and_then(|fp| serde_json::to_string(fp).ok())
            .unwrap_or_else(|| "{}".to_string())
    }

    fn get_fan_profile_names(&self) -> String {
        static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        CACHED
            .get_or_init(|| {
                let entries: Vec<Value> = builtin_fan_profiles_cached()
                    .iter()
                    .map(|fp| json!({ "id": fp.id, "name": fp.name }))
                    .collect();
                serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
            })
            .clone()
    }

    fn set_fan_profile(&self, name: &str, json_str: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            self.save_custom_fan_profile_impl(name, name, json_str)
        })
        .unwrap_or(false)
    }

    fn get_settings_json(&self) -> String {
        #[derive(serde::Serialize)]
        struct SettingsWithCaps<'a> {
            #[serde(flatten)]
            settings: &'a ucc_config::UccSettings,
            #[serde(rename = "hwpDynamicBoostSupported")]
            hwp_dynamic_boost_supported: bool,
            #[serde(rename = "waterCoolerSupported")]
            water_cooler_supported: bool,
            #[serde(rename = "ctgpSupported")]
            ctgp_supported: bool,
        }
        let settings = self.read_rw(&self.settings);
        let has_cap_collision = settings.extra.contains_key("hwpDynamicBoostSupported")
            || settings.extra.contains_key("waterCoolerSupported")
            || settings.extra.contains_key("ctgpSupported");
        if !has_cap_collision {
            let wrapped = SettingsWithCaps {
                settings: &settings,
                hwp_dynamic_boost_supported: self.capabilities.device.hwp_dynamic_boost_supported,
                water_cooler_supported: self.capabilities.device.water_cooler_supported,
                ctgp_supported: self.capabilities.device.ctgp_supported,
            };
            return serde_json::to_string_pretty(&wrapped).unwrap_or_else(|_| "{}".to_string());
        }
        let Ok(mut val) = serde_json::to_value(&*settings) else {
            return "{}".to_string();
        };
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "hwpDynamicBoostSupported".to_string(),
                json!(self.capabilities.device.hwp_dynamic_boost_supported),
            );
            obj.insert(
                "waterCoolerSupported".to_string(),
                json!(self.capabilities.device.water_cooler_supported),
            );
            obj.insert(
                "ctgpSupported".to_string(),
                json!(self.capabilities.device.ctgp_supported),
            );
        }
        serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
    }

    fn set_state_map(&self, state: &str, profile_id: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            let Ok(parsed) = state.parse::<ProfileState>() else {
                return false;
            };
            let key = parsed.as_str().to_string();
            if profile_id.trim().is_empty() {
                let mut base_changed = false;
                let mut pending_base_sync: Option<(String, u64, u64)> = None;
                let (cleared_opt, dur_unknown) = self.update_settings_with_commit_deferred(
                    |s| {
                        if self.is_tx_journal_blocked()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || !self.allows_runtime_mutation()
                        {
                            return None;
                        }
                        s.state_map.remove(&key);
                        Some(())
                    },
                    || {
                        let next_base = self.base_profile_id_for_current_power_state();
                        let pre_snap = self.facade.state_store().load();
                        base_changed = next_base != pre_snap.desired.base_profile_id;
                        let has_active_override =
                            self.facade.active_temp_profile_lease_target().is_some()
                                || self.read_rw(&self.temp_profile_name).is_some()
                                || pre_snap.desired.active_profile_id
                                    != pre_snap.desired.base_profile_id;
                        let sync_seq = self
                            .base_profile_sync_seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1);
                        if base_changed && has_active_override && !self.is_tx_journal_blocked() {
                            let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                            pending_base_sync = Some((next_base, commit_epoch, sync_seq));
                        }
                    },
                );
                if dur_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                let cleared = cleared_opt.is_some() && !dur_unknown;
                if cleared {
                    if let Some((next_base, commit_epoch, sync_seq)) = pending_base_sync {
                        if !self.is_tx_journal_blocked() {
                            let _ = self.facade.state_store().try_commit_transition_result(
                                None,
                                |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst)
                                        != commit_epoch
                                        || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                            != sync_seq
                                    {
                                        return Err(());
                                    }
                                    let mut changed = false;
                                    if st.desired.base_profile_id != next_base {
                                        st.desired.base_profile_id = next_base.clone();
                                        changed = true;
                                    }
                                    if let Some(live_lease) =
                                        self.facade.active_temp_profile_lease_target()
                                    {
                                        if st.desired.active_profile_id != live_lease {
                                            st.desired.active_profile_id = live_lease;
                                            changed = true;
                                        }
                                    }
                                    if changed {
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                },
                            );
                        }
                    }
                    if self.expire_due_power_requests() {
                        self.notify_power_event();
                    }
                    let dec = self.current_decision();
                    if base_changed
                        || dec.profile_state.as_str() == key.as_str()
                        || dec.effective.as_str() == key.as_str()
                    {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.notify_power_event();
                    }
                }
                return cleared && !self.is_tx_journal_blocked();
            }
            let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
            for _ in 0..3 {
                let resolved = {
                    let s = self.read_rw(&self.settings);
                    s.get_profile_or_builtin(profile_id).cloned()
                };
                let Some(prof) = resolved else {
                    return false;
                };
                if prof.validate().is_err() {
                    return false;
                }
                let updates = [(key.clone(), prof.id.clone())];
                if self.get_power_state() == key
                    && self.facade.active_temp_profile_lease_target().is_none()
                {
                    match self.apply_profile_internal(
                        &prof,
                        true,
                        Some(&updates),
                        Some(&key),
                        None,
                        Some(&prof),
                        TempProfileOp::Clear,
                    ) {
                        ApplyOutcome::Committed => return true,
                        ApplyOutcome::StaleRevision => continue,
                        ApplyOutcome::SupersededReconciled
                        | ApplyOutcome::Failed
                        | ApplyOutcome::OutcomeUnknown => return false,
                    }
                } else {
                    let mut base_changed = false;
                    let mut pending_base_sync: Option<(String, u64, u64)> = None;
                    let (updated_opt, dur_unknown) = self.update_settings_with_commit_deferred(
                        |s| {
                            if self.is_tx_journal_blocked()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || !self.allows_runtime_mutation()
                                || s.get_profile_or_builtin(&prof.id).is_none()
                            {
                                return None;
                            }
                            s.state_map.insert(key.clone(), prof.id.clone());
                            Some(())
                        },
                        || {
                            let next_base = self.base_profile_id_for_current_power_state();
                            let pre_snap = self.facade.state_store().load();
                            base_changed = next_base != pre_snap.desired.base_profile_id;
                            let has_active_override =
                                self.facade.active_temp_profile_lease_target().is_some()
                                    || self.read_rw(&self.temp_profile_name).is_some()
                                    || pre_snap.desired.active_profile_id
                                        != pre_snap.desired.base_profile_id;
                            let sync_seq = self
                                .base_profile_sync_seq
                                .fetch_add(1, Ordering::SeqCst)
                                .wrapping_add(1);
                            if base_changed && has_active_override && !self.is_tx_journal_blocked()
                            {
                                let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                                pending_base_sync = Some((next_base, commit_epoch, sync_seq));
                            }
                        },
                    );
                    if dur_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    let updated = updated_opt.is_some() && !dur_unknown;
                    if updated {
                        if let Some((next_base, commit_epoch, sync_seq)) = pending_base_sync {
                            if !self.is_tx_journal_blocked() {
                                let _ = self.facade.state_store().try_commit_transition_result(
                                    None,
                                    |st| {
                                        if self.profile_commit_epoch.load(Ordering::SeqCst)
                                            != commit_epoch
                                            || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                                != sync_seq
                                        {
                                            return Err(());
                                        }
                                        let mut changed = false;
                                        if st.desired.base_profile_id != next_base {
                                            st.desired.base_profile_id = next_base.clone();
                                            changed = true;
                                        }
                                        if let Some(live_lease) =
                                            self.facade.active_temp_profile_lease_target()
                                        {
                                            if st.desired.active_profile_id != live_lease {
                                                st.desired.active_profile_id = live_lease;
                                                changed = true;
                                            }
                                        }
                                        if changed {
                                            Ok(())
                                        } else {
                                            Err(())
                                        }
                                    },
                                );
                            }
                        }
                    }
                    if updated && base_changed {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.notify_power_event();
                    }
                    return updated && !self.is_tx_journal_blocked();
                }
            }
            false
        })
        .unwrap_or(false)
    }

    fn set_batch_state_map(&self, state_map_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        if state_map_json.len() > MAX_STATE_MAP_JSON_BYTES {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            use serde::Deserializer;
            struct UniqueStateMapVisitor;
            impl<'de> serde::de::Visitor<'de> for UniqueStateMapVisitor {
                type Value = Vec<(String, String)>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a JSON object with unique string keys and string values")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut access: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut seen = std::collections::HashSet::new();
                    let mut out = Vec::new();
                    while let Some((k, v)) = access.next_entry::<String, String>()? {
                        if !seen.insert(k.clone()) {
                            return Err(serde::de::Error::custom("duplicate state_map key"));
                        }
                        out.push((k, v));
                    }
                    Ok(out)
                }
            }
            let mut deserializer = serde_json::Deserializer::from_str(state_map_json);
            let Ok(map) = deserializer.deserialize_map(UniqueStateMapVisitor) else {
                return false;
            };
            if deserializer.end().is_err() {
                return false;
            }
            let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
            for _ in 0..3 {
                let mut updates: Vec<(String, String)> = Vec::with_capacity(map.len());
                let mut resolved_profiles: Vec<(String, UccProfile)> =
                    Vec::with_capacity(map.len());
                let mut seen_keys: std::collections::HashSet<String> =
                    std::collections::HashSet::with_capacity(map.len());
                {
                    let s = self.read_rw(&self.settings);
                    for (k, v) in &map {
                        let Ok(st) = k.parse::<ProfileState>() else {
                            return false;
                        };
                        let key = st.as_str().to_string();
                        if !seen_keys.insert(key.clone()) {
                            return false;
                        }
                        if v.trim().is_empty() {
                            updates.push((key, String::new()));
                            continue;
                        }
                        let Some(prof) = s.get_profile_or_builtin(v).cloned() else {
                            return false;
                        };
                        if prof.validate().is_err() {
                            return false;
                        }
                        updates.push((key.clone(), prof.id.clone()));
                        resolved_profiles.push((key, prof));
                    }
                }
                let cur_state = self.get_power_state();
                let active_prof_for_hw = if self.facade.active_temp_profile_lease_target().is_none()
                {
                    resolved_profiles
                        .into_iter()
                        .find(|(k, _)| k == &cur_state)
                        .map(|(_, p)| p)
                } else {
                    None
                };
                if let Some(active_prof) = active_prof_for_hw {
                    match self.apply_profile_internal(
                        &active_prof,
                        true,
                        Some(&updates),
                        Some(&cur_state),
                        None,
                        Some(&active_prof),
                        TempProfileOp::Clear,
                    ) {
                        ApplyOutcome::Committed => return true,
                        ApplyOutcome::StaleRevision => continue,
                        ApplyOutcome::SupersededReconciled
                        | ApplyOutcome::Failed
                        | ApplyOutcome::OutcomeUnknown => return false,
                    }
                } else {
                    let mut base_changed = false;
                    let mut pending_base_sync: Option<(String, u64, u64)> = None;
                    let (updated_opt, dur_unknown) = self.update_settings_with_commit_deferred(
                        |s| {
                            if self.is_tx_journal_blocked()
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || !self.allows_runtime_mutation()
                                || updates.iter().any(|(_, prof_id)| {
                                    !prof_id.is_empty()
                                        && s.get_profile_or_builtin(prof_id).is_none()
                                })
                            {
                                return None;
                            }
                            for (k, prof_id) in &updates {
                                if prof_id.is_empty() {
                                    s.state_map.remove(k);
                                } else {
                                    s.state_map.insert(k.clone(), prof_id.clone());
                                }
                            }
                            Some(())
                        },
                        || {
                            let next_base = self.base_profile_id_for_current_power_state();
                            let pre_snap = self.facade.state_store().load();
                            base_changed = next_base != pre_snap.desired.base_profile_id;
                            let has_active_override =
                                self.facade.active_temp_profile_lease_target().is_some()
                                    || self.read_rw(&self.temp_profile_name).is_some()
                                    || pre_snap.desired.active_profile_id
                                        != pre_snap.desired.base_profile_id;
                            let sync_seq = self
                                .base_profile_sync_seq
                                .fetch_add(1, Ordering::SeqCst)
                                .wrapping_add(1);
                            if base_changed && has_active_override && !self.is_tx_journal_blocked()
                            {
                                let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                                pending_base_sync = Some((next_base, commit_epoch, sync_seq));
                            }
                        },
                    );
                    if dur_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    let updated = updated_opt.is_some() && !dur_unknown;
                    if updated {
                        if let Some((next_base, commit_epoch, sync_seq)) = pending_base_sync {
                            if !self.is_tx_journal_blocked() {
                                let _ = self.facade.state_store().try_commit_transition_result(
                                    None,
                                    |st| {
                                        if self.profile_commit_epoch.load(Ordering::SeqCst)
                                            != commit_epoch
                                            || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                                != sync_seq
                                        {
                                            return Err(());
                                        }
                                        let mut changed = false;
                                        if st.desired.base_profile_id != next_base {
                                            st.desired.base_profile_id = next_base.clone();
                                            changed = true;
                                        }
                                        if let Some(live_lease) =
                                            self.facade.active_temp_profile_lease_target()
                                        {
                                            if st.desired.active_profile_id != live_lease {
                                                st.desired.active_profile_id = live_lease;
                                                changed = true;
                                            }
                                        }
                                        if changed {
                                            Ok(())
                                        } else {
                                            Err(())
                                        }
                                    },
                                );
                            }
                        }
                        let dec = self.current_decision();
                        let cleared_active = updates.iter().any(|(k, prof_id)| {
                            prof_id.is_empty()
                                && (k == &cur_state
                                    || k.as_str() == dec.profile_state.as_str()
                                    || k.as_str() == dec.effective.as_str())
                        });
                        if cleared_active || base_changed {
                            *self.lock_mutex(&self.last_applied_profile_state) = None;
                            self.notify_power_event();
                        }
                    }
                    return updated && !self.is_tx_journal_blocked();
                }
            }
            false
        })
        .unwrap_or(false)
    }

    fn odm_profiles_available(&self) -> Vec<String> {
        let avail = self.capabilities.perf_profiles_available;
        match self.capabilities.device.vendor {
            DeviceVendor::Clevo if avail > 0 => vec![
                "quiet".to_string(),
                "power_saving".to_string(),
                "performance".to_string(),
                "entertainment".to_string(),
            ],
            DeviceVendor::Uniwill if avail >= 2 => {
                let mut v = vec!["power_save".to_string(), "enthusiast".to_string()];
                if avail >= 3 {
                    v.push("overboost".to_string());
                }
                v
            }
            _ => Vec::new(),
        }
    }

    fn odm_power_limits_json(&self) -> String {
        let ec_blocked = || {
            self.write_aborted_by_shutdown()
                || self.is_ec_poisoned()
                || self.cooler_suspending.load(Ordering::SeqCst)
        };
        if ec_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if ec_blocked() {
            return "[]".to_string();
        }
        let mut entries = Vec::with_capacity(self.capabilities.tdp_channels);
        for idx in 0..self.capabilities.tdp_channels {
            if ec_blocked() {
                return "[]".to_string();
            }
            if let Ok((min_w, max_w)) = self.platform.read_tdp_limits(idx) {
                if ec_blocked() {
                    return "[]".to_string();
                }
                let cur = self.platform.read_tdp(idx).unwrap_or(-1);
                entries.push(json!({
                    "index": idx,
                    "min": min_w,
                    "max": max_w,
                    "current": cur,
                }));
            }
        }
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
    }

    fn get_keyboard_backlight_capabilities_json(&self) -> String {
        self.lock_mutex(&self.keyboard_ctrl).capabilities_json()
    }

    fn get_keyboard_backlight_states_json(&self) -> String {
        let needs_hydrate = {
            let ctrl = self.lock_mutex(&self.keyboard_ctrl);
            if !ctrl.current_states().is_empty() || !ctrl.is_available() {
                return ctrl.current_states_json();
            }
            true
        };
        if needs_hydrate
            && !self.is_hid_lighting_poisoned()
            && !self.is_ec_poisoned()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.write_aborted_by_shutdown()
        {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
                if ctrl.current_states().is_empty()
                    && ctrl.is_available()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_ec_poisoned()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.write_aborted_by_shutdown()
                {
                    ctrl.hydrate_from_hardware();
                }
                return ctrl.current_states_json();
            }
        }
        self.lock_mutex(&self.keyboard_ctrl).current_states_json()
    }

    fn set_keyboard_backlight_states_json(&self, keyboard_backlight_states_json: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let ok = self
            .run_arbited_write(
                HardwareDomain::HidLighting,
                ArbiterPriority::P2Interactive,
                || self.set_keyboard_backlight_states_json_impl(keyboard_backlight_states_json),
            )
            .unwrap_or(false);
        if ok {
            self.client_mutated_keyboard_backlight
                .store(true, Ordering::SeqCst);
        }
        ok
    }

    fn get_custom_keyboard_profiles_json(&self) -> String {
        let settings = self.read_rw(&self.settings);
        if let Some(ref map) = settings.custom_keyboard_profiles {
            let mut entries: Vec<&ucc_config::CustomKeyboardProfile> = map.values().collect();
            entries.sort_by(|a, b| a.id.cmp(&b.id));
            return serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
        }
        "[]".to_string()
    }

    fn save_custom_keyboard_profile(&self, id: &str, name: &str, json_str: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.save_custom_keyboard_profile_impl(id, name, json_str)
    }

    fn delete_custom_keyboard_profile(&self, id: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        let mut updated_active_after_delete: Option<UccProfile> = None;
        let unique_removed_name: std::cell::RefCell<(Option<String>, Vec<String>)> =
            std::cell::RefCell::new((None, Vec::new()));
        let (deleted_opt, durability_unknown) = self.update_settings_with_commit_deferred(
            |s| {
                if !self.allows_runtime_mutation() || self.cooler_suspending.load(Ordering::SeqCst)
                {
                    return None;
                }
                let removed = s
                    .custom_keyboard_profiles
                    .as_mut()
                    .and_then(|m| m.remove(id))?;
                let trimmed_name = removed.name.trim();
                let name_still_present = !trimmed_name.is_empty()
                    && s.custom_keyboard_profiles.as_ref().is_some_and(|m| {
                        m.values()
                            .any(|e| e.name.trim().eq_ignore_ascii_case(trimmed_name))
                    });
                let colliding_keys: Vec<String> = if trimmed_name.is_empty() {
                    Vec::new()
                } else {
                    s.custom_keyboard_profiles
                        .as_ref()
                        .map(|m| {
                            m.keys()
                                .filter(|k| k.trim().eq_ignore_ascii_case(trimmed_name))
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let removed_name = (!trimmed_name.is_empty() && !name_still_present)
                    .then(|| trimmed_name.to_string());
                let matches_removed = |val: &str| {
                    let t = val.trim();
                    t == id
                        || (removed_name
                            .as_deref()
                            .is_some_and(|n| t.eq_ignore_ascii_case(n))
                            && !colliding_keys.iter().any(|k| k == t))
                };
                for prof in s.profiles.values_mut() {
                    if prof
                        .selected_keyboard_profile
                        .as_deref()
                        .is_some_and(matches_removed)
                    {
                        prof.selected_keyboard_profile = None;
                    }
                    if matches_removed(&prof.keyboard.keyboard_profile_id) {
                        prof.keyboard.keyboard_profile_id.clear();
                    }
                }
                *unique_removed_name.borrow_mut() = (removed_name, colliding_keys);
                Some(())
            },
            || {
                let removed_info = unique_removed_name.borrow();
                let (ref removed_name, ref colliding_keys) = *removed_info;
                let matches_removed = |val: &str| {
                    let t = val.trim();
                    t == id
                        || (removed_name
                            .as_deref()
                            .is_some_and(|n| t.eq_ignore_ascii_case(n))
                            && !colliding_keys.iter().any(|k| k == t))
                };
                let mut active = self.write_rw(&self.active_profile);
                let mut active_changed = false;
                if active
                    .selected_keyboard_profile
                    .as_deref()
                    .is_some_and(matches_removed)
                {
                    active.selected_keyboard_profile = None;
                    active_changed = true;
                }
                if matches_removed(&active.keyboard.keyboard_profile_id) {
                    active.keyboard.keyboard_profile_id.clear();
                    active_changed = true;
                }
                let updated = active_changed.then(|| active.clone());
                drop(active);
                if let Some(ref prof) = updated {
                    self.sync_latest_committed_profile(prof);
                }
                updated_active_after_delete = updated;
            },
        );
        let deleted = deleted_opt.is_some();
        if deleted && !durability_unknown && !self.is_tx_journal_blocked() {
            if let Some(ref prof) = updated_active_after_delete {
                self.emit_profile_changed(prof);
            }
        }
        drop(_reconcile_guard);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        deleted && !self.is_tx_journal_blocked()
    }

    fn get_custom_fan_profiles_json(&self) -> String {
        let settings = self.read_rw(&self.settings);
        if let Some(ref map) = settings.custom_fan_profiles {
            let mut entries: Vec<&ucc_config::CustomFanProfile> = map.values().collect();
            entries.sort_by(|a, b| a.id.cmp(&b.id));
            return serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
        }
        "[]".to_string()
    }

    fn save_custom_fan_profile(&self, id: &str, name: &str, json_str: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            self.save_custom_fan_profile_impl(id, name, json_str)
        })
        .unwrap_or(false)
    }

    fn delete_custom_fan_profile(&self, id: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.delete_custom_fan_profile_impl(id)
    }

    fn get_fans_min_speed(&self) -> i32 {
        self.capabilities.device.fans_min_speed
    }

    fn get_fans_off_available(&self) -> bool {
        self.capabilities.device.fans_off_available
    }

    fn get_charging_profiles_available(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        if let Some((avail_path, _)) = self.charging_profile_paths() {
            let tokens = self.read_whitespace_tokens(&avail_path);
            return serde_json::to_string(&tokens).unwrap_or_else(|_| "[]".to_string());
        }
        if sysfs_blocked() || self.is_ec_poisoned() {
            return "[]".to_string();
        }
        let tokens = self.platform.charging_profiles_available();
        serde_json::to_string(&tokens).unwrap_or_else(|_| "[]".to_string())
    }

    fn get_current_charging_profile(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return String::new();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return String::new();
        };
        if sysfs_blocked() {
            return String::new();
        }
        if let Some((_, current_path)) = self.charging_profile_paths() {
            return self
                .sysfs
                .read(&current_path)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
        }
        if sysfs_blocked() || self.is_ec_poisoned() {
            return String::new();
        }
        self.platform.read_charging_profile().unwrap_or_default()
    }

    fn set_charging_profile(&self, profile_descriptor: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let sysfs_poisoned = self.is_domain_poisoned(HardwareDomain::SysfsDevice);
        let paths = if sysfs_poisoned {
            None
        } else {
            let Some(_probe_guard) = self.enter_worker_hw_op() else {
                return false;
            };
            if self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst) {
                return false;
            }
            if self.is_domain_poisoned(HardwareDomain::SysfsDevice) {
                None
            } else {
                self.charging_profile_paths()
            }
        };
        let sysfs_poisoned = sysfs_poisoned || self.is_domain_poisoned(HardwareDomain::SysfsDevice);
        let domain = if sysfs_poisoned || paths.is_some() {
            HardwareDomain::SysfsDevice
        } else {
            HardwareDomain::Ec
        };
        self.run_arbited_write(domain, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            let desc = profile_descriptor.trim();
            if desc.is_empty() {
                return false;
            }
            let Some((avail_path, current_path)) = paths else {
                if domain != HardwareDomain::Ec
                    || self
                        .check_mutation_gate(MutationGatePolicy::PreLock)
                        .is_err()
                    || self.is_ec_poisoned()
                {
                    return false;
                }
                let avail = self.platform.charging_profiles_available();
                if !avail.iter().any(|p| p == desc) {
                    return false;
                }
                let (inflight_prof, live_prof) =
                    self.snapshot_platform_charging_profile_baseline(None);
                let Some(prev_hw) = inflight_prof.or(live_prof) else {
                    return false;
                };
                return self.commit_platform_charging_profile(desc, &prev_hw);
            };
            if self
                .check_mutation_gate(MutationGatePolicy::PreLock)
                .is_err()
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
            {
                return false;
            }
            let avail = self.read_whitespace_tokens(&avail_path);
            if !avail.iter().any(|p| p == desc) {
                return false;
            }
            let (inflight_prof, live_prof) = self.snapshot_charging_token_baseline(
                &current_path,
                super::charging::ChargingTokenKind::ChargingProfile,
                None,
            );
            let Some(prev_hw) = inflight_prof.or(live_prof) else {
                return false;
            };
            self.commit_direct_charging_token(
                &current_path,
                super::charging::ChargingTokenKind::ChargingProfile,
                desc,
                &prev_hw,
            )
        })
        .unwrap_or(false)
    }

    fn get_charging_priorities_available(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if sysfs_blocked() {
            return "[]".to_string();
        }
        let Some((avail_path, _)) = self.charging_priority_paths() else {
            return "[]".to_string();
        };
        let tokens = self.read_whitespace_tokens(&avail_path);
        serde_json::to_string(&tokens).unwrap_or_else(|_| "[]".to_string())
    }

    fn get_current_charging_priority(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return String::new();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return String::new();
        };
        if sysfs_blocked() {
            return String::new();
        }
        let Some((_, current_path)) = self.charging_priority_paths() else {
            return String::new();
        };
        self.sysfs
            .read(&current_path)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn set_charging_priority(&self, priority_descriptor: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                let desc = priority_descriptor.trim();
                if desc.is_empty() {
                    return false;
                }
                if self
                    .check_mutation_gate(MutationGatePolicy::PreLock)
                    .is_err()
                    || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                {
                    return false;
                }
                let Some((avail_path, current_path)) = self.charging_priority_paths() else {
                    return false;
                };
                let avail = self.read_whitespace_tokens(&avail_path);
                if !avail.iter().any(|p| p == desc) {
                    return false;
                }
                let (inflight_prio, live_prio) = self.snapshot_charging_token_baseline(
                    &current_path,
                    super::charging::ChargingTokenKind::ChargingPriority,
                    None,
                );
                let Some(prev_hw) = inflight_prio.or(live_prio) else {
                    return false;
                };
                self.commit_direct_charging_token(
                    &current_path,
                    super::charging::ChargingTokenKind::ChargingPriority,
                    desc,
                    &prev_hw,
                )
            },
        )
        .unwrap_or(false)
    }

    fn get_charge_start_available_thresholds(&self) -> String {
        self.get_charge_start_available_thresholds_impl()
    }

    fn get_charge_end_available_thresholds(&self) -> String {
        self.get_charge_end_available_thresholds_impl()
    }

    fn get_charge_start_threshold(&self) -> i32 {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return -1;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return -1;
        };
        if sysfs_blocked() {
            return -1;
        }
        let Some(bat) = self.discover_battery_dir() else {
            return -1;
        };
        self.sysfs
            .read(&bat.join("charge_control_start_threshold"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1)
    }

    fn get_charge_end_threshold(&self) -> i32 {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return -1;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return -1;
        };
        if sysfs_blocked() {
            return -1;
        }
        let Some(bat) = self.discover_battery_dir() else {
            return -1;
        };
        self.sysfs
            .read(&bat.join("charge_control_end_threshold"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1)
    }

    fn set_charge_start_threshold(&self, value: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if !ucc_dbus::CHARGE_START_THRESHOLD_RANGE.contains(&value) {
            return false;
        }
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
            || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        {
            return false;
        }
        let Some(bat) = self.discover_battery_dir() else {
            return false;
        };
        let path = bat.join("charge_control_start_threshold");
        if !self.sysfs.exists(&path) {
            return false;
        }
        let end = self
            .sysfs
            .read(&bat.join("charge_control_end_threshold"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        if end >= 0 && value >= end {
            return false;
        }
        let (inflight_start, live_start) = self.snapshot_charging_u8_baseline(&path, true, None);
        let Some(prev_hw) = inflight_start
            .or(live_start)
            .and_then(|s| s.trim().parse::<u8>().ok())
        else {
            return false;
        };
        // Keep range/sysfs validation and in-flight charging baseline snapshotting before the
        // `|| ()` arbiter admission gate (as required by `deep_02`, `m8_7_case_6`, and
        // `in_flight_charging_baseline` tests); `commit_direct_charging_u8` serializes threshold
        // writes and re-validates `start < end` under `hw_reconcile_lock` (`R10-A2-003`).
        if self
            .run_arbited_write(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                || (),
            )
            .is_none()
        {
            return false;
        }
        self.commit_direct_charging_u8(&path, true, value as u8, prev_hw)
    }

    fn set_charge_end_threshold(&self, value: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if !ucc_dbus::CHARGE_END_THRESHOLD_RANGE.contains(&value) {
            return false;
        }
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
            || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        {
            return false;
        }
        let Some(bat) = self.discover_battery_dir() else {
            return false;
        };
        let path = bat.join("charge_control_end_threshold");
        if !self.sysfs.exists(&path) {
            return false;
        }
        let start = self
            .sysfs
            .read(&bat.join("charge_control_start_threshold"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        if start >= 0 && value <= start {
            return false;
        }
        let (inflight_end, live_end) = self.snapshot_charging_u8_baseline(&path, false, None);
        let Some(prev_hw) = inflight_end
            .or(live_end)
            .and_then(|s| s.trim().parse::<u8>().ok())
        else {
            return false;
        };
        // Keep range/sysfs validation and in-flight charging baseline snapshotting before the
        // `|| ()` arbiter admission gate (as required by `deep_02`, `m8_7_case_6`, and
        // `in_flight_charging_baseline` tests); `commit_direct_charging_u8` serializes threshold
        // writes and re-validates `start < end` under `hw_reconcile_lock` (`R10-A2-003`).
        if self
            .run_arbited_write(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                || (),
            )
            .is_none()
        {
            return false;
        }
        self.commit_direct_charging_u8(&path, false, value as u8, prev_hw)
    }

    fn get_charge_type(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return String::new();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return String::new();
        };
        if sysfs_blocked() {
            return String::new();
        }
        let Some(bat) = self.discover_battery_dir() else {
            return String::new();
        };
        self.sysfs
            .read(&bat.join("charge_type"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn set_charge_type(&self, type_val: &str) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        let trimmed = type_val.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-'))
            || ucc_core::ChargeType::parse(trimmed).is_none()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if self
                    .check_mutation_gate(MutationGatePolicy::PreLock)
                    .is_err()
                    || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                {
                    return false;
                }
                let Some(bat) = self.discover_battery_dir() else {
                    return false;
                };
                let path = bat.join("charge_type");
                if !self.sysfs.exists(&path) {
                    return false;
                }
                let (inflight_ct, live_ct) = self.snapshot_charging_token_baseline(
                    &path,
                    super::charging::ChargingTokenKind::ChargeType,
                    None,
                );
                let Some(prev_hw) = inflight_ct.or(live_ct) else {
                    return false;
                };
                self.commit_direct_charging_token(
                    &path,
                    super::charging::ChargingTokenKind::ChargeType,
                    trimmed,
                    &prev_hw,
                )
            },
        )
        .unwrap_or(false)
    }

    fn get_fn_lock_supported(&self) -> bool {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return false;
        };
        if sysfs_blocked() {
            return false;
        }
        if self.discover_fn_lock_path().is_some() {
            return true;
        }
        if sysfs_blocked() || !self.platform.is_available() || self.is_ec_poisoned() {
            return false;
        }
        self.platform.read_fn_lock().is_ok()
    }

    fn get_fn_lock_status(&self) -> bool {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return false;
        };
        if sysfs_blocked() {
            return false;
        }
        if let Some(path) = self.discover_fn_lock_path() {
            return self
                .sysfs
                .read(&path)
                .ok()
                .is_some_and(|s| matches!(s.trim(), "1" | "true" | "enabled"));
        }
        if sysfs_blocked() || !self.platform.is_available() || self.is_ec_poisoned() {
            return false;
        }
        self.platform.read_fn_lock().unwrap_or(false)
    }

    fn set_fn_lock_status(&self, status: bool) -> Result<(), String> {
        self.check_mutation_gate(MutationGatePolicy::PreLock)
            .map_err(str::to_string)?;
        let sysfs_poisoned = self.is_domain_poisoned(HardwareDomain::SysfsDevice);
        let path = if sysfs_poisoned {
            None
        } else {
            let Some(_probe_guard) = self.enter_worker_hw_op() else {
                return Err("Hardware control is unavailable".to_string());
            };
            if self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst) {
                return Err("Hardware control is unavailable".to_string());
            }
            if self.is_domain_poisoned(HardwareDomain::SysfsDevice) {
                None
            } else {
                self.discover_fn_lock_path()
            }
        };
        let sysfs_poisoned = sysfs_poisoned || self.is_domain_poisoned(HardwareDomain::SysfsDevice);
        let domain = if sysfs_poisoned || path.is_some() {
            HardwareDomain::SysfsDevice
        } else {
            HardwareDomain::Ec
        };
        self.run_arbited_write(domain, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return Err("Hardware control is unavailable".to_string());
            };
            if path.is_none() && !self.platform.is_available() {
                return Err("Fn-Lock control is not supported on this device".to_string());
            }
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            self.check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .map_err(str::to_string)?;
            if self.is_domain_poisoned(domain) {
                return Err("Hardware domain is poisoned".to_string());
            }
            let durability_unknown;
            if let Some(path) = path {
                let prev_val = self
                    .sysfs
                    .read(&path)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                self.check_mutation_gate(MutationGatePolicy::UnderHwLock)
                    .map_err(str::to_string)?;
                if self.is_domain_poisoned(domain) {
                    return Err("Hardware domain is poisoned".to_string());
                }
                self.sysfs
                    .write(&path, if status { "1" } else { "0" })
                    .map_err(|e| {
                        tracing::warn!(
                            path = %path.display(),
                            status,
                            error = %e,
                            "set_fn_lock_status: failed writing sysfs value"
                        );
                        "Failed to write Fn-Lock status".to_string()
                    })?;
                let (persisted_opt, dur_unknown) = self.update_settings_with_commit_deferred(
                    |s| {
                        s.fn_lock_enabled = Some(status);
                        Some(())
                    },
                    || {},
                );
                durability_unknown = dur_unknown;
                if persisted_opt.is_none() {
                    let rollback_failed =
                        if self.rollback_aborted() || self.is_domain_poisoned(domain) {
                            true
                        } else if let Some(prev) = prev_val {
                            if let Err(err) = self.sysfs.write(&path, &prev) {
                                tracing::warn!(
                                    path = %path.display(),
                                    prev,
                                    error = %err,
                                    "set_fn_lock_status: failed rolling back sysfs value"
                                );
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        };
                    drop(_reconcile_guard);
                    if durability_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    if rollback_failed
                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        self.set_mode_reapply_pending(true);
                        self.facade.state_store().commit_transition(|st| {
                            st.applied.mode_reapply_pending = true;
                            if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                                *st.transition_status =
                                    ucc_daemon_core::TransitionStatus::PartialDegraded;
                            }
                        });
                    }
                    return Err("Failed to persist Fn-Lock status".to_string());
                }
                self.client_mutated_fn_lock.store(true, Ordering::SeqCst);
            } else {
                let prev_val = self.platform.read_fn_lock().ok();
                self.check_mutation_gate(MutationGatePolicy::UnderHwLock)
                    .map_err(str::to_string)?;
                if self.is_domain_poisoned(domain) {
                    return Err("Hardware domain is poisoned".to_string());
                }
                self.platform.set_fn_lock(status).map_err(|e| match e {
                    ucc_hardware::PlatformError::Unsupported(_) => {
                        "Fn-Lock control is not supported on this device".to_string()
                    }
                    other => {
                        tracing::warn!(
                            status,
                            error = %other,
                            "set_fn_lock_status: failed writing platform Fn-Lock"
                        );
                        "Failed to write Fn-Lock status".to_string()
                    }
                })?;
                let (persisted_opt, dur_unknown) = self.update_settings_with_commit_deferred(
                    |s| {
                        s.fn_lock_enabled = Some(status);
                        Some(())
                    },
                    || {},
                );
                durability_unknown = dur_unknown;
                if persisted_opt.is_none() {
                    let rollback_failed =
                        if self.rollback_aborted() || self.is_domain_poisoned(domain) {
                            true
                        } else if let Some(prev) = prev_val {
                            if let Err(err) = self.platform.set_fn_lock(prev) {
                                tracing::warn!(
                                    prev,
                                    error = %err,
                                    "set_fn_lock_status: failed rolling back platform fn_lock value"
                                );
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        };
                    drop(_reconcile_guard);
                    if durability_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    if rollback_failed
                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        self.set_mode_reapply_pending(true);
                        self.facade.state_store().commit_transition(|st| {
                            st.applied.mode_reapply_pending = true;
                            if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                                *st.transition_status =
                                    ucc_daemon_core::TransitionStatus::PartialDegraded;
                            }
                        });
                    }
                    return Err("Failed to persist Fn-Lock status".to_string());
                }
                self.client_mutated_fn_lock.store(true, Ordering::SeqCst);
            }
            drop(_reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            if self.is_tx_journal_blocked() {
                return Err("Fn-Lock settings durability uncertain".to_string());
            }
            Ok(())
        })
        .unwrap_or_else(|| Err("Hardware control is unavailable".to_string()))
    }

    fn set_sensor_data_collection_status(&self, status: bool) -> Result<(), String> {
        if self.set_sensor_data_collection_status_impl(status) {
            Ok(())
        } else if let Err(msg) = self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal) {
            Err(msg.to_string())
        } else {
            Err("Failed to persist sensor data collection status".to_string())
        }
    }

    fn get_sensor_data_collection_status(&self) -> bool {
        self.sensor_data_collection.load(Ordering::SeqCst)
    }

    fn set_dgpu_d0_metrics(&self, status: bool) -> Result<(), String> {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .map_err(str::to_string)?;
        let Some(_op_guard) = self.enter_hardware_op() else {
            return Err("Daemon shutting down".to_string());
        };
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .map_err(str::to_string)?;
        if self
            .update_settings_with_commit(
                |s| {
                    if !self.allows_runtime_mutation()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        return None;
                    }
                    s.dgpu_d0_metrics = Some(status);
                    Some(())
                },
                || {
                    self.dgpu_d0_metrics.store(status, Ordering::SeqCst);
                    self.lock_mutex(&self.telemetry).set_dgpu_d0_metrics(status);
                },
            )
            .is_none()
        {
            return Err("Failed to persist dGPU D0 metrics setting".to_string());
        }
        if self.is_tx_journal_blocked() {
            return Err("dGPU D0 metrics settings durability uncertain".to_string());
        }
        Ok(())
    }

    fn get_nvidia_power_ctrl_default_power_limit(&self) -> i32 {
        let sysfs_poisoned = self.is_domain_poisoned(HardwareDomain::SysfsDevice);
        let hw_blocked =
            || self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst);
        if !sysfs_poisoned && !hw_blocked() {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                if !hw_blocked()
                    && !self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                    && self.nvidia_ctgp_sysfs_path().is_none()
                    && !hw_blocked()
                    && !self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                    && !self.is_ec_poisoned()
                {
                    if let Some((min_w, _)) = self.platform.read_ctgp_limits() {
                        return min_w;
                    }
                }
            }
        }
        if let Some(base_w) = self.cached_nvidia_default_power_limit_w() {
            if base_w.is_finite() && base_w > 0.0 {
                let rounded = base_w.round();
                if rounded <= i32::MAX as f64 {
                    if let Ok(v) = i32::try_from(rounded as i64) {
                        return v;
                    }
                }
            }
        }
        self.read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.dgpu.as_ref())
            .and_then(|d| {
                d.default_power_limit_w
                    .filter(|w| w.is_finite() && *w > 0.0)
                    .or_else(|| d.max_power_limit_w.filter(|w| w.is_finite() && *w > 0.0))
                    .or_else(|| {
                        d.enforced_power_limit_w
                            .filter(|w| w.is_finite() && *w > 0.0)
                    })
            })
            .and_then(|w| {
                let rounded = w.round();
                (rounded <= i32::MAX as f64)
                    .then(|| i32::try_from(rounded as i64).ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    fn get_nvidia_power_ctrl_max_power_limit(&self) -> i32 {
        let sysfs_poisoned = self.is_domain_poisoned(HardwareDomain::SysfsDevice);
        let hw_blocked =
            || self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst);
        if !sysfs_poisoned && !hw_blocked() {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                if !hw_blocked()
                    && !self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                    && self.nvidia_ctgp_sysfs_path().is_none()
                    && !hw_blocked()
                    && !self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                    && !self.is_ec_poisoned()
                {
                    if let Some((_, max_w)) = self.platform.read_ctgp_limits() {
                        return max_w;
                    }
                }
            }
        }
        self.read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.dgpu.as_ref())
            .and_then(|d| d.max_power_limit_w.filter(|w| w.is_finite() && *w > 0.0))
            .and_then(|w| {
                let rounded = w.round();
                (rounded <= i32::MAX as f64)
                    .then(|| i32::try_from(rounded as i64).ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    fn get_nvidia_power_ctrl_available(&self) -> bool {
        if !self.capabilities.device.ctgp_supported {
            return false;
        }
        let has_nvml_limit = self.nvml_wrapper().is_some()
            && self
                .read_rw(&self.latest_telemetry)
                .as_ref()
                .and_then(|s| s.dgpu.as_ref())
                .is_some_and(|d| {
                    d.bdf.is_some()
                        && d.max_power_limit_w
                            .is_some_and(|w| w.is_finite() && w > 0.0)
                });
        if has_nvml_limit {
            return true;
        }
        let hw_blocked =
            || self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst);
        if hw_blocked() || self.is_domain_poisoned(HardwareDomain::SysfsDevice) {
            return false;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return false;
        };
        if hw_blocked() || self.is_domain_poisoned(HardwareDomain::SysfsDevice) {
            return false;
        }
        if self.nvidia_ctgp_sysfs_path().is_some() {
            return true;
        }
        if hw_blocked()
            || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
            || self.is_ec_poisoned()
        {
            return false;
        }
        self.platform.read_ctgp_limits().is_some()
    }

    fn set_nvidia_power_offset(&self, offset: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        if !self.get_nvidia_power_ctrl_available() {
            return false;
        }
        let domain = {
            let Some(_probe_guard) = self.enter_worker_hw_op() else {
                return false;
            };
            if self.write_aborted_by_shutdown() || self.cooler_suspending.load(Ordering::SeqCst) {
                return false;
            }
            self.nvidia_power_offset_domain()
        };
        self.run_arbited_write(domain, ArbiterPriority::P2Interactive, || {
            self.set_nvidia_power_offset_impl_for_domain(offset, Some(domain))
        })
        .unwrap_or(false)
    }

    fn get_available_governors(&self) -> String {
        let cpu_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsCpu)
        };
        if cpu_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if cpu_blocked() {
            return "[]".to_string();
        }
        let Some(first) = self.first_online_cpu_dir() else {
            return "[]".to_string();
        };
        let tokens =
            self.read_whitespace_tokens(&first.join("cpufreq/scaling_available_governors"));
        serde_json::to_string(&tokens).unwrap_or_else(|_| "[]".to_string())
    }

    fn get_available_epps(&self) -> String {
        let cpu_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsCpu)
        };
        if cpu_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if cpu_blocked() {
            return "[]".to_string();
        }
        let Some(first) = self.first_online_cpu_dir() else {
            return "[]".to_string();
        };
        let tokens = self.read_whitespace_tokens(
            &first.join("cpufreq/energy_performance_available_preferences"),
        );
        serde_json::to_string(&tokens).unwrap_or_else(|_| "[]".to_string())
    }

    fn get_cpu_core_count(&self) -> i32 {
        let cpu_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsCpu)
        };
        if cpu_blocked() {
            return 0;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return 0;
        };
        if cpu_blocked() {
            return 0;
        }
        self.read_present_cpu_count()
    }

    fn get_cpu_topology_json(&self) -> String {
        let cpu_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(HardwareDomain::SysfsCpu)
        };
        if cpu_blocked() {
            return "[]".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "[]".to_string();
        };
        if cpu_blocked() {
            return "[]".to_string();
        }
        self.read_cpu_topology_cached_json()
    }

    fn get_water_cooler_available(&self) -> bool {
        self.water_cooler_available.load(Ordering::SeqCst)
    }

    fn get_water_cooler_connected(&self) -> bool {
        self.water_cooler_connected.load(Ordering::SeqCst)
            || self.lock_mutex(&self.cooler_controller).state() == CoolerState::Connected
    }

    fn get_water_cooler_fan_speed(&self) -> i32 {
        self.get_water_cooler_fan_speed_impl()
    }

    fn get_water_cooler_pump_level(&self) -> i32 {
        self.get_water_cooler_pump_level_impl()
    }

    fn enable_water_cooler(&self, enable: bool) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if !self.water_cooler_available.load(Ordering::SeqCst) {
                    return false;
                }
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                if self
                    .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                    .is_err()
                    || self.is_ble_cooler_poisoned()
                {
                    return false;
                }
                let (persisted, durability_unknown) = self
                    .persist_active_profile_and_settings_deferred(
                        |s| {
                            s.water_cooler_enabled = Some(enable);
                        },
                        |prof| {
                            prof.fan.enable_water_cooler = enable;
                        },
                    );
                if !persisted {
                    drop(_reconcile_guard);
                    if durability_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    return false;
                }
                self.water_cooler_user_disabled
                    .store(!enable, Ordering::SeqCst);
                let prev_enabled = self.water_cooler_enabled.swap(enable, Ordering::SeqCst);
                let (prev_profile_enabled, updated) = {
                    let mut active = self.write_rw(&self.active_profile);
                    let prev = active.fan.enable_water_cooler;
                    active.fan.enable_water_cooler = enable;
                    (prev, active.clone())
                };
                self.sync_latest_committed_profile(&updated);
                if !durability_unknown && !self.is_tx_journal_blocked() {
                    if prev_profile_enabled != enable {
                        self.emit_profile_changed(&updated);
                    }
                    if prev_enabled != enable {
                        self.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                            status: if enable { "enabled" } else { "disabled" }.to_string(),
                        });
                    }
                }
                drop(_reconcile_guard);
                if durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                !self.is_tx_journal_blocked()
            },
        )
        .unwrap_or(false)
    }

    fn is_water_cooler_enabled(&self) -> bool {
        self.water_cooler_enabled.load(Ordering::SeqCst)
    }

    fn set_water_cooler_fan_speed(&self, duty_cycle_percent: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.set_water_cooler_fan_speed_impl(duty_cycle_percent),
        )
        .unwrap_or(false)
    }

    fn set_water_cooler_pump_voltage(&self, voltage: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.set_water_cooler_pump_voltage_impl(voltage),
        )
        .unwrap_or(false)
    }

    fn set_water_cooler_led_color(&self, red: i32, green: i32, blue: i32, mode_val: i32) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.set_water_cooler_led_color_impl(red, green, blue, mode_val),
        )
        .unwrap_or(false)
    }

    fn turn_off_water_cooler_led(&self) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.turn_off_water_cooler_led_impl(),
        )
        .unwrap_or(false)
    }

    fn turn_off_water_cooler_fan(&self) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.turn_off_water_cooler_fan_impl(),
        )
        .unwrap_or(false)
    }

    fn turn_off_water_cooler_pump(&self) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.turn_off_water_cooler_pump_impl(),
        )
        .unwrap_or(false)
    }

    fn is_water_cooler_auto_control_enabled(&self) -> bool {
        self.lock_mutex(&self.cooler_controller).mode() == CoolerMode::Auto
    }

    fn set_water_cooler_auto_control(&self, enabled: bool) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(
            HardwareDomain::BleCooler,
            ArbiterPriority::P2Interactive,
            || self.set_water_cooler_auto_control_impl(enabled),
        )
        .unwrap_or(false)
    }

    fn get_water_cooler_supported(&self) -> bool {
        self.capabilities.device.water_cooler_supported
    }

    fn get_ctgp_adjustment_supported(&self) -> bool {
        self.capabilities.device.ctgp_supported
    }

    fn get_hwp_dynamic_boost_supported(&self) -> bool {
        self.capabilities.device.hwp_dynamic_boost_supported
    }
    fn get_monitor_data_since(&self, since_timestamp_ms: i64) -> Vec<u8> {
        self.adaptive_cadence.record_monitor_poll(self.clock.now());
        self.history.query_since_binary(since_timestamp_ms)
    }

    fn set_monitor_history_horizon(&self, seconds: i32) -> Result<(), String> {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .map_err(str::to_string)?;
        let Some(_op_guard) = self.enter_hardware_op() else {
            return Err("Daemon shutting down".to_string());
        };
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .map_err(str::to_string)?;
        let clamped = seconds.clamp(
            MetricsHistoryStore::MIN_HORIZON_S,
            MetricsHistoryStore::MAX_HORIZON_S,
        );
        if self
            .update_settings_with_commit(
                |s| {
                    if !self.allows_runtime_mutation()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        return None;
                    }
                    s.monitor_history_horizon_seconds = Some(clamped);
                    Some(())
                },
                || {
                    self.history.set_horizon_seconds(clamped);
                },
            )
            .is_none()
        {
            return Err("Failed to persist monitor history horizon".to_string());
        }
        if self.is_tx_journal_blocked() {
            return Err("Monitor history horizon settings durability uncertain".to_string());
        }
        Ok(())
    }

    fn get_monitor_history_horizon(&self) -> i32 {
        self.history.horizon_seconds()
    }

    fn get_cpu_frequency_mhz(&self) -> i32 {
        if !self.sensor_data_collection.load(Ordering::SeqCst) {
            return -1;
        }
        self.read_rw(&self.latest_telemetry)
            .as_ref()
            .and_then(|s| s.cpu.freq_mhz)
            .and_then(|f| i32::try_from(f).ok())
            .unwrap_or(-1)
    }

    fn get_mode_button_action(&self) -> String {
        self.get_mode_button_action_impl()
    }

    fn set_mode_button_action(&self, action: String) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            self.set_mode_button_action_impl(&action)
        })
        .unwrap_or(false)
    }

    fn get_hotkey_actions_json(&self) -> String {
        self.get_hotkey_actions_json_impl()
    }

    fn get_lightbar_power_limit_percent(&self) -> i32 {
        i32::from(
            self.read_rw(&self.settings)
                .experimental
                .lightbar_power_limit_percent,
        )
    }

    fn set_lightbar_power_limit_percent(&self, percent: i32) -> bool {
        let min_pct = i32::from(ucc_core::MIN_LIGHTBAR_POWER_LIMIT_PERCENT);
        let max_pct = i32::from(ucc_core::MAX_LIGHTBAR_POWER_LIMIT_PERCENT);
        if !(min_pct..=max_pct).contains(&percent) {
            return false;
        }
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
            || self.is_hid_lighting_poisoned()
        {
            return false;
        }
        let pct = percent as u8;
        let res = self
            .run_arbited_write(
                HardwareDomain::HidLighting,
                ArbiterPriority::P2Interactive,
                || {
                    let _op_guard = self.enter_hardware_op()?;
                    let prev_pct = self
                        .read_rw(&self.settings)
                        .experimental
                        .lightbar_power_limit_percent;
                    let mut hw_applied = false;
                    if !self.is_vendor_unsupported() {
                        let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                        if self
                            .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                            .is_err()
                            || self.is_hid_lighting_poisoned()
                        {
                            return None;
                        }
                        if let Err(err) = lb.set_power_limit_percent(pct) {
                            tracing::warn!(
                                percent = pct,
                                error = %err,
                                "set_lightbar_power_limit_percent: live lightbar apply failed"
                            );
                            return Some((false, false, false));
                        }
                        hw_applied = true;
                    }
                    let (persisted_opt, durability_unknown) = self
                        .update_settings_with_commit_deferred(
                            |s| {
                                if !self.allows_runtime_mutation()
                                    || self.cooler_suspending.load(Ordering::SeqCst)
                                {
                                    return None;
                                }
                                s.experimental.lightbar_power_limit_percent = pct;
                                Some(())
                            },
                            || {},
                        );
                    let mut rollback_failed = false;
                    if persisted_opt.is_none() && hw_applied && prev_pct != pct {
                        let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                        if self.rollback_aborted() || self.is_hid_lighting_poisoned() {
                            rollback_failed = true;
                        } else if let Err(err) = lb.set_power_limit_percent(prev_pct) {
                            tracing::warn!(
                                prev_percent = prev_pct,
                                error = %err,
                                "set_lightbar_power_limit_percent: failed rolling back hardware limit"
                            );
                            rollback_failed = true;
                        }
                    }
                    Some((
                        persisted_opt.is_some(),
                        durability_unknown,
                        rollback_failed,
                    ))
                },
            )
            .flatten();
        let Some((persisted, durability_unknown, rollback_failed)) = res else {
            tracing::warn!(
                percent = pct,
                "set_lightbar_power_limit_percent: arbiter rejected HidLighting write"
            );
            return false;
        };
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        if !persisted {
            if rollback_failed
                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
            return false;
        }
        !self.is_tx_journal_blocked()
    }

    fn set_hotkey_action(&self, key: String, action: String) -> bool {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        if key.trim() == "mode_button" {
            self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
                self.set_hotkey_action_impl(&key, &action)
            })
            .unwrap_or(false)
        } else {
            self.set_hotkey_action_impl(&key, &action)
        }
    }

    fn on_client_disconnected(&self, sender: &str) {
        // F-27: Signal in-flight session-bound trackers for non-D-Bus senders (e.g. Named Pipe
        // `pipe:...`) as well as D-Bus unique names (`:1.x`).
        if !sender.is_empty() && !sender.starts_with(':') {
            let mut disconnected = self.lock_mutex(&self.disconnected_senders);
            disconnected.seq = disconnected.seq.saturating_add(1);
            for (_, in_flight_caller, flag) in &disconnected.in_flight_session_calls {
                if in_flight_caller == sender {
                    flag.store(true, Ordering::Release);
                }
            }
        }
        self.on_dbus_client_disconnected(sender);
    }

    fn revoke_disconnected_client_fast(&self, sender: &str) {
        if !sender.is_empty() && !sender.starts_with(':') {
            let mut disconnected = self.lock_mutex(&self.disconnected_senders);
            disconnected.seq = disconnected.seq.saturating_add(1);
            for (_, in_flight_caller, flag) in &disconnected.in_flight_session_calls {
                if in_flight_caller == sender {
                    flag.store(true, Ordering::Release);
                }
            }
        }
        if self.record_dbus_client_disconnected(sender) {
            self.notify_disconnect_reconcile();
        }
    }

    fn get_capabilities_json(&self) -> String {
        self.facade.get_capabilities_json()
    }

    fn execute_action_json(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: ucc_contracts::PrivilegeLevel,
        is_named_pipe: bool,
    ) -> String {
        self.execute_action_json_with_remaining_budget(
            request_json,
            caller,
            uid,
            granted,
            is_named_pipe,
            None,
        )
    }

    fn execute_action_json_with_remaining_budget(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: ucc_contracts::PrivilegeLevel,
        is_named_pipe: bool,
        remaining_budget: Option<std::time::Duration>,
    ) -> String {
        let deadline = remaining_budget.and_then(|rem| self.clock.now().checked_add(rem));
        self.execute_action_json_with_deadline(
            request_json,
            caller,
            uid,
            granted,
            is_named_pipe,
            deadline,
            remaining_budget,
        )
    }

    fn execute_action_json_with_deadline(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: ucc_contracts::PrivilegeLevel,
        is_named_pipe: bool,
        deadline: Option<std::time::Instant>,
        remaining_budget: Option<std::time::Duration>,
    ) -> String {
        use ucc_contracts::{
            ActionError, ActionErrorCode, ActionOutcome, ActionPayload, CoreCommand,
            ExecuteActionResponseDto, CONTRACT_VERSION,
        };

        // #56: Check the exact ingress deadline immediately without re-anchoring, skipping
        // clock reads only when neither transport nor payload carries a deadline.
        let needs_deadline_clock = deadline.is_some()
            || remaining_budget.is_some()
            || request_json.contains("deadline_ms");
        let now_mono = needs_deadline_clock.then(|| self.clock.now());
        let effective_remaining = match (deadline, now_mono, remaining_budget) {
            (Some(dl), Some(now), Some(rem)) => Some(dl.saturating_duration_since(now).min(rem)),
            (Some(dl), Some(now), None) => Some(dl.saturating_duration_since(now)),
            (_, _, Some(rem)) => Some(rem),
            (_, _, None) => None,
        };
        let deadline_expired = if let (Some(dl), Some(now)) = (deadline, now_mono) {
            now >= dl
        } else {
            false
        };
        if deadline_expired || effective_remaining.is_some_and(|rem| rem.is_zero()) {
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: 0,
                outcome: ActionOutcome::CancelledBeforeExecution,
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }

        if self.is_shutting_down() {
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: 0,
                outcome: ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "daemon is shutting down",
                )),
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }

        // Capture awake_now BEFORE prepare_action_envelope whenever a transport or payload
        // deadline is present so parsing/prep time is charged against the single ingress budget.
        let entry_awake_ns =
            needs_deadline_clock.then(|| self.facade.clock().awake_now().as_nanos());

        // R10 P1-1 / R25 P2: Register the in-flight disconnect tracker BEFORE
        // `prepare_action_envelope` reads `session_epoch` so a concurrent
        // `on_client_disconnected` cannot fall into the TOCTOU window between
        // reading `session_epoch` and registering in `in_flight_session_calls`.
        struct InFlightSessionCallGuard<'a> {
            backend: &'a LiveUccdBackend,
            id: u64,
        }
        impl Drop for InFlightSessionCallGuard<'_> {
            fn drop(&mut self) {
                let mut disconnected = self.backend.lock_mutex(&self.backend.disconnected_senders);
                disconnected
                    .in_flight_session_calls
                    .retain(|(entry_id, _, _)| *entry_id != self.id);
            }
        }
        let (pre_registered_tracker, already_disconnected) = if !caller.is_empty() {
            let mut disconnected = self.lock_mutex(&self.disconnected_senders);
            let already_disconnected =
                caller.starts_with(':') && disconnected.seen.contains_key(caller);
            if already_disconnected {
                (None, true)
            } else {
                let id = disconnected.next_in_flight_id;
                disconnected.next_in_flight_id = disconnected.next_in_flight_id.saturating_add(1);
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                disconnected.in_flight_session_calls.push((
                    id,
                    caller.to_string(),
                    std::sync::Arc::clone(&flag),
                ));
                drop(disconnected);
                (
                    Some((flag, InFlightSessionCallGuard { backend: self, id })),
                    false,
                )
            }
        } else {
            (None, false)
        };

        let pre_watcher_epoch = self.facade.is_dbus_session_lease_admitted_with_epoch();
        let env = match self.facade.prepare_action_envelope(
            request_json,
            caller,
            uid,
            granted,
            is_named_pipe,
        ) {
            Ok(env) => env,
            Err(err_dto) => {
                return serde_json::to_string(&err_dto).unwrap_or_else(|_| "{}".to_string());
            }
        };

        use crate::facade::{M16HardwareDispatchReq, M16HardwareEnvelope, ScopedM16DispatchGuard};
        use std::sync::mpsc;

        let is_clear_or_release = matches!(
            &env.request.payload,
            ActionPayload::Core(CoreCommand::ClearTempProfile | CoreCommand::ReleaseLease { .. })
        );
        let is_profile_core_cmd = matches!(
            &env.request.payload,
            ActionPayload::Core(cmd) if Self::is_profile_core_command(cmd)
        );
        if !ucc_config::is_read_only_preview()
            && is_profile_core_cmd
            && self.is_tx_journal_blocked()
        {
            drop(pre_registered_tracker);
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: env.correlation_id,
                outcome: ActionOutcome::Rejected(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "profile mutations blocked until durable TxJournal recovery completes",
                )),
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }
        if !ucc_config::is_read_only_preview()
            && !is_clear_or_release
            && !self.allows_runtime_mutation()
        {
            drop(pre_registered_tracker);
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: env.correlation_id,
                outcome: ActionOutcome::Rejected(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "runtime hardware mutation is fenced",
                )),
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }
        let is_set_temp = matches!(
            &env.request.payload,
            ActionPayload::Core(CoreCommand::SetTempProfile { .. })
        );
        let is_temp_lease_cmd = is_set_temp
            || matches!(
                &env.request.payload,
                ActionPayload::Core(CoreCommand::AcquireLease {
                    resource: ucc_contracts::LeaseResource::TempProfile,
                    ..
                })
            );
        let acquires_session_bound = ucc_dbus::interface::acquires_session_bound(&env.request);
        let admitted_watcher_epoch = if !is_named_pipe && acquires_session_bound {
            let cur_epoch = self.facade.is_dbus_session_lease_admitted_with_epoch();
            match (pre_watcher_epoch, cur_epoch) {
                (Some(pre), Some(cur)) if pre == cur => Some(cur),
                _ => {
                    drop(pre_registered_tracker);
                    let dto = ExecuteActionResponseDto {
                        contract_version: CONTRACT_VERSION,
                        correlation_id: env.correlation_id,
                        outcome: ActionOutcome::Rejected(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "D-Bus disconnect watcher is degraded; refusing SessionBound lease admission",
                        )),
                    };
                    return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
                }
            }
        } else {
            None
        };
        if acquires_session_bound && already_disconnected {
            drop(pre_registered_tracker);
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: env.correlation_id,
                outcome: ActionOutcome::Rejected(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    format!("D-Bus caller '{caller}' has already disconnected"),
                )),
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }
        let req_idempotency_key = env.request.idempotency_key.clone();
        if !is_named_pipe && acquires_session_bound {
            if let Some(ref key) = req_idempotency_key {
                let was_revoked = self
                    .lock_mutex(&self.disconnected_senders)
                    .revoked_session_idempotency_keys
                    .iter()
                    .any(|(c, k)| c == caller && k == key);
                if was_revoked {
                    drop(pre_registered_tracker);
                    let dto = ExecuteActionResponseDto {
                        contract_version: CONTRACT_VERSION,
                        correlation_id: env.correlation_id,
                        outcome: ActionOutcome::Rejected(ActionError::non_retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "prior SessionBound lease for this idempotency_key was revoked after D-Bus disconnect watcher state changed; retry with a new idempotency_key",
                        )),
                    };
                    return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
                }
            }
        }
        let in_flight_disconnect_tracker = if acquires_session_bound {
            pre_registered_tracker
        } else {
            drop(pre_registered_tracker);
            None
        };

        // R7 P3: When both a transport deadline/budget and a payload deadline_ms are provided,
        // enforce the tighter (.min) of the two for both monotonic and awake deadlines while
        // preserving exact ingress non-re-anchoring when transport `deadline` is already tighter.
        let payload_deadline = env.request.deadline_ms.and_then(|ms| {
            let anchor = now_mono.unwrap_or_else(|| self.clock.now());
            anchor.checked_add(std::time::Duration::from_millis(ms))
        });
        let effective_deadline = match (deadline, payload_deadline) {
            (Some(t), Some(p)) => Some(t.min(p)),
            (Some(t), None) => Some(t),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        };
        let transport_awake_ns = effective_remaining.map(|rem| {
            let rem_ns = rem.as_nanos().min(u64::MAX as u128) as u64;
            let awake =
                entry_awake_ns.unwrap_or_else(|| self.facade.clock().awake_now().as_nanos());
            awake.saturating_add(rem_ns)
        });
        let payload_awake_ns = env.request.deadline_ms.map(|ms| {
            let awake =
                entry_awake_ns.unwrap_or_else(|| self.facade.clock().awake_now().as_nanos());
            awake.saturating_add(ms.saturating_mul(1_000_000))
        });
        let deadline_awake_ns = match (transport_awake_ns, payload_awake_ns) {
            (Some(t), Some(p)) => Some(t.min(p)),
            (Some(t), None) => Some(t),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        };

        // #61: Route ALL M16 commands through the single `ActionExecutor` pipeline so pre-auth,
        // ReadOnlyPreview, idempotency reservation/replay/conflict, lifecycle/ownership fencing,
        // and `expected_revision` CAS checks execute BEFORE any hardware mutation starts.
        let correlation_id = env.correlation_id;
        let mut applied_temp_hw = false;
        let mut deferred_delete_profile_reconcile = false;
        let mut deferred_watcher_mismatch_reconcile_power = false;
        let mut deferred_watcher_mismatch_reconcile_leases = false;
        let mut dto = std::thread::scope(|scope| {
            let (req_tx, req_rx) = mpsc::sync_channel::<M16HardwareEnvelope>(1);
            let facade = &self.facade;
            let handle = match std::thread::Builder::new()
                .name("uccd-m16-exec".to_string())
                .spawn_scoped(scope, move || {
                    let _guard = ScopedM16DispatchGuard::enter_with_deadline(
                        req_tx,
                        deadline_awake_ns,
                        std::sync::Arc::clone(facade.clock()),
                    );
                    facade.execute_envelope_with_deadline(env, deadline_awake_ns)
                }) {
                Ok(h) => h,
                Err(err) => {
                    tracing::error!(
                        correlation_id,
                        error = %err,
                        "failed spawning action executor worker"
                    );
                    return ExecuteActionResponseDto {
                        contract_version: CONTRACT_VERSION,
                        correlation_id,
                        outcome: ActionOutcome::Rejected(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "action executor worker unavailable",
                        )),
                    };
                }
            };

            while let Ok(envelope) = req_rx.recv() {
                // #56: Final pre-hardware deadline gate against BOTH the un-reanchored ingress
                // monotonic deadline and awake deadline so expired commands never touch hardware.
                let hw_deadline_expired = effective_deadline
                    .is_some_and(|dl| self.clock.now() >= dl)
                    || deadline_awake_ns
                        .is_some_and(|dl_ns| self.facade.clock().awake_now().as_nanos() >= dl_ns);
                let res = if hw_deadline_expired {
                    Err(ActionError::retryable(
                        ActionErrorCode::DeadlineExceeded,
                        "action deadline expired before hardware dispatch",
                    ))
                } else {
                    match envelope.req {
                        M16HardwareDispatchReq::SetDisplayBrightness(percent) => {
                            if self.set_display_brightness(i32::from(percent)) {
                                Ok(serde_json::json!({ "percent": percent }))
                            } else {
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "display brightness hardware unavailable or write failed",
                                ))
                            }
                        }
                        M16HardwareDispatchReq::SetWebcam(enabled) => {
                            if self.set_webcam(enabled) {
                                Ok(serde_json::json!({ "webcam_enabled": enabled }))
                            } else {
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "webcam hardware switch unavailable or write failed",
                                ))
                            }
                        }
                        M16HardwareDispatchReq::SetFnLockStatus(enabled) => {
                            match self.set_fn_lock_status(enabled) {
                                Ok(()) => Ok(serde_json::json!({ "fn_lock_enabled": enabled })),
                                Err(err) => Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    format!("fn_lock hardware write failed: {err}"),
                                )),
                            }
                        }
                        M16HardwareDispatchReq::ApplyTempProfile(profile_id) => {
                            let resolved = self.resolve_temp_profile_alias(&profile_id);
                            if resolved.trim().is_empty() {
                                Err(ActionError::non_retryable(
                                    ActionErrorCode::ValidationError,
                                    "profile_id must not be blank",
                                ))
                            } else if self
                                .set_temp_profile_with_resume_and_lease(&resolved, false, true)
                            {
                                applied_temp_hw = true;
                                Ok(serde_json::json!({ "profile_id": resolved }))
                            } else {
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "temporary profile hardware transaction failed",
                                ))
                            }
                        }
                        M16HardwareDispatchReq::ClearTempProfile => {
                            if self.set_temp_profile("") {
                                Ok(serde_json::Value::Null)
                            } else {
                                Err(ActionError::retryable(
                                    ActionErrorCode::HardwareUnavailable,
                                    "failed clearing temporary profile on hardware",
                                ))
                            }
                        }
                        M16HardwareDispatchReq::PersistDeferredBaseProfile(profile_id) => {
                            self.persist_deferred_base_profile(&profile_id)
                        }
                        M16HardwareDispatchReq::DomainCommand(cmd) => self
                            .dispatch_m16_domain_command(
                                &cmd,
                                caller,
                                &mut deferred_delete_profile_reconcile,
                            ),
                    }
                };
                // R6-P1: Re-verify watcher epoch BEFORE replying `Ok` so `ActionExecutor` never
                // commits `ActionOutcome::Applied` into its idempotency cache if the D-Bus
                // disconnect watcher degraded or changed epoch mid-execution.
                let res = if res.is_ok()
                    && !is_named_pipe
                    && acquires_session_bound
                    && admitted_watcher_epoch.is_some_and(|admitted_epoch| {
                        self.facade.is_dbus_session_lease_admitted_with_epoch()
                            != Some(admitted_epoch)
                    }) {
                    let (_revoked_leases, revoked_power) = self.revoke_caller_session_state(caller);
                    deferred_watcher_mismatch_reconcile_leases = true;
                    if revoked_power {
                        deferred_watcher_mismatch_reconcile_power = true;
                    }
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "D-Bus disconnect watcher state changed during SessionBound lease execution; lease revoked",
                    ))
                } else {
                    res
                };
                let _ = envelope.reply.send(res);
            }

            handle.join().unwrap_or_else(|payload| {
                let msg = ucc_dbus::panic_payload_str(payload.as_ref());
                tracing::error!(
                    correlation_id,
                    panic = %msg,
                    "action executor worker panicked"
                );
                ExecuteActionResponseDto {
                    contract_version: CONTRACT_VERSION,
                    correlation_id,
                    outcome: ActionOutcome::Rejected(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "action executor worker panicked",
                    )),
                }
            })
        });

        // R10 P1-1 / R3-6 P1-1: Re-check this caller's per-sender disconnect sequence BEFORE
        // no-hw lease reconciliation so an already-disconnected caller's SessionBound lease is
        // revoked first and cannot spuriously apply hardware or clobber a legacy temp profile.
        let outcome_committed = matches!(
            dto.outcome,
            ActionOutcome::Applied { .. } | ActionOutcome::PartiallyApplied { .. }
        );
        let mut revoked_disconnected_caller = false;
        if let Some((disconnected_flag, _in_flight_guard)) = in_flight_disconnect_tracker {
            if outcome_committed && disconnected_flag.load(Ordering::Acquire) {
                let _ = self.facade.revoke_session_leases(caller);
                self.on_dbus_client_disconnected(caller);
                self.reconcile_expired_temp_profile_leases();
                revoked_disconnected_caller = true;
            }
        }
        if deferred_watcher_mismatch_reconcile_power && !self.write_aborted_by_shutdown() {
            if let Some(_op_guard) = self.enter_hardware_op() {
                self.reconcile_power_state(false);
            }
        }
        if (deferred_watcher_mismatch_reconcile_leases || deferred_watcher_mismatch_reconcile_power)
            && !self.write_aborted_by_shutdown()
        {
            self.reconcile_expired_temp_profile_leases();
        }
        if !revoked_disconnected_caller
            && !is_named_pipe
            && acquires_session_bound
            && outcome_committed
            && admitted_watcher_epoch.is_some_and(|admitted_epoch| {
                self.facade.is_dbus_session_lease_admitted_with_epoch() != Some(admitted_epoch)
            })
        {
            let (_revoked_leases, revoked_power) = self.revoke_caller_session_state(caller);
            if revoked_power && !self.write_aborted_by_shutdown() {
                if let Some(_op_guard) = self.enter_hardware_op() {
                    self.reconcile_power_state(false);
                }
            }
            if !self.write_aborted_by_shutdown() {
                self.reconcile_expired_temp_profile_leases();
            }
            let had_idem_key = if let Some(ref key) = req_idempotency_key {
                let mut ds = self.lock_mutex(&self.disconnected_senders);
                if !ds
                    .revoked_session_idempotency_keys
                    .iter()
                    .any(|(c, k)| c == caller && k == key)
                {
                    if ds.revoked_session_idempotency_keys.len() >= 256 {
                        ds.revoked_session_idempotency_keys.pop_front();
                    }
                    ds.revoked_session_idempotency_keys
                        .push_back((caller.to_string(), key.clone()));
                }
                true
            } else {
                false
            };
            dto.outcome = ActionOutcome::Rejected(if had_idem_key {
                ActionError::non_retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "D-Bus disconnect watcher state changed during SessionBound lease execution; lease revoked — retry with a new idempotency_key",
                )
            } else {
                ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "D-Bus disconnect watcher state changed during SessionBound lease execution; lease revoked",
                )
            });
            revoked_disconnected_caller = true;
        }

        // #61: If SetTempProfile applied hardware but lease acquisition was subsequently rejected,
        // immediately restore the base profile so rejected leases leave no stale hardware effect.
        if is_temp_lease_cmd && applied_temp_hw && !outcome_committed {
            self.reconcile_expired_temp_profile_leases();
        }
        // Reconcile hardware immediately when AcquireLease(TempProfile) or a no-hw SetTempProfile
        // succeeds over a stale legacy temporary profile (or without matching lease state).
        if !revoked_disconnected_caller
            && is_temp_lease_cmd
            && !applied_temp_hw
            && outcome_committed
        {
            if let Some(lease_target) = self.facade.active_temp_profile_lease_target() {
                let resolved_lease_id = self.resolve_temp_profile_alias(&lease_target);
                let temp_matches_lease = matches!(
                    self.read_rw(&self.temp_profile_name).as_ref(),
                    Some((id, from_lease)) if *from_lease && id == &resolved_lease_id
                );
                if !temp_matches_lease {
                    if self.expire_due_power_requests() {
                        self.notify_power_event();
                    }
                    let base_id = self.base_profile_id_for_current_power_state();
                    let _ = self.apply_reconciled_lease_profile(&lease_target, &base_id, false);
                }
            }
        }

        // #55: After ClearTempProfile or ReleaseLease, recompute the effective temporary-profile
        // lease and restore the next eligible lease or base profile into StateStore + hardware.
        if is_clear_or_release && outcome_committed {
            self.reconcile_expired_temp_profile_leases();
        }

        // Run deferred post-DeleteCustomProfile lease reconciliation only after the scoped
        // ActionExecutor worker has finished and released any active CAS reservation, avoiding
        // a 3-way deadlock with `reconcile_temp_fan_curves_only()` -> `enter_non_cas_in_flight()`.
        if deferred_delete_profile_reconcile && !self.write_aborted_by_shutdown() {
            self.reconcile_expired_temp_profile_leases();
        }

        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    fn get_active_leases_json(&self, viewer: &str, viewer_uid: Option<u32>) -> String {
        // F-35: Strictly read-only on OffloadLane::Read (no `hw_reconcile_lock`, no hardware
        // mutations). Prune expired power requests in memory, let `facade.get_active_leases_json`
        // filter expired leases in memory, and wake the background worker asynchronously when
        // hardware reconciliation is needed.
        let expired_power = self.expire_due_power_requests();
        let temp_lease_needs_reconcile =
            matches!(
                self.read_rw(&self.temp_profile_name).as_ref(),
                Some((_, true))
            ) && self.facade.active_temp_profile_lease_target().is_none();
        let fan_lease_needs_reconcile = self.facade.needs_temp_fan_curves_reconcile();
        if expired_power || temp_lease_needs_reconcile || fan_lease_needs_reconcile {
            self.notify_power_event();
        }
        self.facade.get_active_leases_json(viewer, viewer_uid)
    }

    fn get_diagnostics_json(&self) -> String {
        let mut dto = self.facade.get_diagnostics_dto();
        let kind = self.platform.kind();
        let hw_available = !matches!(
            kind,
            ucc_hardware::PlatformBackendKind::Unsupported
                | ucc_hardware::PlatformBackendKind::WindowsWmi
        ) && !self.is_vendor_unsupported()
            && self.platform.is_available();
        let lifecycle_active = !self.is_shutting_down()
            && !matches!(
                dto.lifecycle,
                ucc_contracts::LifecycleState::Suspending
                    | ucc_contracts::LifecycleState::Suspended
                    | ucc_contracts::LifecycleState::ShuttingDown
                    | ucc_contracts::LifecycleState::Stopped
            );
        // #52: Separate read-only EC driver/sensor availability from protected lease ownership.
        // In auto-fan mode on a compatible Uwcc driver without a claimed dead-man lease, EC
        // availability can be healthy while ownership remains `Free`.
        let ec_driver_available = if !hw_available || !lifecycle_active {
            false
        } else {
            match kind {
                ucc_hardware::PlatformBackendKind::Uwcc => {
                    super::system_info::classify_uwcc_deadman_health(self.uwcc_info).0
                }
                ucc_hardware::PlatformBackendKind::TuxedoIo
                | ucc_hardware::PlatformBackendKind::Mock => true,
                ucc_hardware::PlatformBackendKind::WindowsWmi
                | ucc_hardware::PlatformBackendKind::Unsupported => false,
            }
        };
        let ec_lease_owned = ec_driver_available
            && !ucc_config::is_read_only_preview()
            && matches!(dto.ownership, ucc_contracts::OwnershipState::Claimed(_))
            && match kind {
                ucc_hardware::PlatformBackendKind::Uwcc => self.platform.is_deadman_lease_claimed(),
                ucc_hardware::PlatformBackendKind::TuxedoIo
                | ucc_hardware::PlatformBackendKind::Mock => {
                    self.hardware_activated.load(Ordering::Acquire)
                }
                ucc_hardware::PlatformBackendKind::WindowsWmi
                | ucc_hardware::PlatformBackendKind::Unsupported => false,
            };
        // #52: Keep process lifecycle (`Running`) distinct from physical EC ownership and EC
        // domain availability without clobbering unrelated non-EC domains (sysfs/NVML/HID/BLE).
        if !ec_lease_owned {
            if matches!(dto.ownership, ucc_contracts::OwnershipState::Claimed(_)) {
                dto.ownership = ucc_contracts::OwnershipState::Free;
            }
            if !ec_driver_available && dto.transition_status == "converged" {
                dto.transition_status = "unknown".to_string();
            }
            let current_ec = dto.domain_health.get("ec").map(String::as_str);
            if current_ec != Some("poisoned") {
                if !ec_driver_available {
                    dto.domain_health
                        .insert("ec".to_string(), "unavailable".to_string());
                } else if !matches!(current_ec, Some("healthy" | "degraded" | "recovering")) {
                    dto.domain_health
                        .insert("ec".to_string(), "healthy".to_string());
                }
            }
        }
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }
    fn get_ec_extended_status_json(&self) -> String {
        self.ec_ext_status_json_impl()
    }
    fn get_ec_diagnostics_json(&self) -> String {
        self.ec_diagnostics_json_impl()
    }
    fn get_cpu_load_l2_json(&self) -> String {
        self.sample_cpu_load_l2_json()
    }
    fn get_has_discrete_gpu_ec(&self) -> bool {
        self.ec_has_discrete_gpu_impl()
    }
    fn get_win_key_lock(&self) -> bool {
        self.ec_get_win_key_lock_impl()
    }
    fn set_win_key_lock(&self, locked: bool) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_win_key_lock_impl(locked)
    }
    fn get_touchpad_locked(&self) -> bool {
        self.ec_get_touchpad_locked_impl()
    }
    fn set_touchpad_locked(&self, locked: bool) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_touchpad_locked_impl(locked)
    }
    fn get_type_c_power_priority(&self) -> String {
        self.ec_get_type_c_priority_impl()
    }
    fn set_type_c_power_priority(&self, p: &str) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_type_c_priority_impl(p)
    }
    fn get_ac_auto_boot(&self) -> bool {
        self.ec_get_ac_auto_boot_impl()
    }
    fn set_ac_auto_boot(&self, en: bool) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_ac_auto_boot_impl(en)
    }
    fn get_lightbar_battery_state_json(&self) -> String {
        self.ec_get_lightbar_battery_json_impl()
    }
    fn set_lightbar_battery_state_json(&self, j: &str) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_lightbar_battery_json_impl(j)
    }
    fn get_storage_drain_json(&self) -> String {
        self.ec_get_storage_drain_json_impl()
    }
    fn set_storage_drain_json(&self, j: &str) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_storage_drain_json_impl(j)
    }
    fn get_fan_switch_speed_json(&self) -> String {
        self.ec_get_fan_switch_speed_json_impl()
    }
    fn set_fan_switch_speed(&self, en: bool, lvl: u8) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_fan_switch_speed_impl(en, lvl)
    }
    fn get_tcc_target_temp_amd(&self) -> i32 {
        self.ec_get_tcc_target_temp_amd_impl()
    }
    fn set_tcc_target_temp_amd(&self, t: i32) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_tcc_target_temp_amd_impl(t)
    }
    fn set_turbo_mode_0x1a(&self) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && !self.is_ec_poisoned()
            && self.ec_set_turbo_mode_0x1a_impl()
    }
    fn get_dgpu_tuning_json(&self) -> String {
        self.get_dgpu_tuning_json_impl()
    }
    fn set_dgpu_tuning_json(&self, payload: &str) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && self.set_dgpu_tuning_json_impl(payload)
    }
    fn reset_dgpu_tuning(&self) -> bool {
        self.check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_ok()
            && self.reset_dgpu_tuning_impl()
    }
}

impl LiveUccdBackend {
    /// Internal non-D-Bus temp-profile setter (e.g. WMI `toggle_custom_max`) bypassing the
    /// D-Bus `NameOwnerChanged` watcher gate while enforcing runtime lifecycle/ownership gates (`R7`).
    pub(super) fn set_temp_profile_internal(
        &self,
        profile_name: &str,
        allow_during_resume: bool,
    ) -> bool {
        self.set_temp_profile_with_resume(profile_name, allow_during_resume)
    }

    /// Internal resume-aware temp-profile setter shared by `UccdBackend::set_temp_profile`
    /// (`allow_during_resume = false`) and `apply_reconciled_lease_profile` (`#55`).
    pub(super) fn set_temp_profile_with_resume(
        &self,
        profile_name: &str,
        allow_during_resume: bool,
    ) -> bool {
        self.set_temp_profile_with_resume_and_lease(profile_name, allow_during_resume, false)
    }

    pub(super) fn set_temp_profile_with_resume_and_lease(
        &self,
        profile_name: &str,
        allow_during_resume: bool,
        from_lease: bool,
    ) -> bool {
        let allowed = if allow_during_resume {
            self.allows_runtime_resume_reconcile()
        } else {
            self.allows_runtime_mutation()
        };
        if !allowed
            || self.is_tx_journal_blocked()
            || (!from_lease && self.facade.active_temp_profile_lease_target().is_some())
        {
            return false;
        }
        let exec = || -> bool {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            if !from_lease && self.facade.active_temp_profile_lease_target().is_some() {
                return false;
            }
            if profile_name.trim().is_empty() {
                if ucc_config::is_read_only_preview() || self.write_aborted_by_shutdown() {
                    return false;
                }
                if self.is_vendor_unsupported() {
                    if self.expire_due_power_requests() {
                        self.notify_power_event();
                    }
                    let phys_src = self.detect_physical_power_source();
                    if let Some(lease_target) = self.facade.active_temp_profile_lease_target() {
                        if !from_lease {
                            return false;
                        }
                        let dec = self.current_decision_state_for(phys_src);
                        let base_id = self.base_profile_id_for_decision(&dec);
                        return self.apply_reconciled_lease_profile(
                            &lease_target,
                            &base_id,
                            allow_during_resume,
                        );
                    }
                    let Some((
                        committed_phys_src,
                        wc_connected,
                        dec_revision,
                        committed,
                        commit_epoch,
                        base_sync_seq,
                        reapply_pending,
                    )) = ({
                        let _guard = self.lock_mutex(&self.hw_reconcile_lock);
                        let still_allowed = if allow_during_resume {
                            self.allows_runtime_resume_reconcile()
                        } else {
                            self.allows_runtime_mutation()
                        };
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || !still_allowed
                            || self.is_tx_journal_blocked()
                            || self.facade.active_temp_profile_lease_target().is_some()
                        {
                            return false;
                        }
                        let committed_phys_src = self.detect_physical_power_source();
                        let dec = self.current_decision_state_for(committed_phys_src);
                        let wc_connected = dec.water_cooler_connected;
                        let apply_state = dec.profile_state.as_str().to_string();
                        let phys_fallback = dec.effective.as_str().to_string();
                        let target_profile = {
                            let s = self.read_rw(&self.settings);
                            match s.get_active_profile_for_mode_with_fallback(
                                &apply_state,
                                Some(&phys_fallback),
                            ) {
                                Some(p) => p.clone(),
                                None => {
                                    let cur = self.read_rw(&self.active_profile).clone();
                                    if s.profiles.contains_key(&cur.id) {
                                        cur
                                    } else {
                                        default_high_performance_profile()
                                    }
                                }
                            }
                        };
                        if target_profile.validate().is_err() {
                            return false;
                        }
                        let committed = self.resolve_profile_with_fan_preset(&target_profile);
                        *self.write_rw(&self.temp_profile_name) = None;
                        *self.lock_mutex(&self.temporary_fan_curves) = None;
                        *self.lock_mutex(&self.temporary_saved_fan_profile_id) = None;
                        self.lock_mutex(&self.fan_controller)
                            .clear_temporary_curves();
                        self.facade.clear_applied_temp_fan_lease();
                        *self.lock_mutex(&self.last_applied_profile_state) = Some(apply_state);
                        let commit_epoch = {
                            let mut active_guard = self.write_rw(&self.active_profile);
                            *active_guard = committed.clone();
                            self.active_profile_replace_seq
                                .fetch_add(1, Ordering::SeqCst);
                            self.profile_commit_epoch
                                .fetch_add(1, Ordering::SeqCst)
                                .saturating_add(1)
                        };
                        let base_sync_seq = self
                            .base_profile_sync_seq
                            .fetch_add(1, Ordering::SeqCst)
                            .saturating_add(1);
                        let reapply_pending = self.mode_reapply_pending.load(Ordering::SeqCst)
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_ec_poisoned()
                            || self.is_tx_journal_blocked();
                        Some((
                            committed_phys_src,
                            wc_connected,
                            dec.revision,
                            committed,
                            commit_epoch,
                            base_sync_seq,
                            reapply_pending,
                        ))
                    })
                    else {
                        return false;
                    };
                    let _ = self
                        .facade
                        .sync_committed_base_profile_at_epoch_with_guards(
                            &committed.id,
                            false,
                            true,
                            reapply_pending,
                            Some(&self.mode_reapply_pending),
                            Some((&self.profile_commit_epoch, commit_epoch)),
                            Some((&self.base_profile_sync_seq, base_sync_seq)),
                        );
                    if self.profile_commit_epoch.load(Ordering::SeqCst) == commit_epoch
                        && !self.is_tx_journal_blocked()
                    {
                        self.emit_profile_changed(&committed);
                    }
                    {
                        let policy_guard = self.read_rw(&self.power_policy);
                        let mut last = self.lock_mutex(&self.last_policy_json);
                        if policy_guard.revision() == dec_revision
                            && self.water_cooler_connected.load(Ordering::SeqCst) == wc_connected
                            && self.detect_physical_power_source() == committed_phys_src
                        {
                            let policy_json = policy_guard
                                .evaluate_redacted(committed_phys_src, wc_connected)
                                .status
                                .to_string();
                            let had_prev = last.is_some();
                            if last.as_deref() != Some(policy_json.as_str()) {
                                *last = Some(policy_json.clone());
                                drop(last);
                                drop(policy_guard);
                                if had_prev {
                                    self.emit_signal(DbusSignalEvent::PowerPolicyChanged {
                                        json: policy_json,
                                    });
                                }
                            }
                        }
                    }
                    if self.facade.needs_temp_fan_curves_reconcile() {
                        self.notify_power_event();
                    }
                    return true;
                }
                let applied = self.reconcile_power_state_checked(true, allow_during_resume);
                if self.facade.needs_temp_fan_curves_reconcile() {
                    self.notify_power_event();
                }
                return applied;
            }
            let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
            for _ in 0..3 {
                if !from_lease && self.facade.active_temp_profile_lease_target().is_some() {
                    return false;
                }
                let found = {
                    let settings = self.read_rw(&self.settings);
                    settings.get_profile_or_builtin(profile_name).cloned()
                };
                let Some(prof) = found else {
                    return false;
                };
                match self.apply_profile_txn_with_resume(
                    &prof,
                    true,
                    None,
                    None,
                    None,
                    Some(&prof),
                    None,
                    TempProfileOp::Set {
                        id: prof.id.clone(),
                        from_lease,
                    },
                    allow_during_resume,
                ) {
                    ApplyOutcome::Committed => return true,
                    ApplyOutcome::SupersededReconciled
                    | ApplyOutcome::Failed
                    | ApplyOutcome::OutcomeUnknown => return false,
                    ApplyOutcome::StaleRevision => continue,
                }
            }
            false
        };
        if allow_during_resume {
            exec()
        } else {
            self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx, exec)
                .unwrap_or(false)
        }
    }

    /// Unified gate for legacy D-Bus fan curve mutations (`SetFanProfileCPU`, `SetFanProfileDGPU`,
    /// `ApplyFanProfiles`, `RevertFanProfiles`): serializes under `fan_curves_io_lock` and rejects
    /// while any `TempFanCurves` lease is active (`R10-A2-002`).
    pub(super) fn run_legacy_fan_curves_mutation<F>(&self, op: F) -> bool
    where
        F: FnOnce() -> bool,
    {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLock)
            .is_err()
        {
            return false;
        }
        if self.has_active_temp_fan_curves_lease() {
            return false;
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            let _fan_io = self.lock_mutex(&self.fan_curves_io_lock);
            if self.has_active_temp_fan_curves_lease() {
                return false;
            }
            op()
        })
        .unwrap_or(false)
    }

    /// Revokes only `caller`'s session-bound leases and `power_policy` requests (without marking
    /// `caller` as disconnected in `disconnected_senders`), returning
    /// `(revoked_leases, revoked_power)` (`R6-P1`).
    pub(super) fn revoke_caller_session_state(&self, caller: &str) -> (bool, bool) {
        if caller.is_empty() {
            return (false, false);
        }
        let revoked_leases = self.facade.revoke_session_leases(caller) > 0;
        let revoked_power = {
            let mut policy = self.write_rw(&self.power_policy);
            {
                let mut expiries = self.lock_mutex(&self.power_request_expiries);
                expiries.retain(|(req_owner, _), _| req_owner != caller);
                let next = expiries.values().copied().min().unwrap_or(u64::MAX);
                self.next_power_request_expiry_ns
                    .store(next, Ordering::Release);
            }
            let existed = policy.requests().keys().any(|(o, _)| o == caller);
            if existed {
                policy.remove_owner(caller);
            }
            existed
        };
        (revoked_leases, revoked_power)
    }

    /// Atomically updates `power_policy` and `power_request_expiries` under `disconnected_senders`
    /// -> `power_policy` -> `power_request_expiries` lock order (`W3-R2 P2-3`, `R6-P2`).
    pub(super) fn register_power_request_with_sender_and_ttl(
        &self,
        sender: &str,
        name: &str,
        reason: &str,
        mode_val: &str,
        ttl_ms: Option<u64>,
    ) -> bool {
        let is_dbus_unique = sender.starts_with(':');
        let requires_watcher_admission = is_dbus_unique && ttl_ms.is_none();
        if requires_watcher_admission && !self.is_dbus_session_lease_admitted() {
            return false;
        }
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return false;
        }
        // R6-P2: Register non-local senders (D-Bus unique and Named Pipe) in
        // `in_flight_session_calls` with an RAII guard BEFORE pinning the watcher epoch and
        // acquiring arbiter/hardware locks so mid-flight disconnects and watcher ABA transitions
        // fail closed.
        struct InFlightPowerCallGuard<'a> {
            backend: &'a LiveUccdBackend,
            id: u64,
        }
        impl Drop for InFlightPowerCallGuard<'_> {
            fn drop(&mut self) {
                let mut disconnected = self.backend.lock_mutex(&self.backend.disconnected_senders);
                disconnected
                    .in_flight_session_calls
                    .retain(|(entry_id, _, _)| *entry_id != self.id);
            }
        }
        let in_flight_tracker = if !sender.is_empty() && sender != "local" {
            let mut disconnected = self.lock_mutex(&self.disconnected_senders);
            if is_dbus_unique && disconnected.seen.contains_key(sender) {
                return false;
            }
            let id = disconnected.next_in_flight_id;
            disconnected.next_in_flight_id = disconnected.next_in_flight_id.saturating_add(1);
            let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            disconnected.in_flight_session_calls.push((
                id,
                sender.to_string(),
                std::sync::Arc::clone(&flag),
            ));
            drop(disconnected);
            Some((flag, InFlightPowerCallGuard { backend: self, id }))
        } else {
            None
        };
        let admitted_epoch = if requires_watcher_admission {
            let Some(ep) = self.is_dbus_session_lease_admitted_with_epoch() else {
                return false;
            };
            Some(ep)
        } else {
            None
        };
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P2Interactive, || {
            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            if self
                .check_mutation_gate(MutationGatePolicy::UnderHwLock)
                .is_err()
            {
                return false;
            }
            let owner = if sender.is_empty() { "local" } else { sender };
            if let Some(ep) = admitted_epoch {
                if self.is_dbus_session_lease_admitted_with_epoch() != Some(ep) {
                    return false;
                }
            }
            if in_flight_tracker
                .as_ref()
                .is_some_and(|(flag, _)| flag.load(Ordering::Acquire))
            {
                return false;
            }
            if self.expire_due_power_requests() {
                self.notify_power_event();
            }
            let ok = {
                let _disc_guard = if owner != "local" {
                    let disconnected = self.lock_mutex(&self.disconnected_senders);
                    if disconnected.seen.contains_key(owner) {
                        return false;
                    }
                    Some(disconnected)
                } else {
                    None
                };
                if in_flight_tracker
                    .as_ref()
                    .is_some_and(|(flag, _)| flag.load(Ordering::Acquire))
                {
                    return false;
                }
                let mut policy = self.write_rw(&self.power_policy);
                if let Some(ep) = admitted_epoch {
                    if self.is_dbus_session_lease_admitted_with_epoch() != Some(ep) {
                        return false;
                    }
                }
                let registered = policy.register_request(owner, name, reason, mode_val);
                if registered {
                    let key = (owner.to_string(), name.to_string());
                    let mut expiries = self.lock_mutex(&self.power_request_expiries);
                    if let Some(ms) = ttl_ms {
                        let deadline_ns = self
                            .clock
                            .awake_now()
                            .saturating_add(ms.saturating_mul(1_000_000));
                        expiries.insert(key, deadline_ns);
                        self.next_power_request_expiry_ns
                            .fetch_min(deadline_ns, Ordering::Release);
                    } else {
                        expiries.remove(&key);
                    }
                }
                registered
            };
            let _temp_fan_reconcile_guard = TempFanCurvesReconcileGuard(self);
            if ok {
                self.reconcile_power_state(false);
            }
            ok
        })
        .unwrap_or(false)
    }

    pub(super) fn resolve_temp_profile_alias(&self, profile_id: &str) -> String {
        let trimmed = profile_id.trim();
        let s = self.read_rw(&self.settings);
        if let Some(p) = s.get_profile_or_builtin(trimmed) {
            return p.id.clone();
        }
        if let Some(p) = s
            .profiles
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            return p.id.clone();
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "performance" | "high_performance" => {
                ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string()
            }
            "quiet" => ucc_config::PROFILE_ID_QUIET.to_string(),
            "powersave" => ucc_config::PROFILE_ID_MAX_ENERGY_SAVE.to_string(),
            "balanced" | "office" => ucc_config::PROFILE_ID_OFFICE.to_string(),
            _ => trimmed.to_string(),
        }
    }

    /// Validates and persists a deferred base profile (`SetActiveProfile`) into `state_map`
    /// without touching hardware while an overriding `TempProfile` lease is active (`W12-06`).
    fn persist_deferred_base_profile(
        &self,
        id: &str,
    ) -> Result<serde_json::Value, ucc_contracts::ActionError> {
        use ucc_contracts::{ActionError, ActionErrorCode};
        let Some(_hw_guard) = self.enter_hardware_op() else {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "daemon is shutting down or activation blocks deferred base profile persistence",
            ));
        };
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "daemon lifecycle or profile journal blocks deferred base profile persistence",
            ));
        }
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "profile_id must not be blank",
            ));
        }
        let prof = {
            let settings = self.read_rw(&self.settings);
            settings.get_profile_or_builtin(trimmed).cloned()
        };
        let Some(prof) = prof else {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!("unknown profile_id: {trimmed}"),
            ));
        };
        if let Err(err) = prof.validate() {
            return Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                format!("invalid profile {trimmed}: {err}"),
            ));
        }
        if self.expire_due_power_requests() {
            self.notify_power_event();
        }
        let state_key = self
            .current_decision_state_for(self.detect_physical_power_source())
            .profile_state
            .as_str()
            .to_string();
        let mut validation_err: Option<ActionError> = None;
        let persisted = self.update_settings_with_commit(
            |s| {
                if self.is_tx_journal_blocked()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || !self.allows_runtime_mutation()
                {
                    return None;
                }
                let Some(live_prof) = s.get_profile_or_builtin(&prof.id).cloned() else {
                    validation_err = Some(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("unknown profile_id: {trimmed}"),
                    ));
                    return None;
                };
                if let Err(err) = live_prof.validate() {
                    validation_err = Some(ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        format!("invalid profile {trimmed}: {err}"),
                    ));
                    return None;
                }
                s.state_map.insert(state_key.clone(), live_prof.id.clone());
                Some(live_prof.id)
            },
            || {
                self.base_profile_sync_seq.fetch_add(1, Ordering::SeqCst);
            },
        );
        if let Some(err) = validation_err {
            return Err(err);
        }
        match persisted {
            Some(persisted_id) if !self.is_tx_journal_blocked() => {
                *self.lock_mutex(&self.last_applied_profile_state) = None;
                if self.facade.active_temp_profile_lease_target().is_none() {
                    self.notify_power_event();
                }
                Ok(serde_json::json!({ "profile_id": persisted_id }))
            }
            _ => Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "deferred base profile persistence failed or durability is uncertain",
            )),
        }
    }

    fn delete_custom_profile_without_lease_reconcile(&self, profile_id: &str) -> (bool, bool) {
        if self
            .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
            .is_err()
        {
            return (false, false);
        }
        self.run_arbited_write(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx, || {
            self.delete_custom_profile_impl(profile_id)
        })
        .unwrap_or((false, false))
    }

    fn is_profile_core_command(cmd: &ucc_contracts::CoreCommand) -> bool {
        use ucc_contracts::{CoreCommand, LeaseResource};
        matches!(
            cmd,
            CoreCommand::SetActiveProfile { .. }
                | CoreCommand::ApplyProfile { .. }
                | CoreCommand::SetTempProfile { .. }
                | CoreCommand::ClearTempProfile
                | CoreCommand::AddCustomProfile { .. }
                | CoreCommand::SaveCustomProfile { .. }
                | CoreCommand::UpdateCustomProfile { .. }
                | CoreCommand::DeleteCustomProfile { .. }
                | CoreCommand::AcquireLease {
                    resource: LeaseResource::TempProfile,
                    ..
                }
        )
    }

    fn dispatch_m16_domain_command(
        &self,
        cmd: &ucc_contracts::CoreCommand,
        caller: &str,
        deferred_delete_profile_reconcile: &mut bool,
    ) -> Result<serde_json::Value, ucc_contracts::ActionError> {
        use ucc_contracts::{ActionError, ActionErrorCode, CoreCommand};

        let is_profile_cmd = Self::is_profile_core_command(cmd);
        if is_profile_cmd && self.is_tx_journal_blocked() {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "profile journal recovery blocks mutations until reconciled",
            ));
        }

        let result = match cmd {
            CoreCommand::SetChargeThresholds {
                start_percent,
                end_percent,
            } => {
                let domain = if self.is_domain_poisoned(HardwareDomain::SysfsDevice) {
                    HardwareDomain::SysfsDevice
                } else {
                    let Some(_probe_guard) = self.enter_worker_hw_op() else {
                        return Err(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "hardware controller rejected or failed command",
                        ));
                    };
                    if self.write_aborted_by_shutdown()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        return Err(ActionError::retryable(
                            ActionErrorCode::HardwareUnavailable,
                            "hardware controller rejected or failed command",
                        ));
                    }
                    if self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                        || self.has_charge_threshold_sysfs_pair()
                        // Re-check poison state after the probe to catch mid-probe poisoning.
                        || self.is_domain_poisoned(HardwareDomain::SysfsDevice)
                    {
                        HardwareDomain::SysfsDevice
                    } else {
                        HardwareDomain::Ec
                    }
                };
                self.run_arbited_write(domain, ArbiterPriority::P2Interactive, || {
                    self.set_charge_thresholds_pair_for_domain(
                        *start_percent,
                        *end_percent,
                        Some(domain),
                    )
                })
                .unwrap_or_else(|| {
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "hardware controller rejected or failed command",
                    ))
                })
            }
            CoreCommand::SetMuxBootMode { mode } => {
                let mode_str = match mode {
                    0 => "mshybrid",
                    1 => "dgpu_only",
                    2 => "igpu_only",
                    _ => {
                        return Err(ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            "invalid mux boot mode",
                        ));
                    }
                };
                if self.set_mux_boot_mode(mode_str) {
                    Ok(serde_json::json!({ "mode": mode_str }))
                } else {
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "mux boot mode write failed",
                    ))
                }
            }
            CoreCommand::SetBatchStateMap { entries } => {
                let mut map = serde_json::Map::with_capacity(entries.len());
                let mut seen_norm = std::collections::HashSet::with_capacity(entries.len());
                for (k, v) in entries {
                    let norm = k
                        .parse::<ucc_core::ProfileState>()
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_else(|_| k.clone());
                    if !seen_norm.insert(norm)
                        || map
                            .insert(k.clone(), serde_json::Value::String(v.clone()))
                            .is_some()
                    {
                        return Err(ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            "duplicate state_map key in SetBatchStateMap",
                        ));
                    }
                }
                let json_str = serde_json::Value::Object(map).to_string();
                if self.set_batch_state_map(&json_str) {
                    Ok(serde_json::Value::Null)
                } else {
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "hardware controller rejected or failed command",
                    ))
                }
            }
            _ => {
                let ok = match cmd {
                    CoreCommand::SetActiveProfile { profile_id } => {
                        self.set_active_profile(profile_id)
                    }
                    CoreCommand::ApplyProfile { profile_json } => self.apply_profile(profile_json),
                    CoreCommand::AddCustomProfile { profile_json }
                    | CoreCommand::SaveCustomProfile { profile_json } => {
                        self.save_custom_profile(profile_json)
                    }
                    CoreCommand::UpdateCustomProfile { profile_json } => {
                        self.update_custom_profile(profile_json)
                    }
                    CoreCommand::RegisterPowerRequest {
                        app_id,
                        mode,
                        ttl_ms,
                    } => self.register_power_request_with_sender_and_ttl(
                        caller,
                        app_id,
                        "m16_action",
                        mode,
                        *ttl_ms,
                    ),
                    CoreCommand::UnregisterPowerRequest { app_id } => {
                        self.unregister_power_request_with_sender(caller, app_id)
                    }
                    CoreCommand::DeleteCustomProfile { profile_id } => {
                        let (deleted, reconcile_leases) =
                            self.delete_custom_profile_without_lease_reconcile(profile_id);
                        if reconcile_leases {
                            *deferred_delete_profile_reconcile = true;
                        }
                        deleted
                    }
                    CoreCommand::SetManualPowerMode { mode } => self.set_manual_power_mode(mode),
                    CoreCommand::SetStateMap {
                        state_key,
                        profile_id,
                    } => self.set_state_map(state_key, profile_id),

                    CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                        if self
                            .check_mutation_gate(MutationGatePolicy::PreLock)
                            .is_err()
                        {
                            false
                        } else {
                            self.run_arbited_write(
                                HardwareDomain::Ec,
                                ArbiterPriority::P2Interactive,
                                || {
                                    let _fan_io = self.lock_mutex(&self.fan_curves_io_lock);
                                    self.apply_fan_profiles_impl(fan_profiles_json)
                                },
                            )
                            .unwrap_or(false)
                        }
                    }
                    CoreCommand::RevertFanProfiles => {
                        if self
                            .check_mutation_gate(MutationGatePolicy::PreLock)
                            .is_err()
                        {
                            false
                        } else {
                            let reverted = self
                                .run_arbited_write(
                                    HardwareDomain::Ec,
                                    ArbiterPriority::P2Interactive,
                                    || {
                                        let _fan_io = self.lock_mutex(&self.fan_curves_io_lock);
                                        self.revert_fan_profiles_impl()
                                    },
                                )
                                .unwrap_or(false);
                            if reverted && self.water_cooler_enabled.load(Ordering::SeqCst) {
                                self.replay_active_cooler_profile();
                            }
                            reverted
                        }
                    }
                    CoreCommand::SetNvidiaPowerOffset { offset_watts } => {
                        self.set_nvidia_power_offset(*offset_watts)
                    }
                    CoreCommand::SetChargeProfile { profile } => self.set_charging_profile(profile),
                    CoreCommand::SetPowerDeviceSettings { settings_json } => {
                        self.set_power_device_settings_json(settings_json)
                    }
                    CoreCommand::SetKeyboardBacklightStates { states_json } => {
                        self.set_keyboard_backlight_states_json(states_json)
                    }
                    CoreCommand::SetLightbarSettings { settings_json } => {
                        self.set_lightbar_settings_json(settings_json)
                    }
                    CoreCommand::SetWaterCoolerFanSpeed { percent } => {
                        self.set_water_cooler_fan_speed(i32::from(*percent))
                    }
                    CoreCommand::SetWaterCoolerPumpVoltage { voltage_code } => {
                        self.set_water_cooler_pump_voltage(*voltage_code)
                    }
                    CoreCommand::SetWaterCoolerAutoControl { enabled } => {
                        self.set_water_cooler_auto_control(*enabled)
                    }
                    CoreCommand::EnableWaterCooler { enabled } => {
                        self.enable_water_cooler(*enabled)
                    }
                    CoreCommand::SetModeButtonAction { action } => {
                        self.set_mode_button_action(action.clone())
                    }
                    CoreCommand::SetSensorDataCollectionStatus { enabled } => {
                        self.set_sensor_data_collection_status_impl(*enabled)
                    }
                    _ => false,
                };
                if ok {
                    Ok(serde_json::Value::Null)
                } else {
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "hardware controller rejected or failed command",
                    ))
                }
            }
        }?;

        if is_profile_cmd && self.is_tx_journal_blocked() {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "settings durability uncertain",
            ));
        }
        // Advance published revision in StateStore on confirmed domain command execution.
        let _ = self.facade.record_hardware_applied(0);
        Ok(result)
    }
}
