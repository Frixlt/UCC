// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-4 deterministic integration tests covering remaining uncovered patch lines in:
//! - `crates/uccd/src/backend/charging.rs`
//! - `crates/uccd/src/backend/dbus_impl.rs`
//!
//! Uses only in-memory mocks (`MockSysfs`, `MockPlatformBackend`, `MockLightingTransport`,
//! `MockClock`, hook/fault-injecting wrappers, and `TempDir`) with zero real host I/O.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use ucc_config::{default_office_profile, ConfigManager};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, LeaseScope, LeaseSpec, PrivilegeLevel, CONTRACT_VERSION,
};
use ucc_daemon_core::HardwareDomain;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ---------------------------------------------------------------------------
// Shared Fixtures & Hook/Fault Wrappers
// ---------------------------------------------------------------------------

fn default_uniwill_caps() -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 3,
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
        tmp.join("sys/class/power_supply/BAT0/charge_type"),
        "Standard",
    );
    sysfs.set_file(
        tmp.join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
        "10",
    );
    sysfs.set_file(
        tmp.join("sys/class/backlight/intel_backlight/max_brightness"),
        "100",
    );
    sysfs.set_file(
        tmp.join("sys/class/backlight/intel_backlight/brightness"),
        "60",
    );
    sysfs.set_file(tmp.join("sys/devices/platform/uniwill/fn_lock"), "0");
}

fn seed_platform_defaults(platform: &MockPlatformBackend) {
    platform.set_fan_temp(0, 55);
    platform.set_fan_temp(1, 50);
    platform.set_fan_temp(2, 48);
    platform.set_fan_speed(0, 40);
    platform.set_fan_speed(1, 35);
    platform.set_fan_speed(2, 30);
    platform.set_fan_rpm(0, 2200);
    platform.set_fan_rpm(1, 2100);
    platform.set_fan_rpm(2, 2000);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 120));
    platform.set_tdp_limits(2, (25, 140));
    platform.set_tdp(0, 45).unwrap();
    platform.set_tdp(1, 65).unwrap();
    platform.set_tdp(2, 85).unwrap();
    platform.set_perf_profile(2).unwrap();
    platform.set_tcc_offset(10).unwrap();
    platform.set_mock_charge_thresholds(40, 80);
}

fn build_lighting() -> Arc<MockLightingTransport> {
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
    lighting
}

fn build_backend_with(
    tmp: &Path,
    platform: Arc<dyn PlatformBackend>,
    sysfs: Arc<dyn Sysfs>,
    lighting: Arc<MockLightingTransport>,
) -> Arc<LiveUccdBackend> {
    Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave4 Test Laptop".into(),
        platform,
        sysfs,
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
        lid_policy: LidPolicyConfig {
            ignore_lid_on_ac: true,
            ac_unplug_debounce: Duration::from_secs(3),
        },
    }))
}

fn build_backend_with_clock(
    tmp: &Path,
    platform: Arc<dyn PlatformBackend>,
    sysfs: Arc<dyn Sysfs>,
    lighting: Arc<MockLightingTransport>,
    clock: Arc<MockClock>,
) -> Arc<LiveUccdBackend> {
    Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "Wave4 Clock Laptop".into(),
            platform,
            sysfs,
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
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        })
        .with_clock(clock),
    )
}

fn build_standard_backend(
    tmp: &Path,
) -> (
    Arc<LiveUccdBackend>,
    Arc<MockPlatformBackend>,
    Arc<MockSysfs>,
    Arc<MockLightingTransport>,
) {
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp, &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let lighting = build_lighting();
    let backend = build_backend_with(tmp, platform.clone(), sysfs.clone(), lighting.clone());
    (backend, platform, sysfs, lighting)
}

fn exec_core_cmd_with_opts(
    backend: &LiveUccdBackend,
    cmd: CoreCommand,
    caller: &str,
    deadline_ms: Option<u64>,
    lease: Option<LeaseSpec>,
) -> ExecuteActionResponseDto {
    let req = ActionRequest {
        id: ActionId::new(cmd.action_id_str()),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms,
        payload: ActionPayload::Core(cmd),
        lease,
    };
    let raw = backend.execute_action_json(
        &serde_json::to_string(&req).unwrap(),
        caller,
        Some(1000),
        PrivilegeLevel::ManageHardware,
        false,
    );
    serde_json::from_str(&raw).expect("valid ExecuteActionResponseDto JSON")
}

fn exec_core_cmd(
    backend: &LiveUccdBackend,
    cmd: CoreCommand,
    caller: &str,
) -> ExecuteActionResponseDto {
    exec_core_cmd_with_opts(backend, cmd, caller, None, None)
}

type WriteHookFn = Box<dyn Fn(&str) -> Option<io::Error> + Send + Sync>;
type SharedWriteHookFn = Arc<dyn Fn(&str) -> Option<io::Error> + Send + Sync>;

struct HookSysfs {
    inner: Arc<MockSysfs>,
    fail_reads: Mutex<HashSet<PathBuf>>,
    on_write: Mutex<HashMap<PathBuf, SharedWriteHookFn>>,
}

impl HookSysfs {
    fn new(inner: Arc<MockSysfs>) -> Self {
        Self {
            inner,
            fail_reads: Mutex::new(HashSet::new()),
            on_write: Mutex::new(HashMap::new()),
        }
    }

    fn set_fail_read(&self, path: PathBuf, fail: bool) {
        let mut guard = self.fail_reads.lock().unwrap();
        if fail {
            guard.insert(path);
        } else {
            guard.remove(&path);
        }
    }

    fn set_write_hook(&self, path: PathBuf, hook: Option<WriteHookFn>) {
        let mut guard = self.on_write.lock().unwrap();
        if let Some(h) = hook {
            guard.insert(path, Arc::from(h));
        } else {
            guard.remove(&path);
        }
    }
}

impl Sysfs for HookSysfs {
    fn read(&self, path: &Path) -> io::Result<String> {
        if self.fail_reads.lock().unwrap().contains(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected sysfs read failure",
            ));
        }
        self.inner.read(path)
    }

    fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        let hook = self.on_write.lock().unwrap().get(path).cloned();
        let err = hook.and_then(|h| h(value));
        if let Some(e) = err {
            return Err(e);
        }
        self.inner.write(path, value)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }
}

type UnitHook = Mutex<Option<Box<dyn Fn() + Send + Sync>>>;
type SetWebcamHook = Mutex<Option<Box<dyn Fn(bool) -> Result<(), PlatformError> + Send + Sync>>>;

struct HookPlatformBackend {
    inner: Arc<MockPlatformBackend>,
    available: AtomicBool,
    charging_profiles_avail: Mutex<Vec<String>>,
    charging_profile_cur: Mutex<String>,
    fail_read_charging_profile: AtomicBool,
    fail_set_charging_profile: AtomicBool,
    fail_set_tdp: AtomicBool,
    on_charging_profiles_available: UnitHook,
    on_read_webcam: UnitHook,
    on_set_webcam: SetWebcamHook,
    on_set_charging_profile: UnitHook,
    on_set_mode_enable: UnitHook,
    on_set_perf_profile: UnitHook,
}

