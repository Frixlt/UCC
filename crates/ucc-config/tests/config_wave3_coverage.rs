// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 3 deterministic integration tests for `ucc-config` covering:
//! - `persistence.rs` directory-anchored nofollow open error paths (invalid path, ENOENT, EACCES,
//!   non-regular file), symlink-parent rejection on `write_atomic`, and `cleanup_temp_files`
//!   skipping malformed temp filenames without numeric PIDs.
//! - `import.rs` `read_tcc_fan_presets` archive validation, `merge_tcc` custom fan profile ID
//!   handling with populated profiles, and `write_offline_import_bundle` atomic write behavior.
//! - `legacy.rs` `SettingsManager::read_settings` primary I/O error propagation and `.bak` recovery.
//! - `manager.rs` `validate_settings` charging-threshold validation failure.
//! - `platform_paths.rs` Windows device-prefix (`\\?\` and `\\.\`) path recognition.
//! - `migration.rs` v1.0-with-stale-v1.2-metadata downgrade preserving revocation floor.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;

use serde_json::{json, Value};
use tempfile::TempDir;
use ucc_config::create_default_settings;
use ucc_config::error::ConfigError;
use ucc_config::import::{
    merge_tcc, read_tcc_fan_presets, write_offline_import_bundle, OfflineImportOutput,
};
use ucc_config::legacy::SettingsManager;
use ucc_config::manager::ConfigManager;
use ucc_config::migration::{
    downgrade_settings_v1_2_to_v1_0, MigrationGuardState, CONFIG_V1_2_META_KEY,
    REVOCATION_FLOOR_KEY,
};
#[cfg(unix)]
use ucc_config::persistence::cleanup_temp_files;
#[cfg(unix)]
use ucc_config::persistence::write_atomic;
use ucc_config::platform_paths::{resolve_platform_paths, PathPlatform};

#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};

#[cfg(unix)]
#[test]
fn open_nofollow_read_rejects_root_path_without_file_name() {
    // Path "/" has no file_name(), hitting InvalidInput in open_nofollow_read_unix.
    let err = read_tcc_fan_presets(Path::new("/"))
        .expect_err("root path without file_name must be rejected");
    match err {
        ConfigError::Io(io_err) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::InvalidInput);
        }
        other => panic!("expected InvalidInput Io error, got {other:?}"),
    }
}

