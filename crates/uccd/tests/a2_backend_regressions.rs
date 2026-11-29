// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Agent 2.4 (`uccd/src/backend/{profile_tx,cooling,lighting_power,display_gpu,dbus_impl}.rs`):
//! - `temp_profile_name` survives 200ms `reconcile_power_state(false)`, resets on `set_temp_profile("")`,
//!   and clears on `apply_profile()`.
//! - Unified `TxUndo` rolls back `TCC`, `charging`, `cTGP`, and `keyboard` on transaction failure.
//! - `MAX_CUSTOM_FAN_PROFILES = 64` and `MAX_CUSTOM_KEYBOARD_PROFILES = 64` caps + strict JSON validation.
//! - Extended live EC JSON fields in `GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, and `GetSystemInfoJSON`.
//! - `GetModeButtonAction` / `SetModeButtonAction` validation, persistence, and EC `set_mode_enable`.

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

    backend.set_sensor_data_collection_status(true);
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
        backend.set_sensor_data_collection_status(false);
        assert!(!backend.get_sensor_data_collection_status());
        backend.set_dgpu_d0_metrics(false);
        backend.set_monitor_history_horizon(1800);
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

        // Camera (0x00D0) -> toggle_webcam
        assert!(backend.set_webcam(true));
        let cam_evt = UwccWmiEvent {
            timestamp_ns: 3,
            code: 0x00D0,
            payload: 0,
        };
        backend.handle_wmi_hotkey_action("camera", "toggle_webcam", cam_evt, Some(&uinput));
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
