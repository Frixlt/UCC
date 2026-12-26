// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::BTreeMap;
use std::fs;
use tempfile::tempdir;
use ucc_config::*;
use ucc_core::ProfileState;

fn sample_settings_json() -> &'static str {
    r#"{
      "fahrenheit": true,
      "stateMap": {
        "power_ac":  "profile-perf",
        "power_bat": "profile-quiet",
        "power_wc":  "profile-cool"
      },
      "profiles": {
        "profile-perf":  {"id":"profile-perf","name":"Performance"},
        "profile-quiet": {"id":"profile-quiet","name":"Quiet"}
      },
      "shutdownTime": "22:30",
      "cpuSettingsEnabled": false,
      "fanControlEnabled": true,
      "keyboardBacklightControlSupported": false,
      "ycbcr420Workaround": [],
      "chargingProfile": "balanced",
      "chargingPriority": "performance",
      "chargeType": "Custom",
      "chargeStartThreshold": 40,
      "chargeEndThreshold": 80
    }"#
}

#[test]
fn test_parse_settings_happy_path() {
    let mgr = SettingsManager::default();
    let parsed = mgr
        .parse_settings_json(sample_settings_json())
        .expect("should parse settings");

    assert!(parsed.fahrenheit);
    assert!(!parsed.cpu_settings_enabled);
    assert!(parsed.fan_control_enabled);
    assert!(!parsed.keyboard_backlight_control_supported);

    assert_eq!(
        parsed.state_map.get("power_ac").map(|s| s.as_str()),
        Some("profile-perf")
    );
    assert_eq!(
        parsed.state_map.get("power_bat").map(|s| s.as_str()),
        Some("profile-quiet")
    );
    assert_eq!(
        parsed.state_map.get("power_wc").map(|s| s.as_str()),
        Some("profile-cool")
    );

    assert_eq!(parsed.profiles.len(), 2);
    assert!(parsed.profiles.contains_key("profile-perf"));
    assert!(parsed.profiles.contains_key("profile-quiet"));

    assert_eq!(parsed.shutdown_time, Some("22:30".to_string()));
    assert_eq!(parsed.charging_profile, Some("balanced".to_string()));
    assert_eq!(parsed.charging_priority, Some("performance".to_string()));
    assert_eq!(parsed.charge_type, Some("Custom".to_string()));
    assert_eq!(parsed.charge_start_threshold, Some(40));
    assert_eq!(parsed.charge_end_threshold, Some(80));
}

#[test]
fn test_parse_malformed_and_empty_json() {
    let mgr = SettingsManager::default();
    assert!(mgr.parse_settings_json("").is_none());
    assert!(mgr.parse_settings_json("   ").is_none());
    assert!(mgr.parse_settings_json("{{invalid json").is_none());
    assert!(mgr.parse_settings_json("12345").is_none());
    assert!(mgr.parse_settings_json("null").is_none());
}

#[test]
fn test_parse_minimal_json_uses_defaults() {
    let mgr = SettingsManager::default();
    let parsed = mgr
        .parse_settings_json("{}")
        .expect("minimal json should parse");

    assert!(!parsed.fahrenheit);
    assert!(parsed.cpu_settings_enabled);
    assert!(parsed.fan_control_enabled);
    assert!(parsed.keyboard_backlight_control_supported);
    assert_eq!(parsed.keyboard_layout, "auto");
    assert!(parsed.shutdown_time.is_none());
    assert!(parsed.charging_profile.is_none());
    assert!(parsed.state_map.is_empty());
    assert!(parsed.profiles.is_empty());
}

#[test]
fn test_settings_to_json_roundtrip_and_no_duplicate_keys() {
    let mgr = SettingsManager::default();
    let initial = mgr.parse_settings_json(sample_settings_json()).unwrap();

    let serialized = mgr
        .settings_to_json(&initial)
        .expect("serialization must succeed");

    // Intentional fix: eliminate duplicate keyboardBacklightStates key
    let count = serialized.matches("\"keyboardBacklightStates\"").count();
    assert_eq!(
        count, 1,
        "Must contain exactly ONE keyboardBacklightStates key (legacy duplicate bug fixed)"
    );

    let re_parsed = mgr
        .parse_settings_json(&serialized)
        .expect("re-parse must succeed");
    assert_eq!(initial.fahrenheit, re_parsed.fahrenheit);
    assert_eq!(initial.state_map, re_parsed.state_map);
    assert_eq!(initial.shutdown_time, re_parsed.shutdown_time);
    assert_eq!(initial.charging_profile, re_parsed.charging_profile);
}

