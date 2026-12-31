// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration regression tests for audit P1 fixes:
//! - `[P1-01]` `run_arbited_write` holds `PhysicalBusGuard` across the entire `op()` duration.
//! - `[P1-14]` `apply_charging_settings_for_reconcile_inner` validates start/end bounds and skips
//!   invalid persisted `start >= end` pairs instead of writing a half-pair.
//! - `[P1-15]` `set_type_c_power_priority` persists to `settings.json` (`extra.type_c_power_priority`)
//!   and is restored on startup / volatile EC reapply when RAM state is cold.

use serde_json::Value;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::Duration;
use ucc_config::{default_high_performance_profile, ConfigManager};
use ucc_daemon_core::{ArbiterPriority, HardwareDomain};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, EcExtendedFeatures,
    MockPlatformBackend, MockSysfs, PlatformBackend, PlatformBackendKind, PlatformCapabilities,
    PlatformError, PowerDeviceController, Sysfs, TelemetryConfig, TypeCPowerPriority,
};
use ucc_lighting::MockLightingTransport;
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

fn seed_battery_sysfs(tmp: &Path, sysfs: &MockSysfs, start: &str, end: &str) {
    let bat = tmp.join("sys/class/power_supply/BAT0");
    sysfs.set_file(bat.join("type"), "Battery");
    sysfs.set_file(bat.join("capacity"), "50");
    sysfs.set_file(bat.join("status"), "Discharging");
    sysfs.set_file(bat.join("charge_control_start_threshold"), start);
    sysfs.set_file(bat.join("charge_control_end_threshold"), end);
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "powersave",
    );
}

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

struct MockEcExtState {
    prio: Mutex<TypeCPowerPriority>,
    reapplied: Mutex<Vec<Option<TypeCPowerPriority>>>,
}

impl EcExtendedFeatures for MockEcExtState {
    fn supports_type_c_power_priority(&self) -> bool {
        true
    }
    fn read_type_c_power_priority(&self) -> Result<TypeCPowerPriority, PlatformError> {
        Ok(*self.prio.lock().unwrap())
    }
    fn set_type_c_power_priority(&self, priority: TypeCPowerPriority) -> Result<(), PlatformError> {
        *self.prio.lock().unwrap() = priority;
        Ok(())
    }
    fn activate_ec_handshake(&self, _force: bool) -> Result<bool, PlatformError> {
        Ok(true)
    }
    fn reapply_volatile_ec_state(
        &self,
        _charging_profile: Option<&str>,
        _charge_end_threshold: Option<u8>,
        type_c_priority: Option<TypeCPowerPriority>,
    ) -> Result<(), PlatformError> {
        if let Some(p) = type_c_priority {
            *self.prio.lock().unwrap() = p;
        }
        self.reapplied.lock().unwrap().push(type_c_priority);
        Ok(())
    }
}

struct EcExtPlatform {
    inner: Arc<MockPlatformBackend>,
    ext: Arc<MockEcExtState>,
}

impl PlatformBackend for EcExtPlatform {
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
    fn ec_extended(&self) -> Option<&dyn EcExtendedFeatures> {
        Some(&*self.ext)
    }
}

fn make_backend(
    tmp: &Path,
    platform: Arc<dyn PlatformBackend>,
    sysfs: Arc<MockSysfs>,
) -> Arc<LiveUccdBackend> {
    Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Audit P1 Laptop".into(),
        platform,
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
    }))
}

