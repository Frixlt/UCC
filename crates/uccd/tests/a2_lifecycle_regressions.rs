// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Agent 2.5 (lifecycle, clean EC handoff, 0x00B0 mode button,
//! PID lock safety, sleep-state directory permissions, and ucc-sleep hardening).

use serde_json::Value;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use ucc_config::{create_default_settings, default_high_performance_profile, ConfigManager};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    MockUinputEmitter, PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformWrite,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{
    prepare_sleep_with_ec_handoff, resolve_systemctl_bin, LidPolicyConfig, LiveUccdBackend,
    PidLock, SleepOperations, SleepState, SleepStateStore, UccdDependencies, WakeupPolicy,
};

fn default_uniwill_caps() -> PlatformCapabilities {
    uniwill_caps(false)
}

fn uniwill_caps(water_cooler_supported: bool) -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            water_cooler_supported,
            webcam_switch: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    }
}

fn build_test_backend(tmp: &Path) -> (Arc<LiveUccdBackend>, Arc<MockPlatformBackend>) {
    build_test_backend_with(tmp, default_uniwill_caps(), Arc::new(MockSysfs::new()))
}

fn build_test_backend_with(
    tmp: &Path,
    caps: PlatformCapabilities,
    sysfs: Arc<MockSysfs>,
) -> (Arc<LiveUccdBackend>, Arc<MockPlatformBackend>) {
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "55000");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");

    let platform = Arc::new(MockPlatformBackend::new(caps));
    platform.set_fan_temp(0, 55);
    platform.set_fan_temp(1, 50);
    platform.set_fan_speed(0, 40);
    platform.set_fan_speed(1, 35);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 120));
    platform.set_tdp_limits(2, (25, 140));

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
        device_name: "Test Uniwill 0x1A".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting,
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
        lid_policy: LidPolicyConfig::default(),
    }));
    (backend, platform)
}

#[test]
fn shutdown_explicitly_calls_set_mode_enable_false_and_set_fans_auto() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform) = build_test_backend(tmp.path());
    backend.activate_hardware();
    platform.clear_journal();

    backend.shutdown();

    let journal = platform.journal();
    assert!(
        journal.contains(&PlatformWrite::SetModeEnable(false)),
        "shutdown() must explicitly clear 0x0741 BIT(0) via set_mode_enable(false); journal: {journal:?}"
    );
    assert!(
        journal.contains(&PlatformWrite::SetFansAuto),
        "shutdown() must explicitly restore firmware fan auto control via set_fans_auto(); journal: {journal:?}"
    );
}

#[test]
fn on_system_suspend_explicitly_calls_set_mode_enable_false_and_set_fans_auto() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform) = build_test_backend(tmp.path());
    backend.activate_hardware();
    platform.clear_journal();

    backend.on_system_suspend();

    let journal = platform.journal();
    assert!(
        journal.contains(&PlatformWrite::SetModeEnable(false)),
        "on_system_suspend() must explicitly clear 0x0741 BIT(0) via set_mode_enable(false); journal: {journal:?}"
    );
    assert!(
        journal.contains(&PlatformWrite::SetFansAuto),
        "on_system_suspend() must explicitly restore firmware fan auto control via set_fans_auto(); journal: {journal:?}"
    );
}

#[test]
fn pid_lock_drop_does_not_remove_replaced_file_with_different_inode() {
    let tmp = tempfile::tempdir().unwrap();
    let pid_path = tmp.path().join("uccd.pid");

    let lock = PidLock::acquire(&pid_path).expect("acquire initial PID lock");
    let orig_ino = fs::symlink_metadata(&pid_path).unwrap().ino();

    // Simulate another process replacing the PID file at the same path with a brand-new inode.
    let replacement = tmp.path().join("uccd.pid.new");
    fs::write(&replacement, "99999\n").unwrap();
    fs::rename(&replacement, &pid_path).unwrap();
    let new_ino = fs::symlink_metadata(&pid_path).unwrap().ino();
    assert_ne!(orig_ino, new_ino, "replacement file must have a new inode");

    // Dropping the old lock must NOT unlink the replaced file.
    drop(lock);
    assert!(
        pid_path.exists(),
        "PidLock::drop must not delete a replaced PID file with a different (dev, ino)"
    );
    assert_eq!(fs::read_to_string(&pid_path).unwrap(), "99999\n");

    // Conversely, dropping a lock whose inode still matches MUST remove the file.
    fs::remove_file(&pid_path).unwrap();
    let lock2 = PidLock::acquire(&pid_path).expect("acquire second PID lock");
    assert!(pid_path.exists());
    drop(lock2);
    assert!(
        !pid_path.exists(),
        "PidLock::drop should remove the PID file when (dev, ino) still matches"
    );
}

