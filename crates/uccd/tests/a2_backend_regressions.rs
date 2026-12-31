// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Agent 2.4 (`uccd/src/backend/{profile_tx,profile_rollback,profile_readback,charging,cooling,display_mux,lighting_power,nvml_cache,system_info,dbus_impl}.rs`):
//! - `temp_profile_name` survives 200ms `reconcile_power_state(false)`, resets on `set_temp_profile("")`,
//!   and clears on `apply_profile()`.
//! - Unified `TxUndo` rolls back `TCC`, `charging`, `cTGP`, and `keyboard` on transaction failure.
//! - `MAX_CUSTOM_FAN_PROFILES = 64` and `MAX_CUSTOM_KEYBOARD_PROFILES = 64` caps + strict JSON validation.
//! - Extended live EC JSON fields in `GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, and `GetSystemInfoJSON`.
//! - `GetModeButtonAction` / `SetModeButtonAction` validation, persistence, and EC `set_mode_enable`.

mod common;

use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use ucc_config::{
    default_high_performance_profile, default_office_profile, default_quiet_profile, ConfigManager,
};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformWrite,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

fn default_uniwill_caps() -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            fans_min_speed: 20,
            fans_off_available: true,
            fan_control: true,
            water_cooler_supported: true,
            webcam_switch: true,
            ctgp_supported: true,
            hwp_dynamic_boost_supported: true,
            tdp_control: true,
            charging_thresholds: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    }
}

fn seed_basic_sysfs(tmp: &Path, sysfs: &MockSysfs) {
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "powersave",
    );
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors"),
        "performance powersave",
    );
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "55000");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(tmp.join("sys/class/power_supply/BAT0/type"), "Battery");
    sysfs.set_file(
        tmp.join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
        "40",
    );
    sysfs.set_file(
        tmp.join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
        "80",
    );
    sysfs.set_file(
        tmp.join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
        "10",
    );
}

fn build_backend(
    tmp: &Path,
    sysfs: Arc<MockSysfs>,
) -> (
    Arc<LiveUccdBackend>,
    Arc<MockPlatformBackend>,
    Arc<MockLightingTransport>,
) {
    seed_basic_sysfs(tmp, &sysfs);

    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    platform.set_fan_temp(0, 55);
    platform.set_fan_temp(1, 50);
    platform.set_fan_speed(0, 40);
    platform.set_fan_speed(1, 35);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 120));
    platform.set_tdp_limits(2, (25, 140));
    platform.set_tdp(0, 45).unwrap();
    platform.set_tdp(1, 65).unwrap();
    platform.set_tdp(2, 85).unwrap();
    platform.set_perf_profile(2).unwrap();
    platform.set_tcc_offset(10).unwrap();

    let lighting = Arc::new(MockLightingTransport::new());
    lighting.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 1,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0],
    }));
    lighting.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));

    let config_path = tmp.join("settings.json");
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Test Laptop".into(),
        platform: platform.clone(),
        sysfs: sysfs as Arc<dyn Sysfs>,
        lighting_transport: lighting.clone(),
        config_manager: ConfigManager::with_custom_path(config_path),
        sys_root: tmp.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.join("sys"),
            tmp.join("proc"),
            default_process_runner(),
            tmp.join("bin"),
        ),
        lid_policy: LidPolicyConfig {
            ignore_lid_on_ac: true,
            ac_unplug_debounce: Duration::from_secs(3),
        },
    }));
    (backend, platform, lighting)
}

#[test]
fn temp_profile_survives_periodic_reconcile_and_resets_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);

    let office_id = default_office_profile().id;
    let quiet_id = default_quiet_profile().id;
    let perf_id = default_high_performance_profile().id;

    // Bind AC power state to Office profile and establish baseline reconcile.
    assert!(backend.set_state_map("power_ac", &office_id));
    backend.reconcile_power_state(true);
    let active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active["id"], office_id);

    // Activate temporary profile Quiet.
    assert!(backend.set_temp_profile(&quiet_id));
    let active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active["id"], quiet_id);

    // Periodic 200ms reconcile_power_state(false) must NOT overwrite temp profile from state_map.
    backend.reconcile_power_state(false);
    backend.reconcile_power_state(false);
    let active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(
        active["id"], quiet_id,
        "200ms reconcile_power_state(false) must not clobber active temp profile"
    );

    // Clearing temp profile with empty string must reset and re-apply state_map profile (Office).
    assert!(backend.set_temp_profile(""));
    let active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(
        active["id"], office_id,
        "set_temp_profile(\"\") must restore mapped power_ac profile"
    );

    // Re-activate temp profile, then call apply_profile(): temp_profile_name must be cleared.
    assert!(backend.set_temp_profile(&quiet_id));
    let perf_prof = default_high_performance_profile();
    assert!(backend.apply_profile(&serde_json::to_string(&perf_prof).unwrap()));
    let active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active["id"], perf_id);
}

#[test]
fn tx_undo_rolls_back_tcc_charging_ctgp_and_keyboard_on_commit_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform, lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));

    // Seed two custom keyboard profiles and apply baseline blue keyboard state.
    assert!(backend.save_custom_keyboard_profile(
        "kb-base",
        "KB Base",
        r#"[{"brightness":80,"red":0,"green":0,"blue":255}]"#,
    ));
    assert!(backend.save_custom_keyboard_profile(
        "kb-target",
        "KB Target",
        r#"[{"brightness":220,"red":255,"green":0,"blue":0}]"#,
    ));
    assert!(backend.set_keyboard_backlight_states_json(
        r#"{"keyboardProfileId":"kb-base","states":[{"brightness":80,"red":0,"green":0,"blue":255}]}"#,
    ));

    // Confirm hardware baselines before failed transaction.
    assert_eq!(platform.read_tcc_offset().unwrap(), 10); // 95 C
    assert_eq!(backend.get_charge_end_threshold(), 80);
    assert_eq!(
        sysfs
            .read(
                &tmp.path()
                    .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset")
            )
            .unwrap()
            .trim(),
        "10"
    );

    // Create a custom profile touching TCC, charging, cTGP, and keyboard.
    let mut prof = default_quiet_profile();
    prof.id = "tx-rollback-test".into();
    prof.name = "Tx Rollback Test".into();
    prof.cpu.max_temp_c = Some(85); // offset = 105 - 85 = 20
    prof.charging.end_threshold = Some(90);
    prof.nvidia_ctgp_offset = Some(25);
    prof.keyboard.keyboard_profile_id = "kb-target".into();
    prof.selected_keyboard_profile = Some("kb-target".into());
    assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Force Phase 3 persistence failure by replacing settings.json with a directory.
    let cfg = tmp.path().join("settings.json");
    if cfg.exists() {
        std::fs::remove_file(&cfg).unwrap();
    }
    std::fs::create_dir(&cfg).unwrap();

    // set_active_profile executes Phase 1 & Phase 2 (CPU, ODM/TDP, TCC, charging, cTGP, keyboard),
    // then fails in Phase 3 settings persistence and must roll back EVERYTHING atomically.
    assert!(!backend.set_active_profile(&prof.id));

    assert_eq!(
        platform.read_tcc_offset().unwrap(),
        10,
        "TxUndo must restore prior TCC offset (10)"
    );
    assert_eq!(
        backend.get_charge_end_threshold(),
        80,
        "TxUndo must restore prior charging end threshold (80)"
    );
    assert_eq!(
        sysfs
            .read(
                &tmp.path()
                    .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset")
            )
            .unwrap()
            .trim(),
        "10",
        "TxUndo must restore prior cTGP offset (10)"
    );

    // Verify keyboard lighting was restored to baseline (blue=255, brightness=80).
    let kb_states: Value =
        serde_json::from_str(&backend.get_keyboard_backlight_states_json()).unwrap();
    assert_eq!(kb_states[0]["blue"].as_u64(), Some(255));
    assert_eq!(kb_states[0]["brightness"].as_u64(), Some(80));
    let _ = lighting;
}

#[test]
fn custom_fan_and_keyboard_profile_limits_and_strict_json_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);

    // Reject unknown/extra keys in custom fan profile JSON.
    let bad_fan = json!({
        "tableCPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 80}],
        "tableGPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 80}],
        "unexpectedKey": "should-fail"
    });
    assert!(
        !backend.save_custom_fan_profile("fan-bad", "Bad Fan", &bad_fan.to_string()),
        "Custom fan profile with extra keys must be rejected"
    );

    // Fill up to MAX_CUSTOM_FAN_PROFILES = 64.
    let valid_fan = json!({
        "tableCPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 80}],
        "tableGPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 80}]
    })
    .to_string();
    for i in 0..64 {
        let id = format!("fan-custom-{i}");
        assert!(
            backend.save_custom_fan_profile(&id, &format!("Fan {i}"), &valid_fan),
            "Fan profile {i} within cap 64 should succeed"
        );
    }
    // 65th distinct ID must fail.
    assert!(
        !backend.save_custom_fan_profile("fan-custom-64", "Fan 64", &valid_fan),
        "65th custom fan profile must be rejected"
    );
    // Updating an existing ID at cap 64 must still succeed.
    assert!(
        backend.save_custom_fan_profile("fan-custom-0", "Fan 0 Updated", &valid_fan),
        "Updating an existing custom fan profile at cap 64 must succeed"
    );

    // Reject arbitrary non-state JSON and extra object keys in custom keyboard profiles.
    assert!(
        !backend.save_custom_keyboard_profile("kb-bad-1", "Bad1", r##"{"color":"#123456"}"##),
        "Raw arbitrary JSON without valid states must be rejected"
    );
    assert!(
        !backend.save_custom_keyboard_profile(
            "kb-bad-2",
            "Bad2",
            r#"{"states":[{"brightness":100,"red":1,"green":2,"blue":3}],"extraKey":true}"#
        ),
        "Keyboard profile object with unknown extra keys must be rejected"
    );

    // Fill up to MAX_CUSTOM_KEYBOARD_PROFILES = 64.
    let valid_kb = r#"[{"brightness":128,"red":10,"green":20,"blue":30}]"#;
    for i in 0..64 {
        let id = format!("kb-custom-{i}");
        assert!(
            backend.save_custom_keyboard_profile(&id, &format!("KB {i}"), valid_kb),
            "Keyboard profile {i} within cap 64 should succeed"
        );
    }
    // 65th distinct ID must fail.
    assert!(
        !backend.save_custom_keyboard_profile("kb-custom-64", "KB 64", valid_kb),
        "65th custom keyboard profile must be rejected"
    );
    // Updating an existing ID at cap 64 must still succeed.
    assert!(
        backend.save_custom_keyboard_profile("kb-custom-0", "KB 0 Updated", valid_kb),
        "Updating an existing custom keyboard profile at cap 64 must succeed"
    );
}

