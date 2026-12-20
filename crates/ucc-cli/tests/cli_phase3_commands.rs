// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 3 CLI parsing tests and end-to-end `migrate` test on a temporary directory.

#![forbid(unsafe_code)]

use clap::Parser;
use serde_json::Value;
use std::fs;
use tempfile::tempdir;
use ucc_cli::cli::{Cli, Commands};
use ucc_cli::commands::ec::{
    EcAction, EcToggleAction, FanSwitchAction, StorageDrainAction, TccAmdAction,
    TypeCPriorityAction,
};
use ucc_cli::commands::lightbar::{
    LightbarAction, LightbarBatteryAction, LightbarPowerLimitAction,
};
use ucc_cli::commands::mux::MuxAction;
use ucc_cli::run_cli_sync;

#[test]
fn parse_migrate_flags_and_conflicts() {
    let cli = Cli::try_parse_from([
        "ucc-cli",
        "migrate",
        "--auto",
        "--quiet",
        "--config",
        "/tmp/settings.json",
        "--log",
        "/tmp/mig.log",
    ])
    .expect("migrate --auto --quiet should parse");
    match cli.command {
        Some(Commands::Migrate(args)) => {
            assert!(args.auto);
            assert!(args.quiet);
            assert!(!args.dry_run);
            assert!(!args.rollback);
            assert_eq!(
                args.config.as_deref().and_then(|p| p.to_str()),
                Some("/tmp/settings.json")
            );
            assert_eq!(
                args.log.as_deref().and_then(|p| p.to_str()),
                Some("/tmp/mig.log")
            );
        }
        other => panic!("expected Migrate, got {other:?}"),
    }

    let dry = Cli::try_parse_from(["ucc-cli", "--json", "migrate", "--dry-run"])
        .expect("migrate --dry-run should parse");
    assert!(dry.json);
    assert!(matches!(
        dry.command,
        Some(Commands::Migrate(args)) if args.dry_run && !args.rollback
    ));

    assert!(Cli::try_parse_from(["ucc-cli", "migrate", "--rollback"]).is_ok());
    assert!(Cli::try_parse_from(["ucc-cli", "migrate", "--rollback", "--auto"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "migrate", "--rollback", "--dry-run"]).is_err());
}

#[test]
fn parse_ec_subcommands_and_bounds() {
    let cases: Vec<(&[&str], EcAction)> = vec![
        (&["ucc-cli", "ec", "status"], EcAction::Status),
        (&["ucc-cli", "ec", "diagnostics"], EcAction::Diagnostics),
        (&["ucc-cli", "ec", "cpu-load"], EcAction::CpuLoad),
        (
            &["ucc-cli", "ec", "win-key-lock", "get"],
            EcAction::WinKeyLock {
                action: EcToggleAction::Get,
            },
        ),
        (
            &["ucc-cli", "ec", "win-key-lock", "on"],
            EcAction::WinKeyLock {
                action: EcToggleAction::On,
            },
        ),
        (
            &["ucc-cli", "ec", "touchpad-lock", "off"],
            EcAction::TouchpadLock {
                action: EcToggleAction::Off,
            },
        ),
        (
            &["ucc-cli", "ec", "type-c-priority", "charging"],
            EcAction::TypeCPriority {
                action: TypeCPriorityAction::Charging,
            },
        ),
        (
            &["ucc-cli", "ec", "type-c-priority", "performance"],
            EcAction::TypeCPriority {
                action: TypeCPriorityAction::Performance,
            },
        ),
        (
            &["ucc-cli", "ec", "ac-auto-boot", "on"],
            EcAction::AcAutoBoot {
                action: EcToggleAction::On,
            },
        ),
        (
            &["ucc-cli", "ec", "storage-drain", "start", "120", "60"],
            EcAction::StorageDrain {
                action: StorageDrainAction::Start {
                    minutes: 120,
                    target_percent: 60,
                },
            },
        ),
        (
            &["ucc-cli", "ec", "storage-drain", "stop"],
            EcAction::StorageDrain {
                action: StorageDrainAction::Stop,
            },
        ),
        (
            &["ucc-cli", "ec", "fan-switch", "set", "on", "80"],
            EcAction::FanSwitch {
                action: FanSwitchAction::Set {
                    state: true,
                    percent: 80,
                },
            },
        ),
        (
            &["ucc-cli", "ec", "tcc-amd", "set", "95"],
            EcAction::TccAmd {
                action: TccAmdAction::Set { temp_c: 95 },
            },
        ),
        (&["ucc-cli", "ec", "turbo-0x1a"], EcAction::Turbo0x1a),
    ];

    for (args, expected) in cases {
        let parsed = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("failed {args:?}: {e}"));
        match parsed.command {
            Some(Commands::Ec { action }) => assert_eq!(action, expected, "args={args:?}"),
            other => panic!("expected Ec for {args:?}, got {other:?}"),
        }
    }

    assert!(Cli::try_parse_from(["ucc-cli", "ec", "storage-drain", "start", "0", "60"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "ec", "storage-drain", "start", "10", "101"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "ec", "fan-switch", "set", "on", "128"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "ec", "tcc-amd", "set", "79"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "ec", "tcc-amd", "set", "121"]).is_err());
}

