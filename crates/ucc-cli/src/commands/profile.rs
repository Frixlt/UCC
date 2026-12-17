// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile command implementation.

use crate::cli::ProfileAction;
use crate::client::{
    emit_rpc_error, pick_primary_rpc_error, rpc_read_json, CliClient, LocalAssignments,
};
use crate::client::{is_access_denied, is_transport_error};
use crate::format::*;
use crate::outln;
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;

fn profile_dedup_key(p: &Value) -> &str {
    let id = profile_id(p);
    if id.is_empty() {
        profile_name(p)
    } else {
        id
    }
}

fn resolve_profile_lookup(
    prof_id: &str,
    sources: [(&str, zbus::Result<String>); 3],
    json_mode: bool,
) -> Result<Value, i32> {
    let mut rpc_errs: Vec<zbus::Error> = Vec::new();
    let mut parse_err: Option<String> = None;

    for (label, raw) in sources {
        match raw {
            Ok(s) => match serde_json::from_str::<Value>(&s) {
                Ok(Value::Array(arr)) => {
                    if let Some(item) = arr
                        .into_iter()
                        .find(|item| item.get("id").and_then(Value::as_str) == Some(prof_id))
                    {
                        return Ok(item);
                    }
                }
                Ok(_) => {
                    parse_err = Some(format!(
                        "Invalid {label} JSON from daemon: expected JSON array"
                    ));
                }
                Err(err) => {
                    parse_err = Some(format!("Invalid {label} JSON from daemon: {err}"));
                }
            },
            Err(err) => {
                rpc_errs.push(err);
            }
        }
    }

    let err_refs: Vec<&zbus::Error> = rpc_errs.iter().collect();
    if let Some(primary) = pick_primary_rpc_error(&err_refs) {
        Err(emit_rpc_error(
            primary,
            &format!("Could not retrieve profile '{prof_id}'"),
            json_mode,
        ))
    } else if let Some(err) = parse_err {
        Err(err_json(
            &format!("Could not retrieve profile '{prof_id}': {err}"),
            json_mode,
            1,
        ))
    } else {
        Err(err_json(
            &format!("Profile '{prof_id}' not found"),
            json_mode,
            1,
        ))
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

fn expect_json_array(val: Value, context: &str, json_mode: bool) -> Result<Vec<Value>, i32> {
    match val {
        Value::Array(arr) => Ok(arr),
        _ => Err(err_json(
            &format!("Invalid {context} JSON from daemon: expected JSON array"),
            json_mode,
            1,
        )),
    }
}

fn print_profile_collection(
    val: &Value,
    context: &str,
    heading: &str,
    empty_msg: Option<&str>,
    json_mode: bool,
) -> Result<(), i32> {
    let Some(arr) = val.as_array() else {
        return Err(err_json(
            &format!("Invalid {context} JSON from daemon: expected JSON array"),
            json_mode,
            1,
        ));
    };
    if json_mode {
        return print_json(val);
    }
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
                client.read_rpc(client.proxy().get_default_profiles_json()),
                client.read_rpc(client.proxy().get_custom_profiles_json()),
                client.read_rpc(client.proxy().get_profiles_json()),
                client.get_active_profile_json(),
            );

            if let (Err(e_def), Err(e_cust), Err(e_all)) = (&defaults_res, &customs_res, &all_res) {
                let primary = pick_primary_rpc_error(&[e_def, e_cust, e_all]).unwrap_or(e_def);
                return Err(emit_rpc_error(
                    primary,
                    "Could not retrieve profiles",
                    json_mode,
                ));
            }

            let mut partial_errs = Vec::new();
            for res in [&defaults_res, &customs_res, &all_res] {
                if let Err(e) = res {
                    if is_access_denied(e) || is_transport_error(e) {
                        partial_errs.push(e);
                    }
                }
            }
            if let Some(primary) = pick_primary_rpc_error(&partial_errs) {
                return Err(emit_rpc_error(
                    primary,
                    "Could not retrieve profiles",
                    json_mode,
                ));
            }

            let defaults_arr = match defaults_res {
                Ok(s) => expect_json_array(
                    parse_daemon_json_mode(&s, "default profiles", json_mode)?,
                    "default profiles",
                    json_mode,
                )?,
                Err(_) => Vec::new(),
            };
            let mut customs_arr = match customs_res {
                Ok(s) => expect_json_array(
                    parse_daemon_json_mode(&s, "custom profiles", json_mode)?,
                    "custom profiles",
                    json_mode,
                )?,
                Err(_) => Vec::new(),
            };

            if let Ok(all_raw) = all_res {
                let all_arr = expect_json_array(
                    parse_daemon_json_mode(&all_raw, "profiles", json_mode)?,
                    "profiles",
                    json_mode,
                )?;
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
                let (def_res, cust_res, all_res) = tokio::join!(
                    client.read_rpc(client.proxy().get_default_profiles_json()),
                    client.read_rpc(client.proxy().get_custom_profiles_json()),
                    client.read_rpc(client.proxy().get_profiles_json()),
                );
                resolve_profile_lookup(
                    prof_id,
                    [
                        ("default profiles", def_res),
                        ("custom profiles", cust_res),
                        ("profiles", all_res),
                    ],
                    json_mode,
                )?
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
        ProfileAction::Set { id, duration } => {
            if let Some(dur) = duration {
                if id.trim().is_empty() {
                    return Err(err_json(
                        "Profile ID cannot be empty for temporary profile activation",
                        json_mode,
                        1,
                    ));
                }

                #[cfg(unix)]
                let mut sigint =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
                #[cfg(unix)]
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                #[cfg(unix)]
                let mut sighup =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

                let lease_handle = client
                    .acquire_temp_profile_lease(id, Some(*dur), json_mode)
                    .await?;

                #[cfg(unix)]
                let interrupted_code = {
                    tokio::select! {
                        _ = tokio::time::sleep(*dur) => None,
                        _ = async {
                            if let Some(ref mut s) = sigint {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => Some(130),
                        _ = async {
                            if let Some(ref mut s) = sigterm {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => Some(143),
                        _ = async {
                            if let Some(ref mut s) = sighup {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => Some(129),
                    }
                };
                #[cfg(not(unix))]
                let interrupted_code = {
                    let sleep = tokio::time::sleep(*dur);
                    tokio::pin!(sleep);
                    let (ctrl_c_tx, mut ctrl_c_rx) = tokio::sync::oneshot::channel::<()>();
                    let ctrl_c_task = tokio::spawn(async move {
                        if tokio::signal::ctrl_c().await.is_ok() {
                            let _ = ctrl_c_tx.send(());
                        } else {
                            std::future::pending::<()>().await;
                        }
                    });
                    let mut keepalive =
                        tokio::time::interval(CliClient::SESSION_LEASE_KEEPALIVE_INTERVAL);
                    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    // Consume the immediate first tick so the first keepalive fires after 120s.
                    keepalive.tick().await;
                    let mut keepalive_active = true;
                    let mut keepalive_fut: Option<super::KeepaliveFuture<'_>> = None;
                    let mut ctrl_c_dropped = false;
                    let code = loop {
                        tokio::select! {
                            biased;
                            res = &mut ctrl_c_rx, if !ctrl_c_dropped => {
                                match res {
                                    Ok(()) => break Some(130),
                                    Err(_) => {
                                        ctrl_c_dropped = true;
                                    }
                                }
                            }
                            _ = &mut sleep => break None,
                            res = async { if let Some(fut) = keepalive_fut.as_mut() { fut.await } else { std::future::pending().await } }, if keepalive_fut.is_some() => {
                                keepalive_fut = None;
                                if let Err(err) = res {
                                    keepalive_active = false;
                                    crate::format::write_stderr_line(&format!(
                                        "Warning: temporary profile lease for '{id}' may have been revoked early (daemon connection lost during keepalive: {err})"
                                    ));
                                }
                            }
                            _ = keepalive.tick(), if keepalive_active && keepalive_fut.is_none() => {
                                keepalive_fut = Some(Box::pin(client.keepalive_session_lease()));
                            }
                        }
                    };
                    ctrl_c_task.abort();
                    code
                };

                // Release our specific SessionBound TempProfile lease (or clear legacy temp profile)
                // so the daemon reconciles back without mutating persistent `stateMap`.
                if let Err((rpc_code, msg)) =
                    client.release_temp_profile_lease(&lease_handle, id).await
                {
                    return Err(err_json(
                        &msg,
                        json_mode,
                        interrupted_code.unwrap_or(rpc_code),
                    ));
                }
                if let Some(sig_code) = interrupted_code {
                    return Err(err_json(
                        &format!("Interrupted while holding temporary profile '{id}'"),
                        json_mode,
                        sig_code,
                    ));
                }
                if json_mode {
                    let restored_id = client.get_active_profile_json().await.and_then(|val| {
                        val.get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                    });
                    print_json(&serde_json::json!({
                        "ok": true,
                        "profileId": id,
                        "temporary": true,
                        "restoredProfileId": restored_id,
                    }))
                } else {
                    outln!("OK")
                }
            } else {
                client
                    .run_write_rpc(client.proxy().set_active_profile(id), json_mode)
                    .await
            }
        }
        ProfileAction::Defaults => {
            let (_raw, val) = rpc_read_json(
                client.proxy().get_default_profiles_json(),
                "default profiles",
                json_mode,
            )
            .await?;
            print_profile_collection(
                &val,
                "default profiles",
                "Built-in profiles",
                None,
                json_mode,
            )
        }
        ProfileAction::Customs => {
            let (_raw, val) = rpc_read_json(
                client.proxy().get_custom_profiles_json(),
                "custom profiles",
                json_mode,
            )
            .await?;
            print_profile_collection(
                &val,
                "custom profiles",
                "Custom profiles",
                Some("No custom profiles."),
                json_mode,
            )
        }
        ProfileAction::Apply { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            if let Ok(val) = serde_json::from_str::<Value>(json) {
                if let Err(err) = ucc_contracts::validate_profile_pump_safety(&val) {
                    return Err(err_json(&err.message, json_mode, 1));
                }
            }
            client
                .run_write_rpc(client.proxy().apply_profile(json), json_mode)
                .await
        }
        ProfileAction::Save { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            if let Ok(val) = serde_json::from_str::<Value>(json) {
                if let Err(err) = ucc_contracts::validate_profile_pump_safety(&val) {
                    return Err(err_json(&err.message, json_mode, 1));
                }
            }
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
            if !vals.is_empty() {
                outln!("  {:<24} {}", "Power limits (PL1/2/4):", vals)?;
            }
        }
    }

    if let Some(kp) = obj
        .get("selectedKeyboardProfile")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("keyboard")
                .and_then(|k| k.get("keyboardProfileId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
    {
        outln!("  {:<24} {}", "Keyboard profile:", kp)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::names::OwnedErrorName;

    fn make_method_error(name: &str, detail: &str) -> zbus::Error {
        let msg = zbus::Message::method_call("/com/uniwill/uccd", "GetProfilesJSON")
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
    fn test_resolve_profile_lookup_errors_and_parse_fallback() {
        let denied = make_method_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Polkit denied action com.uniwill.uccd.read",
        );
        let transport = make_method_error(
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "service vanished",
        );

        // Transport error -> exit code 2
        assert_eq!(
            resolve_profile_lookup(
                "missing",
                [
                    ("default profiles", Ok("[]".to_string())),
                    ("custom profiles", Err(transport)),
                    ("profiles", Ok("[]".to_string())),
                ],
                false,
            ),
            Err(2)
        );

        // AccessDenied wins over transport -> exit code 1
        assert_eq!(
            resolve_profile_lookup(
                "missing",
                [
                    (
                        "default profiles",
                        Err(make_method_error(
                            "org.freedesktop.DBus.Error.ServiceUnknown",
                            "gone"
                        ))
                    ),
                    ("custom profiles", Err(denied)),
                    ("profiles", Ok("[]".to_string())),
                ],
                false,
            ),
            Err(1)
        );

        // RPCs succeeded, invalid JSON -> exit code 1
        assert_eq!(
            resolve_profile_lookup(
                "missing",
                [
                    ("default profiles", Ok("not-json".to_string())),
                    ("custom profiles", Ok("[]".to_string())),
                    ("profiles", Ok("[]".to_string())),
                ],
                false,
            ),
            Err(1)
        );

        // Matching profile returned even when another source fails
        let found = resolve_profile_lookup(
            "balanced",
            [
                ("default profiles", Err(zbus::Error::Failure("err".into()))),
                (
                    "custom profiles",
                    Ok(r#"[{"id":"balanced","name":"Balanced"}]"#.to_string()),
                ),
                ("profiles", Ok("[]".to_string())),
            ],
            false,
        );
        assert!(found.is_ok());
        assert_eq!(found.unwrap()["name"], "Balanced");
    }
}
