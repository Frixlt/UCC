// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and integration tests for `migrate_v1_to_v2`.

use crate::migrate_v1_to_v2::{
    migrate_v1_json_to_v2, rollback_migration, run_auto_migration, MigrationError,
    MigrationOutcome, MigrationPaths,
};
use serde_json::json;
use std::fs;
use tempfile::tempdir;
use ucc_core::schema_v2::{ConfigV2, FanBinding, FanPresetId, PowerSlot, ProfileId};

fn sample_v1_17pt_fan_table() -> serde_json::Value {
    let pts: Vec<_> = (0..17)
        .map(|i| {
            json!({
                "temp": 30 + i * 4,
                "speed": ((i * 6).min(100))
            })
        })
        .collect();
    json!(pts)
}

fn sample_v1_20pt_wc_table() -> serde_json::Value {
    let pts: Vec<_> = (0..20)
        .map(|i| {
            json!({
                "temp": 30 + i * 3,
                "speed": (i * 5).min(100)
            })
        })
        .collect();
    json!(pts)
}

fn sample_v1_20pt_pump_table() -> serde_json::Value {
    let pts: Vec<_> = (0..20)
        .map(|i| {
            json!({
                "temp": 30 + i * 3,
                "speed": (i / 5).min(3)
            })
        })
        .collect();
    json!(pts)
}

fn minimal_v1_settings() -> serde_json::Value {
    json!({
        "schemaVersion": "1.2",
        "stateMap": {
            "power_ac": "__high_performance__",
            "power_type_c": "__office__",
            "power_bat": "__high_performance__",
            "power_wc": "__high_performance__"
        },
        "profiles": {
            "__quiet__": {
                "id": "__quiet__",
                "name": "Quiet",
                "description": "Quiet profile",
                "cpu": { "governor": "powersave", "epp": "power", "noTurbo": true },
                "fan": { "fanProfile": "quiet" }
            },
            "__office__": {
                "id": "__office__",
                "name": "Office",
                "description": "Office profile",
                "cpu": { "governor": "powersave", "epp": "balance_performance", "noTurbo": false },
                "fan": { "fanProfile": "balanced" }
            },
            "__high_performance__": {
                "id": "__high_performance__",
                "name": "High Performance",
                "description": "HP profile",
                "cpu": { "governor": "performance", "epp": "performance", "noTurbo": false },
                "fan": { "fanProfile": "performance" }
            }
        }
    })
}

#[test]
fn idempotent_v2_json_and_auto_migration() {
    let v2 = ConfigV2::default_v2();
    let v2_json = serde_json::to_string_pretty(&v2).expect("serialize v2");

    let out = migrate_v1_json_to_v2(&v2_json).expect("migrate v2 must be idempotent");
    assert_eq!(out.config, v2);
    assert_eq!(out.report.from_version, "2");
    assert_eq!(out.report.to_version, 2);

    let dir = tempdir().expect("tempdir");
    let settings_path = dir.path().join("settings");
    let log_path = dir.path().join("migration-1.3.log");
    fs::write(&settings_path, &v2_json).expect("write v2");

    let paths = MigrationPaths {
        settings_path,
        backup_dir: dir.path().to_path_buf(),
        log_path,
    };
    let outcome = run_auto_migration(&paths, false).expect("auto migrate v2");
    assert_eq!(outcome, MigrationOutcome::AlreadyV2);
}

#[test]
fn state_map_normalization_and_battery_default_autofix() {
    let raw = minimal_v1_settings().to_string();
    let out = migrate_v1_json_to_v2(&raw).expect("migrate");

    let sm = &out.config.power_routing.state_map;
    assert_eq!(
        sm.get(&PowerSlot::Ac),
        Some(&ProfileId::new("__high_performance__"))
    );
    assert_eq!(
        sm.get(&PowerSlot::TypeC),
        Some(&ProfileId::new("__office__"))
    );
    assert_eq!(
        sm.get(&PowerSlot::Battery),
        Some(&ProfileId::new("__quiet__"))
    );
    assert_eq!(
        sm.get(&PowerSlot::WaterCooler),
        Some(&ProfileId::new("__high_performance__"))
    );
    assert!(out.report.stats.battery_default_fixed);
    assert_eq!(out.report.stats.state_map_normalized, 4);
    assert!(out
        .report
        .resolved_conflicts
        .iter()
        .any(|c| c.contains("power_bat")));
}