#[test]
fn sleep_state_store_creates_directory_with_mode_0700() {
    let tmp = tempfile::tempdir().unwrap();
    let nested_dir = tmp.path().join("ucc-sleep-dir");
    let state_path = nested_dir.join("sleep-state.json");
    let uid = nix::unistd::geteuid().as_raw();

    let store = SleepStateStore::new(&state_path, uid);
    store
        .save(&SleepState {
            was_active: true,
            manual_mode: "ac".to_string(),
            cooler_enabled: false,
        })
        .expect("save sleep state");

    let meta = fs::symlink_metadata(&nested_dir).expect("stat created sleep dir");
    let perms = meta.mode() & 0o777;
    assert_eq!(
        perms, 0o700,
        "SleepStateStore must create its parent directory with mode 0o700, got {:o}",
        perms
    );
}

#[test]
fn ucc_sleep_ignores_ucc_systemctl_override_outside_test_builds() {
    let prod = resolve_systemctl_bin(Some("/tmp/malicious-systemctl"), false);
    assert_ne!(
        prod, "/tmp/malicious-systemctl",
        "UCC_SYSTEMCTL must be ignored when allow_test_override is false"
    );
    assert!(
        prod == "/usr/bin/systemctl" || prod == "systemctl",
        "Unexpected production systemctl path: {prod}"
    );

    let test_override = resolve_systemctl_bin(Some("/tmp/mock-systemctl"), true);
    assert_eq!(test_override, "/tmp/mock-systemctl");
}

struct FailingStopSleepOps {
    fail_stop: bool,
}

impl SleepOperations for FailingStopSleepOps {
    fn is_daemon_active(&self) -> Result<bool, String> {
        Ok(true)
    }

    fn capture_runtime_state(&self) -> Result<SleepState, String> {
        Ok(SleepState {
            was_active: true,
            manual_mode: "ac".to_string(),
            cooler_enabled: false,
        })
    }

    fn stop_daemon(&self) -> Result<(), String> {
        if self.fail_stop {
            Err("systemctl stop failed: unit stuck".to_string())
        } else {
            Ok(())
        }
    }

    fn start_daemon(&self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn ucc_sleep_prepare_does_not_touch_ec_when_stop_daemon_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let state_path = tmp.path().join("ucc/sleep-state.json");
    let uid = nix::unistd::geteuid().as_raw();
    let store = SleepStateStore::new(&state_path, uid);

    let ec_touched = AtomicBool::new(false);
    let err =
        prepare_sleep_with_ec_handoff(&store, &FailingStopSleepOps { fail_stop: true }, || {
            ec_touched.store(true, Ordering::SeqCst);
        })
        .expect_err("prepare_sleep_with_ec_handoff must propagate stop_daemon failure");
    assert!(err.contains("systemctl stop failed"));
    assert!(
        !ec_touched.load(Ordering::SeqCst),
        "ucc-sleep prepare must NOT touch EC when stop_daemon fails"
    );

    // When stop_daemon succeeds, EC handoff MUST run.
    prepare_sleep_with_ec_handoff(&store, &FailingStopSleepOps { fail_stop: false }, || {
        ec_touched.store(true, Ordering::SeqCst);
    })
    .expect("prepare_sleep_with_ec_handoff should succeed when stop_daemon succeeds");
    assert!(
        ec_touched.load(Ordering::SeqCst),
        "ucc-sleep prepare must invoke EC handoff after stop_daemon succeeds"
    );
}

#[test]
fn mode_button_0x00b0_actions_and_ec_enable_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform) = build_test_backend(tmp.path());
    backend.activate_hardware();
    platform.clear_journal();

    assert_eq!(backend.get_mode_button_action(), "firmware");
    assert!(!backend.set_mode_button_action("invalid_action".to_string()));

    assert!(backend.set_mode_button_action("emit_key_f14".to_string()));
    assert_eq!(backend.get_mode_button_action(), "emit_key_f14");
    assert!(
        platform
            .journal()
            .contains(&PlatformWrite::SetModeEnable(true)),
        "Setting non-firmware 0x00B0 action must enable 0x0741 BIT(0)"
    );

    let mock_uinput = MockUinputEmitter::new();
    backend.handle_mode_button_action("emit_key_f14", Some(&mock_uinput));
    assert_eq!(
        mock_uinput.emitted_keys(),
        vec![uccd::backend::LINUX_KEY_F14],
        "emit_key_f14 action must emit KEY_F14 (184)"
    );

    // Switching back to firmware must clear 0x0741 BIT(0).
    platform.clear_journal();
    assert!(backend.set_mode_button_action("firmware".to_string()));
    assert!(
        platform
            .journal()
            .contains(&PlatformWrite::SetModeEnable(false)),
        "Restoring firmware 0x00B0 action must clear 0x0741 BIT(0)"
    );

    // cycle_profiles should switch active profile to another profile without panicking.
    let before_id = backend.get_active_profile_json();
    backend.handle_mode_button_action("cycle_profiles", None);
    let after_id = backend.get_active_profile_json();
    assert_ne!(
        before_id, after_id,
        "cycle_profiles should switch active profile"
    );
}