#[test]
fn open_nofollow_read_returns_not_found_for_missing_archive() {
    let dir = TempDir::new().expect("tempdir");
    let missing = dir.path().join("does-not-exist.asar");
    let err = read_tcc_fan_presets(&missing).expect_err("missing archive must fail with ENOENT");
    match err {
        ConfigError::Io(io_err) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected NotFound Io error, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn open_nofollow_read_rejects_directory_as_non_regular_file() {
    let dir = TempDir::new().expect("tempdir");
    let subdir = dir.path().join("not_a_regular_file");
    fs::create_dir(&subdir).expect("create subdir");

    let err = read_tcc_fan_presets(&subdir)
        .expect_err("opening a directory as an archive must be rejected");
    assert!(
        matches!(err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for non-regular file, got {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn open_nofollow_read_maps_eacces_on_unreadable_file() {
    // Only meaningful when running as non-root (root bypasses 0o000 read checks).
    if nix::unistd::geteuid().is_root() {
        let env_truthy = |name: &str| {
            std::env::var(name).ok().is_some_and(|v| {
                let trimmed = v.trim();
                !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("0")
                    && !trimmed.eq_ignore_ascii_case("false")
            })
        };
        assert!(
            !env_truthy("CI") && !env_truthy("UCC_REQUIRE_NON_ROOT_TESTS"),
            "open_nofollow_read_maps_eacces_on_unreadable_file cannot be skipped under CI=1 or UCC_REQUIRE_NON_ROOT_TESTS=1"
        );
        eprintln!("skipping open_nofollow_read_maps_eacces_on_unreadable_file: running as root");
        return;
    }

    let dir = TempDir::new().expect("tempdir");
    let file_path = dir.path().join("locked.asar");
    fs::write(&file_path, b"not-readable").expect("write locked file");
    fs::set_permissions(&file_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let err = read_tcc_fan_presets(&file_path)
        .expect_err("unreadable file must fail with PermissionDenied");

    // Restore permissions so TempDir cleanup always succeeds.
    let _ = fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600));

    assert!(
        matches!(err, ConfigError::PermissionDenied(_)),
        "expected PermissionDenied for 0o000 file, got {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn write_atomic_rejects_symlink_target_inside_symlink_parent_directory() {
    let dir = TempDir::new().expect("tempdir");
    let real_dir = dir.path().join("real_cfg");
    fs::create_dir(&real_dir).expect("create real_dir");

    let real_target = real_dir.join("settings.json");
    fs::write(&real_target, b"{}").expect("write real target");

    let in_dir_link = real_dir.join("settings_link.json");
    symlink(&real_target, &in_dir_link).expect("create in-dir symlink");

    let sym_parent = dir.path().join("sym_cfg");
    symlink(&real_dir, &sym_parent).expect("create symlink parent");

    let via_sym_parent = sym_parent.join("settings_link.json");
    let err = write_atomic(&via_sym_parent, br#"{"ok":true}"#)
        .expect_err("write_atomic must reject symlink target inside symlink parent");
    assert!(
        matches!(err, ConfigError::PermissionDenied(ref msg) if msg.contains("parent directory")),
        "expected symlink parent PermissionDenied error, got {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn cleanup_temp_files_skips_malformed_temp_names_without_pid_and_removes_dead_pid() {
    let dir = TempDir::new().expect("tempdir");
    let malformed = dir.path().join(".settings.json.tmp.not_a_pid");
    let dead_pid = dir.path().join(".settings.json.tmp.99999999.1");
    let regular = dir.path().join("settings.json");

    fs::write(&malformed, b"malformed").expect("write malformed temp");
    fs::write(&dead_pid, b"dead").expect("write dead pid temp");
    fs::write(&regular, b"{}").expect("write regular");

    let removed = cleanup_temp_files(dir.path()).expect("cleanup_temp_files");
    assert_eq!(removed, 1, "only dead-PID temp file should be removed");
    assert!(
        malformed.exists(),
        "temp file without parseable PID must be skipped"
    );
    assert!(!dead_pid.exists(), "dead-PID temp file must be removed");
    assert!(regular.exists(), "regular config file must remain intact");
}

#[test]
fn legacy_read_settings_propagates_io_error_when_primary_missing_and_no_backup() {
    let dir = TempDir::new().expect("tempdir");
    let missing_path = dir.path().join("legacy_settings.json");
    let legacy = SettingsManager::new(&missing_path);

    let err = legacy
        .read_settings()
        .expect_err("missing primary without backup must return Io error");
    match err {
        ConfigError::Io(io_err) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected NotFound Io error, got {other:?}"),
    }
}

#[test]
fn legacy_read_settings_recovers_from_bak_when_primary_missing() {
    let dir = TempDir::new().expect("tempdir");
    let primary = dir.path().join("legacy_settings.json");
    let backup = dir.path().join("legacy_settings.json.bak");
    fs::write(
        &backup,
        r#"{"stateMap":{"power_ac":"p1","power_bat":"p2"},"chargingProfile":"stationary"}"#,
    )
    .expect("write backup");

    let legacy = SettingsManager::new(&primary);
    let loaded = legacy
        .read_settings()
        .expect("should recover from .bak when primary is missing");
    assert_eq!(
        loaded.state_map.get("power_ac").map(String::as_str),
        Some("p1")
    );
    assert_eq!(loaded.charging_profile.as_deref(), Some("stationary"));
}

#[test]
fn config_manager_validate_settings_rejects_invalid_profile_charging_thresholds() {
    let mut settings = create_default_settings();
    let first = settings
        .profiles
        .values_mut()
        .next()
        .expect("default settings must contain at least one profile");
    first.charging.start_threshold = Some(85);
    first.charging.end_threshold = Some(80);

    let err = ConfigManager::validate_settings(&settings)
        .expect_err("start_threshold >= end_threshold must fail validation");
    assert!(
        matches!(
            err,
            ConfigError::Validation(_) | ConfigError::CoreValidation(_)
        ),
        "expected validation error, got {err:?}"
    );
}

#[test]
fn platform_paths_recognizes_windows_extended_and_device_prefixes() {
    let paths = resolve_platform_paths(PathPlatform::Windows, |key| match key {
        "APPDATA" => Some(r"\\?\C:\Users\Alice\AppData\Roaming".to_string()),
        "PROGRAMDATA" => Some(r"\\.\C:\ProgramData".to_string()),
        _ => None,
    });
    assert_eq!(
        paths.user_config_dir,
        PathBuf::from(r"\\?\C:\Users\Alice\AppData\Roaming").join("ucc-rusted")
    );
    assert_eq!(
        paths.system_settings_file,
        PathBuf::from(r"\\.\C:\ProgramData")
            .join("ucc-rusted")
            .join("settings.json")
    );
    assert_eq!(
        paths.runtime_dir,
        PathBuf::from(r"\\.\C:\ProgramData")
            .join("ucc-rusted")
            .join("run")
    );
}

#[test]
fn downgrade_v1_0_with_stale_v1_2_meta_preserves_revocation_floor() {
    let mut settings = create_default_settings();
    // Keep schemaVersion absent (v1.0) while embedding stale v1.2 migration metadata
    // with a higher revocationFloor than the top-level key.
    settings.extra.insert(
        CONFIG_V1_2_META_KEY.to_string(),
        json!({
            "migratedFrom": "1.0",
            "migratedTo": "1.2",
            REVOCATION_FLOOR_KEY: 5
        }),
    );
    settings
        .extra
        .insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(2));

    let guard = MigrationGuardState::clean(2);
    let (downgraded, report) =
        downgrade_settings_v1_2_to_v1_0(&settings, &guard).expect("downgrade should succeed");
    assert!(report.changed, "removing stale v1.2 metadata marks changed");
    assert!(!downgraded.extra.contains_key(CONFIG_V1_2_META_KEY));
    assert_eq!(
        downgraded
            .extra
            .get(REVOCATION_FLOOR_KEY)
            .and_then(Value::as_u64),
        Some(5),
        "higher revocation floor from stale metadata must be preserved"
    );

    // Also verify when top-level floor is already higher than meta floor.
    let mut settings_hi = create_default_settings();
    settings_hi.extra.insert(
        CONFIG_V1_2_META_KEY.to_string(),
        json!({
            "migratedFrom": "1.0",
            "migratedTo": "1.2",
            REVOCATION_FLOOR_KEY: 3
        }),
    );
    settings_hi
        .extra
        .insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(7));
    let (downgraded_hi, _) =
        downgrade_settings_v1_2_to_v1_0(&settings_hi, &guard).expect("downgrade hi should succeed");
    assert_eq!(
        downgraded_hi
            .extra
            .get(REVOCATION_FLOOR_KEY)
            .and_then(Value::as_u64),
        Some(7),
        "existing higher revocation floor must not decrease"
    );
}

#[test]
fn merge_tcc_handles_custom_fan_object_without_id_and_populated_profiles() {
    let settings = json!({
        "stateMap": { "power_ac": "balanced", "power_bat": "balanced" },
        "customFanProfiles": {
            "no-id-entry": {
                "name": "No ID Entry",
                "json": {
                    "tableCPU": [
                        { "temp": 45, "speed": 20 },
                        { "temp": 85, "speed": 80 }
                    ]
                }
            }
        },
        "profiles": {
            "balanced": {
                "id": "balanced",
                "name": "Balanced",
                "cpu": { "governor": "powersave" },
                "fan": {
                    "fanProfile": "Balanced",
                    "useControl": true,
                    "minimumFanspeed": 10,
                    "maximumFanspeed": 90,
                    "offsetFanspeed": 0
                }
            }
        }
    });

    let (merged, report) =
        merge_tcc(&settings, &json!({}), &json!([]), &BTreeMap::new()).expect("merge_tcc succeeds");
    assert!(merged["customFanProfiles"]["no-id-entry"].is_object());
    assert!(merged["profiles"]["balanced"].is_object());
    assert!(report["profiles"].is_object());
}

#[test]
fn write_offline_import_bundle_atomically_writes_all_files() {
    let dir = TempDir::new().expect("tempdir");
    let out_dir = dir.path().join("bundle_out");
    let output = OfflineImportOutput {
        settings: json!({ "stateMap": { "power_ac": "default" } }),
        report: json!({ "profiles": {} }),
        pending: json!({ "items": [] }),
    };
    let prefs = json!({ "theme": "dark" });

    write_offline_import_bundle(&out_dir, &output, &prefs)
        .expect("write_offline_import_bundle succeeds");

    assert!(out_dir.join("settings").is_file());
    assert!(out_dir.join("report.json").is_file());
    assert!(out_dir.join("pending.json").is_file());
    assert!(out_dir.join("desktop-preferences.json").is_file());
}
