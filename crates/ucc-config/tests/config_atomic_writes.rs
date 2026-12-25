// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use ucc_config::{ConfigManager, SettingsManager, UccSettings};

#[test]
fn accepts_keyboard_states_duplicate_from_cpp_writer() {
    let parsed =
        UccSettings::from_json(r#"{"keyboardBacklightStates":[],"keyboardBacklightStates":[]}"#);
    assert!(parsed.is_ok(), "{parsed:?}");
}

#[test]
fn gui_loader_recovers_from_cpp_backup() {
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("settings");
    fs::write(&primary, "{truncated").unwrap();
    fs::write(dir.path().join("settings.backup"), r#"{"fahrenheit":true}"#).unwrap();
    let recovered = ConfigManager::with_custom_path(&primary).load().unwrap();
    assert_eq!(recovered.fahrenheit, Some(true));
}

#[test]
fn legacy_manager_preserves_ycbcr_port_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings");
    let data =
        serde_json::json!({"ycbcr420Workaround":[{"eDP-1":true,"HDMI-A-1":false},{"DP-1":true}]});
    fs::write(&path, data.to_string()).unwrap();
    let manager = SettingsManager::new(&path);
    let settings = manager.read_settings().unwrap();
    manager.write_settings(&settings).unwrap();
    let stored: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(stored["ycbcr420Workaround"], data["ycbcr420Workaround"]);
}

#[test]
fn config_manager_roundtrips_126_zone_and_host_settings() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed_settings");
    let target = dir.path().join("settings");
    ConfigManager::with_custom_path(&seed)
        .save(&ucc_config::create_default_settings())
        .unwrap();
    let (mut loaded, _) = ConfigManager::load_with_recovery(&seed).unwrap();
    loaded.keyboard_backlight_states = Some(vec![
        ucc_core::KeyboardBacklightState {
            brightness: 31,
            red: 180,
            green: 0,
            blue: 220,
        };
        126
    ]);
    ConfigManager::with_custom_path(&target)
        .save(&loaded)
        .unwrap();
    let (reloaded, recovered) = ConfigManager::load_with_recovery(&target).unwrap();
    assert!(!recovered);
    assert_eq!(
        reloaded.keyboard_backlight_states.as_ref().map(Vec::len),
        Some(126)
    );
}

#[test]
fn config_manager_roundtrips_126_zone_fixture_in_tempdir() {
    use ucc_config::{create_default_settings, CustomKeyboardProfile};

    let dir = tempfile::tempdir().expect("create tempdir");
    let target = dir.path().join("settings.json");

    let zones: Vec<ucc_core::KeyboardBacklightState> = (0..126_u16)
        .map(|i| ucc_core::KeyboardBacklightState {
            brightness: (i % 50) as u8,
            red: ((i * 2) % 256) as u8,
            green: (255 - ((i * 2) % 256)) as u8,
            blue: ((i * 3) % 256) as u8,
        })
        .collect();

    let mut settings = create_default_settings();
    settings.keyboard_layout = Some("frixit-mechrevo".to_string());
    settings.keyboard_backlight_states = Some(zones.clone());
    settings
        .custom_keyboard_profiles
        .get_or_insert_default()
        .insert(
            "fixture-126".to_string(),
            CustomKeyboardProfile {
                id: "fixture-126".to_string(),
                name: "126-Zone Deterministic Fixture".to_string(),
                json: serde_json::json!({
                    "brightness": 31,
                    "states": zones,
                }),
            },
        );

    let mgr = ConfigManager::with_custom_path(&target);
    mgr.save(&settings).expect("save 126-zone fixture");

    let (reloaded, recovered) =
        ConfigManager::load_with_recovery(&target).expect("reload 126-zone fixture");
    assert!(!recovered);
    assert_eq!(reloaded, settings);

    let reloaded_zones = reloaded
        .keyboard_backlight_states
        .as_ref()
        .expect("keyboardBacklightStates present");
    assert_eq!(reloaded_zones.len(), 126);
    assert_eq!(reloaded_zones[0].brightness, 0);
    assert_eq!(reloaded_zones[0].red, 0);
    assert_eq!(reloaded_zones[0].green, 255);
    assert_eq!(reloaded_zones[63].red, 126);
    assert_eq!(reloaded_zones[125].blue, 119);

    let custom_kb = reloaded
        .custom_keyboard_profiles
        .as_ref()
        .expect("customKeyboardProfiles present");
    assert_eq!(
        custom_kb["fixture-126"].json["states"]
            .as_array()
            .map(Vec::len),
        Some(126)
    );

    // Verify serialized file has no duplicate keyboardBacklightStates keys
    let raw = fs::read_to_string(&target).expect("read saved settings");
    assert_eq!(raw.matches("\"keyboardBacklightStates\"").count(), 1);
}

