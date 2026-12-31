// SPDX-License-Identifier: GPL-3.0-or-later
//! Lightbar command implementation.

use crate::cli::parse_valid_json;
#[cfg(not(windows))]
use crate::client::rpc_read;
use crate::client::{run_raw_json_query, CliClient};
use crate::format::{err_json, validate_json_payload_mode};
#[cfg(not(windows))]
use crate::outln;
use clap::Subcommand;
#[cfg(not(windows))]
use serde_json::json;

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum LightbarAction {
    /// Read lightbar configuration settings
    Get,

    /// Read live lightbar status
    Status,

    /// Set lightbar settings from JSON string
    Set {
        /// Settings JSON string
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },

    /// Query or set lightbar power limit percent (10..=100)
    #[command(name = "power-limit")]
    PowerLimit {
        #[command(subcommand)]
        action: LightbarPowerLimitAction,
    },

    /// Query or set lightbar battery indicator state (`SetLightbarBatteryStateJSON`)
    Battery {
        #[command(subcommand)]
        action: LightbarBatteryAction,
    },

    /// Query or set persisted hardware boot lighting JSON
    #[command(name = "boot-lighting")]
    BootLighting {
        #[command(subcommand)]
        action: LightbarBootLightingAction,
    },

    /// Trigger test animation
    Test,

    /// Trigger notification animation
    Notify {
        /// Whether Do Not Disturb mode is active (suppresses notification flash)
        #[arg(long = "dnd")]
        dnd: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum LightbarBootLightingAction {
    /// Read persisted hardware boot lighting JSON
    Get,
    /// Save persisted hardware boot lighting JSON
    Set {
        /// Boot lighting JSON string matching `SaveHardwareBootLightingJSON`
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightbarPowerLimitAction {
    /// Read current lightbar power limit percent
    Get,
    /// Set lightbar power limit percent (10..=100)
    Set {
        /// Power limit percentage (10..=100)
        #[arg(value_parser = clap::value_parser!(i32).range(10..=100))]
        percent: i32,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum LightbarBatteryAction {
    /// Read current lightbar battery indicator state JSON
    Get,
    /// Set lightbar battery indicator RGB (0..=200 per channel)
    Set {
        /// Red channel (0..=200)
        #[arg(value_parser = clap::value_parser!(u8).range(0..=200))]
        r: u8,
        /// Green channel (0..=200)
        #[arg(value_parser = clap::value_parser!(u8).range(0..=200))]
        g: u8,
        /// Blue channel (0..=200)
        #[arg(value_parser = clap::value_parser!(u8).range(0..=200))]
        b: u8,
        /// Disable the battery lightbar indicator while storing RGB values
        #[arg(long = "disabled")]
        disabled: bool,
    },
    /// Set lightbar battery indicator state from raw JSON payload
    #[command(name = "set-json")]
    SetJson {
        /// Battery state JSON string matching `SetLightbarBatteryStateJSON`
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },
}

pub fn is_write_action(action: &LightbarAction) -> bool {
    match action {
        LightbarAction::Get | LightbarAction::Status => false,
        LightbarAction::PowerLimit { action } => {
            matches!(action, LightbarPowerLimitAction::Set { .. })
        }
        LightbarAction::Battery { action } => !matches!(action, LightbarBatteryAction::Get),
        LightbarAction::BootLighting { action } => {
            matches!(action, LightbarBootLightingAction::Set { .. })
        }
        LightbarAction::Set { .. } | LightbarAction::Test | LightbarAction::Notify { .. } => true,
    }
}

pub async fn run_lightbar(
    client: &CliClient,
    action: &LightbarAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        LightbarAction::Get => {
            run_raw_json_query(
                client.proxy().get_lightbar_settings_json(),
                "lightbar settings",
                json_mode,
            )
            .await
        }
        LightbarAction::Status => {
            run_raw_json_query(
                client.proxy().get_lightbar_status_json(),
                "lightbar status",
                json_mode,
            )
            .await
        }
        LightbarAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(client.proxy().set_lightbar_settings_json(json), json_mode)
                .await
        }
        LightbarAction::PowerLimit { action } => run_power_limit(client, action, json_mode).await,
        LightbarAction::Battery { action } => run_battery(client, action, json_mode).await,
        LightbarAction::BootLighting { action } => {
            run_boot_lighting(client, action, json_mode).await
        }
        LightbarAction::Test => {
            client
                .run_write_rpc(client.proxy().trigger_lightbar_animation(true), json_mode)
                .await
        }
        LightbarAction::Notify { dnd } => {
            client
                .run_write_rpc(
                    client.proxy().trigger_lightbar_notification(*dnd),
                    json_mode,
                )
                .await
        }
    }
}

async fn run_boot_lighting(
    client: &CliClient,
    action: &LightbarBootLightingAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        LightbarBootLightingAction::Get => {
            run_raw_json_query(
                client.proxy().get_hardware_boot_lighting_json(),
                "lightbar boot lighting",
                json_mode,
            )
            .await
        }
        LightbarBootLightingAction::Set { json } => {
            client.ensure_writable(json_mode)?;
            validate_json_payload_mode(json, json_mode)?;
            client
                .run_write_rpc(
                    client.proxy().save_hardware_boot_lighting_json(json),
                    json_mode,
                )
                .await
        }
    }
}

async fn run_power_limit(
    client: &CliClient,
    action: &LightbarPowerLimitAction,
    json_mode: bool,
) -> Result<(), i32> {
    #[cfg(windows)]
    {
        let _ = (client, action);
        Err(err_json(
            "Lightbar power limit is not supported on Windows",
            json_mode,
            1,
        ))
    }
    #[cfg(not(windows))]
    match action {
        LightbarPowerLimitAction::Get => {
            let pct = rpc_read(
                client.proxy().get_lightbar_power_limit_percent(),
                "lightbar power limit",
                json_mode,
            )
            .await?;
            if json_mode {
                outln!("{}", json!({ "powerLimitPercent": pct }))
            } else {
                outln!("{pct}")
            }
        }
        LightbarPowerLimitAction::Set { percent } => {
            if !(10..=100).contains(percent) {
                return Err(err_json(
                    "lightbar power limit percent must be in 10..=100",
                    json_mode,
                    1,
                ));
            }
            client
                .run_write_rpc(
                    client.proxy().set_lightbar_power_limit_percent(*percent),
                    json_mode,
                )
                .await
        }
    }
}

async fn run_battery(
    client: &CliClient,
    action: &LightbarBatteryAction,
    json_mode: bool,
) -> Result<(), i32> {
    #[cfg(windows)]
    {
        let _ = (client, action);
        Err(err_json(
            "Lightbar battery state is not supported on Windows",
            json_mode,
            1,
        ))
    }
    #[cfg(not(windows))]
    {
        let ec = crate::commands::ec::build_ec_ext_client(client, json_mode).await?;
        match action {
            LightbarBatteryAction::Get => {
                run_raw_json_query(
                    ec.get_lightbar_battery_state_json(),
                    "lightbar battery state",
                    json_mode,
                )
                .await
            }
            LightbarBatteryAction::Set { r, g, b, disabled } => {
                let payload = json!({
                    "enabled": !disabled,
                    "red": r,
                    "green": g,
                    "blue": b,
                })
                .to_string();
                if let Err(msg) = ucc_dbus::ec_ext_dbus::parse_lightbar_battery_patch(&payload) {
                    return Err(err_json(msg, json_mode, 1));
                }
                client
                    .run_write_rpc(ec.set_lightbar_battery_state_json(&payload), json_mode)
                    .await
            }
            LightbarBatteryAction::SetJson { json } => {
                validate_json_payload_mode(json, json_mode)?;
                if let Err(msg) = ucc_dbus::ec_ext_dbus::parse_lightbar_battery_patch(json) {
                    return Err(err_json(msg, json_mode, 1));
                }
                client
                    .run_write_rpc(ec.set_lightbar_battery_state_json(json), json_mode)
                    .await
            }
        }
    }
}