impl HookPlatformBackend {
    fn new(inner: Arc<MockPlatformBackend>) -> Self {
        Self {
            inner,
            available: AtomicBool::new(true),
            charging_profiles_avail: Mutex::new(vec![
                "high_capacity".to_string(),
                "stationary".to_string(),
            ]),
            charging_profile_cur: Mutex::new("high_capacity".to_string()),
            fail_read_charging_profile: AtomicBool::new(false),
            fail_set_charging_profile: AtomicBool::new(false),
            fail_set_tdp: AtomicBool::new(false),
            on_charging_profiles_available: Mutex::new(None),
            on_read_webcam: Mutex::new(None),
            on_set_webcam: Mutex::new(None),
            on_set_charging_profile: Mutex::new(None),
            on_set_mode_enable: Mutex::new(None),
            on_set_perf_profile: Mutex::new(None),
        }
    }
}

impl PlatformBackend for HookPlatformBackend {
    fn kind(&self) -> PlatformBackendKind {
        self.inner.capabilities().backend
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst) && self.inner.is_available()
    }
    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
        self.inner.read_fan_temp(fan_idx)
    }
    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
        self.inner.read_fan_speed_percent(fan_idx)
    }
    fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, PlatformError> {
        self.inner.read_fan_rpm(fan_idx)
    }
    fn set_fan_speed_percent(&self, fan_idx: usize, speed: u8) -> Result<(), PlatformError> {
        self.inner.set_fan_speed_percent(fan_idx, speed)
    }
    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.inner.set_fans_auto()
    }
    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fan_boost(enabled)
    }
    fn read_tdp(&self, idx: usize) -> Result<i32, PlatformError> {
        self.inner.read_tdp(idx)
    }
    fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(idx)
    }
    fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), PlatformError> {
        if self.fail_set_tdp.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "set_tdp",
                source: io::Error::other("injected set_tdp failure"),
            });
        }
        self.inner.set_tdp(idx, watts)
    }
    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        self.inner.read_perf_profile()
    }
    fn set_perf_profile(&self, idx: i32) -> Result<(), PlatformError> {
        if let Some(h) = self.on_set_perf_profile.lock().unwrap().take() {
            h();
        }
        if self.fail_set_tdp.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "set_perf_profile",
                source: io::Error::other("injected set_perf_profile failure"),
            });
        }
        self.inner.set_perf_profile(idx)
    }
    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        if let Some(h) = self.on_set_mode_enable.lock().unwrap().take() {
            h();
        }
        self.inner.set_mode_enable(enable)
    }
    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.inner.set_mode(mode)
    }
    fn read_webcam(&self) -> Result<bool, PlatformError> {
        if let Some(h) = self.on_read_webcam.lock().unwrap().take() {
            h();
        }
        self.inner.read_webcam()
    }
    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        if let Some(ref h) = *self.on_set_webcam.lock().unwrap() {
            return h(enabled);
        }
        self.inner.set_webcam(enabled)
    }
    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_fn_lock()
    }
    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fn_lock(enabled)
    }
    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        self.inner.read_tcc_offset()
    }
    fn set_tcc_offset(&self, offset: u8) -> Result<(), PlatformError> {
        if self.fail_set_tdp.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "set_tcc_offset",
                source: io::Error::other("injected set_tcc_offset failure"),
            });
        }
        self.inner.set_tcc_offset(offset)
    }
    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        self.inner.read_charge_thresholds()
    }
    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        self.inner.set_charge_thresholds(start, end)
    }
    fn charging_profiles_available(&self) -> Vec<String> {
        if let Some(h) = self.on_charging_profiles_available.lock().unwrap().take() {
            h();
        }
        self.charging_profiles_avail.lock().unwrap().clone()
    }
    fn read_charging_profile(&self) -> Result<String, PlatformError> {
        if self.fail_read_charging_profile.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "read_charging_profile",
                source: io::Error::other("injected read_charging_profile failure"),
            });
        }
        Ok(self.charging_profile_cur.lock().unwrap().clone())
    }
    fn set_charging_profile(&self, profile: &str) -> Result<(), PlatformError> {
        if let Some(h) = self.on_set_charging_profile.lock().unwrap().take() {
            h();
        }
        if self.fail_set_charging_profile.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "set_charging_profile",
                source: io::Error::other("injected set_charging_profile failure"),
            });
        }
        *self.charging_profile_cur.lock().unwrap() = profile.to_string();
        Ok(())
    }
    fn read_pmsc_mode(&self) -> Result<&'static str, PlatformError> {
        self.inner.read_pmsc_mode()
    }
}

// ===========================================================================
// PART A: charging.rs Wave-4 Coverage
// ===========================================================================

#[test]
fn charging_rollback_ec_poisoned_platform_profile_missing_end_and_start_ge_end() {
    // 1. Platform charging profile write succeeds, subsequent charging_prio sysfs write fails
    //    AND poisons EC -> restore_charging_rollback hits L371-374 (profile_path.is_none && is_ec_poisoned).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let prio_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_priority");
        raw_sysfs.set_file(
            prio_dir.join("charging_prios_available"),
            "charge_battery performance",
        );
        raw_sysfs.set_file(prio_dir.join("charging_prio"), "charge_battery");
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        hook_sysfs.set_write_hook(
            prio_dir.join("charging_prio"),
            Some(Box::new(move |_| {
                b_clone
                    .facade()
                    .arbiter()
                    .mark_domain_poisoned(HardwareDomain::Ec);
                Some(io::Error::other("injected prio write fail + EC poison"))
            })),
        );

        let mut prof = default_office_profile();
        prof.id = "custom_prof_rb_ec_poison".into();
        prof.name = "Custom RB EC Poison".into();
        prof.charging.charging_profile = Some("stationary".into());
        prof.charging.charging_priority = Some("performance".into());
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
        assert!(!backend.set_active_profile(&prof.id));
        assert_eq!(
            backend.facade().state_store().snapshot().transition_status,
            ucc_daemon_core::TransitionStatus::PartialDegraded
        );
    }

    // 2. Battery directory lacks charge_control_end_threshold -> !has_end clears rb.end_op_seq (L565).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        sysfs.set_file(
            tmp.path().join("sys/class/power_supply/BAT0/type"),
            "Battery",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
            "40",
        );
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(tmp.path(), platform, sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let mut prof = default_office_profile();
        prof.id = "custom_no_end_node".into();
        prof.name = "No End Node".into();
        prof.charging.start_threshold = Some(50);
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
        assert!(backend.set_active_profile(&prof.id));
        assert_eq!(
            sysfs
                .read(
                    &tmp.path()
                        .join("sys/class/power_supply/BAT0/charge_control_start_threshold")
                )
                .unwrap(),
            "50"
        );
    }

    // 3. Global settings has charge_start_threshold=75 and profile sets end=70 (start >= end)
    //    -> hits L649 (rb.start_op_seq = None).
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, sysfs, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        assert!(backend.set_charge_start_threshold(75));

        let mut prof = default_office_profile();
        prof.id = "custom_end_below_cfg_start".into();
        prof.name = "End Below Cfg Start".into();
        prof.charging.start_threshold = None;
        prof.charging.end_threshold = Some(70);
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
        assert!(
            !backend.set_active_profile(&prof.id),
            "profile explicit end=70 must be rejected when global start=75 (start >= end)"
        );
        assert_eq!(
            sysfs
                .read(
                    &tmp.path()
                        .join("sys/class/power_supply/BAT0/charge_control_end_threshold")
                )
                .unwrap()
                .trim(),
            "80"
        );
        assert_eq!(
            sysfs
                .read(
                    &tmp.path()
                        .join("sys/class/power_supply/BAT0/charge_control_start_threshold")
                )
                .unwrap()
                .trim(),
            "75"
        );
        let active: serde_json::Value =
            serde_json::from_str(&backend.get_active_profile_json()).unwrap();
        assert_ne!(active["id"], prof.id);
    }
}