#[test]
fn load_sleep_state_from_syncs_water_cooler_user_disabled_and_ignores_inactive_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ac_profile = default_high_performance_profile();
    ac_profile.id = "ac-wc-on".to_string();
    ac_profile.odm_profile_name = None;
    ac_profile.odm_power_limits.clear();
    ac_profile.fan.enable_water_cooler = true;

    let mut settings = create_default_settings();
    settings.profiles.insert(ac_profile.id.clone(), ac_profile);
    settings.set_active_profile_for_mode("power_ac", "ac-wc-on".to_string());
    ConfigManager::with_custom_path(tmp.path().join("settings.json"))
        .save(&settings)
        .unwrap();

    let (backend, _platform) =
        build_test_backend_with(tmp.path(), uniwill_caps(true), Arc::new(MockSysfs::new()));
    let uid = nix::unistd::geteuid().as_raw();

    // 1. Active sleep snapshot with cooler_enabled=false must sync water_cooler_user_disabled so a
    //    subsequent reconcile_power_state(true) with enable_water_cooler=true does not re-enable it.
    let active_store = SleepStateStore::new(tmp.path().join("sleep-active/sleep-state.json"), uid);
    active_store
        .save(&SleepState {
            was_active: true,
            manual_mode: "ac".to_string(),
            cooler_enabled: false,
        })
        .expect("save active sleep snapshot");

    assert!(backend.load_sleep_state_from(&active_store));
    assert!(
        !backend.is_water_cooler_enabled(),
        "load_sleep_state_from(cooler_enabled: false, was_active: true) must keep cooler disabled"
    );

    backend.reconcile_power_state(true);
    assert!(
        !backend.is_water_cooler_enabled(),
        "reconcile_power_state(true) with enable_water_cooler=true must not re-enable water cooler after active cooler_enabled=false sleep snapshot"
    );
    let policy_after_active: Value =
        serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert_eq!(policy_after_active["manual_mode"], "ac");

    // 2. Inactive sleep snapshot (was_active=false) must not override established runtime state.
    assert!(backend.enable_water_cooler(true));
    assert!(backend.is_water_cooler_enabled());
    assert!(backend.set_manual_power_mode("ac"));

    let inactive_store =
        SleepStateStore::new(tmp.path().join("sleep-inactive/sleep-state.json"), uid);
    inactive_store
        .save(&SleepState {
            was_active: false,
            manual_mode: "bat".to_string(),
            cooler_enabled: false,
        })
        .expect("save inactive sleep snapshot");

    assert!(!backend.load_sleep_state_from(&inactive_store));
    assert!(
        backend.is_water_cooler_enabled(),
        "was_active=false sleep snapshot must not override runtime water_cooler_enabled"
    );
    let policy_after_inactive: Value =
        serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert_eq!(
        policy_after_inactive["manual_mode"], "ac",
        "was_active=false sleep snapshot must not override runtime manual_mode"
    );

    backend.reconcile_power_state(true);
    assert!(
        backend.is_water_cooler_enabled(),
        "was_active=false sleep snapshot must not set water_cooler_user_disabled"
    );
}

