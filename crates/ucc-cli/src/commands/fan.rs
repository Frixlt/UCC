// SPDX-License-Identifier: GPL-3.0-or-later
//! Fan command implementation.

use crate::cli::FanAction;
use crate::client::{with_rpc_timeout, CliClient, LocalAssignments};
use crate::format::*;
use crate::outln;
use serde_json::Value;
use std::borrow::Cow;

const FAN_CURVE_FIELDS: &[(&str, &str, &str)] = &[
    ("tableCPU", "cpu", "CPU fan curve"),
    ("tableGPU", "gpu", "GPU fan curve"),
    ("tablePump", "pump", "Pump curve"),
    (
        "tableWaterCoolerFan",
        "waterCoolerFan",
        "Water cooler fan curve",
    ),
];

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

fn find_custom_fan_profile(val: &Value, id: &str) -> Option<(Option<String>, Option<String>)> {
    let arr = val.as_array()?;
    for item in arr {
        if item.get("id").and_then(Value::as_str) == Some(id) {
            let name = item.get("name").and_then(Value::as_str).map(str::to_string);
            let json = item
                .get("json")
                .and_then(json_field_to_string)
                .map(Cow::into_owned);
            return Some((name, json));
        }
    }
    None
}

fn format_fan_lookup_error(
    id: &str,
    builtin_err: Option<String>,
    custom_err: Option<String>,
    not_found_msg: String,
) -> String {
    match (builtin_err, custom_err) {
        (Some(b), Some(c)) => {
            format!("Could not retrieve fan profile '{id}': {b} (custom fallback: {c})")
        }
        (Some(b), None) => format!("Could not retrieve fan profile '{id}': {b}"),
        (None, Some(c)) => format!("Could not retrieve custom fan profiles for '{id}': {c}"),
        (None, None) => not_found_msg,
    }
}

fn print_fan_profile_row(
    v: &Value,
    assignments: &LocalAssignments,
    allow_plain_str: bool,
) -> Result<(), i32> {
    let (id, name) = if allow_plain_str {
        if let Some(s) = v.as_str() {
            (s, s)
        } else {
            (
                v.get("id").and_then(Value::as_str).unwrap_or(""),
                v.get("name").and_then(Value::as_str).unwrap_or(""),
            )
        }
    } else {
        (
            v.get("id").and_then(Value::as_str).unwrap_or(""),
            v.get("name").and_then(Value::as_str).unwrap_or(""),
        )
    };
    let tag = assignment_tag(
        assignments
            .fan_states
            .get(id)
            .map_or(&[][..], Vec::as_slice),
    );
    outln!("  {:<36}  {}{}", id, name, tag)
}

