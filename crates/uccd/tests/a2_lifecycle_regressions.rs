// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Agent 2.5 (lifecycle, clean EC handoff, 0x00B0 mode button,
//! PID lock safety, sleep-state directory permissions, and ucc-sleep hardening).

use serde_json::Value;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use ucc_config::{create_default_settings, default_high_performance_profile, ConfigManager};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, MockUinputEmitter, PlatformBackend, PlatformBackendKind, PlatformCapabilities,
    PlatformWrite, PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
#[cfg(unix)]
use uccd::PidLock;
#[cfg(unix)]
use uccd::WakeupPolicy;
use uccd::{
    prepare_sleep_with_ec_handoff, resolve_systemctl_bin, LidPolicyConfig, LiveUccdBackend,
    SleepOperations, SleepState, SleepStateStore, UccdDependencies,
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
    build_test_backend_with_clock(tmp, caps, sysfs, None)
}

fn build_test_backend_with_clock(
    tmp: &Path,
    caps: PlatformCapabilities,
    sysfs: Arc<MockSysfs>,
    clock: Option<Arc<MockClock>>,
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
    let backend = LiveUccdBackend::new(UccdDependencies {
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
    });
    let backend = match clock {
        Some(clock) => Arc::new(backend.with_clock(clock)),
        None => Arc::new(backend),
    };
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

#[cfg(unix)]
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

#[cfg(unix)]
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
        prod == "/usr/bin/systemctl" || prod == "/bin/systemctl",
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
    #[cfg(unix)]
    let uid = nix::unistd::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0;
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
    #[cfg(unix)]
    let uid = nix::unistd::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0;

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

#[cfg(unix)]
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

    let clock = Arc::new(MockClock::new());
    let (backend, _platform) = build_test_backend_with_clock(
        tmp.path(),
        default_uniwill_caps(),
        Arc::clone(&sysfs),
        Some(Arc::clone(&clock)),
    );

    // Poll 0 seeds the initial RAPL baseline (power_w is None on first sample).
    let s0 = backend.poll_telemetry_once();
    assert!(s0.cpu.power_w.is_none());

    // Poll 1 after a deterministic 25 ms MockClock advance produces a valid 20 W CPU power reading.
    clock.advance(std::time::Duration::from_millis(25));
    sysfs.set_file(rapl_dir.join("energy_uj"), "10500000\n");
    let s1 = backend.poll_telemetry_once();
    assert!(
        s1.cpu.power_w.is_some(),
        "pre-suspend telemetry poll must compute CPU RAPL power once baseline is seeded"
    );

    // Simulate suspend, a plausible (+5 J => 200 W over 25 ms, well below the 1000 W cap)
    // counter jump during sleep so a missing reset produces Some(...) instead of being masked.
    backend.on_system_suspend();
    sysfs.set_file(rapl_dir.join("energy_uj"), "15500000\n");
    backend.on_system_resume();

    // First post-resume poll must re-baseline cleanly (None) instead of reporting a bogus spike.
    clock.advance(std::time::Duration::from_millis(25));
    let s2 = backend.poll_telemetry_once();
    assert!(
        s2.cpu.power_w.is_none(),
        "first telemetry poll after on_system_resume() must reset RAPL baseline instead of spiking (got {:?})",
        s2.cpu.power_w
    );

    // Subsequent poll re-establishes normal delta power reporting.
    clock.advance(std::time::Duration::from_millis(25));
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
    assert_eq!(mux_json["firmwareManaged"], false);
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

#[test]
fn mux_state_json_supports_dds_on_amd_and_reports_unavailable_cleanly() {
    // 1. DDS-capable AMD chassis allows "dynamic".
    let tmp_amd = tempfile::tempdir().unwrap();
    let cfg_amd = tmp_amd.path().join("settings.json");
    let sysfs_amd = Arc::new(MockSysfs::new());
    sysfs_amd.set_file(
        tmp_amd.path().join("sys/class/dmi/id/board_name"),
        "X6FR5xxY\n",
    );
    sysfs_amd.set_file(
        tmp_amd.path().join("proc/cpuinfo"),
        "vendor_id\t: AuthenticAMD\n",
    );
    let transport_amd = Arc::new(ucc_hardware::MockUwccTransport::chassis_0x1a_default());
    let platform_amd: Arc<dyn PlatformBackend> = Arc::new(ucc_hardware::UwccBackend::new(
        transport_amd,
        None,
        Some(Arc::clone(&sysfs_amd) as Arc<dyn ucc_hardware::Sysfs>),
    ));
    let backend_amd = LiveUccdBackend::new(UccdDependencies {
        device_name: "X6FR5xxY".into(),
        platform: platform_amd,
        sysfs: sysfs_amd,
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager: ConfigManager::with_custom_path(cfg_amd),
        sys_root: tmp_amd.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp_amd.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    let mux_amd: serde_json::Value =
        serde_json::from_str(&backend_amd.get_mux_state_json()).expect("valid amd mux JSON");
    assert_eq!(mux_amd["available"], true);
    assert_eq!(mux_amd["supportsDds"], true);
    assert_eq!(mux_amd["writable"], true);
    assert_eq!(mux_amd["firmwareManaged"], false);
    let amd_modes: Vec<&str> = mux_amd["supportedModes"]
        .as_array()
        .expect("supportedModes")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(amd_modes.contains(&"dynamic"));
    assert!(backend_amd.set_mux_boot_mode("dynamic"));

    // 2. Platform without MUX reports available: false, writable: false, supportedModes: [].
    let tmp_nomux = tempfile::tempdir().unwrap();
    let (backend_nomux, _platform) = build_test_backend(tmp_nomux.path());
    let mux_none: serde_json::Value =
        serde_json::from_str(&backend_nomux.get_mux_state_json()).expect("valid no-mux JSON");
    assert_eq!(mux_none["available"], false);
    assert_eq!(mux_none["writable"], false);
    assert_eq!(mux_none["firmwareManaged"], false);
    assert_eq!(mux_none["supportedModes"], serde_json::json!([]));

    // 3. Unsupported vendor backend rejects MUX writes and reports writable: false even when
    // the underlying transport reports MUX available.
    struct UnsupportedMuxPlatform {
        inner: MockPlatformBackend,
        set_calls: std::sync::atomic::AtomicUsize,
    }
    impl PlatformBackend for UnsupportedMuxPlatform {
        fn kind(&self) -> ucc_hardware::PlatformBackendKind {
            self.inner.kind()
        }
        fn capabilities(&self) -> ucc_hardware::PlatformCapabilities {
            ucc_hardware::PlatformCapabilities::default()
        }
        fn is_available(&self) -> bool {
            true
        }
        fn read_mux_state(&self) -> Result<ucc_hardware::MuxState, ucc_hardware::PlatformError> {
            Ok(ucc_hardware::MuxState {
                active_gpu: ucc_hardware::MuxActiveGpu::Igpu,
                boot_mode: ucc_hardware::MuxBootMode::MsHybrid,
            })
        }
        fn set_mux_boot_mode(
            &self,
            _mode: ucc_hardware::MuxBootMode,
        ) -> Result<(), ucc_hardware::PlatformError> {
            self.set_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn read_fan_speed_percent(
            &self,
            fan_index: usize,
        ) -> Result<u8, ucc_hardware::PlatformError> {
            self.inner.read_fan_speed_percent(fan_index)
        }
        fn set_fan_speed_percent(
            &self,
            fan_index: usize,
            percent: u8,
        ) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_fan_speed_percent(fan_index, percent)
        }
        fn set_fans_auto(&self) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_fan_temp(&self, fan_index: usize) -> Result<i32, ucc_hardware::PlatformError> {
            self.inner.read_fan_temp(fan_index)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_mode(mode)
        }
        fn set_perf_profile(&self, code: i32) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_perf_profile(code)
        }
        fn read_perf_profile(&self) -> Result<i32, ucc_hardware::PlatformError> {
            self.inner.read_perf_profile()
        }
        fn read_tdp_limits(
            &self,
            channel: usize,
        ) -> Result<(i32, i32), ucc_hardware::PlatformError> {
            self.inner.read_tdp_limits(channel)
        }
        fn read_tdp(&self, channel: usize) -> Result<i32, ucc_hardware::PlatformError> {
            self.inner.read_tdp(channel)
        }
        fn set_tdp(&self, channel: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_tdp(channel, watts)
        }
    }

    let tmp_unsup = tempfile::tempdir().unwrap();
    let cfg_unsup = tmp_unsup.path().join("settings.json");
    let platform_unsup = Arc::new(UnsupportedMuxPlatform {
        inner: MockPlatformBackend::new(ucc_hardware::PlatformCapabilities::default()),
        set_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let backend_unsup = LiveUccdBackend::new(UccdDependencies {
        device_name: "UnsupportedDevice".into(),
        platform: Arc::clone(&platform_unsup) as Arc<dyn PlatformBackend>,
        sysfs: Arc::new(MockSysfs::new()),
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager: ConfigManager::with_custom_path(cfg_unsup),
        sys_root: tmp_unsup.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp_unsup.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    let mux_unsup: serde_json::Value =
        serde_json::from_str(&backend_unsup.get_mux_state_json()).expect("valid unsup mux JSON");
    assert_eq!(mux_unsup["available"], true);
    assert_eq!(mux_unsup["writable"], false);
    assert!(
        !backend_unsup.set_mux_boot_mode("dgpu_only"),
        "unsupported vendor backend must reject MUX boot mode writes"
    );
    assert_eq!(
        platform_unsup
            .set_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "set_mux_boot_mode must not reach platform backend when vendor is unsupported"
    );
}

#[test]
fn wmi_system_events_custom_mode_button_resume_charging_and_shutdown_disconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let mut settings = ucc_config::create_default_settings();
    settings.charge_end_threshold = Some(80);
    settings.fan_control_enabled = Some(false);
    ConfigManager::with_custom_path(cfg_path.clone())
        .save(&settings)
        .expect("save settings");

    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let sysfs = Arc::new(MockSysfs::new());
    let bat_dir = tmp.path().join("sys/class/power_supply/BAT0");
    let end_path = bat_dir.join("charge_control_end_threshold");
    sysfs.set_file(bat_dir.join("type"), "Battery\n");
    sysfs.set_file(&end_path, "100\n");

    let lighting = Arc::new(MockLightingTransport::default());
    lighting.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestWmiSystem".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
        lighting_transport: Arc::clone(&lighting) as Arc<dyn ucc_lighting::LightingTransport>,
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();

    // 1. on_system_resume restores charging threshold after S3 reset.
    sysfs.set_file(&end_path, "100\n");
    backend.on_system_resume();
    assert_eq!(
        sysfs.read(&end_path).unwrap().trim(),
        "80",
        "on_system_resume must restore charge_control_end_threshold"
    );

    // 2. WMI system events: sync_fan_boost_from_ec & sync_ec_safety sync FanController.
    platform.clear_journal();
    backend.handle_wmi_system_event(
        "sync_fan_boost_from_ec",
        ucc_hardware::UwccWmiEvent {
            code: 0x00AC,
            payload: 0,
            timestamp_ns: 0,
        },
        None,
    );
    assert!(platform.journal().contains(&PlatformWrite::SetFansAuto));

    platform.clear_journal();
    backend.handle_wmi_system_event(
        "sync_ec_safety",
        ucc_hardware::UwccWmiEvent {
            code: ucc_hardware::uwcc::wmi_events::wmi_code::EV_SAFETY,
            payload: 0,
            timestamp_ns: 0,
        },
        None,
    );
    assert!(platform.journal().contains(&PlatformWrite::SetFansAuto));

    // 3. WMI 0x00C2 (sync_wc_pwup) refreshes PWUP when water cooler is connected.
    backend.set_cooler_connected_state(true);
    platform.clear_journal();
    backend.handle_wmi_system_event(
        "sync_wc_pwup",
        ucc_hardware::UwccWmiEvent {
            code: ucc_hardware::uwcc::wmi_events::wmi_code::EV_HWOC,
            payload: 0,
            timestamp_ns: 0,
        },
        None,
    );
    assert!(platform.journal().contains(&PlatformWrite::SetPwup {
        enable: true,
        level: 1,
    }));

    // 3b. WMI 0x00AF (toggle_lightbar) flips active power mode's enabled flag, writes to HID
    // lightbar hardware, marks managed, and preserves lid_logo across toggles (`W5-06`).
    let lb_status: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_status_json()).expect("lightbar status json");
    assert_eq!(
        lb_status["available"].as_bool(),
        Some(true),
        "MockLightingTransport with lightbar_caps must report lightbar available"
    );
    let lb_mode_key = lb_status["mode"].as_str().expect("lightbar power mode");
    // Seed a non-null lid_logo so preservation assertions verify real data rather than Null == Null (`W6-04`).
    assert!(
        backend.set_lightbar_settings_json(
            r#"{"lid_logo":{"enabled":true,"brightness":180,"color":[12,34,56]}}"#
        ),
        "must configure non-null lid_logo before toggle_lightbar preservation check"
    );
    let lb_before: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json()).expect("lightbar json before");
    let mode_enabled_before = lb_before["power_settings"][lb_mode_key]["enabled"]
        .as_bool()
        .expect("active mode enabled bool");
    let lid_logo_before = lb_before["lid_logo"].clone();
    assert!(
        lid_logo_before.is_object(),
        "lid_logo_before must be a populated JSON object, got {lid_logo_before}"
    );
    let ops_before_first = lighting.ops().len();
    backend.handle_wmi_system_event(
        "toggle_lightbar",
        ucc_hardware::UwccWmiEvent {
            code: ucc_hardware::uwcc::wmi_events::wmi_code::LIGHTBAR_TOGGLE,
            payload: 0,
            timestamp_ns: 0,
        },
        None,
    );
    let lb_after: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json()).expect("lightbar json after");
    assert_eq!(lb_after["managed"].as_bool(), Some(true));
    assert_eq!(
        lb_after["power_settings"][lb_mode_key]["enabled"].as_bool(),
        Some(!mode_enabled_before),
        "WMI 0x00AF toggle_lightbar must flip active power mode's enabled state"
    );
    assert_eq!(
        lb_after["lid_logo"], lid_logo_before,
        "WMI 0x00AF toggle_lightbar must preserve lid_logo settings"
    );
    let ops_after_first = lighting.ops().len();
    assert!(
        ops_after_first > ops_before_first,
        "WMI 0x00AF toggle_lightbar must issue HID lightbar hardware writes"
    );

    backend.handle_wmi_system_event(
        "toggle_lightbar",
        ucc_hardware::UwccWmiEvent {
            code: ucc_hardware::uwcc::wmi_events::wmi_code::LIGHTBAR_TOGGLE,
            payload: 0,
            timestamp_ns: 0,
        },
        None,
    );
    let lb_after_second: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json())
            .expect("lightbar json after second toggle");
    assert_eq!(
        lb_after_second["power_settings"][lb_mode_key]["enabled"].as_bool(),
        Some(mode_enabled_before),
        "Second WMI 0x00AF toggle_lightbar must restore original enabled state"
    );
    assert_eq!(
        lb_after_second["lid_logo"], lid_logo_before,
        "Second WMI 0x00AF toggle_lightbar must preserve lid_logo settings"
    );
    assert!(
        lighting.ops().len() > ops_after_first,
        "Second WMI 0x00AF toggle_lightbar must issue HID lightbar hardware writes"
    );

    // 4. Custom ODM profile enables firmware mode_button fallback cycling.
    let mut custom_prof = ucc_config::default_high_performance_profile();
    custom_prof.id = "custom_odm_test".to_string();
    custom_prof.name = "Custom ODM".to_string();
    custom_prof.odm_profile_name = Some("custom".to_string());
    let custom_json = serde_json::to_string(&custom_prof).expect("serialize custom");
    assert!(backend.apply_profile(&custom_json));
    assert!(backend.should_cycle_profiles_on_firmware_mode_button());

    let mut balanced_prof = ucc_config::default_office_profile();
    balanced_prof.odm_profile_name = Some("power_save".to_string());
    let balanced_json = serde_json::to_string(&balanced_prof).expect("serialize balanced");
    assert!(backend.apply_profile(&balanced_json));
    assert!(!backend.should_cycle_profiles_on_firmware_mode_button());

    // 5. on_dbus_client_disconnected performs zero hardware writes after shutdown().
    assert!(backend.register_power_request_with_sender(":1.42", "manual", "test", "bat"));
    backend.shutdown();
    platform.clear_journal();
    backend.on_dbus_client_disconnected(":1.42");
    assert!(
        platform.journal().is_empty(),
        "on_dbus_client_disconnected must not write hardware after shutdown: {:?}",
        platform.journal()
    );
}

#[test]
fn in_flight_charging_baseline_prevents_uncommitted_direct_write_leak_and_phase3_dirty_reapply() {
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    struct GatedChargingSysfs {
        inner: Arc<MockSysfs>,
        direct_entered_tx: mpsc::Sender<()>,
        direct_release_rx: Mutex<mpsc::Receiver<()>>,
        profile_phase2d_tx: mpsc::Sender<()>,
        profile_phase2d_release_rx: Mutex<mpsc::Receiver<()>>,
        end_writes: std::sync::atomic::AtomicUsize,
    }

    impl ucc_hardware::Sysfs for GatedChargingSysfs {
        fn read(&self, path: &Path) -> std::io::Result<String> {
            self.inner.read(path)
        }
        fn write(&self, path: &Path, value: &str) -> std::io::Result<()> {
            let res = self.inner.write(path, value);
            if res.is_ok() && path.file_name().and_then(|n| n.to_str()) == Some("brightness") {
                if let Some(parent) = path.parent() {
                    let _ = self.inner.write(&parent.join("actual_brightness"), value);
                }
            }
            if path.file_name().and_then(|n| n.to_str()) == Some("charge_control_end_threshold")
                && value.trim() == "80"
            {
                let nth = self
                    .end_writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if nth == 0 {
                    // Direct setter A pauses right after writing uncommitted 80.
                    self.direct_entered_tx.send(()).unwrap();
                    self.direct_release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release direct charging write");
                } else if nth == 1 {
                    // Profile apply Phase 2d wrote 80 even though sysfs already read 80
                    // (proving has_inflight_end prevented skipping); pause before Phase 3 so
                    // we can dirty brightness via direct setter.
                    self.profile_phase2d_tx.send(()).unwrap();
                    self.profile_phase2d_release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release profile Phase 2d");
                }
            }
            res
        }
        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
            self.inner.read_dir(path)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let inner_sysfs = Arc::new(MockSysfs::new());
    let bat_dir = tmp.path().join("sys/class/power_supply/BAT0");
    let end_path = bat_dir.join("charge_control_end_threshold");
    inner_sysfs.set_file(bat_dir.join("type"), "Battery\n");
    inner_sysfs.set_file(&end_path, "100\n");
    let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
    inner_sysfs.set_file(bl_dir.join("max_brightness"), "100\n");
    inner_sysfs.set_file(bl_dir.join("brightness"), "50\n");
    inner_sysfs.set_file(bl_dir.join("actual_brightness"), "50\n");

    let (direct_entered_tx, direct_entered_rx) = mpsc::channel();
    let (direct_release_tx, direct_release_rx) = mpsc::channel();
    let (p2d_tx, p2d_rx) = mpsc::channel();
    let (p2d_release_tx, p2d_release_rx) = mpsc::channel();
    let gated_sysfs = Arc::new(GatedChargingSysfs {
        inner: Arc::clone(&inner_sysfs),
        direct_entered_tx,
        direct_release_rx: Mutex::new(direct_release_rx),
        profile_phase2d_tx: p2d_tx,
        profile_phase2d_release_rx: Mutex::new(p2d_release_rx),
        end_writes: std::sync::atomic::AtomicUsize::new(0),
    });

    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "TestInFlight".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&gated_sysfs) as Arc<dyn ucc_hardware::Sysfs>,
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    }));
    backend.activate_hardware();

    // Thread A: direct charging write to 80, paused right after mutating sysfs (uncommitted).
    let b_a = Arc::clone(&backend);
    let handle_a = std::thread::spawn(move || b_a.set_charge_end_threshold(80));
    direct_entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("direct write A must hit sysfs gate");

    // Profile P targets the SAME charging value (80) as uncommitted A (exercising has_inflight_end
    // no-skip) plus brightness 75 and webcam true.
    let mut prof = ucc_config::default_high_performance_profile();
    prof.id = "p_phase3".to_string();
    prof.name = "Phase3".to_string();
    prof.charging.end_threshold = Some(80);
    prof.display.use_brightness = true;
    prof.display.brightness = 75;
    prof.webcam.use_status = true;
    prof.webcam.status = true;
    let prof_json = serde_json::to_string(&prof).expect("serialize");

    let b_p = Arc::clone(&backend);
    let handle_p = std::thread::spawn(move || b_p.apply_profile(&prof_json));
    // Wait until Profile P finishes Phase 2c (brightness=75) and enters Phase 2d (end_threshold=80).
    p2d_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("profile P must execute Phase 2d write under has_inflight_end");

    // A holds hw_reconcile_lock. Once P has written its own threshold, A
    // must detect supersession and release the lock needed by the brightness
    // setter. Keep P paused until that setter has actually committed.
    direct_release_tx.send(()).unwrap();
    assert!(
        !handle_a.join().expect("join A"),
        "superseded direct charging setter A must return false"
    );
    assert_eq!(
        inner_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "75"
    );
    assert_eq!(inner_sysfs.read(&end_path).unwrap().trim(), "80");

    // Dirty brightness via direct setter between Phase 2c and Phase 3 commit.
    assert!(backend.set_display_brightness(30));
    assert_eq!(
        inner_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "30"
    );

    // Let Profile P finish Phase 3 (re-applying dirty brightness back to 75 and committing 80).
    p2d_release_tx.send(()).unwrap();
    assert!(handle_p.join().expect("join profile"));
    assert_eq!(
        inner_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "75",
        "Phase 3 must re-apply brightness after concurrent direct write dirtied it"
    );

    assert_eq!(
        inner_sysfs.read(&end_path).unwrap().trim(),
        "80",
        "winning profile charging threshold (80) must remain intact after superseded setter A exits"
    );
}