#[test]
fn charging_sysfs_profile_write_fail_platform_ec_poisoned_and_unavailable_cfg() {
    // 1. Sysfs charging_profile write fails -> L756-760 returns Err(Box::new(rb)).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let prof_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
        raw_sysfs.set_file(
            prof_dir.join("charging_profiles_available"),
            "high_capacity stationary",
        );
        raw_sysfs.set_file(prof_dir.join("charging_profile"), "high_capacity");
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        hook_sysfs.set_write_hook(
            prof_dir.join("charging_profile"),
            Some(Box::new(|_| {
                Some(io::Error::other("injected sysfs charging_profile failure"))
            })),
        );

        let mut prof = default_office_profile();
        prof.id = "custom_sysfs_prof_fail".into();
        prof.name = "Sysfs Prof Fail".into();
        prof.charging.charging_profile = Some("stationary".into());
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
        assert!(!backend.set_active_profile(&prof.id));
    }

    // 2. Platform charging profile with EC poisoned during end_threshold write:
    //    Case A: explicit_prof == true -> L772-773 Err(Box::new(rb)).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
            Some(Box::new(move |_| {
                b_clone
                    .facade()
                    .arbiter()
                    .mark_domain_poisoned(HardwareDomain::Ec);
                None
            })),
        );

        let mut prof = default_office_profile();
        prof.id = "custom_explicit_prof_ec_poison".into();
        prof.name = "Explicit Prof EC Poison".into();
        prof.charging.end_threshold = Some(75);
        prof.charging.charging_profile = Some("stationary".into());
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
        assert!(!backend.set_active_profile(&prof.id));
    }

    // 3. Platform charging profile with EC poisoned during end_threshold write:
    //    Case B: explicit_prof == false (from global settings) -> L775 skips without failing charging.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();
        assert!(backend.set_charging_profile("stationary"));

        let b_clone = Arc::clone(&backend);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
            Some(Box::new(move |_| {
                b_clone
                    .facade()
                    .arbiter()
                    .mark_domain_poisoned(HardwareDomain::Ec);
                None
            })),
        );

        let mut prof = default_office_profile();
        prof.id = "custom_cfg_prof_ec_poison".into();
        prof.name = "Cfg Prof EC Poison".into();
        prof.charging.end_threshold = Some(75);
        prof.charging.charging_profile = None;
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
        assert!(!backend.set_active_profile(&prof.id));
        assert_eq!(
            backend.facade().arbiter().domain_health(HardwareDomain::Ec),
            ucc_daemon_core::HardwareHealth::Poisoned
        );
        let active: serde_json::Value =
            serde_json::from_str(&backend.get_active_profile_json()).unwrap();
        assert_ne!(active["id"], prof.id);
    }

    // 4. Platform charging profile unavailable in global settings (explicit_prof == false) -> L823-824.
    {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = ucc_config::create_default_settings();
        settings.charging_profile = Some("legacy_unavailable_mode".into());
        cfg_mgr.save(&settings).unwrap();

        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p, sysfs, build_lighting());
        backend.activate_hardware();

        assert!(backend.set_active_profile(ucc_config::PROFILE_ID_OFFICE));
    }
}

#[test]
fn charging_snapshot_platform_baseline_and_dbus_direct_charging_edges() {
    // 1. Platform charging_profiles_available hook poisons EC -> snapshot_platform_charging_profile_baseline
    //    hits charging.rs L965 AND dbus_impl.rs L1934 (prev_hw is None -> returns false).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        *hook_p.on_charging_profiles_available.lock().unwrap() = Some(Box::new(move || {
            b_clone
                .facade()
                .arbiter()
                .mark_domain_poisoned(HardwareDomain::Ec);
        }));
        assert!(!backend.set_charging_profile("stationary"));
    }

    // 2. Platform set_charging_profile when suspending (dbus_impl.rs L1925),
    //    set_charging_priority when sysfs priority paths missing (dbus_impl.rs L1998),
    //    set_charge_end_threshold when sysfs end_threshold is unreadable (dbus_impl.rs L2152).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        // Missing sysfs charging_priority paths -> false (L1998).
        assert!(!backend.set_charging_priority("performance"));

        // Unreadable charge_control_end_threshold -> false (L2152).
        hook_sysfs.set_fail_read(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
            true,
        );
        assert!(!backend.set_charge_end_threshold(85));
        hook_sysfs.set_fail_read(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
            false,
        );

        // Suspending -> platform set_charging_profile PreLock gate returns false (L1925).
        backend.mark_suspending_immediate();
        assert!(!backend.set_charging_profile("stationary"));
    }
}