#[test]
fn dbus_json_telemetry_exposes_contract_v1_live_ec_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform, _lighting) = build_backend(tmp.path(), sysfs);

    backend
        .set_sensor_data_collection_status(true)
        .expect("set_sensor_data_collection_status(true) should succeed");
    platform.set_tdp(0, 42).unwrap();
    platform.set_tdp(1, 64).unwrap();
    platform.set_tdp(2, 88).unwrap();
    platform.set_tcc_offset(15).unwrap(); // 105 - 15 = 90 C
    platform.set_perf_profile(3).unwrap(); // Uniwill code 3 -> "turbo"

    let cpu_power: Value = serde_json::from_str(&backend.get_cpu_power_values_json()).unwrap();
    assert!(cpu_power.get("powerDraw").is_some());
    assert_eq!(cpu_power["pl1W"].as_i64(), Some(42));
    assert_eq!(cpu_power["pl2W"].as_i64(), Some(64));
    assert_eq!(cpu_power["pl4W"].as_i64(), Some(88));
    assert_eq!(cpu_power["tccLimitC"].as_i64(), Some(90));
    assert_eq!(cpu_power["pmscMode"].as_str(), Some("turbo"));

    let dgpu_info: Value = serde_json::from_str(&backend.get_dgpu_info_values_json()).unwrap();
    assert!(dgpu_info.get("vendor").is_some());
    assert!(dgpu_info.get("powerDraw").is_some());
    // MockPlatformBackend returns Unsupported for dynamic boost -> field omitted cleanly.
    assert!(dgpu_info.get("dynamicBoostW").is_none());

    let sys_info: Value = serde_json::from_str(&backend.get_system_info_json()).unwrap();
    assert_eq!(sys_info["tccSupported"].as_bool(), Some(true));
    assert_eq!(sys_info["tccMinC"].as_i64(), Some(80));
    assert_eq!(sys_info["tccMaxC"].as_i64(), Some(105));
    assert_eq!(sys_info["tccOffset"].as_i64(), Some(15));
}

#[test]
fn mode_button_action_validates_persists_and_toggles_ec_mode_enable() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform, _lighting) = build_backend(tmp.path(), sysfs);

    // Default must be "firmware".
    assert_eq!(backend.get_mode_button_action(), "firmware");

    // Invalid actions must be rejected.
    assert!(!backend.set_mode_button_action("invalid_action".to_string()));
    assert!(!backend.set_mode_button_action("".to_string()));
    assert_eq!(backend.get_mode_button_action(), "firmware");

    // Switching to non-firmware action must persist and call set_mode_enable(true).
    platform.clear_journal();
    assert!(backend.set_mode_button_action("cycle_profiles".to_string()));
    assert_eq!(backend.get_mode_button_action(), "cycle_profiles");
    assert!(platform
        .journal()
        .contains(&PlatformWrite::SetModeEnable(true)));

    // Other valid actions work too.
    assert!(backend.set_mode_button_action("toggle_custom_max".to_string()));
    assert_eq!(backend.get_mode_button_action(), "toggle_custom_max");
    assert!(backend.set_mode_button_action("emit_key_f14".to_string()));
    assert_eq!(backend.get_mode_button_action(), "emit_key_f14");

    // Switching back to "firmware" must persist and call set_mode_enable(false).
    platform.clear_journal();
    assert!(backend.set_mode_button_action("firmware".to_string()));
    assert_eq!(backend.get_mode_button_action(), "firmware");
    assert!(platform
        .journal()
        .contains(&PlatformWrite::SetModeEnable(false)));
}

#[test]
fn overview_and_dbus_toggles_persist_across_daemon_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let fn_lock_path = tmp.path().join("sys/devices/platform/uniwill/fn_lock");
    sysfs.set_file(&fn_lock_path, "0");

    // First daemon session: activate, then toggle Overview/D-Bus controls.
    {
        let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();

        // 1. Water cooler toggle on Overview
        assert!(backend.enable_water_cooler(true));
        assert!(backend.is_water_cooler_enabled());

        // 2. Water cooler manual mode, fan speed, pump voltage, LED color
        assert!(backend.set_water_cooler_auto_control(false));
        assert!(!backend.is_water_cooler_auto_control_enabled());
        assert!(backend.set_water_cooler_fan_speed(75));
        assert!(backend.set_water_cooler_pump_voltage(2));
        assert!(backend.set_water_cooler_led_color(120, 40, 210, 1));

        // 3. Webcam toggle
        assert!(backend.set_webcam(false));

        // 4. Fn-Lock toggle
        backend.set_fn_lock_status(true).unwrap();
        assert!(backend.get_fn_lock_status());

        // 5. Telemetry & history toggles
        backend
            .set_sensor_data_collection_status(false)
            .expect("set_sensor_data_collection_status(false) should succeed");
        assert!(!backend.get_sensor_data_collection_status());
        backend
            .set_dgpu_d0_metrics(false)
            .expect("set_dgpu_d0_metrics(false) should succeed");
        backend
            .set_monitor_history_horizon(1800)
            .expect("set_monitor_history_horizon(1800) should succeed");
        assert_eq!(backend.get_monitor_history_horizon(), 1800);
    }

    // Simulate OS reboot resetting sysfs fn_lock back to 0 before daemon restart.
    sysfs.set_file(&fn_lock_path, "0");

    // Second daemon session: must restore every persisted toggle from settings.json.
    {
        let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();

        assert!(
            backend.is_water_cooler_enabled(),
            "EnableWaterCooler(true) must survive uccd restart"
        );
        assert!(
            !backend.is_water_cooler_auto_control_enabled(),
            "SetWaterCoolerAutoControl(false) must survive uccd restart"
        );
        assert_eq!(backend.get_water_cooler_fan_speed(), 75);
        assert_eq!(backend.get_water_cooler_pump_level(), 2);
        assert!(
            !backend.get_webcam_sw_status(),
            "SetWebcam(false) must survive uccd restart"
        );
        assert!(
            backend.get_fn_lock_status(),
            "SetFnLockStatus(true) must be restored to sysfs on uccd restart"
        );
        assert!(
            !backend.get_sensor_data_collection_status(),
            "SetSensorDataCollectionStatus(false) must survive uccd restart"
        );
        assert_eq!(backend.get_monitor_history_horizon(), 1800);

        let settings_val: Value = serde_json::from_str(&backend.get_settings_json()).unwrap();
        assert_eq!(settings_val["waterCoolerEnabled"].as_bool(), Some(true));
        assert_eq!(settings_val["dgpuD0Metrics"].as_bool(), Some(false));
        assert_eq!(settings_val["waterCoolerLed"]["red"].as_i64(), Some(120));
        assert_eq!(settings_val["waterCoolerLed"]["ledMode"].as_i64(), Some(1));

        // Now explicitly disable water cooler and turn off LED, then verify across another restart.
        assert!(backend.enable_water_cooler(false));
        assert!(backend.turn_off_water_cooler_led());
    }

    // Third daemon session: disabled state must also survive restart.
    {
        let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();
        assert!(
            !backend.is_water_cooler_enabled(),
            "EnableWaterCooler(false) must survive uccd restart"
        );
        let settings_val: Value = serde_json::from_str(&backend.get_settings_json()).unwrap();
        assert_eq!(settings_val["waterCoolerEnabled"].as_bool(), Some(false));
        assert_eq!(settings_val["waterCoolerLed"]["off"].as_bool(), Some(true));
    }
}

