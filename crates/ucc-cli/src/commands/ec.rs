// SPDX-License-Identifier: GPL-3.0-or-later
//! Extended EC features command (`ucc-cli ec`) via `UccdEcExtClient`.

use crate::client::CliClient;
#[cfg(not(windows))]
use crate::client::{emit_rpc_error, rpc_read, run_raw_json_query};
use crate::format::err_json;
#[cfg(not(windows))]
use crate::outln;
use clap::Subcommand;
#[cfg(not(windows))]
use serde_json::json;
#[cfg(not(windows))]
use ucc_dbus::ec_ext_dbus::{is_valid_amd_tcc_temp, is_valid_fan_switch_speed};
#[cfg(not(windows))]
use ucc_dbus::UccdEcExtClient;

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum EcAction {
    /// Show extended EC status JSON (`GetEcExtendedStatusJSON`)
    Status,

    /// Show extended EC diagnostics JSON (`GetEcDiagnosticsJSON`)
    Diagnostics,

    /// Show per-L2 CPU load JSON (`GetCpuLoadL2JSON`)
    #[command(name = "cpu-load")]
    CpuLoad,

    /// Query or set Win-key lock state
    #[command(name = "win-key-lock")]
    WinKeyLock {
        #[command(subcommand)]
        action: EcToggleAction,
    },

    /// Query or set touchpad lock state
    #[command(name = "touchpad-lock")]
    TouchpadLock {
        #[command(subcommand)]
        action: EcToggleAction,
    },

    /// Query or set Type-C power priority (`charging` | `performance`)
    #[command(name = "type-c-priority")]
    TypeCPriority {
        #[command(subcommand)]
        action: TypeCPriorityAction,
    },

    /// Query or set AC auto-boot state
    #[command(name = "ac-auto-boot")]
    AcAutoBoot {
        #[command(subcommand)]
        action: EcToggleAction,
    },

    /// Query, start, or stop battery storage drain
    #[command(name = "storage-drain")]
    StorageDrain {
        #[command(subcommand)]
        action: StorageDrainAction,
    },

    /// Query or set EC fan-switch speed (`0x0787`)
    #[command(name = "fan-switch")]
    FanSwitch {
        #[command(subcommand)]
        action: FanSwitchAction,
    },

    /// Query or set AMD direct TCC target temperature (`80..=120` C)
    #[command(name = "tcc-amd")]
    TccAmd {
        #[command(subcommand)]
        action: TccAmdAction,
    },

    /// Apply factory turbo mode `0x1A`
    #[command(name = "turbo-0x1a")]
    Turbo0x1a,
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcToggleAction {
    /// Read current state
    Get,
    /// Enable / lock
    On,
    /// Disable / unlock
    Off,
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeCPriorityAction {
    /// Read current Type-C power priority
    Get,
    /// Prioritize charging
    Charging,
    /// Prioritize performance
    Performance,
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageDrainAction {
    /// Read current storage drain state
    Get,
    /// Start storage drain for `<minutes>` down to `<target_percent>`
    Start {
        /// Duration in minutes (> 0)
        #[arg(value_parser = clap::value_parser!(u16).range(1..))]
        minutes: u16,
        /// Target battery percentage (0..=100)
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        target_percent: u8,
    },
    /// Stop storage drain
    Stop,
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanSwitchAction {
    /// Read current fan switch speed JSON
    Get,
    /// Set fan switch speed (`on|off` and `0..=127` level/percent)
    Set {
        /// Enable or disable fan switch override (`on`/`off`)
        #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off)]
        state: bool,
        /// Fan switch level/percent (0..=127)
        #[arg(value_parser = clap::value_parser!(u8).range(0..=127))]
        percent: u8,
    },
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TccAmdAction {
    /// Read current AMD TCC target temperature (C)
    Get,
    /// Set AMD TCC target temperature (80..=120 C)
    Set {
        /// Target temperature in Celsius (80..=120)
        #[arg(value_parser = clap::value_parser!(i32).range(80..=120))]
        temp_c: i32,
    },
}

fn parse_on_off(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(format!("invalid state '{raw}' (expected on or off)")),
    }
}

pub fn is_write_action(action: &EcAction) -> bool {
    match action {
        EcAction::Status | EcAction::Diagnostics | EcAction::CpuLoad => false,
        EcAction::WinKeyLock { action }
        | EcAction::TouchpadLock { action }
        | EcAction::AcAutoBoot { action } => !matches!(action, EcToggleAction::Get),
        EcAction::TypeCPriority { action } => !matches!(action, TypeCPriorityAction::Get),
        EcAction::StorageDrain { action } => !matches!(action, StorageDrainAction::Get),
        EcAction::FanSwitch { action } => !matches!(action, FanSwitchAction::Get),
        EcAction::TccAmd { action } => !matches!(action, TccAmdAction::Get),
        EcAction::Turbo0x1a => true,
    }
}

#[cfg(not(windows))]
pub(crate) async fn try_build_ec_ext_client(
    client: &CliClient,
) -> zbus::Result<UccdEcExtClient<'static>> {
    let proxy = client.proxy().inner();
    let conn = proxy.connection().clone();
    let dest = proxy.destination().to_owned();
    let path = proxy.path().to_owned();
    UccdEcExtClient::with_target(&conn, dest, path).await
}

#[cfg(not(windows))]
pub(crate) async fn build_ec_ext_client(
    client: &CliClient,
    json_mode: bool,
) -> Result<UccdEcExtClient<'static>, i32> {
    try_build_ec_ext_client(client)
        .await
        .map_err(|err| emit_rpc_error(&err, "Could not create EC extension client", json_mode))
}

#[cfg(windows)]
pub async fn run_ec(_client: &CliClient, _action: &EcAction, json_mode: bool) -> Result<(), i32> {
    Err(err_json(
        "Extended EC D-Bus commands are not supported on Windows",
        json_mode,
        1,
    ))
}

#[cfg(not(windows))]
fn print_bool_state(key: &str, val: bool, json_mode: bool) -> Result<(), i32> {
    if json_mode {
        outln!("{}", json!({ key: val }))
    } else {
        outln!("{}", if val { "on" } else { "off" })
    }
}

#[cfg(not(windows))]
pub async fn run_ec(client: &CliClient, action: &EcAction, json_mode: bool) -> Result<(), i32> {
    let ec = build_ec_ext_client(client, json_mode).await?;

    match action {
        EcAction::Status => {
            run_raw_json_query(
                ec.get_ec_extended_status_json(),
                "EC extended status",
                json_mode,
            )
            .await
        }
        EcAction::Diagnostics => {
            run_raw_json_query(ec.get_ec_diagnostics_json(), "EC diagnostics", json_mode).await
        }
        EcAction::CpuLoad => {
            run_raw_json_query(ec.get_cpu_load_l2_json(), "CPU load L2", json_mode).await
        }
        EcAction::WinKeyLock { action } => match action {
            EcToggleAction::Get => {
                let v = rpc_read(ec.get_win_key_lock(), "Win key lock", json_mode).await?;
                print_bool_state("winKeyLock", v, json_mode)
            }
            EcToggleAction::On => {
                client
                    .run_write_rpc(ec.set_win_key_lock(true), json_mode)
                    .await
            }
            EcToggleAction::Off => {
                client
                    .run_write_rpc(ec.set_win_key_lock(false), json_mode)
                    .await
            }
        },
        EcAction::TouchpadLock { action } => match action {
            EcToggleAction::Get => {
                let v = rpc_read(ec.get_touchpad_locked(), "touchpad lock", json_mode).await?;
                print_bool_state("touchpadLock", v, json_mode)
            }
            EcToggleAction::On => {
                client
                    .run_write_rpc(ec.set_touchpad_locked(true), json_mode)
                    .await
            }
            EcToggleAction::Off => {
                client
                    .run_write_rpc(ec.set_touchpad_locked(false), json_mode)
                    .await
            }
        },
        EcAction::TypeCPriority { action } => match action {
            TypeCPriorityAction::Get => {
                let val = rpc_read(
                    ec.get_type_c_power_priority(),
                    "Type-C power priority",
                    json_mode,
                )
                .await?;
                if json_mode {
                    outln!("{}", json!({ "typeCPowerPriority": val }))
                } else {
                    outln!("{val}")
                }
            }
            TypeCPriorityAction::Charging => {
                client
                    .run_write_rpc(ec.set_type_c_power_priority("charging"), json_mode)
                    .await
            }
            TypeCPriorityAction::Performance => {
                client
                    .run_write_rpc(ec.set_type_c_power_priority("performance"), json_mode)
                    .await
            }
        },
        EcAction::AcAutoBoot { action } => match action {
            EcToggleAction::Get => {
                let v = rpc_read(ec.get_ac_auto_boot(), "AC auto boot", json_mode).await?;
                print_bool_state("acAutoBoot", v, json_mode)
            }
            EcToggleAction::On => {
                client
                    .run_write_rpc(ec.set_ac_auto_boot(true), json_mode)
                    .await
            }
            EcToggleAction::Off => {
                client
                    .run_write_rpc(ec.set_ac_auto_boot(false), json_mode)
                    .await
            }
        },
        EcAction::StorageDrain { action } => match action {
            StorageDrainAction::Get => {
                run_raw_json_query(ec.get_storage_drain_json(), "storage drain", json_mode).await
            }
            StorageDrainAction::Start {
                minutes,
                target_percent,
            } => {
                let payload = json!({
                    "action": "start",
                    "minutes": minutes,
                    "target_percent": target_percent,
                })
                .to_string();
                client
                    .run_write_rpc(ec.set_storage_drain_json(&payload), json_mode)
                    .await
            }
            StorageDrainAction::Stop => {
                let payload = json!({ "action": "stop" }).to_string();
                client
                    .run_write_rpc(ec.set_storage_drain_json(&payload), json_mode)
                    .await
            }
        },
        EcAction::FanSwitch { action } => match action {
            FanSwitchAction::Get => {
                run_raw_json_query(
                    ec.get_fan_switch_speed_json(),
                    "fan switch speed",
                    json_mode,
                )
                .await
            }
            FanSwitchAction::Set { state, percent } => {
                if !is_valid_fan_switch_speed(*percent) {
                    return Err(err_json(
                        "fan switch percent/level must be in 0..=127",
                        json_mode,
                        1,
                    ));
                }
                client
                    .run_write_rpc(ec.set_fan_switch_speed(*state, *percent), json_mode)
                    .await
            }
        },
        EcAction::TccAmd { action } => match action {
            TccAmdAction::Get => {
                let temp =
                    rpc_read(ec.get_tcc_target_temp_amd(), "AMD TCC target", json_mode).await?;
                if json_mode {
                    outln!("{}", json!({ "tccTargetTempAmdC": temp }))
                } else {
                    outln!("{temp}")
                }
            }
            TccAmdAction::Set { temp_c } => {
                if !is_valid_amd_tcc_temp(*temp_c) {
                    return Err(err_json(
                        "AMD TCC target temperature must be in 80..=120",
                        json_mode,
                        1,
                    ));
                }
                client
                    .run_write_rpc(ec.set_tcc_target_temp_amd(*temp_c), json_mode)
                    .await
            }
        },
        EcAction::Turbo0x1a => {
            client
                .run_write_rpc(ec.set_turbo_mode_0x1a(), json_mode)
                .await
        }
    }
}
