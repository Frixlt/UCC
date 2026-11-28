//! Statemap command implementation.

use crate::cli::StatemapAction;
use crate::client::{with_rpc_timeout, with_write_rpc_timeout, CliClient};
use crate::format::*;
use crate::outln;
use serde_json::Value;

pub async fn run_statemap(
    client: &CliClient,
    action: &StatemapAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        StatemapAction::Get => {
            let raw = with_rpc_timeout(client.proxy().get_settings_json())
                .await
                .map_err(|err| {
                    eprintln!("Error: Could not retrieve settings: {err}");
                    1
                })?;
            let settings: Value = serde_json::from_str(&raw).map_err(|err| {
                eprintln!("Error: Invalid settings JSON: {err}");
                1
            })?;

            if json_mode {
                print_json(&settings)?;
                return Ok(());
            }

            outln!("=== Settings ===")?;

            if let Some(sm) = settings.get("stateMap").and_then(|v| v.as_object()) {
                outln!("\n  Power state → Profile mapping:")?;
                for (state, prof_id) in sm {
                    let id_str = prof_id.as_str().unwrap_or("");
                    outln!("    {:<24} {}", power_state_label(state), id_str)?;
                }
            }

            outln!("\n  Feature controls:")?;
            if let Some(cpu) = settings.get("cpuSettingsEnabled").and_then(|v| v.as_bool()) {
                outln!(
                    "    {:<24} {}",
                    "CPU settings:",
                    if cpu { "enabled" } else { "disabled" }
                )?;
            }
            if let Some(fan) = settings.get("fanControlEnabled").and_then(|v| v.as_bool()) {
                outln!(
                    "    {:<24} {}",
                    "Fan control:",
                    if fan { "enabled" } else { "disabled" }
                )?;
            }
            if let Some(kb) = settings
                .get("keyboardBacklightControlSupported")
                .and_then(|v| v.as_bool())
            {
                outln!(
                    "    {:<24} {}",
                    "Keyboard backlight:",
                    if kb { "enabled" } else { "disabled" }
                )?;
            }
            if let Some(f) = settings.get("fahrenheit").and_then(|v| v.as_bool()) {
                outln!(
                    "    {:<24} {}",
                    "Temperature unit:",
                    if f { "Fahrenheit" } else { "Celsius" }
                )?;
            }

            if let Some(cp) = settings.get("chargingProfile").and_then(|v| v.as_str()) {
                if !cp.is_empty() {
                    outln!("    {:<24} {}", "Charging profile:", cp)?;
                }
            }
            if let Some(pr) = settings.get("chargingPriority").and_then(|v| v.as_str()) {
                if !pr.is_empty() {
                    outln!("    {:<24} {}", "Charging priority:", pr)?;
                }
            }

            Ok(())
        }
        StatemapAction::Set { state, profile_id } => {
            let res = crate::client::unwrap_write_rpc(
                with_write_rpc_timeout(client.proxy().set_state_map(state.as_str(), profile_id))
                    .await,
            );
            ok(res)
        }
    }
}
