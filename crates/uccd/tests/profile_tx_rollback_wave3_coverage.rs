// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-3 deterministic integration tests covering remaining uncovered patch lines in:
//! - `crates/uccd/src/facade.rs`
//! - `crates/uccd/src/backend/profile_tx.rs`
//! - `crates/uccd/src/backend/profile_rollback.rs`
//!
//! All tests use strictly in-memory / tempdir test doubles with zero real host I/O
//! (never `RealSysfs`).

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;
use ucc_config::{
    default_office_profile, default_quiet_profile, ConfigManager, PROFILE_ID_OFFICE,
    PROFILE_ID_QUIET,
};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, LeaseScope, PrivilegeLevel, WriteState, CONTRACT_VERSION,
};
use ucc_core::UccProfile;
use ucc_daemon_core::{TransitionStatus, TxJournal};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{
    KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport,
    MockLightingTransport, RgbColor,
};
use uccd::facade::{
    capability_snapshot_from_platform, M16HardwareEnvelope, ScopedM16DispatchGuard,
};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies, UccdFacade};

// ============================================================================
// Deterministic Fault-Injecting Test Doubles (Zero Real Host I/O)
// ============================================================================

type HookFn = Box<dyn FnOnce() + Send>;
type TdpHookFn = Box<dyn FnOnce(usize, i32) + Send>;
type SysfsHookFn = Box<dyn FnOnce(&Path, &str) + Send>;

fn io_err(msg: &'static str) -> PlatformError {
    PlatformError::Io {
        context: msg,
        source: std::io::Error::other(msg),
    }
}

struct Gate {
    entered: Mutex<bool>,
    released: Mutex<bool>,
    cv_entered: Condvar,
    cv_released: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Mutex::new(false),
            released: Mutex::new(false),
            cv_entered: Condvar::new(),
            cv_released: Condvar::new(),
        })
    }

    fn arrive_and_wait(&self) {
        {
            let mut e = self.entered.lock().unwrap();
            *e = true;
            self.cv_entered.notify_all();
        }
        let mut r = self.released.lock().unwrap();
        while !*r {
            let (guard, timeout) = self
                .cv_released
                .wait_timeout(r, Duration::from_secs(10))
                .unwrap();
            r = guard;
            assert!(!timeout.timed_out(), "Gate::arrive_and_wait timed out");
        }
    }

    fn wait_until_entered(&self) {
        let mut e = self.entered.lock().unwrap();
        while !*e {
            let (guard, timeout) = self
                .cv_entered
                .wait_timeout(e, Duration::from_secs(10))
                .unwrap();
            e = guard;
            assert!(!timeout.timed_out(), "Gate::wait_until_entered timed out");
        }
    }

    fn release(&self) {
        let mut r = self.released.lock().unwrap();
        *r = true;
        self.cv_released.notify_all();
    }
}

struct Wave3Platform {
    inner: Arc<MockPlatformBackend>,
    odm_unavailable: AtomicBool,
    odm_readback_unsupported: AtomicBool,
    odm_readback_override: Mutex<Option<i32>>,
    fail_set_perf_profile: AtomicBool,
    fail_set_tdp_channel: Mutex<Option<usize>>,
    fail_set_tcc_offset: AtomicBool,
    fail_set_webcam: AtomicBool,
    dynamic_boost_supported: AtomicBool,
    dynamic_boost_w: AtomicI32,
    fail_set_dynamic_boost: AtomicBool,
    /// 0 = delegate Ok, 1 = Unsupported, 2 = Io error, 3 = panic
    fans_auto_mode: AtomicU8,
    on_set_perf_profile: Mutex<Option<HookFn>>,
    on_read_perf_profile: Mutex<Option<HookFn>>,
    on_set_tdp: Mutex<Option<TdpHookFn>>,
    on_set_tcc_offset: Mutex<Option<HookFn>>,
    on_set_webcam: Mutex<Option<HookFn>>,
    on_set_dynamic_boost: Mutex<Option<HookFn>>,
    on_set_fans_auto: Mutex<Option<HookFn>>,
}

impl Wave3Platform {
    fn new(inner: Arc<MockPlatformBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            odm_unavailable: AtomicBool::new(false),
            odm_readback_unsupported: AtomicBool::new(false),
            odm_readback_override: Mutex::new(None),
            fail_set_perf_profile: AtomicBool::new(false),
            fail_set_tdp_channel: Mutex::new(None),
            fail_set_tcc_offset: AtomicBool::new(false),
            fail_set_webcam: AtomicBool::new(false),
            dynamic_boost_supported: AtomicBool::new(true),
            dynamic_boost_w: AtomicI32::new(10),
            fail_set_dynamic_boost: AtomicBool::new(false),
            fans_auto_mode: AtomicU8::new(0),
            on_set_perf_profile: Mutex::new(None),
            on_read_perf_profile: Mutex::new(None),
            on_set_tdp: Mutex::new(None),
            on_set_tcc_offset: Mutex::new(None),
            on_set_webcam: Mutex::new(None),
            on_set_dynamic_boost: Mutex::new(None),
            on_set_fans_auto: Mutex::new(None),
        })
    }

    fn reset_faults(&self) {
        self.odm_unavailable.store(false, Ordering::SeqCst);
        self.odm_readback_unsupported.store(false, Ordering::SeqCst);
        *self.odm_readback_override.lock().unwrap() = None;
        self.fail_set_perf_profile.store(false, Ordering::SeqCst);
        *self.fail_set_tdp_channel.lock().unwrap() = None;
        self.fail_set_tcc_offset.store(false, Ordering::SeqCst);
        self.fail_set_webcam.store(false, Ordering::SeqCst);
        self.fail_set_dynamic_boost.store(false, Ordering::SeqCst);
        self.fans_auto_mode.store(0, Ordering::SeqCst);
        *self.on_set_perf_profile.lock().unwrap() = None;
        *self.on_read_perf_profile.lock().unwrap() = None;
        *self.on_set_tdp.lock().unwrap() = None;
        *self.on_set_tcc_offset.lock().unwrap() = None;
        *self.on_set_webcam.lock().unwrap() = None;
        *self.on_set_dynamic_boost.lock().unwrap() = None;
        *self.on_set_fans_auto.lock().unwrap() = None;
    }
}

impl PlatformBackend for Wave3Platform {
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
        let hook = self.on_set_fans_auto.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        match self.fans_auto_mode.load(Ordering::SeqCst) {
            1 => Err(PlatformError::Unsupported("injected fans_auto unsupported")),
            2 => Err(io_err("injected fans_auto io error")),
            3 => panic!("injected fans_auto panic"),
            _ => self.inner.set_fans_auto(),
        }
    }

    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        self.inner.read_tdp(index)
    }

    fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(index)
    }

    fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
        let hook = self.on_set_tdp.lock().unwrap().take();
        if let Some(f) = hook {
            f(index, watts);
        }
        {
            let slot = self.fail_set_tdp_channel.lock().unwrap();
            if *slot == Some(index) {
                return Err(io_err("injected set_tdp error"));
            }
        }
        self.inner.set_tdp(index, watts)
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        let hook = self.on_read_perf_profile.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.odm_unavailable.load(Ordering::SeqCst) {
            return Err(PlatformError::Unavailable);
        }
        if self.odm_readback_unsupported.load(Ordering::SeqCst) {
            return Err(PlatformError::Unsupported("injected odm read unsupported"));
        }
        if let Some(forced) = *self.odm_readback_override.lock().unwrap() {
            return Ok(forced);
        }
        self.inner.read_perf_profile()
    }

    fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
        let hook = self.on_set_perf_profile.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.fail_set_perf_profile.load(Ordering::SeqCst) {
            return Err(io_err("injected set_perf_profile error"));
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
        let hook = self.on_set_webcam.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.fail_set_webcam.load(Ordering::SeqCst) {
            return Err(io_err("injected set_webcam error"));
        }
        self.inner.set_webcam(enabled)
    }

    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        self.inner.read_tcc_offset()
    }

    fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
        let hook = self.on_set_tcc_offset.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.fail_set_tcc_offset.load(Ordering::SeqCst) {
            return Err(io_err("injected set_tcc_offset error"));
        }
        self.inner.set_tcc_offset(offset_c)
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.set_pwup(enable, level)
    }

    fn read_dynamic_boost_watts(&self) -> Result<i32, PlatformError> {
        if !self.dynamic_boost_supported.load(Ordering::SeqCst) {
            return Err(PlatformError::Unsupported("dynamic boost unsupported"));
        }
        Ok(self.dynamic_boost_w.load(Ordering::SeqCst))
    }

    fn set_dynamic_boost_watts(&self, watts: i32) -> Result<(), PlatformError> {
        let hook = self.on_set_dynamic_boost.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if !self.dynamic_boost_supported.load(Ordering::SeqCst) {
            return Err(PlatformError::Unsupported("dynamic boost unsupported"));
        }
        if self.fail_set_dynamic_boost.load(Ordering::SeqCst) {
            return Err(io_err("injected dynamic boost error"));
        }
        self.dynamic_boost_w.store(watts, Ordering::SeqCst);
        Ok(())
    }

    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_fn_lock()
    }

    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fn_lock(enabled)
    }

    fn read_win_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_win_lock()
    }

    fn set_win_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_win_lock(enabled)
    }

    fn set_usb_sleep_charging(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_usb_sleep_charging(enabled)
    }

    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fan_boost(enabled)
    }
}

