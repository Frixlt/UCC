// SPDX-License-Identifier: GPL-3.0-or-later
//! UCC command-line client library and runner.

#![forbid(unsafe_code)]

pub mod cli;
pub mod client;
pub mod commands;
pub mod format;
#[cfg(windows)]
pub mod win_ipc;

use crate::cli::{Cli, Commands};
use crate::client::CliClient;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use std::ffi::OsString;

fn is_write_command(command: &Commands) -> bool {
    match command {
        Commands::Profile { action } => matches!(
            action,
            Some(
                cli::ProfileAction::Set { .. }
                    | cli::ProfileAction::Apply { .. }
                    | cli::ProfileAction::Save { .. }
                    | cli::ProfileAction::Delete { .. }
            )
        ),
        Commands::Statemap { action } => matches!(action, Some(cli::StatemapAction::Set { .. })),
        Commands::Fan { action } => matches!(
            action,
            Some(
                cli::FanAction::Set { .. } | cli::FanAction::Apply { .. } | cli::FanAction::Revert
            )
        ),
        Commands::Keyboard { action } => matches!(
            action,
            Some(
                cli::KeyboardAction::Set { .. }
                    | cli::KeyboardAction::Color { .. }
                    | cli::KeyboardAction::Activate { .. }
            )
        ),
        Commands::Cooler { action } => matches!(
            action,
            Some(
                cli::CoolerAction::Enable
                    | cli::CoolerAction::Disable
                    | cli::CoolerAction::Fan { .. }
                    | cli::CoolerAction::Pump { .. }
                    | cli::CoolerAction::Led { .. }
                    | cli::CoolerAction::LedOff
            )
        ),
        Commands::Charging { action } => matches!(
            action,
            Some(
                cli::ChargingAction::SetProfile { .. }
                    | cli::ChargingAction::SetPriority { .. }
                    | cli::ChargingAction::SetThresholds { .. }
            )
        ),
        Commands::Brightness { action } => matches!(action, cli::BrightnessAction::Set { .. }),
        Commands::Webcam { action } | Commands::Fnlock { action } => {
            matches!(action, cli::ToggleAction::Set { .. })
        }
        Commands::Lightbar { action } => commands::lightbar::is_write_action(action),
        Commands::Ec { action } => commands::ec::is_write_action(action),
        Commands::DgpuTuning { action } => commands::dgpu_tuning::is_write_action(action),
        Commands::Mux { action } => commands::mux::is_write_action(action),
        Commands::Migrate(args) => !args.dry_run,
        Commands::Diagnostics => false,
        Commands::Devices { action } => matches!(
            action,
            cli::DevicesAction::Scan | cli::DevicesAction::Set { .. }
        ),
        Commands::Power { action } => matches!(action, cli::PowerAction::Mode { .. }),
        Commands::Hotkeys { action } => matches!(action, cli::HotkeysAction::Set { .. }),
        Commands::Cpu { action } => matches!(
            action,
            Some(
                cli::CpuAction::Governor { name: Some(_) }
                    | cli::CpuAction::Epp {
                        preference: Some(_)
                    }
                    | cli::CpuAction::Frequency { .. }
            )
        ),
        Commands::Run(r) => r.profile.is_some(),
        Commands::Import(i) => !i.dry_run,
        Commands::Reset(_) => true,
        Commands::Export(_)
        | Commands::Status
        | Commands::Monitor(_)
        | Commands::Gpu
        | Commands::PowerLimits
        | Commands::Completions { .. }
        | Commands::Man
        | Commands::Version => false,
    }
}

/// Execute the CLI with provided arguments, returning an exit code.
/// 0 = success
/// 1 = argument, permission, or execution error
/// 2 = D-Bus connection or transport failure
pub fn run_cli_sync<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let (cli, command) = match prepare_cli(args) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            return format::err_json(
                &format!("Failed to initialize async runtime: {e}"),
                cli.json,
                1,
            );
        }
    };
    rt.block_on(dispatch_async_command(cli, command))
}

pub async fn run_cli<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let (cli, command) = match prepare_cli(args) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    dispatch_async_command(cli, command).await
}