#[test]
fn state_map_alias_keys_preserve_custom_battery_assignment() {
    let v1 = json!({
        "stateMap": {
            "ac": "__quiet__",
            "type_c": "__office__",
            "battery": "__high_performance__",
            "water_cooler": "__high_performance__"
        },
        "profiles": minimal_v1_settings()["profiles"].clone()
    });
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrate");
    // Because ac != High Performance, user customized stateMap; battery must be preserved.
    assert_eq!(
        out.config.power_routing.state_map.get(&PowerSlot::Battery),
        Some(&ProfileId::new("__high_performance__"))
    );
    assert!(!out.report.stats.battery_default_fixed);
}

#[test]
fn ec_curve_17_to_16_downsample_and_wc_curve_preserved() {
    let mut v1 = minimal_v1_settings();
    v1["profiles"]["custom_wc"] = json!({
        "id": "custom_wc",
        "name": "Custom WC",
        "fan": {
            "fanProfile": "nonexistent_inline",
            "sameSpeed": false,
            "autoControlWC": true,
            "tableCPU": sample_v1_17pt_fan_table(),
            "tableGPU": sample_v1_17pt_fan_table(),
            "tableWaterCoolerFan": sample_v1_20pt_wc_table(),
            "tablePump": sample_v1_20pt_pump_table()
        }
    });

    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrate");
    let prof = out
        .config
        .profiles
        .get(&ProfileId::new("custom_wc"))
        .expect("custom_wc profile");
    match &prof.fan {
        FanBinding::Inline(curves) => {
            assert_eq!(curves.cpu.len(), 16, "EC CPU curve must downsample to 16");
            assert_eq!(curves.gpu.len(), 16, "EC GPU curve must downsample to 16");
            assert_eq!(curves.cpu.points().first().unwrap().temp_c, 30);
            assert_eq!(curves.cpu.points().last().unwrap().temp_c, 94);
            assert_eq!(curves.cpu.points().last().unwrap().duty_pct, 96);

            let wc_fan = curves.wc_fan.as_ref().expect("wc_fan preserved");
            let wc_pump = curves.wc_pump.as_ref().expect("wc_pump preserved");
            assert_eq!(wc_fan.len(), 20, "WC fan curve must NOT be capped at 16");
            assert_eq!(wc_pump.len(), 20, "WC pump curve must NOT be capped at 16");
        }
        other => panic!("expected Inline fan binding, got {other:?}"),
    }
    assert_eq!(out.report.stats.curves_downsampled, 2);
    assert_eq!(out.report.stats.wc_curves_preserved, 2);
    assert_eq!(out.report.downsampled_curves.len(), 2);
}

#[test]
fn power_devices_cpu_conflict_logged_and_deduplicated() {
    let mut v1 = minimal_v1_settings();
    v1["powerDevices"] = json!({
        "cpu": {
            "governor": "powersave",
            "noTurbo": true,
            "aspm": "powersupersave"
        },
        "devices": [
            { "kind": "pci", "bdf": "0000:01:00.0", "enabled": true },
            { "kind": "wifi", "id": "wlan0", "enabled": false }
        ]
    });

    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrate");
    let hp = out
        .config
        .profiles
        .get(&ProfileId::new("__high_performance__"))
        .expect("HP profile");
    assert_eq!(hp.cpu.governor.as_deref(), Some("performance"));
    assert_eq!(hp.cpu.turbo_enabled, Some(true));

    assert!(out
        .report
        .resolved_conflicts
        .iter()
        .any(|c| c.contains("powerDevices.cpu.governor")));
    assert!(out
        .report
        .resolved_conflicts
        .iter()
        .any(|c| c.contains("powerDevices.cpu.noTurbo")));
    assert!(out
        .report
        .resolved_conflicts
        .iter()
        .any(|c| c.contains("powerDevices.cpu.aspm")));
    assert_eq!(out.report.stats.device_rules_migrated, 2);
}

