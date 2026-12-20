// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration tests targeting uncovered branches in
//! `crates/uccd/src/backend/charging.rs` and `crates/uccd/src/backend/dbus_impl.rs`.
//!
//! Uses only in-memory mocks (`MockSysfs`, `MockPlatformBackend`, `MockLightingTransport`,
//! fault-injecting wrappers, and `TempDir`) with zero real host I/O.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ucc_config::{
    default_high_performance_profile, default_office_profile, default_quiet_profile, ConfigManager,
};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, LeaseResource, LeaseScope, PrivilegeLevel, CONTRACT_VERSION,
};
use ucc_core::{ChargeType, FanPoint, UccProfile};
use ucc_daemon_core::{HardwareDomain, TransitionStatus};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ---------------------------------------------------------------------------
// Shared Fixtures & Fault-Injecting Wrappers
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
        device_name: "Coverage Test Laptop".into(),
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

fn poison_settings_path(tmp: &Path) {
    let cfg = tmp.join("settings.json");
    if cfg.is_file() {
        std::fs::remove_file(&cfg).unwrap();
    }
    if !cfg.exists() {
        std::fs::create_dir(&cfg).unwrap();
    }
}

fn restore_settings_path(tmp: &Path) {
    let cfg = tmp.join("settings.json");
    if cfg.is_dir() {
        std::fs::remove_dir_all(&cfg).unwrap();
    }
}

fn exec_core_cmd(
    backend: &LiveUccdBackend,
    _id: &str,
    cmd: CoreCommand,
    caller: &str,
) -> ExecuteActionResponseDto {
    let req = ActionRequest {
        id: ActionId::new(cmd.action_id_str()),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(cmd),
        lease: None,
    };
    let raw = backend.execute_action_json(
        &serde_json::to_string(&req).unwrap(),
        caller,
        Some(1000),
        PrivilegeLevel::ManageHardware,
        false,
    );
    serde_json::from_str(&raw).expect("valid ExecuteActionResponseDto")
}

/// Fault-injecting `Sysfs` wrapper around `MockSysfs` for deterministic write/readback failure tests.
struct FaultSysfs {
    inner: Arc<MockSysfs>,
    fail_writes_on: Mutex<HashSet<PathBuf>>,
    /// Maps path -> value to actually store when written (to simulate readback mismatch).
    corrupt_write_value: Mutex<HashMap<PathBuf, String>>,
    /// Fail writes on a path starting after N successful writes.
    fail_after_writes: Mutex<HashMap<PathBuf, usize>>,
    write_counts: Mutex<HashMap<PathBuf, usize>>,
    fail_all_writes: AtomicBool,
}

impl FaultSysfs {
    fn new(inner: Arc<MockSysfs>) -> Self {
        Self {
            inner,
            fail_writes_on: Mutex::new(HashSet::new()),
            corrupt_write_value: Mutex::new(HashMap::new()),
            fail_after_writes: Mutex::new(HashMap::new()),
            write_counts: Mutex::new(HashMap::new()),
            fail_all_writes: AtomicBool::new(false),
        }
    }

    fn set_fail_writes_on(&self, path: PathBuf, fail: bool) {
        let mut set = self.fail_writes_on.lock().unwrap();
        if fail {
            set.insert(path);
        } else {
            set.remove(&path);
        }
    }

    fn set_corrupt_write(&self, path: PathBuf, value: Option<String>) {
        let mut map = self.corrupt_write_value.lock().unwrap();
        if let Some(v) = value {
            map.insert(path, v);
        } else {
            map.remove(&path);
        }
    }

    fn set_fail_after_writes(&self, path: PathBuf, allow: Option<usize>) {
        let mut map = self.fail_after_writes.lock().unwrap();
        self.write_counts.lock().unwrap().remove(&path);
        if let Some(n) = allow {
            map.insert(path, n);
        } else {
            map.remove(&path);
        }
    }
}

impl Sysfs for FaultSysfs {
    fn read(&self, path: &Path) -> io::Result<String> {
        self.inner.read(path)
    }

    fn write(&self, path: &Path, content: &str) -> io::Result<()> {
        if self.fail_all_writes.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected sysfs write failure"));
        }
        if self.fail_writes_on.lock().unwrap().contains(path) {
            return Err(io::Error::other("injected path write failure"));
        }
        if let Some(&limit) = self.fail_after_writes.lock().unwrap().get(path) {
            let mut counts = self.write_counts.lock().unwrap();
            let count = counts.entry(path.to_path_buf()).or_insert(0);
            if *count >= limit {
                return Err(io::Error::other("injected fail_after_writes"));
            }
            *count += 1;
        }
        if let Some(corrupt) = self.corrupt_write_value.lock().unwrap().get(path).cloned() {
            return self.inner.write(path, &corrupt);
        }
        self.inner.write(path, content)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }
}

#[derive(Clone, Copy)]
enum EcReadMode {
    Normal,
    Unsupported,
    IoError,
    Override(u8, u8),
}

#[derive(Clone, Copy)]
enum EcWriteMode {
    Normal,
    Unsupported,
    InvalidArg,
    IoErrorUnchanged,
    IoErrorMutated(u8, u8),
    FailAfterFirst,
}

#[derive(Clone, Copy)]
enum FnLockMode {
    Normal,
    Unsupported,
    IoError,
}

/// Fault-injecting `PlatformBackend` wrapper for EC charge thresholds, EC charging profiles,
/// and EC `fn_lock` error/rollback branches.
struct FaultPlatformBackend {
    inner: Arc<MockPlatformBackend>,
    charging_profiles_avail: Mutex<Vec<String>>,
    charging_profile_cur: Mutex<Option<String>>,
    charging_profile_fail_write: AtomicBool,
    charging_profile_corrupt_readback: Mutex<Option<String>>,
    ec_read_mode: Mutex<EcReadMode>,
    ec_read_after_write_mode: Mutex<Option<EcReadMode>>,
    ec_write_mode: Mutex<EcWriteMode>,
    ec_write_calls: AtomicUsize,
    fn_lock_mode: Mutex<FnLockMode>,
}

impl FaultPlatformBackend {
    fn new(inner: Arc<MockPlatformBackend>) -> Self {
        Self {
            inner,
            charging_profiles_avail: Mutex::new(Vec::new()),
            charging_profile_cur: Mutex::new(None),
            charging_profile_fail_write: AtomicBool::new(false),
            charging_profile_corrupt_readback: Mutex::new(None),
            ec_read_mode: Mutex::new(EcReadMode::Normal),
            ec_read_after_write_mode: Mutex::new(None),
            ec_write_mode: Mutex::new(EcWriteMode::Normal),
            ec_write_calls: AtomicUsize::new(0),
            fn_lock_mode: Mutex::new(FnLockMode::Normal),
        }
    }

    fn set_charging_profiles(&self, avail: Vec<String>, current: Option<String>) {
        *self.charging_profiles_avail.lock().unwrap() = avail;
        *self.charging_profile_cur.lock().unwrap() = current;
    }

    fn reset_ec_modes(&self) {
        *self.ec_read_mode.lock().unwrap() = EcReadMode::Normal;
        *self.ec_read_after_write_mode.lock().unwrap() = None;
        *self.ec_write_mode.lock().unwrap() = EcWriteMode::Normal;
        self.ec_write_calls.store(0, Ordering::SeqCst);
    }
}

