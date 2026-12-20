// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::{json, Value};
use std::fs;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use ucc_config::write_atomic;
use ucc_config::{
    cleanup_temp_files, default_high_performance_profile, default_max_energy_save_profile,
    default_office_profile, default_quiet_profile, ConfigManager, UccSettings,
};

mod common;

fn unique_temp_dir(prefix: &str) -> tempfile::TempDir {
    common::temp_dir_with_prefix(&format!("audit_cfg_{prefix}"))
}

#[cfg(unix)]
#[test]
fn t_sec_03_write_atomic_over_symlink_preserves_target_mode_and_never_sets_0777() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let _dir_guard = unique_temp_dir("symlink");

    let dir = _dir_guard.path();
    let real_target = dir.join("real-settings.json");
    let link_path = dir.join("settings.json");

    fs::write(&real_target, "{}\n").unwrap();
    fs::set_permissions(&real_target, fs::Permissions::from_mode(0o600)).unwrap();
    // Use an in-directory relative symlink; write_atomic intentionally rejects targets containing '/'.
    symlink("real-settings.json", &link_path).unwrap();

    let payload = serde_json::to_string_pretty(&ucc_config::create_default_settings()).unwrap();
    write_atomic(&link_path, payload.as_bytes()).expect("write_atomic over symlink");

    let link_meta = fs::symlink_metadata(&link_path).unwrap();
    assert!(
        link_meta.file_type().is_symlink(),
        "atomic save through symlink must write to resolved target rather than clobbering symlink"
    );

    let target_mode = fs::metadata(&link_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        target_mode, 0o600,
        "write_atomic leaked symlink 0o777 permissions onto config file (mode={target_mode:#o})"
    );

    let bak_path = dir.join("real-settings.json.bak");
    if bak_path.exists() {
        let bak_mode = fs::symlink_metadata(&bak_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(bak_mode, 0o600, "backup mode was {bak_mode:#o}");
    }
}

#[test]
fn t_cfg_01_settings_roundtrip_preserves_cpp_profile_charging_and_ctgp() {
    let _dir_guard = unique_temp_dir("cpp_charging");

    let dir = _dir_guard.path();
    let path = dir.join("settings.json");

    let mut base = serde_json::to_value(ucc_config::create_default_settings()).unwrap();
    base["profiles"]["custom-charge"] = json!({
        "id": "custom-charge",
        "name": "Custom Charge",
        "display": { "brightness": 70, "useBrightness": true, "refreshRate": 60, "useRefRate": false },
        "cpu": { "governor": "powersave", "energyPerformancePreference": "balance_power" },
        "webcam": { "status": true, "useStatus": false },
        "fan": { "fanProfile": "fan-quiet", "useControl": true },
        "odmProfile": { "name": "balanced" },
        "odmPowerLimits": { "tdpValues": [45, 70, 95] },
        "chargingProfile": "stationary",
        "chargingPriority": "charge_battery",
        "chargeType": "Custom",
        "chargeStartThreshold": 50,
        "chargeEndThreshold": 80,
        "nvidiaCTGPOffset": 25
    });

    fs::write(&path, serde_json::to_string_pretty(&base).unwrap()).unwrap();

    let loaded = ConfigManager::load_from_path(&path).expect("load settings with C++ charging");
    ConfigManager::with_custom_path(&path)
        .save(&loaded)
        .expect("resave settings");

    let raw_after: Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).expect("parse resaved json");
    let saved_prof = &raw_after["profiles"]["custom-charge"];

    assert_eq!(saved_prof["chargingProfile"], "stationary");
    assert_eq!(saved_prof["chargingPriority"], "charge_battery");
    assert_eq!(saved_prof["chargeType"], "Custom");
    assert_eq!(saved_prof["chargeStartThreshold"], 50);
    assert_eq!(saved_prof["chargeEndThreshold"], 80);
    assert_eq!(saved_prof["nvidiaCTGPOffset"], 25);
}