#[test]
fn fan_profile_name_resolution_and_ambiguous_fail_closed() {
    let mut v1 = minimal_v1_settings();
    v1["customFanProfiles"] = json!({
        "preset_a": { "id": "preset_a", "name": "My Silent", "json": {} },
        "preset_b": { "id": "preset_b", "name": "My Silent", "json": {} }
    });
    v1["profiles"]["__quiet__"]["fan"]["fanProfile"] = json!("My Silent");

    let err = migrate_v1_json_to_v2(&v1.to_string()).expect_err("ambiguous name must fail closed");
    match err {
        MigrationError::AmbiguousFanPresetName {
            profile_id,
            name,
            candidates,
        } => {
            assert_eq!(profile_id, "__quiet__");
            assert_eq!(name, "My Silent");
            assert_eq!(candidates.len(), 2);
        }
        other => panic!("expected AmbiguousFanPresetName, got {other:?}"),
    }

    // Unique name resolves cleanly to FanPresetId.
    v1["customFanProfiles"] = json!({
        "preset_unique": { "id": "preset_unique", "name": "Unique Curve", "json": {} }
    });
    v1["profiles"]["__quiet__"]["fan"]["fanProfile"] = json!("Unique Curve");
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("unique name resolves");
    let quiet = out
        .config
        .profiles
        .get(&ProfileId::new("__quiet__"))
        .unwrap();
    assert_eq!(
        quiet.fan,
        FanBinding::Preset(FanPresetId::new("preset_unique"))
    );
}

#[test]
fn auto_migration_backup_log_dry_run_and_rollback() {
    let dir = tempdir().expect("tempdir");
    let settings_path = dir.path().join("settings");
    let backup_dir = dir.path().join("backups");
    let log_path = dir.path().join("logs").join("migration-1.3.log");
    fs::create_dir_all(&backup_dir).expect("mkdir backups");

    let original_v1 = serde_json::to_string_pretty(&minimal_v1_settings()).unwrap();
    fs::write(&settings_path, &original_v1).expect("write v1");

    let paths = MigrationPaths {
        settings_path: settings_path.clone(),
        backup_dir: backup_dir.clone(),
        log_path: log_path.clone(),
    };

    // Dry run must not write backup or alter settings.
    let dry = run_auto_migration(&paths, true).expect("dry run");
    assert!(matches!(dry, MigrationOutcome::DryRun(_)));
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), original_v1);
    assert!(!log_path.exists());

    // Real migration creates backup, writes v2, logs report.
    let (backup_path, report) = match run_auto_migration(&paths, false).expect("migrate") {
        MigrationOutcome::Migrated {
            backup_path,
            report,
        } => (backup_path, report),
        other => panic!("expected Migrated, got {other:?}"),
    };
    assert!(backup_path.exists());
    assert!(report.stats.battery_default_fixed);
    assert_eq!(fs::read_to_string(&backup_path).unwrap(), original_v1);
    assert!(log_path.exists());
    let log_text = fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("migrated"));

    // Second run is idempotent.
    assert_eq!(
        run_auto_migration(&paths, false).expect("second run"),
        MigrationOutcome::AlreadyV2
    );

    // Rollback restores original v1 settings verbatim.
    let restored = rollback_migration(&paths).expect("rollback");
    assert_eq!(restored, backup_path);
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), original_v1);
    assert!(fs::read_to_string(&log_path).unwrap().contains("rollback"));
}

#[test]
fn real_v1_2_default_ids_with_empty_profiles_normalize_and_autofix_battery() {
    let v1 = json!({
        "schemaVersion": "1.2",
        "stateMap": {
            "power_ac": "__ucc_default_performance__",
            "power_type_c": "__ucc_default_balanced__",
            "power_bat": "__ucc_default_performance__",
            "power_wc": "__ucc_default_performance__"
        },
        "profiles": {}
    });
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrate real v1.2 default IDs");
    let sm = &out.config.power_routing.state_map;
    assert_eq!(sm.get(&PowerSlot::Ac), Some(&ProfileId::new("performance")));
    assert_eq!(sm.get(&PowerSlot::TypeC), Some(&ProfileId::new("balanced")));
    assert_eq!(sm.get(&PowerSlot::Battery), Some(&ProfileId::new("quiet")));
    assert_eq!(
        sm.get(&PowerSlot::WaterCooler),
        Some(&ProfileId::new("performance"))
    );
    assert!(out.report.stats.battery_default_fixed);
    assert_eq!(out.report.stats.state_map_normalized, 4);
    assert!(
        out.report.warnings.is_empty(),
        "unexpected warnings: {:?}",
        out.report.warnings
    );
    assert!(out
        .report
        .resolved_conflicts
        .iter()
        .any(|c| c.contains("power_bat")));
}