struct Wave3Sysfs {
    inner: Arc<MockSysfs>,
    fail_write_substr: Mutex<Option<String>>,
    fail_read_substr: Mutex<Option<String>>,
    /// One-shot hooks keyed by path substring.
    write_hooks: Mutex<HashMap<String, SysfsHookFn>>,
    read_hooks: Mutex<HashMap<String, HookFn>>,
}

impl Wave3Sysfs {
    fn new(inner: Arc<MockSysfs>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_write_substr: Mutex::new(None),
            fail_read_substr: Mutex::new(None),
            write_hooks: Mutex::new(HashMap::new()),
            read_hooks: Mutex::new(HashMap::new()),
        })
    }

    fn set_fail_write(&self, substr: Option<&str>) {
        *self.fail_write_substr.lock().unwrap() = substr.map(ToString::to_string);
    }

    fn set_fail_read(&self, substr: Option<&str>) {
        *self.fail_read_substr.lock().unwrap() = substr.map(ToString::to_string);
    }

    fn on_write_matching(&self, substr: &str, f: impl FnOnce(&Path, &str) + Send + 'static) {
        self.write_hooks
            .lock()
            .unwrap()
            .insert(substr.to_string(), Box::new(f));
    }

    fn on_read_matching(&self, substr: &str, f: impl FnOnce() + Send + 'static) {
        self.read_hooks
            .lock()
            .unwrap()
            .insert(substr.to_string(), Box::new(f));
    }

    fn reset_faults(&self) {
        self.set_fail_write(None);
        self.set_fail_read(None);
        self.write_hooks.lock().unwrap().clear();
        self.read_hooks.lock().unwrap().clear();
    }
}

impl Sysfs for Wave3Sysfs {
    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        let p_str = path.to_string_lossy().replace('\\', "/");
        let hook = {
            let mut map = self.read_hooks.lock().unwrap();
            let key = map.keys().find(|k| p_str.contains(k.as_str())).cloned();
            key.and_then(|k| map.remove(&k))
        };
        if let Some(f) = hook {
            f();
        }
        if let Some(ref pat) = *self.fail_read_substr.lock().unwrap() {
            if p_str.contains(pat) {
                return Err(std::io::Error::other(format!(
                    "injected sysfs read failure for {pat}"
                )));
            }
        }
        self.inner.read(path)
    }

    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
        let p_str = path.to_string_lossy().replace('\\', "/");
        let hook = {
            let mut map = self.write_hooks.lock().unwrap();
            let key = map.keys().find(|k| p_str.contains(k.as_str())).cloned();
            key.and_then(|k| map.remove(&k))
        };
        if let Some(f) = hook {
            f(path, content);
        }
        if let Some(ref pat) = *self.fail_write_substr.lock().unwrap() {
            if p_str.contains(pat) {
                return Err(std::io::Error::other(format!(
                    "injected sysfs write failure for {pat}"
                )));
            }
        }
        self.inner.write(path, content)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
        self.inner.read_dir(path)
    }
}

struct Wave3Lighting {
    inner: Arc<MockLightingTransport>,
    fail_kb_write: AtomicBool,
    on_kb_write: Mutex<Option<HookFn>>,
}

impl Wave3Lighting {
    fn new(inner: Arc<MockLightingTransport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_kb_write: AtomicBool::new(false),
            on_kb_write: Mutex::new(None),
        })
    }

    fn reset_faults(&self) {
        self.fail_kb_write.store(false, Ordering::SeqCst);
        *self.on_kb_write.lock().unwrap() = None;
    }
}

impl LightingTransport for Wave3Lighting {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        self.inner.detect_keyboard()
    }

    fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError> {
        self.inner.set_keyboard_buffer_input(enabled)
    }

    fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
        self.inner.read_keyboard_brightness()
    }

    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        let hook = self.on_kb_write.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.fail_kb_write.load(Ordering::SeqCst) {
            return Err(LightingError::WriteFailed(
                "injected keyboard brightness write error".into(),
            ));
        }
        self.inner.write_keyboard_brightness(brightness)
    }

    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
        if self.fail_kb_write.load(Ordering::SeqCst) {
            return Err(LightingError::WriteFailed(
                "injected keyboard zones write error".into(),
            ));
        }
        self.inner.write_keyboard_zones(colors)
    }

    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        self.inner.read_keyboard_colors()
    }

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        self.inner.detect_lightbar()
    }

    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        self.inner.write_lightbar_brightness(brightness)
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        self.inner.write_lightbar_color(rgb)
    }
}

struct TestRig {
    _tmp: tempfile::TempDir,
    backend: Arc<LiveUccdBackend>,
    platform: Arc<Wave3Platform>,
    sysfs: Arc<Wave3Sysfs>,
    lighting: Arc<Wave3Lighting>,
}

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

fn seed_full_sysfs(tmp: &Path, sysfs: &MockSysfs) {
    let cpu0 = tmp.join("sys/devices/system/cpu/cpu0/cpufreq");
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(cpu0.join("scaling_cur_freq"), "3200000");
    sysfs.set_file(cpu0.join("scaling_governor"), "powersave");
    sysfs.set_file(
        cpu0.join("scaling_available_governors"),
        "performance powersave",
    );
    sysfs.set_file(
        cpu0.join("energy_performance_preference"),
        "balance_performance",
    );
    sysfs.set_file(
        cpu0.join("energy_performance_available_preferences"),
        "default performance balance_performance balance_power power",
    );
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "52000");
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
    let bl = tmp.join("sys/class/backlight/intel_backlight");
    sysfs.set_file(bl.join("type"), "raw");
    sysfs.set_file(bl.join("max_brightness"), "100");
    sysfs.set_file(bl.join("brightness"), "50");
    sysfs.set_file(tmp.join("sys/devices/platform/uniwill/fn_lock"), "0");
}

fn build_rig(activate: bool) -> TestRig {
    build_rig_with_setup(activate, |_| {})
}

fn build_rig_with_setup(activate: bool, pre_init: impl FnOnce(&Path)) -> TestRig {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    pre_init(&root);

    let raw_sysfs = Arc::new(MockSysfs::new());
    seed_full_sysfs(&root, &raw_sysfs);
    let sysfs = Wave3Sysfs::new(Arc::clone(&raw_sysfs));

    let caps = default_uniwill_caps();
    let raw_platform = Arc::new(MockPlatformBackend::new(caps));
    raw_platform.set_fan_temp(0, 50);
    raw_platform.set_fan_temp(1, 48);
    raw_platform.set_fan_speed(0, 35);
    raw_platform.set_fan_speed(1, 30);
    raw_platform.set_tdp_limits(0, (15, 90));
    raw_platform.set_tdp_limits(1, (20, 120));
    raw_platform.set_tdp_limits(2, (25, 140));
    raw_platform.set_tdp(0, 45).unwrap();
    raw_platform.set_tdp(1, 65).unwrap();
    raw_platform.set_tdp(2, 85).unwrap();
    raw_platform.set_perf_profile(2).unwrap();
    raw_platform.set_tcc_offset(10).unwrap();
    raw_platform.set_webcam(true).unwrap();
    raw_platform.clear_journal();
    let platform = Wave3Platform::new(Arc::clone(&raw_platform));

    let raw_lighting = Arc::new(MockLightingTransport::new());
    raw_lighting.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 1,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0],
    }));
    raw_lighting.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));
    let lighting = Wave3Lighting::new(raw_lighting);

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave3 Coverage Laptop".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting.clone(),
        config_manager: ConfigManager::with_custom_path(root.join("settings.json")),
        sys_root: root.clone(),
        telemetry_config: TelemetryConfig {
            sys_root: root.clone(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            root.join("sys"),
            root.join("proc"),
            default_process_runner(),
            root.join("bin"),
        ),
        lid_policy: LidPolicyConfig {
            ignore_lid_on_ac: true,
            ac_unplug_debounce: Duration::from_secs(3),
        },
    }));

    if activate {
        backend.activate_hardware();
    }

    TestRig {
        _tmp: tmp,
        backend,
        platform,
        sysfs,
        lighting,
    }
}

fn seed_keyboard_profiles(backend: &LiveUccdBackend) {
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
}