#[test]
fn parse_mux_diagnostics_and_lightbar_extensions() {
    let mux_status = Cli::try_parse_from(["ucc-cli", "mux", "status"]).unwrap();
    assert!(matches!(
        mux_status.command,
        Some(Commands::Mux {
            action: MuxAction::Status
        })
    ));

    for mode in ["dynamic", "dgpu_only", "igpu_only", "mshybrid"] {
        let cli = Cli::try_parse_from(["ucc-cli", "mux", "set", mode]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Mux {
                action: MuxAction::Set { mode: m }
            }) if m == mode
        ));
    }
    assert!(Cli::try_parse_from(["ucc-cli", "mux", "set", "invalid_mode"]).is_err());

    let diag = Cli::try_parse_from(["ucc-cli", "--json", "diagnostics"]).unwrap();
    assert!(diag.json);
    assert!(matches!(diag.command, Some(Commands::Diagnostics)));

    let pl_get = Cli::try_parse_from(["ucc-cli", "lightbar", "power-limit", "get"]).unwrap();
    assert!(matches!(
        pl_get.command,
        Some(Commands::Lightbar {
            action: LightbarAction::PowerLimit {
                action: LightbarPowerLimitAction::Get
            }
        })
    ));
    let pl_set = Cli::try_parse_from(["ucc-cli", "lightbar", "power-limit", "set", "75"]).unwrap();
    assert!(matches!(
        pl_set.command,
        Some(Commands::Lightbar {
            action: LightbarAction::PowerLimit {
                action: LightbarPowerLimitAction::Set { percent: 75 }
            }
        })
    ));
    assert!(Cli::try_parse_from(["ucc-cli", "lightbar", "power-limit", "set", "9"]).is_err());
    assert!(Cli::try_parse_from(["ucc-cli", "lightbar", "power-limit", "set", "101"]).is_err());

    let bat_set =
        Cli::try_parse_from(["ucc-cli", "lightbar", "battery", "set", "10", "20", "200"]).unwrap();
    assert!(matches!(
        bat_set.command,
        Some(Commands::Lightbar {
            action: LightbarAction::Battery {
                action: LightbarBatteryAction::Set {
                    r: 10,
                    g: 20,
                    b: 200,
                    disabled: false,
                }
            }
        })
    ));
    assert!(
        Cli::try_parse_from(["ucc-cli", "lightbar", "battery", "set", "201", "0", "0"]).is_err()
    );
    let bat_json = Cli::try_parse_from([
        "ucc-cli",
        "lightbar",
        "battery",
        "set-json",
        r#"{"enabled":false}"#,
    ])
    .unwrap();
    assert!(matches!(
        bat_json.command,
        Some(Commands::Lightbar {
            action: LightbarAction::Battery {
                action: LightbarBatteryAction::SetJson { .. }
            }
        })
    ));
}