#[test]
fn on_system_resume_restores_persisted_fn_lock_after_s3_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let fn_lock_path = tmp.path().join("sys/devices/platform/uniwill/fn_lock");
    sysfs.set_file(&fn_lock_path, "0");

    let (backend, _platform) =
        build_test_backend_with(tmp.path(), default_uniwill_caps(), Arc::clone(&sysfs));
    backend.activate_hardware();

    assert!(backend.get_fn_lock_supported());
    backend
        .set_fn_lock_status(true)
        .expect("persist fnLockEnabled=true");
    assert!(backend.get_fn_lock_status());
    let settings_val: Value = serde_json::from_str(&backend.get_settings_json()).unwrap();
    assert_eq!(settings_val["fnLockEnabled"].as_bool(), Some(true));

    // Simulate suspend followed by S3 firmware reset clearing sysfs fn_lock back to "0".
    backend.on_system_suspend();
    sysfs.set_file(&fn_lock_path, "0");
    assert!(!backend.get_fn_lock_status());

    backend.on_system_resume();
    assert!(
        backend.get_fn_lock_status(),
        "on_system_resume() must restore persisted fnLockEnabled=true back to sysfs after S3 reset"
    );
    assert_eq!(
        sysfs.read(&fn_lock_path).unwrap().trim(),
        "1",
        "sysfs fn_lock file must contain \"1\" after on_system_resume()"
    );
}

#[test]
fn activate_hardware_clears_stale_mode_enable_bit_when_mode_button_is_firmware() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform) = build_test_backend(tmp.path());
    assert_eq!(backend.get_mode_button_action(), "firmware");

    // Simulate a stale 0x0741 BIT(0) left enabled in EC before daemon startup.
    platform
        .set_mode_enable(true)
        .expect("seed stale EC mode-enable bit");
    platform.clear_journal();

    backend.activate_hardware();

    let journal = platform.journal();
    assert!(
        journal.contains(&PlatformWrite::SetModeEnable(false)),
        "activate_hardware() must call sync_mode_button_ec_enable(true) to clear stale 0x0741 BIT(0) via set_mode_enable(false) when mode_button is \"firmware\"; journal: {journal:?}"
    );
    assert!(
        !journal.contains(&PlatformWrite::SetModeEnable(true)),
        "activate_hardware() must not set 0x0741 BIT(0) when mode_button is \"firmware\"; journal: {journal:?}"
    );

    // Direct sync_mode_button_ec_enable(true) must also emit set_mode_enable(false) for "firmware".
    platform.clear_journal();
    backend.sync_mode_button_ec_enable(true);
    assert!(
        platform
            .journal()
            .contains(&PlatformWrite::SetModeEnable(false)),
        "sync_mode_button_ec_enable(true) must explicitly clear 0x0741 BIT(0) when mode_button is \"firmware\""
    );
}

#[test]
fn wakeup_policy_rejects_double_slash_curdir_and_parentdir_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let sys_dir = tmp.path().join("sys");
    let proc_dir = tmp.path().join("proc");
    let policy = WakeupPolicy::with_sys_proc(&sys_dir, &proc_dir);
    let sysfs = MockSysfs::new();

    let valid_node = sys_dir.join("devices/pci0000:00/0000:00:14.0/power/wakeup");
    sysfs.set_file(&valid_node, "disabled");

    for invalid_path in [
        "/sys/devices//tmp/evil/power/wakeup",
        "sys/devices//tmp/evil/power/wakeup",
        "/sys/devices/./power/wakeup",
        "/sys/devices/../etc/power/wakeup",
    ] {
        assert!(
            policy
                .set_device_wakeup(&sysfs, invalid_path, true)
                .is_err(),
            "set_device_wakeup must reject traversal/double-slash path: {invalid_path}"
        );
    }

    assert_eq!(
        policy.set_device_wakeup(
            &sysfs,
            "/sys/devices/pci0000:00/0000:00:14.0/power/wakeup",
            true
        ),
        Ok(())
    );
    assert_eq!(sysfs.read(&valid_node).unwrap().trim(), "enabled");
}

