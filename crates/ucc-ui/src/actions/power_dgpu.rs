// SPDX-License-Identifier: GPL-3.0-or-later
use super::{next, Dispatch};
use crate::{
    device_policy,
    ipc::{Call, Route},
    model::*,
};
use serde_json::json;

pub(super) fn handle(
    vm: &mut Vm,
    cmd: &str,
    k: &str,
    arg: &str,
    call: &mut Option<Call>,
    _route: &mut Route,
) -> Dispatch {
    match handle_inner(vm, cmd, k, arg, call) {
        Some(d) => d,
        None => Dispatch::Invalid,
    }
}

fn snap_charge_threshold(
    which: &str,
    requested: u8,
    avail: &[u8],
    other: Option<u8>,
) -> Option<u8> {
    let mut best: Option<(u8, u8)> = None;
    for &cand in avail {
        let valid_pair = match (which, other) {
            ("from", Some(end)) => cand < end,
            ("to", Some(start)) => cand > start,
            _ => true,
        };
        if !valid_pair {
            continue;
        }
        let dist = cand.abs_diff(requested);
        match best {
            None => best = Some((dist, cand)),
            Some((best_dist, best_cand)) if (dist, cand) < (best_dist, best_cand) => {
                best = Some((dist, cand));
            }
            _ => {}
        }
    }
    best.map(|(_, cand)| cand)
}