#[test]
fn charging_apply_for_profile_rollback_and_unmanaged_baseline_restore() {
    // 1. apply_charging_settings_for_profile hits L1704-1706 (Err(rb) -> restore_charging_rollback)
    //    during activate_hardware when a persisted charging write fails.
    {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = ucc_config::create_default_settings();
        settings.charge_start_threshold = Some(50);
        settings.charge_end_threshold = Some(85);
        cfg_mgr.save(&settings).unwrap();

        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
            Some(Box::new(|val| {
                if val == "50" {
                    Some(io::Error::other("injected start write fail on startup"))
                } else {
                    None
                }
            })),
        );
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(tmp.path(), platform, hook_sysfs, build_lighting());
        backend.activate_hardware();
        assert!(backend.was_hardware_activated());
    }

    // 2. Unmanaged charging baseline restore (L1069, L1076-1081):
    //    Profile A manages start=60 & end=80; Profile B does NOT manage thresholds.
    //    While Profile A is paused on a hook, Profile B supersedes it -> A's rollback
    //    restores unmanaged start/end baseline.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs.clone()));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let mut prof_a = default_office_profile();
        prof_a.id = "custom_chg_a".into();
        prof_a.name = "Chg A".into();
        prof_a.charging.start_threshold = Some(60);
        prof_a.charging.end_threshold = Some(80);
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof_a).unwrap()));

        let mut prof_b = default_office_profile();
        prof_b.id = "custom_chg_b".into();
        prof_b.name = "Chg B".into();
        prof_b.charging.start_threshold = None;
        prof_b.charging.end_threshold = None;
        prof_b.display.brightness = 75;
        assert!(backend.save_custom_profile(&serde_json::to_string(&prof_b).unwrap()));

        assert!(backend.set_active_profile(&prof_b.id));

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);

        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
            Some(Box::new(move |val| {
                if val == "60" && !fired_c.swap(true, Ordering::SeqCst) {
                    entered_c.wait();
                    release_c.wait();
                }
                None
            })),
        );

        let t2_entered_p2 = Arc::new(AtomicBool::new(false));
        let t2_entered_p2_c = Arc::clone(&t2_entered_p2);
        let armed_for_t2 = Arc::new(AtomicBool::new(false));
        let armed_for_t2_c = Arc::clone(&armed_for_t2);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/brightness"),
            Some(Box::new(move |_| {
                if armed_for_t2_c.load(Ordering::SeqCst) {
                    t2_entered_p2_c.store(true, Ordering::SeqCst);
                }
                None
            })),
        );
        let b1 = Arc::clone(&backend);
        let id_a = prof_a.id.clone();
        let t1 = std::thread::spawn(move || b1.set_active_profile(&id_a));

        entered.wait();
        armed_for_t2.store(true, Ordering::SeqCst);
        let b2 = Arc::clone(&backend);
        let id_b = prof_b.id.clone();
        let t2 = std::thread::spawn(move || b2.set_active_profile(&id_b));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !t2_entered_p2.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for superseding profile B to enter Phase 2 while profile A is paused"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let r2 = t2.join().unwrap();
        release.wait();

        let _r1 = t1.join().unwrap();
        assert!(
            fired.load(Ordering::SeqCst),
            "write hook must have paused profile A so profile B could supersede it"
        );
        assert!(
            r2,
            "superseding profile B set_active_profile call must succeed"
        );
        let final_profile: Value =
            serde_json::from_str(&backend.get_active_profile_json()).unwrap();
        let final_id = final_profile["id"].as_str().unwrap();
        let cur_start = hook_sysfs
            .read(
                &tmp.path()
                    .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
            )
            .unwrap();
        let cur_end = hook_sysfs
            .read(
                &tmp.path()
                    .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
            )
            .unwrap();
        assert_eq!(final_id, prof_b.id);
        assert_eq!((cur_start.as_str(), cur_end.as_str()), ("40", "80"));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn charging_direct_u8_write_fail_settings_fail_and_journal_block_under_lock() {
    // 1. write_charging_u8_checked fails -> L1477-1482 restores prev_hw.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs.clone()));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let start_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_start_threshold");
        hook_sysfs.set_write_hook(
            start_path.clone(),
            Some(Box::new(|val| {
                if val == "55" {
                    Some(io::Error::other("injected u8 write failure"))
                } else {
                    None
                }
            })),
        );
        assert!(!backend.set_charge_start_threshold(55));
        assert_eq!(raw_sysfs.read(&start_path).unwrap().trim(), "40");
    }

    // 2. Settings persistence fails after sysfs write succeeds -> L1536-1538 restores prev_hw.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, sysfs, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        let settings_path = tmp.path().join("settings.json");
        let _ = std::fs::remove_file(&settings_path);
        std::fs::create_dir(&settings_path).unwrap();

        assert!(!backend.set_charge_start_threshold(55));
        assert_eq!(
            sysfs
                .read(
                    &tmp.path()
                        .join("sys/class/power_supply/BAT0/charge_control_start_threshold")
                )
                .unwrap()
                .trim(),
            "40"
        );
        std::fs::remove_dir(&settings_path).unwrap();
    }

    // 3. Journal becomes blocked while waiting on hw_reconcile_lock -> L1456-1463.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let b_hook = Arc::clone(&backend);

        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
            Some(Box::new(move |_| {
                if !fired_c.swap(true, Ordering::SeqCst) {
                    entered_c.wait();
                    release_c.wait();
                    b_hook.facade().mark_journal_durability_unknown();
                }
                None
            })),
        );

        let b1 = Arc::clone(&backend);
        let t1 = std::thread::spawn(move || b1.set_nvidia_power_offset(15));
        entered.wait();

        let b2 = Arc::clone(&backend);
        let t2_ready = Arc::new(Barrier::new(2));
        let t2_ready_c = Arc::clone(&t2_ready);
        let t2_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let t2_tid_c = Arc::clone(&t2_tid);
        let t2 = std::thread::spawn(move || {
            t2_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            t2_ready_c.wait();
            b2.set_charge_start_threshold(50)
        });
        t2_ready.wait();
        wait_tid_blocked(&t2_tid);
        release.wait();

        let _ = t1.join().unwrap();
        assert!(!t2.join().unwrap());
    }
}