#[test]
fn real_v1_2_legacy_dunder_ids_with_empty_profiles_normalize() {
    let v1 = json!({
        "schemaVersion": "1.2",
        "stateMap": {
            "power_ac": "__high_performance__",
            "power_type_c": "__office__",
            "power_bat": "__quiet__",
            "power_wc": "__high_performance__"
        },
        "profiles": {}
    });
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrate legacy dunder IDs");
    let sm = &out.config.power_routing.state_map;
    assert_eq!(sm.get(&PowerSlot::Ac), Some(&ProfileId::new("performance")));
    assert_eq!(sm.get(&PowerSlot::TypeC), Some(&ProfileId::new("balanced")));
    assert_eq!(sm.get(&PowerSlot::Battery), Some(&ProfileId::new("quiet")));
    assert_eq!(
        sm.get(&PowerSlot::WaterCooler),
        Some(&ProfileId::new("performance"))
    );
    assert!(!out.report.stats.battery_default_fixed);
    assert!(
        out.report.warnings.is_empty(),
        "unexpected warnings: {:?}",
        out.report.warnings
    );
}

#[test]
fn migration_hardening_missing_file_corrupt_v2_depth_and_warnings() {
    let dir = tempdir().expect("tempdir");
    let paths = MigrationPaths {
        settings_path: dir.path().join("does-not-exist"),
        backup_dir: dir.path().join("backups"),
        log_path: dir.path().join("migration.log"),
    };
    assert_eq!(
        run_auto_migration(&paths, false).expect("missing file skips cleanly"),
        MigrationOutcome::SkippedMissing
    );

    // Corrupted schema_version=2 must fail validation instead of returning AlreadyV2.
    let bad_v2 = json!({ "schema_version": 2, "profiles": {} });
    fs::write(&paths.settings_path, bad_v2.to_string()).expect("write bad v2");
    assert!(run_auto_migration(&paths, false).is_err());

    // Deeply nested JSON must be rejected before deserialization.
    let deep = format!("{}0{}", "[".repeat(32), "]".repeat(32));
    assert!(migrate_v1_json_to_v2(&deep).is_err());

    // Invalid maxTempC is rejected fail-closed; duplicate ProfileId emits an explicit warning.
    let mut bad_temp = minimal_v1_settings();
    bad_temp["profiles"]["bad_t"] = json!({
        "id": "bad_t",
        "name": "Bad Temp",
        "cpu": { "maxTempC": 150 },
        "fan": { "fanProfile": "quiet" }
    });
    assert!(migrate_v1_json_to_v2(&bad_temp.to_string()).is_err());

    let mut v1 = minimal_v1_settings();
    v1["profiles"]["dup_quiet"] = json!({
        "id": "__quiet__",
        "name": "Duplicate Quiet",
        "fan": { "fanProfile": "quiet" }
    });
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrate with warnings");
    assert!(out
        .report
        .warnings
        .iter()
        .any(|w| w.contains("duplicate profile id")));
}