#[test]
fn sync_water_cooler_pwup_uses_ec_read_pwup_level_and_clears_on_disconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    // Seed EC-published PWUP level (e.g. 0x07C7 BIT(4..2) == 5).
    platform.set_pwup(true, 5).expect("seed mock pwup level");
    platform.clear_journal();

    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestPwupLevel".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::new(MockSysfs::new()),
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();
    platform.clear_journal();

    backend.set_cooler_connected_state(true);
    let journal = platform.journal();
    assert!(
        journal.contains(&ucc_hardware::PlatformWrite::SetPwup {
            enable: true,
            level: 5,
        }),
        "expected SetPwup(true, 5) from read_pwup_level(), got {journal:?}"
    );

    platform.clear_journal();
    backend.set_cooler_connected_state(false);
    let journal = platform.journal();
    assert!(
        journal.contains(&ucc_hardware::PlatformWrite::SetPwup {
            enable: false,
            level: 0,
        }),
        "expected SetPwup(false, 0) on disconnect, got {journal:?}"
    );

    // Reconnecting after disconnect (mock pwup_level == 0) must fall back to level 1 (never 0).
    platform.clear_journal();
    backend.set_cooler_connected_state(true);
    let journal = platform.journal();
    assert!(
        journal.contains(&ucc_hardware::PlatformWrite::SetPwup {
            enable: true,
            level: 1,
        }),
        "expected SetPwup(true, 1) fallback when read_pwup_level() returns 0, got {journal:?}"
    );
}

#[test]
fn windows_named_pipe_scm_lifecycle_dispatches_cleans_up_disconnect_and_shuts_down_backend() {
    use serde_json::json;
    use ucc_contracts::{
        ActionOutcome, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto,
        GetActiveLeasesResponseDto, LeaseResource, LeaseScope, CONTRACT_VERSION,
    };
    use ucc_dbus::{
        decode_frame_bounded, encode_frame, CallerIdentity, IpcRequest, IpcResponse,
        MockNamedPipeTransport, MAX_IPC_FRAME_BYTES, WINDOWS_NAMED_PIPE_PATH, WINDOWS_PIPE_SDDL,
    };
    use uccd::windows_service::{
        is_not_started_by_scm_error, run_service_lifecycle_with_pipe, MockServiceStatusReporter,
        ServiceError, ServiceLifecycle, ServiceState, WindowsServiceConfig,
        ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
    };

    assert!(is_not_started_by_scm_error(&ServiceError::ScmError {
        code: ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
        message: "StartServiceCtrlDispatcherW failed".to_string(),
    }));
    assert!(!is_not_started_by_scm_error(&ServiceError::ScmError {
        code: 1056,
        message: "already running".to_string(),
    }));
    assert!(!is_not_started_by_scm_error(&ServiceError::ReporterFailed(
        "transient".to_string(),
    )));

    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform) = build_test_backend(tmp.path());

    let transport = MockNamedPipeTransport::new(WINDOWS_NAMED_PIPE_PATH, WINDOWS_PIPE_SDDL)
        .expect("hardened SDDL transport must validate");
    let acquire_payload = ActionPayload::Core(CoreCommand::AcquireLease {
        resource: LeaseResource::TempProfile,
        scope: LeaseScope::SessionBound,
        ttl_ms: None,
        payload: json!({ "profile_id": ucc_config::PROFILE_ID_HIGH_PERFORMANCE }),
    });
    let acquire = ActionRequest {
        id: acquire_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: acquire_payload,
        lease: None,
    };
    let rx = transport.enqueue_session(
        CallerIdentity::interactive("IU:pid:4242"),
        vec![
            encode_frame(&IpcRequest {
                id: 1,
                method: "GetDeviceName".to_string(),
                params: json!({}),
            })
            .unwrap(),
            encode_frame(&IpcRequest {
                id: 2,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": serde_json::to_string(&acquire).unwrap() }),
            })
            .unwrap(),
        ],
    );

    let mut lifecycle = ServiceLifecycle::new(
        WindowsServiceConfig::default(),
        MockServiceStatusReporter::new(),
    );
    let serve_res =
        run_service_lifecycle_with_pipe(&mut lifecycle, transport, Arc::clone(&backend))
            .expect("SCM lifecycle transitions must succeed");
    let stats = serve_res.expect("NamedPipeServer must complete cleanly");
    assert_eq!(stats.connections_served, 1);
    assert_eq!(stats.requests_served, 2);
    assert_eq!(stats.rejected_frames, 0);

    // Verify SCM transitions: StartPending -> Running -> StopPending -> Stopped (exit 0).
    let history = lifecycle.reporter().history();
    let states: Vec<ServiceState> = history.iter().map(|r| r.state).collect();
    assert_eq!(
        states,
        vec![
            ServiceState::StartPending,
            ServiceState::Running,
            ServiceState::StopPending,
            ServiceState::Stopped,
        ]
    );
    assert_eq!(history.last().unwrap().win32_exit_code, 0);

    // Verify both framed JSON-RPC responses succeeded.
    let responses = rx.lock().unwrap();
    assert_eq!(responses.len(), 2);
    let resp1: IpcResponse =
        decode_frame_bounded(&responses[0], MAX_IPC_FRAME_BYTES).expect("decode resp1");
    assert!(resp1.ok, "GetDeviceName must succeed: {resp1:?}");
    let resp2: IpcResponse =
        decode_frame_bounded(&responses[1], MAX_IPC_FRAME_BYTES).expect("decode resp2");
    assert!(resp2.ok, "ExecuteActionJSON must succeed: {resp2:?}");
    let dto_str = resp2
        .result
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("ExecuteActionJSON result string");
    let dto: ExecuteActionResponseDto =
        serde_json::from_str(dto_str).expect("valid ExecuteActionResponseDto");
    assert!(
        matches!(dto.outcome, ActionOutcome::Applied { .. }),
        "lease acquisition must succeed before EOF: {:?}",
        dto.outcome
    );

    // Verify disconnect cleanup revoked the SessionBound lease on client EOF.
    let active: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json("IU:pid:4242", None)).unwrap();
    assert!(
        active.leases.is_empty(),
        "Named Pipe EOF must trigger on_client_disconnected cleanup; found {:?}",
        active.leases
    );

    // Verify backend.shutdown() ran on service stop and restored safe EC state.
    let journal = platform.journal();
    assert!(
        journal.contains(&PlatformWrite::SetModeEnable(false)),
        "SCM/NamedPipe stop must invoke backend.shutdown() -> SetModeEnable(false); journal: {journal:?}"
    );
    assert!(
        journal.contains(&PlatformWrite::SetFansAuto),
        "SCM/NamedPipe stop must invoke backend.shutdown() -> SetFansAuto; journal: {journal:?}"
    );
}

#[test]
fn r2_w4_1_partial_degraded_to_converged_enforces_f13_preconditions() {
    use ucc_daemon_core::{ThermalSafetyState, TransitionStatus};

    // 1. SensorInvalid, Emergency, and durability_unknown must block PartialDegraded -> Converged
    //    in both commit_reconciled_temp_profile_with_pending and sync_committed_base_profile.
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform) = build_test_backend(tmp.path());
    backend.facade().mark_running(false);

    for (label, setup_fault) in [
        (
            "SensorInvalid",
            Box::new(|st: &mut ucc_daemon_core::StateTransition<'_>| {
                st.observed.thermal_safety = ThermalSafetyState::SensorInvalid;
                st.applied.durability_unknown = false;
            }) as Box<dyn Fn(&mut ucc_daemon_core::StateTransition<'_>)>,
        ),
        (
            "Emergency",
            Box::new(|st: &mut ucc_daemon_core::StateTransition<'_>| {
                st.observed.thermal_safety = ThermalSafetyState::Emergency;
                st.applied.durability_unknown = false;
            }),
        ),
        (
            "durability_unknown",
            Box::new(|st: &mut ucc_daemon_core::StateTransition<'_>| {
                st.observed.thermal_safety = ThermalSafetyState::Normal;
                st.applied.durability_unknown = true;
            }),
        ),
    ] {
        backend.facade().state_store().commit_transition(|st| {
            setup_fault(st);
            st.applied.mode_reapply_pending = true;
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
        let _ = backend
            .facade()
            .commit_reconciled_temp_profile_with_pending("office", "office", false);
        assert_eq!(
            backend.facade().state_store().load().transition_status,
            TransitionStatus::PartialDegraded,
            "commit_reconciled_temp_profile must not converge from PartialDegraded under {label}"
        );

        backend.facade().state_store().commit_transition(|st| {
            setup_fault(st);
            st.applied.mode_reapply_pending = true;
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
        backend
            .facade()
            .sync_committed_base_profile("high_performance", false, false);
        assert_eq!(
            backend.facade().state_store().load().transition_status,
            TransitionStatus::PartialDegraded,
            "sync_committed_base_profile must not converge from PartialDegraded under {label}"
        );
    }

    // 2. Non-Running lifecycle (Starting) must block PartialDegraded -> Converged.
    let tmp_not_running = tempfile::tempdir().unwrap();
    let (backend_not_running, _platform_nr) = build_test_backend(tmp_not_running.path());
    backend_not_running
        .facade()
        .state_store()
        .commit_transition(|st| {
            st.applied.mode_reapply_pending = true;
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
    let _ = backend_not_running
        .facade()
        .commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        backend_not_running
            .facade()
            .state_store()
            .load()
            .transition_status,
        TransitionStatus::PartialDegraded,
        "commit_reconciled_temp_profile must not converge while lifecycle != Running"
    );
    backend_not_running
        .facade()
        .sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        backend_not_running
            .facade()
            .state_store()
            .load()
            .transition_status,
        TransitionStatus::PartialDegraded,
        "sync_committed_base_profile must not converge while lifecycle != Running"
    );

    // 3. Degraded/vendor-unsupported startup via try_mark_running(true) must never converge
    //    (whether StateStore stayed Unknown or transitioned to PartialDegraded).
    let tmp_degraded = tempfile::tempdir().unwrap();
    let (backend_degraded, _platform_deg) = build_test_backend(tmp_degraded.path());
    backend_degraded
        .facade()
        .state_store()
        .commit_transition(|st| {
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
    assert!(backend_degraded.facade().try_mark_running(true));
    assert_eq!(
        backend_degraded
            .facade()
            .state_store()
            .load()
            .transition_status,
        TransitionStatus::PartialDegraded
    );
    let _ = backend_degraded
        .facade()
        .commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        backend_degraded
            .facade()
            .state_store()
            .load()
            .transition_status,
        TransitionStatus::PartialDegraded,
        "commit_reconciled_temp_profile must not converge after try_mark_running(true)"
    );
    backend_degraded
        .facade()
        .sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        backend_degraded
            .facade()
            .state_store()
            .load()
            .transition_status,
        TransitionStatus::PartialDegraded,
        "sync_committed_base_profile must not converge after try_mark_running(true)"
    );

    // 4. Positive control: healthy Running daemon clears PartialDegraded -> Converged once
    //    mode_reapply_pending clears and all F-13 preconditions hold.
    backend.facade().state_store().commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Normal;
        st.applied.durability_unknown = false;
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    let _ = backend
        .facade()
        .commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Converged,
        "healthy Running daemon must converge from PartialDegraded via commit_reconciled_temp_profile"
    );

    backend.facade().state_store().commit_transition(|st| {
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    backend
        .facade()
        .sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Converged,
        "healthy Running daemon must converge from PartialDegraded via sync_committed_base_profile"
    );
}

#[test]
fn r2_w4_2_observed_domain_health_degraded_blocks_convergence() {
    use ucc_daemon_core::{HardwareHealth, TransitionStatus};

    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform) = build_test_backend(tmp.path());
    backend.facade().mark_running(false);

    // Non-timeout domain degradation recorded in StateStore.observed.domain_health (while
    // HardwareArbiter remains Healthy) must block both Unknown -> Converged and
    // PartialDegraded -> Converged.
    for initial_status in [TransitionStatus::Unknown, TransitionStatus::PartialDegraded] {
        backend.facade().state_store().commit_transition(|st| {
            st.observed
                .set_domain_health_preserving_poison("cooling", HardwareHealth::Degraded);
            st.applied.mode_reapply_pending = true;
            *st.transition_status = initial_status;
        });

        let _ = backend
            .facade()
            .commit_reconciled_temp_profile_with_pending("office", "office", false);
        assert_eq!(
            backend.facade().state_store().load().transition_status,
            initial_status,
            "commit_reconciled_temp_profile must not converge from {initial_status:?} when observed.domain_health is Degraded"
        );

        backend.facade().state_store().commit_transition(|st| {
            st.applied.mode_reapply_pending = true;
            *st.transition_status = initial_status;
        });
        backend
            .facade()
            .sync_committed_base_profile("high_performance", false, false);
        assert_eq!(
            backend.facade().state_store().load().transition_status,
            initial_status,
            "sync_committed_base_profile must not converge from {initial_status:?} when observed.domain_health is Degraded"
        );
    }

    // Once observed.domain_health returns to Healthy, convergence succeeds.
    backend.facade().state_store().commit_transition(|st| {
        st.observed
            .set_domain_health_preserving_poison("cooling", HardwareHealth::Healthy);
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    let _ = backend
        .facade()
        .commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Converged,
        "convergence must succeed once observed.domain_health recovers to Healthy"
    );
}

#[test]
fn r2_w5_1_reconciled_degraded_startup_is_not_repoisoned_by_repeated_try_mark_running() {
    use ucc_daemon_core::{ThermalSafetyState, TransitionStatus};

    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform) = build_test_backend(tmp.path());
    let facade = backend.facade();

    // 1. Enter Running in degraded mode; convergence must stay blocked until explicit reconciliation.
    facade.state_store().commit_transition(|st| {
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    assert!(facade.try_mark_running(true));
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::PartialDegraded
    );

    // Clear reconciliation preconditions and explicitly mark reconciled.
    facade.state_store().commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Normal;
        st.applied.durability_unknown = false;
        st.applied.mode_reapply_pending = false;
    });
    facade
        .mark_reconciled()
        .expect("mark_reconciled must succeed once preconditions are clean");
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::Converged
    );

    // 2. Repeated try_mark_running calls while already Running fail with InvalidTransition
    //    and must NOT re-poison the degraded-startup gate from stale lifecycle.startup_degraded().
    assert!(
        !facade.try_mark_running(false),
        "try_mark_running(false) in Running must return false"
    );
    assert!(
        !facade.try_mark_running(true),
        "try_mark_running(true) in Running must return false"
    );

    // 3. Subsequent PartialDegraded -> Converged transitions must remain allowed.
    facade.state_store().commit_transition(|st| {
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    let _ = facade.commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::Converged,
        "commit_reconciled_temp_profile must still converge PartialDegraded -> Converged after repeated try_mark_running"
    );

    facade.state_store().commit_transition(|st| {
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    facade.sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::Converged,
        "sync_committed_base_profile must still converge PartialDegraded -> Converged after repeated try_mark_running"
    );
}

#[test]
fn r2_w6_1_mark_reconciled_and_pending_degraded_starts_preserve_epoch_gate() {
    use ucc_daemon_core::{ThermalSafetyState, TransitionStatus};

    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform) = build_test_backend(tmp.path());
    let facade = backend.facade();

    // 1. Enter degraded Running; record the claimed degraded epoch.
    assert!(facade.try_mark_running(true));
    let degraded_epoch = facade.state_store().load().observed.arbiter_epoch;
    assert!(
        degraded_epoch >= 1,
        "degraded try_mark_running(true) must claim arbiter_epoch >= 1"
    );

    // 2. Before explicit mark_reconciled(), PartialDegraded -> Converged must stay blocked.
    facade.state_store().commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Normal;
        st.applied.durability_unknown = false;
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    let _ = facade.commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::PartialDegraded,
        "before mark_reconciled(), degraded epoch gate must block temp-profile convergence"
    );
    facade.sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::PartialDegraded,
        "before mark_reconciled(), degraded epoch gate must block base-profile convergence"
    );

    // 3. Explicit mark_reconciled() observing the real degraded_epoch clears the epoch gate.
    facade.state_store().commit_transition(|st| {
        st.observed.arbiter_epoch = degraded_epoch;
        st.applied.mode_reapply_pending = false;
    });
    facade
        .mark_reconciled()
        .expect("mark_reconciled with real degraded_epoch must succeed");
    facade.state_store().commit_transition(|st| {
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    facade.sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::Converged,
        "explicit mark_reconciled() at degraded_epoch must allow subsequent PartialDegraded -> Converged"
    );

    // 4. Suspend -> resume into a newer degraded epoch re-engages the epoch gate.
    let (susp_res, _) =
        facade.suspend_with_platform(Arc::clone(&platform) as Arc<dyn PlatformBackend>, true);
    assert!(susp_res.is_ok(), "suspend_with_platform must succeed");
    facade.mark_resuming();
    assert!(!facade.try_mark_running(true));
    assert!(facade.try_mark_running_from_resume(
        true,
        ucc_daemon_core::lifecycle::ResumeSafetyCheck::AutoVerified,
        true,
    ));
    assert!(
        facade.state_store().load().observed.arbiter_epoch > degraded_epoch,
        "degraded resume must claim a strictly newer arbiter_epoch"
    );
    facade.state_store().commit_transition(|st| {
        st.applied.mode_reapply_pending = true;
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    facade.sync_committed_base_profile("office", false, false);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::PartialDegraded,
        "newer degraded Running epoch must block convergence again until explicitly reconciled"
    );
}
#[test]
fn r3_1_p0_pwup_panic_returns_err_runs_cleanup_and_fails_handoff_guard() {
    use std::sync::atomic::AtomicUsize;
    use ucc_hardware::PlatformError;

    struct PanickingPwupPlatform {
        inner: MockPlatformBackend,
        panic_on_pwup: AtomicBool,
        reset_deadman_calls: AtomicUsize,
    }

    impl PanickingPwupPlatform {
        fn new(caps: PlatformCapabilities) -> Self {
            Self {
                inner: MockPlatformBackend::new(caps),
                panic_on_pwup: AtomicBool::new(false),
                reset_deadman_calls: AtomicUsize::new(0),
            }
        }
    }

    impl PlatformBackend for PanickingPwupPlatform {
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
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            if self.panic_on_pwup.load(Ordering::SeqCst) {
                panic!("injected P0 set_pwup panic");
            }
            self.inner.set_pwup(enable, level)
        }
        fn reset_deadman_lease(&self) {
            self.reset_deadman_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.reset_deadman_lease();
        }
    }

    let build_panicking_backend = |tmp: &Path| {
        let sysfs = Arc::new(MockSysfs::new());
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

        let platform = Arc::new(PanickingPwupPlatform::new(default_uniwill_caps()));
        platform.inner.set_fan_temp(0, 55);
        platform.inner.set_fan_temp(1, 50);
        platform.inner.set_fan_speed(0, 40);
        platform.inner.set_fan_speed(1, 35);
        platform.inner.set_tdp_limits(0, (15, 90));
        platform.inner.set_tdp_limits(1, (20, 120));
        platform.inner.set_tdp_limits(2, (25, 140));

        let lighting = Arc::new(MockLightingTransport::new());
        let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Uniwill R3-1".into(),
            platform: platform.clone(),
            sysfs: sysfs.clone(),
            lighting_transport: lighting,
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
        (backend, platform, sysfs)
    };

    // 1. Direct `shutdown_checked()` returns `Err` without panicking, and still runs
    //    `reset_deadman_lease()` and `restore_cpu_defaults()`.
    let tmp1 = tempfile::tempdir().unwrap();
    let (backend1, platform1, sysfs1) = build_panicking_backend(tmp1.path());
    backend1.activate_hardware();
    let gov_path = tmp1
        .path()
        .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    sysfs1.set_file(&gov_path, "performance");

    platform1.reset_deadman_calls.store(0, Ordering::SeqCst);
    platform1.panic_on_pwup.store(true, Ordering::SeqCst);
    let err = backend1
        .shutdown_checked()
        .expect_err("P0 set_pwup panic must surface as Err from shutdown_checked()");
    assert!(
        err.contains("P0 shutdown hardware handoff callback panicked"),
        "unexpected shutdown_checked error: {err}"
    );
    assert!(
        platform1.reset_deadman_calls.load(Ordering::SeqCst) >= 2,
        "shutdown_checked must still call reset_deadman_lease() before and after P0 handoff"
    );
    assert_eq!(
        sysfs1.read(&gov_path).unwrap().trim(),
        "powersave",
        "shutdown_checked must still execute restore_cpu_defaults() after P0 panic"
    );

    // 2. Orchestrator shutdown worker joins os_workers and transitions handoff_guard to Failed.
    let tmp2 = tempfile::tempdir().unwrap();
    let (backend2, platform2, _sysfs2) = build_panicking_backend(tmp2.path());
    backend2.activate_hardware();
    platform2.panic_on_pwup.store(true, Ordering::SeqCst);

    let worker_finished = Arc::new(AtomicBool::new(false));
    let worker_flag = Arc::clone(&worker_finished);
    let worker = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(15));
        worker_flag.store(true, Ordering::SeqCst);
    });

    let handoff_res = uccd::orchestrator::run_shutdown_handoff_for_test(
        "com.uniwill.uccd.test.r3_1_pwup_panic",
        backend2,
        vec![("test-os-worker", worker)],
    );
    assert!(
        worker_finished.load(Ordering::SeqCst),
        "orchestrator shutdown must join os_workers before failing handoff_guard"
    );
    let handoff_err =
        handoff_res.expect_err("handoff_guard must transition to Failed on shutdown_checked Err");
    assert!(
        handoff_err.contains("P0 shutdown hardware handoff callback panicked"),
        "unexpected handoff_guard failure reason: {handoff_err}"
    );
}