#[test]
fn full_wmi_hotkey_remapper_persists_validates_and_reverts_fn_f2_win_lock() {
    use ucc_hardware::{MockUinputEmitter, UwccWmiEvent};

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());

    // 1. Configure remappings and execute them.
    {
        let (backend, platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();

        let defaults: Value = serde_json::from_str(&backend.get_hotkey_actions_json()).unwrap();
        assert_eq!(defaults["fn_f2"].as_str(), Some("default"));
        assert_eq!(defaults["fn_f4"].as_str(), Some("default"));
        assert_eq!(defaults["camera"].as_str(), Some("default"));
        assert_eq!(defaults["mode_button"].as_str(), Some("firmware"));

        // Invalid key or action must be rejected.
        assert!(!backend.set_hotkey_action("unknown_key".into(), "lock_screen".into()));
        assert!(!backend.set_hotkey_action("fn_f2".into(), "exec_shell".into()));

        // Map Fn+F2 -> lock_screen, Fn+F4 -> emit_key_f15, camera -> toggle_webcam, mode_button -> emit_key_f14.
        assert!(backend.set_hotkey_action("fn_f2".into(), "lock_screen".into()));
        assert!(backend.set_hotkey_action("fn_f4".into(), "emit_key_f15".into()));
        assert!(backend.set_hotkey_action("camera".into(), "toggle_webcam".into()));
        platform.clear_journal();
        assert!(backend.set_hotkey_action("mode_button".into(), "emit_key_f14".into()));
        assert!(platform
            .journal()
            .contains(&PlatformWrite::SetModeEnable(true)));
        assert_eq!(backend.get_mode_button_action(), "emit_key_f14");

        // Simulate EC toggling win_lock=true on Fn+F2 press -> lock_screen must revert win_lock=false and emit KEY_SCREENLOCK (152).
        platform.set_mock_win_lock(true);
        let uinput = MockUinputEmitter::new();
        let fn_f2_evt = UwccWmiEvent {
            timestamp_ns: 1,
            code: 0x00A5,
            payload: 0,
        };
        backend.handle_wmi_hotkey_action("fn_f2", "lock_screen", fn_f2_evt, Some(&uinput));
        assert!(
            !platform.read_win_lock().unwrap(),
            "fn_f2 -> lock_screen must revert EC win_lock back to false"
        );
        assert_eq!(uinput.emitted_keys(), vec![152]);

        // Fn+F4 -> emit_key_f15 (185)
        let fn_f4_evt = UwccWmiEvent {
            timestamp_ns: 2,
            code: 0x00A4,
            payload: 0,
        };
        backend.handle_wmi_hotkey_action("fn_f4", "emit_key_f15", fn_f4_evt, Some(&uinput));
        assert_eq!(uinput.emitted_keys(), vec![152, 185]);

        // Camera (0x00D0 WEBCAM_OFF) -> toggle_webcam syncs profile without double-toggling EC hardware.
        assert!(backend.set_webcam(true));
        platform.clear_journal();
        let cam_evt = UwccWmiEvent {
            timestamp_ns: 3,
            code: 0x00D0,
            payload: 0,
        };
        backend.handle_wmi_hotkey_action("camera", "toggle_webcam", cam_evt, Some(&uinput));
        let active_after_cam: Value =
            serde_json::from_str(&backend.get_active_profile_json()).unwrap();
        assert_eq!(active_after_cam["webcam"]["status"].as_bool(), Some(false));
        assert!(
            !platform
                .journal()
                .iter()
                .any(|w| matches!(w, PlatformWrite::SetWebcam(_))),
            "camera 0x00D0 must not double-toggle EC webcam"
        );
        // Non-camera key (fn_f4) -> toggle_webcam toggles software webcam directly.
        backend.handle_wmi_hotkey_action("fn_f4", "toggle_webcam", fn_f4_evt, Some(&uinput));
        assert!(!backend.get_webcam_sw_status());
    }

    // 2. Restart daemon and verify all hotkeyActions persisted in settings.json.
    {
        let (backend, platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();
        let restored: Value = serde_json::from_str(&backend.get_hotkey_actions_json()).unwrap();
        assert_eq!(restored["fn_f2"].as_str(), Some("lock_screen"));
        assert_eq!(restored["fn_f4"].as_str(), Some("emit_key_f15"));
        assert_eq!(restored["camera"].as_str(), Some("toggle_webcam"));
        assert_eq!(restored["mode_button"].as_str(), Some("emit_key_f14"));

        // Reset mode_button back to default -> disables EC 0x0741 BIT(0).
        platform.clear_journal();
        assert!(backend.set_hotkey_action("mode_button".into(), "default".into()));
        assert!(platform
            .journal()
            .contains(&PlatformWrite::SetModeEnable(false)));
        assert_eq!(backend.get_mode_button_action(), "firmware");
    }
}

#[test]
fn temp_profile_isolates_overview_toggles_from_persisted_profile() {
    use ucc_core::UccProfile;

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
    backend.activate_hardware();

    let office_id = default_office_profile().id;
    let quiet_id = default_quiet_profile().id;

    // Persist baseline settings.json with AC mapped to Office.
    assert!(backend.set_state_map("power_ac", &office_id));
    let settings_path = tmp.path().join("settings.json");
    let disk_before = ConfigManager::load_from_path(&settings_path).unwrap();
    let before_quiet = disk_before
        .profiles
        .get(&quiet_id)
        .expect("quiet profile must exist on disk")
        .clone();
    let before_office = disk_before
        .profiles
        .get(&office_id)
        .expect("office profile must exist on disk")
        .clone();

    // Activate temporary profile (Quiet).
    assert!(backend.set_temp_profile(&quiet_id));
    let active: UccProfile = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active.id, quiet_id);

    // Toggle all four Overview switches while temp_profile is active.
    let target_webcam = !before_quiet.webcam.status;
    let target_wc_enabled = !before_quiet.fan.enable_water_cooler;
    let target_wc_auto = !before_quiet.fan.auto_control_wc;
    let target_ctgp_offset = 25;

    assert!(backend.set_webcam(target_webcam));
    assert!(backend.enable_water_cooler(target_wc_enabled));
    assert!(backend.set_water_cooler_auto_control(target_wc_auto));
    assert!(backend.set_nvidia_power_offset(target_ctgp_offset));

    // In-memory active_profile must reflect every toggle immediately.
    let active_after: UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active_after.id, quiet_id);
    assert!(active_after.webcam.use_status);
    assert_eq!(active_after.webcam.status, target_webcam);
    assert_eq!(active_after.fan.enable_water_cooler, target_wc_enabled);
    assert_eq!(active_after.fan.auto_control_wc, target_wc_auto);
    assert_eq!(active_after.nvidia_ctgp_offset, Some(target_ctgp_offset));

    // Persisted settings.profiles[active_id] (and mapped AC profile) on disk must remain untouched.
    let disk_after = ConfigManager::load_from_path(&settings_path).unwrap();
    let after_quiet = disk_after
        .profiles
        .get(&quiet_id)
        .expect("quiet profile must still exist on disk");
    assert_eq!(
        after_quiet.webcam.status, before_quiet.webcam.status,
        "set_webcam during temp_profile must not mutate settings.profiles[active_id] on disk"
    );
    assert_eq!(
        after_quiet.fan.enable_water_cooler, before_quiet.fan.enable_water_cooler,
        "enable_water_cooler during temp_profile must not mutate settings.profiles[active_id] on disk"
    );
    assert_eq!(
        after_quiet.fan.auto_control_wc, before_quiet.fan.auto_control_wc,
        "set_water_cooler_auto_control during temp_profile must not mutate settings.profiles[active_id] on disk"
    );
    assert_eq!(
        after_quiet.nvidia_ctgp_offset, before_quiet.nvidia_ctgp_offset,
        "set_nvidia_power_offset during temp_profile must not mutate settings.profiles[active_id] on disk"
    );
    assert_eq!(
        disk_after.profiles.get(&office_id),
        Some(&before_office),
        "Mapped non-temp profile on disk must also remain untouched"
    );
}

#[test]
fn nvidia_power_offset_persists_across_daemon_restart() {
    use ucc_core::UccProfile;

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let ctgp_path = tmp
        .path()
        .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset");

    // First daemon session: apply a valid positive offset (0..=1000).
    {
        let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();

        assert!(backend.get_nvidia_power_ctrl_available());
        assert!(backend.set_nvidia_power_offset(25));
        assert_eq!(sysfs.read(&ctgp_path).unwrap().trim(), "25");

        let active: UccProfile = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
        assert_eq!(active.nvidia_ctgp_offset, Some(25));

        // Out-of-range offset (> 1000) must be rejected without mutating hardware or persisted offset.
        assert!(!backend.set_nvidia_power_offset(1001));
        assert_eq!(sysfs.read(&ctgp_path).unwrap().trim(), "25");
    }

    // Second daemon session: build_backend re-seeds sysfs ctgp_offset to "10" (simulating reboot),
    // and activate_hardware() must restore the persisted offset (25) from settings.json.
    {
        let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        assert_eq!(sysfs.read(&ctgp_path).unwrap().trim(), "10");
        backend.activate_hardware();

        let active: UccProfile = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
        assert_eq!(
            active.nvidia_ctgp_offset,
            Some(25),
            "Persisted nvidia_ctgp_offset must survive daemon restart"
        );
        assert_eq!(
            sysfs.read(&ctgp_path).unwrap().trim(),
            "25",
            "activate_hardware() must re-apply persisted nvidia_ctgp_offset to sysfs"
        );
    }
}

#[test]
fn apply_profile_accepts_tcc_105_and_rejects_tcc_106() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
    backend.activate_hardware();

    // TCC 105 C -> set_tcc_offset(0) must apply cleanly.
    let mut prof_105 = default_office_profile();
    prof_105.cpu.max_temp_c = Some(105);
    platform.clear_journal();
    assert!(
        backend.apply_profile(&serde_json::to_string(&prof_105).unwrap()),
        "apply_profile with cpu.max_temp_c = 105 C must succeed"
    );
    assert_eq!(
        platform.read_tcc_offset().unwrap(),
        0,
        "105 C must write TCC offset 0"
    );
    assert!(platform.journal().contains(&PlatformWrite::SetTccOffset(0)));

    // TCC 106 C -> must be rejected by apply_profile without altering hardware TCC offset.
    let mut prof_106 = default_office_profile();
    prof_106.cpu.max_temp_c = Some(106);
    platform.clear_journal();
    assert!(
        !backend.apply_profile(&serde_json::to_string(&prof_106).unwrap()),
        "apply_profile with cpu.max_temp_c = 106 C must be rejected"
    );
    assert_eq!(
        platform.read_tcc_offset().unwrap(),
        0,
        "Rejected 106 C profile must not alter hardware TCC offset"
    );
}

#[test]
fn wmi_hotkey_edge_cases_disabled_toggle_win_lock_f13_to_f20_and_mode_button_lock_screen() {
    use ucc_hardware::{MockUinputEmitter, UwccWmiEvent};

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());

    let fn_f2_evt = UwccWmiEvent {
        timestamp_ns: 10,
        code: 0x00A5,
        payload: 0,
    };
    let fn_f4_evt = UwccWmiEvent {
        timestamp_ns: 11,
        code: 0x00A4,
        payload: 0,
    };

    {
        let (backend, platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();

        // 1. "disabled" on "fn_f2" reverts EC win_lock to false with zero uinput emissions.
        platform.set_mock_win_lock(true);
        platform.clear_journal();
        let uinput = MockUinputEmitter::new();
        backend.handle_wmi_hotkey_action("fn_f2", "disabled", fn_f2_evt, Some(&uinput));
        assert!(
            !platform.read_win_lock().unwrap(),
            "disabled on fn_f2 must revert EC win_lock to false"
        );
        assert!(platform
            .journal()
            .contains(&PlatformWrite::SetWinLock(false)));
        assert!(
            uinput.emitted_keys().is_empty(),
            "disabled on fn_f2 must emit zero uinput keys"
        );

        // 2. "toggle_win_lock" is a no-op on "fn_f2" and toggles EC win_lock on "fn_f4".
        platform.set_mock_win_lock(true);
        platform.clear_journal();
        backend.handle_wmi_hotkey_action("fn_f2", "toggle_win_lock", fn_f2_evt, Some(&uinput));
        assert!(
            platform.read_win_lock().unwrap(),
            "toggle_win_lock on fn_f2 must be a no-op"
        );
        assert!(
            platform.journal().is_empty(),
            "toggle_win_lock on fn_f2 must not issue EC writes"
        );
        assert!(uinput.emitted_keys().is_empty());

        platform.clear_journal();
        backend.handle_wmi_hotkey_action("fn_f4", "toggle_win_lock", fn_f4_evt, Some(&uinput));
        assert!(
            !platform.read_win_lock().unwrap(),
            "toggle_win_lock on fn_f4 must toggle true -> false"
        );
        assert!(platform
            .journal()
            .contains(&PlatformWrite::SetWinLock(false)));

        platform.clear_journal();
        backend.handle_wmi_hotkey_action("fn_f4", "toggle_win_lock", fn_f4_evt, Some(&uinput));
        assert!(
            platform.read_win_lock().unwrap(),
            "toggle_win_lock on fn_f4 must toggle false -> true"
        );
        assert!(platform
            .journal()
            .contains(&PlatformWrite::SetWinLock(true)));
        assert!(uinput.emitted_keys().is_empty());

        // 3. emit_key_f13..=emit_key_f20 emit Linux keycodes 183..=190.
        let fkey_uinput = MockUinputEmitter::new();
        for f_num in 13u16..=20u16 {
            let action = format!("emit_key_f{f_num}");
            backend.handle_wmi_hotkey_action("fn_f4", &action, fn_f4_evt, Some(&fkey_uinput));
        }
        assert_eq!(
            fkey_uinput.emitted_keys(),
            (183..=190).collect::<Vec<_>>(),
            "emit_key_f13..=emit_key_f20 must emit keycodes 183..=190"
        );

        // 4. Setting mode_button to "lock_screen" stays consistent with get_mode_button_action().
        platform.clear_journal();
        assert!(backend.set_hotkey_action("mode_button".into(), "lock_screen".into()));
        assert!(platform
            .journal()
            .contains(&PlatformWrite::SetModeEnable(true)));
        let actions: Value = serde_json::from_str(&backend.get_hotkey_actions_json()).unwrap();
        assert_eq!(actions["mode_button"].as_str(), Some("lock_screen"));
        assert_eq!(
            backend.get_mode_button_action(),
            "lock_screen",
            "get_mode_button_action() must reflect lock_screen set via set_hotkey_action"
        );
    }

    // Verify mode_button -> lock_screen consistency survives daemon restart.
    {
        let (backend, _platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
        backend.activate_hardware();
        let actions: Value = serde_json::from_str(&backend.get_hotkey_actions_json()).unwrap();
        assert_eq!(actions["mode_button"].as_str(), Some("lock_screen"));
        assert_eq!(
            backend.get_mode_button_action(),
            "lock_screen",
            "get_mode_button_action() must stay consistent with lock_screen after restart"
        );
    }
}

#[test]
fn fn_f2_default_emits_key_prog3_for_win_lock_codes_and_lock_screen_falls_back_to_logind() {
    use ucc_hardware::uwcc::wmi_events::{linux_key, wmi_code};
    use ucc_hardware::{MockUinputEmitter, UwccWmiEvent};
    use uccd::DbusSignalEvent;

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform, _lighting) = build_backend(tmp.path(), Arc::clone(&sysfs));
    backend.activate_hardware();

    // 1. fn_f2 in "default" mode must emit KEY_PROG3 (202) for both 0x0040 (WIN_LOCK_DISABLE)
    //    and 0x0041 (WIN_LOCK_ENABLE).
    let uinput = MockUinputEmitter::new();
    let disable_evt = UwccWmiEvent {
        timestamp_ns: 100,
        code: wmi_code::WIN_LOCK_DISABLE,
        payload: 0,
    };
    let enable_evt = UwccWmiEvent {
        timestamp_ns: 200,
        code: wmi_code::WIN_LOCK_ENABLE,
        payload: 0,
    };
    backend.handle_wmi_hotkey_action("fn_f2", "default", disable_evt, Some(&uinput));
    backend.handle_wmi_hotkey_action("fn_f2", "default", enable_evt, Some(&uinput));
    assert_eq!(
        uinput.emitted_keys(),
        vec![linux_key::KEY_PROG3, linux_key::KEY_PROG3],
        "fn_f2 default must emit KEY_PROG3 (202) for WIN_LOCK_DISABLE (0x0040) and WIN_LOCK_ENABLE (0x0041)"
    );

    // 2. fn_f2 -> lock_screen with uinput = None must revert EC win_lock and emit
    //    DbusSignalEvent::LockSessionsRequested.
    platform.set_mock_win_lock(true);
    let mut rx = backend.subscribe_signals();
    backend.handle_wmi_hotkey_action("fn_f2", "lock_screen", disable_evt, None);
    assert!(
        !platform.read_win_lock().unwrap(),
        "fn_f2 -> lock_screen without uinput must still revert EC win_lock to false"
    );
    let mut saw_lock_sessions = false;
    while let Ok(evt) = rx.try_recv() {
        if matches!(evt, DbusSignalEvent::LockSessionsRequested) {
            saw_lock_sessions = true;
        }
    }
    assert!(
        saw_lock_sessions,
        "fn_f2 -> lock_screen with uinput = None must emit DbusSignalEvent::LockSessionsRequested"
    );
}