async fn dispatch_async_command(cli: Cli, command: Commands) -> i32 {
    if let Commands::Run(args) = &command {
        return commands::lifecycle::run_wrapped_command(args, cli.json).await;
    }
    // Box the D-Bus dispatch future so `run_cli` stays small on the stack in debug builds.
    Box::pin(run_dbus_command(command, cli.json)).await
}

fn prepare_cli<I, T>(args: I) -> Result<(Cli, Commands), i32>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args_vec: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let json_requested = {
        let mut found = false;
        let mut skip_next = false;
        for a in args_vec.iter().skip(1).take_while(|a| *a != "--") {
            if skip_next {
                skip_next = false;
                continue;
            }
            if let Some(s) = a.to_str() {
                if s == "--json" {
                    found = true;
                    break;
                }
                if matches!(
                    s,
                    "-n" | "-i"
                        | "-p"
                        | "-o"
                        | "--count"
                        | "--interval"
                        | "--platform"
                        | "--schema"
                        | "--profile"
                        | "--output"
                        | "--config"
                        | "--log"
                        | "--for"
                ) {
                    skip_next = true;
                    continue;
                }
                if s.starts_with('-')
                    && !s.starts_with("--")
                    && s[1..]
                        .bytes()
                        .take_while(|b| !matches!(b, b'n' | b'i' | b'p' | b'o'))
                        .any(|b| b == b'j')
                {
                    found = true;
                    break;
                }
            }
        }
        found
    };

    let mut cli = match Cli::try_parse_from(&args_vec) {
        Ok(c) => c,
        Err(err) => {
            let rendered = err.to_string();
            if err.kind() == ErrorKind::DisplayVersion && json_requested {
                return Err(format::write_stdout_line(concat!(
                    r#"{"version":""#,
                    env!("CARGO_PKG_VERSION"),
                    r#""}"#
                ))
                .err()
                .unwrap_or(0));
            }
            if err.kind() == ErrorKind::DisplayHelp || err.kind() == ErrorKind::DisplayVersion {
                return Err(format::write_stdout_str(&rendered).err().unwrap_or(0));
            }
            if err.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
                if json_requested {
                    return Err(format::err_json("No subcommand provided", true, 1));
                }
                let _ = format::write_stdout_str(&rendered);
                return Err(1);
            }
            return Err(format::err_json(rendered.trim_end(), json_requested, 1));
        }
    };

    let Some(command) = cli.command.take() else {
        if cli.json {
            return Err(format::err_json("No subcommand provided", true, 1));
        }
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        if let Err(e) = cmd.write_help(&mut buf) {
            format::write_stderr_line(&format!("Error rendering help: {e}"));
            return Err(1);
        }
        buf.push(b'\n');
        let _ = format::write_stdout_bytes(&buf);
        return Err(1);
    };

    // Commands that don't need D-Bus connection
    match &command {
        Commands::Completions { shell } => {
            let mut buf = Vec::new();
            cli::generate_completions(*shell, &mut buf);
            return Err(format::write_stdout_bytes(&buf).err().unwrap_or(0));
        }
        Commands::Man => {
            let mut buf = Vec::new();
            if let Err(e) = cli::generate_manpage(&mut buf) {
                return Err(format::err_json(
                    &format!("Error generating manpage: {e}"),
                    cli.json,
                    1,
                ));
            }
            return Err(format::write_stdout_bytes(&buf).err().unwrap_or(0));
        }
        Commands::Version => {
            let line = if cli.json {
                concat!(r#"{"version":""#, env!("CARGO_PKG_VERSION"), r#""}"#)
            } else {
                concat!("ucc-cli ", env!("CARGO_PKG_VERSION"))
            };
            return Err(format::write_stdout_line(line).err().unwrap_or(0));
        }
        Commands::Export(args) => {
            return Err(commands::lifecycle::run_export(args, cli.json)
                .err()
                .unwrap_or(0));
        }
        Commands::Import(args) => {
            if !args.dry_run {
                client::ensure_writable(cli.json)?;
            }
            return Err(commands::lifecycle::run_import(args, cli.json)
                .err()
                .unwrap_or(0));
        }
        Commands::Migrate(args) => {
            if !args.dry_run {
                client::ensure_writable(cli.json)?;
            }
            return Err(commands::migrate::run_migrate(args, cli.json)
                .err()
                .unwrap_or(0));
        }
        Commands::Run(args) => {
            if args.profile.is_some() {
                client::ensure_writable(cli.json)?;
            }
            return Ok((cli, command));
        }
        Commands::DgpuTuning { action } => {
            if let Err(msg) = commands::dgpu_tuning::validate_dgpu_tuning_action(action) {
                return Err(format::err_json(&msg, cli.json, 1));
            }
        }
        _ => {}
    }

    // Validate cross-argument invariants locally before touching D-Bus.
    if let Commands::Reset(args) = &command {
        if !args.safe {
            return Err(format::err_json(
                "Pass --safe to confirm reverting manual fan overrides and restoring the balanced safe profile",
                cli.json,
                1,
            ));
        }
    }
    if let Commands::Charging {
        action: Some(cli::ChargingAction::SetThresholds { start, end }),
    } = &command
    {
        if !ucc_dbus::CHARGE_START_THRESHOLD_RANGE.contains(start)
            || !ucc_dbus::CHARGE_END_THRESHOLD_RANGE.contains(end)
            || *start >= *end
        {
            return Err(format::err_json(
                &format!(
                    "invalid charging thresholds ({start}, {end}): expected start ({}..={}) and end ({}..={}) with start < end",
                    ucc_dbus::CHARGE_START_THRESHOLD_RANGE.start(),
                    ucc_dbus::CHARGE_START_THRESHOLD_RANGE.end(),
                    ucc_dbus::CHARGE_END_THRESHOLD_RANGE.start(),
                    ucc_dbus::CHARGE_END_THRESHOLD_RANGE.end(),
                ),
                cli.json,
                1,
            ));
        }
    }

    if let Commands::Hotkeys {
        action: cli::HotkeysAction::Set { key, action },
    } = &command
    {
        if *action == cli::HotkeyActionArg::Firmware && *key != cli::HotkeyKeyArg::ModeButton {
            return Err(format::err_json(
                &format!(
                    "Action 'firmware' is only valid for 'mode_button' (use 'default' for '{}').",
                    key.as_str()
                ),
                cli.json,
                1,
            ));
        }
    }

    match &command {
        Commands::Profile {
            action: Some(cli::ProfileAction::Set { id, .. }),
        } if id.trim().is_empty() => {
            return Err(format::err_json("Profile ID cannot be empty", cli.json, 1));
        }
        Commands::Profile {
            action: Some(cli::ProfileAction::Apply { json } | cli::ProfileAction::Save { json }),
        } => {
            let val = match serde_json::from_str::<serde_json::Value>(json) {
                Ok(v) => v,
                Err(err) => {
                    return Err(format::err_json(
                        &format!("Invalid JSON payload: {err}"),
                        cli.json,
                        1,
                    ));
                }
            };
            if let Err(err) = ucc_contracts::validate_profile_pump_safety(&val) {
                return Err(format::err_json(&err.message, cli.json, 1));
            }
            if let Err(err) = ucc_dbus::validate_profile_json(json) {
                return Err(format::err_json(&err.to_string(), cli.json, 1));
            }
        }
        Commands::Fan {
            action: Some(cli::FanAction::Apply { json }),
        } => {
            let val = match serde_json::from_str::<serde_json::Value>(json) {
                Ok(v) => v,
                Err(err) => {
                    return Err(format::err_json(
                        &format!("Invalid JSON payload: {err}"),
                        cli.json,
                        1,
                    ));
                }
            };
            if let Err(err) = ucc_contracts::validate_fan_profile_pump_safety(&val, 0) {
                return Err(format::err_json(&err.message, cli.json, 1));
            }
        }
        _ => {}
    }

    // Block write commands early when UCC_READ_ONLY_PREVIEW is active.
    if is_write_command(&command) {
        client::ensure_writable(cli.json)?;
    }

    if let Commands::Cpu { action } = &command {
        if let Some(kind) = match action {
            Some(cli::CpuAction::Governor { name: Some(_) }) => Some("governor"),
            Some(cli::CpuAction::Epp {
                preference: Some(_),
            }) => Some("EPP"),
            Some(cli::CpuAction::Frequency { .. }) => Some("frequency"),
            _ => None,
        } {
            return Err(format::err_json(
                &format!(
                    "Setting CPU {kind} directly via D-Bus is unsupported; configure via profile"
                ),
                cli.json,
                1,
            ));
        }
    }

    Ok((cli, command))
}