#[test]
fn legacy_keyboard_brightness_raw_255_normalized_and_out_of_range_rejected() {
    let mut v1 = minimal_v1_settings();
    for (id, raw) in [
        ("__high_performance__", 107),
        ("__office__", 224),
        ("__quiet__", 255),
    ] {
        v1["profiles"][id]["keyboard"] = json!({ "useBrightness": true, "brightness": raw });
    }
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("legacy 0..=255 brightness migrates");
    for (id, raw, pct) in [
        ("__high_performance__", 107, 42u8),
        ("__office__", 224, 88u8),
        ("__quiet__", 255, 100u8),
    ] {
        assert_eq!(
            out.config.profiles[&ProfileId::new(id)]
                .keyboard
                .brightness_pct,
            Some(pct)
        );
        assert!(
            out.report.warnings.iter().any(|w| w.contains(id)
                && w.contains(&raw.to_string())
                && w.contains(&format!("{pct}%"))),
            "missing normalization warning for {id}: {:?}",
            out.report.warnings
        );
    }
    let mut in_range = minimal_v1_settings();
    in_range["profiles"]["__quiet__"]["keyboard"] =
        json!({ "useBrightness": true, "brightness": 100 });
    let ok = migrate_v1_json_to_v2(&in_range.to_string()).expect("100 stays valid");
    assert_eq!(
        ok.config.profiles[&ProfileId::new("__quiet__")]
            .keyboard
            .brightness_pct,
        Some(100)
    );
    assert!(!ok
        .report
        .warnings
        .iter()
        .any(|w| w.contains("keyboard.brightness")));
    for bad in [-1_i64, -100, 256, 1000] {
        let mut invalid = minimal_v1_settings();
        invalid["profiles"]["__quiet__"]["keyboard"] =
            json!({ "useBrightness": true, "brightness": bad });
        assert!(migrate_v1_json_to_v2(&invalid.to_string()).is_err());
    }
}

#[test]
fn dual_system_settings_path_prefers_extensionless_then_json_then_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let primary = dir.path().join("settings");
    let json_alt = dir.path().join("settings.json");
    assert_eq!(
        MigrationPaths::resolve_dual_settings_path(&primary, &json_alt),
        primary
    );
    std::fs::write(&json_alt, "{}").expect("write json_alt");
    assert_eq!(
        MigrationPaths::resolve_dual_settings_path(&primary, &json_alt),
        json_alt
    );
    std::fs::write(&primary, "{}").expect("write primary");
    assert_eq!(
        MigrationPaths::resolve_dual_settings_path(&primary, &json_alt),
        primary
    );
}

#[test]
fn stringified_custom_fan_profile_is_preserved_and_malformed_fails_closed() {
    let mut v1 = minimal_v1_settings();
    let curve_obj = json!({
        "sameSpeed": false,
        "tableCPU": [{"temp": 20, "speed": 10}, {"temp": 80, "speed": 85}, {"temp": 90, "speed": 100}],
        "tableGPU": [{"temp": 20, "speed": 15}, {"temp": 80, "speed": 80}, {"temp": 90, "speed": 100}]
    });
    v1["customFanProfiles"] = json!({
        "my-curve": {
            "id": "my-curve",
            "name": "My Curve",
            "json": curve_obj.to_string()
        }
    });
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("stringified fan profile migrates");
    let preset = &out.config.fan_presets[&ucc_core::schema_v2::FanPresetId::new("my-curve")];
    assert!(!preset.curves.sync_cpu_gpu);
    assert_eq!(preset.curves.cpu.points()[0].duty_pct, 10);
    assert_eq!(preset.curves.gpu.points()[0].duty_pct, 15);

    v1["customFanProfiles"]["my-curve"]["json"] = json!("{not valid json");
    assert!(migrate_v1_json_to_v2(&v1.to_string()).is_err());
}

#[test]
fn dropped_v1_fields_emit_warnings_and_charge_battery_maps_to_charging() {
    let mut v1 = minimal_v1_settings();
    v1["chargingPriority"] = json!("charge_battery");
    v1["chargeType"] = json!("stationary");
    v1["fahrenheit"] = json!(true);
    v1["profiles"]["__quiet__"]["odmPowerLimits"] = json!([25, 35]);
    v1["profiles"]["__quiet__"]["selectedKeyboardProfile"] = json!("custom-kb");
    let out = migrate_v1_json_to_v2(&v1.to_string()).expect("migrates with warnings");
    assert_eq!(
        out.config.charging.type_c_power_priority,
        Some(ucc_core::schema_v2::TypeCPowerPriority::Charging)
    );
    assert!(out.report.warnings.iter().any(|w| w.contains("chargeType")));
    assert!(out.report.warnings.iter().any(|w| w.contains("fahrenheit")));
    assert!(out
        .report
        .warnings
        .iter()
        .any(|w| w.contains("odm_power_limits")));
    assert!(out
        .report
        .warnings
        .iter()
        .any(|w| w.contains("selectedKeyboardProfile")));
}

