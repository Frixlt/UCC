// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 4 deterministic integration tests for `ucc-config` covering remaining
//! uncovered branches in `error.rs`, `settings.rs`, `manager.rs`, `migration.rs`,
//! and `persistence.rs` using `TempDir` (zero host I/O).

mod common;

use std::fs;
use std::path::PathBuf;

use serde_json::{json, Value};
use tempfile::TempDir;
use ucc_config::create_default_settings;
use ucc_config::error::ConfigError;
use ucc_config::manager::{user_config_path, ConfigManager};
use ucc_config::migration::{
    downgrade_settings_v1_2_to_v1_0, read_durable_revocation_floor, upgrade_settings_v1_0_to_v1_2,
    ConfigMigrationError, MigrationGuardState, CONFIG_V1_2_META_KEY, REVOCATION_FLOOR_KEY,
};
use ucc_config::persistence::write_atomic_with_gate;
use ucc_config::settings::UccSettings;

#[test]
fn config_error_is_durability_uncertain_classifies_variants() {
    let uncertain = ConfigError::DurabilityUncertain {
        path: PathBuf::from("/mock/settings.json"),
        source: std::io::Error::other("injected dir fsync failure"),
    };
    assert!(uncertain.is_durability_uncertain());

    assert!(!ConfigError::ReadOnlyPreview.is_durability_uncertain());
    assert!(!ConfigError::Validation("bad".into()).is_durability_uncertain());
    assert!(!ConfigError::PermissionDenied("denied".into()).is_durability_uncertain());
    assert!(!ConfigError::Io(std::io::Error::other("io")).is_durability_uncertain());
}

#[test]
fn settings_custom_fan_profiles_rejects_empty_and_whitespace_object_keys() {
    for bad_key in ["", "   "] {
        let raw = json!({
            "stateMap": { "power_ac": "default" },
            "customFanProfiles": {
                bad_key: {
                    "name": "Unnamed",
                    "json": {}
                }
            }
        })
        .to_string();
        let err = serde_json::from_str::<UccSettings>(&raw)
            .expect_err("empty/whitespace customFanProfiles key must be rejected");
        assert!(
            err.to_string()
                .contains("customFanProfiles object key cannot be empty"),
            "unexpected error for key {bad_key:?}: {err}"
        );
    }
}

#[test]
fn manager_validate_settings_rejects_invalid_custom_fan_pump_temp() {
    let raw = json!({
        "stateMap": { "power_ac": "default" },
        "customFanProfiles": {
            "custom-pump": {
                "id": "custom-pump",
                "name": "Custom Pump",
                "json": {
                    "tablePump": [
                        { "temp": "not-a-number", "speed": 40 }
                    ]
                }
            }
        }
    })
    .to_string();
    let settings: UccSettings =
        serde_json::from_str(&raw).expect("settings with invalid pump temp deserializes");
    let err = ConfigManager::validate_settings(&settings)
        .expect_err("non-numeric customFanProfiles tablePump temp must fail validation");
    assert!(
        matches!(err, ConfigError::Validation(ref msg) if msg.contains("customFanProfiles.custom-pump.tablePump temp")),
        "unexpected validation error: {err:?}"
    );
}