#[test]
fn p1_01_run_arbited_write_holds_physical_bus_guard_for_entire_op() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_battery_sysfs(tmp.path(), &sysfs, "40", "80");

    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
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

    let backend = make_backend(
        tmp.path(),
        Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs,
    );
    backend.activate_hardware();

    let mut prof = default_high_performance_profile();
    prof.id = "p1-01-bus-guard".into();
    prof.name = "P1-01 Bus Guard".into();
    prof.odm_profile_name = Some("overboost".into());
    prof.odm_power_limits = vec![45, 65, 85];
    assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    inner.set_perf_profile(1).unwrap();
    platform.armed.store(true, Ordering::SeqCst);

    let b_worker = Arc::clone(&backend);
    let handle = std::thread::spawn(move || b_worker.set_temp_profile("p1-01-bus-guard"));
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("set_temp_profile must enter gated EC write");

    // While `op()` is executing inside `run_arbited_write(Ec, ...)`, PhysicalBus::EcAcpi must
    // remain locked so a conflicting HidLighting task cannot overlap on the EC bus.
    let while_held = backend.facade().arbiter().execute_sync(
        HardwareDomain::HidLighting,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(80),
        |_| (),
    );
    assert!(
        while_held.is_err(),
        "expected HidLighting to wait while run_arbited_write holds PhysicalBus::EcAcpi, got {while_held:?}"
    );

    let _ = release_tx.send(());
    assert!(handle.join().expect("worker join"));

    // Once `op()` finishes, PhysicalBus::EcAcpi is released immediately.
    let after_release = backend.facade().arbiter().execute_sync(
        HardwareDomain::HidLighting,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_secs(2),
        |_| (),
    );
    assert!(
        after_release.is_ok(),
        "expected HidLighting to succeed after run_arbited_write exits, got {after_release:?}"
    );
}

#[test]
fn p1_14_reconcile_validates_bounds_and_skips_invalid_persisted_pair() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_battery_sysfs(tmp.path(), &sysfs, "40", "80");

    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    inner.set_tdp_limits(0, (15, 90));
    inner.set_tdp_limits(1, (20, 120));
    inner.set_tdp_limits(2, (25, 140));
    inner.set_tdp(0, 45).unwrap();
    inner.set_tdp(1, 65).unwrap();
    inner.set_tdp(2, 85).unwrap();
    inner.set_perf_profile(1).unwrap();
    inner.set_tcc_offset(10).unwrap();

    // Seed settings.json with invalid persisted pair start=85 >= end=70 directly on disk
    // (bypassing ConfigManager::save validation to simulate a corrupted/hand-edited file).
    let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let settings = cfg_mgr.load().unwrap();
    let mut raw: serde_json::Value = serde_json::to_value(&settings).unwrap();
    raw["chargeStartThreshold"] = serde_json::json!(85);
    raw["chargeEndThreshold"] = serde_json::json!(70);
    std::fs::write(
        tmp.path().join("settings.json"),
        serde_json::to_string_pretty(&raw).unwrap(),
    )
    .unwrap();

    let backend = make_backend(
        tmp.path(),
        Arc::clone(&inner) as Arc<dyn PlatformBackend>,
        Arc::clone(&sysfs),
    );
    backend.activate_hardware();

    // Apply a profile with no explicit charging thresholds: persisted start=85 >= end=70
    // must be skipped as a whole pair so neither node is mutated to a half-pair.
    let mut prof = default_high_performance_profile();
    prof.id = "p1-14-persisted-invalid".into();
    prof.name = "P1-14 Persisted Invalid".into();
    prof.odm_profile_name = None;
    prof.odm_power_limits = vec![];
    prof.charging.start_threshold = None;
    prof.charging.end_threshold = None;
    assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
    assert!(backend.set_temp_profile("p1-14-persisted-invalid"));

    let bat = tmp.path().join("sys/class/power_supply/BAT0");
    assert_eq!(
        sysfs
            .get_file(bat.join("charge_control_start_threshold"))
            .unwrap(),
        "40"
    );
    assert_eq!(
        sysfs
            .get_file(bat.join("charge_control_end_threshold"))
            .unwrap(),
        "80"
    );

    // Explicit out-of-range start (> 95) or end (< 20) injected directly on disk (bypassing
    // save_custom_profile validation) must be rejected by reconcile without writing sysfs.
    let mut bad_start = default_high_performance_profile();
    bad_start.id = "p1-14-bad-start".into();
    bad_start.name = "P1-14 Bad Start".into();
    bad_start.odm_profile_name = None;
    bad_start.odm_power_limits = vec![];
    bad_start.charging.start_threshold = Some(99);
    bad_start.charging.end_threshold = Some(100);

    let mut bad_end = default_high_performance_profile();
    bad_end.id = "p1-14-bad-end".into();
    bad_end.name = "P1-14 Bad End".into();
    bad_end.odm_profile_name = None;
    bad_end.odm_power_limits = vec![];
    bad_end.charging.start_threshold = Some(20);
    bad_end.charging.end_threshold = Some(10);

    let mut raw_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("settings.json")).unwrap())
            .unwrap();
    let profiles_map = raw_after["profiles"]
        .as_object_mut()
        .expect("profiles object");
    profiles_map.insert(
        "p1-14-bad-start".to_string(),
        serde_json::to_value(&bad_start).unwrap(),
    );
    profiles_map.insert(
        "p1-14-bad-end".to_string(),
        serde_json::to_value(&bad_end).unwrap(),
    );
    std::fs::write(
        tmp.path().join("settings.json"),
        serde_json::to_string_pretty(&raw_after).unwrap(),
    )
    .unwrap();

    let backend_reloaded = make_backend(
        tmp.path(),
        Arc::clone(&inner) as Arc<dyn PlatformBackend>,
        Arc::clone(&sysfs),
    );
    backend_reloaded.activate_hardware();

    assert!(!backend_reloaded.set_temp_profile("p1-14-bad-start"));
    assert_eq!(
        sysfs
            .get_file(bat.join("charge_control_start_threshold"))
            .unwrap(),
        "40"
    );
    assert_eq!(
        sysfs
            .get_file(bat.join("charge_control_end_threshold"))
            .unwrap(),
        "80"
    );

    assert!(!backend_reloaded.set_temp_profile("p1-14-bad-end"));
    assert_eq!(
        sysfs
            .get_file(bat.join("charge_control_start_threshold"))
            .unwrap(),
        "40"
    );
    assert_eq!(
        sysfs
            .get_file(bat.join("charge_control_end_threshold"))
            .unwrap(),
        "80"
    );
}

