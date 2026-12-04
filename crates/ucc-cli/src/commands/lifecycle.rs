// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 3 (`M16.CLI`) lifecycle commands:
//! - `ucc-cli run` (Steam `%command%` wrapper with profile activation and restore on exit)
//! - `ucc-cli export` / `ucc-cli import` (Linux & Windows 11 portable configuration bundles)
//! - `ucc-cli reset --safe` (revert manual fan curves and switch to canonical safe/balanced profile)

use crate::cli::{ExportArgs, ExportPlatformArg, ImportArgs, ResetArgs, RunArgs};
use crate::client::CliClient;
use crate::format::{err_json, print_json, write_stdout_line};
use crate::outln;
use serde_json::{json, Value};
use std::path::PathBuf;
use ucc_config::{
    downgrade_settings_v1_2_to_v1_0, upgrade_settings_v1_0_to_v1_2, ConfigManager,
    ConfigSchemaVersion, MigrationGuardState, UccSettings, PROFILE_ID_OFFICE,
};

/// Bundle format tag for portable Linux/Windows 11 configuration export & import.
pub const PORTABLE_BUNDLE_FORMAT: &str = "ucc-portable-bundle";

fn current_platform_label() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

fn resolve_target_platform(arg: ExportPlatformArg) -> &'static str {
    match arg {
        ExportPlatformArg::Auto => current_platform_label(),
        ExportPlatformArg::Linux => "linux",
        ExportPlatformArg::Windows => "windows",
    }
}

fn resolve_config_manager(custom_path: Option<&PathBuf>) -> ConfigManager {
    match custom_path {
        Some(path) => ConfigManager::with_custom_path(path.clone()),
        None => ConfigManager::new(),
    }
}

/// Executes `ucc-cli export` without requiring a live D-Bus connection.
pub fn run_export(args: &ExportArgs, json_mode: bool) -> Result<(), i32> {
    let mgr = resolve_config_manager(args.config.as_ref());
    let settings = match mgr.load() {
        Ok(s) => s,
        Err(err) => {
            return Err(err_json(
                &format!("Failed to load configuration for export: {err}"),
                json_mode,
                1,
            ));
        }
    };

    let target_schema = match ConfigSchemaVersion::parse(&args.schema) {
        Ok(v) => v,
        Err(err) => {
            return Err(err_json(&err.to_string(), json_mode, 1));
        }
    };

    let normalized = match target_schema {
        ConfigSchemaVersion::V1_2 => match upgrade_settings_v1_0_to_v1_2(&settings) {
            Ok((upgraded, _)) => upgraded,
            Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
        },
        ConfigSchemaVersion::V1_0 => {
            match downgrade_settings_v1_2_to_v1_0(&settings, &MigrationGuardState::clean(0)) {
                Ok((downgraded, _)) => downgraded,
                Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
            }
        }
    };

    let source_platform = resolve_target_platform(args.platform);
    let settings_val = match serde_json::to_value(&normalized) {
        Ok(v) => v,
        Err(err) => {
            return Err(err_json(
                &format!("Failed to encode settings for export: {err}"),
                json_mode,
                1,
            ));
        }
    };
    let bundle = json!({
        "format": PORTABLE_BUNDLE_FORMAT,
        "schemaVersion": target_schema.as_str(),
        "sourcePlatform": source_platform,
        "settings": settings_val,
    });

    let serialized = match serde_json::to_string_pretty(&bundle) {
        Ok(s) => s,
        Err(err) => {
            return Err(err_json(
                &format!("Failed to serialize export bundle: {err}"),
                json_mode,
                1,
            ));
        }
    };

    if let Some(output_path) = &args.output {
        if let Err(err) = std::fs::write(output_path, format!("{serialized}\n")) {
            return Err(err_json(
                &format!(
                    "Failed to write export bundle to '{}': {err}",
                    output_path.display()
                ),
                json_mode,
                1,
            ));
        }
        if json_mode {
            print_json(&json!({
                "ok": true,
                "output": output_path.display().to_string(),
                "schemaVersion": target_schema.as_str(),
                "sourcePlatform": source_platform,
            }))
        } else {
            outln!(
                "Exported {} configuration (schema v{}) to {}",
                source_platform,
                target_schema.as_str(),
                output_path.display()
            )
        }
    } else {
        write_stdout_line(&serialized)
    }
}

