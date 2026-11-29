// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for UCC-Revorked v1.0.0 `ucc-config` hardening (Phase 1 / Subagent 2.2):
//! - Symlink TOCTOU protection in `write_atomic` and `restore_from_backup` (`openat`/`renameat` + `O_DIRECTORY | O_NOFOLLOW`).
//! - Upper-bound permission clamping (`0o666`/`0o777` -> `0o644` root / `0o600` user).
//! - `MAX_CONFIG_FILE_BYTES` (8 MiB) limit in `write_atomic`, `load_from_path`, and `OfflineUserData::from_dir`.
//! - `cleanup_temp_files` skips symlinks and live PIDs while removing dead-PID orphans.
//! - `validate_global_settings` validates `charge_type`, `platform_backend`, `experimental.mode_button_0x00b0_action`, and `state_map`.
//! - `convert_mechrevo_tcc` generates unique `tcc-imported-{id}` custom fan profile keys.
//! - `merge_tcc` rejects non-finite / out-of-range float `refreshRate`.
//! - `legacy.rs` uses `i32::try_from` instead of lossy `as i32`.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use tempfile::TempDir;
#[cfg(unix)]
use ucc_config::{cleanup_temp_files, ConfigError};
use ucc_config::{
    convert_mechrevo_tcc, create_default_settings, merge_tcc, write_atomic, ConfigManager,
    ExperimentalSettings, OfflineUserData, SettingsManager, TccFanPoint, TccFanPreset, UccSettings,
    MAX_CONFIG_FILE_BYTES,
};

#[cfg(unix)]
#[test]
fn symlink_parent_directory_rejected_by_write_atomic_and_restore_from_backup() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let real_dir = tmp.path().join("real");
    let link_dir = tmp.path().join("link_dir");
    fs::create_dir_all(&real_dir).expect("mkdir real");
    symlink(&real_dir, &link_dir).expect("symlink dir");

    let target_via_link = link_dir.join("settings.json");
    let res = write_atomic(&target_via_link, b"{}");
    assert!(
        matches!(res, Err(ConfigError::PermissionDenied(_))),
        "write_atomic must reject symlink parent dir via O_DIRECTORY|O_NOFOLLOW, got {res:?}"
    );
    assert!(
        !real_dir.join("settings.json").exists(),
        "write_atomic must not write through symlink parent dir"
    );

    // Prepare valid backup in real_dir and try restore_from_backup via link_dir.
    let valid_json = create_default_settings().to_json_pretty().unwrap();
    fs::write(real_dir.join("settings.json.bak"), &valid_json).expect("write bak");
    let restore_res = ConfigManager::restore_from_backup(&target_via_link);
    assert!(
        matches!(restore_res, Err(ConfigError::PermissionDenied(_))),
        "restore_from_backup must reject symlink parent dir via O_DIRECTORY|O_NOFOLLOW, got {restore_res:?}"
    );
    assert!(
        !real_dir.join("settings.json").exists(),
        "restore_from_backup must not write through symlink parent dir"
    );
}

#[cfg(unix)]
#[test]
fn write_atomic_and_restore_clamp_0666_and_0777_modes() {
    use std::os::unix::fs::PermissionsExt;

    let expected_max = if nix::unistd::geteuid().is_root() {
        0o644
    } else {
        0o600
    };

    let tmp = TempDir::new().expect("tempdir");
    for initial_mode in [0o666_u32, 0o777_u32] {
        let path = tmp.path().join(format!("settings_{initial_mode:o}.json"));
        let valid_json = create_default_settings().to_json_pretty().unwrap();
        fs::write(&path, &valid_json).expect("seed file");
        fs::set_permissions(&path, fs::Permissions::from_mode(initial_mode)).expect("chmod");

        write_atomic(&path, valid_json.as_bytes()).expect("write_atomic");

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, expected_max,
            "write_atomic must clamp {initial_mode:#o} to {expected_max:#o}, got {mode:#o}"
        );
        assert_eq!(
            mode & 0o133,
            0,
            "must never leave exec or group/other write bits"
        );

        let bak_path = tmp
            .path()
            .join(format!("settings_{initial_mode:o}.json.bak"));
        let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            bak_mode, expected_max,
            "backup must also clamp {initial_mode:#o} to {expected_max:#o}, got {bak_mode:#o}"
        );

        // Now corrupt primary, widen permissions on primary & backup to 0o777, and restore.
        fs::write(&path, "{corrupt").expect("corrupt primary");
        fs::set_permissions(&path, fs::Permissions::from_mode(initial_mode))
            .expect("chmod primary");
        fs::set_permissions(&bak_path, fs::Permissions::from_mode(initial_mode))
            .expect("chmod bak");

        ConfigManager::restore_from_backup(&path).expect("restore_from_backup");
        let restored_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            restored_mode, expected_max,
            "restore_from_backup must clamp {initial_mode:#o} to {expected_max:#o}, got {restored_mode:#o}"
        );
    }
}