#[test]
fn r4_w3_1_sync_water_cooler_pwup_blocked_during_suspend_fence() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    platform.set_pwup(true, 3).expect("seed mock pwup level");

    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestPwupSuspendFence".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::new(MockSysfs::new()),
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();
    backend.set_cooler_connected_state(true);

    // Enter P0 suspend fence (runs P0 triad including SetPwup(false, 0)).
    backend.on_system_suspend();
    platform.clear_journal();

    // Late cooler disconnect/PWUP clear during suspend MUST NOT write to EC behind the P0 fence.
    backend.set_cooler_connected_state(false);
    let journal = platform.journal();
    assert!(
        !journal
            .iter()
            .any(|w| matches!(w, ucc_hardware::PlatformWrite::SetPwup { .. })),
        "SetPwup must not bypass P0 suspend fence while suspended: {journal:?}"
    );
}

#[test]
fn r13_cc_02_try_mark_running_from_resume_enforces_c02_preconditions() {
    use std::time::Duration;
    use ucc_daemon_core::lifecycle::ResumeSafetyCheck;
    use ucc_hardware::traits::MockClock;

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let clock = Arc::new(MockClock::new());
    clock.set_boot_id([0x55; 16]);
    clock.advance(Duration::from_secs(10));

    let facade = uccd::facade::UccdFacade::from_hardware_clock(
        Arc::clone(&clock) as Arc<dyn ucc_hardware::traits::Clock>,
        tmp.path().join("tx_journal.jsonl"),
        uccd::facade::capability_snapshot_from_platform(&platform.capabilities()),
        false,
    );
    assert!(facade.try_mark_running(false));
    let (res, _) =
        facade.suspend_with_platform(Arc::clone(&platform) as Arc<dyn PlatformBackend>, false);
    assert!(res.is_ok());
    facade.mark_resuming();

    // 1. SafetyPending must block Resuming -> Running.
    assert!(
        !facade.try_mark_running_from_resume(false, ResumeSafetyCheck::SafetyPending, true),
        "SafetyPending must block try_mark_running_from_resume"
    );
    assert_eq!(
        facade.state_store().load().observed.lifecycle,
        ucc_contracts::LifecycleState::Resuming
    );

    // 2. boot_leases_expired = false must block Resuming -> Running.
    assert!(
        !facade.try_mark_running_from_resume(false, ResumeSafetyCheck::AutoVerified, false),
        "boot_leases_expired=false must block try_mark_running_from_resume"
    );
    assert_eq!(
        facade.state_store().load().observed.lifecycle,
        ucc_contracts::LifecycleState::Resuming
    );

    // 3. All-zero boot_id must block Resuming -> Running.
    clock.set_boot_id([0u8; 16]);
    assert!(
        !facade.try_mark_running_from_resume(false, ResumeSafetyCheck::AutoVerified, true),
        "zero boot_id must block try_mark_running_from_resume"
    );
    assert_eq!(
        facade.state_store().load().observed.lifecycle,
        ucc_contracts::LifecycleState::Resuming
    );

    // 4. Valid monotonic boot clock + AutoVerified + boot_leases_expired=true succeeds.
    clock.set_boot_id([0x55; 16]);
    clock.advance(Duration::from_secs(5));
    assert!(
        facade.try_mark_running_from_resume(false, ResumeSafetyCheck::AutoVerified, true),
        "valid C02 resume preconditions must transition Resuming -> Running"
    );
    assert_eq!(
        facade.state_store().load().observed.lifecycle,
        ucc_contracts::LifecycleState::Running
    );

    // 5. Calling try_mark_running_from_resume while already Running returns false cleanly.
    assert!(
        !facade.try_mark_running_from_resume(false, ResumeSafetyCheck::AutoVerified, true),
        "try_mark_running_from_resume while Running must return false"
    );
    let _ = cfg_path;
}

#[test]
fn w12_06_deferred_base_profile_persists_without_hw_write_and_rejects_unknown() {
    use ucc_contracts::{
        ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
        ExecuteActionResponseDto, LeaseResource, LeaseScope, PrivilegeLevel, CONTRACT_VERSION,
    };
    use ucc_dbus::UccdBackend;

    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform) = build_test_backend(tmp.path());
    backend.facade().mark_running(false);

    // 1. Acquire a TtlOnly TempProfile lease ("quiet") so SetActiveProfile is deferred.
    let acq_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("w12-06-acq-temp".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload: serde_json::json!({ "profile_id": "quiet" }),
        }),
        lease: None,
    };
    let acq_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&acq_req).unwrap(),
        ":1.900",
        Some(0),
        PrivilegeLevel::ManageHardware,
        false,
    ))
    .unwrap();
    assert!(
        matches!(acq_resp.outcome, ActionOutcome::Applied { .. }),
        "TempProfile lease acquisition must succeed, got: {:?}",
        acq_resp.outcome
    );

    // 2. Unknown profile_id while TempProfile lease is active must be rejected with ValidationError.
    let bad_req = ActionRequest {
        id: ActionId::new("core.profile.set_active"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("w12-06-bad-base".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "nonexistent_profile_w12_06".to_string(),
        }),
        lease: None,
    };
    let bad_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&bad_req).unwrap(),
        ":1.900",
        Some(0),
        PrivilegeLevel::ManageHardware,
        false,
    ))
    .unwrap();
    assert!(
        matches!(
            bad_resp.outcome,
            ActionOutcome::Rejected(ref err) if err.code == ActionErrorCode::ValidationError
        ),
        "unknown deferred base profile must be rejected with ValidationError, got: {:?}",
        bad_resp.outcome
    );

    // 3. Valid SetActiveProfile ("office") while TempProfile lease ("quiet") is active
    //    must persist base profile in state_map & StateStore without clobbering active temp profile.
    let ok_req = ActionRequest {
        id: ActionId::new("core.profile.set_active"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("w12-06-good-base".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "office".to_string(),
        }),
        lease: None,
    };
    let ok_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&ok_req).unwrap(),
        ":1.900",
        Some(0),
        PrivilegeLevel::ManageHardware,
        false,
    ))
    .unwrap();
    assert!(
        matches!(ok_resp.outcome, ActionOutcome::Applied { .. }),
        "valid deferred base profile must succeed, got: {:?}",
        ok_resp.outcome
    );
    let snap = backend.facade().state_store().load();
    assert_eq!(snap.desired.base_profile_id, "office");
    assert_eq!(snap.desired.active_profile_id, "quiet");

    // Verify persistence on disk in settings.json state_map.
    let saved_settings: ucc_config::UccSettings =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("settings.json")).unwrap())
            .unwrap();
    let power_state = backend.get_power_state();
    assert_eq!(
        saved_settings
            .state_map
            .get(&power_state)
            .map(String::as_str),
        Some(ucc_config::PROFILE_ID_OFFICE),
        "deferred base profile must be persisted into settings.json state_map for {power_state}"
    );
}

#[test]
fn w13_facade_preserves_latched_unknown_outcome() {
    use ucc_daemon_core::TransitionStatus;

    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform) = build_test_backend(tmp.path());
    backend.facade().mark_running(false);

    // Explicitly latch Unknown via mark_unknown_outcome().
    backend.facade().state_store().commit_transition(|st| {
        st.applied.mode_reapply_pending = true;
        st.mark_unknown_outcome();
    });
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Unknown
    );

    // Neither commit_reconciled_temp_profile nor sync_committed_base_profile may clear latched Unknown.
    let _ = backend
        .facade()
        .commit_reconciled_temp_profile_with_pending("office", "office", false);
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Unknown,
        "commit_reconciled_temp_profile must preserve latched Unknown"
    );

    backend
        .facade()
        .sync_committed_base_profile("high_performance", false, false);
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Unknown,
        "sync_committed_base_profile must preserve latched Unknown"
    );
}

#[test]
fn w10_facade_revoke_temp_profile_leases_uses_dual_clock() {
    use std::time::Duration;
    use ucc_contracts::LeaseRequest;
    use ucc_contracts::{
        AuthContext, CallerPrincipal, LeasePriority, LeaseResource, LeaseScope, PrivilegeLevel,
        TrustZone,
    };
    use ucc_hardware::traits::MockClock;

    let tmp = tempfile::tempdir().unwrap();
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let clock = Arc::new(MockClock::new());
    clock.set_boot_id([0x77; 16]);
    clock.advance(Duration::from_secs(10));

    let facade = uccd::facade::UccdFacade::from_hardware_clock(
        Arc::clone(&clock) as Arc<dyn ucc_hardware::traits::Clock>,
        tmp.path().join("tx_journal.jsonl"),
        uccd::facade::capability_snapshot_from_platform(&platform.capabilities()),
        false,
    );
    let auth = AuthContext {
        principal: CallerPrincipal::unix_uid(1000, Some(":1.77".to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };
    let req = LeaseRequest {
        principal: auth.principal,
        is_active_console: true,
        resource: LeaseResource::TempProfile,
        priority: LeasePriority::User,
        scope: LeaseScope::ExplicitOrProfileBound,
        ttl_ms: Some(5_000),
        session: None,
        payload: serde_json::json!({ "profile_id": "custom_boot_prof" }),
        revoke_on_power_state_change: false,
    };
    let now_ns = facade.clock().awake_now().as_nanos();
    let now_boot = facade.clock().boot_now();
    facade
        .lease_manager()
        .acquire_boot(req, now_ns, now_boot)
        .unwrap();

    // Advance ONLY boot time past the 5s Boot-axis TTL deadline (simulating suspend/resume
    // where awake clock stayed frozen).
    clock.advance_boot_time(Duration::from_secs(10));
    let revoked = facade.revoke_temp_profile_leases_for_profile("custom_boot_prof", None);
    assert_eq!(
        revoked, 0,
        "expired Boot-axis lease must be pruned by revoke_matching_dual before counting revocations"
    );
    assert!(facade.active_temp_profile_lease_target().is_none());
}

#[test]
fn r2_1_resume_preserves_startup_degraded_and_blocks_premature_converged() {
    use ucc_contracts::LifecycleState;
    use ucc_daemon_core::TransitionStatus;

    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform) = build_test_backend(tmp.path());

    // Simulate startup degradation (e.g., startup hardware activation timed out) and a
    // PartialDegraded transition status before suspend.
    backend.facade().mark_running(true);
    backend.mark_startup_degraded(true);
    backend.facade().state_store().commit_transition(|st| {
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    // Suspend and resume WITHOUT full power/profile reconciliation (`on_system_resume()`
    // calls `on_system_resume_epoch_inner(..., reconcile_power = false)`).
    let epoch = backend.begin_sleep_epoch();
    backend.on_system_suspend_epoch(epoch);
    backend.on_system_resume();

    // Lifecycle must have transitioned back to Running while keeping startup_degraded active.
    let after_light_resume = backend.facade().state_store().load();
    assert_eq!(
        after_light_resume.observed.lifecycle,
        LifecycleState::Running,
        "on_system_resume must transition lifecycle back to Running"
    );
    let health_degraded: serde_json::Value =
        serde_json::from_str(&backend.get_driver_health_json()).unwrap();
    assert_eq!(
        health_degraded["startupState"], "degraded",
        "startupState must remain degraded after resume without full reconciliation"
    );

    // Startup degradation must remain active because resume did not perform full
    // reconciliation, so `sync_committed_base_profile` must NOT prematurely promote
    // PartialDegraded -> Converged.
    backend
        .facade()
        .sync_committed_base_profile("office", false, false);
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::PartialDegraded,
        "startup_degraded must continue blocking PartialDegraded -> Converged after resume"
    );

    // Full post-resume reconciliation (`on_system_resume_epoch`) must clear startup_degraded
    // once mark_reconciled() succeeds, and stay clean across a subsequent suspend/resume.
    let epoch2 = backend.begin_sleep_epoch();
    backend.on_system_suspend_epoch(epoch2);
    backend.on_system_resume_epoch(epoch2);
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Running
    );
    let health_ready: serde_json::Value =
        serde_json::from_str(&backend.get_driver_health_json()).unwrap();
    assert_eq!(
        health_ready["startupState"], "ready",
        "full post-resume reconciliation must clear startup_degraded to ready"
    );

    let epoch3 = backend.begin_sleep_epoch();
    backend.on_system_suspend_epoch(epoch3);
    backend.on_system_resume();
    let health_still_ready: serde_json::Value =
        serde_json::from_str(&backend.get_driver_health_json()).unwrap();
    assert_eq!(
        health_still_ready["startupState"], "ready",
        "cleared startup_degraded must remain ready across subsequent suspend/resume"
    );
}

#[test]
fn w6_reconcile_power_state_hid_lighting_arbiter_resume_and_poison_guards() {
    use ucc_daemon_core::HardwareDomain;

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let sysfs = Arc::new(MockSysfs::new());
    let ac_online = tmp.path().join("sys/class/power_supply/AC/online");
    sysfs.set_file(
        tmp.path().join("sys/class/power_supply/AC/type"),
        "Mains
",
    );
    sysfs.set_file(
        &ac_online, "1
",
    );

    let lighting = Arc::new(MockLightingTransport::default());
    lighting.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));
    lighting.set_keyboard_caps(Some(ucc_lighting::KeyboardCapabilities {
        zones: 1,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0],
    }));
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW6HidLighting".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
        lighting_transport: Arc::clone(&lighting) as Arc<dyn ucc_lighting::LightingTransport>,
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();
    backend.facade().mark_running(true);
    backend.reconcile_power_state(true);

    // Configure managed lightbar profiles for AC and BAT and start an active animation on AC.
    let anim_cfg = serde_json::json!({
        "managed": true,
        "power_settings": {
            "ac": {
                "enabled": true,
                "mode": "Rainbow",
                "brightness_val": 200,
                "color_mode": [0, 128, 255]
            },
            "bat": {
                "enabled": true,
                "mode": "Pulse (stays on)",
                "brightness_val": 100,
                "color_mode": [255, 128, 0]
            }
        }
    });
    assert!(
        backend.set_lightbar_settings_json(&anim_cfg.to_string()),
        "valid managed lightbar settings must apply"
    );
    assert!(
        backend.trigger_lightbar_animation(true),
        "must start lightbar animation before suspend"
    );
    assert!(backend.is_lightbar_animating());

    // 1. Healthy HidLighting + resume path (OwnershipState::Free while lifecycle == Resuming):
    // unplug AC while suspended so post-resume reconcile switches lightbar mode AC -> Bat,
    // issues HID writes through the resume gate, and syncs `is_lightbar_animating()` to false (`W6-01`/`W5-04`).
    let epoch = backend.begin_sleep_epoch();
    backend.on_system_suspend_epoch(epoch);
    sysfs.set_file(
        &ac_online, "0
",
    );
    let ops_before_resume = lighting.ops().len();
    backend.on_system_resume_epoch(epoch);
    assert!(
        lighting.ops().len() > ops_before_resume,
        "post-resume reconcile must apply lightbar power mode through HidLighting gate"
    );
    let status_after_resume: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        status_after_resume["mode"].as_str(),
        Some("bat"),
        "post-resume reconcile must switch lightbar power mode to bat"
    );
    assert!(
        !backend.is_lightbar_animating(),
        "reconcile_power_state_checked must sync is_lightbar_animating() to false after mode switch"
    );

    // 2. Live non-resume AC <-> Bat transition while `is_lightbar_animating()` is true must
    // directly exercise `reconcile_power_state` syncing `is_lightbar_animating()` to false (`W7-07`/`W5-04`).
    assert!(backend.trigger_lightbar_animation(true));
    assert!(backend.is_lightbar_animating());
    sysfs.set_file(
        &ac_online, "1
",
    );
    backend.reconcile_power_state(true);
    let status_live_ac: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        status_live_ac["mode"].as_str(),
        Some("ac"),
        "live reconcile_power_state must switch lightbar power mode to ac"
    );
    assert!(
        !backend.is_lightbar_animating(),
        "live non-resume reconcile_power_state must sync is_lightbar_animating() to false"
    );

    // 3. Transient `!admitted` (`OwnershipState::Free` while `Running` + `hardware_activated`)
    // must set `lightbar_mode_reapply_pending` without blocking `last_effective_mode`, and then
    // retry cleanly on the next `reconcile_power_state(false)` once ownership is claimed (`W7-05`/`W7-07`).
    backend
        .facade()
        .arbiter()
        .release_ownership(ucc_contracts::OwnershipState::Free);
    sysfs.set_file(
        &ac_online, "0
",
    );
    let ops_before_transient = lighting.ops().len();
    backend.reconcile_power_state(false);
    assert_eq!(
        lighting.ops().len(),
        ops_before_transient,
        "transient !admitted (Free while Running + hardware_activated) must defer lightbar write"
    );
    let status_while_deferred: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        status_while_deferred["mode"].as_str(),
        Some("ac"),
        "lightbar power mode must remain ac while deferred by transient !admitted"
    );
    backend
        .facade()
        .arbiter()
        .claim_ownership()
        .expect("reclaim ownership");
    backend.reconcile_power_state(false);
    assert!(
        lighting.ops().len() > ops_before_transient,
        "next reconcile_power_state(false) after reclaiming ownership must replay deferred lightbar mode"
    );
    let status_after_retry: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        status_after_retry["mode"].as_str(),
        Some("bat"),
        "deferred lightbar power mode must switch to bat once ownership is reclaimed"
    );

    // 4. Poisoned HidLighting domain must skip lightbar/keyboard HID writes and clear `is_lightbar_animating()` (`W5-03`/`W6-02`/`W7-01`).
    assert!(
        backend.set_keyboard_backlight_states_json(
            r#"[{"mode":0,"brightness":40,"red":10,"green":20,"blue":30}]"#
        ),
        "set_keyboard_backlight_states_json must succeed while HidLighting is healthy"
    );
    assert!(backend.trigger_lightbar_animation(true));
    assert!(backend.is_lightbar_animating());
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::HidLighting);
    sysfs.set_file(
        &ac_online, "1
",
    );
    let ops_before_poisoned = lighting.ops().len();
    backend.reconcile_power_state(true);
    let mut anim_started = Some(std::time::Instant::now());
    backend.tick_lightbar_animation(&mut anim_started);
    assert!(
        anim_started.is_none(),
        "poisoned HidLighting domain must clear animation timer in tick_lightbar_animation"
    );
    assert_eq!(
        lighting.ops().len(),
        ops_before_poisoned,
        "poisoned HidLighting domain must not issue HID lightbar writes during reconcile or animation tick"
    );
    assert!(
        !backend.is_lightbar_animating(),
        "poisoned HidLighting domain must clear is_lightbar_animating()"
    );
    // W8-04 / R10 P3-2: Direct setters, triggers, and lid transitions must also honor HidLighting poison.
    assert!(
        !backend.set_lightbar_settings_json(&anim_cfg.to_string()),
        "set_lightbar_settings_json must fail when HidLighting is poisoned"
    );
    assert!(
        !backend.set_keyboard_backlight_states_json(
            r#"[{"mode":0,"brightness":50,"red":255,"green":0,"blue":0}]"#
        ),
        "set_keyboard_backlight_states_json must fail when HidLighting is poisoned"
    );
    assert!(
        !backend.trigger_lightbar_animation(true),
        "trigger_lightbar_animation must fail when HidLighting is poisoned"
    );
    assert!(
        !backend.trigger_lightbar_notification(false),
        "trigger_lightbar_notification must fail when HidLighting is poisoned"
    );
    backend.on_lid_state_changed(true);
    backend.on_lid_state_changed(false);
    assert_eq!(
        lighting.ops().len(),
        ops_before_poisoned,
        "poisoned HidLighting domain must issue zero transport ops on setters, triggers, or lid transitions"
    );
}