#[test]
fn rollback_enforces_downgrade_guards_and_durable_revocation_floor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let settings_path = dir.path().join("settings.json");
    let log_path = dir.path().join("migration-1.3.log");
    let paths = MigrationPaths {
        settings_path: settings_path.clone(),
        backup_dir: dir.path().to_path_buf(),
        log_path,
    };
    let mut v1 = minimal_v1_settings();
    v1["revocationFloor"] = json!(2);
    std::fs::write(&settings_path, v1.to_string()).expect("write v1");
    run_auto_migration(&paths, false).expect("migrate v1->v2");

    let torn = crate::migration::MigrationGuardState::default();
    assert!(matches!(
        crate::migrate_v1_to_v2::rollback_migration_guarded(&paths, &torn),
        Err(MigrationError::DowngradeBlocked(_))
    ));

    let sidecar = dir.path().join(crate::migration::REVOCATION_FLOOR_FILENAME);
    std::fs::write(&sidecar, r#"{"revocationFloor": 5}"#).expect("write floor sidecar");
    assert!(matches!(
        crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths),
        Err(MigrationError::DowngradeBlocked(_))
    ));

    std::fs::write(&sidecar, r#"{"revocationFloor": 2}"#).expect("lower floor sidecar");
    let (restored, _) =
        crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths).expect("rollback ok");
    assert!(restored.exists());
}

#[test]
fn scale_kb_brightness_helper_handles_zero_and_custom_max() {
    assert_eq!(crate::legacy_kb::scale_kb_brightness_raw_to_pct(50, 0), 0);
    assert_eq!(
        crate::legacy_kb::scale_kb_brightness_raw_to_pct(50, 50),
        100
    );
    assert_eq!(crate::legacy_kb::scale_kb_brightness_raw_to_pct(25, 50), 50);
    assert_eq!(
        crate::legacy_kb::scale_kb_brightness_raw_to_pct(107, 255),
        42
    );
    assert_eq!(
        crate::legacy_kb::scale_kb_brightness_raw_to_pct(255, 255),
        100
    );
}

fn journal_record_line(tx_id: u64, op_id: u64, state: &str) -> String {
    json!({
        "schema_version": 1,
        "tx_id": tx_id,
        "checksum_fnv64": 0,
        "entry": {
            "op_id": op_id,
            "resource": "sysfs:cpu/governor",
            "expected_resource_rev": 0,
            "baseline_value": { "Bool": false },
            "target_value": { "Bool": true },
            "state": state
        }
    })
    .to_string()
}

