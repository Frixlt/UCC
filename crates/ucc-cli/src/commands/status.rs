// SPDX-License-Identifier: GPL-3.0-or-later
//! Status command implementation.

use crate::client::{
    emit_rpc_error, is_access_denied, is_transport_error, pick_primary_rpc_error, ChargingMetrics,
    CliClient, IGpuMetrics, WaterCoolerMetrics,
};
use crate::format::*;
use crate::outln;
use serde_json::{Map, Value};

pub(crate) const DEADMAN_UNAVAILABLE_WARNING: &str =
    "Warning: kernel dead-man switch unavailable — upgrade uwcc-rs DKMS; manual fan control disabled (fail-closed)";

pub(crate) fn extract_deadman_warning(driver_health: &Value) -> Option<String> {
    if driver_health
        .get("deadman_status")
        .or_else(|| driver_health.get("deadmanStatus"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim() == "not_applicable")
    {
        return None;
    }

    if let Some(msg) = driver_health
        .get("deadman_warning")
        .or_else(|| driver_health.get("deadmanWarning"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if msg.starts_with("Warning:") {
            return Some(msg.to_string());
        }
        return Some(format!("Warning: {msg}"));
    }

    let deadman_warning_flag = driver_health
        .get("deadman_warning")
        .or_else(|| driver_health.get("deadmanWarning"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let deadman_unsupported = driver_health
        .get("deadman_supported")
        .or_else(|| driver_health.get("deadmanSupported"))
        .and_then(Value::as_bool)
        == Some(false);

    if deadman_unsupported || deadman_warning_flag {
        Some(DEADMAN_UNAVAILABLE_WARNING.to_string())
    } else {
        None
    }
}

fn insert_opt<T: Into<Value>>(map: &mut Map<String, Value>, key: &str, val: Option<T>) {
    if let Some(v) = val {
        map.insert(key.to_string(), v.into());
    }
}

fn insert_deadman_fields(root: &mut Map<String, Value>, driver_health: &Value) {
    let deadman_supported = driver_health
        .get("deadman_supported")
        .or_else(|| driver_health.get("deadmanSupported"))
        .and_then(Value::as_bool);
    let deadman_status = driver_health
        .get("deadman_status")
        .or_else(|| driver_health.get("deadmanStatus"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let deadman_warning = extract_deadman_warning(driver_health);
    insert_opt(root, "deadmanSupported", deadman_supported);
    insert_opt(root, "deadmanStatus", deadman_status);
    insert_opt(root, "deadmanWarning", deadman_warning);
}

fn emit_status_empty_error(rpc_errs: &[zbus::Error], json_mode: bool) -> i32 {
    let err_refs: Vec<&zbus::Error> = rpc_errs.iter().collect();
    if let Some(primary) = pick_primary_rpc_error(&err_refs) {
        emit_rpc_error(
            primary,
            "Could not retrieve system status from uccd",
            json_mode,
        )
    } else {
        err_json("Could not retrieve system status from uccd", json_mode, 1)
    }
}

pub async fn run_status(client: &CliClient, json_mode: bool) -> Result<(), i32> {
    let (
        sys_info_res,
        driver_health_res,
        power_state_res,
        active_profile_res,
        power_policy_res,
        (cpu, cpu_errs),
        (gpu, gpu_errs),
        igpu_res,
        (hw, hw_errs),
        wc_res,
        ch_res,
    ) = tokio::join!(
        async {
            if json_mode {
                Ok(None)
            } else {
                client.try_get_system_info_json().await
            }
        },
        client.try_get_driver_health_json(),
        client.try_get_power_state(),
        client.try_get_active_profile_json(),
        async {
            if json_mode {
                client.try_get_power_policy_json().await
            } else {
                Ok(None)
            }
        },
        client.try_get_cpu_metrics(),
        client.try_get_gpu_metrics(),
        client.try_get_igpu_metrics(),
        client.try_get_hardware_metrics(),
        client.try_get_water_cooler_metrics(),
        client.try_get_charging_metrics(),
    );
    let mut rpc_errs: Vec<zbus::Error> = Vec::new();
    let driver_health = match driver_health_res {
        Ok(v) => v,
        Err(e) => {
            rpc_errs.push(e);
            None
        }
    };
    let sys_info = match sys_info_res {
        Ok(v) => v,
        Err(e) => {
            rpc_errs.push(e);
            None
        }
    };
    let power_state = match power_state_res {
        Ok(v) => v,
        Err(e) => {
            rpc_errs.push(e);
            None
        }
    };
    let active_profile = match active_profile_res {
        Ok(v) => v,
        Err(e) => {
            rpc_errs.push(e);
            None
        }
    };
    let power_policy = match power_policy_res {
        Ok(v) => v,
        Err(e) => {
            rpc_errs.push(e);
            None
        }
    };
    rpc_errs.extend(cpu_errs);
    rpc_errs.extend(gpu_errs);
    let igpu = match igpu_res {
        Ok(v) => v,
        Err(e) => {
            rpc_errs.push(e);
            IGpuMetrics::default()
        }
    };
    rpc_errs.extend(hw_errs);
    let wc = match wc_res {
        Ok(w) => w,
        Err(e) => {
            rpc_errs.push(e);
            WaterCoolerMetrics::default()
        }
    };
    let ch = match ch_res {
        Ok(c) => c,
        Err(e) => {
            rpc_errs.push(e);
            ChargingMetrics::default()
        }
    };

    let fatal_errs: Vec<&zbus::Error> = rpc_errs
        .iter()
        .filter(|e| is_access_denied(e) || is_transport_error(e))
        .collect();
    if let Some(primary) = pick_primary_rpc_error(&fatal_errs) {
        return Err(emit_rpc_error(
            primary,
            "Could not retrieve system status",
            json_mode,
        ));
    }
    if sys_info.is_none()
        && power_state.is_none()
        && active_profile.is_none()
        && power_policy.is_none()
        && driver_health.is_none()
        && cpu.temperature.is_none()
        && cpu.frequency.is_none()
        && cpu.power.is_none()
        && cpu.fan_percent.is_none()
        && cpu.fan_rpm.is_none()
        && gpu.temperature.is_none()
        && gpu.frequency.is_none()
        && gpu.power.is_none()
        && gpu.fan_percent.is_none()
        && gpu.fan_rpm.is_none()
        && igpu.temperature.is_none()
        && igpu.frequency.is_none()
        && igpu.power.is_none()
        && hw.display_brightness.is_none()
        && hw.webcam_enabled.is_none()
        && hw.fn_lock.is_none()
        && !wc.supported
        && !ch.available
    {
        return Err(emit_status_empty_error(&rpc_errs, json_mode));
    }

    if json_mode {
        let mut root = Map::new();
        root.insert("connected".to_string(), Value::Bool(true));
        insert_opt(&mut root, "powerState", power_state);
        insert_opt(&mut root, "activeProfile", active_profile);
        insert_opt(&mut root, "powerPolicy", power_policy);
        if let Some(ref health) = driver_health {
            insert_deadman_fields(&mut root, health);
        }

        let mut cpu_obj = Map::new();
        insert_opt(&mut cpu_obj, "temperature", cpu.temperature);
        insert_opt(&mut cpu_obj, "frequency", cpu.frequency);
        insert_opt(&mut cpu_obj, "power", cpu.power);
        insert_opt(&mut cpu_obj, "fanPercent", cpu.fan_percent);
        insert_opt(&mut cpu_obj, "fanRPM", cpu.fan_rpm);
        root.insert("cpu".to_string(), Value::Object(cpu_obj));

        let mut gpu_obj = Map::new();
        insert_opt(&mut gpu_obj, "temperature", gpu.temperature);
        insert_opt(&mut gpu_obj, "frequency", gpu.frequency);
        insert_opt(&mut gpu_obj, "power", gpu.power);
        insert_opt(&mut gpu_obj, "fanPercent", gpu.fan_percent);
        insert_opt(&mut gpu_obj, "fanRPM", gpu.fan_rpm);
        root.insert("gpu".to_string(), Value::Object(gpu_obj));

        let mut igpu_obj = Map::new();
        insert_opt(&mut igpu_obj, "temperature", igpu.temperature);
        insert_opt(&mut igpu_obj, "frequency", igpu.frequency);
        insert_opt(&mut igpu_obj, "power", igpu.power);
        root.insert("igpu".to_string(), Value::Object(igpu_obj));

        let mut hw_obj = Map::new();
        insert_opt(&mut hw_obj, "displayBrightness", hw.display_brightness);
        insert_opt(&mut hw_obj, "webcamEnabled", hw.webcam_enabled);
        insert_opt(&mut hw_obj, "fnLock", hw.fn_lock);
        root.insert("hardware".to_string(), Value::Object(hw_obj));

        let mut wc_obj = Map::new();
        wc_obj.insert("connected".to_string(), Value::Bool(wc.connected));
        if wc.supported {
            wc_obj.insert("supported".to_string(), Value::Bool(true));
            insert_opt(&mut wc_obj, "enabled", wc.enabled);
            insert_opt(&mut wc_obj, "fanSpeed", wc.fan_speed);
            insert_opt(&mut wc_obj, "pumpLevel", wc.pump_level);
        }
        root.insert("waterCooler".to_string(), Value::Object(wc_obj));

        if ch.available {
            let mut ch_obj = Map::new();
            insert_opt(&mut ch_obj, "profile", ch.profile);
            insert_opt(&mut ch_obj, "priority", ch.priority);
            insert_opt(&mut ch_obj, "type", ch.charge_type);
            insert_opt(&mut ch_obj, "startThreshold", ch.start_threshold);
            insert_opt(&mut ch_obj, "endThreshold", ch.end_threshold);
            root.insert("charging".to_string(), Value::Object(ch_obj));
        }

        return print_json(&Value::Object(root));
    }

    outln!("=== UCC System Status ===")?;
    outln!()?;

    if let Some(ref doc) = sys_info {
        let laptop = doc.get("laptopModel").and_then(Value::as_str).unwrap_or("");
        let cpu_m = doc.get("cpuModel").and_then(Value::as_str).unwrap_or("");
        let dgpu_m = doc.get("dGpuModel").and_then(Value::as_str).unwrap_or("");
        let igpu_m = doc.get("iGpuModel").and_then(Value::as_str).unwrap_or("");

        if !laptop.is_empty() || !cpu_m.is_empty() || !dgpu_m.is_empty() || !igpu_m.is_empty() {
            outln!("--- System ---")?;
            if !laptop.is_empty() {
                outln!("  {:<24} {}", "Laptop model:", laptop)?;
            }
            if !cpu_m.is_empty() {
                outln!("  {:<24} {}", "CPU:", cpu_m)?;
            }
            if !dgpu_m.is_empty() {
                outln!("  {:<24} {}", "GPU (discrete):", dgpu_m)?;
            }
            if !igpu_m.is_empty() {
                outln!("  {:<24} {}", "GPU (integrated):", igpu_m)?;
            }
            outln!()?;
        }
    }

    outln!("  {:<24} yes", "Daemon connected:")?;
    if let Some(ref ps) = power_state {
        outln!(
            "  {:<24} {} ({})",
            "Power state:",
            power_state_label(ps),
            ps
        )?;
    }
    if let Some(ref prof) = active_profile {
        outln!("  {:<24} {}", "Active profile:", profile_name(prof))?;
        outln!("  {:<24} {}", "Profile ID:", profile_id(prof))?;
    }
    if let Some(warning) = driver_health.as_ref().and_then(extract_deadman_warning) {
        outln!()?;
        outln!("  {warning}")?;
    }

    outln!()?;
    outln!("--- CPU ---")?;
    print_val_opt("Temperature:", cpu.temperature, "°C")?;
    print_val_opt("Frequency:", cpu.frequency, "MHz")?;
    print_val_f64("Power:", cpu.power, "W")?;
    print_val_opt("Fan speed:", cpu.fan_percent, "%")?;
    print_val_opt("Fan RPM:", cpu.fan_rpm, "RPM")?;

    outln!()?;
    outln!("--- GPU ---")?;
    print_val_opt("Temperature:", gpu.temperature, "°C")?;
    print_val_opt("Frequency:", gpu.frequency, "MHz")?;
    print_val_f64("Power:", gpu.power, "W")?;
    print_val_opt("Fan speed:", gpu.fan_percent, "%")?;
    print_val_opt("Fan RPM:", gpu.fan_rpm, "RPM")?;

    outln!()?;
    outln!("--- iGPU ---")?;
    print_val_opt("Temperature:", igpu.temperature, "°C")?;
    print_val_opt("Frequency:", igpu.frequency, "MHz")?;
    print_val_f64("Power:", igpu.power, "W")?;

    outln!()?;
    outln!("--- Hardware ---")?;
    print_val_opt("Display brightness:", hw.display_brightness, "%")?;
    print_val_bool("Webcam enabled:", hw.webcam_enabled)?;
    print_val_bool("Fn Lock:", hw.fn_lock)?;

    if wc.supported {
        outln!()?;
        outln!("--- Water Cooler ---")?;
        print_val_bool("Enabled:", wc.enabled)?;
        if wc.connected || wc.enabled.unwrap_or(false) {
            print_val_opt("Fan speed:", wc.fan_speed, "%")?;
            print_val_opt("Pump level:", wc.pump_level, "")?;
        }
    }

    if ch.available {
        outln!()?;
        outln!("--- Charging ---")?;
        if let Some(ref p) = ch.profile {
            outln!("  {:<24} {}", "Charging profile:", p)?;
        }
        if let Some(ref pr) = ch.priority {
            outln!("  {:<24} {}", "Charging priority:", pr)?;
        }
        if let Some(ref t) = ch.charge_type {
            outln!("  {:<24} {}", "Charge type:", t)?;
        }
        if let Some(s) = ch.start_threshold {
            outln!("  {:<24} {} %", "Charge start thr.:", s)?;
        }
        if let Some(e) = ch.end_threshold {
            outln!("  {:<24} {} %", "Charge end thr.:", e)?;
        }
    }

    outln!()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::names::OwnedErrorName;

    fn make_method_error(name: &str, detail: &str) -> zbus::Error {
        let msg = zbus::Message::method_call("/com/uniwill/uccd", "GetPowerState")
            .unwrap()
            .build(&())
            .unwrap();
        zbus::Error::MethodError(
            OwnedErrorName::try_from(name).unwrap(),
            Some(detail.to_string()),
            msg,
        )
    }

    #[test]
    fn test_emit_status_empty_error_prefers_access_denied_then_transport() {
        let generic = zbus::Error::Failure("timeout".to_string());
        let transport =
            make_method_error("org.freedesktop.DBus.Error.ServiceUnknown", "daemon exited");
        let denied = make_method_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Polkit denied action com.uniwill.uccd.read",
        );

        assert_eq!(emit_status_empty_error(&[], false), 1);
        assert_eq!(emit_status_empty_error(&[generic], false), 1);
        assert_eq!(
            emit_status_empty_error(&[zbus::Error::Failure("timeout".into()), transport], false),
            2
        );
        assert_eq!(
            emit_status_empty_error(
                &[
                    make_method_error("org.freedesktop.DBus.Error.ServiceUnknown", "gone"),
                    denied,
                ],
                false,
            ),
            1
        );
    }

    #[test]
    fn test_extract_deadman_warning_when_unsupported_or_flagged() {
        let supported = serde_json::json!({ "deadman_supported": true });
        assert_eq!(extract_deadman_warning(&supported), None);

        let unsupported = serde_json::json!({ "deadman_supported": false });
        assert_eq!(
            extract_deadman_warning(&unsupported).as_deref(),
            Some(DEADMAN_UNAVAILABLE_WARNING)
        );

        let bool_warning = serde_json::json!({ "deadman_warning": true });
        assert_eq!(
            extract_deadman_warning(&bool_warning).as_deref(),
            Some(DEADMAN_UNAVAILABLE_WARNING)
        );

        let string_warning = serde_json::json!({
            "deadman_supported": false,
            "deadman_warning": "kernel dead-man switch unavailable — upgrade uwcc-rs DKMS"
        });
        assert_eq!(
            extract_deadman_warning(&string_warning).as_deref(),
            Some("Warning: kernel dead-man switch unavailable — upgrade uwcc-rs DKMS")
        );

        let prefixed_warning = serde_json::json!({
            "deadman_warning": DEADMAN_UNAVAILABLE_WARNING
        });
        assert_eq!(
            extract_deadman_warning(&prefixed_warning).as_deref(),
            Some(DEADMAN_UNAVAILABLE_WARNING)
        );
    }

    #[test]
    fn test_extract_deadman_warning_not_applicable_returns_none() {
        let not_applicable = serde_json::json!({
            "deadman_supported": false,
            "deadman_status": "not_applicable",
            "deadman_warning": ""
        });
        assert_eq!(extract_deadman_warning(&not_applicable), None);

        let not_applicable_camel = serde_json::json!({
            "deadmanSupported": false,
            "deadmanStatus": "not_applicable",
            "deadmanWarning": ""
        });
        assert_eq!(extract_deadman_warning(&not_applicable_camel), None);
    }

    #[test]
    fn test_insert_deadman_fields_populates_status_json() {
        let mut root = Map::new();
        let health = serde_json::json!({
            "deadman_supported": false,
            "deadman_status": "unsupported_dkms_upgrade_required",
            "deadman_warning": "Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS"
        });
        insert_deadman_fields(&mut root, &health);
        assert_eq!(root.get("deadmanSupported"), Some(&Value::Bool(false)));
        assert_eq!(
            root.get("deadmanStatus").and_then(Value::as_str),
            Some("unsupported_dkms_upgrade_required")
        );
        assert_eq!(
            root.get("deadmanWarning").and_then(Value::as_str),
            Some("Warning: Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS")
        );

        let mut root_na = Map::new();
        let health_na = serde_json::json!({
            "deadman_supported": false,
            "deadman_status": "not_applicable",
            "deadman_warning": ""
        });
        insert_deadman_fields(&mut root_na, &health_na);
        assert_eq!(root_na.get("deadmanSupported"), Some(&Value::Bool(false)));
        assert_eq!(
            root_na.get("deadmanStatus").and_then(Value::as_str),
            Some("not_applicable")
        );
        assert_eq!(root_na.get("deadmanWarning"), None);
    }
}