#[test]
fn w8_domain_poison_ble_cooler_sysfs_cpu_and_ctgp_guards() {
    use ucc_daemon_core::HardwareDomain;
    use ucc_hardware::Sysfs;

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let sysfs = Arc::new(MockSysfs::new());
    let cpu_online_root = tmp.path().join("sys/devices/system/cpu/online");
    let cpu0_gov = tmp
        .path()
        .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    let cpu0_avail = tmp
        .path()
        .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors");
    let cpu0_online = tmp.path().join("sys/devices/system/cpu/cpu0/online");
    sysfs.set_file(&cpu_online_root, "0\n");
    sysfs.set_file(&cpu0_gov, "powersave\n");
    sysfs.set_file(&cpu0_avail, "performance powersave\n");
    sysfs.set_file(&cpu0_online, "1\n");
    let ctgp_path = tmp
        .path()
        .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset");
    sysfs.set_file(&ctgp_path, "0\n");

    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let mut caps = platform.capabilities();
    caps.device.water_cooler_supported = true;
    caps.device.number_of_fans = 2;
    platform.set_capabilities(caps);
    let lighting = Arc::new(ucc_lighting::MockLightingTransport::new());
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW8Poison".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
        lighting_transport: Arc::clone(&lighting) as Arc<dyn ucc_lighting::LightingTransport>,
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();
    backend.facade().mark_running(true);
    assert!(backend.enable_water_cooler(true));
    backend.set_cooler_connected_state(true);
    // Drain ALL initial startup commands advancing a monotonic timestamp past BLE_WRITE_GAP.
    let mut ble_now = std::time::Instant::now();
    for _ in 0..32 {
        ble_now += ucc_hardware::BLE_WRITE_GAP + std::time::Duration::from_millis(5);
        if backend.drain_cooler_commands_at(ble_now).is_empty() {
            break;
        }
    }
    ble_now += ucc_hardware::BLE_WRITE_GAP + std::time::Duration::from_millis(5);
    assert!(
        backend.drain_cooler_commands_at(ble_now).is_empty(),
        "all startup BLE packets must be drained before poisoning BleCooler"
    );

    // 1. Poison BleCooler: manual writes, enable_water_cooler, LED writes, replay, and normal temp ticks are blocked.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::BleCooler);
    assert!(!backend.enable_water_cooler(false));
    assert!(!backend.set_water_cooler_auto_control(false));
    assert!(!backend.set_water_cooler_led_color(10, 20, 30, 1));
    assert!(!backend.turn_off_water_cooler_led());
    backend.replay_active_cooler_profile();
    backend.on_lid_state_changed(true);
    backend.on_lid_state_changed(false);
    platform.set_fan_temp(0, 50);
    platform.set_fan_temp(1, 48);
    let _ = backend.tick_fans_once();
    ble_now += ucc_hardware::BLE_WRITE_GAP + std::time::Duration::from_millis(5);
    assert!(
        backend.drain_cooler_commands_at(ble_now).is_empty(),
        "poisoned BleCooler must not enqueue normal curve, replay, or LED packets"
    );
    // Overheat emergency temperature MUST still enqueue failsafe packet (W8-03).
    platform.set_fan_temp(0, ucc_hardware::cooler::OVERHEAT_TRIGGER_TEMP_C + 2);
    platform.set_fan_temp(1, 50);
    let _ = backend.tick_fans_once();
    ble_now += ucc_hardware::BLE_WRITE_GAP + std::time::Duration::from_millis(5);
    assert!(
        !backend.drain_cooler_commands_at(ble_now).is_empty(),
        "poisoned BleCooler must still preserve emergency overheat failsafe packet generation"
    );

    // 2. SysfsCpu: first prove validate_and_reapply_cpu_once reapplies drifted governor while healthy.
    let mut perf_profile: ucc_core::UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    perf_profile.id = "w8_perf_cpu_test".to_string();
    perf_profile.name = "W8 Perf CPU Test".to_string();
    perf_profile.cpu.governor = "performance".to_string();
    assert!(backend.save_custom_profile(&serde_json::to_string(&perf_profile).unwrap()));
    assert!(backend.set_active_profile("w8_perf_cpu_test"));
    sysfs.set_file(&cpu0_gov, "powersave\n");
    backend.validate_and_reapply_cpu_once();
    assert_eq!(
        sysfs.read(&cpu0_gov).unwrap().trim(),
        "performance",
        "healthy SysfsCpu must reapply drifted scaling_governor"
    );
    // Now poison SysfsCpu: validate_and_reapply_cpu_once must not write drifted CPU governor.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::SysfsCpu);
    sysfs.set_file(&cpu0_gov, "powersave\n");
    backend.validate_and_reapply_cpu_once();
    assert_eq!(
        sysfs.read(&cpu0_gov).unwrap().trim(),
        "powersave",
        "poisoned SysfsCpu must not write to scaling_governor during validate_and_reapply_cpu_once"
    );

    // 3. SysfsDevice: first prove set_nvidia_power_offset writes sysfs ctgp_offset while healthy.
    assert!(
        backend.set_nvidia_power_offset(5),
        "healthy SysfsDevice must allow set_nvidia_power_offset"
    );
    assert_eq!(
        sysfs.read(&ctgp_path).unwrap().trim(),
        "5",
        "healthy SysfsDevice must write sysfs ctgp_offset"
    );
    // Now poison SysfsDevice: set_nvidia_power_offset must fail and issue zero sysfs writes.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::SysfsDevice);
    assert!(
        !backend.set_nvidia_power_offset(10),
        "set_nvidia_power_offset must fail when SysfsDevice is poisoned"
    );
    assert_eq!(
        sysfs.read(&ctgp_path).unwrap().trim(),
        "5",
        "poisoned SysfsDevice must not write sysfs ctgp_offset"
    );
}

#[test]
fn w8_deferred_durability_uncertain_and_backup_recovery_has_persisted_config() {
    use ucc_hardware::Sysfs;

    // 1. DurabilityUncertain on set_lightbar_settings_json, set_keyboard_backlight_states_json, and delete_profile.
    for case in ["lightbar", "keyboard", "delete_profile"] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("settings.json");
        let lighting = Arc::new(MockLightingTransport::default());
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
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestW8Durability".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::clone(&lighting) as Arc<dyn ucc_lighting::LightingTransport>,
            config_manager: ConfigManager::with_custom_path(cfg_path),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        backend.activate_hardware();
        backend.facade().mark_running(true);

        if case == "delete_profile" {
            let custom = serde_json::json!({
                "id": "w8_temp_custom",
                "name": "W8 Temp Custom",
                "description": "temp"
            });
            assert!(backend.save_custom_profile(&custom.to_string()));
        }

        backend.inject_next_settings_durability_uncertain_for_test();
        let ok = match case {
            "lightbar" => backend.set_lightbar_settings_json(
                &serde_json::json!({
                    "managed": true,
                    "power_settings": {
                        "ac": {
                            "enabled": true,
                            "mode": "Rainbow",
                            "brightness_val": 180,
                            "color_mode": [255, 128, 0]
                        }
                    }
                })
                .to_string(),
            ),
            "keyboard" => backend.set_keyboard_backlight_states_json(
                r#"[{"mode":0,"brightness":60,"red":10,"green":20,"blue":30}]"#,
            ),
            "delete_profile" => backend.delete_custom_profile("w8_temp_custom"),
            _ => unreachable!(),
        };
        assert!(
            !ok,
            "case {case}: mutation must return false on DurabilityUncertain"
        );
        assert!(
            backend.facade().is_profile_journal_blocked(),
            "case {case}: journal_recovery_blocked must be latched on DurabilityUncertain"
        );
        assert!(
            backend.facade().state_store().load().applied.durability_unknown,
            "case {case}: StateStore durability_unknown must be flushed after releasing outer locks"
        );
    }

    // 2. W8-07: Recovering settings from .bak must still set has_persisted_config = true
    // so persisted global charging thresholds are applied on startup.
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let bak_path = tmp.path().join("settings.json.bak");
    let mut saved = ucc_config::create_default_settings();
    saved.charge_end_threshold = Some(80);
    std::fs::write(&bak_path, serde_json::to_string_pretty(&saved).unwrap()).unwrap();
    std::fs::write(&cfg_path, "{corrupt json").unwrap();

    let sysfs = Arc::new(MockSysfs::new());
    let bat_dir = tmp.path().join("sys/class/power_supply/BAT0");
    sysfs.set_file(bat_dir.join("type"), "Battery\n");
    let end_thresh = bat_dir.join("charge_control_end_threshold");
    sysfs.set_file(&end_thresh, "100\n");

    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW8BackupRecovery".into(),
        platform: Arc::new(MockPlatformBackend::uniwill_default()),
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
        lighting_transport: Arc::new(ucc_lighting::MockLightingTransport::new()),
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();
    assert_eq!(
        sysfs.read(&end_thresh).unwrap().trim(),
        "80",
        "W8-07: backup-recovered settings.json.bak must preserve has_persisted_config = true and apply global charge_end_threshold"
    );
}

#[test]
fn w9_w10_domain_poison_and_deferred_durability_regressions() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("settings.json");
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let sysfs = Arc::new(MockSysfs::new());
    let lighting = Arc::new(MockLightingTransport::default());
    lighting.set_keyboard_caps(Some(ucc_lighting::KeyboardCapabilities {
        zones: 1,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0],
    }));

    // Set up mock backlight and fn_lock sysfs.
    let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
    sysfs.set_file(bl_dir.join("max_brightness"), "100\n");
    let bl_brightness = bl_dir.join("brightness");
    sysfs.set_file(&bl_brightness, "50\n");

    let fn_lock_path = tmp
        .path()
        .join("sys/devices/platform/tuxedo_keyboard/fn_lock");
    sysfs.set_file(&fn_lock_path, "0\n");

    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW9W10".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
        lighting_transport: Arc::clone(&lighting) as Arc<dyn ucc_lighting::LightingTransport>,
        config_manager: ConfigManager::with_custom_path(cfg_path),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend.activate_hardware();
    backend.facade().mark_running(true);

    // 1. Healthy baselines before poisoning SysfsDevice.
    assert!(
        backend.set_display_brightness(70),
        "healthy SysfsDevice must allow set_display_brightness"
    );
    assert_eq!(sysfs.read(&bl_brightness).unwrap().trim(), "70");
    assert!(
        backend.set_fn_lock_status(true).is_ok(),
        "healthy SysfsDevice must allow set_fn_lock_status"
    );
    assert_eq!(sysfs.read(&fn_lock_path).unwrap().trim(), "1");

    // 2. Poison SysfsDevice: set_display_brightness and set_fn_lock_status must fail closed.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
    assert!(
        !backend.set_display_brightness(30),
        "poisoned SysfsDevice must block set_display_brightness"
    );
    assert_eq!(sysfs.read(&bl_brightness).unwrap().trim(), "70");
    assert!(
        backend.set_fn_lock_status(false).is_err(),
        "poisoned SysfsDevice must block set_fn_lock_status"
    );
    assert_eq!(sysfs.read(&fn_lock_path).unwrap().trim(), "1");

    // 3. Poison HidLighting on a fresh uninitialized backend: get_keyboard_backlight_control_supported
    // and get_keyboard_backlight_states_json must skip ctrl.init()/hydrate_from_hardware().
    let tmp_hid = tempfile::tempdir().unwrap();
    let lighting2 = Arc::new(MockLightingTransport::default());
    lighting2.set_keyboard_caps(Some(ucc_lighting::KeyboardCapabilities {
        zones: 1,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0],
    }));
    let backend_hid = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW9HidGetter".into(),
        platform: Arc::new(MockPlatformBackend::uniwill_default()),
        sysfs: Arc::new(MockSysfs::new()),
        lighting_transport: Arc::clone(&lighting2) as Arc<dyn ucc_lighting::LightingTransport>,
        config_manager: ConfigManager::with_custom_path(tmp_hid.path().join("settings.json")),
        sys_root: tmp_hid.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp_hid.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    backend_hid
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::HidLighting);
    assert!(
        !backend_hid.get_keyboard_backlight_control_supported(),
        "poisoned HidLighting must skip ctrl.init() in get_keyboard_backlight_control_supported"
    );
    assert_eq!(
        backend_hid.get_keyboard_backlight_states_json(),
        "[]",
        "poisoned HidLighting must skip ctrl.init()/hydrate in get_keyboard_backlight_states_json"
    );

    // W11-11: Verify `get_keyboard_backlight_states_json()` specifically blocks `hydrate_from_hardware()`
    // when `ctrl.is_available() == true`, `current_states().is_empty()`, and colors are seeded on transport.
    let make_seeded_hid_backend = |tmp_dir: &std::path::Path| {
        let transport = Arc::new(MockLightingTransport::default());
        transport.set_keyboard_caps(Some(ucc_lighting::KeyboardCapabilities {
            zones: 1,
            max_brightness: 255,
            max_red: 255,
            max_green: 255,
            max_blue: 255,
            led_ids: vec![0],
        }));
        transport.set_keyboard_colors(vec![ucc_lighting::RgbColor {
            r: 10,
            g: 20,
            b: 30,
        }]);
        LiveUccdBackend::new(UccdDependencies {
            device_name: "TestW11HidHydrate".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::clone(&transport) as Arc<dyn ucc_lighting::LightingTransport>,
            config_manager: ConfigManager::with_custom_path(tmp_dir.join("settings.json")),
            sys_root: tmp_dir.to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp_dir.to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        })
    };
    let tmp_hid_healthy = tempfile::tempdir().unwrap();
    let backend_hydrate_ok = make_seeded_hid_backend(tmp_hid_healthy.path());
    assert!(
        backend_hydrate_ok.get_keyboard_backlight_control_supported(),
        "healthy control must initialize and report available"
    );
    let hydrated_json = backend_hydrate_ok.get_keyboard_backlight_states_json();
    let hydrated_val: serde_json::Value =
        serde_json::from_str(&hydrated_json).expect("valid keyboard backlight states json");
    let first_zone = hydrated_val
        .as_array()
        .and_then(|arr| arr.first())
        .expect("healthy unhydrated control must hydrate at least one zone");
    assert_eq!(
        (
            first_zone.get("red").and_then(|v| v.as_u64()),
            first_zone.get("green").and_then(|v| v.as_u64()),
            first_zone.get("blue").and_then(|v| v.as_u64()),
        ),
        (Some(10), Some(20), Some(30)),
        "healthy unhydrated control must hydrate seeded RGB values, got: {hydrated_json}"
    );
    let tmp_hid_poisoned = tempfile::tempdir().unwrap();
    let backend_hydrate_poisoned = make_seeded_hid_backend(tmp_hid_poisoned.path());
    assert!(
        backend_hydrate_poisoned.get_keyboard_backlight_control_supported(),
        "initialize ctrl while healthy so ctrl.is_available() == true with empty current_states"
    );
    backend_hydrate_poisoned
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::HidLighting);
    assert_eq!(
        backend_hydrate_poisoned.get_keyboard_backlight_states_json(),
        "[]",
        "poisoned HidLighting must block hydrate_from_hardware() even when ctrl.is_available() == true"
    );

    // W11-12 / W12-15: Real non-vacuous MUX SysfsDevice poison check (healthy available=true,
    // writable=true -> poisoned SysfsDevice -> available=true, writable=false).
    {
        struct MuxAvailablePlatform {
            inner: MockPlatformBackend,
        }
        impl PlatformBackend for MuxAvailablePlatform {
            fn kind(&self) -> ucc_hardware::PlatformBackendKind {
                self.inner.kind()
            }
            fn capabilities(&self) -> ucc_hardware::PlatformCapabilities {
                self.inner.capabilities()
            }
            fn is_available(&self) -> bool {
                true
            }
            fn read_mux_state(
                &self,
            ) -> Result<ucc_hardware::MuxState, ucc_hardware::PlatformError> {
                Ok(ucc_hardware::MuxState {
                    active_gpu: ucc_hardware::MuxActiveGpu::Igpu,
                    boot_mode: ucc_hardware::MuxBootMode::MsHybrid,
                })
            }
            fn set_mux_boot_mode(
                &self,
                _mode: ucc_hardware::MuxBootMode,
            ) -> Result<(), ucc_hardware::PlatformError> {
                Ok(())
            }
            fn read_fan_speed_percent(
                &self,
                fan_index: usize,
            ) -> Result<u8, ucc_hardware::PlatformError> {
                self.inner.read_fan_speed_percent(fan_index)
            }
            fn set_fan_speed_percent(
                &self,
                fan_index: usize,
                percent: u8,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fan_speed_percent(fan_index, percent)
            }
            fn set_fans_auto(&self) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fans_auto()
            }
            fn read_fan_temp(&self, fan_index: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_fan_temp(fan_index)
            }
            fn read_tdp(&self, idx: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_tdp(idx)
            }
            fn read_tdp_limits(
                &self,
                idx: usize,
            ) -> Result<(i32, i32), ucc_hardware::PlatformError> {
                self.inner.read_tdp_limits(idx)
            }
            fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tdp(idx, watts)
            }
            fn set_perf_profile(&self, profile: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_perf_profile(profile)
            }
            fn set_mode_enable(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode_enable(enabled)
            }
            fn set_mode(&self, mode: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode(mode)
            }
        }
        let tmp_mux = tempfile::tempdir().unwrap();
        let mux_backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestMuxPoison".into(),
            platform: Arc::new(MuxAvailablePlatform {
                inner: MockPlatformBackend::new(uniwill_caps(true)),
            }),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp_mux.path().join("settings.json")),
            sys_root: tmp_mux.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp_mux.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        mux_backend.activate_hardware();
        mux_backend.facade().mark_running(true);
        let healthy_mux: serde_json::Value =
            serde_json::from_str(&mux_backend.get_mux_state_json()).expect("valid mux json");
        assert_eq!(
            healthy_mux.get("available").and_then(|v| v.as_bool()),
            Some(true),
            "healthy MUX backend must report available=true, got: {healthy_mux}"
        );
        assert_eq!(
            healthy_mux.get("writable").and_then(|v| v.as_bool()),
            Some(true),
            "healthy MUX backend must report writable=true, got: {healthy_mux}"
        );
        mux_backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        let poisoned_mux: serde_json::Value =
            serde_json::from_str(&mux_backend.get_mux_state_json()).expect("valid mux json");
        assert_eq!(
            poisoned_mux.get("available").and_then(|v| v.as_bool()),
            Some(true),
            "poisoned SysfsDevice must keep MUX available=true, got: {poisoned_mux}"
        );
        assert_eq!(
            poisoned_mux.get("writable").and_then(|v| v.as_bool()),
            Some(false),
            "poisoned SysfsDevice must report MUX writable=false, got: {poisoned_mux}"
        );
    }

    // 4. Deferred DurabilityUncertain Lock-DAG coverage for W9/W10 setters (fn_lock, webcam, enable_water_cooler, mode_button).
    for case in ["fn_lock", "webcam", "enable_water_cooler", "mode_button"] {
        let tmp_d = tempfile::tempdir().unwrap();
        let cfg_d = tmp_d.path().join("settings.json");
        let sysfs_d = Arc::new(MockSysfs::new());
        sysfs_d.set_file(
            tmp_d
                .path()
                .join("sys/devices/platform/tuxedo_keyboard/fn_lock"),
            "0\n",
        );
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestW9W10Durability".into(),
            platform: Arc::new(MockPlatformBackend::new(uniwill_caps(true))),
            sysfs: Arc::clone(&sysfs_d) as Arc<dyn Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(cfg_d),
            sys_root: tmp_d.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp_d.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        b.activate_hardware();
        b.facade().mark_running(true);
        if case == "webcam" {
            let mut custom: ucc_core::UccProfile =
                serde_json::from_str(&b.get_active_profile_json()).unwrap();
            custom.id = "custom_webcam_durability".to_string();
            custom.name = "Custom Webcam Durability".to_string();
            let custom_json = serde_json::to_string(&custom).unwrap();
            assert!(b.save_custom_profile(&custom_json));
            assert!(b.set_active_profile("custom_webcam_durability"));
        }
        b.inject_next_settings_durability_uncertain_for_test();
        let ok = match case {
            "fn_lock" => b.set_fn_lock_status(true).is_ok(),
            "webcam" => b.set_webcam(false),
            "enable_water_cooler" => b.enable_water_cooler(true),
            "mode_button" => b.set_mode_button_action("cycle_profiles".to_string()),
            _ => unreachable!(),
        };
        assert!(
            !ok,
            "W9/W10 case {case}: mutation must return false on DurabilityUncertain"
        );
        assert!(
            b.facade().is_profile_journal_blocked(),
            "W9/W10 case {case}: journal_recovery_blocked must be latched"
        );
        assert!(
            b.facade().state_store().load().applied.durability_unknown,
            "W9/W10 case {case}: durability_unknown must be flushed after dropping hw_reconcile_lock"
        );
    }
}