#[test]
fn concurrent_profile_power_charging_cpu_suspend_stress() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::thread;

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC0/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC0/online"), "1");
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/online"), "0-1");
    for i in 0..2 {
        sysfs.set_file(
            tmp.path().join(format!(
                "sys/devices/system/cpu/cpu{i}/cpufreq/scaling_governor"
            )),
            "powersave",
        );
        sysfs.set_file(
            tmp.path().join(format!(
                "sys/devices/system/cpu/cpu{i}/cpufreq/scaling_available_governors"
            )),
            "performance powersave",
        );
        sysfs.set_file(
            tmp.path().join(format!(
                "sys/devices/system/cpu/cpu{i}/cpufreq/cpuinfo_min_freq"
            )),
            "800000",
        );
        sysfs.set_file(
            tmp.path().join(format!(
                "sys/devices/system/cpu/cpu{i}/cpufreq/cpuinfo_max_freq"
            )),
            "4200000",
        );
        sysfs.set_file(
            tmp.path().join(format!(
                "sys/devices/system/cpu/cpu{i}/cpufreq/scaling_min_freq"
            )),
            "800000",
        );
        sysfs.set_file(
            tmp.path().join(format!(
                "sys/devices/system/cpu/cpu{i}/cpufreq/scaling_max_freq"
            )),
            "4200000",
        );
    }

    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);
    backend.activate_hardware();

    let mut p_a = default_office_profile();
    p_a.cpu.governor = "powersave".to_string();
    p_a.cpu.min_freq_khz = Some(800_000);
    p_a.cpu.max_freq_khz = Some(3_000_000);
    p_a.charging.start_threshold = Some(45);
    p_a.charging.end_threshold = Some(85);
    let json_a = serde_json::to_string(&p_a).unwrap();

    let mut p_b = default_high_performance_profile();
    p_b.cpu.governor = "performance".to_string();
    p_b.cpu.min_freq_khz = Some(1_200_000);
    p_b.cpu.max_freq_khz = Some(4_200_000);
    p_b.charging.start_threshold = Some(50);
    p_b.charging.end_threshold = Some(90);
    let json_b = serde_json::to_string(&p_b).unwrap();

    let barrier = Arc::new(Barrier::new(6));
    // Post-storm barrier guarantees that after the suspend/resume worker finishes in the
    // Running state (paired suspend+resume cycles), every mutator executes at least one
    // deterministic post-resume mutation regardless of OS thread scheduling under CI load.
    let post_resume_barrier = Arc::new(Barrier::new(4));
    let successes = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&barrier);
        let post = Arc::clone(&post_resume_barrier);
        let ok = Arc::clone(&successes);
        let ja = json_a.clone();
        let jb = json_b.clone();
        handles.push(thread::spawn(move || {
            bar.wait();
            for i in 0..25 {
                if b.apply_profile(if i % 2 == 0 { &ja } else { &jb }) {
                    ok.fetch_add(1, Ordering::Relaxed);
                }
            }
            post.wait();
            if b.apply_profile(&ja) {
                ok.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&barrier);
        let post = Arc::clone(&post_resume_barrier);
        let ok = Arc::clone(&successes);
        handles.push(thread::spawn(move || {
            bar.wait();
            for i in 0..25 {
                if b.set_manual_power_mode(if i % 3 == 0 { "ac" } else { "auto" }) {
                    ok.fetch_add(1, Ordering::Relaxed);
                }
                b.reconcile_power_state(false);
            }
            post.wait();
            if b.set_manual_power_mode("auto") {
                ok.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for _ in 0..30 {
                b.validate_and_reapply_cpu_once();
            }
        }));
    }

    {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&barrier);
        let post = Arc::clone(&post_resume_barrier);
        let ok = Arc::clone(&successes);
        handles.push(thread::spawn(move || {
            bar.wait();
            for i in 0..25 {
                if b.set_charge_start_threshold(30 + (i % 10)) {
                    ok.fetch_add(1, Ordering::Relaxed);
                }
                if b.set_charge_end_threshold(80 + (i % 15)) {
                    ok.fetch_add(1, Ordering::Relaxed);
                }
                let _ = b.get_settings_json();
            }
            post.wait();
            if b.set_charge_start_threshold(40) {
                ok.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&barrier);
        let post = Arc::clone(&post_resume_barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            // Always execute paired suspend -> resume cycles so the backend returns to
            // Running rather than exiting stranded in Suspended state.
            for _ in 0..8 {
                b.on_system_suspend();
                let _ = b.tick_fans_once();
                let _ = b.get_fan_data_cpu();
                b.on_system_resume();
                let _ = b.tick_fans_once();
                let _ = b.get_fan_data_cpu();
            }
            post.wait();
        }));
    }

    {
        let b = Arc::clone(&backend);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            for _ in 0..40 {
                let _ = b.get_active_profile_json();
                let _ = b.get_profiles_json();
                let _ = b.get_custom_profiles_json();
                let _ = b.get_default_profiles_json();
                let _ = b.get_power_policy_json();
            }
        }));
    }

    for h in handles {
        h.join().expect("stress worker must not panic or deadlock");
    }

    assert!(
        successes.load(Ordering::Relaxed) > 0,
        "at least one concurrent mutation must succeed during stress test"
    );

    let start = backend.get_charge_start_threshold();
    let end = backend.get_charge_end_threshold();
    assert!(
        start >= 0 && end > start && end <= 100,
        "charging thresholds must remain consistent after concurrent storm: start={start}, end={end}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&backend.get_settings_json()).unwrap();
    assert!(parsed.is_object());
    backend.shutdown();
}

#[test]
fn r2_has_temporary_fan_curves_tracks_live_override_and_revert() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _) = build_backend(tmp.path(), Arc::new(MockSysfs::new()));
    assert!(
        !backend.has_temporary_fan_curves(),
        "fresh backend must report no temporary fan curves"
    );

    let pts = r#"[{"temp":40,"speed":50},{"temp":80,"speed":100}]"#;
    assert!(backend.set_fan_profile_cpu(pts));
    assert!(
        backend.has_temporary_fan_curves(),
        "SetFanProfileCPU must set live temporary fan curves flag"
    );

    assert!(backend.revert_fan_profiles());
    assert!(
        !backend.has_temporary_fan_curves(),
        "RevertFanProfiles must clear live temporary fan curves flag"
    );
    backend.shutdown();
}

#[test]
fn r2_save_custom_profile_cannot_disable_active_water_cooler() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _) = build_backend(tmp.path(), Arc::new(MockSysfs::new()));

    // Create and activate a custom profile with water cooler enabled
    let mut prof: ucc_core::UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    prof.id = "custom_wc_guard".to_string();
    prof.name = "Custom WC Guard".to_string();
    prof.fan.enable_water_cooler = true;
    let prof_json = serde_json::to_string(&prof).unwrap();
    assert!(backend.add_custom_profile(&prof_json));
    assert!(backend.set_active_profile("custom_wc_guard"));
    assert!(backend.enable_water_cooler(true));
    assert!(backend.is_water_cooler_enabled());

    // Updating the active custom profile with enableWaterCooler=false must NOT disable
    // the live water cooler (disabling must go through EnableWaterCooler(false) under ManageHardware).
    prof.fan.enable_water_cooler = false;
    let updated_json = serde_json::to_string(&prof).unwrap();
    assert!(backend.save_custom_profile(&updated_json));
    assert!(
        backend.is_water_cooler_enabled(),
        "SaveCustomProfile must not bypass EnableWaterCooler(false) to disable active WC"
    );
    backend.shutdown();
}

