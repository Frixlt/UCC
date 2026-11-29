//! CPU command implementation.

use crate::cli::CpuAction;
use crate::client::{with_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};

pub async fn run_cpu(
    client: &CliClient,
    action: &Option<CpuAction>,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        None | Some(CpuAction::Status) => {
            let (cores_res, cpu, govs_res, epps_res, limits_res) = tokio::join!(
                with_rpc_timeout(client.proxy().get_cpu_core_count()),
                client.get_cpu_metrics(),
                with_rpc_timeout(client.proxy().get_available_governors()),
                with_rpc_timeout(client.proxy().get_available_epps()),
                with_rpc_timeout(client.proxy().get_cpu_frequency_limits_json()),
            );
            if let (Err(err), Err(_), Err(_), Err(_)) =
                (&cores_res, &govs_res, &epps_res, &limits_res)
            {
                if cpu.temperature.is_none() && cpu.frequency.is_none() && cpu.power.is_none() {
                    eprintln!("Error: Could not retrieve CPU status: {err}");
                    return Err(1);
                }
            }
            let cores = cores_res.ok().filter(|&c| c > 0);
            let govs_val: Value = match govs_res {
                Ok(raw) => parse_daemon_json(&raw, "CPU governors")?,
                Err(_) => Value::Array(vec![]),
            };
            let epps_val: Value = match epps_res {
                Ok(raw) => parse_daemon_json(&raw, "CPU EPPs")?,
                Err(_) => Value::Array(vec![]),
            };
            let limits_val: Value = match limits_res {
                Ok(raw) => parse_daemon_json(&raw, "CPU frequency limits")?,
                Err(_) => Value::Object(serde_json::Map::new()),
            };

            let min_mhz = limits_val
                .get("min")
                .and_then(|v| v.as_i64())
                .and_then(|k| i32::try_from(k / 1000).ok());
            let max_mhz = limits_val
                .get("max")
                .and_then(|v| v.as_i64())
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
                print_json(&out)?;
                return Ok(());
            }

            outln!("=== CPU Info ===")?;
            print_val_opt("Core count:", cores, "")?;
            print_val_opt("Temperature:", cpu.temperature, "°C")?;
            print_val_opt("Frequency:", cpu.frequency, "MHz")?;
            print_val_f64("Power:", cpu.power, "W")?;

            if let Some(arr) = govs_val.as_array() {
                let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                if !items.is_empty() {
                    outln!("  {:<24} {}", "Available governors:", items.join(", "))?;
                }
            }

            if let Some(arr) = epps_val.as_array() {
                let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                if !items.is_empty() {
                    outln!("  {:<24} {}", "Available EPPs:", items.join(", "))?;
                }
            }

            if let Some(min) = min_mhz {
                outln!("  {:<24} {} MHz", "Min frequency:", min)?;
            }
            if let Some(max) = max_mhz {
                outln!("  {:<24} {} MHz", "Max frequency:", max)?;
            }

            Ok(())
        }
        Some(CpuAction::Governor { name }) => {
            if let Some(ref _gov) = name {
                client.ensure_writable(json_mode)?;
                Err(err_json(
                    "Setting CPU governor directly via D-Bus is unsupported; configure via profile",
                    json_mode,
                    1,
                ))
            } else {
                let govs_raw = with_rpc_timeout(client.proxy().get_available_governors())
                    .await
                    .map_err(|err| {
                        eprintln!("Error: Could not retrieve available CPU governors: {err}");
                        1
                    })?;
                let val = parse_daemon_json(&govs_raw, "CPU governors")?;
                if json_mode {
                    print_json(&val)?;
                } else if let Some(arr) = val.as_array() {
                    let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                    outln!("{}", items.join(", "))?;
                }
                Ok(())
            }
        }
        Some(CpuAction::Epp { preference }) => {
            if let Some(ref _epp) = preference {
                client.ensure_writable(json_mode)?;
                Err(err_json(
                    "Setting CPU EPP directly via D-Bus is unsupported; configure via profile",
                    json_mode,
                    1,
                ))
            } else {
                let epps_raw = with_rpc_timeout(client.proxy().get_available_epps())
                    .await
                    .map_err(|err| {
                        eprintln!("Error: Could not retrieve available CPU EPPs: {err}");
                        1
                    })?;
                let val = parse_daemon_json(&epps_raw, "CPU EPPs")?;
                if json_mode {
                    print_json(&val)?;
                } else if let Some(arr) = val.as_array() {
                    let items: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
                    outln!("{}", items.join(", "))?;
                }
                Ok(())
            }
        }
        Some(CpuAction::Frequency { min: _, max: _ }) => {
            client.ensure_writable(json_mode)?;
            Err(err_json(
                "Setting CPU frequency directly via D-Bus is unsupported; configure via profile",
                json_mode,
                1,
            ))
        }
    }
}
