// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Agent 2.5 (lifecycle, clean EC handoff, 0x00B0 mode button,
//! PID lock safety, sleep-state directory permissions, and ucc-sleep hardening).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use ucc_config::ConfigManager;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    MockUinputEmitter, PlatformBackendKind, PlatformCapabilities, PlatformWrite,
    PowerDeviceController, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{
    prepare_sleep_with_ec_handoff, resolve_systemctl_bin, LidPolicyConfig, LiveUccdBackend,
    PidLock, SleepOperations, SleepState, SleepStateStore, UccdDependencies,
};

fn default_uniwill_caps() -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            water_cooler_supported: false,
            webcam_switch: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    }
}

fn build_test_backend(tmp: &Path) -> (Arc<LiveUccdBackend>, Arc<MockPlatformBackend>) {
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "55000");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");

    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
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