#[test]
fn t_cfg_03_load_quarantines_single_legacy_invalid_profile_without_rejecting_file() {
    let _dir_guard = unique_temp_dir("legacy_partial");

    let dir = _dir_guard.path();
    let path = dir.join("settings.json");

    let mut base = serde_json::to_value(ucc_config::create_default_settings()).unwrap();
    base["profiles"]["good-user"] = json!({
        "id": "good-user",
        "name": "Good User",
        "cpu": { "governor": "powersave" },
        "fan": { "useControl": true },
        "odmPowerLimits": { "tdpValues": [45, 70, 95] }
    });
    base["stateMap"]["power_ac"] = json!("good-user");
    // Inactive legacy profile with non-monotonic TDP and equal adjacent fan curve temps
    base["profiles"]["old-legacy-bad"] = json!({
        "id": "old-legacy-bad",
        "name": "Legacy Quirky",
        "cpu": { "onlineCores": 0, "governor": "powersave" },
        "fan": {
            "useControl": true,
            "tableCPU": [{"temp": 50, "speed": 30}, {"temp": 50, "speed": 40}],
            "tableGPU": []
        },
        "odmPowerLimits": { "tdpValues": [80, 60] }
    });

    fs::write(&path, serde_json::to_string_pretty(&base).unwrap()).unwrap();

    let loaded = ConfigManager::load_from_path(&path)
        .expect("one quirky legacy profile must not reject the entire settings file");
    assert!(loaded.profiles.contains_key("good-user"));
    assert_eq!(
        loaded.state_map.get("power_ac").map(String::as_str),
        Some("good-user")
    );
}

#[test]
fn t_cfg_04_defaults_match_cpp_fan_ids_and_water_cooler_defaults() {
    let energy = default_max_energy_save_profile();
    let quiet = default_quiet_profile();
    let office = default_office_profile();
    let perf = default_high_performance_profile();

    assert_eq!(energy.fan.fan_profile, "fan-silent");
    assert_eq!(quiet.fan.fan_profile, "fan-silent");
    assert_eq!(office.fan.fan_profile, "fan-quiet");
    assert_eq!(perf.fan.fan_profile, "fan-balanced");

    assert!(
        !perf.fan.enable_water_cooler,
        "High Performance built-in must not force BLE water cooler scanning by default"
    );
    assert!(
        perf.fan.auto_control_wc,
        "High Performance built-in must default auto_control_wc to true"
    );
    assert_eq!(perf.fan.manual_fan_speed, None);
    assert!(!energy.cpu.no_turbo);
}

#[test]
fn t_cfg_05_get_profile_does_not_shadow_deleted_custom_profile_via_substring() {
    let settings: UccSettings = ucc_config::create_default_settings();
    assert!(settings.get_profile("My Gaming Performance").is_none());
    assert!(settings.get_profile("Quiet Night Mode").is_none());
    assert!(settings.get_profile("Office Travel Profile").is_none());
}

#[test]
fn t_cfg_06_cleanup_temp_files_removes_restore_temp_orphans() {
    let _dir_guard = unique_temp_dir("cleanup_restore");

    let dir = _dir_guard.path();
    let orphan = dir.join(".settings.json.tmp_restore.999999901.5678");
    fs::write(&orphan, "stale").unwrap();
    #[cfg(not(unix))]
    {
        let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        fs::OpenOptions::new()
            .write(true)
            .open(&orphan)
            .unwrap()
            .set_modified(stale)
            .unwrap();
    }

    let _ = cleanup_temp_files(dir);

    assert!(
        !orphan.exists(),
        "cleanup_temp_files left .tmp_restore. orphan behind"
    );
}

