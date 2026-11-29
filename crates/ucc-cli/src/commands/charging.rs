//! Charging command implementation.

use crate::cli::ChargingAction;
use crate::client::CliClient;
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};

pub async fn run_charging(
    client: &CliClient,
    action: &ChargingAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ChargingAction::Status => {
            let profiles_avail_raw =
                crate::client::with_rpc_timeout(client.proxy().get_charging_profiles_available())
                    .await
                    .map_err(|err| {
                        eprintln!("Error: Could not retrieve charging profiles: {err}");
                        1
                    })?;
            let profiles_val = parse_daemon_json(&profiles_avail_raw, "charging profiles")?;

            let priorities_val = match crate::client::with_rpc_timeout(
                client.proxy().get_charging_priorities_available(),
            )
            .await
            {
                Ok(raw) => parse_daemon_json(&raw, "charging priorities")?,
                Err(_) => Value::Array(vec![]),
            };

            let ch = client
                .get_charging_metrics_with_profiles(Some(&profiles_avail_raw))
                .await;

            let profiles_list = format_json_string_array(&profiles_val);
            let priorities_list = format_json_string_array(&priorities_val);

            if json_mode {
                let out = json!({
                    "available": ch.available,
                    "profile": ch.profile,
                    "priority": ch.priority,
                    "type": ch.charge_type,
                    "startThreshold": ch.start_threshold,
                    "endThreshold": ch.end_threshold,
                    "availableProfiles": profiles_val,
                    "availablePriorities": priorities_val,
                });
                print_json(&out)?;
                return Ok(());
            }

            if profiles_list.is_empty() {
                outln!("Charging control: not available on this hardware")?;
                return Ok(());
            }

            outln!("=== Charging ===")?;
            if let Some(ref p) = ch.profile {
                outln!("  {:<24} {}", "Charging profile:", p)?;
            }
            outln!("  {:<24} {}", "Available profiles:", profiles_list)?;

            if let Some(ref pr) = ch.priority {
                outln!("  {:<24} {}", "Charging priority:", pr)?;
            }
            if !priorities_list.is_empty() {
                outln!("  {:<24} {}", "Available priorities:", priorities_list)?;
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

            Ok(())
        }
        ChargingAction::SetProfile { profile } => {
            client.ensure_writable(json_mode)?;
            crate::client::finish_write_rpc(
                crate::client::with_write_rpc_timeout(client.proxy().set_charging_profile(profile))
                    .await,
                json_mode,
            )
        }
        ChargingAction::SetPriority { priority } => {
            client.ensure_writable(json_mode)?;
            crate::client::finish_write_rpc(
                crate::client::with_write_rpc_timeout(
                    client.proxy().set_charging_priority(priority),
                )
                .await,
                json_mode,
            )
        }
        ChargingAction::SetThresholds { start, end } => {
            client.ensure_writable(json_mode)?;
            if *start < 0 || *end < 1 || *start > 100 || *end > 100 || *start >= *end {
                return Err(err_json(
                    &format!(
                        "start threshold ({start}) must be >= 0 and strictly less than end threshold ({end} <= 100)"
                    ),
                    json_mode,
                    1,
                ));
            }
            let prev_start =
                crate::client::with_rpc_timeout(client.proxy().get_charge_start_threshold())
                    .await
                    .ok()
                    .filter(|&v| v >= 0);
            let prev_end =
                crate::client::with_rpc_timeout(client.proxy().get_charge_end_threshold())
                    .await
                    .ok()
                    .filter(|&v| v >= 0);

            if *end >= prev_end.unwrap_or(0) {
                let e = crate::client::unwrap_write_rpc(
                    crate::client::with_write_rpc_timeout(
                        client.proxy().set_charge_end_threshold(*end),
                    )
                    .await,
                );
                if !e {
                    return Err(err_json("failed to set charge end threshold", json_mode, 1));
                }
                let s = crate::client::unwrap_write_rpc(
                    crate::client::with_write_rpc_timeout(
                        client.proxy().set_charge_start_threshold(*start),
                    )
                    .await,
                );
                if !s {
                    if let Some(prev) = prev_end {
                        match crate::client::with_write_rpc_timeout(
                            client.proxy().set_charge_end_threshold(prev),
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => eprintln!(
                                "Error: failed to roll back end threshold to {prev} (daemon rejected)"
                            ),
                            Err(err) => eprintln!(
                                "Error: failed to roll back end threshold to {prev}: {err}"
                            ),
                        }
                    }
                    return Err(err_json(
                        "failed to set charge start threshold, rolling back end threshold",
                        json_mode,
                        1,
                    ));
                }
            } else {
                let s = crate::client::unwrap_write_rpc(
                    crate::client::with_write_rpc_timeout(
                        client.proxy().set_charge_start_threshold(*start),
                    )
                    .await,
                );
                if !s {
                    return Err(err_json(
                        "failed to set charge start threshold",
                        json_mode,
                        1,
                    ));
                }
                let e = crate::client::unwrap_write_rpc(
                    crate::client::with_write_rpc_timeout(
                        client.proxy().set_charge_end_threshold(*end),
                    )
                    .await,
                );
                if !e {
                    if let Some(prev) = prev_start {
                        match crate::client::with_write_rpc_timeout(
                            client.proxy().set_charge_start_threshold(prev),
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => eprintln!(
                                "Error: failed to roll back start threshold to {prev} (daemon rejected)"
                            ),
                            Err(err) => eprintln!(
                                "Error: failed to roll back start threshold to {prev}: {err}"
                            ),
                        }
                    }
                    return Err(err_json(
                        "failed to set charge end threshold, rolling back start threshold",
                        json_mode,
                        1,
                    ));
                }
            }
            ok_json(true, json_mode)
        }
    }
}

fn format_json_string_array(val: &Value) -> String {
    if let Some(arr) = val.as_array() {
        let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        return items.join(", ");
    }
    String::new()
}