#[test]
fn windows_service_interrogate_clears_stale_exit_code_after_restart() {
    use uccd::windows_service::{
        MockServiceStatusReporter, ServiceControl, ServiceLifecycle, ServiceState,
        WindowsServiceConfig,
    };

    let mut lc = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    lc.begin_start().unwrap();
    lc.mark_running().unwrap();
    lc.begin_stop().unwrap();
    lc.mark_stopped(1067).unwrap();

    // Stopped state preserves non-zero exit code on Interrogate
    let st_stopped = lc.handle_control(ServiceControl::Interrogate).unwrap();
    assert_eq!(st_stopped, ServiceState::Stopped);
    assert_eq!(
        lc.reporter().history().last().unwrap().win32_exit_code,
        1067
    );

    // Restarting resets last_win32_exit_code to 0 so Interrogate never leaks stale failure code
    lc.begin_start().unwrap();
    let st_starting = lc.handle_control(ServiceControl::Interrogate).unwrap();
    assert_eq!(st_starting, ServiceState::StartPending);
    assert_eq!(lc.reporter().history().last().unwrap().win32_exit_code, 0);

    lc.mark_running().unwrap();
    let st_running = lc.handle_control(ServiceControl::Interrogate).unwrap();
    assert_eq!(st_running, ServiceState::Running);
    assert_eq!(lc.reporter().history().last().unwrap().win32_exit_code, 0);
}

#[test]
fn on_system_resume_resets_telemetry_energy_baselines() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let rapl_dir = tmp.path().join("sys/class/powercap/intel-rapl:0");
    sysfs.set_file(rapl_dir.join("name"), "package-0\n");
    sysfs.set_file(rapl_dir.join("energy_uj"), "10000000\n");
    sysfs.set_file(rapl_dir.join("max_energy_range_uj"), "262143328850\n");

    let (backend, _platform) =
        build_test_backend_with(tmp.path(), default_uniwill_caps(), Arc::clone(&sysfs));

    // Poll 0 seeds the initial RAPL baseline (power_w is None on first sample).
    let s0 = backend.poll_telemetry_once();
    assert!(s0.cpu.power_w.is_none());

    // Poll 1 after a short interval produces a valid CPU power reading.
    std::thread::sleep(std::time::Duration::from_millis(25));
    sysfs.set_file(rapl_dir.join("energy_uj"), "10500000\n");
    let s1 = backend.poll_telemetry_once();
    assert!(
        s1.cpu.power_w.is_some(),
        "pre-suspend telemetry poll must compute CPU RAPL power once baseline is seeded"
    );

    // Simulate suspend, a plausible (+5 J => ~200 W over 25 ms, well below the 1000 W cap)
    // counter jump during sleep so a missing reset produces Some(...) instead of being masked.
    backend.on_system_suspend();
    sysfs.set_file(rapl_dir.join("energy_uj"), "15500000\n");
    backend.on_system_resume();

    // First post-resume poll must re-baseline cleanly (None) instead of reporting a bogus spike.
    std::thread::sleep(std::time::Duration::from_millis(25));
    let s2 = backend.poll_telemetry_once();
    assert!(
        s2.cpu.power_w.is_none(),
        "first telemetry poll after on_system_resume() must reset RAPL baseline instead of spiking (got {:?})",
        s2.cpu.power_w
    );

    // Subsequent poll re-establishes normal delta power reporting.
    std::thread::sleep(std::time::Duration::from_millis(25));
    sysfs.set_file(rapl_dir.join("energy_uj"), "16000000\n");
    let s3 = backend.poll_telemetry_once();
    assert!(
        s3.cpu.power_w.is_some(),
        "second telemetry poll after on_system_resume() must resume normal CPU power reporting"
    );
}