impl PlatformBackend for FaultPlatformBackend {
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
    fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, PlatformError> {
        self.inner.read_fan_rpm(fan_idx)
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
    fn charging_profiles_available(&self) -> Vec<String> {
        self.charging_profiles_avail.lock().unwrap().clone()
    }
    fn read_charging_profile(&self) -> Result<String, PlatformError> {
        if let Some(corrupt) = self
            .charging_profile_corrupt_readback
            .lock()
            .unwrap()
            .clone()
        {
            return Ok(corrupt);
        }
        self.charging_profile_cur
            .lock()
            .unwrap()
            .clone()
            .ok_or(PlatformError::Unsupported("no platform charging profile"))
    }
    fn set_charging_profile(&self, profile: &str) -> Result<(), PlatformError> {
        if self.charging_profile_fail_write.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "set_charging_profile",
                source: io::Error::other("injected charging profile write error"),
            });
        }
        *self.charging_profile_cur.lock().unwrap() = Some(profile.to_string());
        Ok(())
    }
    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        match *self.fn_lock_mode.lock().unwrap() {
            FnLockMode::Normal => self.inner.read_fn_lock(),
            FnLockMode::Unsupported => Err(PlatformError::Unsupported("fn_lock unsupported")),
            FnLockMode::IoError => Err(PlatformError::Io {
                context: "read_fn_lock",
                source: io::Error::other("injected fn_lock read error"),
            }),
        }
    }
    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        match *self.fn_lock_mode.lock().unwrap() {
            FnLockMode::Normal => self.inner.set_fn_lock(enabled),
            FnLockMode::Unsupported => Err(PlatformError::Unsupported("fn_lock unsupported")),
            FnLockMode::IoError => Err(PlatformError::Io {
                context: "set_fn_lock",
                source: io::Error::other("injected fn_lock write error"),
            }),
        }
    }
    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        let mode = if self.ec_write_calls.load(Ordering::SeqCst) > 0 {
            self.ec_read_after_write_mode
                .lock()
                .unwrap()
                .unwrap_or(*self.ec_read_mode.lock().unwrap())
        } else {
            *self.ec_read_mode.lock().unwrap()
        };
        match mode {
            EcReadMode::Normal => self.inner.read_charge_thresholds(),
            EcReadMode::Unsupported => Err(PlatformError::Unsupported("ec thresholds unsupported")),
            EcReadMode::IoError => Err(PlatformError::Io {
                context: "read_charge_thresholds",
                source: io::Error::other("injected ec threshold read error"),
            }),
            EcReadMode::Override(s, e) => Ok((s, e)),
        }
    }
    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        let call_idx = self.ec_write_calls.fetch_add(1, Ordering::SeqCst);
        match *self.ec_write_mode.lock().unwrap() {
            EcWriteMode::Normal => self.inner.set_charge_thresholds(start, end),
            EcWriteMode::Unsupported => {
                Err(PlatformError::Unsupported("ec set thresholds unsupported"))
            }
            EcWriteMode::InvalidArg => Err(PlatformError::InvalidArgument("bad ec threshold")),
            EcWriteMode::IoErrorUnchanged => Err(PlatformError::Io {
                context: "set_charge_thresholds",
                source: io::Error::other("injected ec write error unchanged"),
            }),
            EcWriteMode::IoErrorMutated(ms, me) => {
                if call_idx == 0 {
                    let _ = self.inner.set_charge_thresholds(ms, me);
                    Err(PlatformError::Io {
                        context: "set_charge_thresholds",
                        source: io::Error::other("injected ec write error mutated"),
                    })
                } else {
                    self.inner.set_charge_thresholds(start, end)
                }
            }
            EcWriteMode::FailAfterFirst => {
                if call_idx == 0 {
                    self.inner.set_charge_thresholds(start, end)
                } else {
                    Err(PlatformError::Io {
                        context: "set_charge_thresholds",
                        source: io::Error::other("injected ec rollback failure"),
                    })
                }
            }
        }
    }
}

// ===========================================================================
// PART 1: charging.rs Coverage Tests
// ===========================================================================

#[test]
fn charging_pair_validation_and_gating_errors() {
    // 1. Validation errors: start >= end, end > 100, end == 0.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        for (start, end) in [(80, 80), (90, 80), (50, 101), (0, 0), (100, 100)] {
            let resp = exec_core_cmd(
                &backend,
                "core.charging.set_thresholds",
                CoreCommand::SetChargeThresholds {
                    start_percent: start,
                    end_percent: end,
                },
                ":1.10",
            );
            assert!(
                matches!(
                    &resp.outcome,
                    ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
                ),
                "start={start}, end={end} must return ValidationError, got {:?}",
                resp.outcome
            );
        }

        // 2. Journal blocked under hw lock -> HardwareUnavailable.
        backend.facade().mark_journal_durability_unknown();
        let resp = exec_core_cmd(
            &backend,
            "core.charging.set_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.10",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
            ),
            "journal-blocked must reject SetChargeThresholds, got {:?}",
            resp.outcome
        );
    }

    // 3. Unsupported vendor -> CapabilityUnavailable.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.device.vendor = DeviceVendor::Unsupported;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();

        let resp = exec_core_cmd(
            &backend,
            "core.charging.set_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 40,
                end_percent: 80,
            },
            ":1.11",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::CapabilityUnavailable
            ),
            "Unsupported vendor must return CapabilityUnavailable, got {:?}",
            resp.outcome
        );
    }

    // 4. No battery sysfs AND platform unavailable -> CapabilityUnavailable.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        platform.set_available(false);
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();

        let resp = exec_core_cmd(
            &backend,
            "core.charging.set_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 40,
                end_percent: 80,
            },
            ":1.12",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::CapabilityUnavailable
            ),
            "Missing sysfs + unavailable platform must return CapabilityUnavailable, got {:?}",
            resp.outcome
        );
    }

    // 5. Suspending -> HardwareUnavailable.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();
        backend.mark_suspending_immediate();

        let resp = exec_core_cmd(
            &backend,
            "core.charging.set_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.13",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
        ));
    }

    // 6. Shutting down -> HardwareUnavailable.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();
        backend.begin_shutdown();

        let resp = exec_core_cmd(
            &backend,
            "core.charging.set_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.14",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
        ));
    }
}

#[test]
fn charging_pair_sysfs_happy_ordering_and_rollback_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let raw_sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &raw_sysfs);
    let fault_sysfs = Arc::new(FaultSysfs::new(raw_sysfs.clone()));
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let backend = build_backend_with(tmp.path(), platform, fault_sysfs.clone(), build_lighting());
    backend.activate_hardware();

    let start_path = tmp
        .path()
        .join("sys/class/power_supply/BAT0/charge_control_start_threshold");
    let end_path = tmp
        .path()
        .join("sys/class/power_supply/BAT0/charge_control_end_threshold");

    // 1. Lowering end (40..80 -> 30..70): writes start first, then end.
    raw_sysfs.clear_journal();
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 30,
            end_percent: 70,
        },
        ":1.20",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Applied { data, .. }
            if data["start_percent"] == 30 && data["end_percent"] == 70
    ));
    let start_pos = raw_sysfs
        .journal()
        .iter()
        .position(|w| w.path == start_path)
        .unwrap();
    let end_pos = raw_sysfs
        .journal()
        .iter()
        .position(|w| w.path == end_path)
        .unwrap();
    assert!(start_pos < end_pos, "lowering end must write start first");

    // 2. Raising end (30..70 -> 50..90): writes end first, then start.
    // Also verify PartialDegraded -> Converged recovery on clean commit!
    backend.facade().state_store().commit_transition(|st| {
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    raw_sysfs.clear_journal();
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 50,
            end_percent: 90,
        },
        ":1.20",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Applied { data, .. }
            if data["start_percent"] == 50 && data["end_percent"] == 90
    ));
    let start_pos = raw_sysfs
        .journal()
        .iter()
        .position(|w| w.path == start_path)
        .unwrap();
    let end_pos = raw_sysfs
        .journal()
        .iter()
        .position(|w| w.path == end_path)
        .unwrap();
    assert!(end_pos < start_pos, "raising end must write end first");
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::Converged
    );

    // 3. Unreadable baseline -> HardwareUnavailable.
    raw_sysfs.set_file(&start_path, "not-a-number");
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.20",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));
    raw_sysfs.set_file(&start_path, "50");

    // 4. First write fails cleanly (hardware unchanged) -> clean rollback.
    fault_sysfs.set_fail_writes_on(start_path.clone(), true);
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 35,
            end_percent: 75,
        },
        ":1.20",
    );
    fault_sysfs.set_fail_writes_on(start_path.clone(), false);
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.code == ActionErrorCode::HardwareUnavailable
                && err.message.contains("prior charge thresholds restored")
    ));

    // 5. First write mutates hardware (corrupt readback) -> restore_charge_pair_hardware fails -> degraded!
    fault_sysfs.set_corrupt_write(start_path.clone(), Some("99".to_string()));
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 35,
            end_percent: 75,
        },
        ":1.20",
    );
    fault_sysfs.set_corrupt_write(start_path.clone(), None);
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.code == ActionErrorCode::HardwareUnavailable
                && err.message.contains("degraded")
    ));
    assert_eq!(
        backend.facade().state_store().load().transition_status,
        TransitionStatus::PartialDegraded
    );
    // Restore baseline cleanly
    raw_sysfs.set_file(&start_path, "50");
    raw_sysfs.set_file(&end_path, "90");

    // 6. Second write fails (raising end: end succeeds, start fails -> restore_charge_pair_hardware
    //    restores cleanly with start-first or end-first).
    fault_sysfs.set_fail_after_writes(start_path.clone(), Some(0));
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 60,
            end_percent: 95,
        },
        ":1.20",
    );
    fault_sysfs.set_fail_after_writes(start_path.clone(), None);
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.code == ActionErrorCode::HardwareUnavailable
                && err.message.contains("second charge threshold write failed")
    ));

    // Second write fails (lowering end: start succeeds, end fails -> restore succeeds cleanly!).
    raw_sysfs.set_file(&start_path, "50");
    raw_sysfs.set_file(&end_path, "90");
    fault_sysfs.set_fail_writes_on(end_path.clone(), true);
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 25,
            end_percent: 65,
        },
        ":1.20",
    );
    fault_sysfs.set_fail_writes_on(end_path.clone(), false);
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.message.contains("second charge threshold write failed")
    ));

    // Second write fails cleanly with rollback succeeding (corrupt end write only once? No: fail end on 1st write,
    // allow rollback write? Actually use fail_after_writes on end_path with lowering end after raising).
    // Here: start=50, end=90 -> target start=60, end=95 (end first=95, then start=60 fails? If start fails on 1st write
    // and we didn't block start on 2nd write, restore writes start=50 and end=90).
    raw_sysfs.set_file(&start_path, "50");
    raw_sysfs.set_file(&end_path, "90");
    // Fail persistence -> clean rollback (both effective_end_first=false and true!).
    poison_settings_path(tmp.path());
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 30,
            end_percent: 70,
        },
        ":1.20",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("failed to persist charge threshold pair")
                && err.message.contains("prior charge thresholds restored")
    ));
    assert_eq!(backend.get_charge_start_threshold(), 50);
    assert_eq!(backend.get_charge_end_threshold(), 90);

    // Fail persistence when target had end=45 (so prev_start=50 >= cur_end=45 -> effective_end_first=true!).
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 20,
            end_percent: 45,
        },
        ":1.20",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("prior charge thresholds restored")
    ));
    assert_eq!(backend.get_charge_start_threshold(), 50);
    assert_eq!(backend.get_charge_end_threshold(), 90);

    // Fail persistence AND fail rollback write -> degraded rollback!
    fault_sysfs.set_fail_after_writes(start_path.clone(), Some(1));
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 30,
            end_percent: 70,
        },
        ":1.20",
    );
    fault_sysfs.set_fail_after_writes(start_path.clone(), None);
    restore_settings_path(tmp.path());
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("failed to persist charge threshold pair")
                && err.message.contains("degraded")
    ));
}