#[test]
fn atomic_write_bytes_nofollow_respects_default_and_explicit_limits() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let oversized = vec![0x5Au8; ucc_config::persistence::MAX_CONFIG_FILE_BYTES + 1];

    let default_target = dir.path().join("default.bin");
    let err = ucc_config::persistence::atomic_write_bytes_nofollow(
        &default_target,
        &oversized,
        Some(0o644),
    )
    .expect_err("default 8 MiB limit must reject >8 MiB config payload");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(!default_target.exists());

    let custom_target = dir.path().join("binary.bin");
    ucc_config::persistence::atomic_write_bytes_nofollow_with_limit(
        &custom_target,
        &oversized,
        Some(0o755),
        oversized.len(),
    )
    .expect("explicit limit should allow >8 MiB binary payload");
    assert_eq!(
        fs::metadata(&custom_target).unwrap().len() as usize,
        oversized.len()
    );

    let rejected_target = dir.path().join("too-big.bin");
    let err = ucc_config::persistence::atomic_write_bytes_nofollow_with_limit(
        &rejected_target,
        &oversized,
        Some(0o755),
        oversized.len() - 1,
    )
    .expect_err("explicit limit must still enforce its own ceiling");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(!rejected_target.exists());
}

#[test]
fn settings_from_json_normalizes_legacy_keyboard_brightness_and_rejects_invalid() {
    let raw = r#"{
        "profiles": {
            "frixit-ac": {
                "id": "frixit-ac",
                "name": "AC",
                "keyboard": { "brightness": 255, "useBrightness": true }
            },
            "frixit-bat": {
                "id": "frixit-bat",
                "name": "BAT",
                "keyboard": { "brightness": 107, "useBrightness": true }
            }
        }
    }"#;
    let parsed = UccSettings::from_json(raw).expect("legacy 0..=255 brightness must load");
    assert_eq!(parsed.profiles["frixit-ac"].keyboard.brightness, Some(100));
    assert_eq!(parsed.profiles["frixit-bat"].keyboard.brightness, Some(42));

    let too_high = r#"{
        "profiles": {
            "bad": {
                "id": "bad",
                "name": "Bad",
                "keyboard": { "brightness": 300, "useBrightness": true }
            }
        }
    }"#;
    assert!(UccSettings::from_json(too_high).is_err());

    let negative = r#"{
        "profiles": {
            "bad": {
                "id": "bad",
                "name": "Bad",
                "keyboard": { "brightness": -1, "useBrightness": true }
            }
        }
    }"#;
    assert!(UccSettings::from_json(negative).is_err());
}

#[cfg(unix)]
#[test]
fn atomic_write_bytes_parent_dir_mode_matches_public_vs_private_file_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("create tempdir");
    let pub_dir = dir.path().join("usr").join("bin");
    let pub_file = pub_dir.join("uccd");
    ucc_config::persistence::atomic_write_bytes_nofollow_with_limit(
        &pub_file,
        b"bin",
        Some(0o755),
        1024,
    )
    .expect("write public binary");
    assert_eq!(
        fs::metadata(&pub_dir).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dir.path().join("usr"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );

    let priv_dir = dir.path().join("private");
    let priv_file = priv_dir.join("settings");
    ucc_config::persistence::atomic_write_bytes_nofollow_with_limit(
        &priv_file,
        b"{}",
        Some(0o600),
        1024,
    )
    .expect("write private config");
    assert_eq!(
        fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
}