#[test]
fn rca_ssot_mutation_gate_blocks_mutators_across_blocked_states() {
    use ucc_daemon_core::HardwareDomain;
    use uccd::backend::MutationGatePolicy;

    #[derive(Clone, Copy)]
    enum BlockedState {
        EcPoisoned,
        CoolerSuspending,
        ShuttingDown,
        JournalBlocked,
        ReadOnlyPreview,
    }

    struct PreviewEnvGuard;
    impl Drop for PreviewEnvGuard {
        fn drop(&mut self) {
            std::env::remove_var("UCC_READ_ONLY_PREVIEW");
        }
    }

    let is_preview_child = std::env::var_os("UCC_TEST_RCA_GATE_PREVIEW_CHILD").is_some();
    let cases: &[(&str, BlockedState)] = if is_preview_child {
        &[("read_only_preview", BlockedState::ReadOnlyPreview)]
    } else {
        &[
            ("ec_poisoned", BlockedState::EcPoisoned),
            ("cooler_suspending", BlockedState::CoolerSuspending),
            ("shutting_down", BlockedState::ShuttingDown),
            ("journal_blocked", BlockedState::JournalBlocked),
            ("read_only_preview", BlockedState::ReadOnlyPreview),
        ]
    };

    for &(label, state) in cases {
        if matches!(state, BlockedState::ReadOnlyPreview) && !is_preview_child {
            // Isolate process-wide `UCC_READ_ONLY_PREVIEW` env mutation in a single-test subprocess
            // so concurrent tests in this binary never observe transient read-only preview state.
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "rca_ssot_mutation_gate_blocks_mutators_across_blocked_states",
                "--nocapture",
            ])
            .env("UCC_TEST_RCA_GATE_PREVIEW_CHILD", "1")
            .env_remove("UCC_READ_ONLY_PREVIEW");
            let out =
                common::run_output_with_timeout(cmd, std::time::Duration::from_secs(15)).unwrap();
            assert!(out.status.success(), "{label}: subprocess failed: {out:?}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("1 passed"),
                "{label}: subprocess must actually execute (got stdout: {stdout})"
            );
            continue;
        }

        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/max_brightness"),
            "1000",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/brightness"),
            "500",
        );
        sysfs.set_file(tmp.path().join("sys/devices/platform/uniwill/fn_lock"), "0");
        sysfs.set_file(
            tmp.path().join("sys/class/power_supply/BAT0/charge_type"),
            "Custom",
        );
        sysfs.set_file(
            tmp.path().join(
                "sys/devices/platform/tuxedo_keyboard/charging_profile/charging_profiles_available",
            ),
            "high_capacity balanced stationary",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/devices/platform/tuxedo_keyboard/charging_profile/charging_profile"),
            "balanced",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/devices/platform/tuxedo_keyboard/charging_priority/charging_priorities_available"),
            "charge_battery performance",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/devices/platform/tuxedo_keyboard/charging_priority/charging_priority"),
            "charge_battery",
        );

        struct MuxCapablePlatform {
            inner: Arc<MockPlatformBackend>,
            mux_writes: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl PlatformBackend for MuxCapablePlatform {
            fn kind(&self) -> PlatformBackendKind {
                self.inner.kind()
            }
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn capabilities(&self) -> PlatformCapabilities {
                self.inner.capabilities()
            }
            fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_fan_temp(fan_idx)
            }
            fn read_fan_speed_percent(
                &self,
                fan_idx: usize,
            ) -> Result<u8, ucc_hardware::PlatformError> {
                self.inner.read_fan_speed_percent(fan_idx)
            }
            fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, ucc_hardware::PlatformError> {
                self.inner.read_fan_rpm(fan_idx)
            }
            fn set_fan_speed_percent(
                &self,
                fan_idx: usize,
                percent: u8,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fan_speed_percent(fan_idx, percent)
            }
            fn set_fans_auto(&self) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fans_auto()
            }
            fn read_tdp(&self, index: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_tdp(index)
            }
            fn read_tdp_limits(
                &self,
                index: usize,
            ) -> Result<(i32, i32), ucc_hardware::PlatformError> {
                self.inner.read_tdp_limits(index)
            }
            fn set_tdp(&self, index: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tdp(index, watts)
            }
            fn read_perf_profile(&self) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_perf_profile()
            }
            fn set_perf_profile(
                &self,
                profile_code: i32,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_perf_profile(profile_code)
            }
            fn set_mode_enable(&self, enable: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode_enable(enable)
            }
            fn set_mode(&self, mode: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode(mode)
            }
            fn read_webcam(&self) -> Result<bool, ucc_hardware::PlatformError> {
                self.inner.read_webcam()
            }
            fn set_webcam(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_webcam(enabled)
            }
            fn read_tcc_offset(&self) -> Result<u8, ucc_hardware::PlatformError> {
                self.inner.read_tcc_offset()
            }
            fn set_tcc_offset(&self, offset_c: u8) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tcc_offset(offset_c)
            }
            fn read_pwup_level(&self) -> Result<u32, ucc_hardware::PlatformError> {
                self.inner.read_pwup_level()
            }
            fn set_pwup(
                &self,
                enable: bool,
                level: u32,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_pwup(enable, level)
            }
            fn set_lightbar_power(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_lightbar_power(enabled)
            }
            fn read_fn_lock(&self) -> Result<bool, ucc_hardware::PlatformError> {
                self.inner.read_fn_lock()
            }
            fn set_fn_lock(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fn_lock(enabled)
            }
            fn read_win_lock(&self) -> Result<bool, ucc_hardware::PlatformError> {
                self.inner.read_win_lock()
            }
            fn set_win_lock(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_win_lock(enabled)
            }
            fn read_usb_sleep_charging(&self) -> Result<bool, ucc_hardware::PlatformError> {
                self.inner.read_usb_sleep_charging()
            }
            fn set_usb_sleep_charging(
                &self,
                enabled: bool,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_usb_sleep_charging(enabled)
            }
            fn read_charge_thresholds(&self) -> Result<(u8, u8), ucc_hardware::PlatformError> {
                self.inner.read_charge_thresholds()
            }
            fn set_charge_thresholds(
                &self,
                start: u8,
                end: u8,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_charge_thresholds(start, end)
            }
            fn set_fan_boost(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fan_boost(enabled)
            }
            fn apply_ramfan_curve(
                &self,
                curve: &ucc_hardware::RamFanCurve,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.apply_ramfan_curve(curve)
            }
            fn poll_wmi_event(
                &self,
            ) -> Result<Option<ucc_hardware::UwccWmiEvent>, ucc_hardware::PlatformError>
            {
                self.inner.poll_wmi_event()
            }
            fn set_mux_boot_mode(
                &self,
                _mode: ucc_hardware::MuxBootMode,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.mux_writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            fn is_deadman_lease_claimed(&self) -> bool {
                self.inner.is_deadman_lease_claimed()
            }
            fn deadman_owner_generation(&self) -> Option<u64> {
                self.inner.deadman_owner_generation()
            }
            fn heartbeat_deadman(&self) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.heartbeat_deadman()
            }
            fn heartbeat_deadman_with_proof(
                &self,
                proof: ucc_hardware::ThermalCycleProof,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.heartbeat_deadman_with_proof(proof)
            }
            fn reset_deadman_lease(&self) {
                self.inner.reset_deadman_lease()
            }
        }

        seed_basic_sysfs(tmp.path(), &sysfs);
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        platform.set_fan_temp(0, 55);
        platform.set_fan_temp(1, 50);
        platform.set_fan_speed(0, 40);
        platform.set_fan_speed(1, 35);
        platform.set_tdp_limits(0, (15, 90));
        platform.set_tdp_limits(1, (20, 120));
        platform.set_tdp_limits(2, (25, 140));
        platform.set_tdp(0, 45).unwrap();
        platform.set_tdp(1, 65).unwrap();
        platform.set_tdp(2, 85).unwrap();
        platform.set_perf_profile(2).unwrap();
        platform.set_tcc_offset(10).unwrap();

        let mux_writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mux_platform: Arc<dyn PlatformBackend> = Arc::new(MuxCapablePlatform {
            inner: Arc::clone(&platform),
            mux_writes: Arc::clone(&mux_writes),
        });

        let lighting = Arc::new(MockLightingTransport::new());
        lighting.set_keyboard_caps(Some(KeyboardCapabilities {
            zones: 1,
            max_brightness: 255,
            max_red: 255,
            max_green: 255,
            max_blue: 255,
            led_ids: vec![0],
        }));
        lighting.set_lightbar_caps(Some(LightbarCapabilities {
            zones: 4,
            max_brightness: 255,
        }));

        let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform: mux_platform,
            sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        }));
        backend.activate_hardware();

        // Healthy baseline: all three SSOT policies permit mutation and seed fixtures succeed.
        assert_eq!(
            backend.check_mutation_gate(MutationGatePolicy::PreLock),
            Ok(()),
            "{label}: healthy baseline PreLock must succeed"
        );
        assert_eq!(
            backend.check_mutation_gate(MutationGatePolicy::PreLockWithJournal),
            Ok(()),
            "{label}: healthy baseline PreLockWithJournal must succeed"
        );
        assert_eq!(
            backend.check_mutation_gate(MutationGatePolicy::UnderHwLock),
            Ok(()),
            "{label}: healthy baseline UnderHwLock must succeed"
        );

        let mut custom_prof = default_office_profile();
        custom_prof.id = "rca-gate-prof".to_string();
        custom_prof.name = "RCA Gate Profile".to_string();
        let prof_json = serde_json::to_string(&custom_prof).unwrap();
        assert!(
            backend.save_custom_profile(&prof_json),
            "{label}: baseline save_custom_profile must succeed"
        );
        assert!(
            backend.set_active_profile("rca-gate-prof"),
            "{label}: baseline set_active_profile must succeed"
        );
        assert!(
            backend.save_custom_keyboard_profile(
                "rca-gate-kb",
                "RCA Gate KB",
                r#"[{"brightness":100,"red":10,"green":20,"blue":30}]"#,
            ),
            "{label}: baseline save_custom_keyboard_profile must succeed"
        );
        assert!(
            backend.set_display_brightness(60),
            "{label}: baseline set_display_brightness must succeed"
        );
        assert!(
            backend.set_charge_start_threshold(45),
            "{label}: baseline set_charge_start_threshold must succeed"
        );
        assert!(
            backend.set_charge_end_threshold(85),
            "{label}: baseline set_charge_end_threshold must succeed"
        );
        assert!(
            backend.set_mux_boot_mode("dgpu_only"),
            "{label}: baseline set_mux_boot_mode must succeed"
        );
        assert_eq!(
            mux_writes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{label}: baseline set_mux_boot_mode must reach platform backend"
        );

        // Induce the blocked state under test.
        let _preview_guard = match state {
            BlockedState::EcPoisoned => {
                backend
                    .facade()
                    .arbiter()
                    .mark_domain_poisoned(HardwareDomain::Ec);
                None
            }
            BlockedState::CoolerSuspending => {
                backend.on_system_suspend();
                None
            }
            BlockedState::ShuttingDown => {
                backend.begin_shutdown();
                None
            }
            BlockedState::JournalBlocked => {
                backend.facade().mark_journal_durability_unknown();
                None
            }
            BlockedState::ReadOnlyPreview => {
                std::env::set_var("UCC_READ_ONLY_PREVIEW", "1");
                assert!(ucc_config::is_read_only_preview());
                Some(PreviewEnvGuard)
            }
        };

        // Verify check_mutation_gate across all three policies.
        match state {
            BlockedState::EcPoisoned => {
                assert!(
                    backend
                        .check_mutation_gate(MutationGatePolicy::PreLock)
                        .is_err(),
                    "{label}: PreLock must fail closed when EC is poisoned"
                );
                assert!(
                    backend
                        .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
                        .is_err(),
                    "{label}: PreLockWithJournal must fail closed when EC is poisoned"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::UnderHwLock),
                    Err("daemon lifecycle or journal state does not permit mutations"),
                    "{label}: UnderHwLock must reject when EC is poisoned"
                );
            }
            BlockedState::CoolerSuspending => {
                assert!(
                    backend
                        .check_mutation_gate(MutationGatePolicy::PreLock)
                        .is_err(),
                    "{label}: PreLock must reject during suspend"
                );
                assert!(
                    backend
                        .check_mutation_gate(MutationGatePolicy::PreLockWithJournal)
                        .is_err(),
                    "{label}: PreLockWithJournal must reject during suspend"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::UnderHwLock),
                    Err("daemon lifecycle or journal state does not permit mutations"),
                    "{label}: UnderHwLock must reject during suspend"
                );
            }
            BlockedState::ShuttingDown => {
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::PreLock),
                    Err("Daemon shutting down"),
                    "{label}: PreLock must reject during shutdown"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::PreLockWithJournal),
                    Err("Daemon shutting down"),
                    "{label}: PreLockWithJournal must reject during shutdown"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::UnderHwLock),
                    Err("Daemon shutting down"),
                    "{label}: UnderHwLock must reject during shutdown"
                );
            }
            BlockedState::JournalBlocked => {
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::PreLock),
                    Ok(()),
                    "{label}: PreLock does not check profile journal state"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::PreLockWithJournal),
                    Err("daemon lifecycle or journal state does not permit mutations"),
                    "{label}: PreLockWithJournal must reject when journal is blocked"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::UnderHwLock),
                    Err("daemon lifecycle or journal state does not permit mutations"),
                    "{label}: UnderHwLock must reject when journal is blocked"
                );
            }
            BlockedState::ReadOnlyPreview => {
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::PreLock),
                    Err("Daemon is running in read-only preview mode"),
                    "{label}: PreLock must reject in read-only preview mode"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::PreLockWithJournal),
                    Err("Daemon is running in read-only preview mode"),
                    "{label}: PreLockWithJournal must reject in read-only preview mode"
                );
                assert_eq!(
                    backend.check_mutation_gate(MutationGatePolicy::UnderHwLock),
                    Ok(()),
                    "{label}: UnderHwLock checks lifecycle/journal state after PreLock preview gate"
                );
            }
        }

        // Clear hardware journal before probing D-Bus mutators so we also verify zero EC writes.
        platform.clear_journal();
        mux_writes.store(0, std::sync::atomic::Ordering::SeqCst);

        let mut updated_prof = custom_prof.clone();
        updated_prof.name = "RCA Gate Profile Updated".to_string();
        let updated_prof_json = serde_json::to_string(&updated_prof).unwrap();

        assert!(
            !backend.set_display_brightness(75),
            "{label}: set_display_brightness must be blocked"
        );
        assert!(
            !backend.set_webcam(false),
            "{label}: set_webcam must be blocked"
        );
        assert!(
            backend.set_fn_lock_status(true).is_err(),
            "{label}: set_fn_lock_status must be blocked"
        );
        assert!(
            !backend.set_hotkey_action("mode_button".to_string(), "cycle_profiles".to_string()),
            "{label}: set_hotkey_action(mode_button) must be blocked"
        );
        assert!(
            !backend.save_custom_profile(&updated_prof_json),
            "{label}: save_custom_profile must be blocked"
        );
        assert!(
            !backend.delete_custom_profile("rca-gate-prof"),
            "{label}: delete_custom_profile must be blocked"
        );
        assert!(
            !backend.delete_custom_keyboard_profile("rca-gate-kb"),
            "{label}: delete_custom_keyboard_profile must be blocked"
        );
        assert!(
            !backend.enable_water_cooler(true),
            "{label}: enable_water_cooler must be blocked"
        );
        assert!(
            !backend.set_charge_type("Standard"),
            "{label}: set_charge_type must be blocked"
        );
        assert!(
            !backend.set_charging_profile("stationary"),
            "{label}: set_charging_profile must be blocked"
        );
        assert!(
            !backend.set_charging_priority("performance"),
            "{label}: set_charging_priority must be blocked"
        );
        assert!(
            !backend.set_charge_start_threshold(50),
            "{label}: set_charge_start_threshold must be blocked"
        );
        assert!(
            !backend.set_charge_end_threshold(90),
            "{label}: set_charge_end_threshold must be blocked"
        );
        assert!(
            !backend.set_mux_boot_mode("dgpu_only"),
            "{label}: set_mux_boot_mode must be blocked"
        );
        assert!(
            !backend.set_nvidia_power_offset(15),
            "{label}: set_nvidia_power_offset must be blocked"
        );

        assert_eq!(
            sysfs
                .read(
                    &tmp.path()
                        .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
                )
                .ok()
                .map(|s| s.trim().to_string()),
            Some("45".to_string()),
            "{label}: blocked set_charge_start_threshold must not mutate sysfs"
        );
        assert_eq!(
            sysfs
                .read(
                    &tmp.path()
                        .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
                )
                .ok()
                .map(|s| s.trim().to_string()),
            Some("85".to_string()),
            "{label}: blocked set_charge_end_threshold must not mutate sysfs"
        );
        assert!(
            platform.journal().is_empty(),
            "{label}: blocked mutators must not issue EC writes; journal: {:?}",
            platform.journal()
        );
        assert_eq!(
            mux_writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{label}: blocked set_mux_boot_mode must not reach platform backend"
        );

        backend.shutdown();
    }
}

