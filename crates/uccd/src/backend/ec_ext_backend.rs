// SPDX-License-Identifier: GPL-3.0-or-later
//! `LiveUccdBackend` wiring for [`ucc_hardware::EcExtendedFeatures`], EC startup handshake,
//! resume / WMI `0x00AB` volatile state re-apply, and `cpu_load_l2` telemetry sampling.

#![forbid(unsafe_code)]

use super::cpu_load_l2::{read_cpu_l2_cache_map, CpuLoadSampler};
use super::dbus_impl::{ARBITER_WRITE_TIMEOUT, IN_ARBITED_WRITE};
use super::LiveUccdBackend;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use ucc_daemon_core::{ArbiterPriority, HardwareDomain, HardwareHealth};
use ucc_dbus::ec_ext_dbus::{
    parse_lightbar_battery_patch, parse_storage_drain_command, StorageDrainCommand,
};
use ucc_hardware::{PlatformError, TypeCPowerPriority};

static CPU_LOAD_SAMPLER: OnceLock<Mutex<CpuLoadSampler>> = OnceLock::new();
static CPU_L2_CACHE_MAP: OnceLock<BTreeMap<u32, u32>> = OnceLock::new();

impl LiveUccdBackend {
    /// Admits and executes a synchronous hardware mutation through `HardwareArbiter::execute_sync`.
    pub(super) fn run_arbited_write<T>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        op: impl FnOnce() -> T,
    ) -> Option<T> {
        let prev_slot = IN_ARBITED_WRITE.with(std::cell::Cell::get);
        if let Some((active_domain, admitted_epoch)) = prev_slot {
            if active_domain == domain {
                if self.facade.arbiter().domain_health(domain) == HardwareHealth::Poisoned {
                    return None;
                }
                let still_admitted = match admitted_epoch {
                    Some(epoch) => {
                        if self.was_hardware_activated() {
                            self.facade.allows_claimed_runtime_mutation() == Some(epoch)
                        } else {
                            matches!(
                                self.facade.arbiter().ownership_and_epoch(),
                                (ucc_contracts::OwnershipState::Claimed(_), cur) if cur == epoch
                            ) && !self.facade.arbiter().p0_latch_active()
                                && self.facade.allows_mutation()
                        }
                    }
                    None => !self.was_hardware_activated() && self.facade.allows_mutation(),
                };
                return still_admitted.then(op);
            }
        }

        struct ReentrancyGuard(Option<(HardwareDomain, Option<u64>)>);
        impl Drop for ReentrancyGuard {
            fn drop(&mut self) {
                IN_ARBITED_WRITE.with(|slot| slot.set(self.0));
            }
        }

        if self.facade.arbiter().domain_health(domain) == HardwareHealth::Poisoned {
            return None;
        }
        if !self.was_hardware_activated()
            && matches!(
                self.facade.arbiter().ownership(),
                ucc_contracts::OwnershipState::Free
            )
        {
            IN_ARBITED_WRITE.with(|slot| slot.set(Some((domain, None))));
            let _reentrancy_guard = ReentrancyGuard(prev_slot);
            return self.allows_runtime_mutation().then(op);
        }

        match self.facade.arbiter().execute_sync(
            domain,
            priority,
            None,
            ARBITER_WRITE_TIMEOUT,
            |token| (!token.is_cancelled()).then(|| token.issued_epoch()),
        ) {
            Ok(Some(admitted_epoch)) => {
                let still_admitted = if self.was_hardware_activated() {
                    self.facade.allows_claimed_runtime_mutation() == Some(admitted_epoch)
                } else {
                    matches!(
                        self.facade.arbiter().ownership_and_epoch(),
                        (ucc_contracts::OwnershipState::Claimed(_), cur) if cur == admitted_epoch
                    ) && !self.facade.arbiter().p0_latch_active()
                        && self.facade.allows_mutation()
                };
                if !still_admitted {
                    return None;
                }
                IN_ARBITED_WRITE.with(|slot| slot.set(Some((domain, Some(admitted_epoch)))));
                let _reentrancy_guard = ReentrancyGuard(prev_slot);
                Some(op())
            }
            _ => None,
        }
    }

    /// Best-effort EC activation handshake called during daemon startup.
    pub(super) fn activate_ec_handshake_best_effort(&self) {
        let Some(ec) = self.platform.ec_extended() else {
            tracing::debug!(
                "Platform backend does not expose EcExtendedFeatures; skipping handshake"
            );
            return;
        };
        match ec.activate_ec_handshake(true) {
            Ok(activated) => {
                tracing::info!(activated, "EC activation handshake completed");
            }
            Err(PlatformError::Unsupported(msg)) => {
                tracing::debug!(
                    reason = msg,
                    "EC activation handshake unsupported on this chassis"
                );
            }
            Err(err) => {
                tracing::warn!(%err, "EC activation handshake failed (continuing startup)");
            }
        }
    }

    /// Best-effort re-apply of volatile EC battery / Type-C priority state after resume
    /// (`PrepareForSleep(false)`) or WMI `0x00AB` (`DC_ADAPTER_CHANGED`).
    pub(super) fn reapply_volatile_ec_state_best_effort(&self) {
        let Some(ec) = self.platform.ec_extended() else {
            return;
        };
        let (charging_profile, end_threshold) = {
            let s = self.read_rw(&self.settings);
            let prof = s
                .charging_profile
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(ToOwned::to_owned);
            let end = s
                .charge_end_threshold
                .filter(|&v| (20..=100).contains(&v))
                .map(|v| v as u8);
            (prof, end)
        };
        let type_c_prio = ec.read_type_c_power_priority().ok();
        match ec.reapply_volatile_ec_state(charging_profile.as_deref(), end_threshold, type_c_prio)
        {
            Ok(()) => {
                tracing::debug!("Volatile EC state re-applied after resume/adapter event");
            }
            Err(PlatformError::Unsupported(msg)) => {
                tracing::debug!(reason = msg, "Volatile EC state re-apply unsupported");
            }
            Err(err) => {
                tracing::warn!(%err, "Failed to re-apply volatile EC state");
            }
        }
    }

    /// Samples `/proc/stat` delta CPU load and caches sysfs L2 cache topology.
    pub(super) fn sample_cpu_load_l2_json(&self) -> String {
        let sampler = CPU_LOAD_SAMPLER.get_or_init(|| Mutex::new(CpuLoadSampler::new()));
        let sample = match sampler.lock() {
            Ok(mut guard) => guard.sample_from_proc_stat().unwrap_or_default(),
            Err(_) => return "{}".to_string(),
        };
        let l2_map = CPU_L2_CACHE_MAP
            .get_or_init(|| read_cpu_l2_cache_map(&self.sys_root.join("sys/devices/system/cpu")));
        json!({
            "avg_percent": sample.avg_percent,
            "cores": sample.cores,
            "l2_cache_map": l2_map,
        })
        .to_string()
    }

    pub(super) fn ec_ext_status_json_impl(&self) -> String {
        let Some(ec) = self.platform.ec_extended() else {
            return json!({ "supported": false }).to_string();
        };
        let type_c_supported = ec.supports_type_c_power_priority();
        let type_c_prio = ec.read_type_c_power_priority().ok().map(|p| match p {
            TypeCPowerPriority::Charging => "charging",
            TypeCPowerPriority::Performance => "performance",
        });
        let fan_switch = ec
            .read_fan_switch_speed()
            .ok()
            .map(|(enabled, level)| json!({ "enabled": enabled, "level": level }));
        json!({
            "supported": true,
            "has_discrete_gpu_ec": ec.has_discrete_gpu_ec().ok(),
            "ac_auto_boot": ec.read_ac_auto_boot().ok(),
            "supports_type_c_power_priority": type_c_supported,
            "type_c_power_priority": type_c_prio,
            "fan_switch_speed": fan_switch,
            "lightbar_battery": ec.read_lightbar_battery_state().ok(),
            "touchpad_enabled": ec.read_touchpad_enabled().ok(),
            "storage_drain": ec.read_storage_drain().ok(),
            "tcc_target_temp_amd": ec.read_tcc_target_temp_amd().ok(),
            "win_key_lock": self.platform.read_win_lock().ok(),
            "diagnostics": ec.read_extended_ec_telemetry().ok(),
        })
        .to_string()
    }

    pub(super) fn ec_diagnostics_json_impl(&self) -> String {
        let Some(ec) = self.platform.ec_extended() else {
            return "{}".to_string();
        };
        match ec.read_extended_ec_telemetry() {
            Ok(data) => serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string()),
            Err(_) => "{}".to_string(),
        }
    }

    pub(super) fn ec_has_discrete_gpu_impl(&self) -> bool {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.has_discrete_gpu_ec().ok())
            .unwrap_or(false)
    }

    pub(super) fn ec_get_win_key_lock_impl(&self) -> bool {
        self.platform.read_win_lock().unwrap_or(false)
    }

    pub(super) fn ec_set_win_key_lock_impl(&self, locked: bool) -> bool {
        self.platform.set_win_lock(locked).is_ok()
    }

    pub(super) fn ec_get_touchpad_locked_impl(&self) -> bool {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_touchpad_enabled().ok())
            .map(|enabled| !enabled)
            .unwrap_or(false)
    }

    pub(super) fn ec_set_touchpad_locked_impl(&self, locked: bool) -> bool {
        self.platform
            .ec_extended()
            .is_some_and(|ec| ec.set_touchpad_enabled(!locked).is_ok())
    }

    pub(super) fn ec_get_type_c_priority_impl(&self) -> String {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_type_c_power_priority().ok())
            .map(|p| match p {
                TypeCPowerPriority::Charging => "charging",
                TypeCPowerPriority::Performance => "performance",
            })
            .unwrap_or("unsupported")
            .to_string()
    }

    pub(super) fn ec_set_type_c_priority_impl(&self, priority: &str) -> bool {
        let prio = match priority.trim() {
            "charging" => TypeCPowerPriority::Charging,
            "performance" => TypeCPowerPriority::Performance,
            _ => return false,
        };
        self.platform
            .ec_extended()
            .is_some_and(|ec| ec.set_type_c_power_priority(prio).is_ok())
    }

    pub(super) fn ec_get_ac_auto_boot_impl(&self) -> bool {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_ac_auto_boot().ok())
            .unwrap_or(false)
    }

    pub(super) fn ec_set_ac_auto_boot_impl(&self, enabled: bool) -> bool {
        self.platform
            .ec_extended()
            .is_some_and(|ec| ec.set_ac_auto_boot(enabled).is_ok())
    }

    pub(super) fn ec_get_lightbar_battery_json_impl(&self) -> String {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_lightbar_battery_state().ok())
            .and_then(|st| serde_json::to_string(&st).ok())
            .unwrap_or_else(|| "{}".to_string())
    }

    pub(super) fn ec_set_lightbar_battery_json_impl(&self, json_str: &str) -> bool {
        let Ok(patch) = parse_lightbar_battery_patch(json_str) else {
            return false;
        };
        let Some(ec) = self.platform.ec_extended() else {
            return false;
        };
        if ec.set_lightbar_battery_power(patch.enabled).is_err() {
            return false;
        }
        if let (Some(r), Some(g), Some(b)) = (patch.red, patch.green, patch.blue) {
            return ec.set_lightbar_battery_rgb(r, g, b).is_ok();
        }
        true
    }

    pub(super) fn ec_get_storage_drain_json_impl(&self) -> String {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_storage_drain().ok())
            .and_then(|st| serde_json::to_string(&st).ok())
            .unwrap_or_else(|| "{}".to_string())
    }

    pub(super) fn ec_set_storage_drain_json_impl(&self, json_str: &str) -> bool {
        let Ok(cmd) = parse_storage_drain_command(json_str) else {
            return false;
        };
        let Some(ec) = self.platform.ec_extended() else {
            return false;
        };
        match cmd {
            StorageDrainCommand::Start {
                minutes,
                target_percent,
            } => ec.start_storage_drain(minutes, target_percent).is_ok(),
            StorageDrainCommand::Stop => ec.stop_storage_drain().is_ok(),
        }
    }

    pub(super) fn ec_get_fan_switch_speed_json_impl(&self) -> String {
        match self
            .platform
            .ec_extended()
            .and_then(|ec| ec.read_fan_switch_speed().ok())
        {
            Some((enabled, level)) => json!({ "enabled": enabled, "level": level }).to_string(),
            None => "{}".to_string(),
        }
    }

    pub(super) fn ec_set_fan_switch_speed_impl(&self, enabled: bool, level: u8) -> bool {
        if !ucc_dbus::ec_ext_dbus::is_valid_fan_switch_speed(level) {
            return false;
        }
        self.platform
            .ec_extended()
            .is_some_and(|ec| ec.set_fan_switch_speed(enabled, level).is_ok())
    }

    pub(super) fn ec_get_tcc_target_temp_amd_impl(&self) -> i32 {
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_tcc_target_temp_amd().ok())
            .map(i32::from)
            .unwrap_or(-1)
    }

    pub(super) fn ec_set_tcc_target_temp_amd_impl(&self, temp_c: i32) -> bool {
        if !ucc_dbus::ec_ext_dbus::is_valid_amd_tcc_temp(temp_c) {
            return false;
        }
        let Ok(temp) = u8::try_from(temp_c) else {
            return false;
        };
        self.platform
            .ec_extended()
            .is_some_and(|ec| ec.set_tcc_target_temp_amd(temp).is_ok())
    }

    pub(super) fn ec_set_turbo_mode_0x1a_impl(&self) -> bool {
        self.platform
            .ec_extended()
            .is_some_and(|ec| ec.set_turbo_mode_0x1a().is_ok())
    }
}