#[cfg(unix)]
#[test]
fn t_sec_02_resolve_read_path_checks_euid_before_user_config() {
    const CHILD_ENV: &str = "UCC_TEST_SEC02_XDG_CHILD";

    if std::env::var_os(CHILD_ENV).is_none() {
        let _dir_guard = unique_temp_dir("resolve_read_euid");

        let dir = _dir_guard.path();
        let user_settings = dir.join("ucc").join("settings");
        fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
        fs::write(&user_settings, "{}\n").unwrap();

        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "t_sec_02_resolve_read_path_checks_euid_before_user_config",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .env("XDG_CONFIG_HOME", dir);
        let out = run_output_with_timeout(&mut cmd, std::time::Duration::from_secs(15)).unwrap();

        assert!(
            out.status.success(),
            "subprocess XDG_CONFIG_HOME test failed: {out:?}"
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "subprocess XDG_CONFIG_HOME test did not execute expected test: {out:?}"
        );
        return;
    }

    let dir = PathBuf::from(
        std::env::var_os("XDG_CONFIG_HOME")
            .expect("XDG_CONFIG_HOME must be set in child subprocess"),
    );
    let user_settings = dir.join("ucc").join("settings");

    let mgr = ConfigManager::new();
    let non_root_path = mgr.resolve_read_path_for_euid(1000);
    assert_eq!(
        non_root_path.as_deref(),
        Some(user_settings.as_path()),
        "non-root euid (1000) must resolve to the user config file"
    );

    let root_path = mgr.resolve_read_path_for_euid(0);
    assert_ne!(
        root_path.as_deref(),
        Some(user_settings.as_path()),
        "root euid (0) must never resolve to an unprivileged user's config file"
    );
}