#[test]
fn migrate_end_to_end_dry_run_apply_idempotent_and_rollback() {
    let dir = tempdir().expect("create tempdir");
    let settings_path = dir.path().join("settings");
    let log_path = dir.path().join("migration-1.3.log");
    let settings_str = settings_path.to_str().unwrap();
    let log_str = log_path.to_str().unwrap();

    let v1_json = r#"{
  "schemaVersion": "1.2",
  "stateMap": {
    "power_ac": "__high_performance__",
    "power_bat": "__high_performance__",
    "power_type_c": "__office__"
  },
  "profiles": {
    "__high_performance__": {
      "id": "__high_performance__",
      "name": "High Performance",
      "cpu": {
        "governor": "performance",
        "energyPerformancePreference": "performance",
        "noTurbo": false
      },
      "display": { "useBrightness": false, "brightness": 100, "useRefRate": false, "refreshRate": 60 },
      "keyboard": { "useBrightness": false },
      "webcam": { "useStatus": false, "status": true }
    },
    "__office__": {
      "id": "__office__",
      "name": "Office",
      "cpu": {
        "governor": "powersave",
        "energyPerformancePreference": "balance_performance",
        "noTurbo": false
      },
      "display": { "useBrightness": false, "brightness": 80, "useRefRate": false, "refreshRate": 60 },
      "keyboard": { "useBrightness": false },
      "webcam": { "useStatus": false, "status": true }
    },
    "__quiet__": {
      "id": "__quiet__",
      "name": "Quiet",
      "cpu": {
        "governor": "powersave",
        "energyPerformancePreference": "power",
        "noTurbo": true
      },
      "display": { "useBrightness": false, "brightness": 50, "useRefRate": false, "refreshRate": 60 },
      "keyboard": { "useBrightness": false },
      "webcam": { "useStatus": false, "status": true }
    }
  }
}"#;
    fs::write(&settings_path, v1_json).expect("write v1 settings");

    // 1. Dry-run leaves settings untouched and creates no backup/log.
    let code = run_cli_sync([
        "ucc-cli",
        "--json",
        "migrate",
        "--dry-run",
        "--config",
        settings_str,
        "--log",
        log_str,
    ]);
    assert_eq!(code, 0, "dry-run failed");
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), v1_json);
    assert!(!log_path.exists());

    // 2. Real migration writes schema v2, backup, and log.
    let code = run_cli_sync([
        "ucc-cli",
        "migrate",
        "--auto",
        "--config",
        settings_str,
        "--log",
        log_str,
    ]);
    assert_eq!(code, 0, "auto migration failed");
    let v2: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).expect("valid v2 JSON");
    assert_eq!(v2.get("schema_version").and_then(Value::as_u64), Some(2));
    assert!(log_path.exists());
    let has_backup = fs::read_dir(dir.path()).unwrap().any(|e| {
        e.ok().is_some_and(|d| {
            d.file_name()
                .to_string_lossy()
                .starts_with("settings.v1.backup-")
        })
    });
    assert!(has_backup, "expected backup snapshot in tempdir");

    // 3. Running again with --auto --quiet is an idempotent no-op.
    let code = run_cli_sync([
        "ucc-cli",
        "migrate",
        "--auto",
        "--quiet",
        "--config",
        settings_str,
        "--log",
        log_str,
    ]);
    assert_eq!(code, 0, "idempotent second migration failed");

    // 4. Rollback restores the original v1.2 settings.
    let code = run_cli_sync([
        "ucc-cli",
        "--json",
        "migrate",
        "--rollback",
        "--config",
        settings_str,
        "--log",
        log_str,
    ]);
    assert_eq!(code, 0, "rollback failed");
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), v1_json);
}
