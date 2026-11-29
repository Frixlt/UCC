//! Fan command implementation.

use crate::cli::FanAction;
use crate::client::{finish_write_rpc, with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

fn extract_json_field_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Object(_) | Value::Array(_) => serde_json::to_string(v).ok(),
        _ => None,
    }
}

pub fn is_empty_fan_profile_payload(raw: Option<&str>) -> bool {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if trimmed == "{}" {
        return true;
    }
    serde_json::from_str::<Value>(trimmed)
        .ok()
        .is_some_and(|v| v.as_object().is_some_and(|m| m.is_empty()))
}

pub async fn run_fan(client: &CliClient, action: &FanAction, json_mode: bool) -> Result<(), i32> {
    match action {
        FanAction::List => {
            let (assignments, names_res, customs_res) = tokio::join!(
                client.load_local_assignments(),
                with_rpc_timeout(client.proxy().get_fan_profile_names()),
                with_rpc_timeout(client.proxy().get_custom_fan_profiles_json()),
            );

            let names_raw = names_res.map_err(|err| {
                eprintln!("Error: Could not retrieve fan profiles: {err}");
                1
            })?;
            let names_val = parse_daemon_json(&names_raw, "fan profile names")?;
            let customs_val = match customs_res {
                Ok(raw) => parse_daemon_json(&raw, "custom fan profiles")?,
                Err(_) => Value::Array(vec![]),
            };

            if json_mode {
                let out = serde_json::json!({
                    "builtin": names_val,
                    "custom": customs_val,
                });
                print_json(&out)?;
                return Ok(());
            }

            if let Some(arr) = names_val.as_array() {
                outln!("Fan profiles:")?;
                for v in arr {
                    let (id, name) = if let Some(s) = v.as_str() {
                        (s, s)
                    } else {
                        (
                            v.get("id").and_then(|s| s.as_str()).unwrap_or(""),
                            v.get("name").and_then(|s| s.as_str()).unwrap_or(""),
                        )
                    };
                    let tag = assignment_tag(
                        assignments
                            .fan_states
                            .get(id)
                            .map(|v| v.as_slice())
                            .unwrap_or(&[]),
                    );
                    outln!("  {:<36}  {}{}", id, name, tag)?;
                }
            }

            if let Some(arr) = customs_val.as_array() {
                if !arr.is_empty() {
                    outln!("\nCustom fan profiles:")?;
                    for v in arr {
                        let id = v.get("id").and_then(|s| s.as_str()).unwrap_or("");
                        let name = v.get("name").and_then(|s| s.as_str()).unwrap_or("");
                        let tag = assignment_tag(
                            assignments
                                .fan_states
                                .get(id)
                                .map(|v| v.as_slice())
                                .unwrap_or(&[]),
                        );
                        outln!("  {:<36}  {}{}", id, name, tag)?;
                    }
                }
            }

            Ok(())
        }
        FanAction::Get { id } => {
            let builtin_res = with_rpc_timeout(client.proxy().get_fan_profile(id)).await;
            let builtin_err = builtin_res.as_ref().err().map(ToString::to_string);
            let mut custom_err: Option<String> = None;
            let mut prof_json = builtin_res.ok();
            let mut display_name = id.clone();

            if is_empty_fan_profile_payload(prof_json.as_deref()) {
                // Check custom profiles
                match with_rpc_timeout(client.proxy().get_custom_fan_profiles_json()).await {
                    Ok(cust_raw) => {
                        let val = parse_daemon_json(&cust_raw, "custom fan profiles")?;
                        if let Some(arr) = val.as_array() {
                            for item in arr {
                                if item.get("id").and_then(|s| s.as_str()) == Some(id) {
                                    if let Some(n) = item.get("name").and_then(|s| s.as_str()) {
                                        display_name = n.to_string();
                                    }
                                    prof_json =
                                        item.get("json").and_then(extract_json_field_string);
                                    break;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        custom_err = Some(err.to_string());
                    }
                }
            }

            if is_empty_fan_profile_payload(prof_json.as_deref()) {
                match (builtin_err, custom_err) {
                    (Some(b), Some(c)) => eprintln!(
                        "Error: Could not retrieve fan profile '{id}': {b} (custom fallback: {c})"
                    ),
                    (Some(b), None) => {
                        eprintln!("Error: Could not retrieve fan profile '{id}': {b}")
                    }
                    (None, Some(c)) => {
                        eprintln!("Error: Could not retrieve custom fan profiles for '{id}': {c}")
                    }
                    (None, None) => eprintln!("Error: Fan profile '{id}' not found"),
                }
                return Err(1);
            }

            let json_str = prof_json.unwrap_or_default();
            let val: Value = match serde_json::from_str(&json_str) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Error: Invalid fan profile JSON: {err}");
                    return Err(1);
                }
            };
            if val.as_object().is_some_and(|m| m.is_empty()) {
                eprintln!("Error: Fan profile '{id}' not found");
                return Err(1);
            }

            if json_mode {
                print_json(&val)?;
                return Ok(());
            }

            outln!("=== Fan Profile: {} ===", display_name)?;
            outln!("  {:<24} {}", "ID:", id)?;

            if let Some(arr) = val
                .get("tableCPU")
                .or_else(|| val.get("cpu"))
                .and_then(|v| v.as_array())
            {
                print_curve_table("CPU fan curve", arr)?;
            }
            if let Some(arr) = val
                .get("tableGPU")
                .or_else(|| val.get("gpu"))
                .and_then(|v| v.as_array())
            {
                print_curve_table("GPU fan curve", arr)?;
            }
            if let Some(arr) = val
                .get("tablePump")
                .or_else(|| val.get("pump"))
                .and_then(|v| v.as_array())
            {
                print_curve_table("Pump curve", arr)?;
            }
            if let Some(arr) = val
                .get("tableWaterCoolerFan")
                .or_else(|| val.get("waterCoolerFan"))
                .and_then(|v| v.as_array())
            {
                print_curve_table("Water cooler fan curve", arr)?;
            }

            Ok(())
        }
        FanAction::Set { id } => {
            client.ensure_writable(json_mode)?;
            // Find fan profile JSON and apply
            let builtin_res = with_rpc_timeout(client.proxy().get_fan_profile(id)).await;
            let builtin_err = builtin_res.as_ref().err().map(ToString::to_string);
            let mut custom_err: Option<String> = None;
            let mut found_json = builtin_res.ok();
            if is_empty_fan_profile_payload(found_json.as_deref()) {
                match with_rpc_timeout(client.proxy().get_custom_fan_profiles_json()).await {
                    Ok(cust_raw) => {
                        let val =
                            parse_daemon_json_mode(&cust_raw, "custom fan profiles", json_mode)?;
                        if let Some(arr) = val.as_array() {
                            for item in arr {
                                if item.get("id").and_then(|s| s.as_str()) == Some(id) {
                                    found_json =
                                        item.get("json").and_then(extract_json_field_string);
                                    break;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        custom_err = Some(err.to_string());
                    }
                }
            }

            if is_empty_fan_profile_payload(found_json.as_deref()) {
                let msg = match (builtin_err, custom_err) {
                    (Some(b), Some(c)) => {
                        format!("Could not retrieve fan profile '{id}': {b} (custom fallback: {c})")
                    }
                    (Some(b), None) => format!("Could not retrieve fan profile '{id}': {b}"),
                    (None, Some(c)) => {
                        format!("Could not retrieve custom fan profiles for '{id}': {c}")
                    }
                    (None, None) => "Fan profile not found".to_string(),
                };
                return Err(err_json(&msg, json_mode, 1));
            }
            let profile_content = found_json.unwrap_or_default();

            // Remap keys: tableCPU->cpu, tableGPU->gpu, etc. per C++ baseline cmdFanSet
            let val = match serde_json::from_str::<Value>(&profile_content) {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    return Err(err_json(
                        "Invalid fan profile JSON: expected object",
                        json_mode,
                        1,
                    ));
                }
                Err(err) => {
                    return Err(err_json(
                        &format!("Invalid fan profile JSON: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };

            let mut dst = serde_json::Map::new();
            if let Some(v) = val.get("tableCPU") {
                dst.insert("cpu".into(), v.clone());
            }
            if let Some(v) = val.get("tableGPU") {
                dst.insert("gpu".into(), v.clone());
            }
            if let Some(v) = val.get("tablePump") {
                dst.insert("pump".into(), v.clone());
            }
            if let Some(v) = val.get("tableWaterCoolerFan") {
                dst.insert("waterCoolerFan".into(), v.clone());
            }
            if let Some(v) = val.get("cpu") {
                dst.insert("cpu".into(), v.clone());
            }
            if let Some(v) = val.get("gpu") {
                dst.insert("gpu".into(), v.clone());
            }
            if let Some(v) = val.get("pump") {
                dst.insert("pump".into(), v.clone());
            }
            if let Some(v) = val.get("waterCoolerFan") {
                dst.insert("waterCoolerFan".into(), v.clone());
            }

            let curves_json =
                serde_json::to_string(&Value::Object(dst.clone())).unwrap_or_default();
            if dst.is_empty() || is_empty_fan_profile_payload(Some(&curves_json)) {
                return Err(err_json(
                    "Fan profile contains no fan curve tables",
                    json_mode,
                    1,
                ));
            }

            dst.insert("fanProfileId".into(), Value::String(id.clone()));
            let apply_json = serde_json::to_string(&Value::Object(dst)).unwrap_or_default();
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().apply_fan_profiles(&apply_json)).await,
                json_mode,
            )
        }
        FanAction::Apply { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().apply_fan_profiles(json)).await,
                json_mode,
            )
        }
        FanAction::Revert => {
            client.ensure_writable(json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().revert_fan_profiles()).await,
                json_mode,
            )
        }
    }
}

fn print_curve_table(label: &str, arr: &[Value]) -> Result<(), i32> {
    if arr.is_empty() {
        return Ok(());
    }
    outln!("\n  {}:", label)?;
    outln!("    {:<10} Speed (%)", "Temp (°C)")?;
    outln!("    {:<10} ---------", "--------")?;
    for item in arr {
        let temp = item.get("temp").and_then(|v| v.as_i64()).unwrap_or(0);
        let speed = item.get("speed").and_then(|v| v.as_i64()).unwrap_or(0);
        outln!("    {:<10} {}", temp, speed)?;
    }
    Ok(())
}