#[test]
fn test_resolve_startup_profile() {
    let mgr = SettingsManager::default();
    let mut state_map = BTreeMap::new();
    state_map.insert("power_ac".to_string(), "profile-ac".to_string());
    state_map.insert("power_bat".to_string(), "profile-bat".to_string());

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "profile-ac".to_string(),
        r#"{"id":"profile-ac","name":"AC Performance"}"#.to_string(),
    );
    profiles.insert(
        "profile-bat".to_string(),
        r#"{"id":"profile-bat","name":"Battery Saver"}"#.to_string(),
    );

    // Battery resolves to profile-bat
    let bat = mgr.resolve_startup_profile(&state_map, &profiles, ProfileState::Bat);
    assert_eq!(bat.id, "profile-bat");
    assert_eq!(bat.name, "Battery Saver");

    // AC resolves to profile-ac
    let ac = mgr.resolve_startup_profile(&state_map, &profiles, ProfileState::Ac);
    assert_eq!(ac.id, "profile-ac");
    assert_eq!(ac.name, "AC Performance");

    // TypeC not explicitly mapped -> falls back to AC profile
    let type_c = mgr.resolve_startup_profile(&state_map, &profiles, ProfileState::TypeC);
    assert_eq!(type_c.id, "profile-ac");

    // WC not mapped -> empty profile
    let wc = mgr.resolve_startup_profile(&state_map, &profiles, ProfileState::Wc);
    assert_eq!(wc.id, "");
}

#[test]
fn test_atomic_write_backup_and_recovery() {
    let dir = tempdir().expect("create tempdir");
    let settings_path = dir.path().join("settings.json");
    let mgr = SettingsManager::new(&settings_path);

    let mut settings = TccSettings {
        keyboard_layout: "frixit-layout".to_string(),
        ..Default::default()
    };
    settings
        .state_map
        .insert("power_ac".to_string(), "perf".to_string());

    // First write creates the file
    mgr.write_settings(&settings).expect("first write");
    assert!(settings_path.exists());

    // Read back
    let read1 = mgr.read_settings().expect("read first");
    assert_eq!(read1.keyboard_layout, "frixit-layout");

    // Second write creates .backup of the first version
    settings.keyboard_layout = "updated-layout".to_string();
    mgr.write_settings(&settings).expect("second write");

    let backup_path = dir.path().join("settings.json.backup");
    assert!(
        backup_path.exists(),
        "Backup file must be created on overwrite"
    );

    // Corrupt main file
    fs::write(&settings_path, "CORRUPTED CONTENT NOT JSON").expect("corrupt main");

    // Read settings must recover from .backup
    let recovered = mgr.read_settings().expect("must recover from backup");
    assert_eq!(
        recovered.keyboard_layout, "frixit-layout",
        "Must recover data from previous version"
    );
}