#[test]
fn barrier_repro_suspend_blocks_admission_and_resume_restores_mutations() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;
    use std::thread;

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC0/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC0/online"), "1");
    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);
    backend.activate_hardware();

    let mut p_a = default_office_profile();
    p_a.charging.start_threshold = Some(45);
    p_a.charging.end_threshold = Some(85);
    let json_a = serde_json::to_string(&p_a).unwrap();

    // Reproduce the exact CI schedule where suspend completes before mutators run:
    // Phase 1 (suspended): admission MUST deterministically reject 100% of mutations (0 successes).
    // Phase 2 (resumed): admission MUST deterministically permit mutations (>0 successes).
    let b_after_suspend = Arc::new(Barrier::new(2));
    let b_after_suspended_attempts = Arc::new(Barrier::new(2));
    let b_after_resume = Arc::new(Barrier::new(2));
    let suspended_ok = Arc::new(AtomicUsize::new(0));
    let resumed_ok = Arc::new(AtomicUsize::new(0));

    let b1 = Arc::clone(&backend);
    let s1 = Arc::clone(&b_after_suspend);
    let s2 = Arc::clone(&b_after_suspended_attempts);
    let s3 = Arc::clone(&b_after_resume);
    let lifecycle_thread = thread::spawn(move || {
        b1.on_system_suspend();
        s1.wait();
        s2.wait();
        b1.on_system_resume();
        s3.wait();
    });

    let b2 = Arc::clone(&backend);
    let m1 = Arc::clone(&b_after_suspend);
    let m2 = Arc::clone(&b_after_suspended_attempts);
    let m3 = Arc::clone(&b_after_resume);
    let susp_cnt = Arc::clone(&suspended_ok);
    let res_cnt = Arc::clone(&resumed_ok);
    let mutator_thread = thread::spawn(move || {
        m1.wait();
        if b2.apply_profile(&json_a) {
            susp_cnt.fetch_add(1, Ordering::Relaxed);
        }
        if b2.set_manual_power_mode("ac") {
            susp_cnt.fetch_add(1, Ordering::Relaxed);
        }
        if b2.set_charge_start_threshold(35) {
            susp_cnt.fetch_add(1, Ordering::Relaxed);
        }
        m2.wait();
        m3.wait();
        if b2.apply_profile(&json_a) {
            res_cnt.fetch_add(1, Ordering::Relaxed);
        }
        if b2.set_manual_power_mode("ac") {
            res_cnt.fetch_add(1, Ordering::Relaxed);
        }
        if b2.set_charge_start_threshold(35) {
            res_cnt.fetch_add(1, Ordering::Relaxed);
        }
    });

    lifecycle_thread.join().unwrap();
    mutator_thread.join().unwrap();

    assert_eq!(
        suspended_ok.load(Ordering::Relaxed),
        0,
        "admission must deterministically block all mutations while suspended"
    );
    assert!(
        resumed_ok.load(Ordering::Relaxed) >= 2,
        "mutations must deterministically succeed once resumed (got {})",
        resumed_ok.load(Ordering::Relaxed)
    );
    backend.shutdown();
}

#[test]
fn f16_display_refresh_rate_returns_false_and_matches_capabilities_json() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);

    assert!(
        !backend.set_display_refresh_rate("eDP-1", 120),
        "SetDisplayRefreshRate must return false (refresh-rate switching is owned by ucc-session-agent)"
    );

    let caps_raw = backend.get_capabilities_json();
    let caps_val: Value = serde_json::from_str(&caps_raw).expect("valid capabilities JSON");
    assert_eq!(
        caps_val["displayRefreshRateSupported"],
        Value::Bool(false),
        "GetCapabilitiesJSON must honestly advertise displayRefreshRateSupported=false"
    );
    let caps_dto: ucc_contracts::GetCapabilitiesResponseDto =
        serde_json::from_str(&caps_raw).expect("GetCapabilitiesResponseDto must still deserialize");
    assert_eq!(caps_dto.contract_version, ucc_contracts::CONTRACT_VERSION);
    backend.shutdown();
}

#[test]
fn f18_water_cooler_led_mode_rejects_out_of_range_without_persisting() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);

    for mode in 0..=3 {
        assert!(
            backend.set_water_cooler_led_color(10, 20, 30, mode),
            "valid water cooler LED mode {mode} must be accepted"
        );
    }

    let settings_path = tmp.path().join("settings.json");
    let before_raw = std::fs::read_to_string(&settings_path).expect("settings.json written");
    let before_val: Value = serde_json::from_str(&before_raw).expect("valid settings.json");
    assert_eq!(before_val["waterCoolerLed"]["ledMode"], json!(3));

    for invalid_mode in [-1, 4, 5, 10] {
        assert!(
            !backend.set_water_cooler_led_color(200, 100, 50, invalid_mode),
            "out-of-range water cooler LED mode {invalid_mode} must be rejected"
        );
    }

    let after_raw = std::fs::read_to_string(&settings_path).expect("settings.json still readable");
    let after_val: Value = serde_json::from_str(&after_raw).expect("valid settings.json");
    assert_eq!(
        after_val["waterCoolerLed"], before_val["waterCoolerLed"],
        "rejected LED mode must not mutate waterCoolerLed in settings.json"
    );
    backend.shutdown();
}