#[test]
fn max_config_file_bytes_limit_enforced_across_write_load_and_import() {
    assert_eq!(MAX_CONFIG_FILE_BYTES, 8 * 1024 * 1024);

    let tmp = TempDir::new().expect("tempdir");
    let oversized_len = MAX_CONFIG_FILE_BYTES + 1;
    let oversized_payload = vec![b' '; oversized_len];

    // 1. write_atomic rejects > 8 MiB payload without creating target file.
    let write_target = tmp.path().join("too_big_write.json");
    assert!(
        write_atomic(&write_target, &oversized_payload).is_err(),
        "write_atomic must reject payloads > MAX_CONFIG_FILE_BYTES"
    );
    assert!(!write_target.exists());

    // 2. ConfigManager::load_from_path rejects > 8 MiB file.
    let load_target = tmp.path().join("too_big_load.json");
    let mut padded_json = vec![b' '; MAX_CONFIG_FILE_BYTES];
    padded_json.extend_from_slice(b"{}");
    fs::write(&load_target, &padded_json).expect("write oversized json");
    assert!(
        ConfigManager::load_from_path(&load_target).is_err(),
        "load_from_path must reject files > MAX_CONFIG_FILE_BYTES"
    );

    // 3. OfflineUserData::from_dir (read_json_file) rejects > 8 MiB JSON file.
    let data_dir = tmp.path().join("import_data");
    fs::create_dir_all(&data_dir).expect("mkdir import_data");
    fs::write(data_dir.join("config.json"), &padded_json).expect("write oversized config.json");
    fs::write(data_dir.join("keyboard_colors.json"), b"{}").expect("write kbd");
    fs::write(data_dir.join("lightbar.json"), b"{}").expect("write lightbar");
    fs::write(data_dir.join("gui_settings.json"), b"{}").expect("write gui");
    assert!(
        OfflineUserData::from_dir(&data_dir).is_err(),
        "read_json_file must reject files > MAX_CONFIG_FILE_BYTES"
    );
}

#[cfg(unix)]
#[test]
fn cleanup_temp_files_skips_symlinks_and_live_pids_but_removes_dead_orphans() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path();

    let victim = dir.join("victim.json");
    fs::write(&victim, "keep-me").expect("write victim");

    // 1. Symlink matching temp pattern must NOT be removed and victim must stay intact.
    let symlink_tmp = dir.join(".settings.json.tmp.9999991.1.0");
    symlink(&victim, &symlink_tmp).expect("create temp symlink");

    // 2. Temp file owned by live current PID must NOT be removed.
    let live_pid = std::process::id();
    let live_tmp = dir.join(format!(".settings.json.tmp.{live_pid}.1.0"));
    fs::write(&live_tmp, "in-flight").expect("write live tmp");

    // 3. Dead-PID temp files must be removed.
    let dead_tmp = dir.join(".settings.json.tmp.9999993.1.0");
    let dead_restore = dir.join(".settings.json.tmp_restore.9999994.2.0");
    fs::write(&dead_tmp, "orphan-1").expect("write dead tmp");
    fs::write(&dead_restore, "orphan-2").expect("write dead restore");

    let removed = cleanup_temp_files(dir).expect("cleanup_temp_files");
    assert_eq!(
        removed, 2,
        "only the 2 dead-PID regular temp files should be removed"
    );
    assert!(!dead_tmp.exists(), "dead-PID .tmp. orphan must be removed");
    assert!(
        !dead_restore.exists(),
        "dead-PID .tmp_restore. orphan must be removed"
    );
    assert!(live_tmp.exists(), "live-PID temp file must NOT be removed");
    assert!(
        fs::symlink_metadata(&symlink_tmp).is_ok(),
        "symlink matching temp pattern must NOT be removed"
    );
    assert_eq!(
        fs::read_to_string(&victim).expect("read victim"),
        "keep-me",
        "symlink target must never be modified or removed"
    );
}