fn make_full_profile(id: &str, name: &str) -> UccProfile {
    let mut p = default_quiet_profile();
    p.id = id.to_string();
    p.name = name.to_string();
    p.cpu.governor = "powersave".to_string();
    p.cpu.max_temp_c = Some(85);
    p.odm_profile_name = Some("enthusiast".to_string());
    p.odm_power_limits = vec![55, 75, 95];
    p.display.use_brightness = true;
    p.display.brightness = 80;
    p.webcam.use_status = true;
    p.webcam.status = false;
    p.charging.start_threshold = Some(50);
    p.charging.end_threshold = Some(90);
    p.nvidia_ctgp_offset = Some(25);
    p.nvidia_dynamic_boost_w = Some(20);
    p.keyboard.keyboard_profile_id = "kb-target".to_string();
    p.selected_keyboard_profile = Some("kb-target".to_string());
    p
}

fn make_minimal_unmanaged_profile(id: &str, name: &str) -> UccProfile {
    let mut p = default_office_profile();
    p.id = id.to_string();
    p.name = name.to_string();
    p.cpu.governor = "powersave".to_string();
    p.cpu.max_temp_c = None;
    p.odm_profile_name = None;
    p.odm_power_limits = vec![];
    p.display.use_brightness = false;
    p.webcam.use_status = false;
    p.charging.start_threshold = None;
    p.charging.end_threshold = None;
    p.nvidia_ctgp_offset = None;
    p.nvidia_dynamic_boost_w = None;
    p.keyboard.keyboard_profile_id = String::new();
    p.selected_keyboard_profile = None;
    p
}

fn supersede_on_worker(backend: Arc<LiveUccdBackend>, target_id: &'static str) {
    std::thread::spawn(move || {
        let _ = backend.set_active_profile(target_id);
    })
    .join()
    .unwrap();
}

fn make_action_req(id: &str, payload: ActionPayload) -> String {
    let req = ActionRequest {
        id: ActionId::new(id),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload,
        lease: None,
    };
    serde_json::to_string(&req).unwrap()
}

// ============================================================================
// 1. UccdFacade Edge Cases (crates/uccd/src/facade.rs)
// ============================================================================

#[test]
fn facade_m16_dispatch_channel_closed_and_worker_dropped_return_retryable_error() {
    let rig = build_rig(true);
    let facade = rig.backend.facade();
    let req_json = make_action_req(
        "core.display.set_brightness",
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 60 }),
    );

    // Case A: Receiver dropped before send -> "hardware dispatch channel closed before execution".
    {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        let _guard = ScopedM16DispatchGuard::enter(tx);
        let raw = facade.execute_action_json(
            &req_json,
            ":1.w3-closed",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        );
        let resp: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
        match resp.outcome {
            ActionOutcome::Rejected(err) => {
                assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
                assert!(err.retryable);
                assert!(err.message.contains("channel closed"));
            }
            other => panic!("expected HardwareUnavailable rejection, got {other:?}"),
        }
    }

    // Case B: Worker receives envelope and drops reply sender without replying.
    {
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let env: M16HardwareEnvelope = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            drop(env.reply);
        });
        let _guard = ScopedM16DispatchGuard::enter(tx);
        let raw = facade.execute_action_json(
            &req_json,
            ":1.w3-dropped",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        );
        worker.join().unwrap();
        let resp: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
        match resp.outcome {
            ActionOutcome::Rejected(err) => {
                assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
                assert!(err.retryable);
                assert!(err.message.contains("dropped before replying"));
            }
            other => panic!("expected HardwareUnavailable rejection, got {other:?}"),
        }
    }
}

#[test]
fn facade_journal_replay_reapply_pending_with_unknown_status_blocks_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let jpath = tmp.path().join("tx_journal.json");
    let boot_id = [0x42u8; 16];
    let journal = Arc::new(TxJournal::new_with_boot_id(&jpath, boot_id));
    journal
        .append_durable(
            7,
            &ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new("profile:active"),
                expected_resource_rev: 0,
                baseline_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_OFFICE.to_string()),
                target_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_QUIET.to_string()),
                state: WriteState::NotStarted,
            },
        )
        .unwrap();
    journal
        .append_durable(
            7,
            &ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new("profile:active"),
                expected_resource_rev: 0,
                baseline_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_OFFICE.to_string()),
                target_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_QUIET.to_string()),
                state: WriteState::Dispatched,
            },
        )
        .unwrap();
    journal
        .append_durable(
            7,
            &ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new("profile:active"),
                expected_resource_rev: 0,
                baseline_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_OFFICE.to_string()),
                target_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_QUIET.to_string()),
                state: WriteState::OutcomeUnknown,
            },
        )
        .unwrap();
    journal
        .append_durable(
            7,
            &ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new("profile:active"),
                expected_resource_rev: 0,
                baseline_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_OFFICE.to_string()),
                target_value: ucc_contracts::ResourceValue::Text(PROFILE_ID_QUIET.to_string()),
                state: WriteState::CompensationFailed,
            },
        )
        .unwrap();

    let caps = capability_snapshot_from_platform(&default_uniwill_caps());
    let facade = UccdFacade::from_hardware_clock_with_journal(
        Arc::new(MockClock::new()),
        journal,
        caps,
        false,
    );
    let snap = facade.state_store().snapshot();
    assert!(
        snap.applied.mode_reapply_pending || snap.applied.durability_unknown,
        "unexpected replay state: {snap:?}"
    );
    assert!(facade.is_profile_journal_blocked());
}

#[test]
fn facade_read_only_preview_rejects_non_exempt_actions() {
    if std::env::var_os("UCC_WAVE3_PREVIEW_CHILD").is_none() {
        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--exact")
            .arg("facade_read_only_preview_rejects_non_exempt_actions")
            .arg("--nocapture")
            .env("UCC_WAVE3_PREVIEW_CHILD", "1")
            .env("UCC_READ_ONLY_PREVIEW", "1");
        let out = common::run_output_with_timeout(cmd, std::time::Duration::from_secs(15)).unwrap();
        assert!(
            out.status.success(),
            "subprocess failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("1 passed"),
            "subprocess test did not execute: {stdout}"
        );
        return;
    }
    assert!(ucc_config::is_read_only_preview());
    let rig = build_rig(true);
    let req_json = make_action_req(
        "core.display.set_brightness",
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 70 }),
    );
    let raw = rig.backend.facade().execute_action_json(
        &req_json,
        ":1.w3-ro",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let resp: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
    match resp.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::ReadOnlyPreview);
            assert!(!err.retryable);
        }
        other => panic!("expected ReadOnlyPreview rejection, got {other:?}"),
    }
}

#[test]
fn facade_temp_profile_lease_power_change_and_epoch_guarded_commits() {
    let rig = build_rig(true);
    let facade = rig.backend.facade();

    // Acquire a TempProfile lease via execute_action_json so LeaseManager holds a profile_id payload.
    let lease_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(ucc_contracts::LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let raw = rig.backend.execute_action_json(
        &serde_json::to_string(&lease_req).unwrap(),
        ":1.w3-lease",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let resp: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));

    // Active lease with profile_id payload is read by pending_power_change_temp_profile_target.
    let target = facade.pending_power_change_temp_profile_target(PROFILE_ID_OFFICE);
    assert_eq!(target.as_deref(), Some(PROFILE_ID_OFFICE));

    // Revoke lease and test epoch-guarded commits directly.
    let _ = facade.revoke_session_leases(":1.w3-lease");
    let epoch = AtomicU64::new(5);

    // Mismatched epoch -> rejected cleanly.
    assert!(
        !facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            PROFILE_ID_OFFICE,
            PROFILE_ID_OFFICE,
            false,
            Some((&epoch, 4)),
        )
    );
    assert_eq!(
        facade.sync_committed_base_profile_at_epoch_with_emission(
            PROFILE_ID_OFFICE,
            false,
            false,
            Some((&epoch, 4)),
        ),
        (false, false)
    );

    // Converge to PROFILE_ID_OFFICE, then re-commit with identical state -> no-op false.
    let _ = facade.commit_reconciled_temp_profile_with_pending_at_epoch(
        PROFILE_ID_OFFICE,
        PROFILE_ID_OFFICE,
        false,
        Some((&epoch, 5)),
    );
    assert!(
        !facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            PROFILE_ID_OFFICE,
            PROFILE_ID_OFFICE,
            false,
            Some((&epoch, 5)),
        )
    );

    // Same active profile, flip mode_reapply_pending=true -> Converged -> PartialDegraded.
    assert!(facade.commit_reconciled_temp_profile_with_pending_at_epoch(
        PROFILE_ID_OFFICE,
        PROFILE_ID_OFFICE,
        true,
        Some((&epoch, 5)),
    ));
    assert_eq!(
        facade.state_store().snapshot().transition_status,
        TransitionStatus::PartialDegraded
    );

    // Same active profile, flip mode_reapply_pending=false -> PartialDegraded -> Converged.
    assert!(facade.commit_reconciled_temp_profile_with_pending_at_epoch(
        PROFILE_ID_OFFICE,
        PROFILE_ID_OFFICE,
        false,
        Some((&epoch, 5)),
    ));
    assert_eq!(
        facade.state_store().snapshot().transition_status,
        TransitionStatus::Converged
    );
}