#[test]
fn manager_save_with_gate_and_write_atomic_with_gate_commit_and_abort() {
    let _guard = common::lock_env();
    let _preview = common::EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");

    let dir = TempDir::new().expect("tempdir");
    let target = dir.path().join("settings.json");
    let manager = ConfigManager::with_custom_path(&target);
    let settings = create_default_settings();

    // Gate returns false -> returns Ok(None) and does not create target file (manager.rs:886, persistence.rs:1033).
    let aborted = manager
        .save_with_gate(&settings, || false)
        .expect("save_with_gate with false gate should return Ok(None)");
    assert_eq!(aborted, None);
    assert!(
        !target.exists(),
        "aborted save_with_gate must not create target file"
    );

    // Gate returns true -> commits atomically and returns Ok(Some(target)) (manager.rs:882-884).
    let committed = manager
        .save_with_gate(&settings, || true)
        .expect("save_with_gate with true gate should succeed");
    assert_eq!(committed.as_deref(), Some(target.as_path()));
    assert!(target.is_file(), "committed target file must exist");

    // Direct write_atomic_with_gate with false gate leaves existing content intact.
    let original = fs::read(&target).expect("read committed settings");
    let wrote = write_atomic_with_gate(&target, br#"{"replaced":true}"#, || false)
        .expect("write_atomic_with_gate false gate returns Ok(false)");
    assert!(!wrote);
    assert_eq!(
        fs::read(&target).expect("read target after aborted gate"),
        original,
        "aborted write_atomic_with_gate must not overwrite target"
    );
}

#[cfg(not(windows))]
#[test]
fn manager_user_config_path_falls_back_to_home_when_xdg_unset_or_relative() {
    let _guard = common::lock_env();
    let dir = TempDir::new().expect("tempdir");
    let fake_home = dir.path().join("home_user");
    fs::create_dir_all(fake_home.join(".config/ucc")).expect("create fake ~/.config/ucc");

    let _xdg = common::EnvVarGuard::set("XDG_CONFIG_HOME", "relative/xdg/path");
    let _home = common::EnvVarGuard::set("HOME", &fake_home);

    let resolved = user_config_path().expect("user_config_path should fall back to HOME");
    assert!(
        resolved.starts_with(fake_home.join(".config")),
        "expected path under fake HOME/.config, got {}",
        resolved.display()
    );
}

#[cfg(windows)]
#[test]
fn manager_user_config_path_falls_back_to_userprofile_when_appdata_relative() {
    let _guard = common::lock_env();
    let dir = TempDir::new().expect("tempdir");
    let fake_profile = dir.path().join("profile_user");
    fs::create_dir_all(
        fake_profile
            .join("AppData")
            .join("Roaming")
            .join("ucc-rusted"),
    )
    .expect("create fake AppData/Roaming/ucc-rusted");

    let _appdata = common::EnvVarGuard::set("APPDATA", r"relative\appdata\path");
    let _profile = common::EnvVarGuard::set("USERPROFILE", &fake_profile);

    let resolved = user_config_path().expect("user_config_path should fall back to USERPROFILE");
    assert!(
        resolved.starts_with(
            fake_profile
                .join("AppData")
                .join("Roaming")
                .join("ucc-rusted")
        ),
        "expected path under fake USERPROFILE\\AppData\\Roaming\\ucc-rusted, got {}",
        resolved.display()
    );
}

#[test]
fn migration_read_durable_revocation_floor_invalid_json_and_single_key_variants() {
    let dir = TempDir::new().expect("tempdir");

    // Invalid JSON -> DowngradeBlockedUnavailableTrustFloor (migration.rs:218-222).
    let invalid_path = dir.path().join("bad_trust_floor.json");
    fs::write(&invalid_path, b"{not valid json").expect("write invalid json");
    let err = read_durable_revocation_floor(&invalid_path)
        .expect_err("invalid JSON trust floor file must fail");
    assert!(
        matches!(
            err,
            ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(ref msg)
                if msg.contains("invalid JSON")
        ),
        "unexpected error: {err:?}"
    );

    // Only `revocationFloor` present -> hits (Some(a), None) at migration.rs:239.
    let only_rf_path = dir.path().join("only_rf.json");
    fs::write(
        &only_rf_path,
        json!({ REVOCATION_FLOOR_KEY: 4 }).to_string(),
    )
    .expect("write only revocationFloor");
    assert_eq!(
        read_durable_revocation_floor(&only_rf_path).expect("read only revocationFloor"),
        Some(4)
    );

    // Only `durable_revocation_floor` present -> hits (None, Some(a)) at migration.rs:239.
    let only_durable_path = dir.path().join("only_durable.json");
    fs::write(
        &only_durable_path,
        json!({ "durable_revocation_floor": 7 }).to_string(),
    )
    .expect("write only durable_revocation_floor");
    assert_eq!(
        read_durable_revocation_floor(&only_durable_path)
            .expect("read only durable_revocation_floor"),
        Some(7)
    );
}

#[test]
fn migration_downgrade_v1_2_to_v1_0_preserves_higher_meta_revocation_floor() {
    let base = create_default_settings();
    let (mut upgraded, _) = upgrade_settings_v1_0_to_v1_2(&base).expect("upgrade to v1.2");

    // Set meta revocationFloor higher than top-level revocationFloor so downgrade preserves
    // the higher meta floor (migration.rs:444-452).
    if let Some(meta) = upgraded
        .extra
        .get_mut(CONFIG_V1_2_META_KEY)
        .and_then(Value::as_object_mut)
    {
        meta.insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(9));
    }
    upgraded
        .extra
        .insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(3));

    let guard = MigrationGuardState::clean(3);
    let (downgraded, report) =
        downgrade_settings_v1_2_to_v1_0(&upgraded, &guard).expect("downgrade v1.2 -> v1.0");
    assert!(report.changed);
    assert_eq!(
        downgraded
            .extra
            .get(REVOCATION_FLOOR_KEY)
            .and_then(Value::as_u64),
        Some(9),
        "downgrade must preserve higher meta revocationFloor"
    );

    // Also test when top-level revocationFloor is already higher than meta floor.
    let (mut upgraded_hi, _) = upgrade_settings_v1_0_to_v1_2(&base).expect("upgrade hi");
    if let Some(meta) = upgraded_hi
        .extra
        .get_mut(CONFIG_V1_2_META_KEY)
        .and_then(Value::as_object_mut)
    {
        meta.insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(4));
    }
    upgraded_hi
        .extra
        .insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(12));

    let (downgraded_hi, _) =
        downgrade_settings_v1_2_to_v1_0(&upgraded_hi, &guard).expect("downgrade hi");
    assert_eq!(
        downgraded_hi
            .extra
            .get(REVOCATION_FLOOR_KEY)
            .and_then(Value::as_u64),
        Some(12),
        "existing higher top-level revocationFloor must not be lowered"
    );
}