#[cfg(unix)]
#[test]
fn t_sec_08_dangling_symlink_parent_and_target_return_permission_denied() {
    use std::os::unix::fs::symlink;
    use ucc_config::{write_atomic, ConfigError, ConfigManager};

    let _dir_guard = unique_temp_dir("dangling_symlink");
    let dir = _dir_guard.path();

    // 1. Dangling symlink parent in write_atomic must return PermissionDenied (not Io(AlreadyExists)).
    let dangling_parent = dir.join("dangling_parent");
    symlink(dir.join("nonexistent_dir"), &dangling_parent).unwrap();
    let write_err = write_atomic(dangling_parent.join("settings.json"), b"{}")
        .expect_err("write_atomic must reject dangling symlink parent");
    assert!(
        matches!(write_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for dangling symlink parent, got {write_err:?}"
    );

    // 2. Dangling symlink target in ConfigManager::load must return PermissionDenied (not default settings).
    let dangling_target = dir.join("dangling_settings.json");
    symlink(dir.join("nonexistent_settings.json"), &dangling_target).unwrap();
    let mgr = ConfigManager::with_custom_path(&dangling_target);
    assert_eq!(
        mgr.resolve_read_path().as_deref(),
        Some(dangling_target.as_path()),
        "resolve_read_path must detect dangling symlink entry"
    );
    let load_err = mgr
        .load()
        .expect_err("ConfigManager::load must reject dangling symlink target");
    assert!(
        matches!(load_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for dangling symlink target, got {load_err:?}"
    );
}

#[cfg(unix)]
#[test]
fn rca_ssot_symlink_rejection_across_persistence_and_import() {
    use std::os::unix::fs::symlink;
    use ucc_config::{
        read_tcc_fan_presets, write_offline_import_bundle, ConfigError, OfflineImportOutput,
    };

    let _dir_guard = unique_temp_dir("rca_ssot_symlink");

    let dir = _dir_guard.path();
    let real_dir = dir.join("real_dir");
    fs::create_dir_all(&real_dir).unwrap();

    let symlink_dir = dir.join("symlink_dir");
    symlink(&real_dir, &symlink_dir).unwrap();

    let settings = ucc_config::create_default_settings();
    let settings_json = serde_json::to_string_pretty(&settings).unwrap();

    let real_config = real_dir.join("settings.json");
    fs::write(&real_config, &settings_json).unwrap();
    let symlink_config = dir.join("settings_link.json");
    symlink(&real_config, &symlink_config).unwrap();

    let real_archive = real_dir.join("app.asar");
    fs::write(&real_archive, b"dummy-asar-bytes").unwrap();
    let symlink_archive = dir.join("archive_link.asar");
    symlink(&real_archive, &symlink_archive).unwrap();

    let real_bundle_target = real_dir.join("bundle_target");
    fs::create_dir_all(&real_bundle_target).unwrap();
    let symlink_bundle = dir.join("bundle_link");
    symlink(&real_bundle_target, &symlink_bundle).unwrap();

    let import_output = OfflineImportOutput {
        settings: serde_json::to_value(&settings).unwrap(),
        report: json!({}),
        pending: json!({}),
    };
    let prefs = json!({});

    // 1. Persistence: symlink target file (read & write)
    let persist_read_target_err = ConfigManager::load_from_path(&symlink_config)
        .expect_err("persistence load must reject symlink target file");
    assert!(
        matches!(persist_read_target_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for persistence read of symlink target, got {persist_read_target_err:?}"
    );

    let persist_save_target_err = ConfigManager::with_custom_path(&symlink_config)
        .save(&settings)
        .expect_err("persistence save must reject symlink target file");
    assert!(
        matches!(persist_save_target_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for persistence save of symlink target, got {persist_save_target_err:?}"
    );

    let persist_write_escape_err = write_atomic(&symlink_config, settings_json.as_bytes())
        .expect_err("write_atomic must reject escaping symlink target file");
    assert!(
        matches!(persist_write_escape_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for write_atomic on escaping symlink target, got {persist_write_escape_err:?}"
    );

    // 2. Persistence: symlink parent directory (read & write)
    let persist_read_parent_err = ConfigManager::load_from_path(&symlink_dir.join("settings.json"))
        .expect_err("persistence load must reject symlink parent directory");
    assert!(
        matches!(persist_read_parent_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for persistence read via symlink parent, got {persist_read_parent_err:?}"
    );

    let persist_save_parent_err =
        ConfigManager::with_custom_path(symlink_dir.join("settings.json"))
            .save(&settings)
            .expect_err("persistence save must reject symlink parent directory");
    assert!(
        matches!(persist_save_parent_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for persistence save via symlink parent, got {persist_save_parent_err:?}"
    );

    let persist_write_parent_err = write_atomic(
        symlink_dir.join("new_settings.json"),
        settings_json.as_bytes(),
    )
    .expect_err("write_atomic must reject symlink parent directory");
    assert!(
        matches!(persist_write_parent_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for write_atomic via symlink parent, got {persist_write_parent_err:?}"
    );

    // 3. Import: read_tcc_fan_presets (symlink target & symlink parent)
    let import_read_target_err = read_tcc_fan_presets(&symlink_archive)
        .expect_err("read_tcc_fan_presets must reject symlink archive target");
    assert!(
        matches!(import_read_target_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for read_tcc_fan_presets on symlink target, got {import_read_target_err:?}"
    );

    let import_read_parent_err = read_tcc_fan_presets(&symlink_dir.join("app.asar"))
        .expect_err("read_tcc_fan_presets must reject symlink parent directory");
    assert!(
        matches!(import_read_parent_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for read_tcc_fan_presets via symlink parent, got {import_read_parent_err:?}"
    );

    // 4. Import: write_offline_import_bundle (symlink target & symlink parent)
    let import_write_target_err =
        write_offline_import_bundle(&symlink_bundle, &import_output, &prefs)
            .expect_err("write_offline_import_bundle must reject symlink target");
    assert!(
        matches!(import_write_target_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for write_offline_import_bundle on symlink target, got {import_write_target_err:?}"
    );

    let import_write_parent_err =
        write_offline_import_bundle(&symlink_dir.join("bundle_out"), &import_output, &prefs)
            .expect_err("write_offline_import_bundle must reject symlink parent directory");
    assert!(
        matches!(import_write_parent_err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for write_offline_import_bundle via symlink parent, got {import_write_parent_err:?}"
    );
}

#[test]
fn r5_1_profile_charging_thresholds_enforce_20_95_and_20_100_bounds() {
    use ucc_config::ConfigError;

    let cases: &[(Option<u8>, Option<u8>, &str)] = &[
        (Some(5), Some(15), "start < 20 and end < 20"),
        (Some(19), Some(80), "start == 19 (< 20)"),
        (Some(98), Some(100), "start == 98 (> 95)"),
        (Some(20), Some(19), "end == 19 (< 20)"),
        (Some(80), Some(80), "start == end"),
        (Some(90), Some(70), "start > end"),
    ];

    for &(start, end, label) in cases {
        let mut settings = ucc_config::create_default_settings();
        let active_key = settings
            .state_map
            .values()
            .next()
            .cloned()
            .expect("default settings have at least one active profile");
        let prof = settings
            .profiles
            .get_mut(&active_key)
            .expect("active profile exists");
        prof.charging.start_threshold = start;
        prof.charging.end_threshold = end;

        let err = ConfigManager::validate_settings(&settings)
            .expect_err(&format!("validate_settings must reject {label}"));
        assert!(
            matches!(
                err,
                ConfigError::Validation(_) | ConfigError::CoreValidation(_)
            ),
            "expected Validation/CoreValidation error for {label}, got {err:?}"
        );

        let _dir_guard = unique_temp_dir("prof_charge_bounds");

        let dir = _dir_guard.path();
        let path = dir.join("settings.json");
        let raw = serde_json::to_string_pretty(&settings).unwrap();
        fs::write(&path, raw).unwrap();

        let load_err = ConfigManager::load_from_path(&path).expect_err(&format!(
            "load_from_path must reject referenced profile with {label}"
        ));
        assert!(
            matches!(
                load_err,
                ConfigError::Validation(_) | ConfigError::CoreValidation(_)
            ),
            "expected Validation/CoreValidation error on load for {label}, got {load_err:?}"
        );
    }

    // Unreferenced profile with out-of-range charging thresholds is quarantined during load
    // when healthy profiles remain, while validate_settings still rejects it.
    let _dir_guard = unique_temp_dir("prof_charge_quarantine");

    let dir = _dir_guard.path();
    let path = dir.join("settings.json");
    let mut base = serde_json::to_value(ucc_config::create_default_settings()).unwrap();
    base["profiles"]["bad-charge-unreferenced"] = json!({
        "id": "bad-charge-unreferenced",
        "name": "Bad Charge Unreferenced",
        "cpu": { "governor": "powersave" },
        "fan": { "useControl": true },
        "chargeStartThreshold": 5,
        "chargeEndThreshold": 15
    });
    fs::write(&path, serde_json::to_string_pretty(&base).unwrap()).unwrap();

    let loaded = ConfigManager::load_from_path(&path).expect(
        "load_from_path should quarantine unreferenced profile with out-of-range thresholds",
    );
    assert!(
        !loaded.profiles.contains_key("bad-charge-unreferenced"),
        "unreferenced invalid-charging profile must be quarantined"
    );
}

#[test]
fn r5_4_legacy_settings_manager_enforces_charging_threshold_bounds() {
    use ucc_config::{ConfigError, SettingsManager, TccSettings};

    let _dir_guard = unique_temp_dir("legacy_charge_bounds");

    let dir = _dir_guard.path();
    let primary = dir.join("settings");
    let backup = dir.join("settings.bak");
    let mgr = SettingsManager::new(&primary);

    // Invalid thresholds return None from parse_settings_json
    for bad_json in [
        r#"{"chargeStartThreshold": 5, "chargeEndThreshold": 80}"#,
        r#"{"chargeStartThreshold": 98, "chargeEndThreshold": 100}"#,
        r#"{"chargeStartThreshold": 40, "chargeEndThreshold": 15}"#,
        r#"{"chargeStartThreshold": 40, "chargeEndThreshold": 105}"#,
        r#"{"chargeStartThreshold": 80, "chargeEndThreshold": 80}"#,
        r#"{"chargeStartThreshold": 90, "chargeEndThreshold": 60}"#,
    ] {
        assert!(
            mgr.parse_settings_json(bad_json).is_none(),
            "parse_settings_json must return None for {bad_json}"
        );
    }

    // Invalid primary triggers backup recovery in read_settings
    fs::write(
        &primary,
        r#"{"chargeStartThreshold": 5, "chargeEndThreshold": 15}"#,
    )
    .unwrap();
    fs::write(
        &backup,
        r#"{"chargeStartThreshold": 40, "chargeEndThreshold": 80}"#,
    )
    .unwrap();
    let recovered = mgr
        .read_settings()
        .expect("read_settings should recover from backup when primary has invalid thresholds");
    assert_eq!(recovered.charge_start_threshold, Some(40));
    assert_eq!(recovered.charge_end_threshold, Some(80));

    // settings_to_json and write_settings return Err(ConfigError::Validation(_))
    for (start, end) in [
        (Some(5), Some(80)),
        (Some(96), Some(100)),
        (Some(20), Some(19)),
        (Some(20), Some(101)),
        (Some(80), Some(80)),
        (Some(85), Some(70)),
    ] {
        let s = TccSettings {
            charge_start_threshold: start,
            charge_end_threshold: end,
            ..Default::default()
        };
        let json_err = mgr
            .settings_to_json(&s)
            .expect_err("settings_to_json must reject out-of-range thresholds");
        assert!(
            matches!(json_err, ConfigError::Validation(_)),
            "expected Validation error from settings_to_json, got {json_err:?}"
        );
        let write_err = mgr
            .write_settings(&s)
            .expect_err("write_settings must reject out-of-range thresholds");
        assert!(
            matches!(write_err, ConfigError::Validation(_)),
            "expected Validation error from write_settings, got {write_err:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn r2_2_legacy_settings_manager_write_settings_rejects_in_dir_symlink() {
    use std::os::unix::fs::symlink;
    use ucc_config::{ConfigError, SettingsManager, TccSettings};

    let _dir_guard = unique_temp_dir("legacy_write_symlink");

    let dir = _dir_guard.path();
    let real_target = dir.join("real-settings.json");
    let link_path = dir.join("settings.json");

    fs::write(&real_target, "{}\n").unwrap();
    symlink(&real_target, &link_path).unwrap();

    let mgr = SettingsManager::new(&link_path);
    let settings = TccSettings::default();
    let err = mgr
        .write_settings(&settings)
        .expect_err("SettingsManager::write_settings must reject in-dir symlink");
    assert!(
        matches!(err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for SettingsManager::write_settings on in-dir symlink, got {err:?}"
    );
    assert_eq!(
        fs::read_to_string(&real_target).unwrap(),
        "{}\n",
        "symlink target file must remain unmodified"
    );
}

#[cfg(unix)]
#[test]
fn verify_and_create_dir_all_no_reparse_enforce_ancestor_security() {
    use std::os::unix::fs::symlink;
    use ucc_config::{create_dir_all_no_reparse, verify_ancestors_no_reparse, ConfigError};

    let dir = tempfile::tempdir().unwrap();
    let real_base = fs::canonicalize(dir.path()).unwrap();

    // 1. Valid existing directory and missing leaf under valid ancestor pass verification.
    let valid_existing = real_base.join("valid_dir");
    fs::create_dir(&valid_existing).unwrap();
    assert!(verify_ancestors_no_reparse(&valid_existing).is_ok());
    assert!(verify_ancestors_no_reparse(&valid_existing.join("missing_leaf/sub")).is_ok());

    // 2. ParentDir (`..`) component is rejected.
    let parent_dir_path = valid_existing.join("..").join("escaped");
    assert!(matches!(
        verify_ancestors_no_reparse(&parent_dir_path),
        Err(ConfigError::PermissionDenied(_))
    ));
    assert!(matches!(
        create_dir_all_no_reparse(&parent_dir_path, 0o700),
        Err(ConfigError::PermissionDenied(_))
    ));

    // 3. Symlinked ancestor is rejected by both verify and create_dir_all_no_reparse.
    let symlink_ancestor = real_base.join("sym_dir");
    symlink(&valid_existing, &symlink_ancestor).unwrap();
    let under_symlink = symlink_ancestor.join("child/nested");
    assert!(matches!(
        verify_ancestors_no_reparse(&under_symlink),
        Err(ConfigError::PermissionDenied(_))
    ));
    assert!(matches!(
        create_dir_all_no_reparse(&under_symlink, 0o700),
        Err(ConfigError::PermissionDenied(_))
    ));

    // 4. Regular-file ancestor is rejected.
    let regular_file = real_base.join("regular_file");
    fs::write(&regular_file, "not a dir").unwrap();
    assert!(matches!(
        verify_ancestors_no_reparse(&regular_file.join("child")),
        Err(ConfigError::PermissionDenied(_))
    ));

    // 5. create_dir_all_no_reparse creates nested directories cleanly under real ancestor.
    let nested_new = valid_existing.join("a/b/c");
    create_dir_all_no_reparse(&nested_new, 0o700).unwrap();
    assert!(nested_new.is_dir());
}

#[cfg(unix)]
fn run_output_with_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "subprocess timed out",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}