#[test]
fn charging_pair_ec_fallback_happy_errors_and_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    // Seed basic sysfs WITHOUT battery charge_control_* files so EC fallback is taken!
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");

    let mock_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&mock_platform);
    let fault_platform = Arc::new(FaultPlatformBackend::new(mock_platform.clone()));
    let backend = build_backend_with(tmp.path(), fault_platform.clone(), sysfs, build_lighting());
    backend.activate_hardware();

    // 1. Happy path via EC fallback.
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 50,
            end_percent: 90,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Applied { data, .. }
            if data["start_percent"] == 50 && data["end_percent"] == 90
    ));
    assert_eq!(mock_platform.read_charge_thresholds().unwrap(), (50, 90));

    // 2. EC read baseline returns IoError -> HardwareUnavailable.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_read_mode.lock().unwrap() = EcReadMode::IoError;
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));

    // 3. EC read Unsupported + set Unsupported -> CapabilityUnavailable.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_read_mode.lock().unwrap() = EcReadMode::Unsupported;
    *fault_platform.ec_write_mode.lock().unwrap() = EcWriteMode::Unsupported;
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::CapabilityUnavailable
    ));

    // 4. EC set InvalidArgument -> ValidationError.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_write_mode.lock().unwrap() = EcWriteMode::InvalidArg;
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
    ));

    // 5. EC set IoErrorUnchanged -> clean rollback (unchanged == true).
    fault_platform.reset_ec_modes();
    *fault_platform.ec_write_mode.lock().unwrap() = EcWriteMode::IoErrorUnchanged;
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("prior charge thresholds restored")
    ));

    // 6. EC set IoErrorMutated -> restore_ec_charge_pair_hardware restores (50, 90) cleanly.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_write_mode.lock().unwrap() = EcWriteMode::IoErrorMutated(20, 60);
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("prior charge thresholds restored")
    ));
    assert_eq!(mock_platform.read_charge_thresholds().unwrap(), (50, 90));

    // 7. EC set IoError with eff_prev_ec = None -> degraded rollback.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_read_mode.lock().unwrap() = EcReadMode::Unsupported;
    *fault_platform.ec_write_mode.lock().unwrap() = EcWriteMode::IoErrorUnchanged;
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.message.contains("degraded")
    ));

    // 8. EC set Ok + readback Unsupported -> accepted!
    fault_platform.reset_ec_modes();
    *fault_platform.ec_read_after_write_mode.lock().unwrap() = Some(EcReadMode::Unsupported);
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 45,
            end_percent: 85,
        },
        ":1.30",
    );
    assert!(matches!(&resp.outcome, ActionOutcome::Applied { .. }));

    // 9. EC set Ok + readback mismatch -> restore_ec_charge_pair_hardware fails -> degraded.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_read_after_write_mode.lock().unwrap() = Some(EcReadMode::Override(10, 20));
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 30,
            end_percent: 70,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.message.contains("readback mismatch")
    ));

    // 10. EC set Ok + readback IoError with no baseline -> degraded.
    fault_platform.reset_ec_modes();
    *fault_platform.ec_read_mode.lock().unwrap() = EcReadMode::Unsupported;
    *fault_platform.ec_read_after_write_mode.lock().unwrap() = Some(EcReadMode::IoError);
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 30,
            end_percent: 70,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err) if err.message.contains("degraded")
    ));

    // 11. EC set Ok + persistence failure -> clean rollback, then degraded rollback on FailAfterFirst.
    mock_platform.set_mock_charge_thresholds(45, 85);
    fault_platform.reset_ec_modes();
    poison_settings_path(tmp.path());
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 35,
            end_percent: 75,
        },
        ":1.30",
    );
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("failed to persist")
                && err.message.contains("prior charge thresholds restored")
    ));
    assert_eq!(mock_platform.read_charge_thresholds().unwrap(), (45, 85));

    fault_platform.reset_ec_modes();
    *fault_platform.ec_write_mode.lock().unwrap() = EcWriteMode::FailAfterFirst;
    let resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 35,
            end_percent: 75,
        },
        ":1.30",
    );
    restore_settings_path(tmp.path());
    assert!(matches!(
        &resp.outcome,
        ActionOutcome::Rejected(err)
            if err.message.contains("failed to persist") && err.message.contains("degraded")
    ));
}

#[test]
fn charging_available_thresholds_fallback_and_direct_token_rollbacks() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, sysfs, _) = build_standard_backend(tmp.path());
    backend.activate_hardware();

    // 1. Available thresholds fallback to full range when *_available_thresholds sysfs is absent.
    let start_avail: Vec<u8> =
        serde_json::from_str(&backend.get_charge_start_available_thresholds()).unwrap();
    let expected_start: Vec<u8> =
        (ucc_core::CHARGE_START_THRESHOLD_MIN..=ucc_core::CHARGE_START_THRESHOLD_MAX).collect();
    assert_eq!(start_avail, expected_start);

    let end_avail: Vec<u8> =
        serde_json::from_str(&backend.get_charge_end_available_thresholds()).unwrap();
    let expected_end: Vec<u8> =
        (ucc_core::CHARGE_END_THRESHOLD_MIN..=ucc_core::CHARGE_END_THRESHOLD_MAX).collect();
    assert_eq!(end_avail, expected_end);

    // 2. Seed sysfs charging_profile & charging_priority nodes.
    let prof_dir = tmp
        .path()
        .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
    sysfs.set_file(
        prof_dir.join("charging_profiles_available"),
        "high_capacity balanced stationary",
    );
    sysfs.set_file(prof_dir.join("charging_profile"), "balanced");

    let prio_dir = tmp
        .path()
        .join("sys/devices/platform/tuxedo_keyboard/charging_priority");
    sysfs.set_file(
        prio_dir.join("charging_prios_available"),
        "charge_battery performance",
    );
    sysfs.set_file(prio_dir.join("charging_prio"), "charge_battery");

    // Empty / invalid descriptors rejected.
    assert!(!backend.set_charging_profile("   "));
    assert!(!backend.set_charging_profile("nonexistent"));
    assert!(!backend.set_charging_priority("   "));
    assert!(!backend.set_charging_priority("nonexistent"));
    assert!(!backend.set_charge_type("   "));

    // Happy paths succeed.
    assert!(backend.set_charging_profile("stationary"));
    assert_eq!(backend.get_current_charging_profile(), "stationary");
    assert!(backend.set_charging_priority("performance"));
    assert_eq!(backend.get_current_charging_priority(), "performance");
    assert!(backend.set_charge_type("Fast"));
    assert_eq!(backend.get_charge_type(), "Fast");

    // Persistence failure rolls back sysfs token cleanly (`commit_direct_charging_token`).
    poison_settings_path(tmp.path());
    assert!(!backend.set_charging_profile("high_capacity"));
    assert_eq!(backend.get_current_charging_profile(), "stationary");
    assert!(!backend.set_charging_priority("charge_battery"));
    assert_eq!(backend.get_current_charging_priority(), "performance");
    assert!(!backend.set_charge_type("Standard"));
    assert_eq!(backend.get_charge_type(), "Fast");
    restore_settings_path(tmp.path());

    // Unreadable baseline (blank file) rejected.
    sysfs.set_file(prof_dir.join("charging_profile"), "   ");
    assert!(!backend.set_charging_profile("balanced"));
    sysfs.set_file(prio_dir.join("charging_prio"), "   ");
    assert!(!backend.set_charging_priority("charge_battery"));
    sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/charge_type"),
        "   ",
    );
    assert!(!backend.set_charge_type("Standard"));
}

