// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile command implementation.

use crate::cli::ProfileAction;
use crate::client::{rpc_read_json, with_rpc_timeout, CliClient, LocalAssignments};
use crate::format::*;
use crate::outln;
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;

fn into_json_array(val: Value) -> Vec<Value> {
    match val {
        Value::Array(arr) => arr,
        _ => Vec::new(),
    }
}

fn profile_dedup_key(p: &Value) -> &str {
    let id = profile_id(p);
    if id.is_empty() {
        profile_name(p)
    } else {
        id
    }
}

fn print_profile_list_rows(rows: &[Value], assignments: &LocalAssignments) -> Result<(), i32> {
    for v in rows {
        let id = profile_id(v);
        let name = v.get("name").and_then(Value::as_str).unwrap_or("");
        let states = assignments
            .profile_states
            .get(id)
            .or_else(|| assignments.profile_states.get(name))
            .map_or(&[][..], Vec::as_slice);
        let tag = assignment_tag(states);
        outln!("  {:<36}  {}{}", id, name, tag)?;
    }
    Ok(())
}

fn print_profile_collection(
    raw: &str,
    val: &Value,
    heading: &str,
    empty_msg: Option<&str>,
    json_mode: bool,
) -> Result<(), i32> {
    if json_mode {
        return print_json(val);
    }
    let Some(arr) = val.as_array() else {
        return outln!("{raw}");
    };
    if arr.is_empty() {
        if let Some(msg) = empty_msg {
            return outln!("{msg}");
        }
    }
    outln!("{heading} ({}):", arr.len())?;
    for (i, p) in arr.iter().enumerate() {
        if i > 0 {
            outln!()?;
        }
        print_profile_summary(p, false)?;
        if i + 1 < arr.len() {
            outln!("  ────────────────────────────")?;
        }
    }
    Ok(())
}

pub async fn run_profile(
    client: &CliClient,
    action: &ProfileAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ProfileAction::List => {
            let (assignments, defaults_res, customs_res, all_res, active) = tokio::join!(
                async {
                    if json_mode {
                        LocalAssignments::default()
                    } else {
                        client.load_local_assignments().await
                    }
                },
                with_rpc_timeout(client.proxy().get_default_profiles_json()),
                with_rpc_timeout(client.proxy().get_custom_profiles_json()),
                with_rpc_timeout(client.proxy().get_profiles_json()),
                client.get_active_profile_json(),
            );

            if let (Err(e_def), Err(e_cust), Err(e_all)) = (&defaults_res, &customs_res, &all_res) {
                return Err(err_json(
                    &format!(
                        "Could not retrieve profiles (defaults: {e_def}; custom: {e_cust}; all: {e_all})"
                    ),
                    json_mode,
                    1,
                ));
            }

            let defaults_arr = match defaults_res {
                Ok(s) => {
                    into_json_array(parse_daemon_json_mode(&s, "default profiles", json_mode)?)
                }
                Err(_) => Vec::new(),
            };
            let mut customs_arr = match customs_res {
                Ok(s) => into_json_array(parse_daemon_json_mode(&s, "custom profiles", json_mode)?),
                Err(_) => Vec::new(),
            };

            if let Ok(all_raw) = all_res {
                let all_arr =
                    into_json_array(parse_daemon_json_mode(&all_raw, "profiles", json_mode)?);
                if !all_arr.is_empty() {
                    let mut seen: HashSet<String> = defaults_arr
                        .iter()
                        .chain(customs_arr.iter())
                        .map(|p| profile_dedup_key(p).to_string())
                        .collect();
                    for item in all_arr {
                        let key = profile_dedup_key(&item);
                        if !key.is_empty() && !seen.contains(key) {
                            seen.insert(key.to_string());
                            customs_arr.push(item);
                        }
                    }
                }
            }

            if json_mode {
                let out = serde_json::json!({
                    "builtin": defaults_arr,
                    "custom": customs_arr,
                    "active": active,
                });
                return print_json(&out);
            }

            outln!("Built-in profiles:")?;
            print_profile_list_rows(&defaults_arr, &assignments)?;

            if !customs_arr.is_empty() {
                outln!("\nCustom profiles:")?;
                print_profile_list_rows(&customs_arr, &assignments)?;
            }

            if let Some(ref act) = active {
                outln!("\nActive: {} ({})", profile_name(act), profile_id(act))?;
            }

            Ok(())
        }
        ProfileAction::Get { id } => {
            let prof = if let Some(ref prof_id) = id {
                let mut last_err: Option<String> = None;
                let mut find_in = |raw: Result<String, zbus::Error>,
                                   label: &str|
                 -> Option<Value> {
                    match raw {
                        Ok(s) => match serde_json::from_str::<Value>(&s) {
                            Ok(Value::Array(arr)) => arr.into_iter().find(|item| {
                                item.get("id").and_then(Value::as_str) == Some(prof_id.as_str())
                            }),
                            Ok(_) => None,
                            Err(err) => {
                                last_err = Some(format!("Invalid {label} JSON from daemon: {err}"));
                                None
                            }
                        },
                        Err(err) => {
                            last_err = Some(err.to_string());
                            None
                        }
                    }
                };
                let (def_res, cust_res, all_res) = tokio::join!(
                    with_rpc_timeout(client.proxy().get_default_profiles_json()),
                    with_rpc_timeout(client.proxy().get_custom_profiles_json()),
                    with_rpc_timeout(client.proxy().get_profiles_json()),
                );
                let found = find_in(def_res, "default profiles")
                    .or_else(|| find_in(cust_res, "custom profiles"))
                    .or_else(|| find_in(all_res, "profiles"));
                match found {
                    Some(p) => p,
                    None => {
                        let msg = if let Some(err) = last_err {
                            format!("Could not retrieve profile '{prof_id}': {err}")
                        } else {
                            format!("Profile '{prof_id}' not found")
                        };
                        return Err(err_json(&msg, json_mode, 1));
                    }
                }
            } else {
                let (_, val) = rpc_read_json(
                    client.proxy().get_active_profile_json(),
                    "active profile",
                    json_mode,
                )
                .await?;
                val
            };

            if json_mode {
                print_json(&prof)
            } else {
                print_profile_summary(&prof, true)
            }
        }
        ProfileAction::Set { id } => {
            client
                .run_write_rpc(client.proxy().set_active_profile(id), json_mode)
                .await
        }
        ProfileAction::Defaults => {
            let (raw, val) = rpc_read_json(
                client.proxy().get_default_profiles_json(),
                "default profiles",
                json_mode,
            )
            .await?;
            print_profile_collection(&raw, &val, "Built-in profiles", None, json_mode)
        }
        ProfileAction::Customs => {
            let (raw, val) = rpc_read_json(
                client.proxy().get_custom_profiles_json(),
                "custom profiles",
                json_mode,
            )
            .await?;
            print_profile_collection(
                &raw,
                &val,
                "Custom profiles",
                Some("No custom profiles."),
                json_mode,
            )
        }
        ProfileAction::Apply { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(client.proxy().apply_profile(json), json_mode)
                .await
        }
        ProfileAction::Save { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(client.proxy().save_custom_profile(json), json_mode)
                .await
        }
        ProfileAction::Delete { id } => {
            client
                .run_write_rpc(client.proxy().delete_custom_profile(id), json_mode)
                .await
        }
    }
}