#[cfg(target_os = "linux")]
fn wait_tid_blocked(tid: &std::sync::atomic::AtomicI32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let raw_tid = loop {
        let v = tid.load(Ordering::Acquire);
        if v > 0 {
            break v;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for thread tid"
        );
        std::thread::yield_now();
    };
    let stat_path = format!("/proc/self/task/{raw_tid}/stat");
    while std::time::Instant::now() < deadline {
        match std::fs::read_to_string(&stat_path) {
            Ok(stat) => {
                if let Some(rparen) = stat.rfind(") ") {
                    if let Some(&state_byte) = stat.as_bytes().get(rparen + 2) {
                        if state_byte == b'S' || state_byte == b'D' {
                            return;
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                panic!(
                    "thread {raw_tid} exited before entering blocked state ({stat_path}: {err})"
                );
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(20));
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!(
        "timed out after 2s waiting for thread {raw_tid} to enter blocked state (S/D) in {stat_path}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn charging_direct_token_write_fail_journal_block_and_reconcile_suspending() {
    // 1. write_charging_token_checked fails -> L1608-1610 restores prev_hw.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs.clone()));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let ct_path = tmp.path().join("sys/class/power_supply/BAT0/charge_type");
        hook_sysfs.set_write_hook(
            ct_path.clone(),
            Some(Box::new(|val| {
                if val == "Custom" {
                    Some(io::Error::other("injected charge_type write failure"))
                } else {
                    None
                }
            })),
        );
        assert!(!backend.set_charge_type("Custom"));
        assert_eq!(raw_sysfs.read(&ct_path).unwrap().trim(), "Standard");
    }

    // 2. Journal becomes blocked while waiting on hw_reconcile_lock -> L1587-1594.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let b_hook = Arc::clone(&backend);

        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
            Some(Box::new(move |_| {
                if !fired_c.swap(true, Ordering::SeqCst) {
                    entered_c.wait();
                    release_c.wait();
                    b_hook.facade().mark_journal_durability_unknown();
                }
                None
            })),
        );

        let b1 = Arc::clone(&backend);
        let t1 = std::thread::spawn(move || b1.set_nvidia_power_offset(15));
        entered.wait();

        let b2 = Arc::clone(&backend);
        let t2_ready = Arc::new(Barrier::new(2));
        let t2_ready_c = Arc::clone(&t2_ready);
        let t2_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let t2_tid_c = Arc::clone(&t2_tid);
        let t2 = std::thread::spawn(move || {
            t2_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            t2_ready_c.wait();
            b2.set_charge_type("Custom")
        });
        t2_ready.wait();
        wait_tid_blocked(&t2_tid);
        release.wait();

        let _ = t1.join().unwrap();
        assert!(!t2.join().unwrap());
    }

    // 3. Settings save fails + concurrent supersede -> L1672-1674 + L1331-1332.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let settings_path = tmp.path().join("settings.json");
        let _ = std::fs::remove_file(&settings_path);
        std::fs::create_dir(&settings_path).unwrap();

        let ct_path = tmp.path().join("sys/class/power_supply/BAT0/charge_type");
        let b_clone = Arc::clone(&backend);
        let writes = Arc::new(AtomicUsize::new(0));
        let writes_c = Arc::clone(&writes);
        let sup_handle: Arc<Mutex<Option<std::thread::JoinHandle<bool>>>> =
            Arc::new(Mutex::new(None));
        let sup_handle_c = Arc::clone(&sup_handle);
        hook_sysfs.set_write_hook(
            ct_path,
            Some(Box::new(move |_| {
                let n = writes_c.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    let b_sup = Arc::clone(&b_clone);
                    let sup_ready = Arc::new(Barrier::new(2));
                    let sup_ready_c = Arc::clone(&sup_ready);
                    let sup_tid = Arc::new(AtomicI32::new(0));
                    let sup_tid_c = Arc::clone(&sup_tid);
                    let handle = std::thread::spawn(move || {
                        sup_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::SeqCst);
                        sup_ready_c.wait();
                        b_sup.set_charge_type("Fast")
                    });
                    sup_ready.wait();
                    wait_tid_blocked(&sup_tid);
                    b_clone.mark_suspending_immediate();
                    *sup_handle_c.lock().unwrap() = Some(handle);
                }
                None
            })),
        );

        assert!(!backend.set_charge_type("Custom"));
        if let Some(h) = sup_handle.lock().unwrap().take() {
            let _ = h.join().unwrap();
        }
        std::fs::remove_dir(&settings_path).unwrap();
    }
}

#[test]
#[cfg(target_os = "linux")]
fn charging_platform_profile_journal_block_under_lock_and_reconcile_ec_poisoned() {
    // 1. Journal becomes blocked while waiting on hw_reconcile_lock -> L1789-1797.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let b_hook = Arc::clone(&backend);

        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
            Some(Box::new(move |_| {
                if !fired_c.swap(true, Ordering::SeqCst) {
                    entered_c.wait();
                    release_c.wait();
                    b_hook.facade().mark_journal_durability_unknown();
                }
                None
            })),
        );

        let b1 = Arc::clone(&backend);
        let t1 = std::thread::spawn(move || b1.set_nvidia_power_offset(15));
        entered.wait();

        let b2 = Arc::clone(&backend);
        let t2_ready = Arc::new(Barrier::new(2));
        let t2_ready_c = Arc::clone(&t2_ready);
        let t2_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let t2_tid_c = Arc::clone(&t2_tid);
        let t2 = std::thread::spawn(move || {
            t2_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            t2_ready_c.wait();
            b2.set_charging_profile("stationary")
        });
        t2_ready.wait();
        wait_tid_blocked(&t2_tid);
        release.wait();

        let _ = t1.join().unwrap();
        assert!(!t2.join().unwrap());
    }

    // 2. reconcile_platform_charging_profile exits early when EC is poisoned -> L1713-1715.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_charging_profile.lock().unwrap() = Some(Box::new(move || {
            b_clone
                .facade()
                .arbiter()
                .mark_domain_poisoned(HardwareDomain::Ec);
        }));
        hook_p
            .fail_set_charging_profile
            .store(true, Ordering::SeqCst);
        assert!(!backend.set_charging_profile("stationary"));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn charging_pair_under_lock_gate_and_both_superseded_degraded_rollback() {
    // 1. Journal becomes blocked while waiting on hw_reconcile_lock -> L1970-1973.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let b_hook = Arc::clone(&backend);

        *hook_p.on_set_mode_enable.lock().unwrap() = Some(Box::new(move || {
            entered_c.wait();
            release_c.wait();
            b_hook.facade().mark_journal_durability_unknown();
        }));

        let b1 = Arc::clone(&backend);
        let t1 =
            std::thread::spawn(move || b1.set_mode_button_action("cycle_profiles".to_string()));
        entered.wait();

        let b2 = Arc::clone(&backend);
        let t2_ready = Arc::new(Barrier::new(2));
        let t2_ready_c = Arc::clone(&t2_ready);
        let t2_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let t2_tid_c = Arc::clone(&t2_tid);
        let t2 = std::thread::spawn(move || {
            t2_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            t2_ready_c.wait();
            exec_core_cmd(
                &b2,
                CoreCommand::SetChargeThresholds {
                    start_percent: 30,
                    end_percent: 70,
                },
                ":1.40",
            )
        });
        t2_ready.wait();
        wait_tid_blocked(&t2_tid);
        release.wait();

        let _ = t1.join().unwrap();
        let resp = t2.join().unwrap();
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "expected HardwareUnavailable or OutcomeUnknown under lock, got {:?}",
            resp.outcome
        );
    }

    // 2. Degraded rollback when BOTH start_seq and end_seq are superseded -> L2253-2257.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let start_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_start_threshold");
        let end_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_end_threshold");

        let b_sup = Arc::clone(&backend);
        let spawned = Arc::new(AtomicBool::new(false));
        let spawned_c = Arc::clone(&spawned);
        let sup_handles: Arc<Mutex<Vec<std::thread::JoinHandle<bool>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let sup_handles_c = Arc::clone(&sup_handles);

        hook_sysfs.set_write_hook(
            end_path,
            Some(Box::new(move |val| {
                if val == "70" {
                    if !spawned_c.swap(true, Ordering::SeqCst) {
                        let b_s = Arc::clone(&b_sup);
                        let b_e = Arc::clone(&b_sup);
                        let sup_ready = Arc::new(Barrier::new(3));
                        let r1 = Arc::clone(&sup_ready);
                        let r2 = Arc::clone(&sup_ready);
                        let tid1 = Arc::new(AtomicI32::new(0));
                        let tid1_c = Arc::clone(&tid1);
                        let tid2 = Arc::new(AtomicI32::new(0));
                        let tid2_c = Arc::clone(&tid2);
                        let h1 = std::thread::spawn(move || {
                            tid1_c.store(nix::unistd::gettid().as_raw(), Ordering::SeqCst);
                            r1.wait();
                            b_s.set_charge_start_threshold(45)
                        });
                        let h2 = std::thread::spawn(move || {
                            tid2_c.store(nix::unistd::gettid().as_raw(), Ordering::SeqCst);
                            r2.wait();
                            b_e.set_charge_end_threshold(85)
                        });
                        sup_ready.wait();
                        wait_tid_blocked(&tid1);
                        wait_tid_blocked(&tid2);
                        sup_handles_c.lock().unwrap().push(h1);
                        sup_handles_c.lock().unwrap().push(h2);
                    }
                    Some(io::Error::other("injected end=70 failure"))
                } else {
                    None
                }
            })),
        );
        hook_sysfs.set_write_hook(
            start_path,
            Some(Box::new(|val| {
                if val == "40" {
                    Some(io::Error::other("injected rollback start=40 failure"))
                } else {
                    None
                }
            })),
        );

        let resp = exec_core_cmd(
            &backend,
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.41",
        );
        for h in sup_handles.lock().unwrap().drain(..) {
            let _ = h.join().unwrap();
        }
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::Rejected(err)
                    if err.code == ActionErrorCode::HardwareUnavailable
            ),
            "expected degraded rollback HardwareUnavailable error, got {:?}",
            resp.outcome
        );
    }
}