#[test]
fn legacy_settings_manager_backup_recovery_extensions() {
    // 1. Recovery from `<path>.bak` when primary is corrupted
    {
        let dir = tempdir().expect("create tempdir for .bak");
        let primary = dir.path().join("settings.json");
        let bak = dir.path().join("settings.json.bak");
        fs::write(&primary, "{corrupted primary").expect("write corrupted primary");
        fs::write(
            &bak,
            r#"{"keyboardLayout":"from-dot-bak","fahrenheit":true}"#,
        )
        .expect("write .bak");

        let mgr = SettingsManager::new(&primary);
        let recovered = mgr.read_settings().expect("recover from .bak");
        assert_eq!(recovered.keyboard_layout, "from-dot-bak");
        assert!(recovered.fahrenheit);
    }

    // 2. Recovery from `<path>.backup` when primary and `<path>.bak` are corrupted
    {
        let dir = tempdir().expect("create tempdir for .backup");
        let primary = dir.path().join("settings.json");
        let bak = dir.path().join("settings.json.bak");
        let backup = dir.path().join("settings.json.backup");
        fs::write(&primary, "not json").expect("write corrupted primary");
        fs::write(&bak, "{also corrupted").expect("write corrupted .bak");
        fs::write(
            &backup,
            r#"{"keyboardLayout":"from-dot-backup","cpuSettingsEnabled":false}"#,
        )
        .expect("write .backup");

        let mgr = SettingsManager::new(&primary);
        let recovered = mgr.read_settings().expect("recover from .backup");
        assert_eq!(recovered.keyboard_layout, "from-dot-backup");
        assert!(!recovered.cpu_settings_enabled);
    }

    // 3. Recovery from `.json.backup` (extensionless primary `settings` -> `settings.json.backup`)
    {
        let dir = tempdir().expect("create tempdir for .json.backup");
        let primary = dir.path().join("settings");
        let json_backup = dir.path().join("settings.json.backup");
        fs::write(&primary, "{broken primary").expect("write corrupted primary");
        fs::write(
            &json_backup,
            r#"{"keyboardLayout":"from-json-backup","fanControlEnabled":false}"#,
        )
        .expect("write .json.backup");

        let mgr = SettingsManager::new(&primary);
        let recovered = mgr.read_settings().expect("recover from .json.backup");
        assert_eq!(recovered.keyboard_layout, "from-json-backup");
        assert!(!recovered.fan_control_enabled);
    }

    // 4. All primary and backup candidates corrupted -> ConfigError::ParseError
    {
        let dir = tempdir().expect("create tempdir for all corrupted");
        let primary = dir.path().join("settings");
        fs::write(&primary, "bad").expect("write bad primary");
        fs::write(dir.path().join("settings.bak"), "bad").expect("write bad .bak");
        fs::write(dir.path().join("settings.backup"), "bad").expect("write bad .backup");
        fs::write(dir.path().join("settings.json.backup"), "bad").expect("write bad .json.backup");

        let mgr = SettingsManager::new(&primary);
        let err = mgr.read_settings().expect_err("all corrupted must fail");
        assert!(matches!(err, ConfigError::ParseError));
    }
}