#[test]
fn w11_w12_deferred_durability_epoch_and_domain_poison_regressions() {
    use std::sync::atomic::AtomicU64;

    // 1. W11-01/W11-02: defer_journal_durability_unknown + flush_deferred_journal_durability_unknown.
    {
        let tmp = tempfile::tempdir().unwrap();
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestDeferredDurability".into(),
            platform: Arc::new(MockPlatformBackend::new(uniwill_caps(true))),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        b.activate_hardware();
        b.facade().mark_running(true);
        assert!(!b.facade().is_profile_journal_blocked());
        assert!(!b.facade().state_store().load().applied.durability_unknown);
        b.facade().defer_journal_durability_unknown();
        assert!(
            b.facade().is_profile_journal_blocked(),
            "defer_journal_durability_unknown must immediately latch journal_recovery_blocked"
        );
        assert!(
            !b.facade().state_store().load().applied.durability_unknown,
            "defer_journal_durability_unknown must NOT acquire StateStore::writer_lock before flush"
        );
        b.facade().flush_deferred_journal_durability_unknown();
        assert!(
            b.facade().state_store().load().applied.durability_unknown,
            "flush_deferred_journal_durability_unknown must publish durability_unknown to StateStore"
        );
    }

    // 2. W11-01/W11-02: charging.rs deferred DurabilityUncertain flush.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let bat = tmp.path().join("sys/class/power_supply/BAT0");
        sysfs.set_file(
            bat.join("type"),
            "Battery
",
        );
        sysfs.set_file(
            bat.join("charge_control_start_threshold"),
            "40
",
        );
        sysfs.set_file(
            bat.join("charge_control_end_threshold"),
            "80
",
        );
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestChargingDurability".into(),
            platform: Arc::new(MockPlatformBackend::new(uniwill_caps(true))),
            sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        b.activate_hardware();
        b.facade().mark_running(true);
        b.inject_next_settings_durability_uncertain_for_test();
        assert!(
            !b.set_charge_start_threshold(50),
            "charging threshold write must fail closed on DurabilityUncertain"
        );
        assert!(b.facade().is_profile_journal_blocked());
        assert!(
            b.facade().state_store().load().applied.durability_unknown,
            "charging.rs must flush durability_unknown to StateStore after dropping hw_reconcile_lock"
        );
    }

    // 3. W11-08: commit_reconciled_legacy_temp_profile_with_pending_at_epoch respects epoch guard.
    {
        let tmp = tempfile::tempdir().unwrap();
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestLegacyTempEpoch".into(),
            platform: Arc::new(MockPlatformBackend::new(uniwill_caps(true))),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        b.activate_hardware();
        b.facade().mark_running(true);
        let epoch = AtomicU64::new(7);
        let stale_ok = b
            .facade()
            .commit_reconciled_legacy_temp_profile_with_pending_at_epoch(
                "stale_temp_id",
                "__default_custom_profile__",
                false,
                Some((&epoch, 6)),
            );
        assert!(
            !stale_ok,
            "stale epoch must reject commit_reconciled_legacy_temp_profile_with_pending_at_epoch"
        );
        let match_ok = b
            .facade()
            .commit_reconciled_legacy_temp_profile_with_pending_at_epoch(
                "fresh_temp_id",
                "__default_custom_profile__",
                false,
                Some((&epoch, 7)),
            );
        assert!(
            match_ok,
            "matching epoch must commit legacy temp profile to StateStore"
        );
        assert_eq!(
            b.facade().state_store().load().desired.active_profile_id,
            "fresh_temp_id"
        );
    }

    // 4. W12-09/W12-12/W12-13/W12-14: SysfsDevice and SysfsCpu poison guards on getters/scanners.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        let bl = tmp.path().join("sys/class/backlight/intel_backlight");
        sysfs.set_file(
            bl.join("max_brightness"),
            "100
",
        );
        sysfs.set_file(
            bl.join("brightness"),
            "60
",
        );
        let bat = tmp.path().join("sys/class/power_supply/BAT0");
        sysfs.set_file(
            bat.join("type"),
            "Battery
",
        );
        sysfs.set_file(
            bat.join("charge_control_start_threshold"),
            "40
",
        );
        sysfs.set_file(
            bat.join("charge_control_end_threshold"),
            "80
",
        );
        let cp_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
        sysfs.set_file(
            cp_dir.join("charging_profiles_available"),
            "high_capacity balanced stationary\n",
        );
        sysfs.set_file(cp_dir.join("charging_profile"), "high_capacity\n");
        sysfs.set_file(
            tmp.path()
                .join("sys/devices/platform/tuxedo_keyboard/fn_lock"),
            "0\n",
        );
        let drm = tmp.path().join("sys/class/drm/card0-eDP-1");
        sysfs.set_file(
            drm.join("status"),
            "connected
",
        );
        sysfs.set_file(
            drm.join("modes"),
            "1920x1080
",
        );
        sysfs.set_file(
            drm.join("force_yuv420_output"),
            "0
",
        );
        let cpu0 = tmp.path().join("sys/devices/system/cpu/cpu0");
        sysfs.set_file(
            tmp.path().join("sys/devices/system/cpu/present"),
            "0-3
",
        );
        sysfs.set_file(
            cpu0.join("online"),
            "1
",
        );
        sysfs.set_file(
            cpu0.join("cpufreq/scaling_available_governors"),
            "powersave performance
",
        );
        sysfs.set_file(
            cpu0.join("cpufreq/scaling_governor"),
            "powersave
",
        );
        struct ChargingAndCtgpTrackingPlatform {
            inner: MockPlatformBackend,
            cp_state: std::sync::Mutex<String>,
            cp_writes: std::sync::atomic::AtomicUsize,
            fn_lock_writes: std::sync::atomic::AtomicUsize,
            ctgp_watts: std::sync::atomic::AtomicI32,
            ctgp_writes: std::sync::atomic::AtomicUsize,
        }
        impl ChargingAndCtgpTrackingPlatform {
            fn new() -> Self {
                let mut caps = uniwill_caps(true);
                caps.device.ctgp_supported = true;
                Self {
                    inner: MockPlatformBackend::new(caps),
                    cp_state: std::sync::Mutex::new("high_capacity".to_string()),
                    cp_writes: std::sync::atomic::AtomicUsize::new(0),
                    fn_lock_writes: std::sync::atomic::AtomicUsize::new(0),
                    ctgp_watts: std::sync::atomic::AtomicI32::new(15),
                    ctgp_writes: std::sync::atomic::AtomicUsize::new(0),
                }
            }
            fn cp_writes(&self) -> usize {
                self.cp_writes.load(std::sync::atomic::Ordering::SeqCst)
            }
            fn fn_lock_writes(&self) -> usize {
                self.fn_lock_writes
                    .load(std::sync::atomic::Ordering::SeqCst)
            }
            fn ctgp_writes(&self) -> usize {
                self.ctgp_writes.load(std::sync::atomic::Ordering::SeqCst)
            }
        }
        impl PlatformBackend for ChargingAndCtgpTrackingPlatform {
            fn kind(&self) -> ucc_hardware::PlatformBackendKind {
                self.inner.kind()
            }
            fn capabilities(&self) -> ucc_hardware::PlatformCapabilities {
                self.inner.capabilities()
            }
            fn is_available(&self) -> bool {
                true
            }
            fn read_fan_speed_percent(
                &self,
                fan_index: usize,
            ) -> Result<u8, ucc_hardware::PlatformError> {
                self.inner.read_fan_speed_percent(fan_index)
            }
            fn set_fan_speed_percent(
                &self,
                fan_index: usize,
                percent: u8,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fan_speed_percent(fan_index, percent)
            }
            fn set_fans_auto(&self) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fans_auto()
            }
            fn read_fan_temp(&self, fan_index: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_fan_temp(fan_index)
            }
            fn read_tdp(&self, idx: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_tdp(idx)
            }
            fn read_tdp_limits(
                &self,
                idx: usize,
            ) -> Result<(i32, i32), ucc_hardware::PlatformError> {
                self.inner.read_tdp_limits(idx)
            }
            fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tdp(idx, watts)
            }
            fn read_perf_profile(&self) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_perf_profile()
            }
            fn set_perf_profile(&self, code: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_perf_profile(code)
            }
            fn set_mode_enable(&self, enable: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode_enable(enable)
            }
            fn set_mode(&self, mode: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode(mode)
            }
            fn read_fn_lock(&self) -> Result<bool, ucc_hardware::PlatformError> {
                self.inner.read_fn_lock()
            }
            fn set_fn_lock(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.fn_lock_writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.inner.set_fn_lock(enabled)
            }
            fn charging_profiles_available(&self) -> Vec<String> {
                vec![
                    "high_capacity".to_string(),
                    "balanced".to_string(),
                    "stationary".to_string(),
                ]
            }
            fn read_charging_profile(&self) -> Result<String, ucc_hardware::PlatformError> {
                Ok(self.cp_state.lock().unwrap().clone())
            }
            fn set_charging_profile(
                &self,
                profile: &str,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.cp_writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *self.cp_state.lock().unwrap() = profile.to_string();
                Ok(())
            }
            fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
                Some((15, 25))
            }
            fn read_ctgp_watts(&self) -> Result<i32, ucc_hardware::PlatformError> {
                Ok(self.ctgp_watts.load(std::sync::atomic::Ordering::SeqCst))
            }
            fn set_ctgp_watts(&self, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.ctgp_writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.ctgp_watts
                    .store(watts, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }
        let platform = Arc::new(ChargingAndCtgpTrackingPlatform::new());
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestW12PoisonGuards".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::default()),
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
        });
        b.activate_hardware();
        b.facade().mark_running(true);

        // Pre-poison healthy baselines (W13-10 / W13-12)
        assert_eq!(b.get_display_brightness(), 60);
        assert!(b.get_force_yuv420_output_switch_available());
        let modes_json: serde_json::Value =
            serde_json::from_str(&b.get_display_modes_json()).expect("valid display modes json");
        assert_eq!(modes_json["displayName"], "eDP-1");
        assert_eq!(modes_json["displayModes"][0]["xResolution"], 1920);
        assert_eq!(modes_json["displayModes"][0]["yResolution"], 1080);
        assert!(
            b.scan_power_devices(),
            "pre-poison scan_power_devices must succeed on isolated fixture"
        );
        assert_ne!(b.get_charge_start_available_thresholds(), "[]");
        assert_ne!(b.get_charge_end_available_thresholds(), "[]");
        assert!(
            b.set_charge_start_threshold(50),
            "pre-poison set_charge_start_threshold must succeed"
        );
        assert!(
            b.set_charge_end_threshold(85),
            "pre-poison set_charge_end_threshold must succeed"
        );
        assert!(
            b.set_charging_profile("balanced"),
            "pre-poison set_charging_profile must succeed via sysfs"
        );
        assert!(
            b.set_fn_lock_status(true).is_ok(),
            "pre-poison set_fn_lock_status must succeed via sysfs"
        );
        let pre_poison_ec_cp = platform.read_charging_profile().ok();
        let pre_poison_ec_fn = platform.read_fn_lock().ok();
        assert_eq!(pre_poison_ec_cp.as_deref(), Some("high_capacity"));
        assert_eq!(pre_poison_ec_fn, Some(false));
        assert_eq!(platform.cp_writes(), 0);
        assert_eq!(platform.fn_lock_writes(), 0);
        assert!(b.get_fn_lock_supported());
        assert!(b.get_fn_lock_status());
        assert_eq!(b.get_current_charging_profile(), "balanced");
        use ucc_contracts::{
            ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
            ExecuteActionResponseDto, CONTRACT_VERSION,
        };
        use ucc_dbus::PrivilegeLevel;
        let pre_pair_req = ActionRequest {
            id: ActionId::new("core.power.set_charge_thresholds"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("w13-pre-pair".to_string()),
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetChargeThresholds {
                start_percent: 45,
                end_percent: 80,
            }),
            lease: None,
        };
        let pre_pair_resp: ExecuteActionResponseDto = serde_json::from_str(&b.execute_action_json(
            &serde_json::to_string(&pre_pair_req).unwrap(),
            ":1.950",
            Some(0),
            PrivilegeLevel::ManageHardware,
            false,
        ))
        .expect("valid action result json");
        assert!(
            matches!(pre_pair_resp.outcome, ActionOutcome::Applied { .. }),
            "pre-poison SetChargeThresholds must succeed via sysfs: {:?}",
            pre_pair_resp.outcome
        );
        assert_eq!(b.get_cpu_core_count(), 4);
        assert_ne!(b.get_cpu_topology_json(), "[]");
        assert!(
            b.get_available_governors().contains("powersave"),
            "pre-poison available governors must read cpufreq fixture"
        );

        // Poison SysfsDevice
        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        assert_eq!(b.get_display_brightness(), -1);
        assert!(!b.get_force_yuv420_output_switch_available());
        let post_modes_json: serde_json::Value = serde_json::from_str(&b.get_display_modes_json())
            .expect("valid post-poison modes json");
        assert_eq!(
            post_modes_json["displayName"], "",
            "post-poison displayName must fail closed"
        );
        assert_eq!(
            post_modes_json["displayModes"].as_array().map(|a| a.len()),
            Some(0),
            "post-poison displayModes must be empty"
        );
        assert_eq!(b.get_charge_start_available_thresholds(), "[]");
        assert_eq!(b.get_charge_end_available_thresholds(), "[]");
        assert!(!b.set_charge_start_threshold(55));
        assert!(!b.set_charge_end_threshold(90));
        assert!(
            !b.set_charging_profile("stationary"),
            "post-SysfsDevice-poison set_charging_profile must fail closed without misrouting to EC"
        );
        assert_eq!(
            platform.cp_writes(),
            0,
            "post-SysfsDevice-poison set_charging_profile must issue 0 EC writes"
        );
        assert_eq!(
            platform.read_charging_profile().ok(),
            pre_poison_ec_cp,
            "post-SysfsDevice-poison set_charging_profile must not mutate EC"
        );
        assert!(
            b.set_fn_lock_status(true).is_err(),
            "post-SysfsDevice-poison set_fn_lock_status must fail closed without misrouting to EC"
        );
        assert_eq!(
            platform.fn_lock_writes(),
            0,
            "post-SysfsDevice-poison set_fn_lock_status must issue 0 EC writes"
        );
        assert_eq!(
            platform.read_fn_lock().ok(),
            pre_poison_ec_fn,
            "post-SysfsDevice-poison set_fn_lock_status must not mutate EC"
        );
        assert!(
            !b.get_fn_lock_supported(),
            "post-SysfsDevice-poison get_fn_lock_supported must fail closed without reading EC"
        );
        assert!(
            !b.get_fn_lock_status(),
            "post-SysfsDevice-poison get_fn_lock_status must fail closed without reading EC"
        );
        assert_eq!(
            b.get_current_charging_profile(),
            "",
            "post-SysfsDevice-poison get_current_charging_profile must fail closed without reading EC"
        );
        assert!(
            !b.set_nvidia_power_offset(5),
            "post-SysfsDevice-poison set_nvidia_power_offset must fail closed without misrouting to EC"
        );
        assert_eq!(
            platform.ctgp_writes(),
            0,
            "post-SysfsDevice-poison set_nvidia_power_offset must issue 0 EC cTGP writes"
        );
        let post_pair_req = ActionRequest {
            id: ActionId::new("core.power.set_charge_thresholds"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("w13-post-pair".to_string()),
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetChargeThresholds {
                start_percent: 50,
                end_percent: 85,
            }),
            lease: None,
        };
        let post_pair_resp: ExecuteActionResponseDto =
            serde_json::from_str(&b.execute_action_json(
                &serde_json::to_string(&post_pair_req).unwrap(),
                ":1.950",
                Some(0),
                PrivilegeLevel::ManageHardware,
                false,
            ))
            .expect("valid action result json");
        assert!(
            matches!(
                post_pair_resp.outcome,
                ActionOutcome::Rejected(ref error)
                    if error.code == ActionErrorCode::HardwareUnavailable
            ),
            "post-SysfsDevice-poison SetChargeThresholds must fail closed with HardwareUnavailable without misrouting to EC: {:?}",
            post_pair_resp.outcome
        );
        assert!(!b.scan_power_devices());

        // Poison SysfsCpu
        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu);
        assert_eq!(b.get_cpu_core_count(), 0);
        assert_eq!(b.get_cpu_topology_json(), "[]");
        assert_eq!(b.get_available_governors(), "[]");
    }

    // 5. W12-01/W12-02/W12-03/W13-01/W13-02: ProfileTxEngine exhaustion short-circuit
    //    and non-advancing preflight generation on failed/rolled-back profile apply.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (b, _platform) = build_test_backend(tmp.path());
        b.activate_hardware();
        b.facade().mark_running(true);

        let profiles_json = b.get_profiles_json();
        let profiles: Vec<serde_json::Value> =
            serde_json::from_str(&profiles_json).expect("profiles json");
        assert!(profiles.len() >= 2, "expected at least 2 default profiles");
        let first_id = profiles[0]["id"].as_str().expect("first id").to_string();
        let second_id = profiles[1]["id"].as_str().expect("second id").to_string();

        // Commit first profile normally; capture its committed profile generation.
        assert!(b.set_active_profile(&first_id));
        let committed_gen = b
            .facade()
            .state_store()
            .load()
            .applied
            .committed_profile_gen;
        assert!(committed_gen >= 1);

        // W14-10: Force 2 consecutive post-preflight failures (by replacing settings.json
        // with a directory so persistence fails AFTER `preflight_req` succeeds) without
        // advancing `latest_profile_gen` above `committed_gen`.
        let settings_path = tmp.path().join("settings.json");
        let saved_settings = std::fs::read(&settings_path).ok();
        if saved_settings.is_some() {
            std::fs::remove_file(&settings_path).expect("remove settings.json");
        }
        std::fs::create_dir(&settings_path).expect("create dir blocker at settings.json");
        assert!(!b.set_active_profile(&second_id));
        assert!(!b.set_active_profile(&second_id));
        std::fs::remove_dir(&settings_path).expect("remove dir blocker");
        if let Some(bytes) = saved_settings {
            std::fs::write(&settings_path, bytes).expect("restore settings.json");
        }

        // A deferred post-unlock `execute_profile_tx` for `committed_gen` must still
        // commit cleanly rather than being falsely rejected as `Superseded`.
        let deferred_req = ucc_daemon_core::TxRequest {
            target_profile_id: first_id.clone(),
            generation: committed_gen,
            expected_resource_rev: b.facade().state_store().load().published_revision,
            now_awake_ns: b.facade().clock().awake_now().as_nanos(),
            read_only_preview: false,
            software_only: true,
            steps: Vec::new(),
        };
        let deferred_report = b
            .facade()
            .execute_profile_tx(deferred_req, || ucc_daemon_core::PersistOutcome::Durable);
        assert_eq!(
            deferred_report.outcome,
            ucc_contracts::TxOutcome::Committed,
            "failed post-preflight applies must not advance latest_profile_gen above committed predecessor: {deferred_report:?}"
        );

        // Exhaustion latch must short-circuit `set_active_profile` fail-closed without
        // deadlocking StateStore, latching journal durability unknown.
        b.facade().mark_tx_engine_id_exhausted();
        assert!(!b.set_active_profile(&second_id));
        assert!(b.facade().is_profile_journal_blocked());
        assert!(b.facade().state_store().load().applied.durability_unknown);

        // W14-11: Directly test `execute_profile_tx` exhaustion short-circuit on a fresh
        // backend (`is_profile_journal_blocked() == false`) with a panicking `persist_fn`.
        let tmp_ex = tempfile::tempdir().expect("tempdir");
        let (b_ex, _platform_ex) = build_test_backend(tmp_ex.path());
        b_ex.activate_hardware();
        b_ex.facade().mark_running(true);
        assert!(!b_ex.facade().is_profile_journal_blocked());
        b_ex.facade().mark_tx_engine_id_exhausted();
        let ex_req = ucc_daemon_core::TxRequest {
            target_profile_id: first_id,
            generation: 1,
            expected_resource_rev: b_ex.facade().state_store().load().published_revision,
            now_awake_ns: b_ex.facade().clock().awake_now().as_nanos(),
            read_only_preview: false,
            software_only: true,
            steps: Vec::new(),
        };
        let ex_report = b_ex.facade().execute_profile_tx(ex_req, || {
            panic!("persist_fn must not run when tx_engine_id_exhausted is latched");
        });
        assert_eq!(
            ex_report.outcome,
            ucc_contracts::TxOutcome::Unknown,
            "execute_profile_tx must short-circuit fail-closed on exhaustion"
        );
        assert!(ex_report.durability_unknown);
        assert_eq!(ex_report.tx_id, 0);
        assert!(b_ex.facade().is_profile_journal_blocked());
        assert!(
            b_ex.facade()
                .state_store()
                .load()
                .applied
                .durability_unknown
        );
    }
}