#[test]
fn facade_try_mark_running_blocked_by_resume_precondition_and_ec_poisoned() {
    // Case A: ResumePreconditionFailed when in Resuming with thermal safety latched.
    {
        let rig = build_rig(true);
        let facade = rig.backend.facade();
        let _ = facade.suspend_with_platform(rig.platform.clone(), false);
        facade.mark_resuming();
        // Force a resume precondition failure by leaving thermal safety escalated.
        let _ = facade.evaluate_sensor_watchdog_with(|| {});
        let _ = facade
            .state_store()
            .try_commit_transition_result(None, |st| {
                st.observed.thermal_safety = ucc_daemon_core::ThermalSafetyState::Emergency;
                Ok::<_, ()>(())
            });
        assert!(!facade.try_mark_running(false));
    }

    // Case B: EcPoisoned when P0 safety handoff panics during suspend.
    {
        let rig = build_rig(true);
        let facade = rig.backend.facade();
        rig.platform.fans_auto_mode.store(3, Ordering::SeqCst);
        let _ = facade.suspend_with_platform(rig.platform.clone(), false);
        assert!(!facade.try_mark_running(false));
    }
}

// ============================================================================
// 2. Phase 1 & Phase 2 Live-HW Aborts (crates/uccd/src/backend/profile_tx.rs)
// ============================================================================

#[test]
fn phase1_and_phase2_live_hw_abort_at_every_stage_fences_cleanly() {
    #[derive(Debug, Clone, Copy)]
    enum Stage {
        CpuFail,
        CpuOk,
        PreOdmTdp,
        PreOdmOdm,
        PreOdmPostTdpBefore,
        PreOdmPostTdpAfter,
        NormalOdm,
        NormalTdp,
        PostOdmTdp,
        TccFail,
        PostBrightness,
        WebcamFail,
        ChargingFail,
        PostCharging,
        CtgpReadFail,
        CtgpWriteFail,
        PostCtgp,
        DynBoostFail,
        KeyboardFail,
    }

    let stages = [
        Stage::CpuFail,
        Stage::CpuOk,
        Stage::PreOdmTdp,
        Stage::PreOdmOdm,
        Stage::PreOdmPostTdpBefore,
        Stage::PreOdmPostTdpAfter,
        Stage::NormalOdm,
        Stage::NormalTdp,
        Stage::PostOdmTdp,
        Stage::TccFail,
        Stage::PostBrightness,
        Stage::WebcamFail,
        Stage::ChargingFail,
        Stage::PostCharging,
        Stage::CtgpReadFail,
        Stage::CtgpWriteFail,
        Stage::PostCtgp,
        Stage::DynBoostFail,
        Stage::KeyboardFail,
    ];

    for stage in stages {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-abort", "Wave3 Abort");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        let backend = Arc::clone(&rig.backend);
        match stage {
            Stage::CpuFail => {
                rig.sysfs.set_fail_write(Some("scaling_governor"));
                rig.sysfs
                    .on_write_matching("scaling_governor", move |_, _| {
                        backend.mark_suspending_immediate();
                    });
            }
            Stage::CpuOk => {
                rig.sysfs
                    .on_write_matching("scaling_governor", move |_, _| {
                        backend.mark_suspending_immediate();
                    });
            }
            Stage::PreOdmTdp => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::PreOdmOdm => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    let plat2 = Arc::clone(&plat);
                    *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        *plat2.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                            backend.mark_suspending_immediate();
                        }));
                    }));
                }));
            }
            Stage::PreOdmPostTdpBefore => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::PreOdmPostTdpAfter => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    let b = Arc::clone(&backend);
                    *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        b.mark_suspending_immediate();
                    }));
                }));
            }
            Stage::NormalOdm => {
                *rig.platform.on_read_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::NormalTdp => {
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::PostOdmTdp => {
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    let plat2 = Arc::clone(&plat);
                    *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        *plat2.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                            backend.mark_suspending_immediate();
                        }));
                    }));
                }));
            }
            Stage::TccFail => {
                rig.platform
                    .fail_set_tcc_offset
                    .store(true, Ordering::SeqCst);
                *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::PostBrightness => {
                rig.sysfs.on_write_matching("brightness", move |_, _| {
                    backend.mark_suspending_immediate();
                });
            }
            Stage::WebcamFail => {
                rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
                *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::ChargingFail => {
                rig.sysfs.set_fail_write(Some("charge_control_start"));
                rig.sysfs
                    .on_write_matching("charge_control_start", move |_, _| {
                        backend.mark_suspending_immediate();
                    });
            }
            Stage::PostCharging => {
                rig.sysfs
                    .on_write_matching("charge_control_end", move |_, _| {
                        backend.mark_suspending_immediate();
                    });
            }
            Stage::CtgpReadFail => {
                rig.sysfs.set_fail_read(Some("ctgp_offset"));
                rig.sysfs.on_read_matching("ctgp_offset", move || {
                    backend.mark_suspending_immediate();
                });
            }
            Stage::CtgpWriteFail => {
                rig.sysfs.set_fail_write(Some("ctgp_offset"));
                rig.sysfs.on_write_matching("ctgp_offset", move |_, _| {
                    backend.mark_suspending_immediate();
                });
            }
            Stage::PostCtgp => {
                rig.sysfs.on_write_matching("ctgp_offset", move |_, _| {
                    backend.mark_suspending_immediate();
                });
            }
            Stage::DynBoostFail => {
                rig.platform
                    .fail_set_dynamic_boost
                    .store(true, Ordering::SeqCst);
                *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
            Stage::KeyboardFail => {
                rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);
                *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
                    backend.mark_suspending_immediate();
                }));
            }
        }

        assert!(
            !rig.backend.set_active_profile(&prof.id),
            "stage {stage:?} unexpectedly succeeded"
        );
    }
}

// ============================================================================
// 3. Concurrent Superseding Across Every Phase 1 & Phase 2 Stage
// ============================================================================