#[test]
fn r2_1_rejects_malformed_charge_thresholds_and_falls_back_to_bak() {
    let dir = tempdir().expect("create tempdir");
    let primary = dir.path().join("settings.json");
    let bak = dir.path().join("settings.json.bak");
    let mgr = SettingsManager::new(&primary);

    // String, fractional, and i32-overflowing chargeStartThreshold/chargeEndThreshold
    // must be rejected (return None) rather than silently coerced to None.
    for bad_json in [
        r#"{"chargeStartThreshold": "80"}"#,
        r#"{"chargeStartThreshold": 80.5}"#,
        r#"{"chargeStartThreshold": 999999999999999}"#,
        r#"{"chargeEndThreshold": "80"}"#,
        r#"{"chargeEndThreshold": 80.5}"#,
        r#"{"chargeEndThreshold": 999999999999999}"#,
    ] {
        assert!(
            mgr.parse_settings_json(bad_json).is_none(),
            "parse_settings_json must return None for malformed threshold: {bad_json}"
        );
    }

    // Explicit null remains valid (absent threshold)
    let null_parsed = mgr
        .parse_settings_json(r#"{"chargeStartThreshold": null, "chargeEndThreshold": null}"#)
        .expect("explicit null thresholds should parse");
    assert_eq!(null_parsed.charge_start_threshold, None);
    assert_eq!(null_parsed.charge_end_threshold, None);

    // Malformed primary falls back to healthy .bak in read_settings
    fs::write(
        &primary,
        r#"{"chargeStartThreshold": "80", "chargeEndThreshold": 90}"#,
    )
    .expect("write malformed primary");
    fs::write(
        &bak,
        r#"{"chargeStartThreshold": 45, "chargeEndThreshold": 85}"#,
    )
    .expect("write healthy bak");

    let recovered = mgr
        .read_settings()
        .expect("read_settings must fall back to .bak on malformed charge threshold");
    assert_eq!(recovered.charge_start_threshold, Some(45));
    assert_eq!(recovered.charge_end_threshold, Some(85));
}

#[test]
fn r2_1_rejects_forbidden_pump_safety_in_profiles_and_custom_fan_profiles() {
    let dir = tempdir().expect("create tempdir");
    let primary = dir.path().join("settings.json");
    let bak = dir.path().join("settings.json.bak");
    let mgr = SettingsManager::new(&primary);

    let bad_payloads = [
        // manualPumpVoltage == 1 (V12) in profiles
        r#"{"profiles":{"p1":{"id":"p1","name":"P1","fan":{"manualPumpVoltage":1}}}}"#,
        // tablePump speed > 3 (speed == 4) in profiles
        r#"{"profiles":{"p1":{"id":"p1","name":"P1","fan":{"tablePump":[{"temp":50,"speed":4}]}}}}"#,
        // pump alias speed > 3 in profiles
        r#"{"profiles":{"p1":{"id":"p1","name":"P1","fan":{"pump":[{"temp":50,"speed":4}]}}}}"#,
        // manualPumpVoltage == 1 in customFanProfiles
        r#"{"customFanProfiles":{"f1":{"manualPumpVoltage":1}}}"#,
        // tablePump speed == 4 in customFanProfiles
        r#"{"customFanProfiles":{"f1":{"tablePump":[{"temp":50,"speed":4}]}}}"#,
        // tablePump speed == 4 inside nested stringified json in customFanProfiles
        r#"{"customFanProfiles":{"f1":{"id":"f1","json":"{\"tablePump\":[{\"temp\":50,\"speed\":4}]}"}}}"#,
    ];

    for bad_json in bad_payloads {
        assert!(
            mgr.parse_settings_json(bad_json).is_none(),
            "parse_settings_json must reject forbidden pump safety payload: {bad_json}"
        );
    }

    // Valid pump safety payloads remain accepted
    let valid_json = r#"{
        "profiles": {
            "p1": {
                "id": "p1",
                "name": "P1",
                "fan": {
                    "manualPumpVoltage": -1,
                    "tablePump": [{"temp": 40, "speed": 1}, {"temp": 70, "speed": 3}]
                }
            }
        },
        "customFanProfiles": {
            "f1": {
                "manualPumpVoltage": 2,
                "tablePump": [{"temp": 50, "speed": 2}, {"temp": 80, "speed": 3}]
            }
        }
    }"#;
    assert!(
        mgr.parse_settings_json(valid_json).is_some(),
        "valid pump safety payload must be accepted"
    );

    // Invalid primary with forbidden pump voltage falls back to healthy .bak
    fs::write(
        &primary,
        r#"{"profiles":{"p1":{"id":"p1","name":"Bad","fan":{"manualPumpVoltage":1}}}}"#,
    )
    .expect("write unsafe primary");
    fs::write(
        &bak,
        r#"{"keyboardLayout":"safe-from-bak","profiles":{"p1":{"id":"p1","name":"Safe","fan":{"manualPumpVoltage":2}}}}"#,
    )
    .expect("write safe bak");

    let recovered = mgr
        .read_settings()
        .expect("read_settings must fall back to .bak on unsafe pump profile");
    assert_eq!(recovered.keyboard_layout, "safe-from-bak");

    // settings_to_json and write_settings must reject unsafe profiles & custom_fan_profiles
    let mut bad_prof_v12 = TccSettings::default();
    bad_prof_v12.profiles.insert(
        "p1".to_string(),
        r#"{"id":"p1","name":"P1","fan":{"manualPumpVoltage":1}}"#.to_string(),
    );
    assert!(matches!(
        mgr.settings_to_json(&bad_prof_v12),
        Err(ConfigError::Validation(_))
    ));
    assert!(matches!(
        mgr.write_settings(&bad_prof_v12),
        Err(ConfigError::Validation(_))
    ));

    let mut bad_prof_speed = TccSettings::default();
    bad_prof_speed.profiles.insert(
        "p1".to_string(),
        r#"{"id":"p1","name":"P1","fan":{"tablePump":[{"temp":50,"speed":4}]}}"#.to_string(),
    );
    assert!(matches!(
        mgr.settings_to_json(&bad_prof_speed),
        Err(ConfigError::Validation(_))
    ));
    assert!(matches!(
        mgr.write_settings(&bad_prof_speed),
        Err(ConfigError::Validation(_))
    ));

    let mut bad_fan_prof = TccSettings::default();
    bad_fan_prof.custom_fan_profiles.insert(
        "f1".to_string(),
        r#"{"tablePump":[{"temp":50,"speed":4}]}"#.to_string(),
    );
    assert!(matches!(
        mgr.settings_to_json(&bad_fan_prof),
        Err(ConfigError::Validation(_))
    ));
    assert!(matches!(
        mgr.write_settings(&bad_fan_prof),
        Err(ConfigError::Validation(_))
    ));
}