#[test]
fn w14_w15_suspend_fan_restore_durability_and_arbiter_regressions() {
    // 1. W14-01 & W15-01: Deferred journal durability unknown flush preserves
    //    `durability_unknown` and `mode_reapply_pending == true` across post-unlock
    //    profile publications (`commit_reconciled_temp_profile` &
    //    `sync_committed_base_profile_at_epoch_with_options`).
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (b, _platform) = build_test_backend(tmp.path());
        b.activate_hardware();
        b.facade().mark_running(true);
        let active_val: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile json");
        let active_id = active_val["id"].as_str().expect("active id").to_string();
        assert!(!b.facade().state_store().load().applied.durability_unknown);

        b.facade().defer_journal_durability_unknown();
        b.facade().flush_deferred_journal_durability_unknown();
        let snap = b.facade().state_store().load();
        assert!(snap.applied.durability_unknown);
        assert!(snap.applied.mode_reapply_pending);
        assert!(b.facade().is_profile_journal_blocked());

        // Attempting to publish with `mode_reapply_pending = false` must NOT clear
        // `st.applied.mode_reapply_pending` while durability is unknown / journal blocked.
        let _ = b
            .facade()
            .sync_committed_base_profile_at_epoch_with_options(
                &active_id, false, false, false, None,
            );
        let snap_after_base = b.facade().state_store().load();
        assert!(
            snap_after_base.applied.mode_reapply_pending,
            "sync_committed_base_profile must not clear mode_reapply_pending while durability_unknown is latched"
        );
        let _ = b
            .facade()
            .commit_reconciled_temp_profile(&active_id, &active_id);
        let snap_after_temp = b.facade().state_store().load();
        assert!(
            snap_after_temp.applied.mode_reapply_pending,
            "commit_reconciled_temp_profile must not clear mode_reapply_pending while durability_unknown is latched"
        );
    }

    // 2. W14-02, W14-08/W15-08, W16-07/08/10/11: Temporary fan profile override is restored on
    //    `on_system_suspend()`, and suspended / SysfsDevice-poisoned state fails closed for
    //    charging & display getters and PreLock charging setters (verified against live baseline).
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sysfs = Arc::new(MockSysfs::new());
        let cp_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
        sysfs.set_file(
            cp_dir.join("charging_profiles_available"),
            "high_capacity balanced stationary\n",
        );
        sysfs.set_file(cp_dir.join("charging_profile"), "high_capacity\n");
        let prio_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_priority");
        sysfs.set_file(
            prio_dir.join("charging_priorities_available"),
            "charge_battery performance\n",
        );
        sysfs.set_file(prio_dir.join("charging_priority"), "charge_battery\n");
        let bat_dir = tmp.path().join("sys/class/power_supply/BAT0");
        sysfs.set_file(bat_dir.join("type"), "Battery\n");
        sysfs.set_file(bat_dir.join("charge_control_start_threshold"), "40\n");
        sysfs.set_file(bat_dir.join("charge_control_end_threshold"), "90\n");
        sysfs.set_file(bat_dir.join("charge_type"), "Standard\n");
        let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
        sysfs.set_file(bl_dir.join("max_brightness"), "1000\n");
        sysfs.set_file(bl_dir.join("brightness"), "600\n");

        let (b, _platform) = build_test_backend_with(tmp.path(), default_uniwill_caps(), sysfs);
        b.activate_hardware();
        b.facade().mark_running(true);

        // Positive healthy baselines so suspend/poison assertions below are non-vacuous.
        assert!(b.get_charging_profiles_available().contains("balanced"));
        assert_eq!(b.get_current_charging_profile(), "high_capacity");
        assert!(b
            .get_charging_priorities_available()
            .contains("performance"));
        assert_eq!(b.get_current_charging_priority(), "charge_battery");
        assert_eq!(b.get_charge_start_threshold(), 40);
        assert_eq!(b.get_charge_end_threshold(), 90);
        assert_eq!(b.get_charge_type(), "Standard");
        assert_eq!(b.get_display_brightness(), 60);
        assert!(b.set_charging_profile("balanced"));
        assert!(b.set_charging_priority("performance"));
        assert!(b.set_charge_start_threshold(50));
        assert!(b.set_charge_end_threshold(80));
        assert!(b.set_charge_type("Adaptive"));

        let before_json: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile json");
        let orig_fp = before_json["fan"]["fanProfile"]
            .as_str()
            .expect("orig fanProfile")
            .to_string();
        let override_fp = if orig_fp.eq_ignore_ascii_case("fan-silent")
            || orig_fp.eq_ignore_ascii_case("Silent")
        {
            "fan-balanced"
        } else {
            "fan-silent"
        };
        let payload = serde_json::json!({ "fanProfileId": override_fp }).to_string();
        assert!(
            b.apply_fan_profiles(&payload),
            "apply_fan_profiles with named fanProfile must succeed"
        );
        let during_json: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile json");
        assert_eq!(
            during_json["fan"]["fanProfile"].as_str(),
            Some(override_fp),
            "temporary fanProfile override must be reflected in active_profile"
        );

        b.on_system_suspend();
        let after_suspend_json: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile json");
        assert_eq!(
            after_suspend_json["fan"]["fanProfile"].as_str(),
            Some(orig_fp.as_str()),
            "on_system_suspend must restore original active_profile.fan.fan_profile"
        );
        // While suspended, charging/display getters and PreLock setters must fail closed.
        assert_eq!(b.get_charging_profiles_available(), "[]");
        assert_eq!(b.get_current_charging_profile(), "");
        assert_eq!(b.get_charging_priorities_available(), "[]");
        assert_eq!(b.get_current_charging_priority(), "");
        assert_eq!(b.get_charge_start_threshold(), -1);
        assert_eq!(b.get_charge_end_threshold(), -1);
        assert_eq!(b.get_charge_type(), "");
        assert_eq!(b.get_display_brightness(), -1);
        assert!(!b.set_charging_profile("high_capacity"));
        assert!(!b.set_charging_priority("charge_battery"));
        assert!(!b.set_charge_start_threshold(45));
        assert!(!b.set_charge_end_threshold(85));
        assert!(!b.set_charge_type("Standard"));

        // After resume, poisoning SysfsDevice must also fail closed for getters and setters.
        b.on_system_resume();
        assert_eq!(b.get_current_charging_profile(), "balanced");
        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        assert_eq!(b.get_charging_profiles_available(), "[]");
        assert_eq!(b.get_current_charging_profile(), "");
        assert_eq!(b.get_charging_priorities_available(), "[]");
        assert_eq!(b.get_current_charging_priority(), "");
        assert_eq!(b.get_charge_start_threshold(), -1);
        assert_eq!(b.get_charge_end_threshold(), -1);
        assert_eq!(b.get_charge_type(), "");
        assert_eq!(b.get_display_brightness(), -1);
        assert!(!b.set_charging_profile("high_capacity"));
        assert!(!b.set_charging_priority("charge_battery"));
        assert!(!b.set_charge_type("Standard"));
    }

    // 3. W14-03 & W15-02: Arbited EC WMI paths (`sync_fan_state_from_ec`,
    //    `handle_wmi_system_event("dc_adapter_changed")`) succeed when healthy and are blocked
    //    when `HardwareDomain::Ec` is poisoned.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("settings.json");
        let mut settings = ucc_config::create_default_settings();
        settings
            .extra
            .insert("usbSleepCharging".to_string(), serde_json::json!(true));
        ConfigManager::with_custom_path(cfg_path.clone())
            .save(&settings)
            .expect("save settings with usbSleepCharging");

        let platform = Arc::new(MockPlatformBackend::uniwill_default());
        platform.set_mock_usb_sleep_charging(false);
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestEcPoisonWmi".into(),
            platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(cfg_path),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        b.activate_hardware();
        b.facade().mark_running(true);

        // Positive baseline: healthy dc_adapter_changed restores usbSleepCharging.
        b.handle_wmi_system_event(
            "dc_adapter_changed",
            ucc_hardware::UwccWmiEvent {
                code: ucc_hardware::uwcc::wmi_events::wmi_code::DC_ADAPTER_CHANGED,
                timestamp_ns: 0,
                payload: 0,
            },
            None,
        );
        assert_eq!(
            platform.read_usb_sleep_charging().ok(),
            Some(true),
            "healthy baseline: dc_adapter_changed must restore usbSleepCharging"
        );

        // Poison Ec domain: subsequent sync_fan_state_from_ec and dc_adapter_changed must not write.
        platform.set_mock_usb_sleep_charging(false);
        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::Ec);
        let journal_before = platform.journal().len();
        b.sync_fan_state_from_ec();
        b.handle_wmi_system_event(
            "dc_adapter_changed",
            ucc_hardware::UwccWmiEvent {
                code: ucc_hardware::uwcc::wmi_events::wmi_code::DC_ADAPTER_CHANGED,
                timestamp_ns: 0,
                payload: 0,
            },
            None,
        );
        assert_eq!(
            platform.read_usb_sleep_charging().ok(),
            Some(false),
            "poisoned Ec domain must block usbSleepCharging restore on dc_adapter_changed"
        );
        assert_eq!(
            platform.journal().len(),
            journal_before,
            "poisoned Ec domain must block arbited EC writes in sync_fan_state_from_ec and dc_adapter_changed"
        );
    }
}