// ===========================================================================
// PART B: dbus_impl.rs Wave-4 Coverage
// ===========================================================================

#[test]
fn dbus_arbited_reentry_mismatch_pmsc_blocked_and_fan_data_ec_blocked() {
    // 1. Re-entrant run_arbited_write on a different, poisoned domain fails closed via
    //    that domain's health check without breaking or deadlocking the outer Ec write (W16-06).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::SysfsDevice);

        let b_reenter = Arc::clone(&backend);
        let nested_ok = Arc::new(AtomicBool::new(true));
        let nested_ok_c = Arc::clone(&nested_ok);
        *hook_p.on_read_webcam.lock().unwrap() = Some(Box::new(move || {
            let ok = b_reenter.set_display_brightness(50);
            nested_ok_c.store(ok, Ordering::SeqCst);
        }));

        assert!(backend.set_webcam(false));
        assert!(
            !nested_ok.load(Ordering::SeqCst),
            "cross-domain re-entrant arbited write on a poisoned inner domain must fail closed"
        );
    }

    // 2. EC poisoned:
    //    - get_fan_data_cpu/gpu1/gpu2 with empty latest_fan_rpms hits L507-508, L518, L558, L598.
    //    - get_cpu_power_values_json -> read_pmsc_mode_label hits L143.
    //    - set_active_profile / save_custom_profile / delete_custom_profile hit L1120, L1166, L1371.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        let mut prof = default_office_profile();
        prof.id = "custom_poison_target".into();
        prof.name = "Poison Target".into();
        let prof_json = serde_json::to_string(&prof).unwrap();
        assert!(backend.save_custom_profile(&prof_json));

        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);

        let f0 = backend.get_fan_data_cpu();
        let f1 = backend.get_fan_data_gpu1();
        let f2 = backend.get_fan_data_gpu2();
        let sample_data = |map: &HashMap<String, zbus::zvariant::OwnedValue>, key: &str| {
            map.get(key)
                .and_then(|v| v.try_clone().ok())
                .and_then(|v| HashMap::<String, zbus::zvariant::OwnedValue>::try_from(v).ok())
                .and_then(|inner| inner.get("data").and_then(|d| i32::try_from(d).ok()))
        };
        for (label, map) in [("cpu", &f0), ("gpu1", &f1), ("gpu2", &f2)] {
            assert!(
                sample_data(map, "temp").is_some_and(|t| t >= 0),
                "{label} cached fan temp should be non-negative when EC is poisoned"
            );
            assert!(
                sample_data(map, "speed").is_some_and(|s| s >= 0),
                "{label} cached fan speed should be non-negative when EC is poisoned"
            );
            if map.contains_key("realRpm") {
                assert!(
                    sample_data(map, "realRpm").is_some_and(|r| r >= 0),
                    "{label} cached fan realRpm should be non-negative"
                );
            }
        }

        // read_pmsc_mode_label returns None when EC poisoned (L143).
        let cpu_pwr_json = backend.get_cpu_power_values_json();
        let cpu_pwr: Value = serde_json::from_str(&cpu_pwr_json).unwrap();
        assert!(cpu_pwr.get("pmscMode").is_none() || cpu_pwr["pmscMode"].is_null());

        // run_arbited_write returns None on poisoned EC domain (L1120, L1166, L1371).
        assert!(!backend.set_active_profile(ucc_config::PROFILE_ID_OFFICE));
        assert!(!backend.save_custom_profile(&prof_json));
        assert!(!backend.delete_custom_profile(&prof.id));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn dbus_webcam_brightness_lightbar_wc_under_lock_gates_and_rollback_errors() {
    // 1. Webcam UnderHwLock gate after read_webcam (L643).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        *hook_p.on_read_webcam.lock().unwrap() = Some(Box::new(move || {
            b_clone.mark_suspending_immediate();
        }));
        assert!(!backend.set_webcam(false));
    }

    // 2. Webcam settings save fails AND rollback set_webcam also fails -> L665.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p.clone()));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let settings_path = tmp.path().join("settings.json");
        let _ = std::fs::remove_file(&settings_path);
        std::fs::create_dir(&settings_path).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let inner_c = Arc::clone(&inner_p);
        *hook_p.on_set_webcam.lock().unwrap() = Some(Box::new(move |enabled| {
            let n = calls_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                inner_c.set_webcam(enabled)
            } else {
                Err(PlatformError::Io {
                    context: "set_webcam",
                    source: io::Error::other("injected webcam rollback failure"),
                })
            }
        }));

        assert!(!backend.set_webcam(false));
        assert!(calls.load(Ordering::SeqCst) >= 2);
        std::fs::remove_dir(&settings_path).unwrap();
    }

    // 3. UnderHwLock gates on display brightness (L739), water cooler enable (L2523),
    //    plus PreLock / suspending gates on mode_button, sensor_data_collection,
    //    manual_power_mode, and lightbar triggers.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(
            tmp.path(),
            hook_p.clone(),
            hook_sysfs.clone(),
            build_lighting(),
        );
        backend.activate_hardware();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let b_hook = Arc::clone(&backend);

        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);
        hook_sysfs.set_write_hook(
            tmp.path()
                .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
            Some(Box::new(move |_| {
                if !fired_c.swap(true, Ordering::SeqCst) {
                    entered_c.wait();
                    release_c.wait();
                    b_hook.mark_suspending_immediate();
                }
                None
            })),
        );

        let b1 = Arc::clone(&backend);
        let t1 = std::thread::spawn(move || b1.set_nvidia_power_offset(15));
        entered.wait();

        let b_disp = Arc::clone(&backend);
        let b_wc = Arc::clone(&backend);
        let ready = Arc::new(Barrier::new(3));
        let r_disp = Arc::clone(&ready);
        let r_wc = Arc::clone(&ready);
        let tid_disp = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let tid_disp_c = Arc::clone(&tid_disp);
        let tid_wc = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let tid_wc_c = Arc::clone(&tid_wc);
        let t_disp = std::thread::spawn(move || {
            tid_disp_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            r_disp.wait();
            b_disp.set_display_brightness(45)
        });
        let t_wc = std::thread::spawn(move || {
            tid_wc_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            r_wc.wait();
            b_wc.enable_water_cooler(false)
        });
        ready.wait();
        wait_tid_blocked(&tid_disp);
        wait_tid_blocked(&tid_wc);
        release.wait();

        let _ = t1.join().unwrap();
        assert!(!t_disp.join().unwrap());
        assert!(!t_wc.join().unwrap());

        assert!(!backend.set_mode_button_action("cycle_profiles".to_string()));
        assert!(backend.set_sensor_data_collection_status(false).is_err());
        assert!(!backend.set_manual_power_mode("power_ac"));
        assert!(!backend.trigger_lightbar_animation(false));
        assert!(!backend.trigger_lightbar_notification(true));
    }
}