#[test]
fn charging_platform_profile_commit_rollback_and_apply_profile_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let mock_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&mock_platform);
    let fault_platform = Arc::new(FaultPlatformBackend::new(mock_platform.clone()));
    fault_platform.set_charging_profiles(
        vec![
            "high_capacity".into(),
            "balanced".into(),
            "stationary".into(),
        ],
        Some("balanced".into()),
    );

    let backend = build_backend_with(
        tmp.path(),
        fault_platform.clone(),
        sysfs.clone(),
        build_lighting(),
    );
    backend.activate_hardware();

    // 1. Platform charging profile discovery & setter happy path.
    let avail: Vec<String> =
        serde_json::from_str(&backend.get_charging_profiles_available()).unwrap();
    assert_eq!(avail, vec!["high_capacity", "balanced", "stationary"]);
    assert_eq!(backend.get_current_charging_profile(), "balanced");

    assert!(!backend.set_charging_profile("unknown_mode"));
    assert!(backend.set_charging_profile("stationary"));
    assert_eq!(backend.get_current_charging_profile(), "stationary");

    // 2. Write failure triggers `restore_platform_charging_or_reconcile`.
    fault_platform
        .charging_profile_fail_write
        .store(true, Ordering::SeqCst);
    assert!(!backend.set_charging_profile("high_capacity"));
    fault_platform
        .charging_profile_fail_write
        .store(false, Ordering::SeqCst);
    assert_eq!(backend.get_current_charging_profile(), "stationary");

    // 3. Readback mismatch triggers rollback to committed "stationary".
    *fault_platform
        .charging_profile_corrupt_readback
        .lock()
        .unwrap() = Some("wrong_val".into());
    assert!(!backend.set_charging_profile("high_capacity"));
    *fault_platform
        .charging_profile_corrupt_readback
        .lock()
        .unwrap() = None;
    assert_eq!(backend.get_current_charging_profile(), "stationary");

    // 4. Persistence failure rolls back platform charging profile.
    poison_settings_path(tmp.path());
    assert!(!backend.set_charging_profile("high_capacity"));
    restore_settings_path(tmp.path());
    assert_eq!(backend.get_current_charging_profile(), "stationary");

    // 5. Profile apply with explicit platform charging_profile (valid & invalid).
    let mut prof = default_office_profile();
    prof.charging.charging_profile = Some("high_capacity".into());
    assert!(backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
    assert_eq!(backend.get_current_charging_profile(), "high_capacity");

    let mut bad_prof = default_office_profile();
    bad_prof.charging.charging_profile = Some("does_not_exist".into());
    assert!(!backend.apply_profile(&serde_json::to_string(&bad_prof).unwrap()));

    // 6. EC poisoned: `get_current_charging_profile` returns empty, `set_charging_profile` fails.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::Ec);
    assert_eq!(backend.get_current_charging_profile(), "");
    assert!(!backend.set_charging_profile("balanced"));
}

#[test]
fn charging_missing_battery_dir_and_profile_reconcile_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    // No BAT0 at all.
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");

    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
    backend.activate_hardware();

    // Direct set_charge_type without battery dir returns false.
    assert!(!backend.set_charge_type("Standard"));

    // apply_profile with explicit charging start/end and no battery dir must fail (`charging.rs:716`).
    let mut prof = default_office_profile();
    prof.charging.start_threshold = Some(40);
    prof.charging.end_threshold = Some(80);
    prof.charging.charge_type = Some(ChargeType::Standard);
    assert!(!backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
}

// ===========================================================================
// PART 2: dbus_impl.rs Coverage Tests
// ===========================================================================

#[test]
fn dbus_m16_dispatch_all_core_commands_and_alias_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform, sysfs, _lighting) = build_standard_backend(tmp.path());
    backend.activate_hardware();

    // Prepare custom profiles for CRUD & temp profile alias tests.
    let mut custom = UccProfile::new("m16-custom-1", "My Custom Preset");
    custom.odm_power_limits = vec![40, 60, 80];
    let custom_json = serde_json::to_string(&custom).unwrap();

    // 1. AddCustomProfile, SaveCustomProfile, UpdateCustomProfile, ApplyProfile.
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.profile.add",
            CoreCommand::AddCustomProfile {
                profile_json: custom_json.clone(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    let mut custom_upd = custom.clone();
    custom_upd.odm_power_limits = vec![45, 65, 85];
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.profile.update",
            CoreCommand::UpdateCustomProfile {
                profile_json: serde_json::to_string(&custom_upd).unwrap(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.profile.apply",
            CoreCommand::ApplyProfile {
                profile_json: serde_json::to_string(&default_office_profile()).unwrap(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));

    // 2. SetDisplayBrightness (success), SetFnLockStatus (success), SetWebcam (success).
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.display.brightness",
            CoreCommand::SetDisplayBrightness { percent: 75 },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.fnlock.set",
            CoreCommand::SetFnLockStatus { enabled: true },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.webcam.set",
            CoreCommand::SetWebcam { enabled: true },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));

    // 3. SetTempProfile with aliases (case-insensitive name, "performance", "quiet", "powersave",
    //    "balanced", "office", blank -> ValidationError, unknown -> HardwareUnavailable) + ClearTempProfile.
    for alias in [
        "my custom preset",
        "high_performance",
        "quiet",
        "powersave",
        "balanced",
        "office",
    ] {
        let resp = exec_core_cmd(
            &backend,
            "core.profile.set_temp",
            CoreCommand::SetTempProfile {
                profile_id: alias.to_string(),
            },
            ":1.50",
        );
        assert!(
            matches!(resp.outcome, ActionOutcome::Applied { .. }),
            "alias '{alias}' must resolve and apply, got {:?}",
            resp.outcome
        );
    }
    let blank_resp = exec_core_cmd(
        &backend,
        "core.profile.set_temp",
        CoreCommand::SetTempProfile {
            profile_id: "   ".to_string(),
        },
        ":1.50",
    );
    assert!(matches!(blank_resp.outcome, ActionOutcome::Rejected(_)));

    let unknown_resp = exec_core_cmd(
        &backend,
        "core.profile.set_temp",
        CoreCommand::SetTempProfile {
            profile_id: "no_such_profile_xyz".to_string(),
        },
        ":1.50",
    );
    assert!(matches!(
        unknown_resp.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));

    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.profile.clear_temp",
            CoreCommand::ClearTempProfile,
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));

    // 4. SetMuxBootMode: invalid mode 3 -> ValidationError.
    let bad_mux = exec_core_cmd(
        &backend,
        "core.mux.set",
        CoreCommand::SetMuxBootMode { mode: 3 },
        ":1.50",
    );
    assert!(matches!(
        bad_mux.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
    ));

    // 5. SetBatchStateMap: valid, duplicate normalized keys -> ValidationError, invalid profile -> HardwareUnavailable.
    let office_id = default_office_profile().id;
    let quiet_id = default_quiet_profile().id;
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.state_map.batch",
            CoreCommand::SetBatchStateMap {
                entries: vec![
                    ("power_ac".into(), office_id.clone()),
                    ("power_bat".into(), quiet_id.clone()),
                ],
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    let dup_batch = exec_core_cmd(
        &backend,
        "core.state_map.batch",
        CoreCommand::SetBatchStateMap {
            entries: vec![
                ("power_ac".into(), office_id.clone()),
                ("power_ac".into(), quiet_id.clone()),
            ],
        },
        ":1.50",
    );
    assert!(matches!(
        dup_batch.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
    ));
    let bad_batch = exec_core_cmd(
        &backend,
        "core.state_map.batch",
        CoreCommand::SetBatchStateMap {
            entries: vec![("power_ac".into(), "missing-profile-id".into())],
        },
        ":1.50",
    );
    assert!(matches!(
        bad_batch.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));

    // 6. SetStateMap, UnregisterPowerRequest, DeleteCustomProfile, RevertFanProfiles,
    //    SetNvidiaPowerOffset, SetChargeProfile, SetPowerDeviceSettings,
    //    SetKeyboardBacklightStates, SetLightbarSettings, WaterCooler commands,
    //    SetModeButtonAction, SetSensorDataCollectionStatus.
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.state_map.set",
            CoreCommand::SetStateMap {
                state_key: "power_bat".into(),
                profile_id: office_id.clone(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.power.register",
            CoreCommand::RegisterPowerRequest {
                app_id: "game-1".into(),
                mode: "ac".into(),
                ttl_ms: Some(60_000),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.power.unregister",
            CoreCommand::UnregisterPowerRequest {
                app_id: "game-1".into(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.profile.delete",
            CoreCommand::DeleteCustomProfile {
                profile_id: "m16-custom-1".into(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.fan.revert",
            CoreCommand::RevertFanProfiles,
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.gpu.ctgp",
            CoreCommand::SetNvidiaPowerOffset { offset_watts: 15 },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));

    let prof_dir = tmp
        .path()
        .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
    sysfs.set_file(
        prof_dir.join("charging_profiles_available"),
        "high_capacity balanced",
    );
    sysfs.set_file(prof_dir.join("charging_profile"), "balanced");
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.charging.profile",
            CoreCommand::SetChargeProfile {
                profile: "high_capacity".into(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));

    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.power_devices.set",
            CoreCommand::SetPowerDeviceSettings {
                settings_json: json!({"pcie_aspm_enabled": false}).to_string(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.kb.set",
            CoreCommand::SetKeyboardBacklightStates {
                states_json: json!([{"brightness": 120, "red": 10, "green": 20, "blue": 30}])
                    .to_string(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.lightbar.set",
            CoreCommand::SetLightbarSettings {
                settings_json: json!({"managed": false}).to_string(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.wc.enable",
            CoreCommand::EnableWaterCooler { enabled: true },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.wc.auto",
            CoreCommand::SetWaterCoolerAutoControl { enabled: false },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.wc.fan",
            CoreCommand::SetWaterCoolerFanSpeed { percent: 60 },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.wc.pump",
            CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 2 },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.mode_button.set",
            CoreCommand::SetModeButtonAction {
                action: "cycle_profiles".into(),
            },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(matches!(
        exec_core_cmd(
            &backend,
            "core.telemetry.status",
            CoreCommand::SetSensorDataCollectionStatus { enabled: true },
            ":1.50"
        )
        .outcome,
        ActionOutcome::Applied { .. }
    ));

    // 7. Poison SysfsDevice domain -> SetChargeThresholds rejected via arbiter (`dbus_impl.rs:3522`).
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::SysfsDevice);
    let poisoned_resp = exec_core_cmd(
        &backend,
        "core.charging.set_thresholds",
        CoreCommand::SetChargeThresholds {
            start_percent: 30,
            end_percent: 70,
        },
        ":1.50",
    );
    assert!(matches!(
        poisoned_resp.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));
}

#[test]
fn dbus_m16_deadlines_and_disconnect_fast_revocation() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _, _) = build_standard_backend(tmp.path());
    backend.activate_hardware();

    let req = ActionRequest {
        id: ActionId::new(
            CoreCommand::SetSensorDataCollectionStatus { enabled: true }.action_id_str(),
        ),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: Some(5_000),
        payload: ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus { enabled: true }),
        lease: None,
    };
    let req_json = serde_json::to_string(&req).unwrap();

    // 1. Transport deadline without remaining_budget (`(Some(dl), None)` branch).
    let future_dl = Instant::now() + Duration::from_secs(10);
    let ok_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_deadline(
            &req_json,
            ":1.60",
            Some(1000),
            PrivilegeLevel::ManageHardware,
            false,
            Some(future_dl),
            None,
        ))
        .unwrap();
    assert!(matches!(ok_resp.outcome, ActionOutcome::Applied { .. }));

    // 2. Transport deadline already expired -> CancelledBeforeExecution.
    let past_dl = Instant::now() - Duration::from_millis(1);
    let cancel_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_deadline(
            &req_json,
            ":1.60",
            Some(1000),
            PrivilegeLevel::ManageHardware,
            false,
            Some(past_dl),
            None,
        ))
        .unwrap();
    assert!(matches!(
        cancel_resp.outcome,
        ActionOutcome::CancelledBeforeExecution
    ));

    // 3. Remaining budget = 0 -> CancelledBeforeExecution.
    let zero_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_remaining_budget(
            &req_json,
            ":1.60",
            Some(1000),
            PrivilegeLevel::ManageHardware,
            false,
            Some(Duration::ZERO),
        ))
        .unwrap();
    assert!(matches!(
        zero_resp.outcome,
        ActionOutcome::CancelledBeforeExecution
    ));

    // 4. Transport deadline without payload deadline_ms (`(Some(t), None)` in effective_deadline).
    let req_no_dl = ActionRequest {
        id: ActionId::new(
            CoreCommand::SetSensorDataCollectionStatus { enabled: true }.action_id_str(),
        ),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus { enabled: false }),
        lease: None,
    };
    let ok2: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_deadline(
            &serde_json::to_string(&req_no_dl).unwrap(),
            ":1.60",
            Some(1000),
            PrivilegeLevel::ManageHardware,
            false,
            Some(Instant::now() + Duration::from_secs(5)),
            None,
        ))
        .unwrap();
    assert!(matches!(ok2.outcome, ActionOutcome::Applied { .. }));

    // 5. `revoke_disconnected_client_fast` and `on_client_disconnected` with Named Pipe & D-Bus senders.
    let lease_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({ "reason": "pipe-test" }),
        }),
        lease: None,
    };
    let lresp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&lease_req).unwrap(),
        "pipe:session-1",
        Some(1000),
        PrivilegeLevel::Control,
        true,
    ))
    .unwrap();
    assert!(matches!(lresp.outcome, ActionOutcome::Applied { .. }));

    backend.revoke_disconnected_client_fast("pipe:session-1");
    backend.revoke_disconnected_client_fast(":1.999");
    backend.on_client_disconnected("pipe:session-1");
}