fn handle_inner(
    vm: &mut Vm,
    cmd: &str,
    k: &str,
    arg: &str,
    call: &mut Option<Call>,
) -> Option<Dispatch> {
    let idx = || arg.split_once(':');
    match k {
        "mode" => {
            let mode = arg.parse::<ucc_core::ManualPowerMode>().ok()?;
            *call = Some(Call::Text("SetManualPowerMode", "mode", mode.to_string()))
        }
        "charging-profile" | "priority" => {
            let (avail, method, key) = if k == "priority" {
                (
                    "GetChargingPrioritiesAvailable",
                    "SetChargingPriority",
                    "priority",
                )
            } else {
                (
                    "GetChargingProfilesAvailable",
                    "SetChargingProfile",
                    "profile",
                )
            };
            if !array(vm.get(avail)).iter().any(|x| x == arg) {
                return None;
            }
            *call = Some(Call::Text(method, key, arg.to_owned()));
        }
        "charge" => {
            let (which, n) = idx()?;
            if which != "from" && which != "to" {
                return None;
            }
            let n = n.parse::<u8>().ok()?;
            let current = |k| vm.get(k).as_u64().and_then(|i| u8::try_from(i).ok());
            let options = if which == "from" {
                "GetChargeStartAvailableThresholds"
            } else {
                "GetChargeEndAvailableThresholds"
            };
            let avail: Vec<u8> = array(vm.get(options))
                .iter()
                .filter_map(|x| x.as_u64().and_then(|v| u8::try_from(v).ok()))
                .collect();
            let other = if which == "from" {
                current("GetChargeEndThreshold")
            } else {
                current("GetChargeStartThreshold")
            };
            let chosen = if avail.len() > 6 {
                snap_charge_threshold(which, n, &avail, other)?
            } else if avail.contains(&n) {
                n
            } else {
                return None;
            };
            let (m, a, b) = if which == "from" {
                ("SetChargeStartThreshold", Some(chosen), other)
            } else {
                ("SetChargeEndThreshold", other, Some(chosen))
            };
            ucc_core::charging::validate_charging_thresholds(a, b).ok()?;
            *call = Some(Call::Int(m, "value", chosen.into()))
        }
        "wake" | "enabled" | "policy" | "set-policy" | "device" | "set-device" => {
            let mut data = vm.draft.policy.clone()?;
            match k {
                "wake" => {
                    let wake = data["lid"]["wakeOnlyLidAndKeyboard"]
                        .as_bool()
                        .unwrap_or_default();
                    if !data["lid"].is_null() && !data["lid"].is_object() {
                        return None;
                    }
                    data["lid"]["wakeOnlyLidAndKeyboard"] = json!(!wake)
                }
                "enabled" => data["enabled"] = json!(data["enabled"] != true),
                "policy" | "set-policy" => {
                    let (mode, key, chosen) = if k == "set-policy" {
                        let (mode, rest) = idx()?;
                        let (key, val) = rest.split_once(':')?;
                        (mode, key, Some(val))
                    } else {
                        let (mode, key) = idx()?;
                        (mode, key, None)
                    };
                    if !device_policy::is_valid_mode(mode) {
                        return None;
                    }
                    let allowed = match key {
                        "governor" => device_policy::VALID_GOVERNORS,
                        "epp" => device_policy::VALID_EPP,
                        "aspm" => device_policy::VALID_ASPM,
                        _ => return None,
                    };
                    let advertised = array(vm.get(if key == "governor" {
                        "GetAvailableGovernors"
                    } else {
                        "GetAvailableEPPs"
                    }));
                    let opts: Vec<_> = allowed
                        .iter()
                        .copied()
                        .filter(|v| {
                            !v.is_empty()
                                && (key == "aspm"
                                    || advertised.is_empty()
                                    || advertised.iter().any(|a| a == *v))
                        })
                        .collect();
                    if !data["cpu"].is_null() && !data["cpu"].is_object()
                        || !data["cpu"][mode].is_null() && !data["cpu"][mode].is_object()
                    {
                        return None;
                    }
                    let val = match chosen {
                        Some(v) if opts.contains(&v) => v,
                        Some(_) => return None,
                        None => next(&opts, &data["cpu"][mode][key])?,
                    };
                    data["cpu"][mode][key] = json!(val);
                    if !val.is_empty() && data["enabled"] != true {
                        data["enabled"] = json!(true);
                    }
                }
                _ => {
                    let (i, m, chosen) = if k == "set-device" {
                        let (i, rest) = idx()?;
                        let (m, val) = rest.split_once(':')?;
                        (i, m, Some(val))
                    } else {
                        let (i, m) = idx()?;
                        (i, m, None)
                    };
                    if !device_policy::is_valid_mode(m) {
                        return None;
                    }
                    let device = data.get_mut("devices")?.get_mut(i.parse::<usize>().ok()?)?;
                    let key = format!("{m}_val");
                    let ty = device["type"].as_str()?;
                    let path = device["path"].as_str()?;
                    let opts: Vec<_> = ["on", "auto", "off", "active", "inactive", "0", "1"]
                        .into_iter()
                        .filter(|v| device_policy::is_valid_value(ty, path, v))
                        .collect();
                    let val = match chosen {
                        Some(v) if opts.contains(&v) => v,
                        Some(_) => return None,
                        None => next(&opts, &device[&key])?,
                    };
                    device.as_object_mut()?.insert(key, json!(val));
                }
            }
            vm.draft.policy = Some(data);
            vm.draft.mark(3);
        }
        "save-policy" => {
            let data = vm.draft.policy.as_ref()?;
            device_policy::validate_settings_json(data).ok()?;
            *call = Some(Call::Text(
                "SetPowerDeviceSettingsJSON",
                "json",
                data.to_string(),
            ))
        }
        "scan" => *call = Some(Call::Read("ScanPowerDevices")),
        "hotkey" => {
            if !ucc_core::VALID_HOTKEY_IDS.contains(&arg) {
                return None;
            }
            let val = next(
                ucc_core::VALID_HOTKEY_ACTIONS,
                &vm.get("GetHotkeyActionsJSON")[arg],
            )?;
            *call = Some(Call::Pair("SetHotkeyAction", arg.into(), val.into()))
        }
        "set-hotkey" => {
            let (key, val) = idx()?;
            if !ucc_core::VALID_HOTKEY_IDS.contains(&key)
                || !ucc_core::VALID_HOTKEY_ACTIONS.contains(&val)
            {
                return None;
            }
            *call = Some(Call::Pair("SetHotkeyAction", key.into(), val.into()))
        }
        "stop" => vm.confirmation = Some(cmd.into()),
        "mux" => {
            let mux = vm.get("GetMuxStateJSON");
            if crate::view::effective_mux_boot_mode(mux) == Some(arg) {
                if vm
                    .confirmation
                    .as_deref()
                    .is_some_and(|c| c.starts_with("mux:"))
                {
                    vm.confirmation = None;
                }
                return Some(Dispatch::Done);
            }
            if mux["writable"] != true || !array(&mux["supportedModes"]).iter().any(|m| m == arg) {
                if vm
                    .confirmation
                    .as_deref()
                    .is_some_and(|c| c.starts_with("mux:"))
                {
                    vm.confirmation = None;
                }
                return None;
            }
            vm.confirmation = Some(cmd.into());
        }
        "cancel" => {
            if vm.curve_prompt.is_some() {
                vm.cancel_curve_point();
                return Some(Dispatch::Done);
            }
            vm.confirmation = None;
            vm.confirm_removal = None;
            vm.changes_open = false;
        }
        "confirm" if vm.confirm_removal.is_some() => vm.remove_or_restore(false, call)?,
        "confirm" => {
            let action = vm.confirmation.take()?;
            let (op, s) = action.split_once(':')?;
            if op == "stop" {
                let (pid, start) = s.split_once(':')?;
                let (pid, start) = (pid.parse::<i64>().ok()?, start.parse::<u64>().ok()?);
                if vm.route != Route(9, 0)
                    || !array(&vm.get("session")["processes"])
                        .iter()
                        .any(|p| p["pid"] == pid && p["startTime"] == start)
                {
                    return None;
                }
                *call = Some(Call::Terminate(pid, start))
            } else if op == "mux"
                && vm.get("GetMuxStateJSON")["writable"] == true
                && crate::view::effective_mux_boot_mode(vm.get("GetMuxStateJSON")) != Some(s)
                && array(&vm.get("GetMuxStateJSON")["supportedModes"])
                    .iter()
                    .any(|m| m == s)
            {
                *call = Some(Call::Text("SetMuxBootMode", "mode", s.into()))
            } else {
                return None;
            }
        }
        "gpu-tune-core" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            let min = t["coreOffsetMinMhz"].as_i64().unwrap_or(-500) as i32;
            let max = (t["coreOffsetMaxMhz"].as_i64().unwrap_or(500) as i32).max(min);
            vm.dgpu_tuning.core_offset_mhz = arg.parse::<i32>().ok()?.clamp(min, max);
            vm.dgpu_tuning.uv_preview = false;
        }
        "gpu-tune-mem" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            let min = t["memOffsetMinMhz"].as_i64().unwrap_or(-1000) as i32;
            let max = (t["memOffsetMaxMhz"].as_i64().unwrap_or(3000) as i32).max(min);
            vm.dgpu_tuning.mem_offset_mhz = arg.parse::<i32>().ok()?.clamp(min, max);
        }
        "gpu-tune-lock-toggle" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            vm.dgpu_tuning.locked_enabled = !vm.dgpu_tuning.locked_enabled;
        }
        "gpu-tune-lock-min" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            let min = t["clockRangeMinMhz"].as_u64().unwrap_or(210) as u32;
            let max = vm.dgpu_tuning.locked_max_mhz.max(min);
            vm.dgpu_tuning.locked_min_mhz = arg.parse::<u32>().ok()?.clamp(min, max);
        }
        "gpu-tune-lock-max" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            let max = t["clockRangeMaxMhz"].as_u64().unwrap_or(3100) as u32;
            let min = vm.dgpu_tuning.locked_min_mhz.min(max);
            vm.dgpu_tuning.locked_max_mhz = arg.parse::<u32>().ok()?.clamp(min, max);
        }
        "gpu-tune-uv-mv" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            vm.dgpu_tuning.uv_target_mv = arg.parse::<u32>().ok()?.clamp(750, 1150);
            vm.dgpu_tuning.uv_preview = true;
        }
        "gpu-tune-uv-boost" => {
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            vm.dgpu_tuning.sync_if_needed(t);
            vm.dgpu_tuning.uv_boost_mhz = arg.parse::<i32>().ok()?.clamp(0, 400);
            vm.dgpu_tuning.uv_preview = true;
        }
        "gpu-tune-apply" => {
            if crate::ipc::is_read_only_preview() {
                return None;
            }
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            if t["supported"] != true {
                return None;
            }
            vm.dgpu_tuning.sync_if_needed(t);
            let mut payload = json!({
                "coreOffsetMhz": vm.dgpu_tuning.core_offset_mhz,
                "memOffsetMhz": vm.dgpu_tuning.mem_offset_mhz,
            });
            if vm.dgpu_tuning.locked_enabled {
                payload["lockedMinMhz"] = json!(vm.dgpu_tuning.locked_min_mhz);
                payload["lockedMaxMhz"] = json!(vm.dgpu_tuning.locked_max_mhz);
            } else {
                payload["resetLockedClocks"] = json!(true);
            }
            *call = Some(Call::Text("SetDGpuTuningJSON", "json", payload.to_string()));
        }
        "gpu-tune-undervolt" => {
            if crate::ipc::is_read_only_preview() {
                return None;
            }
            let t = vm
                .data
                .get("GetDGpuTuningJSON")
                .unwrap_or(&serde_json::Value::Null);
            if t["supported"] != true || t["vfCurveSupported"] != true {
                return None;
            }
            vm.dgpu_tuning.sync_if_needed(t);
            let payload = json!({
                "undervoltFlatten": {
                    "boostOffsetMhz": vm.dgpu_tuning.uv_boost_mhz,
                    "maxVoltageMv": vm.dgpu_tuning.uv_target_mv,
                }
            });
            *call = Some(Call::Text("SetDGpuTuningJSON", "json", payload.to_string()));
        }
        "gpu-tune-reset" => {
            if crate::ipc::is_read_only_preview() {
                return None;
            }
            vm.dgpu_tuning.loaded = false;
            vm.dgpu_tuning.uv_preview = false;
            *call = Some(Call::Read("ResetDGpuTuning"));
        }
        _ => return Some(Dispatch::Skip),
    }
    Some(Dispatch::Handled)
}

