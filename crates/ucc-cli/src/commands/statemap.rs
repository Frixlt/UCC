// SPDX-License-Identifier: GPL-3.0-or-later
//! Statemap command implementation.

use crate::cli::StatemapAction;
use crate::client::{rpc_read_json, CliClient};
use crate::format::{power_state_label, print_json};
use crate::outln;
use serde_json::Value;

pub async fn run_statemap(
    client: &CliClient,
    action: &StatemapAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        StatemapAction::Get => {
            let (_, settings) =
                rpc_read_json(client.proxy().get_settings_json(), "settings", json_mode).await?;

            if json_mode {
                return print_json(&settings);
            }

            outln!("=== Settings ===")?;

            if let Some(sm) = settings.get("stateMap").and_then(Value::as_object) {
                outln!("\n  Power state → Profile mapping:")?;
                for (state, prof_id) in sm {
                    let id_str = prof_id.as_str().unwrap_or("");
                    outln!("    {:<24} {}", power_state_label(state), id_str)?;
                }
            }

            outln!("\n  Feature controls:")?;
            for &(key, label) in &[
                ("cpuSettingsEnabled", "CPU settings:"),
                ("fanControlEnabled", "Fan control:"),
                ("keyboardBacklightControlSupported", "Keyboard backlight:"),
            ] {
                if let Some(enabled) = settings.get(key).and_then(Value::as_bool) {
                    outln!(
                        "    {:<24} {}",
                        label,
                        if enabled { "enabled" } else { "disabled" }
                    )?;
                }
            }
            if let Some(f) = settings.get("fahrenheit").and_then(Value::as_bool) {
                outln!(
                    "    {:<24} {}",
                    "Temperature unit:",
                    if f { "Fahrenheit" } else { "Celsius" }
                )?;
            }

            for &(key, label) in &[
                ("chargingProfile", "Charging profile:"),
                ("chargingPriority", "Charging priority:"),
            ] {
                if let Some(val) = settings.get(key).and_then(Value::as_str) {
                    if !val.is_empty() {
                        outln!("    {:<24} {}", label, val)?;
                    }
                }
            }

            Ok(())
        }
        StatemapAction::Set { state, profile_id } => {
            client
                .run_write_rpc(
                    client.proxy().set_state_map(state.as_str(), profile_id),
                    json_mode,
                )
                .await
        }
    }
}