#[test]
fn dbus_m16_hardware_dispatch_failures_brightness_webcam_fnlock() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    // Omit backlight & fn_lock sysfs nodes.
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");

    let mut caps = default_uniwill_caps();
    caps.device.webcam_switch = false;
    let mock_platform = Arc::new(MockPlatformBackend::new(caps));
    seed_platform_defaults(&mock_platform);
    let fault_platform = Arc::new(FaultPlatformBackend::new(mock_platform));
    *fault_platform.fn_lock_mode.lock().unwrap() = FnLockMode::Unsupported;

    let backend = build_backend_with(tmp.path(), fault_platform, sysfs, build_lighting());
    backend.activate_hardware();

    // SetDisplayBrightness fails when no backlight sysfs exists.
    let br = exec_core_cmd(
        &backend,
        "core.display.brightness",
        CoreCommand::SetDisplayBrightness { percent: 50 },
        ":1.65",
    );
    assert!(matches!(
        br.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));

    // SetWebcam fails when webcam_switch is unsupported.
    let wc = exec_core_cmd(
        &backend,
        "core.webcam.set",
        CoreCommand::SetWebcam { enabled: true },
        ":1.65",
    );
    assert!(matches!(
        wc.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));

    // SetFnLockStatus fails when sysfs is missing and platform returns Unsupported.
    let fl = exec_core_cmd(
        &backend,
        "core.fnlock.set",
        CoreCommand::SetFnLockStatus { enabled: true },
        ":1.65",
    );
    assert!(matches!(
        fl.outcome,
        ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
    ));
}

#[test]
fn dbus_ec_poisoned_and_telemetry_fan_data_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _platform, _sysfs, _) = build_standard_backend(tmp.path());
    backend.activate_hardware();

    // 1. CPU power JSON when sensor_data_collection == false -> {"powerDraw":-1.0}.
    backend.set_sensor_data_collection_status(false).unwrap();
    let disabled: Value = serde_json::from_str(&backend.get_cpu_power_values_json()).unwrap();
    assert_eq!(disabled["powerDraw"].as_f64(), Some(-1.0));
    assert!(disabled.get("pl1W").is_none());

    // 2. Enable telemetry & poll once so latest_telemetry is populated.
    backend.set_sensor_data_collection_status(true).unwrap();
    let _snap = backend.poll_telemetry_once();
    let enabled: Value = serde_json::from_str(&backend.get_cpu_power_values_json()).unwrap();
    assert!(enabled.get("powerDraw").is_some());
    assert!(enabled.get("pl1W").is_some());

    // 3. Fan data when EC is poisoned BEFORE tick_fans_once (uncached path).
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::Ec);
    let cpu_uncached = backend.get_fan_data_cpu();
    let gpu1_uncached = backend.get_fan_data_gpu1();
    let gpu2_uncached = backend.get_fan_data_gpu2();
    assert!(cpu_uncached.contains_key("temp"));
    assert!(gpu1_uncached.contains_key("temp"));
    assert!(gpu2_uncached.contains_key("temp"));

    // ODM power limits returns "[]" when EC poisoned.
    assert_eq!(backend.odm_power_limits_json(), "[]");

    // 4. Fresh backend: populate latest_fans via tick_fans_once(), then poison EC (cached path).
    let tmp2 = tempfile::tempdir().unwrap();
    let (backend2, _, _, _) = build_standard_backend(tmp2.path());
    backend2.activate_hardware();
    let _tick = backend2.tick_fans_once();
    backend2
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::Ec);
    let cpu_cached = backend2.get_fan_data_cpu();
    let gpu1_cached = backend2.get_fan_data_gpu1();
    let gpu2_cached = backend2.get_fan_data_gpu2();
    assert!(cpu_cached.contains_key("speed"));
    assert!(gpu1_cached.contains_key("speed"));
    assert!(gpu2_cached.contains_key("speed"));
}

