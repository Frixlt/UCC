//! Profile command implementation.

use crate::cli::ProfileAction;
use crate::client::{finish_write_rpc, with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

pub async fn run_profile(
    client: &CliClient,
    action: &ProfileAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ProfileAction::List => {
            let (assignments, defaults_res, customs_res, all_res, active) = tokio::join!(
                client.load_local_assignments(),
                with_rpc_timeout(client.proxy().get_default_profiles_json()),
                with_rpc_timeout(client.proxy().get_custom_profiles_json()),
                with_rpc_timeout(client.proxy().get_profiles_json()),
                client.get_active_profile_json(),
            );

            if let (Err(e_def), Err(e_cust), Err(e_all)) = (&defaults_res, &customs_res, &all_res) {
                eprintln!(
                    "Error: Could not retrieve profiles (defaults: {e_def}; custom: {e_cust}; all: {e_all})"
                );
                return Err(1);
            }

            let defaults_arr: Vec<Value> = match defaults_res {
                Ok(s) => parse_daemon_json(&s, "default profiles")?
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            let mut customs_arr: Vec<Value> = match customs_res {
                Ok(s) => parse_daemon_json(&s, "custom profiles")?
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            };

            if let Ok(all_raw) = all_res {
                let all_val = parse_daemon_json(&all_raw, "profiles")?;
                if let Some(all_arr) = all_val.as_array().cloned() {
                    let mut seen: std::collections::HashSet<String> = defaults_arr
                        .iter()
                        .chain(customs_arr.iter())
                        .map(|p| {
                            let id = profile_id(p);
                            if id.is_empty() {
                                profile_name(p)
                            } else {
                                id
                            }
                        })
                        .collect();
                    for item in all_arr {
                        let key = {
                            let id = profile_id(&item);
                            if id.is_empty() {
                                profile_name(&item)
                            } else {
                                id
                            }
                        };
                        if !key.is_empty() && seen.insert(key) {
                            customs_arr.push(item);
                        }
                    }
                }
            }

            let defaults_val = Value::Array(defaults_arr.clone());
            let customs_val = Value::Array(customs_arr.clone());

            if json_mode {
                let out = serde_json::json!({
                    "builtin": defaults_val,
                    "custom": customs_val,
                    "active": active,
                });
                print_json(&out)?;
                return Ok(());
            }

            outln!("Built-in profiles:")?;
            for v in &defaults_arr {
                let id = v.get("id").and_then(|s| s.as_str()).unwrap_or("");
                let name = v.get("name").and_then(|s| s.as_str()).unwrap_or("");
                let states = assignments
                    .profile_states
                    .get(id)
                    .or_else(|| assignments.profile_states.get(name))
                    .map(|s| s.as_slice())
                    .unwrap_or(&[]);
                let tag = assignment_tag(states);
                outln!("  {:<36}  {}{}", id, name, tag)?;
            }

            if !customs_arr.is_empty() {
                outln!("\nCustom profiles:")?;
                for v in &customs_arr {
                    let id = v.get("id").and_then(|s| s.as_str()).unwrap_or("");
                    let name = v.get("name").and_then(|s| s.as_str()).unwrap_or("");
                    let states = assignments
                        .profile_states
                        .get(id)
                        .or_else(|| assignments.profile_states.get(name))
                        .map(|s| s.as_slice())
                        .unwrap_or(&[]);
                    let tag = assignment_tag(states);
                    outln!("  {:<36}  {}{}", id, name, tag)?;
                }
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
                            Ok(val) => val
                                .as_array()?
                                .iter()
                                .find(|item| {
                                    item.get("id").and_then(|s| s.as_str()) == Some(prof_id)
                                })
                                .cloned(),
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
                let def_res = with_rpc_timeout(client.proxy().get_default_profiles_json()).await;
                let mut found = find_in(def_res, "default profiles");
                if found.is_none() {
                    let cust_res =
                        with_rpc_timeout(client.proxy().get_custom_profiles_json()).await;
                    found = find_in(cust_res, "custom profiles");
                }
                if found.is_none() {
                    let all_res = with_rpc_timeout(client.proxy().get_profiles_json()).await;
                    found = find_in(all_res, "profiles");
                }
                match found {
                    Some(p) => p,
                    None => {
                        if let Some(err) = last_err {
                            eprintln!("Error: Could not retrieve profile '{prof_id}': {err}");
                        } else {
                            eprintln!("Error: Profile '{prof_id}' not found");
                        }
                        return Err(1);
                    }
                }
            } else {
                let raw = with_rpc_timeout(client.proxy().get_active_profile_json())
                    .await
                    .map_err(|err| {
                        eprintln!("Error: Could not retrieve active profile: {err}");
                        1
                    })?;
                parse_daemon_json(&raw, "active profile")?
            };

            if json_mode {
                print_json(&prof)?;
            } else {
                print_profile_summary(&prof, true)?;
            }
            Ok(())
        }
        ProfileAction::Set { id } => {
            client.ensure_writable(json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().set_active_profile(id)).await,
                json_mode,
            )
        }
        ProfileAction::Defaults => {
            let def_raw = with_rpc_timeout(client.proxy().get_default_profiles_json())
                .await
                .map_err(|err| {
                    eprintln!("Error: Could not retrieve default profiles: {err}");
                    1
                })?;
            let val = parse_daemon_json(&def_raw, "default profiles")?;
            if json_mode {
                print_json(&val)?;
            } else if let Some(arr) = val.as_array() {
                outln!("Built-in profiles ({}):", arr.len())?;
                for (i, p) in arr.iter().enumerate() {
                    if i > 0 {
                        outln!()?;
                    }
                    print_profile_summary(p, false)?;
                    if i + 1 < arr.len() {
                        outln!("  ────────────────────────────")?;
                    }
                }
            } else {
                outln!("{}", def_raw)?;
            }
            Ok(())
        }
        ProfileAction::Customs => {
            let cust_raw = with_rpc_timeout(client.proxy().get_custom_profiles_json())
                .await
                .map_err(|err| {
                    eprintln!("Error: Could not retrieve custom profiles: {err}");
                    1
                })?;
            let val = parse_daemon_json(&cust_raw, "custom profiles")?;
            if json_mode {
                print_json(&val)?;
            } else if let Some(arr) = val.as_array() {
                if arr.is_empty() {
                    outln!("No custom profiles.")?;
                } else {
                    outln!("Custom profiles ({}):", arr.len())?;
                    for (i, p) in arr.iter().enumerate() {
                        if i > 0 {
                            outln!()?;
                        }
                        print_profile_summary(p, false)?;
                        if i + 1 < arr.len() {
                            outln!("  ────────────────────────────")?;
                        }
                    }
                }
            } else {
                outln!("{}", cust_raw)?;
            }
            Ok(())
        }
        ProfileAction::Apply { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().apply_profile(json)).await,
                json_mode,
            )
        }
        ProfileAction::Save { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().save_custom_profile(json)).await,
                json_mode,
            )
        }
        ProfileAction::Delete { id } => {
            client.ensure_writable(json_mode)?;
            finish_write_rpc(
                with_write_rpc_timeout(client.proxy().delete_custom_profile(id)).await,
                json_mode,
            )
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

    if let Some(desc) = obj.get("description").and_then(|v| v.as_str()) {
        if !desc.is_empty() {
            outln!("  {:<24} {}", "Description:", desc)?;
        }
    }

    if let Some(cpu) = obj.get("cpu").and_then(|v| v.as_object()) {
        if let Some(gov) = cpu.get("governor").and_then(|v| v.as_str()) {
            outln!("  {:<24} {}", "Governor:", gov)?;
        }
        if let Some(epp) = cpu
            .get("energyPerformancePreference")
            .or_else(|| cpu.get("epp"))
            .and_then(|v| v.as_str())
        {
            outln!("  {:<24} {}", "EPP:", epp)?;
        }
    }

    if let Some(fan) = obj.get("fan").and_then(|v| v.as_object()) {
        if let Some(fp) = fan.get("fanProfile").and_then(|v| v.as_str()) {
            if !fp.is_empty() {
                outln!("  {:<24} {}", "Fan profile:", fp)?;
            }
        }
    }

    if let Some(disp) = obj.get("display").and_then(|v| v.as_object()) {
        let use_brightness = disp
            .get("useBrightness")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if use_brightness {
            if let Some(b) = disp.get("brightness").and_then(|v| v.as_i64()) {
                outln!("  {:<24} {} %", "Display brightness:", b)?;
            }
        }
    }

    if let Some(limits) = obj.get("odmPowerLimits").and_then(|v| {
        v.as_array()
            .or_else(|| v.get("tdpValues").and_then(|t| t.as_array()))
    }) {
        if !limits.is_empty() {
            let vals: Vec<String> = limits
                .iter()
                .filter_map(|v| v.as_i64().map(|n| format!("{}W", n)))
                .collect();
            outln!("  {:<24} {}", "Power limits (PL1/2/4):", vals.join(" / "))?;
        }
    }

    if let Some(kp) = obj.get("selectedKeyboardProfile").and_then(|v| v.as_str()) {
        if !kp.is_empty() {
            outln!("  {:<24} {}", "Keyboard profile:", kp)?;
        }
    }

    Ok(())
}