#[test]
fn dbus_fn_lock_platform_fallback_and_sysfs_rollback_write_failure() {
    // 1. get_fn_lock_status without sysfs fn_lock node -> falls back to platform.read_fn_lock (L2231-2238).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        inner_p.set_fn_lock(true).unwrap();
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        assert!(backend.get_fn_lock_status());

        backend.mark_suspending_immediate();
        assert!(!backend.get_fn_lock_status());

        hook_p.available.store(false, Ordering::SeqCst);
        assert!(!backend.get_fn_lock_status());
    }

    // 2. set_fn_lock_status via sysfs: write succeeds, settings save fails, rollback sysfs write ALSO fails -> L2284, L2290-2291.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let settings_path = tmp.path().join("settings.json");
        let _ = std::fs::remove_file(&settings_path);
        std::fs::create_dir(&settings_path).unwrap();

        let fn_path = tmp.path().join("sys/devices/platform/uniwill/fn_lock");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        hook_sysfs.set_write_hook(
            fn_path,
            Some(Box::new(move |_| {
                let n = calls_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    None
                } else {
                    Some(io::Error::other("injected fn_lock sysfs rollback failure"))
                }
            })),
        );

        let err = backend.set_fn_lock_status(true).unwrap_err();
        assert!(err.contains("Failed to persist Fn-Lock status"));
        assert!(calls.load(Ordering::SeqCst) >= 2);
        std::fs::remove_dir(&settings_path).unwrap();
    }
}

#[test]
fn dbus_state_map_and_batch_state_map_validation_failure_and_active_clear_edges() {
    // 1. set_state_map & set_batch_state_map:
    //    - Active power state hardware apply fails -> returns false (L1530, L1649).
    //    - Batch duplicate normalized keys ("power_ac" + "ac") -> returns false (L1616).
    //    - Batch clearing active state key -> hits L1677-1678.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let dup_batch = json!({
            "power_ac": ucc_config::PROFILE_ID_OFFICE,
            "ac": ucc_config::PROFILE_ID_QUIET,
        })
        .to_string();
        assert!(!backend.set_batch_state_map(&dup_batch));

        hook_p.fail_set_tdp.store(true, Ordering::SeqCst);
        assert!(!backend.set_state_map("power_ac", ucc_config::PROFILE_ID_OFFICE));
        let batch_active = json!({
            "power_ac": ucc_config::PROFILE_ID_OFFICE,
        })
        .to_string();
        assert!(!backend.set_batch_state_map(&batch_active));
        hook_p.fail_set_tdp.store(false, Ordering::SeqCst);

        let batch_clear_active = json!({
            "power_ac": "",
        })
        .to_string();
        assert!(backend.set_batch_state_map(&batch_clear_active));

        assert!(backend.set_state_map("power_ac", ""));
    }

    // 2. Non-active state_map update & unknown profile rejection.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        assert!(!backend.set_state_map("power_bat", "nonexistent_prof_id"));
        assert!(backend.set_state_map("power_bat", ucc_config::PROFILE_ID_QUIET));
        let batch_bad = json!({
            "power_bat": "nonexistent_prof_id",
        })
        .to_string();
        assert!(!backend.set_batch_state_map(&batch_bad));
    }
}

#[test]
fn dbus_m16_deadline_blank_temp_clear_fail_disconnect_in_flight_and_core_cmd_guards() {
    // 1. on_dbus_client_disconnected marks in-flight session call for matching sender (L2794-2796).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);

        *hook_p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
            entered_c.wait();
            release_c.wait();
        }));

        let b1 = Arc::clone(&backend);
        let t1 = std::thread::spawn(move || {
            exec_core_cmd_with_opts(
                &b1,
                CoreCommand::SetTempProfile {
                    profile_id: ucc_config::PROFILE_ID_OFFICE.into(),
                },
                ":1.99",
                None,
                Some(LeaseSpec {
                    scope: LeaseScope::SessionBound,
                    ttl_ms: None,
                }),
            )
        });

        entered.wait();
        // P1-01: `t1` holds `PhysicalBus::EcAcpi` across `on_set_perf_profile`, so run
        // `on_dbus_client_disconnected` concurrently while `t1` is in-flight and then release `t1`
        // so the disconnect reconcile can acquire the bus without a test-barrier deadlock.
        let b2 = Arc::clone(&backend);
        let t2 = std::thread::spawn(move || {
            b2.on_dbus_client_disconnected(":1.99");
        });
        for _ in 0..32 {
            std::thread::yield_now();
        }
        release.wait();

        let resp = t1.join().unwrap();
        t2.join().unwrap();
        assert!(
            matches!(
                resp.outcome,
                ActionOutcome::Rejected(_) | ActionOutcome::Applied { .. }
            ),
            "in-flight session call after disconnect must settle cleanly, got: {:?}",
            resp.outcome
        );
        let active: ucc_contracts::GetActiveLeasesResponseDto =
            serde_json::from_str(&backend.get_active_leases_json(":1.99", Some(0))).unwrap();
        assert!(
            !active.leases.iter().any(|l| {
                l.session
                    .as_ref()
                    .is_some_and(|s| s.connection_id == ":1.99")
            }),
            "disconnected sender :1.99 must not retain an active session lease: {:?}",
            active.leases
        );
    }

    // 2. ApplyTempProfile blank profile_id -> ValidationError (L3086-3089),
    //    ClearTempProfile hardware failure -> HardwareUnavailable (L3106-3109),
    //    SetMuxBootMode invalid mode -> ValidationError (L3533-3536),
    //    CoreCommand when journal blocked -> HardwareUnavailable (L3505-3508).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let clock = Arc::new(MockClock::new());
        let backend =
            build_backend_with_clock(tmp.path(), hook_p.clone(), sysfs, build_lighting(), clock);
        backend.activate_hardware();

        let resp_blank = exec_core_cmd(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: "   ".into(),
            },
            ":1.50",
        );
        assert!(
            matches!(
                &resp_blank.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
            ),
            "expected ValidationError for blank temp profile, got {:?}",
            resp_blank.outcome
        );

        let resp_mux = exec_core_cmd(&backend, CoreCommand::SetMuxBootMode { mode: 99 }, ":1.51");
        assert!(
            matches!(
                &resp_mux.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
            ),
            "expected ValidationError for invalid mux mode, got {:?}",
            resp_mux.outcome
        );

        let resp_set = exec_core_cmd(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: ucc_config::PROFILE_ID_OFFICE.into(),
            },
            ":1.52",
        );
        assert!(matches!(resp_set.outcome, ActionOutcome::Applied { .. }));
        hook_p.fail_set_tdp.store(true, Ordering::SeqCst);
        let resp_clear = exec_core_cmd(&backend, CoreCommand::ClearTempProfile, ":1.52");
        hook_p.fail_set_tdp.store(false, Ordering::SeqCst);
        assert!(
            matches!(
                &resp_clear.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
            ),
            "expected HardwareUnavailable when ClearTempProfile fails on hw, got {:?}",
            resp_clear.outcome
        );

        backend.facade().mark_journal_durability_unknown();
        let resp_jblk = exec_core_cmd(&backend, CoreCommand::SetWebcam { enabled: false }, ":1.53");
        assert!(
            matches!(
                &resp_jblk.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
            ),
            "expected HardwareUnavailable when journal blocked, got {:?}",
            resp_jblk.outcome
        );
    }
}