#[test]
fn dbus_custom_fan_kb_profiles_state_map_and_batch_state_map_edges() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _, _) = build_standard_backend(tmp.path());
    backend.activate_hardware();

    // 1. set_fan_profile & delete_custom_fan_profile.
    let valid_fan = json!({
        "tableCPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 80}],
        "tableGPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 80}]
    })
    .to_string();
    assert!(backend.set_fan_profile("my-fan-1", &valid_fan));
    assert!(backend.delete_custom_fan_profile("my-fan-1"));
    assert!(!backend.delete_custom_fan_profile("my-fan-1"));

    // 2. delete_custom_keyboard_profile: empty, missing, and cleaning up active + saved profile refs.
    assert!(!backend.delete_custom_keyboard_profile("   "));
    assert!(!backend.delete_custom_keyboard_profile("nonexistent-kb"));

    assert!(backend.save_custom_keyboard_profile(
        "kb-del-test",
        "KB Delete Test",
        r#"[{"brightness":100,"red":1,"green":2,"blue":3}]"#,
    ));
    let mut prof = default_office_profile();
    prof.id = "prof-with-kb".into();
    prof.name = "Prof With KB".into();
    prof.selected_keyboard_profile = Some("kb-del-test".into());
    prof.keyboard.keyboard_profile_id = "kb-del-test".into();
    assert!(backend.save_custom_profile(&serde_json::to_string(&prof).unwrap()));
    assert!(backend.set_active_profile("prof-with-kb"));

    assert!(backend.delete_custom_keyboard_profile("kb-del-test"));
    let active_after: UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active_after.selected_keyboard_profile, None);
    assert!(active_after.keyboard.keyboard_profile_id.is_empty());

    // 3. set_state_map: non-active state (`power_bat` while on AC) and clearing active state (`""`).
    let office_id = default_office_profile().id;
    let quiet_id = default_quiet_profile().id;
    assert!(backend.set_state_map("power_bat", &quiet_id));
    assert!(backend.set_state_map("power_ac", ""));
    assert!(!backend.set_state_map("power_ac", "nonexistent-profile"));

    // 4. set_batch_state_map edge cases.
    assert!(!backend.set_batch_state_map("not json"));
    assert!(!backend.set_batch_state_map(r#"{"power_ac":"a","power_ac":"b"}"#));
    assert!(!backend.set_batch_state_map(r#"{"power_ac":"a"} trailing"#));
    assert!(!backend.set_batch_state_map(r#"{"invalid_state":"a"}"#));
    assert!(!backend.set_batch_state_map(r#"{"power_ac":"unknown-profile"}"#));
    // Non-active state only + clearing active state.
    assert!(backend.set_batch_state_map(
        &json!({
            "power_ac": "",
            "power_bat": office_id,
        })
        .to_string()
    ));
    // Active state included -> applies immediately.
    assert!(backend.set_batch_state_map(
        &json!({
            "power_ac": quiet_id,
            "power_bat": office_id,
        })
        .to_string()
    ));
    let active: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active["id"], quiet_id);
}

#[test]
fn dbus_persistence_rollbacks_fnlock_webcam_metrics_wc_and_lightbar() {
    // 1. Sysfs webcam, fn_lock, sensor_data, dgpu_d0, monitor_horizon persistence failures + journal block.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, platform, sysfs, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        assert!(backend.set_webcam(true));
        assert!(platform.read_webcam().unwrap());

        poison_settings_path(tmp.path());
        // set_webcam persistence fails -> rolls back hardware webcam to true!
        assert!(!backend.set_webcam(false));
        assert!(platform.read_webcam().unwrap());

        // set_fn_lock_status sysfs persistence fails -> rolls back sysfs to "0"!
        let fn_lock_path = tmp.path().join("sys/devices/platform/uniwill/fn_lock");
        assert!(backend.set_fn_lock_status(true).is_err());
        assert_eq!(sysfs.read(&fn_lock_path).unwrap().trim(), "0");

        // set_sensor_data_collection_status, set_dgpu_d0_metrics, set_monitor_history_horizon fail on persistence.
        assert!(backend.set_sensor_data_collection_status(false).is_err());
        assert!(backend.set_dgpu_d0_metrics(false).is_err());
        assert!(backend.set_monitor_history_horizon(900).is_err());

        // enable_water_cooler fails on persistence.
        assert!(!backend.enable_water_cooler(true));

        restore_settings_path(tmp.path());

        // turn_off_water_cooler_fan & turn_off_water_cooler_pump & scan_power_devices happy paths.
        assert!(backend.enable_water_cooler(true));
        assert!(backend.turn_off_water_cooler_fan());
        assert!(backend.turn_off_water_cooler_pump());
        let _ = backend.scan_power_devices();

        // Journal blocked error paths on fn_lock, dgpu_d0, monitor_horizon, webcam.
        backend.facade().mark_journal_durability_unknown();
        assert!(backend.set_fn_lock_status(true).is_err());
        assert!(backend.set_dgpu_d0_metrics(true).is_err());
        assert!(backend.set_monitor_history_horizon(1200).is_err());
        assert!(!backend.set_webcam(false));
    }

    // 2. Platform fn_lock (no sysfs fn_lock node): Unsupported, IoError, and persistence rollback.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");

        let mock_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&mock_platform);
        mock_platform.set_mock_fn_lock(false);
        let fault_platform = Arc::new(FaultPlatformBackend::new(mock_platform.clone()));
        let backend =
            build_backend_with(tmp.path(), fault_platform.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        // Normal platform fn_lock persistence failure -> rolls back platform fn_lock to false.
        poison_settings_path(tmp.path());
        assert!(backend.set_fn_lock_status(true).is_err());
        assert!(!mock_platform.read_fn_lock().unwrap());
        restore_settings_path(tmp.path());

        // Platform Unsupported error.
        *fault_platform.fn_lock_mode.lock().unwrap() = FnLockMode::Unsupported;
        let err_u = backend.set_fn_lock_status(true).unwrap_err();
        assert!(err_u.contains("not supported"));

        // Platform IoError.
        *fault_platform.fn_lock_mode.lock().unwrap() = FnLockMode::IoError;
        let err_io = backend.set_fn_lock_status(true).unwrap_err();
        assert_eq!(err_io, "Failed to write Fn-Lock status");

        // get_fn_lock_supported when EC poisoned -> false.
        *fault_platform.fn_lock_mode.lock().unwrap() = FnLockMode::Normal;
        assert!(backend.get_fn_lock_supported());
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);
        assert!(!backend.get_fn_lock_supported());
    }

    // 3. Water cooler unavailable & unsupported vendor lightbar/temp-profile clear paths.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.device.vendor = DeviceVendor::Unsupported;
        caps.device.water_cooler_supported = false;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();

        assert!(!backend.enable_water_cooler(true));
        assert!(!backend.trigger_lightbar_animation(true));
        assert!(!backend.trigger_lightbar_notification(false));
        // Clear temp profile on Unsupported vendor takes passive-mode branch (`dbus_impl.rs:3300-3365`).
        assert!(backend.set_temp_profile(""));
    }
}

#[test]
fn dbus_mutation_gate_shutdown_rejects_all_setters() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _, _) = build_standard_backend(tmp.path());
    backend.activate_hardware();

    // Begin shutdown so MutationGatePolicy::PreLock / PreLockWithJournal / allows_mutation reject.
    backend.begin_shutdown();

    let prof_json = serde_json::to_string(&default_high_performance_profile()).unwrap();
    let pts_json = serde_json::to_string(&vec![FanPoint {
        temp: 50,
        speed: 40,
    }])
    .unwrap();

    assert!(!backend.set_power_device_settings_json("{}"));
    assert!(!backend.scan_power_devices());
    assert!(!backend.set_lightbar_settings_json("{}"));
    assert!(!backend.trigger_lightbar_animation(true));
    assert!(!backend.trigger_lightbar_notification(false));
    assert!(!backend.set_manual_power_mode("auto"));
    assert!(!backend.register_power_request("app", "reason", "power_ac"));
    assert!(!backend.unregister_power_request("app"));
    assert!(!backend.set_temp_profile("quiet"));
    assert!(!backend.set_active_profile(&default_office_profile().id));
    assert!(!backend.apply_profile(&prof_json));
    assert!(!backend.set_fan_profile_cpu(&pts_json));
    assert!(!backend.set_fan_profile_dgpu(&pts_json));
    assert!(!backend.apply_fan_profiles("{}"));
    assert!(!backend.revert_fan_profiles());
    assert!(!backend.add_custom_profile(&prof_json));
    assert!(!backend.save_custom_profile(&prof_json));
    assert!(!backend.delete_custom_profile("any"));
    assert!(!backend.update_custom_profile(&prof_json));
    assert!(!backend.set_fan_profile("f1", "{}"));
    assert!(!backend.set_state_map("power_ac", "quiet"));
    assert!(!backend.set_batch_state_map("{}"));
    assert!(!backend.set_keyboard_backlight_states_json("[]"));
    assert!(!backend.save_custom_keyboard_profile("k1", "K1", "[]"));
    assert!(!backend.delete_custom_keyboard_profile("k1"));
    assert!(!backend.save_custom_fan_profile("f1", "F1", "{}"));
    assert!(!backend.delete_custom_fan_profile("f1"));
    assert!(!backend.set_charging_profile("balanced"));
    assert!(!backend.set_charging_priority("performance"));
    assert!(!backend.set_charge_start_threshold(40));
    assert!(!backend.set_charge_end_threshold(80));
    assert!(!backend.set_charge_type("Standard"));
    assert!(backend.set_fn_lock_status(true).is_err());
    assert!(backend.set_sensor_data_collection_status(true).is_err());
    assert!(backend.set_dgpu_d0_metrics(true).is_err());
    assert!(!backend.set_nvidia_power_offset(10));
    assert!(!backend.enable_water_cooler(true));
    assert!(!backend.set_water_cooler_fan_speed(50));
    assert!(!backend.set_water_cooler_pump_voltage(2));
    assert!(!backend.set_water_cooler_led_color(10, 20, 30, 0));
    assert!(!backend.turn_off_water_cooler_led());
    assert!(!backend.turn_off_water_cooler_fan());
    assert!(!backend.turn_off_water_cooler_pump());
    assert!(!backend.set_water_cooler_auto_control(true));
    assert!(backend.set_monitor_history_horizon(600).is_err());
    assert!(!backend.set_mode_button_action("firmware".into()));
    assert!(!backend.set_hotkey_action("fn_f2".into(), "lock_screen".into()));
}