#[test]
fn w16_cross_domain_arbiter_temp_fan_lease_and_sysfs_poison_regressions() {
    // 1. W16-12: M16 TempFanCurves lease transition (Lease A with fanProfileId + gpu curve ->
    //    higher-priority Lease B with only cpu curve) must NOT bleed Lease A's fanProfileId or
    //    gpu curve into Lease B.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut caps = default_uniwill_caps();
        caps.device.fan_control = true;
        let (b, platform) = build_test_backend_with(tmp.path(), caps, Arc::new(MockSysfs::new()));
        b.activate_hardware();
        b.facade().mark_running(false);

        let before_json: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile json");
        let orig_fp = before_json["fan"]["fanProfile"]
            .as_str()
            .expect("orig fanProfile")
            .to_string();
        let lease_a_fp = if orig_fp.eq_ignore_ascii_case("fan-silent")
            || orig_fp.eq_ignore_ascii_case("Silent")
        {
            "fan-balanced"
        } else {
            "fan-silent"
        };

        let lease_a_payload = serde_json::json!({
            "fan_profiles_json": serde_json::json!({
                "fanProfileId": lease_a_fp,
                "gpu": [
                    { "temp": 40, "speed": 77 },
                    { "temp": 85, "speed": 99 }
                ]
            }).to_string()
        });
        let _lease_a = b
            .facade()
            .lease_manager()
            .acquire_with_deadline(
                ucc_contracts::LeaseRequest {
                    resource: ucc_contracts::LeaseResource::TempFanCurves,
                    scope: ucc_contracts::LeaseScope::ExplicitOrProfileBound,
                    priority: ucc_contracts::LeasePriority::User,
                    principal: ucc_contracts::CallerPrincipal::unix_uid(
                        1000,
                        Some(":1.w16-a".to_string()),
                    ),
                    session: None,
                    ttl_ms: Some(30_000),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: lease_a_payload,
                },
                b.facade()
                    .clock()
                    .awake_now()
                    .as_nanos()
                    .saturating_add(30_000_000_000),
                ucc_core::clock::BootTimestamp::new([0; 16], 0),
                false,
            )
            .expect("acquire Lease A");
        platform.set_fan_temp(1, 40);
        b.reconcile_temp_fan_curves_leases();
        assert!(b.has_temporary_fan_curves());
        let mut gpu_speed_a = 0;
        for _ in 0..5 {
            gpu_speed_a = b
                .tick_fans_once()
                .calculated_speeds
                .get(1)
                .copied()
                .flatten()
                .unwrap_or(0);
        }
        assert!(
            gpu_speed_a >= 73,
            "W16-12 baseline: Lease A GPU curve must drive GPU fan >= 73% at 40C, got {gpu_speed_a}"
        );
        let during_a: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile during A");
        assert_eq!(during_a["fan"]["fanProfile"].as_str(), Some(lease_a_fp));

        // Acquire higher-priority Lease B specifying ONLY cpu curve (no fanProfileId, no gpu).
        let lease_b_payload = serde_json::json!({
            "fan_profiles_json": serde_json::json!({
                "cpu": [
                    { "temp": 40, "speed": 55 },
                    { "temp": 85, "speed": 95 }
                ]
            }).to_string()
        });
        let _lease_b = b
            .facade()
            .lease_manager()
            .acquire_with_deadline(
                ucc_contracts::LeaseRequest {
                    resource: ucc_contracts::LeaseResource::TempFanCurves,
                    scope: ucc_contracts::LeaseScope::ExplicitOrProfileBound,
                    priority: ucc_contracts::LeasePriority::Safety,
                    principal: ucc_contracts::CallerPrincipal::unix_uid(
                        1000,
                        Some(":1.w16-b".to_string()),
                    ),
                    session: None,
                    ttl_ms: Some(30_000),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: lease_b_payload,
                },
                b.facade()
                    .clock()
                    .awake_now()
                    .as_nanos()
                    .saturating_add(30_000_000_000),
                ucc_core::clock::BootTimestamp::new([0; 16], 0),
                false,
            )
            .expect("acquire Lease B");
        b.reconcile_temp_fan_curves_leases();
        let mut gpu_speed_b = 100;
        for _ in 0..15 {
            gpu_speed_b = b
                .tick_fans_once()
                .calculated_speeds
                .get(1)
                .copied()
                .flatten()
                .unwrap_or(100);
        }
        assert!(
            gpu_speed_b < gpu_speed_a && gpu_speed_b <= 70,
            "W16-12: Lease A's GPU curve (77%, observed {gpu_speed_a}%) must not bleed into CPU-only Lease B, got {gpu_speed_b}"
        );
        let during_b: serde_json::Value =
            serde_json::from_str(&b.get_active_profile_json()).expect("active profile during B");
        assert_eq!(
            during_b["fan"]["fanProfile"].as_str(),
            Some(orig_fp.as_str()),
            "W16-12: Lease B without fanProfileId must restore saved base fanProfile instead of keeping Lease A's fanProfileId"
        );

        // 2. W16-13: Surviving TempFanCurves lease is immediately re-applied inside
        //    `on_system_resume()` before `mark_reconciled()`, without requiring a separate
        //    `reconcile_temp_fan_curves_leases()` call.
        b.on_system_suspend();
        assert!(b.facade().needs_temp_fan_curves_reconcile());
        b.on_system_resume();
        assert!(
            !b.facade().needs_temp_fan_curves_reconcile(),
            "W16-13: on_system_resume must immediately reconcile surviving TempFanCurves leases"
        );
        assert!(
            b.has_temporary_fan_curves(),
            "W16-13: surviving TempFanCurves lease must be active on fan_controller after resume"
        );
        assert_eq!(
            b.facade().state_store().snapshot().transition_status,
            ucc_daemon_core::TransitionStatus::Converged,
            "W16-13: StateStore must reach Converged on resume with surviving TempFanCurves lease"
        );
    }

    // 3. W16-06 & W16-05: Cross-domain `run_arbited_write` (SysfsCpu outer -> SysfsDevice inner)
    //    inside `set_power_device_settings_json` actually mutates sysfs wakeup when both domains
    //    are healthy and blocks the inner SysfsDevice write when SysfsDevice is poisoned.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sysfs = Arc::new(MockSysfs::new());
        let usb_wakeup = tmp
            .path()
            .join("sys")
            .join("devices")
            .join("pci0000_00")
            .join("usb1")
            .join("1-1")
            .join("power")
            .join("wakeup");
        sysfs.set_file(&usb_wakeup, "enabled");
        let (b, _platform) =
            build_test_backend_with(tmp.path(), default_uniwill_caps(), Arc::clone(&sysfs));
        b.activate_hardware();
        b.facade().mark_running(true);
        let mut pd_val: serde_json::Value =
            serde_json::from_str(&b.get_power_device_settings_json()).expect("power device json");
        pd_val["lid"]["wakeOnlyLidAndKeyboard"] = serde_json::json!(true);
        let pd_json = pd_val.to_string();
        assert!(
            b.set_power_device_settings_json(&pd_json),
            "W16-06: cross-domain set_power_device_settings_json must succeed when healthy"
        );
        assert_eq!(
            sysfs.read(&usb_wakeup).ok().as_deref().map(str::trim),
            Some("disabled"),
            "W16-06: healthy cross-domain SysfsCpu -> SysfsDevice write must disable USB wakeup"
        );
        sysfs.set_file(&usb_wakeup, "enabled");
        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        assert!(
            b.set_power_device_settings_json(&pd_json),
            "W16-06/W16-05: SysfsCpu outer path still completes while SysfsDevice inner apply is skipped"
        );
        assert_eq!(
            sysfs.read(&usb_wakeup).ok().as_deref().map(str::trim),
            Some("enabled"),
            "W16-05: poisoned SysfsDevice must block inner wakeup sysfs write"
        );
    }

    // 4. W15-05: `restore_fn_lock_from_settings` skips sysfs fn_lock writes when `SysfsDevice`
    //    is poisoned (verified against healthy baseline).
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sysfs = Arc::new(MockSysfs::new());
        let fn_lock_path = tmp.path().join("sys/devices/platform/uniwill/fn_lock");
        sysfs.set_file(&fn_lock_path, "0");
        let (b, _platform) =
            build_test_backend_with(tmp.path(), default_uniwill_caps(), Arc::clone(&sysfs));
        b.activate_hardware();
        b.facade().mark_running(false);

        b.set_fn_lock_status(true)
            .expect("persist fnLockEnabled=true");
        assert_eq!(
            sysfs.read(&fn_lock_path).ok().as_deref().map(str::trim),
            Some("1")
        );

        // Healthy baseline: resume restores sysfs fn_lock from "0" -> "1".
        b.on_system_suspend();
        sysfs.set_file(&fn_lock_path, "0");
        b.on_system_resume();
        assert_eq!(
            sysfs.read(&fn_lock_path).ok().as_deref().map(str::trim),
            Some("1"),
            "healthy baseline: on_system_resume must restore sysfs fn_lock"
        );

        // Poison SysfsDevice: subsequent resume must NOT touch sysfs fn_lock.
        b.on_system_suspend();
        sysfs.set_file(&fn_lock_path, "0");
        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
        b.on_system_resume();
        assert_eq!(
            sysfs.read(&fn_lock_path).ok().as_deref().map(str::trim),
            Some("0"),
            "W15-05: poisoned SysfsDevice must block sysfs fn_lock write on resume"
        );
    }

    // 5. W16/W17: MUX boot mode EC poison/suspend fail-closed, display suspend fail-closed,
    //    platform charging profiles EC poison fail-closed, W17-01 mark_reconciled gating,
    //    and W17-05 expired TempFanCurves lease cleanup on legacy fan setter.
    {
        struct W17Platform {
            inner: Arc<MockPlatformBackend>,
            wmi_polls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl PlatformBackend for W17Platform {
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
            fn read_tdp(&self, idx: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_tdp(idx)
            }
            fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tdp(idx, watts)
            }
            fn read_tdp_limits(
                &self,
                idx: usize,
            ) -> Result<(i32, i32), ucc_hardware::PlatformError> {
                self.inner.read_tdp_limits(idx)
            }
            fn set_mode_enable(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode_enable(enabled)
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
            fn set_perf_profile(&self, profile: i32) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_perf_profile(profile)
            }
            fn read_perf_profile(&self) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_perf_profile()
            }
            fn read_tcc_offset(&self) -> Result<u8, ucc_hardware::PlatformError> {
                self.inner.read_tcc_offset()
            }
            fn set_tcc_offset(&self, offset_c: u8) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tcc_offset(offset_c)
            }
            fn charging_profiles_available(&self) -> Vec<String> {
                vec!["high_capacity".to_string(), "balanced".to_string()]
            }
            fn set_mux_boot_mode(
                &self,
                _mode: ucc_hardware::MuxBootMode,
            ) -> Result<(), ucc_hardware::PlatformError> {
                Ok(())
            }
            fn poll_wmi_event(
                &self,
            ) -> Result<Option<ucc_hardware::uwcc::UwccWmiEvent>, ucc_hardware::PlatformError>
            {
                self.wmi_polls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(ucc_hardware::uwcc::UwccWmiEvent {
                    timestamp_ns: 1,
                    code: 0x00B8,
                    payload: 0,
                }))
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let sysfs = Arc::new(MockSysfs::new());
        let drm_dir = tmp.path().join("sys/class/drm/card0-eDP-1");
        sysfs.set_file(drm_dir.join("status"), "connected\n");
        sysfs.set_file(drm_dir.join("modes"), "1920x1080\n1280x720\n");
        sysfs.set_file(drm_dir.join("force_yuv420_output"), "0\n");
        let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
        sysfs.set_file(bl_dir.join("brightness"), "50\n");
        sysfs.set_file(bl_dir.join("max_brightness"), "100\n");
        let fn_lock_path = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/fn_lock");
        sysfs.set_file(fn_lock_path.clone(), "0\n");
        let ac_dir = tmp.path().join("sys/class/power_supply/AC0");
        sysfs.set_file(ac_dir.join("type"), "Mains\n");
        sysfs.set_file(ac_dir.join("online"), "1\n");
        let cpu0_dir = tmp.path().join("sys/devices/system/cpu/cpu0");
        sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-3\n");
        sysfs.set_file(cpu0_dir.join("online"), "1\n");
        sysfs.set_file(cpu0_dir.join("cpufreq/scaling_governor"), "powersave\n");
        sysfs.set_file(cpu0_dir.join("cpufreq/cpuinfo_min_freq"), "800000\n");
        sysfs.set_file(cpu0_dir.join("cpufreq/cpuinfo_max_freq"), "4800000\n");
        let mut caps = default_uniwill_caps();
        caps.device.fan_control = true;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let wmi_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wrapped = Arc::new(W17Platform {
            inner: Arc::clone(&platform),
            wmi_polls: Arc::clone(&wmi_polls),
        });
        let b = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestW17Platform".into(),
            platform: wrapped,
            sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::default(),
            lid_policy: LidPolicyConfig::default(),
        });
        b.activate_hardware();
        b.facade().mark_running(false);

        let avail_healthy: Vec<String> =
            serde_json::from_str(&b.get_charging_profiles_available()).unwrap_or_default();
        assert!(
            !avail_healthy.is_empty(),
            "healthy baseline: platform charging profiles must be non-empty"
        );
        assert!(
            b.poll_uwcc_wmi_event().expect("healthy WMI poll").is_some(),
            "W19-14: healthy baseline poll_uwcc_wmi_event must return Some(event)"
        );
        assert_eq!(wmi_polls.load(Ordering::SeqCst), 1);

        assert!(
            b.set_mux_boot_mode("dgpu_only"),
            "healthy baseline: set_mux_boot_mode must succeed"
        );

        let orig_fp = serde_json::from_str::<serde_json::Value>(&b.get_active_profile_json())
            .unwrap()["fan"]["fanProfile"]
            .as_str()
            .unwrap()
            .to_string();
        let lease_fp = if orig_fp == "fan-quiet" {
            "fan-balanced"
        } else {
            "fan-quiet"
        };
        let exp_payload = serde_json::json!({
            "fan_profiles_json": serde_json::json!({
                "fanProfileId": lease_fp,
                "gpu": [{ "temp": 40, "speed": 77 }, { "temp": 85, "speed": 99 }]
            }).to_string()
        });
        let now_ns = b.facade().clock().awake_now().as_nanos();
        let _exp_lease = b
            .facade()
            .lease_manager()
            .acquire_with_deadline(
                ucc_contracts::LeaseRequest {
                    resource: ucc_contracts::LeaseResource::TempFanCurves,
                    scope: ucc_contracts::LeaseScope::ExplicitOrProfileBound,
                    priority: ucc_contracts::LeasePriority::Safety,
                    principal: ucc_contracts::CallerPrincipal::unix_uid(
                        1000,
                        Some(":1.w17-exp".to_string()),
                    ),
                    session: None,
                    ttl_ms: Some(30_000),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: exp_payload.clone(),
                },
                now_ns.saturating_add(30_000_000_000),
                ucc_core::clock::BootTimestamp::new([0; 16], 0),
                false,
            )
            .expect("acquire short-TTL lease");
        b.reconcile_temp_fan_curves_leases();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&b.get_active_profile_json()).unwrap()["fan"]
                ["fanProfile"]
                .as_str(),
            Some(lease_fp)
        );
        assert!(!b
            .facade()
            .lease_manager()
            .revoke_profile_bound(&ucc_contracts::LeaseResource::TempFanCurves)
            .is_empty());
        assert!(b.facade().needs_temp_fan_curves_reconcile());
        assert!(
            matches!(
                b.facade().mark_reconciled(),
                Err(ucc_daemon_core::lifecycle::LifecycleError::ReconciliationBlocked { .. })
            ),
            "W17-01: mark_reconciled must reject while TempFanCurves reconcile is pending"
        );
        let legacy_cpu_json = serde_json::json!({
            "cpu": [{ "temp": 40, "speed": 50 }, { "temp": 85, "speed": 95 }]
        })
        .to_string();
        assert!(b.apply_fan_profiles(&legacy_cpu_json));
        platform.set_fan_temp(1, 40);
        let mut legacy_gpu_speed = 100;
        for _ in 0..15 {
            legacy_gpu_speed = b
                .tick_fans_once()
                .calculated_speeds
                .get(1)
                .copied()
                .flatten()
                .unwrap_or(100);
        }
        assert!(
            legacy_gpu_speed <= 70,
            "W17-05: expired lease GPU curve (77%) must not leak into legacy ApplyFanProfiles, got {legacy_gpu_speed}"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&b.get_active_profile_json()).unwrap()["fan"]
                ["fanProfile"]
                .as_str(),
            Some(orig_fp.as_str()),
            "W17-05: expired lease fanProfileId must be restored on legacy ApplyFanProfiles"
        );

        // W18-14: Verify healthy non-empty baselines BEFORE suspend so suspend assertions are non-vacuous.
        let dm_healthy: serde_json::Value =
            serde_json::from_str(&b.get_display_modes_json()).expect("healthy display modes json");
        assert!(
            dm_healthy["displayModes"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty())
                && dm_healthy["displayName"].as_str() == Some("eDP-1"),
            "healthy baseline: displayModes must be non-empty before suspend, got {dm_healthy}"
        );
        assert!(
            b.get_force_yuv420_output_switch_available(),
            "healthy baseline: force_yuv420_output switch must be available before suspend"
        );
        assert_eq!(
            b.get_display_brightness(),
            50,
            "healthy baseline: backlight brightness must read 50 before suspend"
        );
        assert!(
            b.get_fn_lock_supported(),
            "healthy baseline: fn_lock must be supported before suspend"
        );
        assert_eq!(
            b.get_power_state(),
            "power_ac",
            "healthy baseline: power_ac must be detected before suspend"
        );
        let topo_healthy: serde_json::Value =
            serde_json::from_str(&b.get_cpu_topology_json()).expect("healthy cpu topology");
        assert!(
            topo_healthy.as_array().is_some_and(|arr| !arr.is_empty()),
            "healthy baseline: cpu topology must be non-empty before suspend"
        );

        // W18-14 (W17-05 sibling): verify set_temporary_cpu_fan_curve also clears expired lease GPU curve & restores fanProfileId.
        let _exp_lease_2 = b
            .facade()
            .lease_manager()
            .acquire_with_deadline(
                ucc_contracts::LeaseRequest {
                    resource: ucc_contracts::LeaseResource::TempFanCurves,
                    scope: ucc_contracts::LeaseScope::ExplicitOrProfileBound,
                    priority: ucc_contracts::LeasePriority::Safety,
                    principal: ucc_contracts::CallerPrincipal::unix_uid(
                        1000,
                        Some(":1.w18-exp-cpu".to_string()),
                    ),
                    session: None,
                    ttl_ms: Some(30_000),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: exp_payload.clone(),
                },
                b.facade()
                    .clock()
                    .awake_now()
                    .as_nanos()
                    .saturating_add(30_000_000_000),
                ucc_core::clock::BootTimestamp::new([0; 16], 0),
                false,
            )
            .expect("acquire second short-TTL lease");
        b.reconcile_temp_fan_curves_leases();
        assert!(!b
            .facade()
            .lease_manager()
            .revoke_profile_bound(&ucc_contracts::LeaseResource::TempFanCurves)
            .is_empty());
        assert!(b.set_fan_profile_cpu(r#"[{"temp":40,"speed":50},{"temp":85,"speed":95}]"#));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&b.get_active_profile_json()).unwrap()["fan"]
                ["fanProfile"]
                .as_str(),
            Some(orig_fp.as_str()),
            "W18-14: set_temporary_cpu_fan_curve must restore expired lease fanProfileId"
        );

        b.on_system_suspend();
        assert!(
            !b.set_mux_boot_mode("mshybrid"),
            "W16-09: set_mux_boot_mode must fail closed during suspend"
        );
        let dm: serde_json::Value =
            serde_json::from_str(&b.get_display_modes_json()).expect("display modes json");
        assert!(
            dm["displayModes"].as_array().is_some_and(Vec::is_empty)
                && dm["displayName"].as_str() == Some(""),
            "W16-11: get_display_modes_json must fail closed during suspend, got {dm}"
        );
        assert!(
            !b.get_force_yuv420_output_switch_available(),
            "W16-11: get_force_yuv420_output_switch_available must fail closed during suspend"
        );
        assert_eq!(
            b.get_display_brightness(),
            -1,
            "W18-14: discover_backlight_device must fail closed during suspend"
        );
        assert!(
            !b.get_fn_lock_supported(),
            "W18-14: discover_fn_lock_path must fail closed during suspend"
        );
        assert_eq!(
            b.get_cpu_topology_json(),
            "[]",
            "W18-10: read_cpu_topology_cached_json must fail closed during suspend"
        );
        assert!(
            matches!(b.poll_uwcc_wmi_event(), Ok(None)),
            "W18-12: poll_uwcc_wmi_event must return Ok(None) during suspend"
        );
        assert_eq!(
            wmi_polls.load(Ordering::SeqCst),
            1,
            "W19-14: poll_uwcc_wmi_event must not invoke underlying platform poll during suspend"
        );
        b.on_system_resume();

        b.facade()
            .arbiter()
            .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::Ec);
        assert!(
            matches!(b.poll_uwcc_wmi_event(), Ok(None)),
            "W18-12: poll_uwcc_wmi_event must return Ok(None) when Ec is poisoned"
        );
        assert_eq!(
            wmi_polls.load(Ordering::SeqCst),
            1,
            "W19-14: poll_uwcc_wmi_event must not invoke underlying platform poll when Ec is poisoned"
        );
        assert_eq!(
            b.get_charging_profiles_available(),
            "[]",
            "W16-07: platform charging profiles fallback must fail closed when Ec is poisoned"
        );
        assert!(
            !b.set_mux_boot_mode("mshybrid"),
            "W16-09: set_mux_boot_mode must fail closed when Ec is poisoned"
        );
    }
}

