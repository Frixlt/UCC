// SPDX-License-Identifier: GPL-3.0-or-later

//! Round-trip and guard tests for `v1.0 ↔ v1.2` reversible configuration migration (`M16.MIGRATE`).

use serde_json::json;
use ucc_config::{
    detect_settings_schema_version, downgrade_settings_json_v1_2_to_v1_0,
    downgrade_settings_v1_2_to_v1_0, upgrade_settings_json_v1_0_to_v1_2,
    upgrade_settings_v1_0_to_v1_2, ConfigMigrationError, ConfigSchemaVersion, MigrationGuardState,
    UccSettings, CONFIG_SCHEMA_VERSION_KEY, CONFIG_V1_2_META_KEY,
};

#[test]
fn upgrade_and_explicit_downgrade_v1_0_to_v1_2_roundtrip_is_lossless() {
    let mut v1_0 = UccSettings {
        keyboard_layout: Some("frixit-mechrevo".to_string()),
        fan_control_enabled: Some(true),
        sensor_data_collection: Some(false),
        ..Default::default()
    };
    v1_0.extra.insert(
        "vendorCustomFlag".to_string(),
        json!({ "enabled": true, "level": 3 }),
    );

    assert_eq!(
        detect_settings_schema_version(&v1_0).unwrap(),
        ConfigSchemaVersion::V1_0
    );

    let (v1_2, up_report) = upgrade_settings_v1_0_to_v1_2(&v1_0).expect("upgrade should succeed");
    assert_eq!(up_report.from, ConfigSchemaVersion::V1_0);
    assert_eq!(up_report.to, ConfigSchemaVersion::V1_2);
    assert!(up_report.changed);
    assert_eq!(up_report.preserved_extra_keys, 1);
    assert_eq!(
        detect_settings_schema_version(&v1_2).unwrap(),
        ConfigSchemaVersion::V1_2
    );
    assert_eq!(
        v1_2.extra.get(CONFIG_SCHEMA_VERSION_KEY),
        Some(&json!("1.2"))
    );
    assert!(v1_2.extra.contains_key(CONFIG_V1_2_META_KEY));
    assert_eq!(
        v1_2.extra.get("vendorCustomFlag"),
        Some(&json!({ "enabled": true, "level": 3 }))
    );

    // Upgrade is idempotent when already at v1.2.
    let (v1_2_again, idem_report) =
        upgrade_settings_v1_0_to_v1_2(&v1_2).expect("idempotent upgrade");
    assert!(!idem_report.changed);
    assert_eq!(v1_2_again, v1_2);

    // Explicit downgrade back to v1.0 restores the original v1.0 document cleanly.
    let (roundtripped, down_report) =
        downgrade_settings_v1_2_to_v1_0(&v1_2, &MigrationGuardState::clean(42))
            .expect("explicit downgrade should succeed");
    assert_eq!(down_report.from, ConfigSchemaVersion::V1_2);
    assert_eq!(down_report.to, ConfigSchemaVersion::V1_0);
    assert!(down_report.changed);
    assert_eq!(down_report.preserved_extra_keys, 1);
    assert_eq!(roundtripped, v1_0);
}

#[test]
fn downgrade_blocked_on_torn_journal_or_revocation_floor_rollback() {
    let v1_0 = UccSettings::default();
    let (v1_2, _) = upgrade_settings_v1_0_to_v1_2(&v1_0).expect("upgrade");

    let torn_guard = MigrationGuardState {
        has_torn_journal: true,
        durable_revocation_floor: 10,
        target_revocation_floor: 10,
    };
    assert_eq!(
        downgrade_settings_v1_2_to_v1_0(&v1_2, &torn_guard),
        Err(ConfigMigrationError::DowngradeBlockedTornJournal)
    );

    let rollback_guard = MigrationGuardState {
        has_torn_journal: false,
        durable_revocation_floor: 15,
        target_revocation_floor: 12,
    };
    assert_eq!(
        downgrade_settings_v1_2_to_v1_0(&v1_2, &rollback_guard),
        Err(
            ConfigMigrationError::DowngradeBlockedRevocationFloorRollback {
                durable_floor: 15,
                target_floor: 12,
            }
        )
    );
}

#[test]
fn json_roundtrip_and_unknown_schema_rejection() {
    let raw_v1_0 = r#"{
        "keyboardLayout": "iso",
        "fanControlEnabled": true,
        "customUserKey": [1, 2, 3]
    }"#;

    let (v1_2_json, up) = upgrade_settings_json_v1_0_to_v1_2(raw_v1_0).expect("json upgrade");
    assert_eq!(up.to, ConfigSchemaVersion::V1_2);
    assert!(v1_2_json.contains(r#""schemaVersion": "1.2""#));

    let (v1_0_json, down) =
        downgrade_settings_json_v1_2_to_v1_0(&v1_2_json, &MigrationGuardState::clean(1))
            .expect("json downgrade");
    assert_eq!(down.to, ConfigSchemaVersion::V1_0);
    assert!(!v1_0_json.contains("schemaVersion"));
    assert!(v1_0_json.contains("customUserKey"));

    let unknown = r#"{"schemaVersion": "9.9", "fanControlEnabled": true}"#;
    assert_eq!(
        upgrade_settings_json_v1_0_to_v1_2(unknown),
        Err(ConfigMigrationError::UnsupportedSchemaVersion(
            "9.9".to_string()
        ))
    );
}