// ===========================================================================
// PART 3: Second-Pass Targeted Branch Coverage (charging.rs & dbus_impl.rs)
// ===========================================================================

#[test]
fn charging_second_pass_clean_rollbacks_and_non_explicit_cfg_skips() {
    // 1. Sysfs second-write failure where rollback succeeds (`charging.rs:2054`).
    {
        struct FailFirstWriteOnlySysfs {
            inner: Arc<MockSysfs>,
            fail_once_path: PathBuf,
            failed_once: AtomicBool,
        }
        impl Sysfs for FailFirstWriteOnlySysfs {
            fn read(&self, path: &Path) -> io::Result<String> {
                self.inner.read(path)
            }
            fn write(&self, path: &Path, content: &str) -> io::Result<()> {
                if path == self.fail_once_path && !self.failed_once.swap(true, Ordering::SeqCst) {
                    return Err(io::Error::other("injected one-shot write failure"));
                }
                self.inner.write(path, content)
            }
            fn exists(&self, path: &Path) -> bool {
                self.inner.exists(path)
            }
            fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
                self.inner.read_dir(path)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let end_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_end_threshold");
        let oneshot_sysfs = Arc::new(FailFirstWriteOnlySysfs {
            inner: raw_sysfs.clone(),
            fail_once_path: end_path,
            failed_once: AtomicBool::new(false),
        });
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(tmp.path(), platform, oneshot_sysfs, build_lighting());
        backend.activate_hardware();

        // Lowering end (40..80 -> 30..70): start=30 succeeds, end=70 fails once, rollback restores (40, 80) cleanly!
        let resp = exec_core_cmd(
            &backend,
            "core.power.set_charge_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.70",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err)
                if err.message.contains("second charge threshold write failed")
                    && err.message.contains("prior charge thresholds restored")
        ));
        assert_eq!(backend.get_charge_start_threshold(), 40);
        assert_eq!(backend.get_charge_end_threshold(), 80);
    }

    // 2. EC fallback: (a) readback mismatch with clean rollback (`2179`),
    //    (b) persistence failure with `eff_prev_ec == None` (`2220-2223`),
    //    (c) `restore_ec_charge_pair_hardware` with readback Unsupported (`2336`) and IoError (`2337`),
    //    (d) `IoErrorMutated` where rollback fails (`2158-2159`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        sysfs.set_file(tmp.path().join("sys/devices/system/cpu/present"), "0-1");

        let mock_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&mock_platform);

        struct SequenceEcPlatform {
            inner: Arc<MockPlatformBackend>,
            read_results: Mutex<Vec<Result<(u8, u8), PlatformError>>>,
            write_results: Mutex<Vec<Result<(), PlatformError>>>,
        }
        impl PlatformBackend for SequenceEcPlatform {
            fn kind(&self) -> PlatformBackendKind {
                self.inner.kind()
            }
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn capabilities(&self) -> PlatformCapabilities {
                self.inner.capabilities()
            }
            fn read_fan_temp(&self, i: usize) -> Result<i32, PlatformError> {
                self.inner.read_fan_temp(i)
            }
            fn read_fan_speed_percent(&self, i: usize) -> Result<u8, PlatformError> {
                self.inner.read_fan_speed_percent(i)
            }
            fn set_fan_speed_percent(&self, i: usize, p: u8) -> Result<(), PlatformError> {
                self.inner.set_fan_speed_percent(i, p)
            }
            fn set_fans_auto(&self) -> Result<(), PlatformError> {
                self.inner.set_fans_auto()
            }
            fn read_tdp(&self, i: usize) -> Result<i32, PlatformError> {
                self.inner.read_tdp(i)
            }
            fn read_tdp_limits(&self, i: usize) -> Result<(i32, i32), PlatformError> {
                self.inner.read_tdp_limits(i)
            }
            fn set_tdp(&self, i: usize, w: i32) -> Result<(), PlatformError> {
                self.inner.set_tdp(i, w)
            }
            fn set_perf_profile(&self, c: i32) -> Result<(), PlatformError> {
                self.inner.set_perf_profile(c)
            }
            fn set_mode_enable(&self, e: bool) -> Result<(), PlatformError> {
                self.inner.set_mode_enable(e)
            }
            fn set_mode(&self, m: i32) -> Result<(), PlatformError> {
                self.inner.set_mode(m)
            }
            fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
                let mut q = self.read_results.lock().unwrap();
                if !q.is_empty() {
                    q.remove(0)
                } else {
                    self.inner.read_charge_thresholds()
                }
            }
            fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
                let mut q = self.write_results.lock().unwrap();
                if !q.is_empty() {
                    q.remove(0)
                } else {
                    self.inner.set_charge_thresholds(start, end)
                }
            }
        }

        let seq_plat = Arc::new(SequenceEcPlatform {
            inner: mock_platform.clone(),
            read_results: Mutex::new(Vec::new()),
            write_results: Mutex::new(Vec::new()),
        });
        let backend = build_backend_with(tmp.path(), seq_plat.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        // (a) Readback mismatch (reads (40,80), writes Ok, reads (10,20) -> mismatch -> restores (40,80), reads (40,80) -> clean_rollback!)
        *seq_plat.read_results.lock().unwrap() = vec![Ok((40, 80)), Ok((10, 20)), Ok((40, 80))];
        *seq_plat.write_results.lock().unwrap() = vec![Ok(()), Ok(())];
        let resp = exec_core_cmd(
            &backend,
            "core.power.set_charge_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 50,
                end_percent: 90,
            },
            ":1.71",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err)
                if err.message.contains("readback mismatch")
                    && err.message.contains("prior charge thresholds restored")
        ));

        // (b) Write error with mutated hardware + restore write fails -> degraded (`2158-2159`).
        *seq_plat.read_results.lock().unwrap() = vec![Ok((40, 80)), Ok((10, 20))];
        *seq_plat.write_results.lock().unwrap() = vec![
            Err(PlatformError::Io {
                context: "w1",
                source: io::Error::other("fail1"),
            }),
            Err(PlatformError::Io {
                context: "w2",
                source: io::Error::other("fail2"),
            }),
        ];
        let resp = exec_core_cmd(
            &backend,
            "core.power.set_charge_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 50,
                end_percent: 90,
            },
            ":1.71",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err) if err.message.contains("degraded")
        ));

        // (c) `restore_ec_charge_pair_hardware` readback returns Unsupported (`2336`) -> clean rollback!
        *seq_plat.read_results.lock().unwrap() = vec![
            Ok((40, 80)),
            Ok((10, 20)),
            Err(PlatformError::Unsupported("no readback")),
        ];
        *seq_plat.write_results.lock().unwrap() = vec![Ok(()), Ok(())];
        let resp = exec_core_cmd(
            &backend,
            "core.power.set_charge_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 50,
                end_percent: 90,
            },
            ":1.71",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err)
                if err.message.contains("prior charge thresholds restored")
        ));

        // (d) `restore_ec_charge_pair_hardware` readback returns IoError (`2337`) -> degraded!
        *seq_plat.read_results.lock().unwrap() = vec![
            Ok((40, 80)),
            Ok((10, 20)),
            Err(PlatformError::Io {
                context: "rb_read",
                source: io::Error::other("rb read fail"),
            }),
        ];
        *seq_plat.write_results.lock().unwrap() = vec![Ok(()), Ok(())];
        let resp = exec_core_cmd(
            &backend,
            "core.power.set_charge_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 50,
                end_percent: 90,
            },
            ":1.71",
        );
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err) if err.message.contains("degraded")
        ));

        // (e) Persistence failure with `eff_prev_ec == None` (`2220-2223`) -> degraded!
        poison_settings_path(tmp.path());
        *seq_plat.read_results.lock().unwrap() = vec![
            Err(PlatformError::Unsupported("no baseline")),
            Err(PlatformError::Unsupported("no readback")),
        ];
        *seq_plat.write_results.lock().unwrap() = vec![Ok(())];
        let resp = exec_core_cmd(
            &backend,
            "core.power.set_charge_thresholds",
            CoreCommand::SetChargeThresholds {
                start_percent: 50,
                end_percent: 90,
            },
            ":1.71",
        );
        restore_settings_path(tmp.path());
        assert!(matches!(
            &resp.outcome,
            ActionOutcome::Rejected(err)
                if err.message.contains("failed to persist") && err.message.contains("degraded")
        ));
    }

    // 3. Non-explicit persisted charging settings skipped when unavailable (`766-768`, `823-824`, `875-876`)
    //    and `apply_charging_settings_for_profile` rollback on failure (`1704-1706`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let prof_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_profile");
        raw_sysfs.set_file(prof_dir.join("charging_profiles_available"), "balanced");
        raw_sysfs.set_file(prof_dir.join("charging_profile"), "balanced");
        let prio_dir = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_priority");
        raw_sysfs.set_file(prio_dir.join("charging_prios_available"), "charge_battery");
        raw_sysfs.set_file(prio_dir.join("charging_prio"), "charge_battery");

        let mut cfg = ucc_config::create_default_settings();
        cfg.charging_profile = Some("stale_unavailable_profile".into());
        cfg.charging_priority = Some("stale_unavailable_prio".into());
        cfg.charge_start_threshold = Some(40);
        cfg.charge_end_threshold = Some(80);
        ConfigManager::with_custom_path(tmp.path().join("settings.json"))
            .save(&cfg)
            .unwrap();

        let fault_sysfs = Arc::new(FaultSysfs::new(raw_sysfs.clone()));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, fault_sysfs.clone(), build_lighting());
        backend.activate_hardware();
        assert_eq!(
            raw_sysfs
                .get_file(prof_dir.join("charging_profile"))
                .unwrap()
                .trim(),
            "balanced",
            "unavailable persisted charging_profile must be skipped"
        );
        assert_eq!(
            raw_sysfs
                .get_file(prio_dir.join("charging_prio"))
                .unwrap()
                .trim(),
            "charge_battery",
            "unavailable persisted charging_priority must be skipped"
        );

        // Seed distinct thresholds so failed end-threshold write exercises rollback.
        let start_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_start_threshold");
        let end_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_end_threshold");
        raw_sysfs.set_file(&start_path, "20");
        raw_sysfs.set_file(&end_path, "95");

        // Trigger `apply_charging_settings_for_profile` failure -> rollback (`1704-1706`) via reconcile_power_state.
        fault_sysfs.set_fail_writes_on(end_path.clone(), true);
        backend.reconcile_power_state(true);
        assert_eq!(
            raw_sysfs.get_file(&start_path).unwrap().trim(),
            "40",
            "failed end-threshold write must roll back start threshold to committed baseline (40)"
        );
        assert_eq!(
            raw_sysfs.get_file(&end_path).unwrap().trim(),
            "95",
            "failed end-threshold write must preserve prior end threshold"
        );

        fault_sysfs.set_fail_writes_on(end_path.clone(), false);
        backend.reconcile_power_state(true);
        assert_eq!(
            raw_sysfs.get_file(&start_path).unwrap().trim(),
            "40",
            "reconcile after clearing fault must apply persisted start threshold"
        );
        assert_eq!(
            raw_sysfs.get_file(&end_path).unwrap().trim(),
            "80",
            "reconcile after clearing fault must apply persisted end threshold"
        );
    }
}

