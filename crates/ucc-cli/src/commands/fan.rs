// SPDX-License-Identifier: GPL-3.0-or-later
//! Fan command implementation.

use crate::cli::FanAction;
use crate::client::{emit_rpc_error, pick_primary_rpc_error, CliClient, LocalAssignments};
use crate::client::{is_access_denied, is_transport_error};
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
        .is_some_and(|v| matches!(v, Value::Null) || v.as_object().is_some_and(|m| m.is_empty()))
}

fn parse_fan_profile_value(raw: &str) -> Result<Option<Value>, serde_json::Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(trimmed)? {
        Value::Null => Ok(None),
        Value::Object(m) if m.is_empty() => Ok(None),
        val => Ok(Some(val)),
    }
}

type CustomFanProfileMatch = (Option<String>, Result<Option<Value>, serde_json::Error>);

fn find_custom_fan_profile(val: Value, id: &str) -> Option<CustomFanProfileMatch> {
    let Value::Array(arr) = val else {
        return None;
    };
    let mut obj = arr.into_iter().find_map(|item| match item {
        Value::Object(map) if map.get("id").and_then(Value::as_str) == Some(id) => Some(map),
        _ => None,
    })?;
    let name = match obj.remove("name") {
        Some(Value::String(s)) => Some(s),
        _ => None,
    };
    let json = match obj.remove("json") {
        Some(Value::Object(m)) => Ok(if m.is_empty() {
            None
        } else {
            Some(Value::Object(m))
        }),
        Some(Value::Array(a)) => Ok(Some(Value::Array(a))),
        Some(Value::String(s)) => parse_fan_profile_value(&s),
        None | Some(Value::Null) => Ok(None),
        Some(other) => Ok(Some(other)),
    };
    Some((name, json))
}

