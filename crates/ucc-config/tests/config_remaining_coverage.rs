// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::fs;
use std::sync::Mutex;

use serde_json::{json, Value};
use tempfile::TempDir;
use ucc_config::create_default_settings;
use ucc_config::error::ConfigError;
use ucc_config::import::{convert_mechrevo_tcc, merge_tcc};
use ucc_config::manager::ConfigManager;
use ucc_config::persistence::ENV_READ_ONLY_PREVIEW;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn minimal_mechrevo_inputs() -> (Value, Value, Value, Value, Value) {
    let kbd_states: Vec<Value> = (0..4)
        .map(|_| json!({ "brightness": 26, "red": 1, "green": 2, "blue": 3 }))
        .collect();
    let settings = json!({
        "stateMap": { "power_ac": "example" },
        "chargingProfile": "stationary",
        "keyboardBacklightStates": kbd_states
    });
    let profiles = json!([{
        "id": "example",
        "name": "Example",
        "display": { "refreshRate": null },
        "cpu": { "governor": "powersave", "useMaxPerfGov": true },
        "fan": {
            "fanProfile": "Balanced",
            "useControl": true,
            "minimumFanspeed": 0,
            "maximumFanspeed": 100,
            "offsetFanspeed": 0
        },
        "odmPowerLimits": { "tdpValues": [100, 120, 140] }
    }]);
    let saved = json!({
        "deviceUUID": "02:00:00:00:00:01",
        "red": 1,
        "green": 2,
        "blue": 3,
        "ledMode": 0,
        "ledOn": true,
        "pumpOn": true,
        "pumpVoltage": 0,
        "fanOn": true,
        "fanDutyCycle": 75
    });
    let user = json!({
        "aquarisLastDeviceName": "CoolingSystem LCT22002",
        "aquarisSaveState": saved.to_string()
    });
    let curves = json!({
        "tableCPU": [{ "temp": 60, "speed": 33 }, { "temp": 100, "speed": 90 }],
        "tableGPU": [{ "temp": 60, "speed": 33 }, { "temp": 100, "speed": 90 }]
    });
    let hardware = json!({
        "epp": "default",
        "hwpDynamicBoost": false,
        "ctgpWritable": false
    });
    (settings, profiles, user, curves, hardware)
}

#[test]
fn merge_tcc_accepts_matching_custom_fan_profile_id_and_empty_profiles() {
    let settings = json!({
        "customFanProfiles": {
            "quiet-custom": {
                "id": "quiet-custom",
                "name": "Quiet Custom",
                "json": {
                    "tableCPU": [
                        { "temp": 40, "speed": 20 },
                        { "temp": 80, "speed": 70 }
                    ]
                }
            },
            "blank-id-custom": {
                "id": "",
                "name": "Blank ID Custom",
                "json": {
                    "tableCPU": [
                        { "temp": 40, "speed": 25 },
                        { "temp": 80, "speed": 75 }
                    ]
                }
            }
        }
    });

    let (merged, report) =
        merge_tcc(&settings, &json!({}), &json!([]), &BTreeMap::new()).expect("valid merge_tcc");
    assert!(merged["customFanProfiles"]["quiet-custom"].is_object());
    assert!(merged["customFanProfiles"]["blank-id-custom"].is_object());
    assert_eq!(merged["profiles"], json!({}));
    assert!(report["profiles"].is_object());
}

#[test]
fn convert_mechrevo_tcc_rejects_invalid_keyboard_backlight_state_entry() {
    let (mut settings, profiles, user, curves, hardware) = minimal_mechrevo_inputs();
    // Valid brightness on element 0, but invalid field type ("red": "not-a-byte") fails
    // KeyboardBacklightState deserialization.
    settings["keyboardBacklightStates"] = json!([
        { "brightness": 26, "red": "invalid-byte", "green": 2, "blue": 3 }
    ]);

    let err = convert_mechrevo_tcc(&settings, &profiles, &user, &curves, &hardware)
        .expect_err("invalid keyboardBacklightStates entry must fail validation");
    let msg = err.to_string();
    assert!(
        msg.contains("Invalid keyboardBacklightStates entries"),
        "unexpected error message: {msg}"
    );
}

#[test]
fn convert_mechrevo_tcc_rejects_decreasing_fan_curve_speeds() {
    let (settings, profiles, user, mut curves, hardware) = minimal_mechrevo_inputs();
    curves["tableCPU"] = json!([
        { "temp": 50, "speed": 70 },
        { "temp": 80, "speed": 40 }
    ]);

    let err = convert_mechrevo_tcc(&settings, &profiles, &user, &curves, &hardware)
        .expect_err("decreasing fan curve speeds must fail validation");
    let msg = err.to_string();
    assert!(
        msg.contains("speeds must be non-decreasing"),
        "unexpected error message: {msg}"
    );
}

#[test]
fn config_manager_fails_when_all_unreferenced_profiles_are_invalid() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("settings.json");

    // Settings with stateMap cleared and ONLY invalid unreferenced profiles in the catalog:
    // JSON deserializes cleanly, then validate_or_quarantine_settings refuses to quarantine
    // the entire catalog and returns Err.
    let mut settings = create_default_settings();
    settings.state_map.clear();
    settings.profiles.clear();
    let mut bad = ucc_core::UccProfile::new("only-bad", "Only Bad Profile");
    bad.charging.start_threshold = Some(90);
    bad.charging.end_threshold = Some(80);
    settings.profiles.insert("only-bad".to_string(), bad);

    let raw = settings.to_json_pretty().expect("serialize settings");
    fs::write(&path, raw).expect("write settings");

    let mgr = ConfigManager::with_custom_path(&path);
    let err = mgr
        .load()
        .expect_err("all-invalid unreferenced profile catalog must fail load");
    assert!(
        matches!(
            err,
            ConfigError::Validation(_) | ConfigError::CoreValidation(_)
        ),
        "expected validation error, got: {err:?}"
    );
}

#[test]
fn config_manager_save_with_gate_rejects_read_only_preview_and_validates_charging() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("settings.json");
    let mgr = ConfigManager::with_custom_path(&path);
    let mut settings = create_default_settings();
    if let Some(first) = settings.profiles.values_mut().next() {
        first.charging.start_threshold = Some(40);
        first.charging.end_threshold = Some(80);
    }
    ConfigManager::validate_settings(&settings).expect("valid thresholds pass");

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // Safety: caller holds ENV_LOCK for the lifetime of this guard, and all
            // tests in this binary that read/mutate environment state acquire ENV_LOCK.
            unsafe {
                match self.prev.take() {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }
    let _env_guard = {
        let prev = std::env::var_os(ENV_READ_ONLY_PREVIEW);
        // Safety: serialized by ENV_LOCK across all env-touching tests in this binary.
        unsafe {
            std::env::set_var(ENV_READ_ONLY_PREVIEW, "1");
        }
        EnvVarGuard {
            key: ENV_READ_ONLY_PREVIEW,
            prev,
        }
    };
    let res = mgr.save_with_gate(&settings, || true);
    drop(_env_guard);

    assert!(
        matches!(res, Err(ConfigError::ReadOnlyPreview)),
        "expected ReadOnlyPreview error, got: {res:?}"
    );
    assert!(
        !path.exists(),
        "read-only preview must not create settings file"
    );
}