#[test]
fn f27_register_power_request_via_execute_action_cleaned_on_disconnect_including_named_pipe() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, _platform, _lighting) = build_backend(tmp.path(), sysfs);
    backend.activate_hardware();

    // Named Pipe sender (`pipe:...`)
    let pipe_req = ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.power.register_request"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(
            ucc_contracts::CoreCommand::RegisterPowerRequest {
                app_id: "game-pipe".to_string(),
                mode: "ac".to_string(),
                ttl_ms: None,
            },
        ),
        lease: None,
    };
    let pipe_resp: ucc_contracts::ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &serde_json::to_string(&pipe_req).unwrap(),
            "pipe:4242",
            None,
            ucc_contracts::PrivilegeLevel::Control,
            true,
        ))
        .unwrap();
    assert!(matches!(
        pipe_resp.outcome,
        ucc_contracts::ActionOutcome::Applied { .. }
    ));

    // D-Bus unique sender (`:1.x`)
    let dbus_req = ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.power.register_request"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(
            ucc_contracts::CoreCommand::RegisterPowerRequest {
                app_id: "game-dbus".to_string(),
                mode: "ac".to_string(),
                ttl_ms: None,
            },
        ),
        lease: None,
    };
    let dbus_resp: ucc_contracts::ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &serde_json::to_string(&dbus_req).unwrap(),
            ":1.77",
            Some(1000),
            ucc_contracts::PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(matches!(
        dbus_resp.outcome,
        ucc_contracts::ActionOutcome::Applied { .. }
    ));

    let policy_before: Value = serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert_eq!(
        policy_before["registered_apps"].as_array().unwrap().len(),
        2
    );

    backend.on_client_disconnected("pipe:4242");
    let policy_mid: Value = serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert_eq!(
        policy_mid["registered_apps"].as_array().unwrap().len(),
        1,
        "Named Pipe disconnect must evict RegisterPowerRequest without leaking"
    );

    backend.on_client_disconnected(":1.77");
    let policy_after: Value = serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert!(
        policy_after["registered_apps"]
            .as_array()
            .unwrap()
            .is_empty(),
        "D-Bus disconnect must evict RegisterPowerRequest without leaking"
    );
    backend.shutdown();
}

#[test]
fn f35_read_getters_are_strictly_read_only_without_hardware_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let clock = Arc::new(ucc_hardware::MockClock::new());
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    platform.set_fan_temp(0, 55);
    platform.set_fan_temp(1, 50);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 120));
    platform.set_tdp_limits(2, (25, 140));
    platform.set_perf_profile(2).unwrap();

    let lighting = Arc::new(MockLightingTransport::new());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform: platform.clone(),
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        })
        .with_clock(Arc::clone(&clock) as Arc<dyn ucc_hardware::Clock>),
    );
    backend.activate_hardware();

    // Register a short-TTL power request and a short-TTL temporary profile lease.
    let power_req = ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.power.register_request"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(
            ucc_contracts::CoreCommand::RegisterPowerRequest {
                app_id: "short-ttl-app".to_string(),
                mode: "bat".to_string(),
                ttl_ms: Some(500),
            },
        ),
        lease: None,
    };
    let power_resp: ucc_contracts::ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &serde_json::to_string(&power_req).unwrap(),
            ":1.90",
            Some(1000),
            ucc_contracts::PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(
        matches!(
            power_resp.outcome,
            ucc_contracts::ActionOutcome::Applied { .. }
        ),
        "RegisterPowerRequest must return Applied, got: {:?}",
        power_resp.outcome
    );

    let temp_req = ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.profile.set_temp"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(ucc_contracts::LeaseSpec {
            scope: ucc_contracts::LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
        }),
    };
    let temp_resp: ucc_contracts::ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &serde_json::to_string(&temp_req).unwrap(),
            ":1.90",
            Some(1000),
            ucc_contracts::PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(
        matches!(
            temp_resp.outcome,
            ucc_contracts::ActionOutcome::Applied { .. }
        ),
        "SetTempProfile must return Applied, got: {:?}",
        temp_resp.outcome
    );

    // Verify both entries are active before advancing the clock (public GetPowerPolicyJSON redacts owner/name/reason).
    let policy_before: Value = serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert!(
        policy_before["registered_apps"]
            .as_array()
            .is_some_and(|apps| apps.len() == 1
                && apps[0]["force_mode"] == "bat"
                && apps[0]["name"] == "redacted"
                && apps[0]["owner"] == "redacted"),
        "redacted power request must be present in registered_apps before TTL expiry: {policy_before}"
    );
    let leases_before: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.90", Some(1000))).unwrap();
    assert!(
        !leases_before.leases.is_empty(),
        "temporary profile lease must be present before TTL expiry"
    );

    // Advance awake clock past both TTLs so entries are expired.
    clock.set_awake_now(10_000_000_000);
    let writes_before = platform.journal().len();

    let _state = backend.get_power_state();
    let policy_val: Value = serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    let leases_dto: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.90", Some(1000))).unwrap();

    assert_eq!(
        platform.journal().len(),
        writes_before,
        "GetPowerState, GetPowerPolicyJSON, and GetActiveLeasesJSON must NOT mutate hardware on OffloadLane::Read"
    );
    assert!(
        policy_val["registered_apps"].as_array().unwrap().is_empty(),
        "expired power request must be filtered in memory"
    );
    assert!(
        leases_dto.leases.is_empty(),
        "expired lease must be filtered in memory"
    );
    backend.shutdown();
}

#[test]
fn a2_rc_007_unknown_platform_backend_choice_fails_closed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use ucc_hardware::{DmiInfo, PlatformBackendSelection};

    assert!(
        uccd::backend::resolve_platform_backend_choice_checked(Some("bogus_backend"), None)
            .is_err(),
        "unknown UCC_PLATFORM_BACKEND must return Err"
    );
    assert!(
        uccd::backend::resolve_platform_backend_choice_checked(Some("bogus_backend"), Some("uwcc"))
            .is_err(),
        "unknown UCC_PLATFORM_BACKEND must not silently fall back to settings or Auto"
    );
    assert!(
        uccd::backend::resolve_platform_backend_choice_checked(None, Some("unknown_cfg")).is_err(),
        "unknown settings.platform_backend must return Err"
    );
    assert_eq!(
        uccd::backend::resolve_platform_backend_choice_checked(None, None).unwrap(),
        PlatformBackendSelection::Auto
    );
    assert_eq!(
        uccd::backend::resolve_platform_backend_choice_checked(Some("  "), Some("uwcc")).unwrap(),
        PlatformBackendSelection::Uwcc
    );

    let sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let dmi = DmiInfo::default();
    let uwcc_called = AtomicBool::new(false);
    let tuxedo_called = AtomicBool::new(false);
    let selected = uccd::select_platform_backend_with_openers(
        Some("bogus_backend"),
        Some("uwcc"),
        &dmi,
        &sysfs,
        || {
            uwcc_called.store(true, Ordering::SeqCst);
            None
        },
        || {
            tuxedo_called.store(true, Ordering::SeqCst);
            None
        },
    );
    assert_eq!(selected.kind(), PlatformBackendKind::Unsupported);
    assert!(!selected.is_available());
    assert!(
        !uwcc_called.load(Ordering::SeqCst) && !tuxedo_called.load(Ordering::SeqCst),
        "fail-closed platform selection must not open uwcc or tuxedo_io on unknown env override"
    );
}

#[test]
fn r3_w4_1_nvidia_power_offset_domain_matches_ctgp_limits_not_platform_availability() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use ucc_daemon_core::HardwareDomain;
    use ucc_hardware::PlatformError;

    struct CtgpAwarePlatform {
        inner: Arc<MockPlatformBackend>,
        ctgp_limits: Option<(i32, i32)>,
        ctgp_written: AtomicBool,
    }

    impl PlatformBackend for CtgpAwarePlatform {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn read_perf_profile(&self) -> Result<i32, PlatformError> {
            self.inner.read_perf_profile()
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
            self.ctgp_limits
        }
        fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
            self.ctgp_limits
                .map(|(min_w, _)| min_w)
                .ok_or(PlatformError::Unsupported("no EC cTGP"))
        }
        fn set_ctgp_watts(&self, _watts: i32) -> Result<(), PlatformError> {
            self.ctgp_written.store(true, Ordering::SeqCst);
            if self.ctgp_limits.is_some() {
                Ok(())
            } else {
                Err(PlatformError::Unsupported("no EC cTGP"))
            }
        }
    }

    let make_backend = |tmp: &Path,
                        sysfs: Arc<MockSysfs>,
                        ctgp_limits: Option<(i32, i32)>|
     -> (Arc<LiveUccdBackend>, Arc<CtgpAwarePlatform>) {
        let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        inner.set_perf_profile(2).unwrap();
        let platform = Arc::new(CtgpAwarePlatform {
            inner,
            ctgp_limits,
            ctgp_written: AtomicBool::new(false),
        });
        let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
            device_name: "R3-W4-1 Laptop".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(tmp.join("settings.json")),
            sys_root: tmp.to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.join("sys"),
                tmp.join("proc"),
                default_process_runner(),
                tmp.join("bin"),
            ),
            lid_policy: LidPolicyConfig::default(),
        }));
        (backend, platform)
    };

    // 1. Platform is available (`TuxedoIo` / WMI-only `Uwcc`) with NO sysfs ctgp_offset and
    //    `read_ctgp_limits() == None`: must arbitrate under `HardwareDomain::Nvml`, NOT `Ec`.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let (backend, platform) = make_backend(tmp.path(), sysfs, None);
        assert!(platform.is_available());
        assert_eq!(
            backend.nvidia_power_offset_domain(),
            HardwareDomain::Nvml,
            "platform without read_ctgp_limits() must arbitrate under HardwareDomain::Nvml"
        );
        backend.shutdown();
    }

    // 2. Platform provides EC cTGP limits (`read_ctgp_limits() == Some((80, 140))`) without sysfs:
    //    must arbitrate under `HardwareDomain::Ec` and fail closed when `Ec` is poisoned.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let (backend, platform) = make_backend(tmp.path(), sysfs, Some((80, 140)));
        backend.activate_hardware();
        assert_eq!(
            backend.nvidia_power_offset_domain(),
            HardwareDomain::Ec,
            "platform with read_ctgp_limits() must arbitrate under HardwareDomain::Ec"
        );
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);
        assert!(
            !backend.set_nvidia_power_offset(10),
            "poisoned Ec domain must block set_nvidia_power_offset when EC cTGP is active"
        );
        assert!(
            !platform.ctgp_written.load(Ordering::SeqCst),
            "poisoned Ec domain must prevent EC set_ctgp_watts I/O"
        );
        backend.shutdown();
    }

    // 3. Sysfs `tuxedo_nvidia_power_ctrl/ctgp_offset` takes precedence -> `SysfsDevice`.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(
            tmp.path()
                .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
            "10",
        );
        let (backend, _platform) = make_backend(tmp.path(), sysfs, Some((80, 140)));
        assert_eq!(
            backend.nvidia_power_offset_domain(),
            HardwareDomain::SysfsDevice,
            "sysfs ctgp_offset path must arbitrate under HardwareDomain::SysfsDevice"
        );
        backend.shutdown();
    }
}

