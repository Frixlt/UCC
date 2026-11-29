// SPDX-License-Identifier: GPL-3.0-or-later
//! Cooler (liquid cooling / LCT) command implementation.

use crate::cli::{validate_pump_code, CoolerAction};
use crate::client::CliClient;
use crate::format::*;
use crate::outln;
use serde_json::json;

pub async fn run_cooler(
    client: &CliClient,
    action: &CoolerAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        CoolerAction::Status => {
            let wc = client.try_get_water_cooler_metrics().await.map_err(|err| {
                err_json(
                    &format!("Could not retrieve water cooler status: {err}"),
                    json_mode,
                    1,
                )
            })?;

            if json_mode {
                let out = json!({
                    "supported": wc.supported,
                    "connected": wc.connected,
                    "enabled": if wc.supported { json!(wc.enabled) } else { json!(false) },
                    "fanSpeed": wc.fan_speed,
                    "pumpLevel": wc.pump_level,
                });
                return print_json(&out);
            }

            if !wc.supported {
                return outln!("Water cooler: not supported");
            }

            outln!("=== Water Cooler ===")?;
            print_val_bool("Supported:", Some(wc.supported))?;
            print_val_bool("Connected:", Some(wc.connected))?;
            print_val_bool("Enabled:", wc.enabled)?;
            if wc.connected || wc.enabled.unwrap_or(false) {
                if let Some(s) = wc.fan_speed {
                    outln!("  {:<24} {} %", "Fan speed:", s)?;
                } else {
                    outln!("  {:<24} not connected", "Fan speed:")?;
                }
                if let Some(p) = wc.pump_level {
                    outln!("  {:<24} {}", "Pump level:", p)?;
                } else {
                    outln!("  {:<24} not connected", "Pump level:")?;
                }
            }

            Ok(())
        }
        CoolerAction::Enable => {
            client
                .run_write_rpc(client.proxy().enable_water_cooler(true), json_mode)
                .await
        }
        CoolerAction::Disable => {
            client
                .run_write_rpc(client.proxy().enable_water_cooler(false), json_mode)
                .await
        }
        CoolerAction::Fan { percent } => {
            client
                .run_write_rpc(
                    client.proxy().set_water_cooler_fan_speed(*percent),
                    json_mode,
                )
                .await
        }
        CoolerAction::Pump { code } => {
            client.ensure_writable(json_mode)?;
            if let Err(msg) = validate_pump_code(*code) {
                return Err(err_json(&msg, json_mode, 1));
            }
            client
                .run_write_rpc(
                    client.proxy().set_water_cooler_pump_voltage(*code),
                    json_mode,
                )
                .await
        }
        CoolerAction::Led { r, g, b, mode } => {
            client
                .run_write_rpc(
                    client.proxy().set_water_cooler_led_color(*r, *g, *b, *mode),
                    json_mode,
                )
                .await
        }
        CoolerAction::LedOff => {
            client
                .run_write_rpc(client.proxy().turn_off_water_cooler_led(), json_mode)
                .await
        }
    }
}