#[test]
fn dbus_second_pass_suspending_lightbar_errors_fnlock_rollback_and_aliases() {
    // 1. Suspending (`cooler_suspending == true`): hits `read_pmsc_mode_label` (143) and
    //    `get_fan_data_cpu/gpu1/gpu2` both uncached (516-518, 556-558, 596-598) and cached (507-508, 547-548, 587-588).
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();
        backend.mark_suspending_immediate();

        let power: Value =
            serde_json::from_str(&backend.get_cpu_power_values_json()).expect("valid power JSON");
        assert!(power.is_object(), "power JSON must be an object: {power}");
        for (label, map) in [
            ("cpu", backend.get_fan_data_cpu()),
            ("gpu1", backend.get_fan_data_gpu1()),
            ("gpu2", backend.get_fan_data_gpu2()),
        ] {
            assert!(
                map.contains_key("temp") && map.contains_key("speed"),
                "uncached suspending {label} fan data must include temp/speed keys: {:?}",
                map.keys().collect::<Vec<_>>()
            );
        }
    }
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();
        let snap = backend.tick_fans_once();
        assert!(
            !snap.temps_c.is_empty(),
            "tick_fans_once must populate cached fan readings before suspend"
        );
        backend.mark_suspending_immediate();

        for (label, map) in [
            ("cpu", backend.get_fan_data_cpu()),
            ("gpu1", backend.get_fan_data_gpu1()),
            ("gpu2", backend.get_fan_data_gpu2()),
        ] {
            assert!(
                map.contains_key("temp") && map.contains_key("speed"),
                "cached suspending {label} fan data must include temp/speed keys: {:?}",
                map.keys().collect::<Vec<_>>()
            );
        }
    }

    // 2. Lightbar write error paths (`trigger_lightbar_animation(false)` & `trigger_lightbar_notification(false)`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, lighting) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        assert!(backend.set_lightbar_settings_json(
            &json!({
                "managed": true,
                "welcome_anim": false,
                "power_settings": {
                    "ac": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] }
                }
            })
            .to_string()
        ));
        lighting.set_fail_on_lightbar_write(true);
        assert!(!backend.trigger_lightbar_animation(false));
        assert!(!backend.trigger_lightbar_notification(false));
        lighting.set_fail_on_lightbar_write(false);
    }

    // 3. `set_batch_state_map` non-map JSON (`1577-1579`), `set_charge_type` missing `charge_type` file (`2190`),
    //    `set_fn_lock_status` sysfs rollback write failure (`2283-2291`), `SaveCustomProfile` (`3584`),
    //    `"performance"` alias (`3488`), `get_diagnostics_json` before activate (`3258-3259`),
    //    `execute_action_json_with_deadline` `(None, Some(rem))` (`2884`) and `(None, Some(p))` (`2993`, `3010`),
    //    and `set_temp_profile("")` on Unsupported with cleared state_map (`3327-3329`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let fault_sysfs = Arc::new(FaultSysfs::new(raw_sysfs.clone()));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, fault_sysfs.clone(), build_lighting());

        // Diagnostics before activate_hardware (`3258-3259`).
        let diag_before: Value = serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
        assert_eq!(diag_before["domain_health"]["ec"], "healthy");

        backend.activate_hardware();

        // Non-map JSON hits `UniqueStateMapVisitor::expecting`.
        assert!(!backend.set_batch_state_map("12345"));

        // `SaveCustomProfile` (`3584`) and `"performance"` alias (`3488`).
        let mut p = UccProfile::new("save-custom-m16", "Save Custom M16");
        p.odm_power_limits = vec![40, 60, 80];
        assert!(matches!(
            exec_core_cmd(
                &backend,
                "core.profile.save",
                CoreCommand::SaveCustomProfile {
                    profile_json: serde_json::to_string(&p).unwrap(),
                },
                ":1.80"
            )
            .outcome,
            ActionOutcome::Applied { .. }
        ));
        assert!(matches!(
            exec_core_cmd(
                &backend,
                "core.profile.set_temp",
                CoreCommand::SetTempProfile {
                    profile_id: "performance".into(),
                },
                ":1.80"
            )
            .outcome,
            ActionOutcome::Applied { .. }
        ));

        // `execute_action_json_with_deadline` with `(None, Some(rem))` and payload `deadline_ms`.
        let req_p = ActionRequest {
            id: ActionId::new(
                CoreCommand::SetSensorDataCollectionStatus { enabled: true }.action_id_str(),
            ),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: Some(5_000),
            payload: ActionPayload::Core(CoreCommand::SetSensorDataCollectionStatus {
                enabled: true,
            }),
            lease: None,
        };
        let req_p_json = serde_json::to_string(&req_p).unwrap();
        let r1: ExecuteActionResponseDto =
            serde_json::from_str(&backend.execute_action_json_with_deadline(
                &req_p_json,
                ":1.80",
                Some(1000),
                PrivilegeLevel::ManageHardware,
                false,
                None,
                Some(Duration::from_secs(5)),
            ))
            .unwrap();
        assert!(matches!(r1.outcome, ActionOutcome::Applied { .. }));

        let r2: ExecuteActionResponseDto =
            serde_json::from_str(&backend.execute_action_json_with_deadline(
                &req_p_json,
                ":1.80",
                Some(1000),
                PrivilegeLevel::ManageHardware,
                false,
                None,
                None,
            ))
            .unwrap();
        assert!(matches!(r2.outcome, ActionOutcome::Applied { .. }));

        // `set_fn_lock_status` sysfs rollback write fails (`2283-2291`).
        let fn_lock_path = tmp.path().join("sys/devices/platform/uniwill/fn_lock");
        poison_settings_path(tmp.path());
        fault_sysfs.set_fail_after_writes(fn_lock_path.clone(), Some(1));
        assert!(backend.set_fn_lock_status(true).is_err());
        fault_sysfs.set_fail_after_writes(fn_lock_path, None);
        restore_settings_path(tmp.path());

        // Poison Ec domain -> `set_active_profile`, `apply_profile`, `update_custom_profile`, `ClearTempProfile` fail.
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);
        assert!(!backend.set_active_profile(&default_office_profile().id));
        assert!(!backend.apply_profile(&serde_json::to_string(&default_office_profile()).unwrap()));
        assert!(!backend.update_custom_profile(&serde_json::to_string(&p).unwrap()));
        let clr = exec_core_cmd(
            &backend,
            "core.profile.clear_temp",
            CoreCommand::ClearTempProfile,
            ":1.80",
        );
        assert!(matches!(
            clr.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
        ));
    }

    // 4. `set_charge_type` when BAT0 exists without `charge_type` file (`2190`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        sysfs.set_file(
            tmp.path().join("sys/class/power_supply/BAT0/type"),
            "Battery",
        );
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();
        assert!(!backend.set_charge_type("Standard"));
    }

    // 5. Unsupported vendor `set_temp_profile("")` with cleared state_map -> active_profile fallback (`3327-3329`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.device.vendor = DeviceVendor::Unsupported;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();
        assert!(backend.set_state_map("power_ac", ""));
        assert!(backend.set_temp_profile(""));
    }
}