#[test]
fn detect_torn_journal_parses_real_journal_record_lines() {
    let dir = tempdir().expect("tempdir");
    let settings_path = dir.path().join("settings");
    let paths = MigrationPaths {
        settings_path: settings_path.clone(),
        backup_dir: dir.path().to_path_buf(),
        log_path: dir.path().join("migration-1.3.log"),
    };
    let v1 = minimal_v1_settings();
    std::fs::write(&settings_path, v1.to_string()).expect("write v1");
    run_auto_migration(&paths, false).expect("migrate v1->v2");

    let journal_path = dir.path().join("tx_journal.json");

    // 1. Clean states -> NOT torn (rollback succeeds).
    for (idx, state) in [
        "ConfirmedApplied",
        "ConfirmedNotApplied",
        "Compensated",
        "Superseded",
        "NotStarted",
    ]
    .iter()
    .enumerate()
    {
        let line = journal_record_line((idx + 1) as u64, 1, state);
        std::fs::write(&journal_path, format!("{line}\n")).expect("write clean journal");
        let (restored, _) = crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths)
            .unwrap_or_else(|e| panic!("clean state {state} must allow rollback: {e}"));
        assert!(restored.exists());
        run_auto_migration(&paths, false).expect("re-migrate v1->v2");
    }

    // 2. Torn/unresolved states -> TORN (rollback blocked).
    for (idx, state) in [
        "Dispatched",
        "OutcomeUnknown",
        "CompensationPending",
        "CompensationUnknown",
        "CompensationFailed",
        "CompensationConflict",
    ]
    .iter()
    .enumerate()
    {
        let line = journal_record_line((idx + 10) as u64, 1, state);
        std::fs::write(&journal_path, format!("{line}\n")).expect("write torn journal");
        assert!(
            matches!(
                crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths),
                Err(MigrationError::DowngradeBlocked(_))
            ),
            "unresolved/torn state {state} must block rollback"
        );
    }

    // 3. Multi-op transaction where earlier op_id is torn (Dispatched) and later op_id is clean
    // (ConfirmedApplied) -> TORN.
    let mixed_torn = format!(
        "{}\n{}\n",
        journal_record_line(20, 1, "Dispatched"),
        journal_record_line(20, 2, "ConfirmedApplied")
    );
    std::fs::write(&journal_path, mixed_torn).expect("write mixed torn journal");
    assert!(
        matches!(
            crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths),
            Err(MigrationError::DowngradeBlocked(_))
        ),
        "later clean op_id must not mask earlier torn op_id in same tx_id"
    );

    // 4. Multi-op transaction where earlier op_id is Dispatched and later line for the SAME
    // (tx_id, op_id) transitions to ConfirmedApplied -> NOT torn.
    let resolved_same_op = format!(
        "{}\n{}\n",
        journal_record_line(21, 1, "Dispatched"),
        journal_record_line(21, 1, "ConfirmedApplied")
    );
    std::fs::write(&journal_path, resolved_same_op).expect("write resolved same-op journal");
    let (restored, _) = crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths)
        .expect("same (tx_id, op_id) transitioning to ConfirmedApplied must allow rollback");
    assert!(restored.exists());
    run_auto_migration(&paths, false).expect("re-migrate v1->v2");

    // 5. Unrecognized/lowercase state string -> TORN (fail-closed).
    let bad_state = journal_record_line(30, 1, "committed");
    std::fs::write(&journal_path, format!("{bad_state}\n")).expect("write invalid state journal");
    assert!(
        matches!(
            crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths),
            Err(MigrationError::DowngradeBlocked(_))
        ),
        "unrecognized non-PascalCase WriteState must fail closed"
    );

    // 6. Missing nested entry / entry.op_id / entry.state / malformed JSON -> TORN (fail-closed).
    for (label, content) in [
        (
            "flat_missing_entry",
            json!({ "tx_id": 40, "op_id": 1, "state": "ConfirmedApplied" }).to_string(),
        ),
        (
            "missing_entry_op_id",
            json!({ "schema_version": 1, "tx_id": 41, "entry": { "state": "ConfirmedApplied" } })
                .to_string(),
        ),
        (
            "missing_entry_state",
            json!({ "schema_version": 1, "tx_id": 42, "entry": { "op_id": 1 } }).to_string(),
        ),
        ("malformed_json", "{not valid json".to_string()),
    ] {
        std::fs::write(&journal_path, format!("{content}\n")).expect("write malformed journal");
        assert!(
            matches!(
                crate::migrate_v1_to_v2::rollback_migration_with_warnings(&paths),
                Err(MigrationError::DowngradeBlocked(_))
            ),
            "{label} must fail closed"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_backup_dir_with_revocation_floor_does_not_deadlock() {
    let dir = tempdir().expect("tempdir");
    let settings_dir = dir.path().join("settings_dir");
    std::fs::create_dir_all(&settings_dir).expect("mkdir settings_dir");
    let backup_link = dir.path().join("backup_link");
    std::os::unix::fs::symlink(&settings_dir, &backup_link).expect("symlink backup_dir");

    // 1. Canonical/inode check detects symlink alias as the same directory.
    assert!(crate::migrate_v1_to_v2::dirs_refer_to_same_dir(
        &settings_dir,
        &backup_link
    ));

    // 2. Non-normalized alias path (`settings_dir/.`) with revocationFloor must not self-deadlock.
    let settings_path = settings_dir.join("settings");
    let mut v1 = minimal_v1_settings();
    v1["revocationFloor"] = json!(3);
    std::fs::write(&settings_path, v1.to_string()).expect("write v1");

    let paths = MigrationPaths {
        settings_path,
        backup_dir: settings_dir.join("."),
        log_path: settings_dir.join("migration-1.3.log"),
    };
    let outcome =
        run_auto_migration(&paths, false).expect("non-normalized backup_dir must not deadlock");
    assert!(matches!(outcome, MigrationOutcome::Migrated { .. }));
    assert!(settings_dir
        .join(crate::migration::REVOCATION_FLOOR_FILENAME)
        .exists());
}