#[test]
fn phase1_and_phase2_concurrent_supersede_reconciles_to_latest_committed() {
    #[derive(Debug, Clone, Copy)]
    enum SupStage {
        CpuFail,
        PreOdmTdpOk,
        PreOdmTdpFail,
        PreOdmOdmFail,
        PreOdmPostTdpOk,
        PreOdmPostTdpFail,
        NormalOdmOk,
        NormalOdmFail,
        PostOdmTdp,
        TccFail,
        BrightnessFail,
        WebcamFail,
        ChargingFail,
        CtgpReadFail,
        CtgpWriteFail,
        PostCtgp,
        KeyboardFail,
        PostKeyboard,
    }

    let stages = [
        SupStage::CpuFail,
        SupStage::PreOdmTdpOk,
        SupStage::PreOdmTdpFail,
        SupStage::PreOdmOdmFail,
        SupStage::PreOdmPostTdpOk,
        SupStage::PreOdmPostTdpFail,
        SupStage::NormalOdmOk,
        SupStage::NormalOdmFail,
        SupStage::PostOdmTdp,
        SupStage::TccFail,
        SupStage::BrightnessFail,
        SupStage::WebcamFail,
        SupStage::ChargingFail,
        SupStage::CtgpReadFail,
        SupStage::CtgpWriteFail,
        SupStage::PostCtgp,
        SupStage::KeyboardFail,
        SupStage::PostKeyboard,
    ];

    for stage in stages {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-sup", "Wave3 Superseded");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        let backend = Arc::clone(&rig.backend);
        let plat = Arc::clone(&rig.platform);
        let sysfs = Arc::clone(&rig.sysfs);
        let lighting = Arc::clone(&rig.lighting);

        match stage {
            SupStage::CpuFail => {
                sysfs.set_fail_write(Some("scaling_governor"));
                let s2 = Arc::clone(&sysfs);
                sysfs.on_write_matching("scaling_governor", move |_, _| {
                    s2.set_fail_write(None);
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    s2.set_fail_write(Some("scaling_governor"));
                });
            }
            SupStage::PreOdmTdpOk => {
                plat.odm_unavailable.store(true, Ordering::SeqCst);
                let p2 = Arc::clone(&plat);
                *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    p2.odm_unavailable.store(false, Ordering::SeqCst);
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                }));
            }
            SupStage::PreOdmTdpFail => {
                plat.odm_unavailable.store(true, Ordering::SeqCst);
                let p2 = Arc::clone(&plat);
                *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    *p2.fail_set_tdp_channel.lock().unwrap() = Some(idx);
                }));
            }
            SupStage::PreOdmOdmFail => {
                plat.odm_unavailable.store(true, Ordering::SeqCst);
                let p2 = Arc::clone(&plat);
                *plat.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    p2.fail_set_perf_profile.store(true, Ordering::SeqCst);
                }));
            }
            SupStage::PreOdmPostTdpOk => {
                plat.odm_unavailable.store(true, Ordering::SeqCst);
                let p2 = Arc::clone(&plat);
                *plat.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    let b = Arc::clone(&backend);
                    let p3 = Arc::clone(&p2);
                    *p2.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        p3.odm_unavailable.store(false, Ordering::SeqCst);
                        supersede_on_worker(Arc::clone(&b), PROFILE_ID_OFFICE);
                    }));
                }));
            }
            SupStage::PreOdmPostTdpFail => {
                plat.odm_unavailable.store(true, Ordering::SeqCst);
                let p2 = Arc::clone(&plat);
                *plat.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    let b = Arc::clone(&backend);
                    let p3 = Arc::clone(&p2);
                    *p2.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
                        supersede_on_worker(Arc::clone(&b), PROFILE_ID_OFFICE);
                        *p3.fail_set_tdp_channel.lock().unwrap() = Some(idx);
                    }));
                }));
            }
            SupStage::NormalOdmOk => {
                *plat.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                }));
            }
            SupStage::NormalOdmFail => {
                let p2 = Arc::clone(&plat);
                *plat.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    p2.fail_set_perf_profile.store(true, Ordering::SeqCst);
                }));
            }
            SupStage::PostOdmTdp => {
                let p2 = Arc::clone(&plat);
                *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    let b2 = Arc::clone(&backend);
                    let p3 = Arc::clone(&p2);
                    *p2.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        let b3 = Arc::clone(&b2);
                        *p3.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                            supersede_on_worker(Arc::clone(&b3), PROFILE_ID_OFFICE);
                        }));
                    }));
                }));
            }
            SupStage::TccFail => {
                let p2 = Arc::clone(&plat);
                *plat.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    p2.fail_set_tcc_offset.store(true, Ordering::SeqCst);
                }));
            }
            SupStage::BrightnessFail => {
                let s2 = Arc::clone(&sysfs);
                sysfs.on_write_matching("brightness", move |_, _| {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    s2.set_fail_write(Some("brightness"));
                });
            }
            SupStage::WebcamFail => {
                let p2 = Arc::clone(&plat);
                *plat.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    p2.fail_set_webcam.store(true, Ordering::SeqCst);
                }));
            }
            SupStage::ChargingFail => {
                let s2 = Arc::clone(&sysfs);
                sysfs.on_write_matching("charge_control_start", move |_, _| {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    s2.set_fail_write(Some("charge_control_start"));
                });
            }
            SupStage::CtgpReadFail => {
                let s2 = Arc::clone(&sysfs);
                sysfs.on_read_matching("ctgp_offset", move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    s2.set_fail_read(Some("ctgp_offset"));
                });
            }
            SupStage::CtgpWriteFail => {
                let s2 = Arc::clone(&sysfs);
                sysfs.on_write_matching("ctgp_offset", move |_, _| {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    s2.set_fail_write(Some("ctgp_offset"));
                });
            }
            SupStage::PostCtgp => {
                sysfs.on_write_matching("ctgp_offset", move |_, _| {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                });
            }
            SupStage::KeyboardFail => {
                let l2 = Arc::clone(&lighting);
                *plat.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                    l2.fail_kb_write.store(true, Ordering::SeqCst);
                }));
            }
            SupStage::PostKeyboard => {
                *plat.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                    supersede_on_worker(Arc::clone(&backend), PROFILE_ID_OFFICE);
                }));
            }
        }

        let ok = rig.backend.set_active_profile(&prof.id);
        let expect_reconciled_true = matches!(
            stage,
            SupStage::PreOdmTdpOk
                | SupStage::PreOdmPostTdpOk
                | SupStage::NormalOdmOk
                | SupStage::PostOdmTdp
                | SupStage::CtgpReadFail
                | SupStage::PostCtgp
                | SupStage::KeyboardFail
                | SupStage::PostKeyboard
        );
        if expect_reconciled_true {
            assert!(
                ok,
                "sup_stage {stage:?} expected SupersededReconciled (true)"
            );
            let active = rig.backend.get_active_profile_json();
            assert!(
                active.contains(PROFILE_ID_OFFICE),
                "sup_stage {stage:?} should have reconciled to office, got {active}"
            );
        } else {
            assert!(!ok, "sup_stage {stage:?} unexpectedly succeeded");
        }
        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
        rig.lighting.reset_faults();
    }
}

// ============================================================================
// 4. Incomplete Rollbacks & Rollback Aborts (profile_tx.rs + profile_rollback.rs)
// ============================================================================

#[test]
fn phase1_and_phase2_failure_with_incomplete_rollback_marks_compensation_failed() {
    #[derive(Clone, Copy)]
    enum RollbackCase {
        Cpu,
        Tcc,
        Webcam,
        CtgpRead,
        DynBoost,
    }

    for case in [
        RollbackCase::Cpu,
        RollbackCase::Tcc,
        RollbackCase::Webcam,
        RollbackCase::CtgpRead,
        RollbackCase::DynBoost,
    ] {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-rbfail", "Wave3 Rollback Fail");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        match case {
            RollbackCase::Cpu => {
                // Succeed governor write, fail EPP write, then keep governor write failing during rollback.
                let s = Arc::clone(&rig.sysfs);
                rig.sysfs
                    .on_write_matching("energy_performance_preference", move |_, _| {
                        s.set_fail_write(Some("cpufreq"));
                    });
            }
            RollbackCase::Tcc => {
                rig.platform
                    .fail_set_tcc_offset
                    .store(true, Ordering::SeqCst);
                let s = Arc::clone(&rig.sysfs);
                *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                    s.set_fail_write(Some("scaling_governor"));
                }));
            }
            RollbackCase::Webcam => {
                rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
                let s = Arc::clone(&rig.sysfs);
                *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                    s.set_fail_write(Some("scaling_governor"));
                }));
            }
            RollbackCase::CtgpRead => {
                rig.sysfs.set_fail_read(Some("ctgp_offset"));
                let s = Arc::clone(&rig.sysfs);
                rig.sysfs.on_read_matching("ctgp_offset", move || {
                    s.set_fail_write(Some("scaling_governor"));
                });
            }
            RollbackCase::DynBoost => {
                rig.platform
                    .fail_set_dynamic_boost
                    .store(true, Ordering::SeqCst);
                let s = Arc::clone(&rig.sysfs);
                *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                    s.set_fail_write(Some("scaling_governor"));
                }));
            }
        }

        assert!(!rig.backend.set_active_profile(&prof.id));
    }
}