#[test]
fn w18_journal_unknown_ctgp_and_charging_arbiter_regressions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    let ctgp_path = tmp
        .path()
        .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset");
    sysfs.set_file(ctgp_path.clone(), "0\n");
    let mut caps = default_uniwill_caps();
    caps.device.ctgp_supported = true;
    caps.device.fan_control = true;
    let platform = Arc::new(MockPlatformBackend::new(caps));
    let b = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW18".into(),
        platform: Arc::clone(&platform) as Arc<dyn ucc_hardware::PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
        lighting_transport: Arc::new(MockLightingTransport::default()),
        config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::default(),
        lid_policy: LidPolicyConfig::default(),
    });
    b.activate_hardware();
    b.facade().mark_running(false);

    // W18-10: Healthy SysfsDevice cTGP offset must remain writable when an unrelated domain
    // (e.g. BleCooler; note Ec globally fences the arbiter in ucc-daemon-core) is poisoned,
    // while failing closed once SysfsDevice itself is poisoned.
    b.facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::BleCooler);
    assert!(
        b.set_nvidia_power_offset(10),
        "W18-10: set_nvidia_power_offset via SysfsDevice must succeed when only BleCooler is poisoned"
    );
    assert_eq!(sysfs.read(&ctgp_path).unwrap().trim(), "10");
    b.facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
    assert!(
        !b.set_nvidia_power_offset(15),
        "W18-10: set_nvidia_power_offset must fail closed when SysfsDevice is poisoned"
    );
    assert_eq!(sysfs.read(&ctgp_path).unwrap().trim(), "10");

    // W18-01 / W19-14: Trigger mark_journal_durability_unknown() *mid-transaction* (after
    // PreLockWithJournal passes, inside apply_profile_internal -> platform.set_perf_profile)
    // and verify profile_tx refuses to publish uncommitted state to StateStore.
    {
        type HookFn = Box<dyn Fn() + Send + Sync>;
        struct MidTxJournalUnknownPlatform {
            inner: Arc<MockPlatformBackend>,
            trigger: Arc<std::sync::Mutex<Option<HookFn>>>,
            armed: AtomicBool,
        }
        impl MidTxJournalUnknownPlatform {
            fn fire_if_armed(&self) {
                if self.armed.swap(false, Ordering::SeqCst) {
                    if let Some(cb) = self.trigger.lock().unwrap().as_ref() {
                        cb();
                    }
                }
            }
        }
        impl PlatformBackend for MidTxJournalUnknownPlatform {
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
            fn set_fan_speed_percent(
                &self,
                fan_idx: usize,
                percent: u8,
            ) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_fan_speed_percent(fan_idx, percent)
            }
            fn set_fans_auto(&self) -> Result<(), ucc_hardware::PlatformError> {
                let res = self.inner.set_fans_auto();
                self.fire_if_armed();
                res
            }
            fn read_tdp(&self, idx: usize) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_tdp(idx)
            }
            fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
                let res = self.inner.set_tdp(idx, watts);
                self.fire_if_armed();
                res
            }
            fn read_tdp_limits(
                &self,
                idx: usize,
            ) -> Result<(i32, i32), ucc_hardware::PlatformError> {
                self.inner.read_tdp_limits(idx)
            }
            fn set_mode_enable(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_mode_enable(enabled)
            }
            fn set_mode(&self, mode: i32) -> Result<(), ucc_hardware::PlatformError> {
                let res = self.inner.set_mode(mode);
                self.fire_if_armed();
                res
            }
            fn read_webcam(&self) -> Result<bool, ucc_hardware::PlatformError> {
                self.inner.read_webcam()
            }
            fn set_webcam(&self, enabled: bool) -> Result<(), ucc_hardware::PlatformError> {
                let res = self.inner.set_webcam(enabled);
                self.fire_if_armed();
                res
            }
            fn set_perf_profile(&self, profile: i32) -> Result<(), ucc_hardware::PlatformError> {
                let res = self.inner.set_perf_profile(profile);
                self.fire_if_armed();
                res
            }
            fn read_perf_profile(&self) -> Result<i32, ucc_hardware::PlatformError> {
                self.inner.read_perf_profile()
            }
            fn read_tcc_offset(&self) -> Result<u8, ucc_hardware::PlatformError> {
                self.inner.read_tcc_offset()
            }
            fn set_tcc_offset(&self, offset_c: u8) -> Result<(), ucc_hardware::PlatformError> {
                self.inner.set_tcc_offset(offset_c)
            }
        }

        let tmp2 = tempfile::tempdir().expect("tempdir");
        let sysfs2 = Arc::new(MockSysfs::new());
        sysfs2.set_file(tmp2.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs2.set_file(tmp2.path().join("sys/class/power_supply/AC/online"), "1");
        let inner_plat = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        inner_plat.set_tdp_limits(0, (15, 90));
        inner_plat.set_tdp_limits(1, (20, 120));
        inner_plat.set_tdp_limits(2, (25, 140));
        let trigger: Arc<std::sync::Mutex<Option<HookFn>>> = Arc::new(std::sync::Mutex::new(None));
        let mid_plat = Arc::new(MidTxJournalUnknownPlatform {
            inner: inner_plat,
            trigger: Arc::clone(&trigger),
            armed: AtomicBool::new(false),
        });
        let b2 = LiveUccdBackend::new(UccdDependencies {
            device_name: "TestW18MidTx".into(),
            platform: Arc::clone(&mid_plat) as Arc<dyn ucc_hardware::PlatformBackend>,
            sysfs: Arc::clone(&sysfs2) as Arc<dyn Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::default()),
            config_manager: ConfigManager::with_custom_path(tmp2.path().join("settings.json")),
            sys_root: tmp2.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp2.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp2.path().join("sys"),
                tmp2.path().join("proc"),
                default_process_runner(),
                tmp2.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig::default(),
        });
        b2.activate_hardware();
        b2.facade().mark_running(true);

        let profiles_json = b2.get_profiles_json();
        let profiles: Vec<serde_json::Value> =
            serde_json::from_str(&profiles_json).expect("profiles json");
        assert!(profiles.len() >= 2, "expected at least 2 default profiles");
        let before_snap = b2.facade().state_store().load();
        let target_id = profiles
            .iter()
            .filter_map(|p| p["id"].as_str())
            .find(|id| *id != before_snap.desired.active_profile_id.as_str())
            .expect("alternate default profile id")
            .to_string();

        let facade_clone = Arc::clone(b2.facade());
        *trigger.lock().unwrap() = Some(Box::new(move || {
            facade_clone.mark_journal_durability_unknown();
        }));
        mid_plat.armed.store(true, Ordering::SeqCst);

        assert!(
            !b2.set_active_profile(&target_id),
            "W18-01: mid-tx journal durability unknown must reject set_active_profile"
        );
        assert!(
            !mid_plat.armed.load(Ordering::SeqCst),
            "W19-14: mid-tx hook must have actually fired inside apply_profile_internal"
        );
        let after_snap = b2.facade().state_store().load();
        assert_eq!(
            after_snap.desired.active_profile_id, before_snap.desired.active_profile_id,
            "W18-01: StateStore active_profile_id must not advance after mid-tx journal block"
        );
        assert!(
            after_snap.applied.mode_reapply_pending,
            "W18-01: mode_reapply_pending must be set after mid-tx journal block"
        );
    }
}

#[test]
fn w20_02_poll_telemetry_once_respects_suspend_and_domain_poison() {
    let tmp = tempfile::tempdir().unwrap();
    let rapl_dir = tmp.path().join("sys/class/powercap/intel-rapl:0");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        rapl_dir.join("name"),
        "package-0
",
    );
    sysfs.set_file(
        rapl_dir.join("max_energy_range_uj"),
        "262143328850
",
    );
    sysfs.set_file(
        rapl_dir.join("energy_uj"),
        "10000000
",
    );

    let clock = Arc::new(MockClock::new());
    let (backend, _platform) = build_test_backend_with_clock(
        tmp.path(),
        default_uniwill_caps(),
        Arc::clone(&sysfs),
        Some(Arc::clone(&clock)),
    );

    let s0 = backend.poll_telemetry_once();
    assert!(s0.cpu.power_w.is_none());

    clock.advance(std::time::Duration::from_millis(25));
    sysfs.set_file(
        rapl_dir.join("energy_uj"),
        "10500000
",
    );
    let s1 = backend.poll_telemetry_once();
    assert!(
        s1.cpu.power_w.is_some(),
        "pre-suspend telemetry poll must produce a valid CPU power sample"
    );

    // During suspend, poll_telemetry_once must not poll live sysfs and must return cached fallback.
    backend.on_system_suspend();
    assert!(
        backend.is_cooler_suspending(),
        "is_cooler_suspending() must be true after on_system_suspend()"
    );
    assert!(
        backend.is_telemetry_poll_blocked(),
        "is_telemetry_poll_blocked() must be true during suspend"
    );
    clock.advance(std::time::Duration::from_millis(25));
    sysfs.set_file(
        rapl_dir.join("energy_uj"),
        "15500000
",
    );
    let s_susp = backend.poll_telemetry_once();
    assert_eq!(
        s_susp.timestamp_ms, s1.timestamp_ms,
        "W20-02: poll_telemetry_once during suspend must return cached snapshot without polling"
    );
    assert_eq!(
        s_susp.collected_at, s1.collected_at,
        "W20-02: poll_telemetry_once during suspend must not advance collected_at"
    );
    assert_eq!(s_susp.cpu.power_w, s1.cpu.power_w);

    // After resume, poisoning SysfsCpu must also block live telemetry polling.
    backend.on_system_resume();
    assert!(!backend.is_cooler_suspending());
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu);
    assert!(
        backend.is_telemetry_poll_blocked(),
        "is_telemetry_poll_blocked() must be true when SysfsCpu is poisoned"
    );
    clock.advance(std::time::Duration::from_millis(25));
    let s_poison = backend.poll_telemetry_once();
    assert_eq!(
        s_poison.timestamp_ms, s1.timestamp_ms,
        "W20-02: poll_telemetry_once with poisoned SysfsCpu must return cached snapshot"
    );
    assert_eq!(
        s_poison.collected_at, s1.collected_at,
        "W20-02: poll_telemetry_once with poisoned SysfsCpu must not advance collected_at"
    );
    assert_eq!(
        s_poison.cpu.power_w, s1.cpu.power_w,
        "W20-02: poll_telemetry_once with poisoned SysfsCpu must keep cached cpu.power_w"
    );
}

#[test]
fn w21_05_charging_reconcile_fails_closed_on_sysfs_device_poison_without_ec_fallback() {
    struct EcChargingTrackingPlatform {
        inner: MockPlatformBackend,
        cp_writes: std::sync::atomic::AtomicUsize,
        cp_state: std::sync::Mutex<String>,
    }

    impl PlatformBackend for EcChargingTrackingPlatform {
        fn kind(&self) -> ucc_hardware::PlatformBackendKind {
            self.inner.kind()
        }
        fn capabilities(&self) -> ucc_hardware::PlatformCapabilities {
            self.inner.capabilities()
        }
        fn is_available(&self) -> bool {
            true
        }
        fn read_fan_speed_percent(
            &self,
            fan_index: usize,
        ) -> Result<u8, ucc_hardware::PlatformError> {
            self.inner.read_fan_speed_percent(fan_index)
        }
        fn set_fan_speed_percent(
            &self,
            fan_index: usize,
            percent: u8,
        ) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_fan_speed_percent(fan_index, percent)
        }
        fn set_fans_auto(&self) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_fan_temp(&self, fan_index: usize) -> Result<i32, ucc_hardware::PlatformError> {
            self.inner.read_fan_temp(fan_index)
        }
        fn read_tdp(&self, idx: usize) -> Result<i32, ucc_hardware::PlatformError> {
            self.inner.read_tdp(idx)
        }
        fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), ucc_hardware::PlatformError> {
            self.inner.read_tdp_limits(idx)
        }
        fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_tdp(idx, watts)
        }
        fn read_perf_profile(&self) -> Result<i32, ucc_hardware::PlatformError> {
            self.inner.read_perf_profile()
        }
        fn set_perf_profile(&self, code: i32) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_perf_profile(code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), ucc_hardware::PlatformError> {
            self.inner.set_mode(mode)
        }
        fn charging_profiles_available(&self) -> Vec<String> {
            vec![
                "high_capacity".to_string(),
                "balanced".to_string(),
                "stationary".to_string(),
            ]
        }
        fn read_charging_profile(&self) -> Result<String, ucc_hardware::PlatformError> {
            Ok(self.cp_state.lock().unwrap().clone())
        }
        fn set_charging_profile(&self, profile: &str) -> Result<(), ucc_hardware::PlatformError> {
            self.cp_writes.fetch_add(1, Ordering::SeqCst);
            *self.cp_state.lock().unwrap() = profile.to_string();
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let cp_dir = tmp
        .path()
        .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
    sysfs.set_file(
        cp_dir.join("charging_profiles_available"),
        "high_capacity balanced stationary\n",
    );
    sysfs.set_file(cp_dir.join("charging_profile"), "high_capacity\n");

    let platform = Arc::new(EcChargingTrackingPlatform {
        inner: MockPlatformBackend::new(default_uniwill_caps()),
        cp_writes: std::sync::atomic::AtomicUsize::new(0),
        cp_state: std::sync::Mutex::new("high_capacity".to_string()),
    });
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestW21ChargingPoison".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
        lighting_transport: Arc::new(MockLightingTransport::default()),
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
    });
    backend.activate_hardware();
    backend.facade().mark_running(true);

    // Save a charging profile into settings while healthy (must use sysfs, 0 EC writes).
    assert!(backend.set_charging_profile("balanced"));
    assert_eq!(backend.get_current_charging_profile(), "balanced");
    assert_eq!(platform.cp_writes.load(Ordering::SeqCst), 0);

    // Poison SysfsDevice and trigger both resume reconcile and profile-apply paths.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);

    backend.on_system_suspend();
    backend.on_system_resume();
    let _ = backend.set_temp_profile("__default_custom_profile__");

    assert_eq!(
        platform.cp_writes.load(Ordering::SeqCst),
        0,
        "W21-05: poisoned SysfsDevice must issue 0 EC charging_profile fallback writes on reconcile/profile-apply"
    );
    assert_eq!(
        platform.read_charging_profile().unwrap(),
        "high_capacity",
        "W21-05: EC charging_profile state must remain untouched when SysfsDevice is poisoned"
    );
}
#[test]
fn w21_06_and_w21_08_shutdown_blocks_live_hardware_readers_and_prime() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
    sysfs.set_file(
        bl_dir.join("max_brightness"),
        "100
",
    );
    sysfs.set_file(
        bl_dir.join("brightness"),
        "75
",
    );
    sysfs.set_file(
        bl_dir.join("actual_brightness"),
        "75
",
    );
    let bat_dir = tmp.path().join("sys/class/power_supply/BAT0");
    sysfs.set_file(
        bat_dir.join("type"),
        "Battery
",
    );
    sysfs.set_file(
        bat_dir.join("charge_control_start_threshold"),
        "40
",
    );
    sysfs.set_file(
        bat_dir.join("charge_control_end_threshold"),
        "80
",
    );
    sysfs.set_file(
        bat_dir.join("charge_type"),
        "Standard
",
    );
    let cpu0_cpufreq = tmp.path().join("sys/devices/system/cpu/cpu0/cpufreq");
    sysfs.set_file(
        cpu0_cpufreq.join("cpuinfo_min_freq"),
        "800000
",
    );
    sysfs.set_file(
        cpu0_cpufreq.join("cpuinfo_max_freq"),
        "4800000
",
    );
    sysfs.set_file(
        cpu0_cpufreq.join("scaling_available_governors"),
        "performance powersave
",
    );
    sysfs.set_file(
        cpu0_cpufreq.join("energy_performance_available_preferences"),
        "default performance balance_performance power
",
    );

    let (backend, platform) =
        build_test_backend_with_clock(tmp.path(), default_uniwill_caps(), Arc::clone(&sysfs), None);
    platform.set_tdp(0, 45).unwrap();
    platform.set_webcam(true).unwrap();
    backend.activate_hardware();
    backend.facade().mark_running(true);

    // Non-vacuous pre-shutdown baselines: all live readers return real seeded data.
    assert!(
        backend.get_webcam_sw_status(),
        "pre-shutdown webcam must read true"
    );
    assert_eq!(
        backend.get_display_brightness(),
        75,
        "pre-shutdown brightness must read seeded 75"
    );
    let pre_cpu_power: serde_json::Value =
        serde_json::from_str(&backend.get_cpu_power_values_json()).unwrap();
    assert_eq!(
        pre_cpu_power.get("pl1W").and_then(|v| v.as_i64()),
        Some(45),
        "pre-shutdown get_cpu_power_values_json must read seeded pl1W=45"
    );
    assert_eq!(backend.get_charge_start_threshold(), 40);
    assert_eq!(backend.get_charge_end_threshold(), 80);
    assert_eq!(backend.get_charge_type(), "Standard");
    assert_ne!(backend.get_cpu_frequency_limits_json(), "{}");
    assert_ne!(backend.get_available_governors(), "[]");
    assert_ne!(backend.get_available_epps(), "[]");
    assert_ne!(backend.odm_power_limits_json(), "[]");

    // Shutdown must block all live EC and sysfs readers + prime_read_only.
    backend.begin_shutdown();
    backend.prime_read_only();
    assert!(!backend.get_webcam_sw_status());
    assert_eq!(backend.get_display_brightness(), -1);
    let cpu_power: serde_json::Value =
        serde_json::from_str(&backend.get_cpu_power_values_json()).unwrap();
    assert!(
        cpu_power.get("pl1W").is_none(),
        "W21-08: get_cpu_power_values_json must not read live EC TDP during shutdown"
    );
    assert_eq!(
        backend.get_charge_start_threshold(),
        -1,
        "W22-06: get_charge_start_threshold must return -1 during shutdown"
    );
    assert_eq!(
        backend.get_charge_end_threshold(),
        -1,
        "W22-06: get_charge_end_threshold must return -1 during shutdown"
    );
    assert_eq!(
        backend.get_charge_type(),
        "",
        "W22-06: get_charge_type must return empty during shutdown"
    );
    assert_eq!(
        backend.get_cpu_frequency_limits_json(),
        "{}",
        "W22-06: get_cpu_frequency_limits_json must return {{}} during shutdown"
    );
    assert_eq!(
        backend.get_available_governors(),
        "[]",
        "W22-06: get_available_governors must return [] during shutdown"
    );
    assert_eq!(
        backend.get_available_epps(),
        "[]",
        "W22-06: get_available_epps must return [] during shutdown"
    );
    assert_eq!(
        backend.odm_power_limits_json(),
        "[]",
        "W22-06: odm_power_limits_json must return [] during shutdown"
    );
    let kbd_states: serde_json::Value =
        serde_json::from_str(&backend.get_keyboard_backlight_states_json()).unwrap();
    assert!(
        kbd_states.is_array(),
        "W21-06: get_keyboard_backlight_states_json must return valid JSON array during shutdown"
    );
}

#[test]
fn w21_01_and_w21_10_activate_hardware_and_signals_respect_epochs() {
    use uccd::DbusSignalEvent;

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform) =
        build_test_backend_with_clock(tmp.path(), uniwill_caps(true), Arc::clone(&sysfs), None);
    // Start a sleep epoch before activate_hardware: activate_hardware must respect suspend abort.
    backend.on_system_suspend();
    backend.activate_hardware();
    assert!(
        backend.is_cooler_suspending(),
        "W21-01: activate_hardware during suspend must abort without clearing suspend state"
    );
    backend.on_system_resume();
    backend.activate_hardware();
    backend.facade().mark_running(true);

    // W21-10: Enable/disable water cooler must emit WaterCoolerStatusChanged matching live state.
    let mut rx = backend.subscribe_signals();
    if !backend.is_water_cooler_enabled() {
        assert!(
            backend.enable_water_cooler(true),
            "W21-10: enable_water_cooler(true) must succeed when water_cooler_supported=true"
        );
        let mut saw_wc_enabled = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, DbusSignalEvent::WaterCoolerStatusChanged { ref status } if status == "enabled")
            {
                saw_wc_enabled = true;
            }
        }
        assert!(
            saw_wc_enabled,
            "W21-10: enabling water cooler must emit WaterCoolerStatusChanged(enabled)"
        );
    }
    assert!(
        backend.enable_water_cooler(false),
        "W21-10: enable_water_cooler(false) must succeed when water_cooler_supported=true"
    );
    let mut saw_wc_disabled = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, DbusSignalEvent::WaterCoolerStatusChanged { ref status } if status == "disabled")
        {
            saw_wc_disabled = true;
        }
    }
    assert!(
        saw_wc_disabled,
        "W21-10: disabling water cooler must emit WaterCoolerStatusChanged(disabled)"
    );

    // W21-11: Trigger mode_reapply_pending=true via platform write failure during force reconcile,
    // then verify consume_mode_reapply_pending() returns true once, emits cleared signal, and then false.
    platform.set_fail_writes(true);
    backend.reconcile_power_state(true);
    platform.set_fail_writes(false);
    assert!(
        backend.consume_mode_reapply_pending(),
        "W21-11: consume_mode_reapply_pending must return true when pending was latched"
    );
    let mut saw_reapply_cleared = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            DbusSignalEvent::ModeReapplyPendingChanged { pending: false }
        ) {
            saw_reapply_cleared = true;
        }
    }
    assert!(
        saw_reapply_cleared,
        "W21-11: consume_mode_reapply_pending must emit ModeReapplyPendingChanged(false)"
    );
    assert!(
        !backend.consume_mode_reapply_pending(),
        "W21-11: second consume_mode_reapply_pending must return false"
    );
}

#[test]
fn w20_07_and_w20_08_domain_isolation_for_charging_and_power_devices() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let (backend, platform) =
        build_test_backend_with_clock(tmp.path(), default_uniwill_caps(), Arc::clone(&sysfs), None);
    backend.activate_hardware();
    backend.facade().mark_running(true);

    // W20-08: Poisoning SysfsCpu must NOT block set_power_device_settings_json (SysfsDevice).
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu);
    let current_pd = backend.get_power_device_settings_json();
    assert!(
        backend.set_power_device_settings_json(&current_pd),
        "W20-08: SysfsCpu poison must not block SysfsDevice power-device settings update"
    );

    // W20-07: Poisoning SysfsDevice must fail closed for set_charging_profile without EC fallback.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice);
    let before_ec_cp = platform.read_charging_profile().ok();
    assert!(
        !backend.set_charging_profile("stationary"),
        "W20-07: poisoned SysfsDevice must reject set_charging_profile"
    );
    let after_ec_cp = platform.read_charging_profile().ok();
    assert_eq!(
        before_ec_cp, after_ec_cp,
        "W20-07: poisoned SysfsDevice must not fall through to EC charging profile write"
    );
}
