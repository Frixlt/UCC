// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU command implementation.

use crate::client::{emit_rpc_error, pick_primary_rpc_error, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::json;

pub async fn run_gpu(client: &CliClient, json_mode: bool) -> Result<(), i32> {
    let (gpu, igpu, ctgp_avail_res, ctgp_max_res, ctgp_def_res, active_prof) = tokio::join!(
        client.get_gpu_metrics(),
        client.get_igpu_metrics(),
        client.read_rpc(client.proxy().get_nvidia_power_ctrl_available()),
        client.read_rpc(client.proxy().get_nvidia_power_ctrl_max_power_limit()),
        client.read_rpc(client.proxy().get_nvidia_power_ctrl_default_power_limit()),
        client.get_active_profile_json(),
    );

    if let (Err(e_avail), Err(e_max), Err(e_def)) = (&ctgp_avail_res, &ctgp_max_res, &ctgp_def_res)
    {
        if active_prof.is_none()
            && gpu.temperature.is_none()
            && gpu.frequency.is_none()
            && gpu.power.is_none()
            && gpu.fan_percent.is_none()
            && gpu.fan_rpm.is_none()
            && igpu.temperature.is_none()
            && igpu.frequency.is_none()
            && igpu.power.is_none()
        {
            let primary = pick_primary_rpc_error(&[e_avail, e_max, e_def]).unwrap_or(e_avail);
            return Err(emit_rpc_error(
                primary,
                "Could not retrieve GPU status",
                json_mode,
            ));
        }
    }
    let ctgp_avail = ctgp_avail_res.ok();
    let ctgp_max = ctgp_max_res.ok().filter(|&v| v > 0);
    let ctgp_def = ctgp_def_res.ok().filter(|&v| v > 0);
    let ctgp_off = active_prof
        .as_ref()
        .and_then(|p| p.get("nvidiaCTGPOffset"))
        .and_then(|v| v.as_i64())
        .and_then(|n| i32::try_from(n).ok());

    if json_mode {
        let out = json!({
            "dgpu": {
                "temperature": gpu.temperature,
                "frequency": gpu.frequency,
                "power": gpu.power,
                "fanPercent": gpu.fan_percent,
                "fanRPM": gpu.fan_rpm,
            },
            "nvidiaPowerControl": {
                "available": ctgp_avail,
                "maxPowerLimit": ctgp_max,
                "defaultPowerLimit": ctgp_def,
                "ctgpOffset": ctgp_off,
            },
            "igpu": {
                "temperature": igpu.temperature,
                "frequency": igpu.frequency,
                "power": igpu.power,
            }
        });
        print_json(&out)?;
        return Ok(());
    }

    outln!("=== GPU (dGPU) ===")?;
    outln!()?;
    print_val_opt("Temperature:", gpu.temperature, "°C")?;
    print_val_opt("Frequency:", gpu.frequency, "MHz")?;
    print_val_f64("Power:", gpu.power, "W")?;
    print_val_opt("Fan speed:", gpu.fan_percent, "%")?;
    print_val_opt("Fan RPM:", gpu.fan_rpm, "RPM")?;

    outln!("\n--- NVIDIA Power Control ---")?;
    print_val_bool("cTGP available:", ctgp_avail)?;
    print_val_opt("Max power limit:", ctgp_max, "W")?;
    print_val_opt("Default power limit:", ctgp_def, "W")?;
    print_val_opt("cTGP offset:", ctgp_off, "W")?;

    outln!("\n=== iGPU ===")?;
    outln!()?;
    print_val_opt("Temperature:", igpu.temperature, "°C")?;
    print_val_opt("Frequency:", igpu.frequency, "MHz")?;
    print_val_f64("Power:", igpu.power, "W")?;

    Ok(())
}
