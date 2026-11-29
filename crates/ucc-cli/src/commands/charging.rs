// SPDX-License-Identifier: GPL-3.0-or-later
//! Charging command implementation.

use crate::cli::ChargingAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};

fn report_rollback_result(res: zbus::Result<bool>, label: &str, prev: i32) {
    match res {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("Error: failed to roll back {label} threshold to {prev} (daemon rejected)");
        }
        Err(err) => {
            eprintln!("Error: failed to roll back {label} threshold to {prev}: {err}");
        }
    }
}

pub async fn run_charging(
    client: &CliClient,
    action: &ChargingAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ChargingAction::Status => {
            let (profiles_res, priorities_res) = tokio::join!(
                with_rpc_timeout(client.proxy().get_charging_profiles_available()),
                with_rpc_timeout(client.proxy().get_charging_priorities_available()),
            );

            let profiles_avail_raw = profiles_res.map_err(|err| {
                err_json(
                    &format!("Could not retrieve charging profiles: {err}"),
                    json_mode,
                    1,
                )
            })?;
            let profiles_val =
                parse_daemon_json_mode(&profiles_avail_raw, "charging profiles", json_mode)?;

            let priorities_val = match priorities_res {
                Ok(raw) => parse_daemon_json_mode(&raw, "charging priorities", json_mode)?,
                Err(_) => Value::Array(Vec::new()),
            };

            let has_hw = profiles_val.as_array().is_some_and(|a| !a.is_empty());
            let ch = client.get_charging_metrics_if_available(has_hw).await;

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
                return print_json(&out);
            }

            let profiles_list = join_json_str_array(&profiles_val);
            if profiles_list.is_empty() {
                return outln!("Charging control: not available on this hardware");
            }

            let priorities_list = join_json_str_array(&priorities_val);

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
            client
                .run_write_rpc(client.proxy().set_charging_profile(profile), json_mode)
                .await
        }
        ChargingAction::SetPriority { priority } => {
            client
                .run_write_rpc(client.proxy().set_charging_priority(priority), json_mode)
                .await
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
            let (prev_start_res, prev_end_res) = tokio::join!(
                with_rpc_timeout(client.proxy().get_charge_start_threshold()),
                with_rpc_timeout(client.proxy().get_charge_end_threshold()),
            );
            let prev_start = prev_start_res.ok().filter(|&v| v >= 0);
            let prev_end = prev_end_res.ok().filter(|&v| v >= 0);

            if *end >= prev_end.unwrap_or(0) {
                match with_write_rpc_timeout(client.proxy().set_charge_end_threshold(*end)).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(err_json("failed to set charge end threshold", json_mode, 1));
                    }
                    Err(err) => {
                        return Err(err_json(
                            &format!("failed to set charge end threshold: {err}"),
                            json_mode,
                            1,
                        ));
                    }
                }
                match with_write_rpc_timeout(client.proxy().set_charge_start_threshold(*start))
                    .await
                {
                    Ok(true) => {}
                    res => {
                        if let Some(prev) = prev_end {
                            let rb = with_write_rpc_timeout(
                                client.proxy().set_charge_end_threshold(prev),
                            )
                            .await;
                            report_rollback_result(rb, "end", prev);
                        }
                        let msg = match res {
                            Err(err) => format!(
                                "failed to set charge start threshold, rolling back end threshold: {err}"
                            ),
                            _ => "failed to set charge start threshold, rolling back end threshold"
                                .to_string(),
                        };
                        return Err(err_json(&msg, json_mode, 1));
                    }
                }
            } else {
                match with_write_rpc_timeout(client.proxy().set_charge_start_threshold(*start))
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(err_json(
                            "failed to set charge start threshold",
                            json_mode,
                            1,
                        ));
                    }
                    Err(err) => {
                        return Err(err_json(
                            &format!("failed to set charge start threshold: {err}"),
                            json_mode,
                            1,
                        ));
                    }
                }
                match with_write_rpc_timeout(client.proxy().set_charge_end_threshold(*end)).await {
                    Ok(true) => {}
                    res => {
                        if let Some(prev) = prev_start {
                            let rb = with_write_rpc_timeout(
                                client.proxy().set_charge_start_threshold(prev),
                            )
                            .await;
                            report_rollback_result(rb, "start", prev);
                        }
                        let msg = match res {
                            Err(err) => format!(
                                "failed to set charge end threshold, rolling back start threshold: {err}"
                            ),
                            _ => "failed to set charge end threshold, rolling back start threshold"
                                .to_string(),
                        };
                        return Err(err_json(&msg, json_mode, 1));
                    }
                }
            }
            ok_json(true, json_mode)
        }
    }
}
