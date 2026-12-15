// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use tempfile::TempDir;
use ucc_config::{
    convert_offline_import, detect_settings_schema_version, downgrade_settings_v1_2_to_v1_0,
    extract_settings_revocation_floor, merge_tcc, read_durable_revocation_floor,
    resolve_platform_paths, upgrade_settings_v1_0_to_v1_2, validate_settings_revocation_floor,
    validate_v1_2_migration_meta, ConfigError, ConfigManager, ConfigMigrationError,
    ConfigSchemaVersion, CustomFanProfile, MigrationGuardState, OfflineUserData, PathPlatform,
    UccProfile, UccSettings, CONFIG_SCHEMA_VERSION_KEY, CONFIG_V1_2_META_KEY, REVOCATION_FLOOR_KEY,
};

#[test]
fn merge_tcc_explicit_profiles_custom_fans_and_safety_validation() {
    let presets = BTreeMap::new();
    let empty_tcc = json!({});
    let empty_profiles = json!([]);

    // 1. Non-object settings.profiles
    assert!(matches!(
        merge_tcc(&json!({"profiles": []}), &empty_tcc, &empty_profiles, &presets),
        Err(ConfigError::Validation(msg)) if msg.contains("settings.profiles")
    ));

    // 2. Explicit profile display validation & float refreshRate normalization
    assert!(matches!(
        merge_tcc(
            &json!({"profiles": {"p1": {"display": "bad"}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("display settings")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"profiles": {"p1": {"display": {"refreshRate": 0}}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("refreshRate")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"profiles": {"p1": {"display": {"refreshRate": "60"}}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("refreshRate")
    ));
    let (merged_disp, _) = merge_tcc(
        &json!({
            "profiles": {
                "p1": {"display": {"refreshRate": -1.0}},
                "p2": {"display": {"refreshRate": 144.4}},
                "p3": {"display": {"refreshRate": null}}
            }
        }),
        &empty_tcc,
        &empty_profiles,
        &presets,
    )
    .expect("valid float/null display refresh rates");
    assert_eq!(merged_disp["profiles"]["p1"]["display"]["refreshRate"], -1);
    assert_eq!(merged_disp["profiles"]["p2"]["display"]["refreshRate"], 144);
    assert_eq!(merged_disp["profiles"]["p3"]["display"]["refreshRate"], -1);

    // 3. Explicit customFanProfiles object & array branches
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": {"   ": {"json": {}}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("key cannot be empty")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": {"f1": {"id": 123, "json": {}}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("expected string")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": {"f1": {"id": "other", "json": {}}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("does not match object key")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": {"f1": {"id": "f1"}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("Missing customFanProfiles.json")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": {"f1": {"id": "f1", "json": "{bad"}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("customFanProfiles.json string")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": {"f1": {"id": "f1", "json": 42}}}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("customFanProfiles.json value")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": 42}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("expected JSON object or array")
    ));
    assert!(matches!(
        merge_tcc(
            &json!({"customFanProfiles": [{"id": "  ", "json": {}}]}),
            &empty_tcc,
            &empty_profiles,
            &presets
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("Missing id")
    ));

    // Valid array + JSON-string entry
    let (merged_fans, _) = merge_tcc(
        &json!({
            "customFanProfiles": [
                {"id": " arr_fan ", "name": "Arr", "json": "{\"manualFanSpeed\": 50, \"manualPumpVoltage\": 2}"}
            ]
        }),
        &empty_tcc,
        &empty_profiles,
        &presets,
    )
    .expect("valid customFanProfiles array with json string");
    assert_eq!(merged_fans["customFanProfiles"]["arr_fan"]["id"], "arr_fan");

    // W23-12: Explicit array-form customFanProfiles entry may override a TCC-derived
    // `frixit-tcc-<id>` entry, while duplicate explicit IDs in the array are still rejected.
    let tcc_custom_fan_profiles = json!([
        {
            "id": "tcc_prof_1",
            "name": "TCC Profile",
            "fan": {
                "fanProfile": "Custom",
                "customFanCurve": {
                    "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 70}],
                    "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 70}]
                }
            }
        }
    ]);
    let (merged_override, _) = merge_tcc(
        &json!({
            "customFanProfiles": [
                {
                    "id": "frixit-tcc-tcc_prof_1",
                    "name": "Explicit UCC Override",
                    "json": {"manualFanSpeed": 65, "manualPumpVoltage": 3}
                }
            ]
        }),
        &empty_tcc,
        &tcc_custom_fan_profiles,
        &presets,
    )
    .expect("explicit array-form entry should override TCC-derived frixit-tcc-<id>");
    assert_eq!(
        merged_override["customFanProfiles"]["frixit-tcc-tcc_prof_1"]["name"],
        "Explicit UCC Override"
    );
    assert!(matches!(
        merge_tcc(
            &json!({
                "customFanProfiles": [
                    {"id": "dup_fan", "name": "A", "json": {"manualFanSpeed": 40}},
                    {"id": "dup_fan", "name": "B", "json": {"manualFanSpeed": 50}}
                ]
            }),
            &empty_tcc,
            &empty_profiles,
            &presets,
        ),
        Err(ConfigError::Validation(msg)) if msg.contains("Duplicate customFanProfiles entry id 'dup_fan'")
    ));

    // 4. Pump & fan safety validation error branches via merge_tcc
    let bad_fans: Vec<Value> = vec![
        json!({"manualPumpVoltage": 1}),
        json!({"manualFanSpeed": 101}),
        json!({"tablePump": [{"temp": 125, "speed": 2}]}),
        json!({"tablePump": [{"temp": 50, "speed": 1}, {"temp": 50, "speed": 2}]}),
        json!({"tablePump": [{"temp": 50, "speed": 4}]}),
        json!({"tablePump": [{"temp": 40, "speed": 3}, {"temp": 60, "speed": 2}]}),
        json!({"tableCPU": [{"temp": 125, "speed": 50}]}),
        json!({"tableCPU": [{"temp": 50, "speed": 30}, {"temp": 50, "speed": 60}]}),
        json!({"tableCPU": [{"temp": 50, "speed": "fast"}]}),
        json!({"tableCPU": [{"temp": 50, "speed": 101}]}),
        json!({"tableCPU": [{"temp": 40, "speed": 70}, {"temp": 60, "speed": 40}]}),
    ];
    for fan_cfg in bad_fans {
        let res = merge_tcc(
            &json!({"profiles": {"p1": {"fan": fan_cfg}}}),
            &empty_tcc,
            &empty_profiles,
            &presets,
        );
        assert!(
            matches!(res, Err(ConfigError::Validation(_))),
            "expected validation error for fan config: {fan_cfg}"
        );
    }

    // 5. Profile charging & NVIDIA bounds error branches
    for bad_profile in [
        json!({"chargeEndThreshold": 120}),
        json!({"charging": {"endThreshold": 120}}),
        json!({"nvidiaCTGPOffset": 999}),
        json!({"nvidiaDynamicBoostW": 99}),
    ] {
        let res = merge_tcc(
            &json!({"profiles": {"p1": bad_profile}}),
            &empty_tcc,
            &empty_profiles,
            &presets,
        );
        assert!(
            matches!(res, Err(ConfigError::Validation(_))),
            "expected validation error for profile: {bad_profile}"
        );
    }
}

#[test]
fn convert_offline_import_container_validation_branches() {
    let data = OfflineUserData {
        config: json!({
            "settings": {
                "activeMode": "office",
                "modes": {}
            }
        }),
        keyboard_colors: json!({"0": [10, 20, 30]}),
        lightbar: json!({}),
        gui_settings: json!({}),
    };
    let caps = json!({"zones": 1, "maxBrightness": 4, "leds": [0]});

    // Invalid customKeyboardProfiles
    assert!(matches!(
        convert_offline_import(&data, &json!({"customKeyboardProfiles": []}), &caps, None),
        Err(ConfigError::Validation(msg)) if msg.contains("customKeyboardProfiles")
    ));
    // Invalid profiles
    assert!(matches!(
        convert_offline_import(&data, &json!({"customKeyboardProfiles": {}, "profiles": []}), &caps, None),
        Err(ConfigError::Validation(msg)) if msg.contains("Invalid profiles")
    ));
    // Invalid stateMap
    assert!(matches!(
        convert_offline_import(&data, &json!({"profiles": {}, "stateMap": []}), &caps, None),
        Err(ConfigError::Validation(msg)) if msg.contains("Invalid stateMap")
    ));
}

#[test]
fn manager_validation_custom_fans_thresholds_and_quarantine() {
    // Global chargeStartThreshold out of bounds
    let s = UccSettings {
        charge_start_threshold: Some(105),
        ..Default::default()
    };
    assert!(matches!(
        ConfigManager::validate_settings(&s),
        Err(ConfigError::Validation(msg)) if msg.contains("charge start threshold")
    ));

    // Profile charging threshold out of bounds
    let mut s = UccSettings::default();
    let mut prof = UccProfile::new("p1", "Profile 1");
    prof.charging.start_threshold = Some(105);
    s.profiles.insert("p1".to_string(), prof);
    assert!(ConfigManager::validate_settings(&s).is_err());

    // Invalid v12MigrationMeta
    let mut s = UccSettings::default();
    s.extra
        .insert(CONFIG_V1_2_META_KEY.to_string(), json!("not_an_object"));
    assert!(matches!(
        ConfigManager::validate_settings(&s),
        Err(ConfigError::Validation(msg)) if msg.contains("v12MigrationMeta")
    ));

    // Custom fan profile validation branches
    let make_settings_with_fan = |key: &str, id: &str, fan_json: Value| -> UccSettings {
        let mut settings = UccSettings::default();
        let mut map = HashMap::new();
        map.insert(
            key.to_string(),
            CustomFanProfile {
                id: id.to_string(),
                name: "Test".to_string(),
                json: fan_json,
            },
        );
        settings.custom_fan_profiles = Some(map);
        settings
    };

    // Empty key
    assert!(
        ConfigManager::validate_settings(&make_settings_with_fan("   ", "f1", json!({}))).is_err()
    );
    // Mismatched id
    assert!(
        ConfigManager::validate_settings(&make_settings_with_fan("f1", "other", json!({})))
            .is_err()
    );
    // Valid JSON string
    assert!(ConfigManager::validate_settings(&make_settings_with_fan(
        "f1",
        "f1",
        json!("{\"manualFanSpeed\": 50, \"manualPumpVoltage\": 2}")
    ))
    .is_ok());

    let bad_fan_payloads: Vec<Value> = vec![
        json!("{bad"),
        json!("[]"),
        json!(123),
        json!({"manualPumpVoltage": "high"}),
        json!({"manualPumpVoltage": 1}),
        json!({"manualFanSpeed": "fast"}),
        json!({"manualFanSpeed": 101}),
        json!({"tablePump": "not_array"}),
        json!({"tablePump": ["not_obj"]}),
        json!({"tablePump": [{"temp": 130, "speed": 1}]}),
        json!({"tablePump": [{"temp": 50, "speed": 1}, {"temp": 40, "speed": 2}]}),
        json!({"tablePump": [{"temp": 50, "speed": "one"}]}),
        json!({"tablePump": [{"temp": 50, "speed": 4}]}),
        json!({"tablePump": [{"temp": 40, "speed": 3}, {"temp": 60, "speed": 1}]}),
        json!({"tableCPU": "not_array"}),
        json!({"tableCPU": ["not_obj"]}),
        json!({"tableCPU": [{"temp": "hot", "speed": 50}]}),
        json!({"tableCPU": [{"temp": 130, "speed": 50}]}),
        json!({"tableCPU": [{"temp": 50, "speed": 30}, {"temp": 50, "speed": 50}]}),
        json!({"tableCPU": [{"temp": 50, "speed": "fast"}]}),
        json!({"tableCPU": [{"temp": 50, "speed": 101}]}),
        json!({"tableCPU": [{"temp": 40, "speed": 70}, {"temp": 60, "speed": 30}]}),
    ];
    for payload in bad_fan_payloads {
        let res =
            ConfigManager::validate_settings(&make_settings_with_fan("f1", "f1", payload.clone()));
        assert!(
            matches!(res, Err(ConfigError::Validation(_))),
            "expected validation error for customFanProfiles payload: {payload}"
        );
    }

    // Load when ALL profiles are invalid -> should fail (not quarantine everything)
    let tmp = TempDir::new().expect("tempdir");
    let cfg_path = tmp.path().join("settings");
    let mut bad_only = UccSettings::default();
    let mut bad_prof = UccProfile::new("p1", "Profile 1");
    bad_prof.charging.start_threshold = Some(105);
    bad_only.profiles.clear();
    bad_only.profiles.insert("only_bad".to_string(), bad_prof);
    std::fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&bad_only).expect("serialize"),
    )
    .expect("write");
    let mgr = ConfigManager::with_custom_path(&cfg_path);
    assert!(mgr.load().is_err());

    // Deserialization errors in settings.rs for customFanProfiles
    let bad_obj: Result<UccSettings, _> = serde_json::from_value(json!({
        "customFanProfiles": {
            "f1": {"id": "f2", "name": "Mismatch", "json": {}}
        }
    }));
    assert!(bad_obj.is_err());
    let bad_arr: Result<UccSettings, _> = serde_json::from_value(json!({
        "customFanProfiles": [
            {"id": "  ", "name": "EmptyId", "json": {}}
        ]
    }));
    assert!(bad_arr.is_err());
}

#[test]
fn migration_revocation_floor_and_downgrade_edge_cases() {
    let mut s = UccSettings::default();
    s.extra.insert(REVOCATION_FLOOR_KEY.to_string(), json!(5));
    s.extra.insert(
        CONFIG_V1_2_META_KEY.to_string(),
        json!({ REVOCATION_FLOOR_KEY: 9 }),
    );
    assert_eq!(extract_settings_revocation_floor(&s), Some(9));

    // Invalid revocationFloor
    let mut bad_floor = UccSettings::default();
    bad_floor
        .extra
        .insert(REVOCATION_FLOOR_KEY.to_string(), json!("five"));
    assert!(matches!(
        validate_settings_revocation_floor(&bad_floor),
        Err(ConfigMigrationError::InvalidJson(_))
    ));

    // Invalid schemaVersion type in settings
    let mut bad_schema = UccSettings::default();
    bad_schema
        .extra
        .insert(CONFIG_SCHEMA_VERSION_KEY.to_string(), json!(12));
    assert!(matches!(
        detect_settings_schema_version(&bad_schema),
        Err(ConfigMigrationError::UnsupportedSchemaVersion(_))
    ));

    // validate_v1_2_migration_meta error branches
    assert!(matches!(
        validate_v1_2_migration_meta(&json!("bad")),
        Err(ConfigMigrationError::InvalidJson(_))
    ));
    assert!(validate_v1_2_migration_meta(&json!({"originalSchemaVersion": null})).is_ok());
    assert!(matches!(
        validate_v1_2_migration_meta(&json!({"originalSchemaVersion": "1.2"})),
        Err(ConfigMigrationError::UnsupportedSchemaVersion(_))
    ));
    assert!(matches!(
        validate_v1_2_migration_meta(&json!({"originalSchemaVersion": 123})),
        Err(ConfigMigrationError::UnsupportedSchemaVersion(_))
    ));
    assert!(matches!(
        validate_v1_2_migration_meta(&json!({ REVOCATION_FLOOR_KEY: "bad" })),
        Err(ConfigMigrationError::InvalidJson(_))
    ));

    // upgrade_settings_v1_0_to_v1_2 preserving existing meta floor
    let mut v10_with_meta = UccSettings::default();
    v10_with_meta.extra.insert(
        CONFIG_V1_2_META_KEY.to_string(),
        json!({ REVOCATION_FLOOR_KEY: 7 }),
    );
    let (upgraded, rep) = upgrade_settings_v1_0_to_v1_2(&v10_with_meta).expect("upgrade");
    assert_eq!(rep.to, ConfigSchemaVersion::V1_2);
    assert_eq!(
        upgraded.extra[CONFIG_V1_2_META_KEY][REVOCATION_FLOOR_KEY],
        7
    );

    // downgrade blocked by embedded floor < guard.durable_revocation_floor
    let guard = MigrationGuardState {
        has_torn_journal: false,
        durable_revocation_floor: 10,
        target_revocation_floor: 10,
    };
    let mut low_floor = upgraded.clone();
    low_floor
        .extra
        .insert(REVOCATION_FLOOR_KEY.to_string(), json!(3));
    low_floor.extra.insert(
        CONFIG_V1_2_META_KEY.to_string(),
        json!({ REVOCATION_FLOOR_KEY: 3 }),
    );
    assert!(matches!(
        downgrade_settings_v1_2_to_v1_0(&low_floor, &guard),
        Err(
            ConfigMigrationError::DowngradeBlockedRevocationFloorRollback {
                durable_floor: 10,
                target_floor: 3,
            }
        )
    ));

    // downgrade on V1_0 with leftover v12MigrationMeta lifts meta floor to top-level
    let mut v10_leftover = UccSettings::default();
    v10_leftover.extra.insert(
        CONFIG_V1_2_META_KEY.to_string(),
        json!({ REVOCATION_FLOOR_KEY: 12 }),
    );
    let (downgraded, rep) =
        downgrade_settings_v1_2_to_v1_0(&v10_leftover, &guard).expect("downgrade");
    assert!(rep.changed);
    assert!(!downgraded.extra.contains_key(CONFIG_V1_2_META_KEY));
    assert_eq!(downgraded.extra[REVOCATION_FLOOR_KEY], 12);

    // read_durable_revocation_floor sidecar cases
    let tmp = TempDir::new().expect("tempdir");
    assert_eq!(
        read_durable_revocation_floor(&tmp.path().join("absent.json")).expect("missing"),
        None
    );
    let non_int = tmp.path().join("non_int.json");
    std::fs::write(&non_int, r#"{"revocationFloor": "abc"}"#).expect("write");
    assert!(matches!(
        read_durable_revocation_floor(&non_int),
        Err(ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(
            _
        ))
    ));
    let missing_field = tmp.path().join("missing_field.json");
    std::fs::write(&missing_field, r#"{"other": 1}"#).expect("write");
    assert!(matches!(
        read_durable_revocation_floor(&missing_field),
        Err(ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(
            _
        ))
    ));
    let both_fields = tmp.path().join("both.json");
    std::fs::write(
        &both_fields,
        r#"{"revocationFloor": 4, "durable_revocation_floor": 11}"#,
    )
    .expect("write");
    assert_eq!(
        read_durable_revocation_floor(&both_fields).expect("both"),
        Some(11)
    );

    #[cfg(unix)]
    {
        let link_path = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&both_fields, &link_path).expect("symlink");
        assert!(matches!(
            read_durable_revocation_floor(&link_path),
            Err(ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(
                _
            ))
        ));
    }
}

#[test]
fn platform_paths_windows_unc_and_device_paths() {
    let paths = resolve_platform_paths(PathPlatform::Windows, |k| match k {
        "ProgramData" => Some(r"\\?\C:\ProgramData".to_string()),
        "APPDATA" => Some(r"\\server\share\Roaming".to_string()),
        "LOCALAPPDATA" => Some(r"\\.\C:\Local".to_string()),
        _ => None,
    });
    assert!(paths
        .system_config_dir
        .to_string_lossy()
        .contains("ProgramData"));
    assert!(paths.user_config_dir.to_string_lossy().contains("share"));
    assert!(paths.runtime_dir.to_string_lossy().contains("ProgramData"));
}