#[cfg(test)]
mod tests {
    use super::snap_charge_threshold;

    #[test]
    fn snap_charge_threshold_picks_nearest_valid_and_preserves_order() {
        let start_avail = [40, 45, 50, 55, 60, 65, 70, 75, 80];
        assert_eq!(
            snap_charge_threshold("from", 52, &start_avail, Some(80)),
            Some(50)
        );
        assert_eq!(
            snap_charge_threshold("from", 53, &start_avail, Some(80)),
            Some(55)
        );
        // Must stay strictly below end=60
        assert_eq!(
            snap_charge_threshold("from", 63, &start_avail, Some(60)),
            Some(55)
        );
        assert_eq!(
            snap_charge_threshold("from", 50, &start_avail, Some(40)),
            None
        );

        let end_avail = [60, 65, 70, 75, 80, 85, 90, 95, 100];
        assert_eq!(
            snap_charge_threshold("to", 82, &end_avail, Some(50)),
            Some(80)
        );
        assert_eq!(
            snap_charge_threshold("to", 83, &end_avail, Some(50)),
            Some(85)
        );
        // Must stay strictly above start=80
        assert_eq!(
            snap_charge_threshold("to", 78, &end_avail, Some(80)),
            Some(85)
        );
        assert_eq!(
            snap_charge_threshold("to", 100, &end_avail, Some(100)),
            None
        );
        // Tie breaks to smaller value
        assert_eq!(
            snap_charge_threshold("to", 72, &[70, 74, 80], None),
            Some(70)
        );
    }
}