#[test]
fn p1_15_type_c_power_priority_persists_to_settings_and_rehydrates_on_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_battery_sysfs(tmp.path(), &sysfs, "40", "80");

    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    let ext = Arc::new(MockEcExtState {
        prio: Mutex::new(TypeCPowerPriority::Charging),
        reapplied: Mutex::new(Vec::new()),
    });
    let platform = Arc::new(EcExtPlatform {
        inner: Arc::clone(&inner),
        ext: Arc::clone(&ext),
    });

    let backend1 = make_backend(
        tmp.path(),
        Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        Arc::clone(&sysfs),
    );
    backend1.activate_hardware();
    assert!(backend1.set_type_c_power_priority("performance"));

    // Verify settings.json persisted `type_c_power_priority = "performance"`.
    let raw = std::fs::read_to_string(tmp.path().join("settings.json")).unwrap();
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        json["type_c_power_priority"].as_str(),
        Some("performance"),
        "expected type_c_power_priority to be persisted in settings.json: {json}"
    );

    // Simulate a reboot/restart: EC resets to default `Charging`, and a brand-new backend
    // starts with cold RAM (`desired_type_c_priority = None`).
    *ext.prio.lock().unwrap() = TypeCPowerPriority::Charging;
    let backend2 = make_backend(
        tmp.path(),
        Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs,
    );
    backend2.activate_hardware();
    backend2.on_system_resume();

    // `reapply_volatile_ec_state_best_effort` (called via on_system_resume / WMI 0x00AB) must
    // fall back to persisted `settings.extra["type_c_power_priority"]`.
    assert_eq!(
        ext.reapplied.lock().unwrap().last().copied().flatten(),
        Some(TypeCPowerPriority::Performance),
        "expected restarted backend to hydrate and reapply persisted type_c_power_priority"
    );
}