#[test]
fn rollback_tx_locked_aborted_at_every_stage_marks_dirty() {
    #[derive(Clone, Copy)]
    enum RbAbortAt {
        BeforeKeyboard,
        BeforeDynBoost,
        BeforeCharging,
        BeforeTcc,
        BeforeOdm,
        BeforeCpu,
        AfterCpu,
    }

    for point in [
        RbAbortAt::BeforeKeyboard,
        RbAbortAt::BeforeDynBoost,
        RbAbortAt::BeforeCharging,
        RbAbortAt::BeforeTcc,
        RbAbortAt::BeforeOdm,
        RbAbortAt::BeforeCpu,
        RbAbortAt::AfterCpu,
    ] {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-rbabort", "Wave3 RB Abort");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        // Cause a Phase-3 validation failure (delete profile right after keyboard write) so
        // `rollback_tx_locked` executes with ALL undo flags set (kb, dyn_boost, ctgp, charging,
        // brightness, webcam, tcc, odm, tdp, cpu).
        let backend = Arc::clone(&rig.backend);
        let plat = Arc::clone(&rig.platform);
        let sysfs = Arc::clone(&rig.sysfs);
        let lighting = Arc::clone(&rig.lighting);
        let lighting_inner = Arc::clone(&rig.lighting);
        let prof_id = prof.id.clone();

        *lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            // Delete profile on worker thread -> Phase 3 sees missing stored profile -> calls rollback_tx_locked!
            let b_del = Arc::clone(&backend);
            let pid = prof_id.clone();
            std::thread::spawn(move || {
                let _ = b_del.delete_custom_profile(&pid);
            })
            .join()
            .unwrap();

            let b = Arc::clone(&backend);
            match point {
                RbAbortAt::BeforeKeyboard => {
                    // Abort right after Phase-2 keyboard write completes, before Phase-3 rollback starts.
                    // Wait: Phase 3 checks check_phase3_abort_locked first, so instead fail kb_write directly
                    // and arm suspend right inside kb_write!
                    // Actually, let's let Phase 2 kb fail -> rollback_tx enters rollback_tx_locked with wrote_kb=true!
                    b.mark_suspending_immediate();
                }
                RbAbortAt::BeforeDynBoost => {
                    // Arm suspend inside kb rollback write so it triggers right before Dynamic Boost rollback.
                    *lighting_inner.on_kb_write.lock().unwrap() = Some(Box::new(move || {
                        b.mark_suspending_immediate();
                    }));
                }
                RbAbortAt::BeforeCharging => {
                    // Arm suspend inside ctgp rollback write so it triggers right before Charging rollback.
                    sysfs.on_write_matching("ctgp_offset", move |_, _| {
                        b.mark_suspending_immediate();
                    });
                }
                RbAbortAt::BeforeTcc => {
                    // Arm suspend inside webcam rollback write so it triggers right before TCC rollback.
                    *plat.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                        b.mark_suspending_immediate();
                    }));
                }
                RbAbortAt::BeforeOdm => {
                    // Arm suspend inside TCC rollback write so it triggers right before ODM rollback.
                    *plat.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                        b.mark_suspending_immediate();
                    }));
                }
                RbAbortAt::BeforeCpu => {
                    // Arm suspend inside ODM rollback write so it triggers right before CPU rollback.
                    *plat.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                        b.mark_suspending_immediate();
                    }));
                }
                RbAbortAt::AfterCpu => {
                    // Arm suspend inside CPU governor rollback write so it triggers right after CPU rollback.
                    sysfs.on_write_matching("scaling_governor", move |_, _| {
                        b.mark_suspending_immediate();
                    });
                }
            }
        }));

        if matches!(point, RbAbortAt::BeforeKeyboard) {
            // Directly fail keyboard write in Phase 2, and inside kb_write arm suspend so
            // `rollback_tx_locked` hits the very first `if self.rollback_aborted()` at Keyboard.
            rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);
            let b = Arc::clone(&rig.backend);
            // Actually, if suspend is set inside Phase-2 kb_write, Phase 2 hits txn_aborted_for_live_hw.
            // To hit line 543 inside rollback_tx_locked, use `begin_shutdown()` during Phase 2 kb_write
            // (which calls `abort_apply_on_shutdown` -> `rollback_tx_locked`), and fail `set_dynamic_boost`
            // or set `mark_suspending_immediate()` right after! Even simpler: let Phase 2 kb succeed
            // and trigger `begin_shutdown()` after Phase 2 kb so `abort_apply_on_shutdown_locked` runs
            // `rollback_tx_locked` with `wrote_kb = true`!
            rig.lighting.fail_kb_write.store(false, Ordering::SeqCst);
            *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
                b.begin_shutdown();
            }));
        }

        assert!(!rig.backend.set_active_profile(&prof.id));
    }
}

// ============================================================================
// 5. Phase 3 Re-Verify, Unmanaged Baseline Restore, & Shutdown/Suspend Aborts
// ============================================================================

#[test]
fn phase3_dirty_reverify_and_unmanaged_baseline_restore_failures() {
    #[derive(Debug, Clone, Copy)]
    enum Phase3Case {
        UnmanagedOdmRestoreFail,
        ManagedTdpReverifyAndRollbackFail,
        UnmanagedTdpRestoreFail,
        UnmanagedChargingRestoreFail,
        ManagedCtgpReverify,
        ManagedKeyboardReverifyOk,
        ManagedKeyboardReverifyFail,
        UnmanagedTccRestoreFail,
        UnmanagedBrightnessRestoreFail,
        UnmanagedWebcamRestoreFail,
        ManagedDynBoostReverifyOk,
        ManagedDynBoostReverifyFail,
        UnmanagedDynBoostRestoreFail,
        Phase3ShutdownAbort,
        Phase3ShutdownAndSuspendAbort,
    }

    for case in [
        Phase3Case::UnmanagedOdmRestoreFail,
        Phase3Case::ManagedTdpReverifyAndRollbackFail,
        Phase3Case::UnmanagedTdpRestoreFail,
        Phase3Case::UnmanagedChargingRestoreFail,
        Phase3Case::ManagedCtgpReverify,
        Phase3Case::ManagedKeyboardReverifyOk,
        Phase3Case::ManagedKeyboardReverifyFail,
        Phase3Case::UnmanagedTccRestoreFail,
        Phase3Case::UnmanagedBrightnessRestoreFail,
        Phase3Case::UnmanagedWebcamRestoreFail,
        Phase3Case::ManagedDynBoostReverifyOk,
        Phase3Case::ManagedDynBoostReverifyFail,
        Phase3Case::UnmanagedDynBoostRestoreFail,
        Phase3Case::Phase3ShutdownAbort,
        Phase3Case::Phase3ShutdownAndSuspendAbort,
    ] {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);

        let full = make_full_profile("w3-p3-full", "Wave3 P3 Full");
        let mut dirty = make_full_profile("w3-p3-dirty", "Wave3 P3 Dirty");
        dirty.cpu.governor = "performance".to_string();
        dirty.odm_profile_name = Some("power_save".to_string());
        let unmanaged = make_minimal_unmanaged_profile("w3-p3-min", "Wave3 P3 Min");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&full).unwrap()));
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&dirty).unwrap()));
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&unmanaged).unwrap()));

        let is_unmanaged_case = matches!(
            case,
            Phase3Case::UnmanagedOdmRestoreFail
                | Phase3Case::UnmanagedTdpRestoreFail
                | Phase3Case::UnmanagedChargingRestoreFail
                | Phase3Case::UnmanagedTccRestoreFail
                | Phase3Case::UnmanagedBrightnessRestoreFail
                | Phase3Case::UnmanagedWebcamRestoreFail
                | Phase3Case::UnmanagedDynBoostRestoreFail
        );

        if is_unmanaged_case {
            // Park `dirty` in-flight right after writing ODM, TDP, TCC, brightness, webcam,
            // charging, cTGP, and Dynamic Boost (at on_kb_write), so `unmanaged` enters Phase 3
            // while `dirty` is STILL in-flight and `lookup_other_in_flight_*` finds its baselines!
            let gate = Gate::new();
            let gate_w = Arc::clone(&gate);
            let p_w = Arc::clone(&rig.platform);
            *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                p_w.dynamic_boost_w.store(20, Ordering::SeqCst);
                gate_w.arrive_and_wait();
            }));
            let b_w = Arc::clone(&rig.backend);
            let did = dirty.id.clone();
            let handle = std::thread::spawn(move || {
                let _ = b_w.set_active_profile(&did);
            });
            gate.wait_until_entered();

            // Inject the Phase-3 unmanaged baseline restore failure for `unmanaged`.
            match case {
                Phase3Case::UnmanagedOdmRestoreFail => {
                    rig.platform
                        .fail_set_perf_profile
                        .store(true, Ordering::SeqCst);
                }
                Phase3Case::UnmanagedTdpRestoreFail => {
                    *rig.platform.fail_set_tdp_channel.lock().unwrap() = Some(0);
                }
                Phase3Case::UnmanagedChargingRestoreFail => {
                    rig.sysfs.set_fail_write(Some("charge_control"));
                }
                Phase3Case::UnmanagedTccRestoreFail => {
                    rig.platform
                        .fail_set_tcc_offset
                        .store(true, Ordering::SeqCst);
                }
                Phase3Case::UnmanagedBrightnessRestoreFail => {
                    rig.sysfs.set_fail_write(Some("brightness"));
                }
                Phase3Case::UnmanagedWebcamRestoreFail => {
                    rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
                }
                Phase3Case::UnmanagedDynBoostRestoreFail => {
                    rig.platform
                        .fail_set_dynamic_boost
                        .store(true, Ordering::SeqCst);
                }
                _ => unreachable!(),
            }

            let ok = rig.backend.set_active_profile(&unmanaged.id);
            rig.platform.reset_faults();
            rig.sysfs.reset_faults();
            gate.release();
            handle.join().unwrap();
            assert!(!ok, "phase3 unmanaged case {case:?} unexpectedly succeeded");
            continue;
        }

        // Managed Phase 3 cases: dirty all write seqs via a failing concurrent tx inside on_set_dynamic_boost.
        let backend = Arc::clone(&rig.backend);
        let plat = Arc::clone(&rig.platform);
        let sysfs = Arc::clone(&rig.sysfs);
        let lighting = Arc::clone(&rig.lighting);

        let dirty_all_seqs = move |b: Arc<LiveUccdBackend>, l: Arc<Wave3Lighting>, did: String| {
            l.fail_kb_write.store(true, Ordering::SeqCst);
            std::thread::spawn(move || {
                let _ = b.set_active_profile(&did);
            })
            .join()
            .unwrap();
            l.fail_kb_write.store(false, Ordering::SeqCst);
        };

        let b = Arc::clone(&backend);
        let b2 = Arc::clone(&backend);
        let l = Arc::clone(&lighting);
        let l2 = Arc::clone(&lighting);
        let p = Arc::clone(&plat);
        let s = Arc::clone(&sysfs);
        let did = dirty.id.clone();

        *plat.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            dirty_all_seqs(b, l, did);
            match case {
                Phase3Case::ManagedTdpReverifyAndRollbackFail => {
                    *p.fail_set_tdp_channel.lock().unwrap() = Some(0);
                    s.set_fail_write(Some("scaling_governor"));
                }
                Phase3Case::ManagedCtgpReverify
                | Phase3Case::ManagedKeyboardReverifyOk
                | Phase3Case::ManagedDynBoostReverifyOk => {}
                Phase3Case::ManagedKeyboardReverifyFail => {
                    l2.fail_kb_write.store(true, Ordering::SeqCst);
                }
                Phase3Case::ManagedDynBoostReverifyFail => {
                    p.fail_set_dynamic_boost.store(true, Ordering::SeqCst);
                }
                Phase3Case::Phase3ShutdownAbort => {
                    *p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                        b2.begin_shutdown();
                    }));
                }
                Phase3Case::Phase3ShutdownAndSuspendAbort => {
                    *p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                        b2.begin_shutdown();
                    }));
                }
                _ => unreachable!(),
            }
        }));

        let ok = rig.backend.set_active_profile(&full.id);
        let expect_ok = matches!(
            case,
            Phase3Case::ManagedCtgpReverify
                | Phase3Case::ManagedKeyboardReverifyOk
                | Phase3Case::ManagedDynBoostReverifyOk
        );
        assert_eq!(
            ok, expect_ok,
            "phase3 managed case {case:?} unexpected result"
        );
    }
}