#[test]
fn dbus_diagnostics_unsupported_temp_profile_resume_fallback_aliases_and_power_requests() {
    // 1. Diagnostics on PlatformBackendKind::Unsupported (L3228, L3241) and
    //    set_temp_profile("") fallback on DeviceVendor::Unsupported when state_map is empty (L3327-3331, L3360).
    {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = ucc_config::create_default_settings();
        settings.state_map.clear();
        cfg_mgr.save(&settings).unwrap();

        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let unsup_caps = PlatformCapabilities {
            backend: PlatformBackendKind::Unsupported,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Unsupported,
                ..Default::default()
            },
            tdp_channels: 0,
            perf_profiles_available: 0,
        };
        let platform = Arc::new(MockPlatformBackend::new(unsup_caps));
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();

        let diag: Value = serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
        assert_eq!(diag["domain_health"]["ec"], "unavailable");

        assert!(backend.set_state_map("power_ac", ""));
        assert!(backend.set_temp_profile(""));

        // WindowsWmi backend with Uniwill vendor -> hw_available=true, hits match kind WindowsWmi arms (L3228, L3241).
        let tmp_wmi = tempfile::tempdir().unwrap();
        let sysfs_wmi = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp_wmi.path(), &sysfs_wmi);
        let mut wmi_caps = default_uniwill_caps();
        wmi_caps.backend = PlatformBackendKind::WindowsWmi;
        let plat_wmi = Arc::new(MockPlatformBackend::new(wmi_caps));
        seed_platform_defaults(&plat_wmi);
        let hook_wmi = Arc::new(HookPlatformBackend::new(plat_wmi));
        let backend_wmi = build_backend_with(tmp_wmi.path(), hook_wmi, sysfs_wmi, build_lighting());
        backend_wmi.activate_hardware();
        let diag_wmi: Value = serde_json::from_str(&backend_wmi.get_diagnostics_json()).unwrap();
        assert_eq!(diag_wmi["domain_health"]["ec"], "unavailable");

        backend.mark_suspending_immediate();
        assert!(!backend.set_temp_profile(""));
    }

    // 2. Temp profile aliases (display name L3484 & "performance" L3488),
    //    temp profile hardware apply failure (L3394),
    //    temp profile resume path (L3285, L3401),
    //    and register_power_request edges (disconnected sender L3440, suspending L3433).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let resp_perf = exec_core_cmd(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: "high_performance".into(),
            },
            ":1.60",
        );
        assert!(
            matches!(resp_perf.outcome, ActionOutcome::Applied { .. }),
            "expected Applied for 'performance' alias, got {:?}",
            resp_perf.outcome
        );

        let mut named = default_office_profile();
        named.id = "custom_display_alias_id".into();
        named.name = "My Special Display Profile".into();
        assert!(backend.save_custom_profile(&serde_json::to_string(&named).unwrap()));
        let resp_name = exec_core_cmd(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: "MY SPECIAL DISPLAY PROFILE".into(),
            },
            ":1.61",
        );
        assert!(
            matches!(resp_name.outcome, ActionOutcome::Applied { .. }),
            "expected Applied for display-name alias, got {:?}",
            resp_name.outcome
        );

        backend.on_system_suspend();
        backend.on_system_resume();

        hook_p.fail_set_tdp.store(true, Ordering::SeqCst);
        assert!(!backend.set_temp_profile(ucc_config::PROFILE_ID_QUIET));
        hook_p.fail_set_tdp.store(false, Ordering::SeqCst);

        assert!(backend.register_power_request_with_sender(
            ":1.70",
            "req_zero_ttl",
            "reason",
            "ac"
        ));

        backend.on_dbus_client_disconnected(":1.77");
        assert!(!backend.register_power_request_with_sender(
            ":1.77",
            "req_after_disc",
            "reason",
            "ac"
        ));

        backend.mark_suspending_immediate();
        assert!(!backend.register_power_request_with_sender(":1.78", "req_susp", "reason", "ac"));
    }
}

#[test]
fn charging_apply_for_profile_double_failure_marks_degraded_and_reapply_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let mut settings = ucc_config::create_default_settings();
    settings.charge_start_threshold = Some(50);
    settings.charge_end_threshold = Some(85);
    cfg_mgr.save(&settings).unwrap();

    let raw_sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &raw_sysfs);
    let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs.clone()));
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let backend = build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
    backend.activate_hardware();
    assert!(backend.was_hardware_activated());

    // Reset hardware thresholds so resume must re-apply end=85 then start=50,
    // inject failure on start=50 AND on rollback restore of end=80.
    raw_sysfs.set_file(
        tmp.path()
            .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
        "40",
    );
    raw_sysfs.set_file(
        tmp.path()
            .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
        "80",
    );
    hook_sysfs.set_write_hook(
        tmp.path()
            .join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
        Some(Box::new(|val| {
            if val == "50" {
                Some(io::Error::other("injected start write fail on resume"))
            } else {
                None
            }
        })),
    );
    hook_sysfs.set_write_hook(
        tmp.path()
            .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
        Some(Box::new(|val| {
            if val == "80" {
                Some(io::Error::other("injected end rollback write fail"))
            } else {
                None
            }
        })),
    );

    backend.on_system_suspend();
    backend.on_system_resume();

    let snap = backend.facade().state_store().snapshot();
    assert!(
        snap.applied.mode_reapply_pending,
        "double failure (apply + rollback) must set mode_reapply_pending"
    );
    assert_eq!(
        snap.transition_status,
        ucc_daemon_core::TransitionStatus::PartialDegraded,
        "double failure (apply + rollback) must set TransitionStatus::PartialDegraded"
    );
}
