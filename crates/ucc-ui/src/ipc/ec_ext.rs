// SPDX-License-Identifier: GPL-3.0-or-later
//! v2 `EcExtendedFeatures` D-Bus helpers, route reads, and client-side validation.

use super::Call;
use serde_json::{json, Value};

/// Returns `true` for v2 EC D-Bus getters that return `bool`.
pub(super) fn is_bool_read(name: &str) -> bool {
    matches!(
        name,
        "GetWinKeyLock" | "GetTouchpadLocked" | "GetAcAutoBoot" | "GetHasDiscreteGpuEc"
    )
}

/// Returns `true` for v2 EC D-Bus getters that return `i32`.
pub(super) fn is_i32_read(name: &str) -> bool {
    matches!(name, "GetLightbarPowerLimitPercent" | "GetTccTargetTempAmd")
}

/// Returns `true` for v2 EC D-Bus getters that return JSON strings.
pub(super) fn is_json_read(name: &str) -> bool {
    name.ends_with("JSON")
}

/// Appends v2 EC read calls appropriate for the active hub.
pub(super) fn append_route_reads(gets: &mut Vec<&'static str>, hub: usize, full: bool) {
    if !full {
        return;
    }
    match hub {
        2 => gets.extend(["GetFanSwitchSpeedJSON", "GetTccTargetTempAmd"]),
        3 => gets.extend([
            "GetTypeCPowerPriority",
            "GetAcAutoBoot",
            "GetStorageDrainJSON",
        ]),
        4 => gets.extend([
            "GetLightbarPowerLimitPercent",
            "GetLightbarBatteryStateJSON",
        ]),
        6 => gets.extend([
            "GetWinKeyLock",
            "GetTouchpadLocked",
            "GetTypeCPowerPriority",
            "GetAcAutoBoot",
            "GetLightbarPowerLimitPercent",
            "GetLightbarBatteryStateJSON",
            "GetStorageDrainJSON",
            "GetFanSwitchSpeedJSON",
            "GetTccTargetTempAmd",
        ]),
        7 | 8 => gets.push("GetEcDiagnosticsJSON"),
        _ => {}
    }
}

/// Validates v2 EC mutations before dispatching over D-Bus/IPC.
pub(super) fn validate_call(call: &Call) -> Result<(), String> {
    use ucc_dbus::ec_ext_dbus as ec;
    match call {
        Call::Text("SetTypeCPowerPriority", _, val) => {
            if !ec::is_valid_type_c_power_priority(val) {
                return Err("type-c power priority must be charging or performance".into());
            }
        }
        Call::Text("SetLightbarBatteryStateJSON", _, payload) => {
            ec::parse_lightbar_battery_patch(payload).map_err(|e| e.to_owned())?;
        }
        Call::Text("SetStorageDrainJSON", _, payload) => {
            ec::parse_storage_drain_command(payload).map_err(|e| e.to_owned())?;
        }
        Call::Text("SetDGpuTuningJSON", _, payload) => {
            ec::validate_dgpu_tuning_json(payload).map_err(|e| e.to_owned())?;
        }
        Call::Int("SetLightbarPowerLimitPercent", _, pct) => {
            if !(0..=100).contains(pct) {
                return Err("lightbar power limit must be 0..=100".into());
            }
        }
        Call::Int("SetTccTargetTempAmd", _, temp_c) => {
            if !ec::is_valid_amd_tcc_temp(*temp_c) {
                return Err("AMD TCC target temp must be 80..=120".into());
            }
        }
        Call::FanSwitch(_, level) if !ec::is_valid_fan_switch_speed(*level) => {
            return Err("fan switch speed level must be 0..=127".into());
        }
        _ => {}
    }
    Ok(())
}

/// Safe zeroed fallback when `GetCpuLoadL2JSON` is unavailable or returns invalid data.
pub(super) fn empty_cpu_load_json(now_ms: i64) -> Value {
    json!({
        "t": now_ms,
        "avg": 0,
        "cores": {},
    })
}