#[test]
fn experimental_settings_roundtrip_and_global_validation_enforcement() {
    // 1. All 4 contract actions round-trip cleanly and validate.
    for action in [
        "firmware",
        "cycle_profiles",
        "toggle_custom_max",
        "emit_key_f14",
    ] {
        let mut settings = create_default_settings();
        settings.experimental = ExperimentalSettings {
            mode_button_0x00b0_action: action.to_string(),
            ..Default::default()
        };
        ConfigManager::validate_settings(&settings)
            .unwrap_or_else(|e| panic!("action {action} should be valid: {e}"));

        let json = settings.to_json().expect("serialize");
        assert!(
            json.contains(&format!("\"modeButton0x00b0Action\":\"{action}\"")),
            "expected camelCase modeButton0x00b0Action in JSON: {json}"
        );
        let restored = UccSettings::from_json(&json).expect("deserialize");
        assert_eq!(restored.experimental.mode_button_0x00b0_action, action);
        assert!(
            !restored.extra.contains_key("experimental"),
            "experimental must deserialize into typed field, not extra"
        );
    }

    // 2. Invalid modeButton0x00b0Action rejected.
    let mut bad_action = create_default_settings();
    bad_action.experimental.mode_button_0x00b0_action = "invalid_action".to_string();
    assert!(
        ConfigManager::validate_settings(&bad_action).is_err(),
        "invalid modeButton0x00b0Action must fail validation"
    );

    // 3. Invalid charge_type rejected.
    let mut bad_charge = create_default_settings();
    bad_charge.charge_type = Some("OverchargeTurbo".to_string());
    assert!(
        ConfigManager::validate_settings(&bad_charge).is_err(),
        "invalid charge_type must fail validation"
    );

    // 4. Invalid platform_backend rejected.
    let mut bad_backend = create_default_settings();
    bad_backend.platform_backend = Some("unknown_backend".to_string());
    assert!(
        ConfigManager::validate_settings(&bad_backend).is_err(),
        "invalid platform_backend must fail validation"
    );

    // 5. Invalid state_map key or empty/control profile ID rejected.
    let mut bad_state_key = create_default_settings();
    bad_state_key
        .state_map
        .insert("power_invalid".to_string(), "__office__".to_string());
    assert!(
        ConfigManager::validate_settings(&bad_state_key).is_err(),
        "unknown stateMap key must fail validation"
    );

    let mut bad_state_val = create_default_settings();
    bad_state_val
        .state_map
        .insert("power_ac".to_string(), "   ".to_string());
    assert!(
        ConfigManager::validate_settings(&bad_state_val).is_err(),
        "empty stateMap profile ID must fail validation"
    );
}