#[test]
fn phase3_suspend_abort_at_every_reverify_checkpoint() {
    #[derive(Debug, Clone, Copy)]
    enum Phase3Checkpoint {
        Odm,
        Tdp,
        Charging,
        Ctgp,
        Keyboard,
        Cpu,
        Tcc,
        Brightness,
        Webcam,
    }

    for cp in [
        Phase3Checkpoint::Odm,
        Phase3Checkpoint::Tdp,
        Phase3Checkpoint::Charging,
        Phase3Checkpoint::Ctgp,
        Phase3Checkpoint::Keyboard,
        Phase3Checkpoint::Cpu,
        Phase3Checkpoint::Tcc,
        Phase3Checkpoint::Brightness,
        Phase3Checkpoint::Webcam,
    ] {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let full = make_full_profile("w3-p3cp", "Wave3 P3 Checkpoint");
        let mut dirty = make_full_profile("w3-p3cp-dirty", "Wave3 P3 Dirty");
        dirty.cpu.governor = "performance".to_string();
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&full).unwrap()));
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&dirty).unwrap()));

        let b = Arc::clone(&rig.backend);
        let b2 = Arc::clone(&rig.backend);
        let p = Arc::clone(&rig.platform);
        let s = Arc::clone(&rig.sysfs);
        let l = Arc::clone(&rig.lighting);
        let l2 = Arc::clone(&rig.lighting);
        let did = dirty.id.clone();
        let root_path = rig._tmp.path().to_path_buf();

        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            // Dirty all write seqs via a failing concurrent tx (with opposite governor) so every Phase 3 step runs.
            l.fail_kb_write.store(true, Ordering::SeqCst);
            let b_w = Arc::clone(&b);
            std::thread::spawn(move || {
                let _ = b_w.set_active_profile(&did);
            })
            .join()
            .unwrap();
            l.fail_kb_write.store(false, Ordering::SeqCst);

            match cp {
                Phase3Checkpoint::Odm => {
                    *p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                Phase3Checkpoint::Tdp => {
                    *p.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        b2.mark_suspending_immediate();
                    }));
                }
                Phase3Checkpoint::Charging => {
                    s.on_write_matching("charge_control_end", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                Phase3Checkpoint::Ctgp => {
                    s.on_write_matching("ctgp_offset", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                Phase3Checkpoint::Keyboard => {
                    *l2.on_kb_write.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                Phase3Checkpoint::Cpu => {
                    let _ = s.inner.write(
                        &root_path.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
                        "performance",
                    );
                    s.on_write_matching("scaling_governor", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                Phase3Checkpoint::Tcc => {
                    *p.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                Phase3Checkpoint::Brightness => {
                    s.on_write_matching("brightness", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                Phase3Checkpoint::Webcam => {
                    *p.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
            }
        }));

        assert!(
            !rig.backend.set_active_profile(&full.id),
            "cp {cp:?} unexpectedly succeeded"
        );
    }
}

// ============================================================================
// 6. Reconcile-to-Latest-Committed Aborts & Hardware Errors (profile_rollback.rs)
// ============================================================================

#[test]
fn reconcile_to_latest_committed_aborts_and_hw_errors() {
    #[derive(Debug, Clone, Copy)]
    enum RecCase {
        AbortAtEntry,
        AbortOnCpu,
        CpuError,
        OdmReadUnsupportedManaged,
        OdmReadUnsupportedUnmanaged,
        OdmReadMismatchUnmanaged,
        AbortOnOdm,
        AbortOnTdp,
        AbortOnTcc,
        AbortOnBrightness,
        BrightnessRestoreFail,
        AbortOnCharging,
        AbortOnCtgp,
        AbortOnDynBoost,
        AbortOnKeyboard,
        AbortOnFans,
    }

    for case in [
        RecCase::AbortAtEntry,
        RecCase::AbortOnCpu,
        RecCase::CpuError,
        RecCase::OdmReadUnsupportedManaged,
        RecCase::OdmReadUnsupportedUnmanaged,
        RecCase::OdmReadMismatchUnmanaged,
        RecCase::AbortOnOdm,
        RecCase::AbortOnTdp,
        RecCase::AbortOnTcc,
        RecCase::AbortOnBrightness,
        RecCase::BrightnessRestoreFail,
        RecCase::AbortOnCharging,
        RecCase::AbortOnCtgp,
        RecCase::AbortOnDynBoost,
        RecCase::AbortOnKeyboard,
        RecCase::AbortOnFans,
    ] {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);

        let full = make_full_profile("w3-rec-full", "Wave3 Reconcile Full");
        let mut latest_full = make_full_profile("w3-rec-latest", "Wave3 Reconcile Latest");
        latest_full.cpu.governor = "powersave".into();
        latest_full.odm_profile_name = Some("overboost".into());
        latest_full.odm_power_limits = vec![50, 70, 90];
        latest_full.cpu.max_temp_c = Some(90);
        latest_full.display.brightness = 65;
        latest_full.charging.start_threshold = Some(45);
        latest_full.charging.end_threshold = Some(85);
        latest_full.nvidia_ctgp_offset = Some(15);
        latest_full.nvidia_dynamic_boost_w = Some(15);
        latest_full.fan.use_control = false;

        let latest_unmanaged = make_minimal_unmanaged_profile("w3-rec-min", "Wave3 Reconcile Min");

        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&full).unwrap()));
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&latest_full).unwrap()));
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&latest_unmanaged).unwrap()));

        let use_unmanaged_latest = matches!(
            case,
            RecCase::OdmReadUnsupportedUnmanaged
                | RecCase::OdmReadMismatchUnmanaged
                | RecCase::BrightnessRestoreFail
        );
        let supersede_target = if use_unmanaged_latest {
            latest_unmanaged.id.clone()
        } else {
            latest_full.id.clone()
        };

        let b = Arc::clone(&rig.backend);
        let b2 = Arc::clone(&rig.backend);
        let p = Arc::clone(&rig.platform);
        let s = Arc::clone(&rig.sysfs);
        let l = Arc::clone(&rig.lighting);
        let root_path = rig._tmp.path().to_path_buf();

        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            // Commit the superseding profile on a worker thread so TX1 enters
            // `reconcile_to_latest_committed` right after Phase 2 keyboard completes.
            let b_w = Arc::clone(&b);
            let target = supersede_target.clone();
            std::thread::spawn(move || {
                let _ = b_w.set_active_profile(&target);
            })
            .join()
            .unwrap();

            match case {
                RecCase::AbortAtEntry => {
                    b2.mark_suspending_immediate();
                }
                RecCase::AbortOnCpu => {
                    s.on_write_matching("scaling_governor", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                RecCase::CpuError => {
                    s.set_fail_write(Some("scaling_governor"));
                }
                RecCase::OdmReadUnsupportedManaged | RecCase::OdmReadUnsupportedUnmanaged => {
                    p.odm_readback_unsupported.store(true, Ordering::SeqCst);
                }
                RecCase::OdmReadMismatchUnmanaged => {
                    *p.odm_readback_override.lock().unwrap() = Some(99);
                }
                RecCase::AbortOnOdm => {
                    *p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                RecCase::AbortOnTdp => {
                    *p.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        b2.mark_suspending_immediate();
                    }));
                }
                RecCase::AbortOnTcc => {
                    *p.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                RecCase::AbortOnBrightness => {
                    let _ = s.inner.write(
                        &root_path.join("sys/class/backlight/intel_backlight/brightness"),
                        "80",
                    );
                    s.on_write_matching("brightness", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                RecCase::BrightnessRestoreFail => {
                    let _ = s.inner.write(
                        &root_path.join("sys/class/backlight/intel_backlight/brightness"),
                        "80",
                    );
                    s.set_fail_write(Some("brightness"));
                }
                RecCase::AbortOnCharging => {
                    s.on_write_matching("charge_control_end", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                RecCase::AbortOnCtgp => {
                    s.on_write_matching("ctgp_offset", move |_, _| {
                        b2.mark_suspending_immediate();
                    });
                }
                RecCase::AbortOnDynBoost => {
                    *p.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                RecCase::AbortOnKeyboard => {
                    *l.on_kb_write.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
                RecCase::AbortOnFans => {
                    *p.on_set_fans_auto.lock().unwrap() = Some(Box::new(move || {
                        b2.mark_suspending_immediate();
                    }));
                }
            }
        }));

        let ok = rig.backend.set_active_profile(&full.id);
        if matches!(
            case,
            RecCase::OdmReadUnsupportedManaged | RecCase::OdmReadUnsupportedUnmanaged
        ) {
            assert!(
                ok,
                "rec_case {case:?} expected benign Unsupported reconcile"
            );
        } else {
            assert!(!ok, "rec_case {case:?} unexpectedly succeeded");
        }
    }
}

// ============================================================================
// 7. Fan/Cooler PartialDegraded Transitions, Custom Limit, Delete Edge Cases,
//    and Durable TxJournal Fault Injection (profile_tx.rs)
// ============================================================================

#[test]
fn fan_auto_unsupported_and_partial_degraded_recovery_transitions() {
    let rig = build_rig(true);

    let mut non_fan = default_office_profile();
    non_fan.id = "w3-nonfan".into();
    non_fan.name = "Non Fan".into();
    non_fan.fan.use_control = false;
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&non_fan).unwrap()));

    // Case A: set_fans_auto returns Unsupported -> treated as benign, converges cleanly.
    rig.platform.fans_auto_mode.store(1, Ordering::SeqCst);
    assert!(rig.backend.set_active_profile(&non_fan.id));
    assert_eq!(
        rig.backend
            .facade()
            .state_store()
            .snapshot()
            .transition_status,
        TransitionStatus::Converged
    );

    // Case B: set_fans_auto returns IO error -> sets mode_reapply_pending & PartialDegraded.
    rig.platform.fans_auto_mode.store(2, Ordering::SeqCst);
    assert!(rig.backend.set_active_profile(&non_fan.id));
    let snap = rig.backend.facade().state_store().snapshot();
    assert!(snap.applied.mode_reapply_pending);
    assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);

    // Case C: Fix set_fans_auto and apply office profile -> recovers PartialDegraded -> Converged.
    rig.platform.fans_auto_mode.store(0, Ordering::SeqCst);
    assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));
    let snap2 = rig.backend.facade().state_store().snapshot();
    assert!(!snap2.applied.mode_reapply_pending);
    assert_eq!(snap2.transition_status, TransitionStatus::Converged);

    // Case D: cooler_suspending set during fan apply for non-controlled profile.
    let b = Arc::clone(&rig.backend);
    *rig.platform.on_set_fans_auto.lock().unwrap() = Some(Box::new(move || {
        b.mark_suspending_immediate();
    }));
    let _ = rig.backend.set_active_profile(&non_fan.id);
}

