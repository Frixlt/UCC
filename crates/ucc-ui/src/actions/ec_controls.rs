// SPDX-License-Identifier: GPL-3.0-or-later
//! Action handlers for v2 `EcExtendedFeatures` D-Bus controls.

use super::Dispatch;
use crate::{
    ipc::{Call, Route},
    model::Vm,
};
use serde_json::json;
use ucc_dbus::ec_ext_dbus as ec;

pub(super) fn handle(
    _vm: &mut Vm,
    _cmd: &str,
    k: &str,
    arg: &str,
    call: &mut Option<Call>,
    _route: &mut Route,
) -> Dispatch {
    match handle_inner(k, arg, call) {
        Some(d) => d,
        None => Dispatch::Invalid,
    }
}

fn parse_flag(s: &str) -> Option<bool> {
    match s {
        "1" | "true" | "on" => Some(true),
        "0" | "false" | "off" => Some(false),
        _ => None,
    }
}

fn handle_inner(k: &str, arg: &str, call: &mut Option<Call>) -> Option<Dispatch> {
    match k {
        "ec-win-lock" => {
            let locked = parse_flag(arg)?;
            *call = Some(Call::Switch("SetWinKeyLock", "locked", locked));
        }
        "ec-touchpad-lock" => {
            let locked = parse_flag(arg)?;
            *call = Some(Call::Switch("SetTouchpadLocked", "locked", locked));
        }
        "ec-type-c-priority" => {
            let prio = arg.trim();
            if !ec::is_valid_type_c_power_priority(prio) {
                return None;
            }
            *call = Some(Call::Text(
                "SetTypeCPowerPriority",
                "priority",
                prio.to_owned(),
            ));
        }
        "ec-ac-auto-boot" => {
            let enabled = parse_flag(arg)?;
            *call = Some(Call::Switch("SetAcAutoBoot", "enabled", enabled));
        }
        "ec-lightbar-limit" => {
            let pct = arg.parse::<i32>().ok()?;
            if !(0..=100).contains(&pct) {
                return None;
            }
            *call = Some(Call::Int("SetLightbarPowerLimitPercent", "percent", pct));
        }
        "ec-lightbar-bat" => {
            let parts: Vec<&str> = arg.split(':').collect();
            let enabled = parse_flag(parts.first()?)?;
            let payload = match parts.len() {
                1 => json!({ "enabled": enabled }),
                4 => {
                    let r = parts[1].parse::<u8>().ok()?;
                    let g = parts[2].parse::<u8>().ok()?;
                    let b = parts[3].parse::<u8>().ok()?;
                    json!({ "enabled": enabled, "red": r, "green": g, "blue": b })
                }
                _ => return None,
            }
            .to_string();
            ec::parse_lightbar_battery_patch(&payload).ok()?;
            *call = Some(Call::Text("SetLightbarBatteryStateJSON", "json", payload));
        }
        "ec-drain-start" => {
            let (mins_s, target_s) = arg.split_once(':')?;
            let minutes = mins_s.parse::<u16>().ok()?;
            let target_percent = target_s.parse::<u8>().ok()?;
            let payload = json!({
                "action": "start",
                "minutes": minutes,
                "target_percent": target_percent,
            })
            .to_string();
            ec::parse_storage_drain_command(&payload).ok()?;
            *call = Some(Call::Text("SetStorageDrainJSON", "json", payload));
        }
        "ec-drain-stop" => {
            let payload = json!({ "action": "stop" }).to_string();
            *call = Some(Call::Text("SetStorageDrainJSON", "json", payload));
        }
        "ec-fan-switch" => {
            let (en_s, lvl_s) = arg.split_once(':')?;
            let enabled = parse_flag(en_s)?;
            let level = lvl_s.parse::<u8>().ok()?;
            if !ec::is_valid_fan_switch_speed(level) {
                return None;
            }
            *call = Some(Call::FanSwitch(enabled, level));
        }
        "ec-tcc-amd" => {
            let temp_c = arg.parse::<i32>().ok()?;
            if !ec::is_valid_amd_tcc_temp(temp_c) {
                return None;
            }
            *call = Some(Call::Int("SetTccTargetTempAmd", "temp_c", temp_c));
        }
        _ => return Some(Dispatch::Skip),
    }
    Some(Dispatch::Handled)
}