async fn run_dbus_command(command: Commands, json: bool) -> i32 {
    // Connect to D-Bus
    let client = match CliClient::connect_with_json(json).await {
        Ok(c) => c,
        Err(code) => return code,
    };

    let result = match &command {
        Commands::Status => commands::status::run_status(&client, json).await,
        Commands::Monitor(m) => commands::monitor::run_monitor(&client, m, json).await,
        Commands::Profile { action } => {
            let act = action.as_ref().unwrap_or(&cli::ProfileAction::List);
            commands::profile::run_profile(&client, act, json).await
        }
        Commands::Statemap { action } => {
            let act = action.as_ref().unwrap_or(&cli::StatemapAction::Get);
            commands::statemap::run_statemap(&client, act, json).await
        }
        Commands::Fan { action } => {
            let act = action.as_ref().unwrap_or(&cli::FanAction::List);
            commands::fan::run_fan(&client, act, json).await
        }
        Commands::Keyboard { action } => {
            let act = action.as_ref().unwrap_or(&cli::KeyboardAction::Info);
            commands::keyboard::run_keyboard(&client, act, json).await
        }
        Commands::Cooler { action } => {
            let act = action.as_ref().unwrap_or(&cli::CoolerAction::Status);
            commands::cooler::run_cooler(&client, act, json).await
        }
        Commands::Charging { action } => {
            let act = action.as_ref().unwrap_or(&cli::ChargingAction::Status);
            commands::charging::run_charging(&client, act, json).await
        }
        Commands::Cpu { action } => commands::cpu::run_cpu(&client, action, json).await,
        Commands::Gpu => commands::gpu::run_gpu(&client, json).await,
        Commands::DgpuTuning { action } => {
            commands::dgpu_tuning::run_dgpu_tuning(&client, action, json).await
        }
        Commands::PowerLimits => commands::power_limits::run_power_limits(&client, json).await,
        Commands::Brightness { action } => {
            commands::hardware::run_brightness(&client, action, json).await
        }
        Commands::Webcam { action } => commands::hardware::run_webcam(&client, action, json).await,
        Commands::Fnlock { action } => commands::hardware::run_fnlock(&client, action, json).await,
        Commands::Lightbar { action } => {
            commands::lightbar::run_lightbar(&client, action, json).await
        }
        Commands::Ec { action } => commands::ec::run_ec(&client, action, json).await,
        Commands::Mux { action } => commands::mux::run_mux(&client, action, json).await,
        Commands::Diagnostics => commands::diagnostics::run_diagnostics(&client, json).await,
        Commands::Devices { action } => commands::devices::run_devices(&client, action, json).await,
        Commands::Power { action } => commands::power::run_power(&client, action, json).await,
        Commands::Hotkeys { action } => commands::hotkeys::run_hotkeys(&client, action, json).await,
        Commands::Reset(args) => commands::lifecycle::run_reset(&client, args, json).await,
        Commands::Run(_)
        | Commands::Export(_)
        | Commands::Import(_)
        | Commands::Migrate(_)
        | Commands::Completions { .. }
        | Commands::Man
        | Commands::Version => unreachable!(),
    };

    result.err().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::run_cli_sync;

    #[test]
    fn run_cli_sync_handles_offline_commands_without_tokio_runtime() {
        assert_eq!(run_cli_sync(["ucc-cli", "--version"]), 0);
        assert_eq!(run_cli_sync(["ucc-cli", "version", "--json"]), 0);
        assert_eq!(run_cli_sync(["ucc-cli", "completions", "bash"]), 0);
        assert_eq!(run_cli_sync(["ucc-cli", "reset", "--json"]), 1);
    }
}
