// SPDX-License-Identifier: GPL-3.0-or-later
//! Schema v1.2 -> v2.0 configuration migration command (`ucc-cli migrate`).

use crate::format::{err_json, print_json};
use crate::outln;
use clap::Args;
use serde_json::json;
use std::path::PathBuf;
use ucc_config::migrate_v1_to_v2::{
    rollback_migration, run_auto_migration, MigrationOutcome, MigrationPaths,
};

#[derive(Args, Debug, Clone)]
pub struct MigrateArgs {
    /// Run automatic v1.2 -> v2.0 migration (idempotent if already v2)
    #[arg(long = "auto")]
    pub auto: bool,

    /// Suppress non-error informational output (for systemd ExecStartPre)
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Validate and report planned migration without writing files
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Restore the latest settings.v1.backup-*.json snapshot
    #[arg(long = "rollback", conflicts_with_all = ["auto", "dry_run"])]
    pub rollback: bool,

    /// Optional explicit settings file path (defaults to /etc/ucc/settings)
    #[arg(long = "config", value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Optional explicit migration log path (defaults to /var/lib/ucc/migration-1.3.log)
    #[arg(long = "log", value_name = "PATH")]
    pub log: Option<PathBuf>,
}

/// Build `MigrationPaths` from CLI overrides, deriving backup_dir from `--config` when given.
pub fn resolve_migration_paths(args: &MigrateArgs) -> MigrationPaths {
    let mut paths = MigrationPaths::default_system();
    if let Some(cfg) = &args.config {
        paths.settings_path = cfg.clone();
        let dir = cfg
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        paths.backup_dir = dir.clone();
        if args.log.is_none() {
            paths.log_path = dir.join("migration-1.3.log");
        }
    }
    if let Some(log) = &args.log {
        paths.log_path = log.clone();
    }
    paths
}

pub fn run_migrate(args: &MigrateArgs, json_mode: bool) -> Result<(), i32> {
    let paths = resolve_migration_paths(args);

    if args.rollback {
        let restored = rollback_migration(&paths)
            .map_err(|err| err_json(&format!("Migration rollback failed: {err}"), json_mode, 1))?;
        if json_mode {
            return print_json(&json!({
                "ok": true,
                "status": "rolled_back",
                "restored_from": restored.display().to_string(),
                "settings_path": paths.settings_path.display().to_string(),
            }));
        }
        if !args.quiet {
            outln!(
                "Rolled back {} from {}",
                paths.settings_path.display(),
                restored.display()
            )?;
        }
        return Ok(());
    }

    if args.auto
        && matches!(
            std::fs::symlink_metadata(&paths.settings_path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        )
    {
        if json_mode {
            return print_json(&json!({
                "ok": true,
                "status": "skipped_missing",
                "settings_path": paths.settings_path.display().to_string(),
            }));
        }
        if !args.quiet {
            outln!(
                "No settings file at {}; skipping migration",
                paths.settings_path.display()
            )?;
        }
        return Ok(());
    }

    let dry_run = args.dry_run;
    let outcome = run_auto_migration(&paths, dry_run)
        .map_err(|err| err_json(&format!("Migration failed: {err}"), json_mode, 1))?;

    match outcome {
        MigrationOutcome::AlreadyV2 => {
            if json_mode {
                return print_json(&json!({
                    "ok": true,
                    "status": "already_v2",
                    "settings_path": paths.settings_path.display().to_string(),
                }));
            }
            if !args.quiet {
                outln!(
                    "Settings at {} are already schema v2",
                    paths.settings_path.display()
                )?;
            }
            Ok(())
        }
        MigrationOutcome::DryRun(report) => {
            if json_mode {
                return print_json(&json!({
                    "ok": true,
                    "status": "dry_run",
                    "settings_path": paths.settings_path.display().to_string(),
                    "report": report,
                }));
            }
            if !args.quiet {
                outln!(
                    "Dry-run migration valid for {} ({} -> v{}): {} profiles, {} fan presets, {} device rules, {} warnings",
                    paths.settings_path.display(),
                    report.from_version,
                    report.to_version,
                    report.stats.profiles_migrated,
                    report.stats.fan_presets_migrated,
                    report.stats.device_rules_migrated,
                    report.warnings.len(),
                )?;
            }
            Ok(())
        }
        MigrationOutcome::Migrated {
            backup_path,
            report,
        } => {
            if json_mode {
                return print_json(&json!({
                    "ok": true,
                    "status": "migrated",
                    "settings_path": paths.settings_path.display().to_string(),
                    "backup_path": backup_path.display().to_string(),
                    "report": report,
                }));
            }
            if !args.quiet {
                outln!(
                    "Migrated {} ({} -> v{}), backup saved to {}",
                    paths.settings_path.display(),
                    report.from_version,
                    report.to_version,
                    backup_path.display(),
                )?;
            }
            Ok(())
        }
        MigrationOutcome::SkippedMissing => {
            if json_mode {
                return print_json(&json!({
                    "ok": true,
                    "status": "skipped_missing",
                    "settings_path": paths.settings_path.display().to_string(),
                }));
            }
            if !args.quiet {
                outln!(
                    "Settings file {} does not exist yet (fresh install); skipping migration.",
                    paths.settings_path.display()
                )?;
            }
            Ok(())
        }
    }
}