pub fn print_profile_summary(obj: &Value, show_header: bool) -> Result<(), i32> {
    let name = profile_name(obj);
    let id = profile_id(obj);

    if show_header {
        outln!("=== Profile: {} ===", name)?;
    } else {
        outln!("  {:<24} {}", "Name:", name)?;
    }
    outln!("  {:<24} {}", "ID:", id)?;

    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        if !desc.is_empty() {
            outln!("  {:<24} {}", "Description:", desc)?;
        }
    }

    if let Some(cpu) = obj.get("cpu").and_then(Value::as_object) {
        if let Some(gov) = cpu.get("governor").and_then(Value::as_str) {
            outln!("  {:<24} {}", "Governor:", gov)?;
        }
        if let Some(epp) = cpu
            .get("energyPerformancePreference")
            .or_else(|| cpu.get("epp"))
            .and_then(Value::as_str)
        {
            outln!("  {:<24} {}", "EPP:", epp)?;
        }
    }

    if let Some(fan) = obj.get("fan").and_then(Value::as_object) {
        if let Some(fp) = fan.get("fanProfile").and_then(Value::as_str) {
            if !fp.is_empty() {
                outln!("  {:<24} {}", "Fan profile:", fp)?;
            }
        }
    }

    if let Some(disp) = obj.get("display").and_then(Value::as_object) {
        let use_brightness = disp
            .get("useBrightness")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if use_brightness {
            if let Some(b) = disp.get("brightness").and_then(Value::as_i64) {
                outln!("  {:<24} {} %", "Display brightness:", b)?;
            }
        }
    }

    if let Some(limits) = obj.get("odmPowerLimits").and_then(|v| {
        v.as_array()
            .or_else(|| v.get("tdpValues").and_then(Value::as_array))
    }) {
        if !limits.is_empty() {
            let mut vals = String::new();
            for n in limits.iter().filter_map(Value::as_i64) {
                if !vals.is_empty() {
                    vals.push_str(" / ");
                }
                let _ = write!(vals, "{n}W");
            }
            outln!("  {:<24} {}", "Power limits (PL1/2/4):", vals)?;
        }
    }

    if let Some(kp) = obj.get("selectedKeyboardProfile").and_then(Value::as_str) {
        if !kp.is_empty() {
            outln!("  {:<24} {}", "Keyboard profile:", kp)?;
        }
    }

    Ok(())
}