#[test]
fn convert_mechrevo_tcc_uses_unique_fan_profile_keys_per_profile() {
    let kbd_states: Vec<Value> = (0..4)
        .map(|_| json!({ "brightness": 26, "red": 1, "green": 2, "blue": 3 }))
        .collect();
    let settings = json!({
        "stateMap": { "power_ac": "alpha", "power_bat": "beta" },
        "chargingProfile": "stationary",
        "keyboardBacklightStates": kbd_states
    });
    let profiles = json!([
        {
            "id": "alpha",
            "name": "Alpha",
            "display": { "refreshRate": 60 },
            "cpu": { "governor": "performance" },
            "fan": {
                "fanProfile": "Balanced",
                "useControl": true,
                "minimumFanspeed": 10,
                "maximumFanspeed": 100,
                "offsetFanspeed": 20
            }
        },
        {
            "id": "beta",
            "name": "Beta",
            "display": { "refreshRate": 60 },
            "cpu": { "governor": "powersave" },
            "fan": {
                "fanProfile": "Balanced",
                "useControl": true,
                "minimumFanspeed": 0,
                "maximumFanspeed": 60,
                "offsetFanspeed": -10
            }
        }
    ]);
    let saved = json!({
        "deviceUUID": "02:00:00:00:00:01",
        "red": 1, "green": 2, "blue": 3,
        "ledMode": 0, "ledOn": true,
        "pumpOn": true, "pumpVoltage": 0,
        "fanOn": true, "fanDutyCycle": 50
    });
    let user = json!({
        "aquarisLastDeviceName": "CoolingSystem LCT22002",
        "aquarisSaveState": saved.to_string()
    });
    let curves = json!({
        "tableCPU": [{ "temp": 60, "speed": 40 }, { "temp": 100, "speed": 90 }],
        "tableGPU": [{ "temp": 60, "speed": 40 }, { "temp": 100, "speed": 90 }]
    });
    let hardware = json!({ "epp": "default", "hwpDynamicBoost": false, "ctgpWritable": false });

    let (converted, _aquaris) =
        convert_mechrevo_tcc(&settings, &profiles, &user, &curves, &hardware)
            .expect("convert_mechrevo_tcc");

    assert_eq!(
        converted["profiles"]["alpha"]["fan"]["fanProfile"],
        json!("tcc-imported-alpha")
    );
    assert_eq!(
        converted["profiles"]["beta"]["fan"]["fanProfile"],
        json!("tcc-imported-beta")
    );
    let custom_fans = converted["customFanProfiles"]
        .as_object()
        .expect("customFanProfiles object");
    assert!(custom_fans.contains_key("tcc-imported-alpha"));
    assert!(custom_fans.contains_key("tcc-imported-beta"));
    assert_eq!(
        custom_fans["tcc-imported-alpha"]["json"]["tableCPU"][0]["speed"],
        json!(60)
    );
    assert_eq!(
        custom_fans["tcc-imported-beta"]["json"]["tableCPU"][0]["speed"],
        json!(30)
    );
}

#[test]
fn merge_tcc_rejects_non_finite_or_out_of_range_refresh_rate() {
    let points = vec![
        TccFanPoint { temp: 0, speed: 0 },
        TccFanPoint {
            temp: 100,
            speed: 100,
        },
    ];
    let mut presets = BTreeMap::new();
    presets.insert(
        "Silent".to_string(),
        TccFanPreset {
            table_cpu: points.clone(),
            table_gpu: points,
        },
    );

    for bad_rate in [json!(1e308), json!(-50.5), json!(5000.25)] {
        let profile = json!({
            "id": "bad-rate",
            "name": "Bad Rate",
            "display": { "useRefRate": true, "refreshRate": bad_rate },
            "fan": { "useControl": true, "fanProfile": "Silent" }
        });
        let res = merge_tcc(&json!({}), &json!({}), &json!([profile]), &presets);
        assert!(
            res.is_err(),
            "merge_tcc must reject invalid float refreshRate {bad_rate}, got {res:?}"
        );
    }
}

#[test]
fn legacy_settings_parser_uses_checked_i32_conversion() {
    let mgr = SettingsManager::new("/nonexistent/settings");
    let parsed = mgr
        .parse_settings_json(
            r#"{"chargeStartThreshold": 9999999999999, "chargeEndThreshold": -9999999999999}"#,
        )
        .expect("parse legacy json");
    assert_eq!(
        parsed.charge_start_threshold, None,
        "overflowing i64 chargeStartThreshold must not silently truncate via `as i32`"
    );
    assert_eq!(
        parsed.charge_end_threshold, None,
        "overflowing i64 chargeEndThreshold must not silently truncate via `as i32`"
    );
}