pub async fn run_fan(client: &CliClient, action: &FanAction, json_mode: bool) -> Result<(), i32> {
    match action {
        FanAction::List => {
            let (assignments, names_res, customs_res) = tokio::join!(
                async {
                    if json_mode {
                        LocalAssignments::default()
                    } else {
                        client.load_local_assignments().await
                    }
                },
                with_rpc_timeout(client.proxy().get_fan_profile_names()),
                with_rpc_timeout(client.proxy().get_custom_fan_profiles_json()),
            );

            let names_raw = names_res.map_err(|err| {
                err_json(
                    &format!("Could not retrieve fan profiles: {err}"),
                    json_mode,
                    1,
                )
            })?;
            let names_val = parse_daemon_json_mode(&names_raw, "fan profile names", json_mode)?;
            let customs_val = match customs_res {
                Ok(raw) => parse_daemon_json_mode(&raw, "custom fan profiles", json_mode)?,
                Err(_) => Value::Array(Vec::new()),
            };

            if json_mode {
                let out = serde_json::json!({
                    "builtin": names_val,
                    "custom": customs_val,
                });
                return print_json(&out);
            }

            if let Some(arr) = names_val.as_array() {
                outln!("Fan profiles:")?;
                for v in arr {
                    print_fan_profile_row(v, &assignments, true)?;
                }
            }

            if let Some(arr) = customs_val.as_array() {
                if !arr.is_empty() {
                    outln!("\nCustom fan profiles:")?;
                    for v in arr {
                        print_fan_profile_row(v, &assignments, false)?;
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
            let mut display_name = Cow::Borrowed(id.as_str());

            if is_empty_fan_profile_payload(prof_json.as_deref()) {
                match with_rpc_timeout(client.proxy().get_custom_fan_profiles_json()).await {
                    Ok(cust_raw) => {
                        let val =
                            parse_daemon_json_mode(&cust_raw, "custom fan profiles", json_mode)?;
                        if let Some((name, json)) = find_custom_fan_profile(&val, id) {
                            if let Some(n) = name {
                                display_name = Cow::Owned(n);
                            }
                            prof_json = json;
                        }
                    }
                    Err(err) => {
                        custom_err = Some(err.to_string());
                    }
                }
            }

            if is_empty_fan_profile_payload(prof_json.as_deref()) {
                let msg = format_fan_lookup_error(
                    id,
                    builtin_err,
                    custom_err,
                    format!("Fan profile '{id}' not found"),
                );
                return Err(err_json(&msg, json_mode, 1));
            }

            let json_str = prof_json.unwrap_or_default();
            let val: Value = match serde_json::from_str(&json_str) {
                Ok(v) => v,
                Err(err) => {
                    return Err(err_json(
                        &format!("Invalid fan profile JSON: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };
            if val.as_object().is_some_and(|m| m.is_empty()) {
                return Err(err_json(
                    &format!("Fan profile '{id}' not found"),
                    json_mode,
                    1,
                ));
            }

            if json_mode {
                return print_json(&val);
            }

            outln!("=== Fan Profile: {} ===", display_name)?;
            outln!("  {:<24} {}", "ID:", id)?;

            for &(legacy_key, modern_key, label) in FAN_CURVE_FIELDS {
                if let Some(arr) = val
                    .get(legacy_key)
                    .or_else(|| val.get(modern_key))
                    .and_then(Value::as_array)
                {
                    print_curve_table(label, arr)?;
                }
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
                        if let Some((_, json)) = find_custom_fan_profile(&val, id) {
                            found_json = json;
                        }
                    }
                    Err(err) => {
                        custom_err = Some(err.to_string());
                    }
                }
            }

            if is_empty_fan_profile_payload(found_json.as_deref()) {
                let msg = format_fan_lookup_error(
                    id,
                    builtin_err,
                    custom_err,
                    "Fan profile not found".to_string(),
                );
                return Err(err_json(&msg, json_mode, 1));
            }
            let profile_content = found_json.unwrap_or_default();

            // Remap keys: tableCPU->cpu, tableGPU->gpu, etc. per C++ baseline cmdFanSet
            let mut src_map = match serde_json::from_str::<Value>(&profile_content) {
                Ok(Value::Object(map)) => map,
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
            for &(legacy_key, modern_key, _) in FAN_CURVE_FIELDS {
                if let Some(v) = src_map.remove(legacy_key) {
                    dst.insert(modern_key.into(), v);
                }
            }
            for &(_, modern_key, _) in FAN_CURVE_FIELDS {
                if let Some(v) = src_map.remove(modern_key) {
                    dst.insert(modern_key.into(), v);
                }
            }

            let curves_json = if dst.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&dst).unwrap_or_default()
            };
            if dst.is_empty() || is_empty_fan_profile_payload(Some(&curves_json)) {
                return Err(err_json(
                    "Fan profile contains no fan curve tables",
                    json_mode,
                    1,
                ));
            }

            dst.insert("fanProfileId".into(), Value::String(id.clone()));
            let apply_json = serde_json::to_string(&dst).unwrap_or_default();
            client
                .run_write_rpc(client.proxy().apply_fan_profiles(&apply_json), json_mode)
                .await
        }
        FanAction::Apply { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(client.proxy().apply_fan_profiles(json), json_mode)
                .await
        }
        FanAction::Revert => {
            client
                .run_write_rpc(client.proxy().revert_fan_profiles(), json_mode)
                .await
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
        let temp = item.get("temp").and_then(Value::as_i64).unwrap_or(0);
        let speed = item.get("speed").and_then(Value::as_i64).unwrap_or(0);
        outln!("    {:<10} {}", temp, speed)?;
    }
    Ok(())
}