/// Executes `ucc-cli import` without requiring a live D-Bus connection.
pub fn run_import(args: &ImportArgs, json_mode: bool) -> Result<(), i32> {
    let raw = match std::fs::read_to_string(&args.input) {
        Ok(s) => s,
        Err(err) => {
            return Err(err_json(
                &format!(
                    "Failed to read import file '{}': {err}",
                    args.input.display()
                ),
                json_mode,
                1,
            ));
        }
    };

    let parsed_val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return Err(err_json(
                &format!("Invalid JSON in import file: {err}"),
                json_mode,
                1,
            ));
        }
    };

    let (source_platform, imported_settings) =
        if parsed_val.get("format").and_then(Value::as_str) == Some(PORTABLE_BUNDLE_FORMAT) {
            if let Some(schema_str) = parsed_val.get("schemaVersion").and_then(Value::as_str) {
                if let Err(err) = ConfigSchemaVersion::parse(schema_str) {
                    return Err(err_json(&err.to_string(), json_mode, 1));
                }
            }
            let platform = parsed_val
                .get("sourcePlatform")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let Some(settings_val) = parsed_val.get("settings").cloned() else {
                return Err(err_json(
                    "Portable configuration bundle is missing required 'settings' object",
                    json_mode,
                    1,
                ));
            };
            let settings: UccSettings = match serde_json::from_value(settings_val) {
                Ok(s) => s,
                Err(err) => {
                    return Err(err_json(
                        &format!("Invalid settings inside portable bundle: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };
            (platform, settings)
        } else {
            let settings: UccSettings = match serde_json::from_value(parsed_val) {
                Ok(s) => s,
                Err(err) => {
                    return Err(err_json(
                        &format!("Invalid UCC settings JSON: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };
            ("raw".to_string(), settings)
        };

    let final_settings = if args.downgrade_to_v1_0 {
        match downgrade_settings_v1_2_to_v1_0(&imported_settings, &MigrationGuardState::clean(0)) {
            Ok((s, _)) => s,
            Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
        }
    } else {
        match upgrade_settings_v1_0_to_v1_2(&imported_settings) {
            Ok((s, _)) => s,
            Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
        }
    };

    let target_schema = if args.downgrade_to_v1_0 { "1.0" } else { "1.2" };

    if !args.dry_run {
        let mgr = resolve_config_manager(args.config.as_ref());
        if let Err(err) = mgr.save(&final_settings) {
            return Err(err_json(
                &format!("Failed to save imported configuration: {err}"),
                json_mode,
                1,
            ));
        }
    }

    if json_mode {
        print_json(&json!({
            "ok": true,
            "dryRun": args.dry_run,
            "sourcePlatform": source_platform,
            "targetPlatform": current_platform_label(),
            "schemaVersion": target_schema,
        }))
    } else if args.dry_run {
        outln!(
            "Validated {} bundle for {} (schema v{}, dry-run: no changes written)",
            source_platform,
            current_platform_label(),
            target_schema
        )
    } else {
        outln!(
            "Imported {} configuration into {} (schema v{})",
            source_platform,
            current_platform_label(),
            target_schema
        )
    }
}

/// Executes `ucc-cli run` (Steam `%command%` launcher wrapper).
///
/// When `--profile <ID>` is provided, activates that profile before launching the child command
/// and restores the previously active profile when the child exits, propagating its exit code.
pub async fn run_wrapped_command(args: &RunArgs, json_mode: bool) -> i32 {
    if args.command.is_empty() {
        return err_json(
            "No command provided to 'ucc-cli run' (usage: ucc-cli run [--profile <ID>] -- <CMD> [ARGS...])",
            json_mode,
            1,
        );
    }

    let mut active_client: Option<CliClient> = None;
    let mut previous_profile_id: Option<String> = None;

    if let Some(target_profile) = args.profile.as_deref() {
        let client = match CliClient::connect_with_json(json_mode).await {
            Ok(c) => c,
            Err(code) => return code,
        };
        if let Some(val) = client.get_active_profile_json().await {
            if let Some(id) = val.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    previous_profile_id = Some(id.to_string());
                }
            }
        }
        if let Err(code) = client
            .run_write_rpc(client.proxy().set_active_profile(target_profile), json_mode)
            .await
        {
            return code;
        }
        active_client = Some(client);
    }

    let status = std::process::Command::new(&args.command[0])
        .args(&args.command[1..])
        .status();

    if let (Some(client), Some(prev_id)) = (active_client.as_ref(), previous_profile_id.as_deref())
    {
        let _ = client.proxy().set_active_profile(prev_id).await;
    }

    match status {
        Ok(exit) => exit.code().unwrap_or(1),
        Err(err) => err_json(
            &format!("Failed to spawn '{}': {err}", args.command[0]),
            json_mode,
            127,
        ),
    }
}

/// Executes `ucc-cli reset --safe`: reverts manual fan overrides and restores the canonical
/// safe/balanced profile (`__ucc_default_office__`).
pub async fn run_reset(client: &CliClient, args: &ResetArgs, json_mode: bool) -> Result<(), i32> {
    if !args.safe {
        return Err(err_json(
            "Pass --safe to confirm reverting manual fan overrides and restoring the balanced safe profile",
            json_mode,
            1,
        ));
    }

    client.ensure_writable(json_mode)?;

    client
        .run_write_rpc(client.proxy().revert_fan_profiles(), json_mode)
        .await?;

    client
        .run_write_rpc(
            client.proxy().set_active_profile(PROFILE_ID_OFFICE),
            json_mode,
        )
        .await?;

    if json_mode {
        print_json(&json!({
            "ok": true,
            "mode": "safe",
            "fanProfilesReverted": true,
            "activeProfileId": PROFILE_ID_OFFICE,
        }))
    } else {
        outln!(
            "Safe reset complete: manual fan overrides reverted and profile '{}' activated.",
            PROFILE_ID_OFFICE
        )
    }
}