#[test]
fn r10_w4_3_arbited_mutator_holds_ec_conflict_lock_across_hw_io_and_allows_same_domain_reentry() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};
    use ucc_contracts::{CallerPrincipal, LeasePriority, LeaseRequest, LeaseResource, LeaseScope};
    use ucc_daemon_core::{ArbiterPriority, HardwareDomain};
    use ucc_hardware::PlatformError;

    struct GatedEcPlatform {
        inner: Arc<MockPlatformBackend>,
        armed: AtomicBool,
        set_perf_profile_calls: AtomicUsize,
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl PlatformBackend for GatedEcPlatform {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn read_perf_profile(&self) -> Result<i32, PlatformError> {
            self.inner.read_perf_profile()
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.set_perf_profile_calls.fetch_add(1, Ordering::SeqCst);
            if self.armed.swap(false, Ordering::SeqCst) {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn read_webcam(&self) -> Result<bool, PlatformError> {
            self.inner.read_webcam()
        }
        fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
            self.inner.set_webcam(enabled)
        }
        fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
            self.inner.read_tcc_offset()
        }
        fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
            self.inner.set_tcc_offset(offset_c)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    inner.set_fan_temp(0, 55);
    inner.set_fan_temp(1, 50);
    inner.set_fan_speed(0, 40);
    inner.set_fan_speed(1, 35);
    inner.set_tdp_limits(0, (15, 90));
    inner.set_tdp_limits(1, (20, 120));
    inner.set_tdp_limits(2, (25, 140));
    inner.set_tdp(0, 45).unwrap();
    inner.set_tdp(1, 65).unwrap();
    inner.set_tdp(2, 85).unwrap();
    inner.set_perf_profile(1).unwrap();
    inner.set_tcc_offset(10).unwrap();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let platform = Arc::new(GatedEcPlatform {
        inner: Arc::clone(&inner),
        armed: AtomicBool::new(false),
        set_perf_profile_calls: AtomicUsize::new(0),
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
    });

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "R10-W4-3 Laptop".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
        lighting_transport: Arc::new(MockLightingTransport::new()),
        config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.path().join("sys"),
            tmp.path().join("proc"),
            default_process_runner(),
            tmp.path().join("bin"),
        ),
        lid_policy: LidPolicyConfig::default(),
    }));
    backend.activate_hardware();

    // Save a custom profile that writes EC perf profile ("overboost" -> 3) when applied.
    let mut prof = default_high_performance_profile();
    prof.id = "r10-w4-3-arb-gate".into();
    prof.name = "R10-W4-3 Arb Gate".into();
    prof.odm_profile_name = Some("overboost".into());
    prof.odm_power_limits = vec![45, 65, 85];
    assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Ensure current EC perf profile differs from overboost (3), then arm the EC write gate.
    inner.set_perf_profile(1).unwrap();
    platform.armed.store(true, Ordering::SeqCst);

    let b_worker = Arc::clone(&backend);
    let handle = std::thread::spawn(move || b_worker.set_temp_profile("r10-w4-3-arb-gate"));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("set_temp_profile must reach EC set_perf_profile I/O");

    // P1-01: `run_arbited_write` holds `PhysicalBus::EcAcpi` (and `caller_in_flight`) for the
    // entire duration of `op()`, so a conflicting `HidLighting` write must wait / time out
    // while `set_temp_profile` is inside EC `set_perf_profile` I/O.
    let concurrent_res = backend.facade().arbiter().execute_sync(
        HardwareDomain::HidLighting,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(80),
        |_| (),
    );
    assert!(
        concurrent_res.is_err(),
        "expected run_arbited_write to hold PhysicalBus::EcAcpi across EC I/O, got {concurrent_res:?}"
    );

    let _ = release_tx.send(());
    assert!(
        handle.join().expect("set_temp_profile thread"),
        "set_temp_profile must succeed once EC write completes"
    );

    // Once `set_temp_profile` exits `run_arbited_write`, `EcAcpi` is released immediately.
    let after_res = backend.facade().arbiter().execute_sync(
        HardwareDomain::HidLighting,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_secs(2),
        |_| (),
    );
    assert!(
        after_res.is_ok(),
        "HidLighting must succeed after set_temp_profile releases EcAcpi bus, got {after_res:?}"
    );

    // Verify same-domain reentrancy on `Ec` (`R9-W5-1`): power-policy mutators hold
    // `IN_ARBITED_WRITE = Some(HardwareDomain::Ec)` while calling `reconcile_power_state`.
    // With a surviving M16 `LeaseResource::TempProfile` lease (`revoke_on_power_state_change: false`),
    // `reconcile_power_state_checked` enters `apply_reconciled_lease_profile` ->
    // `set_temp_profile_with_resume_and_lease`, which performs a nested
    // `run_arbited_write(HardwareDomain::Ec, ...)`. If nested `run_arbited_write` returned `None`,
    // EC `set_perf_profile(3)` and active-profile/StateStore commits below would not occur.
    assert!(backend.set_temp_profile(""));
    let base_active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_ne!(
        base_active["id"], "r10-w4-3-arb-gate",
        "clearing legacy temp profile must restore base profile before lease re-entry check"
    );

    let _surviving_lease = backend
        .facade()
        .lease_manager()
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: CallerPrincipal::internal("r10-w4-3-reentry"),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "r10-w4-3-arb-gate" }),
            },
            0,
        )
        .expect("acquire surviving M16 TempProfile lease");
    assert_eq!(
        backend
            .facade()
            .active_temp_profile_lease_target()
            .as_deref(),
        Some("r10-w4-3-arb-gate")
    );

    // 1. `set_manual_power_mode("bat")`: power_ac -> power_bat triggers
    //    `apply_reconciled_lease_profile` -> nested EC `set_temp_profile_with_resume_and_lease`.
    inner.set_perf_profile(1).unwrap();
    let calls_before_manual = platform.set_perf_profile_calls.load(Ordering::SeqCst);
    assert!(backend.set_manual_power_mode("bat"));
    assert!(
        platform.set_perf_profile_calls.load(Ordering::SeqCst) > calls_before_manual,
        "set_manual_power_mode must execute nested EC set_perf_profile via apply_reconciled_lease_profile"
    );
    assert_eq!(
        inner.read_perf_profile().unwrap(),
        3,
        "nested EC set_temp_profile_with_resume_and_lease must apply overboost (3)"
    );
    let active_after_manual: Value =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(
        active_after_manual["id"], "r10-w4-3-arb-gate",
        "nested lease reconcile must commit leased profile as active_profile"
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .snapshot()
            .desired
            .active_profile_id,
        "r10-w4-3-arb-gate",
        "nested lease reconcile must commit leased profile in M16 StateStore"
    );

    // 2. `register_power_request` and `unregister_power_request` under physical Battery + Auto
    //    manual mode transition power_bat -> power_ac -> power_bat, each re-entering the EC
    //    arbiter via `apply_reconciled_lease_profile` -> `set_temp_profile_with_resume_and_lease`.
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "0");
    assert!(backend.set_manual_power_mode("auto"));

    inner.set_perf_profile(1).unwrap();
    let calls_before_reg = platform.set_perf_profile_calls.load(Ordering::SeqCst);
    assert!(backend.register_power_request("r10-w4-3-app", "reentry check", "ac"));
    assert!(
        platform.set_perf_profile_calls.load(Ordering::SeqCst) > calls_before_reg,
        "register_power_request must execute nested EC set_perf_profile via apply_reconciled_lease_profile"
    );
    assert_eq!(
        inner.read_perf_profile().unwrap(),
        3,
        "register_power_request nested lease reconcile must re-apply overboost (3)"
    );

    inner.set_perf_profile(1).unwrap();
    let calls_before_unreg = platform.set_perf_profile_calls.load(Ordering::SeqCst);
    assert!(backend.unregister_power_request("r10-w4-3-app"));
    assert!(
        platform.set_perf_profile_calls.load(Ordering::SeqCst) > calls_before_unreg,
        "unregister_power_request must execute nested EC set_perf_profile via apply_reconciled_lease_profile"
    );
    assert_eq!(
        inner.read_perf_profile().unwrap(),
        3,
        "unregister_power_request nested lease reconcile must re-apply overboost (3)"
    );

    assert_eq!(
        backend
            .facade()
            .revoke_temp_profile_leases_for("r10-w4-3-arb-gate"),
        1,
        "surviving TempProfile lease must be cleanly revocable after re-entry checks"
    );
    assert!(backend.set_temp_profile(""));

    backend.shutdown();
}
#[test]
fn r10_3_partial_apply_fan_profiles_preserves_existing_temporary_cpu_curve() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform, _lighting) = build_backend(tmp.path(), Arc::new(MockSysfs::new()));
    backend.activate_hardware();

    // Set a distinct temporary CPU fan curve (flat 88% across all temperatures).
    let cpu_pts = r#"[{"temp":20,"speed":88},{"temp":100,"speed":88}]"#;
    assert!(backend.set_fan_profile_cpu(cpu_pts));
    for _ in 0..10 {
        let _ = backend.tick_fans_once();
    }
    assert_eq!(
        platform.read_fan_speed_percent(0).unwrap(),
        88,
        "set_fan_profile_cpu must drive CPU fan speed to 88%"
    );

    // Apply a partial temporary fan profile touching only the pump channel;
    // the previously set temporary CPU curve must NOT be clobbered by active_profile.
    let pump_only = r#"{"pump":[{"temp":30,"speed":1},{"temp":70,"speed":3}]}"#;
    assert!(backend.apply_fan_profiles(pump_only));
    for _ in 0..5 {
        let _ = backend.tick_fans_once();
    }
    assert!(
        backend.has_temporary_fan_curves(),
        "temporary fan curves must remain active after partial apply_fan_profiles"
    );
    assert_eq!(
        platform.read_fan_speed_percent(0).unwrap(),
        88,
        "partial apply_fan_profiles({{\"pump\": ...}}) must preserve existing temporary CPU curve"
    );

    assert!(backend.revert_fan_profiles());
    backend.shutdown();
}

#[test]
fn a4_p1_thermal_watchdog_fences_when_cpu_sensor_dead_from_boot_with_live_gpu() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    platform.set_fan_temp(0, 0);
    platform.set_fan_temp(1, 45);
    let lighting = Arc::new(MockLightingTransport::new());
    let clock = Arc::new(ucc_hardware::MockClock::new());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform: platform.clone(),
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig::default(),
        })
        .with_clock(Arc::clone(&clock) as Arc<dyn ucc_hardware::Clock>),
    );
    backend.activate_hardware();

    let _ = backend.tick_fans_once();
    // Advance beyond the 3s sensor watchdog window while CPU remains dead and GPU stays valid.
    clock.advance(Duration::from_millis(3_150));
    let _ = backend.tick_fans_once();

    assert!(
        backend.facade().is_manual_thermal_override_blocked(),
        "thermal watchdog must fail closed (block manual thermal overrides) when CPU sensor is dead from boot even if GPU sensor is valid"
    );
    backend.shutdown();
}