fn emit_fan_lookup_error(
    id: &str,
    builtin_err: Option<&zbus::Error>,
    custom_err: Option<&zbus::Error>,
    not_found_msg: &str,
    json_mode: bool,
) -> i32 {
    let mut errs = Vec::new();
    if let Some(e) = builtin_err {
        errs.push(e);
    }
    if let Some(e) = custom_err {
        errs.push(e);
    }
    if let Some(primary) = pick_primary_rpc_error(&errs) {
        let context = if builtin_err.is_some() {
            format!("Could not retrieve fan profile '{id}'")
        } else {
            format!("Could not retrieve custom fan profiles for '{id}'")
        };
        emit_rpc_error(primary, &context, json_mode)
    } else {
        err_json(not_found_msg, json_mode, 1)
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
                client.read_rpc(client.proxy().get_fan_profile_names()),
                client.read_rpc(client.proxy().get_custom_fan_profiles_json()),
            );

            let names_raw = match names_res {
                Ok(raw) => raw,
                Err(e_names) => {
                    let mut errs = vec![&e_names];
                    if let Err(ref e_customs) = customs_res {
                        errs.push(e_customs);
                    }
                    let primary = pick_primary_rpc_error(&errs).unwrap_or(&e_names);
                    return Err(emit_rpc_error(
                        primary,
                        "Could not retrieve fan profiles",
                        json_mode,
                    ));
                }
            };
            let names_val = parse_daemon_json_mode(&names_raw, "fan profile names", json_mode)?;
            if !names_val.is_array() {
                return Err(err_json(
                    "Invalid fan profile names JSON from daemon: expected JSON array",
                    json_mode,
                    1,
                ));
            }
            let customs_val = match customs_res {
                Ok(raw) => {
                    let val = parse_daemon_json_mode(&raw, "custom fan profiles", json_mode)?;
                    if !val.is_array() {
                        return Err(err_json(
                            "Invalid custom fan profiles JSON from daemon: expected JSON array",
                            json_mode,
                            1,
                        ));
                    }
                    val
                }
                Err(err) if is_access_denied(&err) || is_transport_error(&err) => {
                    return Err(emit_rpc_error(
                        &err,
                        "Could not retrieve custom fan profiles",
                        json_mode,
                    ));
                }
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
            let (mut prof_val, builtin_err) =
                match client.read_rpc(client.proxy().get_fan_profile(id)).await {
                    Ok(raw) => (parse_fan_profile_value(&raw), None),
                    Err(err) => (Ok(None), Some(err)),
                };
            let mut custom_err: Option<zbus::Error> = None;
            let mut display_name = Cow::Borrowed(id.as_str());

            if matches!(prof_val, Ok(None)) {
                match client
                    .read_rpc(client.proxy().get_custom_fan_profiles_json())
                    .await
                {
                    Ok(cust_raw) => {
                        let val =
                            parse_daemon_json_mode(&cust_raw, "custom fan profiles", json_mode)?;
                        if !val.is_array() {
                            return Err(err_json(
                                "Invalid custom fan profiles JSON from daemon: expected JSON array",
                                json_mode,
                                1,
                            ));
                        }
                        if let Some((name, json)) = find_custom_fan_profile(val, id) {
                            if let Some(n) = name {
                                display_name = Cow::Owned(n);
                            }
                            prof_val = json;
                        }
                    }
                    Err(err) => {
                        custom_err = Some(err);
                    }
                }
            }

            let val = match prof_val {
                Ok(Some(v @ Value::Object(_))) => v,
                Ok(Some(_)) => {
                    return Err(err_json(
                        "Invalid fan profile JSON: expected object",
                        json_mode,
                        1,
                    ));
                }
                Ok(None) => {
                    return Err(emit_fan_lookup_error(
                        id,
                        builtin_err.as_ref(),
                        custom_err.as_ref(),
                        &format!("Fan profile '{id}' not found"),
                        json_mode,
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

            if json_mode {
                return print_json(&val);
            }

            outln!("=== Fan Profile: {} ===", display_name)?;
            outln!("  {:<24} {}", "ID:", id)?;

            for &(legacy_key, modern_key, label) in FAN_CURVE_FIELDS {
                if let Some(arr) = val
                    .get(legacy_key)
                    .filter(|v| !v.is_null())
                    .or_else(|| val.get(modern_key).filter(|v| !v.is_null()))
                    .and_then(Value::as_array)
                {
                    let unit_col = if modern_key == "pump" {
                        "Level"
                    } else {
                        "Speed (%)"
                    };
                    print_curve_table(label, unit_col, arr)?;
                }
            }

            Ok(())
        }
        FanAction::Set { id } => {
            client.ensure_writable(json_mode)?;
            // Find fan profile JSON and apply
            let (mut found_val, builtin_err) =
                match client.read_rpc(client.proxy().get_fan_profile(id)).await {
                    Ok(raw) => (parse_fan_profile_value(&raw), None),
                    Err(err) => (Ok(None), Some(err)),
                };
            let mut custom_err: Option<zbus::Error> = None;
            if matches!(found_val, Ok(None)) {
                match client
                    .read_rpc(client.proxy().get_custom_fan_profiles_json())
                    .await
                {
                    Ok(cust_raw) => {
                        let val =
                            parse_daemon_json_mode(&cust_raw, "custom fan profiles", json_mode)?;
                        if !val.is_array() {
                            return Err(err_json(
                                "Invalid custom fan profiles JSON from daemon: expected JSON array",
                                json_mode,
                                1,
                            ));
                        }
                        if let Some((_, json)) = find_custom_fan_profile(val, id) {
                            found_val = json;
                        }
                    }
                    Err(err) => {
                        custom_err = Some(err);
                    }
                }
            }

            // Remap keys: tableCPU->cpu, tableGPU->gpu, etc. per C++ baseline cmdFanSet
            let mut src_map = match found_val {
                Ok(Some(Value::Object(map))) => map,
                Ok(Some(_)) => {
                    return Err(err_json(
                        "Invalid fan profile JSON: expected object",
                        json_mode,
                        1,
                    ));
                }
                Ok(None) => {
                    return Err(emit_fan_lookup_error(
                        id,
                        builtin_err.as_ref(),
                        custom_err.as_ref(),
                        "Fan profile not found",
                        json_mode,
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
                let legacy_val = src_map
                    .remove(legacy_key)
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()));
                let modern_val = src_map
                    .remove(modern_key)
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()));
                if let Some(v) = legacy_val.or(modern_val) {
                    dst.insert(modern_key.into(), v);
                }
            }

            if dst.is_empty() {
                return Err(err_json(
                    "Fan profile contains no fan curve tables",
                    json_mode,
                    1,
                ));
            }
            let payload_val = Value::Object(dst.clone());
            if let Err(err) = ucc_contracts::validate_fan_profile_pump_safety(&payload_val, 0) {
                return Err(err_json(&err.message, json_mode, 1));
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
            if let Ok(val) = serde_json::from_str::<Value>(json) {
                if let Err(err) = ucc_contracts::validate_fan_profile_pump_safety(&val, 0) {
                    return Err(err_json(&err.message, json_mode, 1));
                }
            }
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

fn print_curve_table(label: &str, unit_col: &str, arr: &[Value]) -> Result<(), i32> {
    if arr.is_empty() {
        return Ok(());
    }
    outln!("\n  {}:", label)?;
    outln!("    {:<10} {}", "Temp (°C)", unit_col)?;
    outln!("    {:<10} ---------", "--------")?;
    for item in arr {
        let temp = item
            .get("temp")
            .and_then(crate::client::json_number_as_i32)
            .unwrap_or(0);
        let speed = item
            .get("speed")
            .and_then(crate::client::json_number_as_i32)
            .unwrap_or(0);
        outln!("    {:<10} {}", temp, speed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::names::OwnedErrorName;

    fn make_method_error(name: &str, detail: &str) -> zbus::Error {
        let msg = zbus::Message::method_call("/com/uniwill/uccd", "GetFanProfile")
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
    fn test_parse_fan_profile_value_handles_null_and_empty() {
        assert!(matches!(parse_fan_profile_value(""), Ok(None)));
        assert!(matches!(parse_fan_profile_value("{}"), Ok(None)));
        assert!(matches!(parse_fan_profile_value("null"), Ok(None)));
        assert!(matches!(
            parse_fan_profile_value(r#"{"tableCPU":[]}"#),
            Ok(Some(Value::Object(_)))
        ));
    }

    #[test]
    fn test_emit_fan_lookup_error_exit_codes() {
        let denied = make_method_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Polkit denied action com.uniwill.uccd.read",
        );
        let transport = make_method_error(
            "org.freedesktop.DBus.Error.Disconnected",
            "bus disconnected",
        );
        let generic = zbus::Error::Failure("timeout".to_string());

        assert_eq!(
            emit_fan_lookup_error("silent", None, None, "Fan profile not found", false),
            1
        );
        assert_eq!(
            emit_fan_lookup_error("silent", Some(&denied), None, "not found", false),
            1
        );
        assert_eq!(
            emit_fan_lookup_error("silent", Some(&transport), None, "not found", false),
            2
        );
        assert_eq!(
            emit_fan_lookup_error(
                "silent",
                Some(&generic),
                Some(&transport),
                "not found",
                false
            ),
            2
        );
        assert_eq!(
            emit_fan_lookup_error(
                "silent",
                Some(&transport),
                Some(&denied),
                "not found",
                false
            ),
            1
        );
    }
}
