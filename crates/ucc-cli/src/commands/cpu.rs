// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU command implementation.

use crate::cli::CpuAction;
use crate::client::{emit_rpc_error, pick_primary_rpc_error, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};
use std::future::Future;

/// Parse a daemon JSON string and enforce that the top-level value is a JSON array.
pub fn parse_daemon_json_array(raw: &str, label: &str, json_mode: bool) -> Result<Value, i32> {
    let val = parse_daemon_json_mode(raw, label, json_mode)?;
    if !val.is_array() {
        return Err(err_json(
            &format!("Invalid {label} JSON from daemon: expected JSON array"),
            json_mode,
            1,
        ));
    }
    Ok(val)
}

async fn run_cpu_list_query(
    client: &CliClient,
    fut: impl Future<Output = zbus::Result<String>>,
    label: &str,
    json_mode: bool,
) -> Result<(), i32> {
    let raw = client
        .read_rpc(fut)
        .await
        .map_err(|err| emit_rpc_error(&err, &format!("Could not retrieve {label}"), json_mode))?;
    let val = parse_daemon_json_array(&raw, label, json_mode)?;
    if json_mode {
        print_json(&val)?;
    } else {
        outln!("{}", join_json_str_array(&val))?;
    }
    Ok(())
}

fn unsupported_cpu_mutation(client: &CliClient, kind: &str, json_mode: bool) -> Result<(), i32> {
    client.ensure_writable(json_mode)?;
    Err(err_json(
        &format!("Setting CPU {kind} directly via D-Bus is unsupported; configure via profile"),
        json_mode,
        1,
    ))
}

pub async fn run_cpu(
    client: &CliClient,
    action: &Option<CpuAction>,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        None | Some(CpuAction::Status) => {
            let (cores_res, cpu, govs_res, epps_res, limits_res) = tokio::join!(
                client.read_rpc(client.proxy().get_cpu_core_count()),
                client.get_cpu_metrics(),
                client.read_rpc(client.proxy().get_available_governors()),
                client.read_rpc(client.proxy().get_available_epps()),
                client.read_rpc(client.proxy().get_cpu_frequency_limits_json()),
            );
            if let (Err(e_cores), Err(e_govs), Err(e_epps), Err(e_limits)) =
                (&cores_res, &govs_res, &epps_res, &limits_res)
            {
                if cpu.temperature.is_none() && cpu.frequency.is_none() && cpu.power.is_none() {
                    let primary = pick_primary_rpc_error(&[e_cores, e_govs, e_epps, e_limits])
                        .unwrap_or(e_cores);
                    return Err(emit_rpc_error(
                        primary,
                        "Could not retrieve CPU status",
                        json_mode,
                    ));
                }
            }
            let cores = cores_res.ok().filter(|&c| c > 0);
            let govs_val = match govs_res {
                Ok(raw) => parse_daemon_json_array(&raw, "CPU governors", json_mode)?,
                Err(_) => Value::Array(Vec::new()),
            };
            let epps_val = match epps_res {
                Ok(raw) => parse_daemon_json_array(&raw, "CPU EPPs", json_mode)?,
                Err(_) => Value::Array(Vec::new()),
            };
            let limits_val = match limits_res {
                Ok(raw) => parse_daemon_json_mode(&raw, "CPU frequency limits", json_mode)?,
                Err(_) => Value::Object(serde_json::Map::new()),
            };

            let min_mhz = limits_val
                .get("min")
                .and_then(Value::as_i64)
                .and_then(|k| i32::try_from(k / 1000).ok());
            let max_mhz = limits_val
                .get("max")
                .and_then(Value::as_i64)
                .and_then(|k| i32::try_from(k / 1000).ok());

            if json_mode {
                let out = json!({
                    "coreCount": cores,
                    "temperature": cpu.temperature,
                    "frequency": cpu.frequency,
                    "power": cpu.power,
                    "availableGovernors": govs_val,
                    "availableEPPs": epps_val,
                    "minFrequencyMHz": min_mhz,
                    "maxFrequencyMHz": max_mhz,
                });
                return print_json(&out);
            }

            outln!("=== CPU Info ===")?;
            print_val_opt("Core count:", cores, "")?;
            print_val_opt("Temperature:", cpu.temperature, "°C")?;
            print_val_opt("Frequency:", cpu.frequency, "MHz")?;
            print_val_f64("Power:", cpu.power, "W")?;

            let govs_str = join_json_str_array(&govs_val);
            if !govs_str.is_empty() {
                outln!("  {:<24} {}", "Available governors:", govs_str)?;
            }

            let epps_str = join_json_str_array(&epps_val);
            if !epps_str.is_empty() {
                outln!("  {:<24} {}", "Available EPPs:", epps_str)?;
            }

            if let Some(min) = min_mhz {
                outln!("  {:<24} {} MHz", "Min frequency:", min)?;
            }
            if let Some(max) = max_mhz {
                outln!("  {:<24} {} MHz", "Max frequency:", max)?;
            }

            Ok(())
        }
        Some(CpuAction::Governor { name: Some(_) }) => {
            unsupported_cpu_mutation(client, "governor", json_mode)
        }
        Some(CpuAction::Governor { name: None }) => {
            run_cpu_list_query(
                client,
                client.proxy().get_available_governors(),
                "CPU governors",
                json_mode,
            )
            .await
        }
        Some(CpuAction::Epp {
            preference: Some(_),
        }) => unsupported_cpu_mutation(client, "EPP", json_mode),
        Some(CpuAction::Epp { preference: None }) => {
            run_cpu_list_query(
                client,
                client.proxy().get_available_epps(),
                "CPU EPPs",
                json_mode,
            )
            .await
        }
        Some(CpuAction::Frequency { .. }) => {
            unsupported_cpu_mutation(client, "frequency", json_mode)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_daemon_json_array_enforces_array() {
        let ok = parse_daemon_json_array(r#"["powersave","performance"]"#, "CPU governors", false);
        assert!(ok.is_ok());
        assert_eq!(ok.unwrap().as_array().map(Vec::len), Some(2));

        let empty = parse_daemon_json_array("[]", "CPU EPPs", false);
        assert!(empty.is_ok());

        for non_array in ["{}", "null", "42", r#""powersave""#, "true"] {
            assert_eq!(
                parse_daemon_json_array(non_array, "CPU governors", false),
                Err(1),
                "non-array JSON `{non_array}` must be rejected"
            );
        }
    }
}