#[test]
fn mux_state_json_exposes_dds_capabilities_and_rejects_dynamic_on_non_dds_x6ar55xy() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let config_manager = ConfigManager::with_custom_path(cfg_path);
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(Path::new("/sys/class/dmi/id/board_name"), "X6AR55xY\n");
    sysfs.set_file(Path::new("/proc/cpuinfo"), "vendor_id\t: GenuineIntel\n");
    let transport = Arc::new(ucc_hardware::MockUwccTransport::chassis_0x1a_default());
    let platform: Arc<dyn PlatformBackend> = Arc::new(ucc_hardware::UwccBackend::new(
        transport,
        None,
        Some(Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>),
    ));
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "X6AR55xY".into(),
        platform,
        sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager,
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });

    let mux_json: serde_json::Value =
        serde_json::from_str(&backend.get_mux_state_json()).expect("valid mux JSON");
    assert_eq!(mux_json["available"], true);
    assert_eq!(mux_json["supportsDds"], false);
    assert_eq!(mux_json["writable"], true);
    let modes: Vec<&str> = mux_json["supportedModes"]
        .as_array()
        .expect("supportedModes array")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        !modes.contains(&"dynamic"),
        "non-DDS X6AR55xY must omit dynamic mode: {modes:?}"
    );
    assert_eq!(modes, vec!["dgpu_only", "igpu_only", "mshybrid"]);

    assert!(
        !backend.set_mux_boot_mode("dynamic"),
        "non-DDS X6AR55xY must reject 'dynamic' MUX mode"
    );
    assert!(
        backend.set_mux_boot_mode("dgpu_only"),
        "non-DDS X6AR55xY must accept 'dgpu_only' MUX mode"
    );
}

#[test]
fn on_system_resume_and_dc_adapter_wmi_restore_usb_sleep_charging_and_fn_lock_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let mut settings = ucc_config::create_default_settings();
    settings
        .extra
        .insert("usbSleepCharging".to_string(), serde_json::json!(true));
    let cm = ConfigManager::with_custom_path(cfg_path.clone());
    cm.save(&settings)
        .expect("save settings with usbSleepCharging");

    let config_manager = ConfigManager::with_custom_path(cfg_path);
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    platform.set_mock_usb_sleep_charging(false);
    platform.set_mock_fn_lock(true);
    let sysfs = Arc::new(MockSysfs::new());
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestResume".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager,
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();

    // Resume must restore 0x0767.4 (USB Sleep Charging) from settings.
    platform.set_mock_usb_sleep_charging(false);
    backend.on_system_resume();
    assert_eq!(
        platform.read_usb_sleep_charging().ok(),
        Some(true),
        "on_system_resume must restore usbSleepCharging"
    );

    // WMI 0x00AB (DC_ADAPTER_CHANGED) must also restore usbSleepCharging.
    platform.set_mock_usb_sleep_charging(false);
    backend.handle_wmi_system_event(
        "dc_adapter_changed",
        ucc_hardware::UwccWmiEvent {
            code: ucc_hardware::uwcc::wmi_events::wmi_code::DC_ADAPTER_CHANGED,
            payload: 0,
            timestamp_ns: 0,
        },
        None,
    );
    assert_eq!(
        platform.read_usb_sleep_charging().ok(),
        Some(true),
        "WMI 0x00AB dc_adapter_changed must restore usbSleepCharging"
    );

    // WMI 0x00B8 (FN_LOCK_TOGGLE) must sync fn_lock_enabled from EC and emit KEY_FN_ESC.
    let mock_uinput = MockUinputEmitter::new();
    backend.handle_wmi_system_event(
        "sync_fn_lock_from_ec",
        ucc_hardware::UwccWmiEvent {
            code: ucc_hardware::uwcc::wmi_events::wmi_code::FN_LOCK_TOGGLE,
            payload: 0,
            timestamp_ns: 0,
        },
        Some(&mock_uinput),
    );
    assert!(
        mock_uinput
            .emitted_keys()
            .contains(&ucc_hardware::uwcc::wmi_events::linux_key::KEY_FN_ESC),
        "WMI 0x00B8 must still emit KEY_FN_ESC via uinput"
    );
    let settings_json: serde_json::Value =
        serde_json::from_str(&backend.get_settings_json()).expect("valid settings JSON");
    assert_eq!(settings_json["fnLockEnabled"], true);
}