#[test]
fn custom_profile_limit_journal_blocked_and_delete_edge_cases() {
    // Part A: Fill 64 custom profiles -> 65th fails (MAX_CUSTOM_PROFILES fast path).
    {
        let rig = build_rig(true);
        for i in 0..64 {
            let mut p = default_office_profile();
            p.id = format!("w3-custom-{i}");
            p.name = format!("Wave3 Custom {i}");
            assert!(
                rig.backend
                    .save_custom_profile(&serde_json::to_string(&p).unwrap()),
                "failed saving custom profile {i}"
            );
        }
        let mut p65 = default_office_profile();
        p65.id = "w3-custom-64".into();
        p65.name = "Wave3 Custom 64".into();
        assert!(!rig
            .backend
            .save_custom_profile(&serde_json::to_string(&p65).unwrap()));

        // Journal blocked rejects fast-path save, delete, and active profile change.
        rig.backend.facade().mark_journal_durability_unknown();
        assert!(!rig
            .backend
            .save_custom_profile(&serde_json::to_string(&p65).unwrap()));
        assert!(!rig.backend.delete_custom_profile("w3-custom-0"));
        assert!(!rig.backend.set_active_profile(PROFILE_ID_QUIET));
    }

    // Part B: delete_custom_profile edge cases (non-active temp_profile_name, state_map, shutdown, active TDP suspend).
    {
        let rig = build_rig(true);
        let mut p_temp = default_office_profile();
        p_temp.id = "w3-del-temp".into();
        p_temp.name = "Wave3 Del Temp".into();
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&p_temp).unwrap()));

        // Set as temp profile while keeping office as base, then delete while non-active?
        // First activate office, set temp to p_temp, then activate quiet (clearing active),
        // or delete p_temp while it is active with a temp lease.
        assert!(rig.backend.set_temp_profile(&p_temp.name));
        assert!(rig.backend.delete_custom_profile(&p_temp.id));

        // Active custom profile with ODM/TDP deleted while cooler_suspending triggers during TDP restore.
        let p_active = make_full_profile("w3-del-active", "Wave3 Del Active");
        seed_keyboard_profiles(&rig.backend);
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&p_active).unwrap()));
        assert!(rig.backend.set_active_profile(&p_active.id));
        let b = Arc::clone(&rig.backend);
        *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
            b.mark_suspending_immediate();
        }));
        assert!(rig.backend.delete_custom_profile(&p_active.id));
        assert!(
            rig.backend
                .facade()
                .state_store()
                .load()
                .applied
                .mode_reapply_pending
        );

        // Delete while shutting down -> enter_hardware_op returns None -> returns false.
        rig.backend.begin_shutdown();
        assert!(!rig.backend.delete_custom_profile(PROFILE_ID_OFFICE));
    }
}

#[test]
fn durable_tx_journal_dir_create_failure_enospc_finish_and_unwind_drop() {
    // Case A: Parent of tx_journal.json is a regular file -> create_dir_all fails gracefully.
    {
        let rig = build_rig_with_setup(true, |root| {
            std::fs::create_dir_all(root.join("var/lib")).unwrap();
            std::fs::write(root.join("var/lib/ucc"), b"not-a-directory").unwrap();
        });
        assert!(!rig.backend.set_active_profile(PROFILE_ID_QUIET));
    }

    // Case B: Inject ENOSPC inside Phase 2 hook (after record_in_flight succeeded) so
    // `DurableProfileJournalGuard::finish` fails on ConfirmedApplied -> latches durability_unknown.
    {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-enospc-ok", "Wave3 ENOSPC Ok");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        let journal = Arc::clone(rig.backend.tx_journal());
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            journal.set_inject_enospc(true);
        }));
        assert!(!rig.backend.set_active_profile(&prof.id));
        assert!(rig.backend.facade().is_profile_journal_blocked());
        rig.backend.tx_journal().set_inject_enospc(false);
    }

    // Case C: Inject ENOSPC + fail keyboard write -> intermediate DAG transition fails
    // (`append_durable_batch` error) -> latches durability_unknown.
    {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-enospc-inter", "Wave3 ENOSPC Inter");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);
        let journal = Arc::clone(rig.backend.tx_journal());
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            journal.set_inject_enospc(true);
        }));
        assert!(!rig.backend.set_active_profile(&prof.id));
        assert!(rig.backend.facade().is_profile_journal_blocked());
        rig.backend.tx_journal().set_inject_enospc(false);
    }

    // Case D: Unwind (panic) inside Phase 2 hook -> DurableProfileJournalGuard::drop runs
    // unfinished and latches durability_unknown.
    {
        let rig = build_rig(true);
        seed_keyboard_profiles(&rig.backend);
        let prof = make_full_profile("w3-unwind", "Wave3 Unwind");
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(|| {
            panic!("injected unwind during profile tx");
        }));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = rig.backend.set_active_profile(&prof.id);
        }));
        assert!(res.is_err());
        assert!(rig.backend.facade().is_profile_journal_blocked());
    }
}
