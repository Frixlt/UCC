// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration tests covering transaction apply, partial-failure rollback,
//! stale-revision superseding, hardware readback mismatch, durable TxJournal failure
//! fencing, and lifecycle/suspend/resume state-store consistency across:
//! - `crates/uccd/src/backend/profile_tx.rs`
//! - `crates/uccd/src/backend/profile_rollback.rs`
//! - `crates/uccd/src/backend.rs`

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use ucc_config::{
    default_high_performance_profile, default_office_profile, default_quiet_profile, ConfigManager,
    PROFILE_ID_OFFICE, PROFILE_ID_QUIET,
};
use ucc_contracts::{
    ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto,
    LeaseScope, PrivilegeLevel, WriteState, CONTRACT_VERSION,
};
use ucc_core::UccProfile;
use ucc_daemon_core::TransitionStatus;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    MockUinputEmitter, PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig, UwccWmiEvent,
};
use ucc_lighting::{
    KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport,
    MockLightingTransport, RgbColor,
};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ============================================================================
// Deterministic Fault-Injecting & Synchronizing Test Doubles (Zero Host I/O)
// ============================================================================

type PlatformHook = Box<dyn FnMut() + Send>;
type TdpHook = Box<dyn FnMut(usize, i32) + Send>;
type ReadTdpHook = Box<dyn FnMut(usize) + Send>;
type SysfsWriteHook = Box<dyn FnMut(&Path, &str) + Send>;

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

struct HookPlatform {
    inner: Arc<MockPlatformBackend>,
    odm_unavailable: AtomicBool,
    odm_readback_unsupported: AtomicBool,
    odm_readback_override: Mutex<Option<i32>>,
    fail_set_perf_profile: AtomicBool,
    fail_set_tdp_channel: Mutex<Option<usize>>,
    fail_set_tdp_unsupported: AtomicBool,
    tdp_readback_override: Mutex<HashMap<usize, i32>>,
    fail_set_tcc_offset: AtomicBool,
    fail_set_webcam: AtomicBool,
    dynamic_boost_supported: AtomicBool,
    dynamic_boost_w: AtomicI32,
    fail_set_dynamic_boost: AtomicBool,
    fail_set_fans_auto: AtomicBool,
    /// 0 = delegate Ok, 1 = Unsupported, 2 = Io error
    fan_boost_mode: AtomicU8,
    /// 0 = Ok, 1 = Io error, 2 = panic
    p0_pwup_mode: AtomicU8,
    p0_mode_enable_mode: AtomicU8,
    p0_fans_auto_mode: AtomicU8,
    on_set_perf_profile: Mutex<Option<PlatformHook>>,
    on_set_tdp: Mutex<Option<TdpHook>>,
    on_read_tdp: Mutex<Option<ReadTdpHook>>,
    on_set_tcc_offset: Mutex<Option<PlatformHook>>,
    on_set_webcam: Mutex<Option<PlatformHook>>,
    on_set_dynamic_boost: Mutex<Option<PlatformHook>>,
    on_set_fans_auto: Mutex<Option<PlatformHook>>,
}

impl HookPlatform {
    fn new(inner: Arc<MockPlatformBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            odm_unavailable: AtomicBool::new(false),
            odm_readback_unsupported: AtomicBool::new(false),
            odm_readback_override: Mutex::new(None),
            fail_set_perf_profile: AtomicBool::new(false),
            fail_set_tdp_channel: Mutex::new(None),
            fail_set_tdp_unsupported: AtomicBool::new(false),
            tdp_readback_override: Mutex::new(HashMap::new()),
            fail_set_tcc_offset: AtomicBool::new(false),
            fail_set_webcam: AtomicBool::new(false),
            dynamic_boost_supported: AtomicBool::new(true),
            dynamic_boost_w: AtomicI32::new(10),
            fail_set_dynamic_boost: AtomicBool::new(false),
            fail_set_fans_auto: AtomicBool::new(false),
            fan_boost_mode: AtomicU8::new(0),
            p0_pwup_mode: AtomicU8::new(0),
            p0_mode_enable_mode: AtomicU8::new(0),
            p0_fans_auto_mode: AtomicU8::new(0),
            on_set_perf_profile: Mutex::new(None),
            on_set_tdp: Mutex::new(None),
            on_read_tdp: Mutex::new(None),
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
        self.fail_set_tdp_unsupported.store(false, Ordering::SeqCst);
        self.tdp_readback_override.lock().unwrap().clear();
        self.fail_set_tcc_offset.store(false, Ordering::SeqCst);
        self.fail_set_webcam.store(false, Ordering::SeqCst);
        self.fail_set_dynamic_boost.store(false, Ordering::SeqCst);
        self.fail_set_fans_auto.store(false, Ordering::SeqCst);
        self.fan_boost_mode.store(0, Ordering::SeqCst);
        self.p0_pwup_mode.store(0, Ordering::SeqCst);
        self.p0_mode_enable_mode.store(0, Ordering::SeqCst);
        self.p0_fans_auto_mode.store(0, Ordering::SeqCst);
        *self.on_set_perf_profile.lock().unwrap() = None;
        *self.on_set_tdp.lock().unwrap() = None;
        *self.on_read_tdp.lock().unwrap() = None;
        *self.on_set_tcc_offset.lock().unwrap() = None;
        *self.on_set_webcam.lock().unwrap() = None;
        *self.on_set_dynamic_boost.lock().unwrap() = None;
        *self
            .on_set_fans_auto
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl PlatformBackend for HookPlatform {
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
        let hook = self
            .on_set_fans_auto
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut f) = hook {
            f();
        }
        match self.p0_fans_auto_mode.load(Ordering::SeqCst) {
            1 => return Err(io_err("injected p0 fans_auto error")),
            2 => panic!("injected p0 fans_auto panic"),
            _ => {}
        }
        if self.fail_set_fans_auto.load(Ordering::SeqCst) {
            return Err(io_err("injected set_fans_auto error"));
        }
        self.inner.set_fans_auto()
    }

    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        let hook = self.on_read_tdp.lock().unwrap().take();
        if let Some(mut f) = hook {
            f(index);
        }
        if let Some(&forced) = self.tdp_readback_override.lock().unwrap().get(&index) {
            return Ok(forced);
        }
        self.inner.read_tdp(index)
    }

    fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(index)
    }

    fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
        let hook = self.on_set_tdp.lock().unwrap().take();
        if let Some(mut f) = hook {
            f(index, watts);
        }
        if self.fail_set_tdp_unsupported.load(Ordering::SeqCst) {
            return Err(PlatformError::Unsupported(
                "Loaded uwcc_rs kernel module uses legacy dead-man UAPI; upgrade/reload uwcc-rs DKMS for C03 token support (fail-closed)",
            ));
        }
        {
            let mut slot = self.fail_set_tdp_channel.lock().unwrap();
            if *slot == Some(index) {
                *slot = None;
                return Err(io_err("injected set_tdp error"));
            }
        }
        self.inner.set_tdp(index, watts)
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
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
        if let Some(mut f) = hook {
            f();
        }
        if self.fail_set_perf_profile.load(Ordering::SeqCst) {
            return Err(io_err("injected set_perf_profile error"));
        }
        self.inner.set_perf_profile(profile_code)
    }

    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        match self.p0_mode_enable_mode.load(Ordering::SeqCst) {
            1 => return Err(io_err("injected mode_enable error")),
            2 => panic!("injected mode_enable panic"),
            _ => {}
        }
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
        if let Some(mut f) = hook {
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
        if let Some(mut f) = hook {
            f();
        }
        if self.fail_set_tcc_offset.load(Ordering::SeqCst) {
            return Err(io_err("injected set_tcc_offset error"));
        }
        self.inner.set_tcc_offset(offset_c)
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        match self.p0_pwup_mode.load(Ordering::SeqCst) {
            1 => return Err(io_err("injected pwup error")),
            2 => panic!("injected pwup panic"),
            _ => {}
        }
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
        if let Some(mut f) = hook {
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
        match self.fan_boost_mode.load(Ordering::SeqCst) {
            1 => Err(PlatformError::Unsupported("fan boost unsupported")),
            2 => Err(io_err("injected fan boost io error")),
            _ => self.inner.set_fan_boost(enabled),
        }
    }
}

struct HookSysfs {
    inner: Arc<MockSysfs>,
    fail_write_substr: Mutex<Option<String>>,
    fail_read_substr: Mutex<Option<String>>,
    on_write: Mutex<Option<SysfsWriteHook>>,
    on_write_substr: Mutex<Option<(String, SysfsWriteHook)>>,
}

impl HookSysfs {
    fn new(inner: Arc<MockSysfs>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_write_substr: Mutex::new(None),
            fail_read_substr: Mutex::new(None),
            on_write: Mutex::new(None),
            on_write_substr: Mutex::new(None),
        })
    }

    fn set_on_write_matching<F>(&self, substr: &str, f: F)
    where
        F: FnMut(&Path, &str) + Send + 'static,
    {
        *self.on_write_substr.lock().unwrap() = Some((substr.to_string(), Box::new(f)));
    }

    fn set_fail_write(&self, substr: Option<&str>) {
        *self.fail_write_substr.lock().unwrap() = substr.map(ToString::to_string);
    }
}

impl Sysfs for HookSysfs {
    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        let p_norm = path.to_string_lossy().replace('\\', "/");
        if let Some(ref pat) = *self.fail_read_substr.lock().unwrap() {
            if p_norm.contains(pat) {
                return Err(std::io::Error::other(format!(
                    "injected sysfs read failure for {pat}"
                )));
            }
        }
        self.inner.read(path)
    }

    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
        let p_norm = path.to_string_lossy().replace('\\', "/");
        let maybe_hook = {
            let mut guard = self.on_write.lock().unwrap();
            guard.take()
        };
        if let Some(mut f) = maybe_hook {
            f(path, content);
        }
        let maybe_match_hook = {
            let mut guard = self.on_write_substr.lock().unwrap();
            if guard
                .as_ref()
                .is_some_and(|(pat, _)| p_norm.contains(pat.as_str()))
            {
                guard.take().map(|(_, f)| f)
            } else {
                None
            }
        };
        if let Some(mut f) = maybe_match_hook {
            f(path, content);
        }
        let p_norm = path.to_string_lossy().replace('\\', "/");
        if let Some(ref pat) = *self.fail_write_substr.lock().unwrap() {
            if p_norm.contains(pat) {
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

struct HookLighting {
    inner: Arc<MockLightingTransport>,
    fail_kb_write: AtomicBool,
    on_kb_write: Mutex<Option<PlatformHook>>,
}

impl HookLighting {
    fn new(inner: Arc<MockLightingTransport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_kb_write: AtomicBool::new(false),
            on_kb_write: Mutex::new(None),
        })
    }
}

impl LightingTransport for HookLighting {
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
        if let Some(mut f) = hook {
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
    root: PathBuf,
    backend: Arc<LiveUccdBackend>,
    platform: Arc<HookPlatform>,
    raw_platform: Arc<MockPlatformBackend>,
    sysfs: Arc<HookSysfs>,
    raw_sysfs: Arc<MockSysfs>,
    lighting: Arc<HookLighting>,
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
    build_rig_with_caps(default_uniwill_caps(), activate)
}

fn build_rig_with_caps(caps: PlatformCapabilities, activate: bool) -> TestRig {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let raw_sysfs = Arc::new(MockSysfs::new());
    seed_full_sysfs(&root, &raw_sysfs);
    let sysfs = HookSysfs::new(Arc::clone(&raw_sysfs));

    let raw_platform = Arc::new(MockPlatformBackend::new(caps.clone()));
    raw_platform.set_fan_temp(0, 50);
    raw_platform.set_fan_temp(1, 48);
    raw_platform.set_fan_speed(0, 35);
    raw_platform.set_fan_speed(1, 30);
    if caps.tdp_channels > 0 {
        raw_platform.set_tdp_limits(0, (15, 90));
        raw_platform.set_tdp_limits(1, (20, 120));
        raw_platform.set_tdp_limits(2, (25, 140));
        raw_platform.set_tdp(0, 45).unwrap();
        raw_platform.set_tdp(1, 65).unwrap();
        raw_platform.set_tdp(2, 85).unwrap();
    }
    if caps.perf_profiles_available > 0 {
        raw_platform.set_perf_profile(2).unwrap();
    }
    if caps.device.vendor != DeviceVendor::default() {
        raw_platform.set_tcc_offset(10).unwrap();
        raw_platform.set_webcam(true).unwrap();
    }
    raw_platform.clear_journal();
    let platform = HookPlatform::new(Arc::clone(&raw_platform));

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
    let lighting = HookLighting::new(raw_lighting);

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Coverage Test Laptop".into(),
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
        root,
        backend,
        platform,
        raw_platform,
        sysfs,
        raw_sysfs,
        lighting,
    }
}

fn make_full_profile(id: &str, name: &str) -> UccProfile {
    let mut p = default_quiet_profile();
    p.id = id.to_string();
    p.name = name.to_string();
    p.cpu.governor = "performance".to_string();
    p.cpu.max_temp_c = Some(85); // offset 20
    p.odm_profile_name = Some("enthusiast".to_string()); // Uniwill code 2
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

fn acquire_temp_profile_lease(
    backend: &LiveUccdBackend,
    sender: &str,
    profile_id: &str,
    scope: LeaseScope,
    ttl_ms: Option<u64>,
) -> ExecuteActionResponseDto {
    let req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: profile_id.to_string(),
        }),
        lease: Some(ucc_contracts::LeaseSpec { scope, ttl_ms }),
    };
    let raw = backend.execute_action_json(
        &serde_json::to_string(&req).unwrap(),
        sender,
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    serde_json::from_str(&raw).unwrap()
}

// ============================================================================
// 1. Pre-ODM TDP & ODM Readback Mismatch / Failure Rollbacks (!hw_odm_prev_present)
// ============================================================================

#[test]
fn phase2_pre_odm_tdp_readback_mismatch_and_odm_failure_roll_back_cleanly() {
    let rig = build_rig(true);
    // Establish known baselines.
    rig.raw_platform.set_tdp(0, 45).unwrap();
    rig.raw_platform.set_tdp(1, 65).unwrap();
    rig.raw_platform.set_tdp(2, 85).unwrap();
    rig.raw_sysfs.set_file(
        rig.root
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "powersave",
    );

    // Force `read_perf_profile()` -> `Unavailable` so `!hw_odm_prev_present` branch executes.
    rig.platform.odm_unavailable.store(true, Ordering::SeqCst);

    let mut prof = default_office_profile();
    prof.id = "pre-odm-tx".into();
    prof.name = "Pre ODM Tx".into();
    prof.cpu.governor = "performance".into();
    prof.odm_profile_name = Some("overboost".into());
    prof.odm_power_limits = vec![60, 80, 100];
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Case A: Pre-ODM TDP channel 1 readback mismatch -> must fail and roll back channel 0 + CPU.
    let plat_a = Arc::clone(&rig.platform);
    *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
        if idx == 0 {
            // Arm readback mismatch for channel 1 after pre-tx baselines have been read.
            plat_a.tdp_readback_override.lock().unwrap().insert(1, 999);
        }
    }));
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform.tdp_readback_override.lock().unwrap().clear();
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 45);
    assert_eq!(rig.raw_platform.read_tdp(1).unwrap(), 65);
    assert_eq!(
        rig.raw_sysfs
            .read(
                &rig.root
                    .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
            )
            .unwrap()
            .trim(),
        "powersave"
    );

    // Case B: Pre-ODM TDPs succeed, then ODM write fails -> rolls back TDPs + CPU.
    rig.platform
        .fail_set_perf_profile
        .store(true, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform
        .fail_set_perf_profile
        .store(false, Ordering::SeqCst);
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 45);
    assert_eq!(rig.raw_platform.read_tdp(1).unwrap(), 65);
    assert_eq!(rig.raw_platform.read_tdp(2).unwrap(), 85);

    // Case C: Pre-ODM TDPs + ODM succeed, then post-ODM TDP channel 1 fails -> rolls back.
    let plat_for_hook = Arc::clone(&rig.platform);
    *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
        *plat_for_hook.fail_set_tdp_channel.lock().unwrap() = Some(1);
    }));
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform.reset_faults();
    rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 45);
    assert_eq!(rig.raw_platform.read_tdp(1).unwrap(), 65);

    // Case D: Clean commit with `!hw_odm_prev_present`.
    assert!(rig.backend.set_active_profile(&prof.id));
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 60);
    assert_eq!(rig.raw_platform.read_tdp(1).unwrap(), 80);
    assert_eq!(rig.raw_platform.read_tdp(2).unwrap(), 100);
}

// ============================================================================
// 2. Full Phase-2 Pipeline (Dynamic Boost, Brightness, Webcam, cTGP, KB) &
//    Stage-by-Stage Partial Failure Rollbacks
// ============================================================================

#[test]
fn phase2_full_pipeline_dynamic_boost_and_every_stage_failure_rolls_back() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);
    rig.raw_sysfs.set_file(
        rig.root
            .join("sys/class/backlight/intel_backlight/brightness"),
        "50",
    );

    let prof = make_full_profile("full-stage-rb", "Full Stage Rollback");
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    let assert_baselines_restored = |stage: &str| {
        assert_eq!(
            rig.raw_platform.read_tdp(0).unwrap(),
            45,
            "{stage}: TDP 0 restored"
        );
        assert_eq!(
            rig.raw_platform.read_tcc_offset().unwrap(),
            10,
            "{stage}: TCC restored"
        );
        assert_eq!(
            rig.raw_sysfs
                .read(
                    &rig.root
                        .join("sys/class/backlight/intel_backlight/brightness")
                )
                .unwrap()
                .trim(),
            "50",
            "{stage}: brightness restored"
        );
        assert!(
            rig.raw_platform.read_webcam().unwrap(),
            "{stage}: webcam restored"
        );
        assert_eq!(
            rig.backend.get_charge_end_threshold(),
            80,
            "{stage}: charging end restored"
        );
        assert_eq!(
            rig.raw_sysfs
                .read(
                    &rig.root
                        .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset")
                )
                .unwrap()
                .trim(),
            "10",
            "{stage}: cTGP restored"
        );
        assert_eq!(
            rig.platform.dynamic_boost_w.load(Ordering::SeqCst),
            10,
            "{stage}: Dynamic Boost restored"
        );
    };

    // Stage 2a: ODM readback mismatch
    *rig.platform.odm_readback_override.lock().unwrap() = Some(99);
    assert!(!rig.backend.set_active_profile(&prof.id));
    *rig.platform.odm_readback_override.lock().unwrap() = None;
    assert_baselines_restored("odm_readback_mismatch");

    // Stage 2a: TDP channel 1 readback mismatch
    let plat_tdp = Arc::clone(&rig.platform);
    *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
        if idx == 0 {
            plat_tdp
                .tdp_readback_override
                .lock()
                .unwrap()
                .insert(1, 111);
        }
    }));
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform.tdp_readback_override.lock().unwrap().clear();
    assert_baselines_restored("tdp_readback_mismatch");

    // Stage 2b: TCC write error
    rig.platform
        .fail_set_tcc_offset
        .store(true, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform
        .fail_set_tcc_offset
        .store(false, Ordering::SeqCst);
    assert_baselines_restored("tcc_error");

    // Stage 2c: Display brightness write error
    rig.sysfs.set_fail_write(Some("intel_backlight/brightness"));
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.sysfs.set_fail_write(None);
    assert_baselines_restored("brightness_error");

    // Stage 2c: Webcam write error
    rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform.fail_set_webcam.store(false, Ordering::SeqCst);
    assert_baselines_restored("webcam_error");

    // Stage 2d: Charging write error
    rig.sysfs
        .set_fail_write(Some("charge_control_end_threshold"));
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.sysfs.set_fail_write(None);
    assert_baselines_restored("charging_error");

    // Stage 2e: cTGP baseline unreadable (corrupt value)
    rig.raw_sysfs.set_file(
        rig.root
            .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
        "not-a-number",
    );
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.raw_sysfs.set_file(
        rig.root
            .join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
        "10",
    );
    assert_baselines_restored("ctgp_baseline_unreadable");

    // Stage 2e: cTGP write error
    rig.sysfs.set_fail_write(Some("ctgp_offset"));
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.sysfs.set_fail_write(None);
    assert_baselines_restored("ctgp_write_error");

    // Stage 2f: Dynamic Boost write error
    rig.platform
        .fail_set_dynamic_boost
        .store(true, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.platform
        .fail_set_dynamic_boost
        .store(false, Ordering::SeqCst);
    assert_baselines_restored("dynamic_boost_error");

    // Stage 2g: Keyboard write error -> rolls back Dynamic Boost + cTGP + charging + webcam + brightness + TCC + TDP + ODM + CPU
    rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.lighting.fail_kb_write.store(false, Ordering::SeqCst);
    assert_baselines_restored("keyboard_error");

    // Clean full commit succeeds and updates Dynamic Boost to 20W.
    assert!(rig.backend.set_active_profile(&prof.id));
    assert_eq!(rig.platform.dynamic_boost_w.load(Ordering::SeqCst), 20);
    assert_eq!(rig.raw_platform.read_tcc_offset().unwrap(), 20);
    assert_eq!(
        rig.raw_sysfs
            .read(
                &rig.root
                    .join("sys/class/backlight/intel_backlight/brightness")
            )
            .unwrap()
            .trim(),
        "80"
    );
    assert!(!rig.raw_platform.read_webcam().unwrap());
    assert_eq!(rig.backend.get_charge_end_threshold(), 90);
}

// ============================================================================
// 3. Incomplete Rollback -> PartialDegraded & CompensationFailed in TxJournal
// ============================================================================

#[test]
fn incomplete_rollback_marks_partial_degraded_and_records_compensation_failed() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    let prof = make_full_profile("rb-fail-prof", "Rollback Fail Profile");
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Fail keyboard write AND arm rollback failures on Dynamic Boost, TCC, and ODM readback.
    let plat_hook = Arc::clone(&rig.platform);
    *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
        plat_hook
            .fail_set_dynamic_boost
            .store(true, Ordering::SeqCst);
        plat_hook.fail_set_tcc_offset.store(true, Ordering::SeqCst);
        *plat_hook.odm_readback_override.lock().unwrap() = Some(77);
    }));
    rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);

    assert!(!rig.backend.set_active_profile(&prof.id));

    let snap = rig.backend.facade().state_store().load();
    assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);
    assert!(snap.applied.mode_reapply_pending);

    // Durable journal must contain a CompensationFailed terminal record and mark the tx unresolved.
    let report = rig.backend.tx_journal().replay_and_recover().unwrap();
    assert!(
        report
            .valid_entries
            .iter()
            .any(|(_, e)| e.state == WriteState::CompensationFailed),
        "Journal must persist a CompensationFailed terminal record; entries={:?}",
        report.valid_entries
    );
    assert!(
        !report.unresolved_tx_ids.is_empty(),
        "CompensationFailed transaction must remain unresolved until subsequent convergence"
    );

    // Clear faults and commit a clean profile -> converges back out of PartialDegraded.
    rig.platform.reset_faults();
    rig.lighting.fail_kb_write.store(false, Ordering::SeqCst);
    assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));
    let recovered = rig.backend.facade().state_store().load();
    assert_eq!(recovered.transition_status, TransitionStatus::Converged);
    assert!(!recovered.applied.mode_reapply_pending);
}

// ============================================================================
// 4. Concurrent Superseding Tx -> reconcile_to_latest_committed & Unmanaged Restore
// ============================================================================

#[test]
fn concurrent_superseding_tx_reconciles_to_latest_committed_including_unmanaged_fields() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    // Profile A touches EVERY subsystem (ODM, TDP, TCC, brightness, webcam, charging, cTGP, Dynamic Boost, KB).
    let prof_a = make_full_profile("superseded-a", "Superseded A");
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_a).unwrap()));

    // Profile B is minimal (does NOT manage ODM, TDP, TCC, brightness, webcam, cTGP, Dynamic Boost, KB)
    // so `reconcile_to_latest_committed_inner` exercises all `else if undo.wrote_*` unmanaged restore paths!
    let mut prof_b = default_office_profile();
    prof_b.id = "winner-b".into();
    prof_b.name = "Winner B".into();
    prof_b.odm_profile_name = None;
    prof_b.odm_power_limits.clear();
    prof_b.cpu.max_temp_c = None;
    prof_b.display.use_brightness = false;
    prof_b.webcam.use_status = false;
    prof_b.nvidia_ctgp_offset = None;
    prof_b.nvidia_dynamic_boost_w = None;
    prof_b.keyboard.keyboard_profile_id.clear();
    prof_b.selected_keyboard_profile = None;
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_b).unwrap()));

    // Reset brightness baseline to 50 after activate_hardware().
    rig.raw_sysfs.set_file(
        rig.root
            .join("sys/class/backlight/intel_backlight/brightness"),
        "50",
    );
    // Pause Tx1 (Profile A) right at Dynamic Boost write (no mutex held, after ODM, TDP, TCC,
    // brightness, webcam, charging, cTGP were all written), while Tx2 commits Profile B.
    let gate = Gate::new();
    let gate_hook = Arc::clone(&gate);
    *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
        gate_hook.arrive_and_wait();
    }));

    let backend_t1 = Arc::clone(&rig.backend);
    let prof_a_id = prof_a.id.clone();
    let t1 = std::thread::spawn(move || backend_t1.set_active_profile(&prof_a_id));

    gate.wait_until_entered();

    // Tx2 commits Profile B while Tx1 is paused -> bumps `profile_commit_epoch`.
    assert!(rig.backend.set_active_profile(&prof_b.id));

    // Release Tx1: it finishes KB write, sees epoch changed, and reconciles hardware to Profile B
    // (restoring unmanaged ODM, TDP, TCC, brightness, webcam, cTGP, Dynamic Boost, KB).
    gate.release();
    let _ = t1.join().unwrap();

    let active: UccProfile = serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active.id, prof_b.id);
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 45);
    assert_eq!(rig.raw_platform.read_tcc_offset().unwrap(), 10);
    assert_eq!(rig.platform.dynamic_boost_w.load(Ordering::SeqCst), 10);
    assert!(rig.raw_platform.read_webcam().unwrap());
    assert_eq!(
        rig.raw_sysfs
            .read(
                &rig.root
                    .join("sys/class/backlight/intel_backlight/brightness")
            )
            .unwrap()
            .trim(),
        "50"
    );

    // Second scenario: Tx1 fails its own write AFTER being superseded, AND reconcile encounters
    // a brightness/CPU write error -> `reconcile_to_latest_committed` marks PartialDegraded.
    let gate2 = Gate::new();
    let gate2_hook = Arc::clone(&gate2);
    *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
        gate2_hook.arrive_and_wait();
    }));
    let backend_t2 = Arc::clone(&rig.backend);
    let prof_a_id2 = prof_a.id.clone();
    let t2 = std::thread::spawn(move || backend_t2.set_active_profile(&prof_a_id2));

    gate2.wait_until_entered();
    // Commit winner-b (which does not manage brightness/ODM/DB) so Tx2 is superseded.
    assert!(rig.backend.set_active_profile(&prof_b.id));
    // Now arm Dynamic Boost failure (so Tx2's own write fails after being superseded)
    // AND brightness failure during reconcile_to_latest_committed.
    rig.platform
        .fail_set_dynamic_boost
        .store(true, Ordering::SeqCst);
    rig.sysfs.set_fail_write(Some("intel_backlight/brightness"));
    rig.platform
        .fail_set_tcc_offset
        .store(true, Ordering::SeqCst);
    gate2.release();
    assert!(!t2.join().unwrap());
    rig.sysfs.set_fail_write(None);
    rig.platform.reset_faults();

    let snap = rig.backend.facade().state_store().load();
    assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);
}

// ============================================================================
// 5. Phase 3 Concurrent Dirty-Seq Re-Verification & Unmanaged Baseline Restore
// ============================================================================

#[test]
fn phase3_concurrent_dirty_seq_reverification_and_failure_rollback() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    let prof_full = make_full_profile("p3-full", "Phase3 Full");
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_full).unwrap()));

    let mut prof_other = make_full_profile("p3-other", "Phase3 Other");
    prof_other.odm_power_limits = vec![50, 70, 90];
    prof_other.cpu.max_temp_c = Some(90); // offset 15
    prof_other.display.brightness = 70;
    prof_other.nvidia_ctgp_offset = Some(15);
    prof_other.nvidia_dynamic_boost_w = Some(15);
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_other).unwrap()));

    // Pause Tx1 at keyboard write, then launch Tx2 and pause Tx2 at keyboard write too
    // so BOTH are in-flight (`in_flight_profile_txs == 2`) and Tx2 dirtied every `*_write_seq`
    // without committing yet!
    let gate1 = Gate::new();
    let gate2 = Gate::new();
    let g1 = Arc::clone(&gate1);
    let g2 = Arc::clone(&gate2);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_hook = Arc::clone(&calls);

    // Install two-step hook via dynamic boost (Tx1 pauses, then Tx2 runs through Phase 1-2f and pauses).
    *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
        calls_hook.fetch_add(1, Ordering::SeqCst);
        g1.arrive_and_wait();
    }));

    let b1 = Arc::clone(&rig.backend);
    let id1 = prof_full.id.clone();
    let t1 = std::thread::spawn(move || b1.set_active_profile(&id1));
    gate1.wait_until_entered();

    // Now install hook on dynamic boost write for Tx2 (no mutex held) so Tx2 finishes CPU/ODM/TDP/TCC/brightness/webcam/charging/cTGP
    // (dirtying all seqs!) and pauses before Phase 3.
    *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
        g2.arrive_and_wait();
    }));
    let b2 = Arc::clone(&rig.backend);
    let id2 = prof_other.id.clone();
    let t2 = std::thread::spawn(move || b2.set_active_profile(&id2));
    gate2.wait_until_entered();

    // Release Tx1 first: Tx1 sees `in_flight_profile_txs > 1` and dirty seqs for CPU, ODM, TDP,
    // TCC, brightness, webcam, charging, cTGP, Dynamic Boost in Phase 3 and re-verifies them all!
    gate1.release();
    assert!(t1.join().unwrap());

    // Release Tx2: Tx2 sees epoch changed -> reconciles back to `prof_full`.
    gate2.release();
    let _ = t2.join().unwrap();

    let active: UccProfile = serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active.id, prof_full.id);
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 55);
    assert_eq!(rig.raw_platform.read_tcc_offset().unwrap(), 20);
    assert_eq!(rig.platform.dynamic_boost_w.load(Ordering::SeqCst), 20);
}

// ============================================================================
// 6. Stale Revision Detection in Phase 3 Rolls Back Hardware
// ============================================================================

#[test]
fn stale_revision_in_phase3_rolls_back_and_retries_cleanly() {
    let rig = build_rig(true);

    let mut prof = default_office_profile();
    prof.id = "stale-rev-prof".into();
    prof.name = "Stale Rev".into();
    prof.odm_power_limits = vec![50, 70, 90];
    prof.cpu.max_temp_c = Some(90); // offset 15
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Pause Tx1 (`set_active_profile`) during TCC write.
    let gate = Gate::new();
    let gate_hook = Arc::clone(&gate);
    *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
        gate_hook.arrive_and_wait();
    }));

    let b1 = Arc::clone(&rig.backend);
    let id1 = prof.id.clone();
    let t1 = std::thread::spawn(move || b1.set_active_profile(&id1));
    gate.wait_until_entered();

    // While Tx1 is paused, modify `stale-rev-prof` on disk (not active yet, so `save_custom_profile`
    // updates settings directly without committing a profile epoch).
    let mut updated = prof.clone();
    updated.cpu.max_temp_c = Some(82); // offset 23
    updated.odm_power_limits = vec![40, 60, 80];
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&updated).unwrap()));

    // Release Tx1: Phase 3 detects `stored != expected` -> `ApplyOutcome::StaleRevision`, rolls back
    // hardware, and `set_active_profile` retries with the fresh revision (`max_temp_c = 82`).
    gate.release();
    assert!(t1.join().unwrap());
    assert_eq!(rig.raw_platform.read_tcc_offset().unwrap(), 23);
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 40);
}

// ============================================================================
// 7. Live Abort (Suspending) During Apply, Rollback, and Reconcile
// ============================================================================

#[test]
fn live_suspend_abort_during_apply_and_rollback_marks_dirty_and_recovers_on_resume() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    let prof = make_full_profile("abort-suspend", "Abort Suspend");
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Case A: `mark_suspending_immediate()` fires mid-Phase 2 (during TCC write) -> live abort.
    let b_hook = Arc::clone(&rig.backend);
    *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
        b_hook.mark_suspending_immediate();
    }));
    assert!(!rig.backend.set_active_profile(&prof.id));
    let snap = rig.backend.facade().state_store().load();
    assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);
    assert!(snap.applied.mode_reapply_pending);

    // Resume from immediate suspend (lifecycle was still `Running` with arbiter `Revoking` -> reclaims ownership!).
    let resume_epoch = rig.backend.begin_sleep_epoch();
    rig.backend.on_system_resume_epoch(resume_epoch);
    assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));

    // Case B: `mark_suspending_immediate()` fires mid-rollback (when keyboard write fails and
    // rollback begins restoring Dynamic Boost -> `rollback_aborted()` returns true!).
    let b_hook2 = Arc::clone(&rig.backend);
    *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
        // First call is forward Phase 2f; arm second call (rollback) to trigger suspending.
        let b_inner = Arc::clone(&b_hook2);
        let _ = b_inner;
    }));
    // Use `on_kb_write` to arm `on_set_dynamic_boost` for rollback!
    let plat_rb = Arc::clone(&rig.platform);
    let b_rb = Arc::clone(&rig.backend);
    *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
        let b_inner = Arc::clone(&b_rb);
        *plat_rb.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            b_inner.mark_suspending_immediate();
        }));
    }));
    rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    rig.lighting.fail_kb_write.store(false, Ordering::SeqCst);

    let snap2 = rig.backend.facade().state_store().load();
    assert_eq!(snap2.transition_status, TransitionStatus::PartialDegraded);

    // Recover cleanly via resume.
    let resume_epoch2 = rig.backend.begin_sleep_epoch();
    rig.backend.on_system_resume_epoch(resume_epoch2);
    assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));
}

// ============================================================================
// 8. Durable TxJournal Intent & Terminal Write Failures (Fail-Closed & OutcomeUnknown)
// ============================================================================

#[test]
fn durable_tx_journal_unwritable_dir_and_terminal_write_failure_fail_closed() {
    // Case A: Journal parent directory blocked by a regular file -> intent write fails before HW dispatch.
    {
        let rig = build_rig(false);
        let var_lib = rig.root.join("var/lib");
        std::fs::create_dir_all(&var_lib).unwrap();
        // Create regular file at `var/lib/ucc` so DirBuilder::create fails.
        std::fs::write(var_lib.join("ucc"), "blocker").unwrap();

        rig.backend.facade().mark_running(false);
        rig.raw_platform.clear_journal();
        assert!(
            !rig.backend.set_active_profile(PROFILE_ID_QUIET),
            "Journal intent failure must fail closed"
        );
        assert!(
            rig.raw_platform.journal().is_empty(),
            "No hardware writes may occur when durable intent fails"
        );
    }

    // Case B: Journal intent succeeds, then mid-transaction `tx_journal.json` is replaced with a directory
    // so terminal `ConfirmedApplied` write fails -> `OutcomeUnknown` & `is_profile_journal_blocked()`.
    {
        let rig = build_rig(true);
        let journal_path = rig.backend.tx_journal().path().to_path_buf();

        let mut prof = default_quiet_profile();
        prof.id = "journal-term-fail".into();
        prof.name = "Journal Term Fail".into();
        prof.cpu.max_temp_c = Some(90);
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

        let jp = journal_path.clone();
        *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
            let _ = std::fs::remove_file(&jp);
            let _ = std::fs::create_dir_all(&jp);
        }));

        assert!(
            !rig.backend.set_active_profile(&prof.id),
            "Terminal journal failure must surface failure/OutcomeUnknown"
        );
        assert!(
            rig.backend.facade().is_profile_journal_blocked(),
            "Terminal journal failure must latch durability_unknown fence"
        );
        // Subsequent profile applies must fail closed while fence is latched.
        assert!(!rig.backend.set_active_profile(PROFILE_ID_OFFICE));
    }
}

// ============================================================================
// 9. Vendor-Unsupported Transactions, Custom Profile JSON Validation & Caps
// ============================================================================

#[test]
fn vendor_unsupported_transactions_custom_profile_crud_and_emergency_handoff() {
    let unsupported_caps = PlatformCapabilities {
        backend: PlatformBackendKind::Unsupported,
        device: DeviceCapabilities {
            vendor: DeviceVendor::default(),
            ..Default::default()
        },
        tdp_channels: 0,
        perf_profiles_available: 0,
    };
    let rig = build_rig_with_caps(unsupported_caps, true);

    // Malformed / non-object / invalid-id JSON rejected cleanly by `save_custom_profile` & `update_custom_profile`.
    assert!(!rig.backend.save_custom_profile("not json"));
    assert!(!rig.backend.save_custom_profile("[1,2,3]"));
    assert!(!rig
        .backend
        .save_custom_profile(r#"{"id": 123, "name": "Bad"}"#));
    assert!(!rig
        .backend
        .save_custom_profile(r#"{"id": "", "name": 12345}"#));
    assert!(!rig.backend.update_custom_profile("not json"));

    // Auto-generated ID when `id` is missing or empty.
    let mut template = default_office_profile();
    template.id = String::new();
    template.name = "Auto Generated Custom".into();
    let mut val = serde_json::to_value(&template).unwrap();
    val.as_object_mut().unwrap().remove("id");
    assert!(rig.backend.save_custom_profile(&val.to_string()));

    // Create an explicit custom profile, activate it on vendor-unsupported backend, update it while active,
    // map it in state_map, and delete it while active (verifying fallback).
    let mut custom = default_quiet_profile();
    custom.id = "unsup-custom-1".into();
    custom.name = "Unsupported Custom 1".into();
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&custom).unwrap()));
    assert!(rig.backend.set_state_map("power_ac", &custom.id));
    assert!(rig.backend.set_active_profile(&custom.id));
    let active: UccProfile = serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active.id, custom.id);

    // Update active custom profile on vendor-unsupported backend.
    custom.description = "Updated description".into();
    assert!(rig
        .backend
        .update_custom_profile(&serde_json::to_string(&custom).unwrap()));

    // Delete active custom profile -> falls back to office profile.
    assert!(rig.backend.delete_custom_profile(&custom.id));
    let after_del: UccProfile =
        serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(after_del.id, PROFILE_ID_OFFICE);

    // Emergency handoff on vendor-unsupported backend must succeed without panicking.
    rig.backend.emergency_ec_handoff();
    // Profile apply after shutdown must fail cleanly.
    assert!(!rig.backend.set_active_profile(PROFILE_ID_QUIET));
}

// ============================================================================
// 10. Deleting Active & Inactive Custom Profiles (TDP Restore & Lease Revoke)
// ============================================================================

#[test]
fn delete_custom_profile_restores_initial_tdps_and_revokes_leases() {
    let rig = build_rig(true);
    // Initial TDPs captured at `activate_hardware()` were (45, 65, 85).

    // Create custom profile with custom TDP limits and activate it.
    let mut custom = default_quiet_profile();
    custom.id = "del-tdp-active".into();
    custom.name = "Delete TDP Active".into();
    custom.odm_power_limits = vec![30, 50, 70];
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&custom).unwrap()));
    assert!(rig.backend.set_state_map("power_ac", &custom.id));
    assert!(rig.backend.set_active_profile(&custom.id));
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 30);

    // Acquire a TempProfile lease targeting `del-tdp-active` as well.
    let resp = acquire_temp_profile_lease(
        &rig.backend,
        ":1.200",
        &custom.id,
        LeaseScope::SessionBound,
        None,
    );
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));

    // Delete active custom profile -> falls back to Office (empty odm_power_limits) and restores
    // initial TDPs (45, 65, 85) and revokes the lease!
    assert!(rig.backend.delete_custom_profile(&custom.id));
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 45);
    assert_eq!(rig.raw_platform.read_tdp(1).unwrap(), 65);
    assert_eq!(rig.raw_platform.read_tdp(2).unwrap(), 85);

    // Also test deleting an INACTIVE custom profile that is mapped in `state_map` and referenced
    // by a TempProfile lease (covers lines 3491-3525 in profile_tx.rs).
    let mut custom2 = default_quiet_profile();
    custom2.id = "del-inactive-mapped".into();
    custom2.name = "Delete Inactive Mapped".into();
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&custom2).unwrap()));
    assert!(rig.backend.set_state_map("power_bat", &custom2.id));
    let resp2 = acquire_temp_profile_lease(
        &rig.backend,
        ":1.201",
        &custom2.id,
        LeaseScope::SessionBound,
        None,
    );
    assert!(matches!(resp2.outcome, ActionOutcome::Applied { .. }));
    // R10-A2-01: legacy set_active_profile must not overwrite an active TempProfile lease.
    assert!(!rig.backend.set_active_profile(PROFILE_ID_OFFICE));
    assert!(rig.backend.delete_custom_profile(&custom2.id));
    // Deleting non-existent profile returns false.
    assert!(!rig.backend.delete_custom_profile("does-not-exist"));
}

// ============================================================================
// 11. Non-Controlled Fan Profile, WMI Events, Mode Button Fallback, Leases & Power Requests
// ============================================================================

#[test]
fn non_controlled_fan_wmi_events_mode_button_fallback_and_lease_reconcile() {
    let rig = build_rig(true);

    // 1. Non-controlled fan profile when `set_fans_auto` fails -> sets mode_reapply_pending.
    let mut auto_fan_prof = default_office_profile();
    auto_fan_prof.id = "auto-fan-prof".into();
    auto_fan_prof.name = "Auto Fan Prof".into();
    auto_fan_prof.fan.use_control = false;
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&auto_fan_prof).unwrap()));
    rig.platform
        .fail_set_fans_auto
        .store(true, Ordering::SeqCst);
    assert!(rig.backend.set_active_profile(&auto_fan_prof.id));
    assert!(
        rig.backend
            .facade()
            .state_store()
            .load()
            .applied
            .mode_reapply_pending
    );

    // 2. `handle_wmi_system_event("sync_ec_safety")` with `fan_control_enabled == false` and
    // `restore_auto` failing exercises `sync_fan_state_from_ec` error branch (backend.rs:1404).
    let evt = UwccWmiEvent {
        timestamp_ns: 10,
        code: 0x00BB,
        payload: 0,
    };
    rig.backend
        .handle_wmi_system_event("sync_ec_safety", evt, None);
    rig.platform
        .fail_set_fans_auto
        .store(false, Ordering::SeqCst);

    // 3. `handle_wmi_system_event("dc_adapter_changed")` when `reconcile_power_state_checked` fails
    // falls back to `apply_charging_settings_for_profile` (backend.rs:1432-1436).
    rig.sysfs.set_fail_write(Some("scaling_governor"));
    let dc_evt = UwccWmiEvent {
        timestamp_ns: 11,
        code: 0x00AB,
        payload: 0,
    };
    rig.backend
        .handle_wmi_system_event("dc_adapter_changed", dc_evt, None);
    rig.sysfs.set_fail_write(None);

    // 4. `handle_mode_button_action("toggle_custom_max")` with `set_fan_boost` returning
    // `Unsupported` -> falls through to legacy High Performance profile toggle, and second press
    // restores previous profile (backend.rs:1633-1679).
    assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));
    rig.platform.fan_boost_mode.store(1, Ordering::SeqCst); // Unsupported
    rig.backend
        .handle_mode_button_action("toggle_custom_max", None);
    let hp_id = default_high_performance_profile().id;
    let active_after_on: UccProfile =
        serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active_after_on.id, hp_id);

    // Second toggle restores previous profile (Office).
    rig.backend
        .handle_mode_button_action("toggle_custom_max", None);
    let active_after_off: UccProfile =
        serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active_after_off.id, PROFILE_ID_OFFICE);

    // `set_fan_boost` returning Io error logs and returns without changing profile (backend.rs:1637-1642).
    rig.platform.fan_boost_mode.store(2, Ordering::SeqCst); // Io error
    rig.backend
        .handle_mode_button_action("toggle_custom_max", None);
    let active_still: UccProfile =
        serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active_still.id, PROFILE_ID_OFFICE);
    rig.platform.fan_boost_mode.store(0, Ordering::SeqCst);

    // 5. `is_recent_daemon_win_lock` returns false before write, true after `fn_f2 -> lock_screen`.
    assert!(!rig.backend.is_recent_daemon_win_lock(1200));
    let uinput = MockUinputEmitter::new();
    rig.raw_platform.set_mock_win_lock(true);
    rig.backend.handle_wmi_hotkey_action(
        "fn_f2",
        "lock_screen",
        UwccWmiEvent {
            timestamp_ns: 20,
            code: 0x00A5,
            payload: 0,
        },
        Some(&uinput),
    );
    assert!(rig.backend.is_recent_daemon_win_lock(1200));

    // 6. Legacy temp profile + `reconcile_expired_temp_profile_leases` (backend.rs:2610-2614).
    assert!(rig.backend.set_temp_profile(PROFILE_ID_QUIET));
    rig.backend.reconcile_expired_temp_profile_leases();
    let active_temp: UccProfile =
        serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
    assert_eq!(active_temp.id, PROFILE_ID_QUIET);
    assert!(rig.backend.set_temp_profile(""));

    // 7. `reconcile_temp_profile_leases_on_power_change()` revokes power-state-bound lease (backend.rs:2628-2636).
    let lease_resp = acquire_temp_profile_lease(
        &rig.backend,
        ":1.205",
        PROFILE_ID_QUIET,
        LeaseScope::ExplicitOrProfileBound,
        Some(60_000),
    );
    assert!(matches!(lease_resp.outcome, ActionOutcome::Applied { .. }));
    // Base profile update while TempProfile lease is active preserves active lease in StateStore (profile_tx.rs:2463-2479).
    assert!(rig.backend.set_state_map("power_ac", PROFILE_ID_OFFICE));
    rig.backend.reconcile_temp_profile_leases_on_power_change();

    // 8. `RegisterPowerRequest` expiry with one short TTL and one long TTL (backend.rs:2587-2588, 2605).
    for (app_id, ttl_ms) in [("short-app", 1u64), ("long-app", 60_000u64)] {
        let req = ActionRequest {
            id: ActionId::new("core.power.register_request"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::RegisterPowerRequest {
                app_id: app_id.to_string(),
                mode: "ac".to_string(),
                ttl_ms: Some(ttl_ms),
            }),
            lease: None,
        };
        let raw = rig.backend.execute_action_json(
            &serde_json::to_string(&req).unwrap(),
            ":1.300",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        );
        let resp: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
        assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    }
    std::thread::sleep(Duration::from_millis(5));
    rig.backend.reconcile_expired_temp_profile_leases();
    let policy_val: Value = serde_json::from_str(&rig.backend.get_power_policy_json()).unwrap();
    let apps = policy_val["registered_apps"].as_array().unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["name"], "redacted");
    assert_eq!(apps[0]["owner"], "redacted");
}

// ============================================================================
// 12. Suspend/Resume Lid-Closed, Stale Epochs, Startup P0 Triad Faults & Emergency Handoff
// ============================================================================

#[test]
fn suspend_resume_lid_closed_stale_epochs_and_p0_triad_fault_isolation() {
    // Part A: Startup-phase suspend before `activate_hardware()` runs direct P0 triad with
    // error and panic isolation (`run_direct_p0_triad_guarded`, backend.rs:2894-2905, 3327-3365).
    {
        let rig = build_rig(false);
        rig.platform.p0_pwup_mode.store(1, Ordering::SeqCst); // Io error
        rig.platform.p0_mode_enable_mode.store(2, Ordering::SeqCst); // panic caught
        rig.platform.p0_fans_auto_mode.store(1, Ordering::SeqCst); // Io error

        let ep = rig.backend.begin_sleep_epoch();
        rig.backend.on_system_suspend_epoch(ep);
        assert!(
            !rig.backend.was_hardware_activated(),
            "startup-phase suspend must not mark hardware activated"
        );

        // Stale suspend & resume epochs are ignored cleanly (backend.rs:2839, 2926).
        let newer = rig.backend.begin_sleep_epoch();
        assert!(
            newer > ep,
            "subsequent sleep epoch must be strictly greater"
        );
        let lc_before_stale = rig
            .backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle;
        rig.backend.on_system_suspend_epoch(ep);
        rig.backend.on_system_resume_epoch(ep);
        assert_eq!(
            rig.backend
                .facade()
                .state_store()
                .snapshot()
                .observed
                .lifecycle,
            lc_before_stale,
            "stale suspend/resume epochs must not alter lifecycle state"
        );

        // Clear faults and resume on `newer` epoch.
        // Because `set_fans_auto` failed during suspend (UCC-03), resume stays fail-closed in
        // `Resuming` until `tick_fans_once` obtains fresh `set_fans_auto` confirmation.
        rig.platform.reset_faults();
        rig.backend.on_system_resume_epoch(newer);
        assert!(
            rig.backend.was_hardware_activated(),
            "resume on newer epoch after clearing faults must complete hardware activation"
        );
        assert_eq!(
            rig.backend
                .facade()
                .state_store()
                .snapshot()
                .observed
                .lifecycle,
            ucc_contracts::LifecycleState::Resuming,
            "UCC-03: resume after failed suspend set_fans_auto must hold Resuming until fresh confirmation"
        );
        rig.backend.tick_fans_once();
        assert_eq!(
            rig.backend
                .facade()
                .state_store()
                .snapshot()
                .observed
                .lifecycle,
            ucc_contracts::LifecycleState::Running,
            "resume on newer epoch after clearing faults and fresh fan confirmation must transition lifecycle to Running"
        );
    }

    // Part B: Activate with persisted lightbar config, suspend, close lid, resume with lid closed
    // (sets lightbar/keyboard resume pending and blanks lid lighting), then reopen lid.
    {
        let rig = build_rig(true);
        // Save a lightbar config so a second session exercises `activate_hardware` lightbar branch (backend.rs:2467-2472).
        let lb_cfg = json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 180,
                    "mode": "Pulse (stays on)",
                    "color_mode": [10, 20, 255]
                }
            }
        });
        assert!(rig.backend.set_lightbar_settings_json(&lb_cfg.to_string()));

        // Suspend cleanly.
        let s_ep = rig.backend.begin_sleep_epoch();
        rig.backend.on_system_suspend_epoch(s_ep);

        // Close lid while suspended, then resume with lid closed (backend.rs:3005-3006, 3048-3050, 3239-3245).
        let _ = rig.backend.on_lid_state_changed(true);
        assert!(rig.backend.is_lid_closed());
        let r_ep = rig.backend.begin_sleep_epoch();
        rig.backend.on_system_resume_epoch(r_ep);

        // Reopen lid -> restores lighting cleanly.
        let _ = rig.backend.on_lid_state_changed(false);
        assert!(!rig.backend.is_lid_closed());

        // Resume with `reconcile_power = false` (`on_system_resume()`) expiring a due TempProfile lease (backend.rs:3100).
        assert!(rig.backend.set_state_map("power_ac", PROFILE_ID_OFFICE));
        let lease_resp = acquire_temp_profile_lease(
            &rig.backend,
            ":1.400",
            PROFILE_ID_QUIET,
            LeaseScope::ExplicitOrProfileBound,
            Some(1),
        );
        assert!(matches!(lease_resp.outcome, ActionOutcome::Applied { .. }));
        std::thread::sleep(Duration::from_millis(5));
        rig.backend.on_system_resume();
        let active: UccProfile =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(active.id, PROFILE_ID_OFFICE);

        // Emergency EC handoff while running, and again when already ShuttingDown (backend.rs:3381-3396).
        rig.backend.emergency_ec_handoff();
        rig.backend.emergency_ec_handoff();
    }

    // Part C: `activate_hardware()` early abort when `mark_suspending_immediate()` is set beforehand (backend.rs:2396).
    {
        let rig = build_rig(false);
        rig.backend.mark_suspending_immediate();
        rig.backend.activate_hardware();
        assert!(
            !rig.backend.was_hardware_activated(),
            "activate_hardware must abort early without marking hardware activated when suspending"
        );
    }
}

#[test]
fn tx_journal_entries_have_valid_terminal_write_states_after_commit_and_rollback() {
    let rig = build_rig(true);
    let mut prof = default_quiet_profile();
    prof.id = "journal-check".into();
    prof.name = "Journal Check".into();
    prof.cpu.max_temp_c = Some(92);
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Successful commit -> journal replay shows zero unresolved transactions.
    assert!(rig.backend.set_active_profile(&prof.id));
    let recovery = rig.backend.tx_journal().replay_and_recover().unwrap();
    assert!(recovery.unresolved_tx_ids.is_empty());
    assert!(
        recovery
            .valid_entries
            .iter()
            .any(|(_, e)| e.state == WriteState::ConfirmedApplied),
        "expected ConfirmedApplied entry in tx journal after commit"
    );

    // Failed commit with clean rollback -> journal replay still shows zero unresolved transactions.
    // Under P1-10, a non-Unsupported/non-InvalidArgument TCC error triggers rollback restore of
    // `prev_tcc_offset`, so make the injected TCC fault one-shot (clear before rollback runs).
    rig.platform
        .fail_set_tcc_offset
        .store(true, Ordering::SeqCst);
    let plat_tcc = Arc::clone(&rig.platform);
    *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
        let plat_inner = Arc::clone(&plat_tcc);
        // On the next call (rollback), allow `set_tcc_offset(prev_tcc)` to succeed.
        *plat_tcc.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
            plat_inner
                .fail_set_tcc_offset
                .store(false, Ordering::SeqCst);
        }));
    }));
    let mut prof2 = default_office_profile();
    prof2.id = "journal-check-fail".into();
    prof2.name = "Journal Check Fail".into();
    prof2.cpu.max_temp_c = Some(88);
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof2).unwrap()));
    assert!(!rig.backend.set_active_profile(&prof2.id));
    rig.platform
        .fail_set_tcc_offset
        .store(false, Ordering::SeqCst);
    *rig.platform.on_set_tcc_offset.lock().unwrap() = None;

    let recovery2 = rig.backend.tx_journal().replay_and_recover().unwrap();
    assert!(recovery2.unresolved_tx_ids.is_empty());
    assert!(
        recovery2
            .valid_entries
            .iter()
            .any(|(_, e)| e.state == WriteState::Compensated),
        "expected Compensated entry in tx journal after clean rollback"
    );
}

// ============================================================================
// 13. Superseded Rollback Inside `rollback_tx_locked` (Ok & Failed Reconcile)
//     and Reconcile Abort / Readback Mismatch Paths (`profile_rollback.rs`)
// ============================================================================

#[test]
fn rollback_tx_locked_detects_superseding_epoch_and_reconciles_to_latest() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    let prof_a = make_full_profile("rb-sup-a", "RB Sup A");
    let mut prof_b = default_office_profile();
    prof_b.id = "rb-sup-b".into();
    prof_b.name = "RB Sup B".into();
    prof_b.odm_profile_name = Some("enthusiast".into());
    prof_b.odm_power_limits = vec![50, 70, 90];
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_a).unwrap()));
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_b).unwrap()));

    // Hook `set_tdp` channel 0 to arm `on_read_tdp` + mismatch, so when `read_tdp(0)` runs
    // (AFTER Phase 2's epoch check and BEFORE `rollback_tx`), a concurrent thread commits `prof_b`,
    // causing `rollback_tx_locked` to see `superseded() == true` and call `reconcile_to_latest_committed_inner`.
    for fail_reconcile in [false, true] {
        rig.platform.reset_faults();
        rig.sysfs.set_fail_write(None);
        assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));

        let plat = Arc::clone(&rig.platform);
        let backend_c = Arc::clone(&rig.backend);
        let sysfs_c = Arc::clone(&rig.sysfs);
        let prof_b_id = prof_b.id.clone();

        *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
            if idx == 0 {
                let plat_r = Arc::clone(&plat);
                let b_r = Arc::clone(&backend_c);
                let s_r = Arc::clone(&sysfs_c);
                let b_id = prof_b_id.clone();
                // Return mismatched value on channel 0 readback.
                plat.tdp_readback_override.lock().unwrap().insert(0, 999);
                *plat.on_read_tdp.lock().unwrap() = Some(Box::new(move |_| {
                    // Clear override so `prof_b` commits cleanly, then re-arm mismatch for caller!
                    plat_r.tdp_readback_override.lock().unwrap().clear();
                    let b_spawn = Arc::clone(&b_r);
                    let id_spawn = b_id.clone();
                    let h = std::thread::spawn(move || b_spawn.set_active_profile(&id_spawn));
                    assert!(h.join().unwrap());
                    // Force caller's readback to mismatch so it enters `rollback_tx_locked` with stale `start_epoch`.
                    plat_r.tdp_readback_override.lock().unwrap().insert(0, 999);
                    if fail_reconcile {
                        // Fail ODM readback and CPU governor during `reconcile_to_latest_committed_inner`.
                        *plat_r.odm_readback_override.lock().unwrap() = Some(88);
                        s_r.set_fail_write(Some("scaling_governor"));
                    } else {
                        // Also clear override right after this read so reconcile's TDP writes verify cleanly.
                        let plat_clr = Arc::clone(&plat_r);
                        *plat_r.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                            plat_clr.tdp_readback_override.lock().unwrap().clear();
                        }));
                    }
                }));
            }
        }));

        assert!(!rig.backend.set_active_profile(&prof_a.id));
        rig.platform.reset_faults();
        rig.sysfs.set_fail_write(None);

        if fail_reconcile {
            let snap = rig.backend.facade().state_store().load();
            assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);
        } else {
            let active: UccProfile =
                serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
            assert_eq!(active.id, prof_b.id);
        }
    }
}

// ============================================================================
// 14. Parameterized Phase-2 Live-Abort & Supersede Sweep (`profile_tx.rs`)
// ============================================================================

#[test]
fn phase2_live_abort_and_supersede_sweep_across_subsystems() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    let prof_a = make_full_profile("sweep-a", "Sweep A");
    let mut prof_b = default_office_profile();
    prof_b.id = "sweep-b".into();
    prof_b.name = "Sweep B".into();
    prof_b.odm_profile_name = None;
    prof_b.odm_power_limits.clear();
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_a).unwrap()));
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_b).unwrap()));

    // Sweep 1: Live-suspend abort at each hardware stage (pre-ODM TDP, ODM, post-ODM TDP,
    // normal ODM, normal TDP, brightness, webcam, charging, cTGP, Dynamic Boost, keyboard).
    #[derive(Debug)]
    enum Stage {
        PreOdmTdp,
        PreOdmOdm,
        NormalOdm,
        NormalTdp,
        Brightness,
        Webcam,
        Charging,
        Ctgp,
        DynamicBoost,
        Keyboard,
    }
    let stages = [
        Stage::PreOdmTdp,
        Stage::PreOdmOdm,
        Stage::NormalOdm,
        Stage::NormalTdp,
        Stage::Brightness,
        Stage::Webcam,
        Stage::Charging,
        Stage::Ctgp,
        Stage::DynamicBoost,
        Stage::Keyboard,
    ];

    for stage in &stages {
        rig.platform.reset_faults();
        rig.sysfs.set_fail_write(None);
        *rig.sysfs.on_write.lock().unwrap() = None;
        *rig.sysfs.on_write_substr.lock().unwrap() = None;
        *rig.lighting.on_kb_write.lock().unwrap() = None;
        let b = Arc::clone(&rig.backend);
        let hook_fired = Arc::new(AtomicBool::new(false));
        let hf = Arc::clone(&hook_fired);

        match stage {
            Stage::PreOdmTdp => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
            Stage::PreOdmOdm => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
            Stage::NormalOdm => {
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
            Stage::NormalTdp => {
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
            Stage::Brightness => {
                rig.sysfs
                    .set_on_write_matching("intel_backlight/brightness", move |_, _| {
                        hf.store(true, Ordering::SeqCst);
                        b.mark_suspending_immediate();
                    });
            }
            Stage::Webcam => {
                *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
            Stage::Charging => {
                rig.sysfs
                    .set_on_write_matching("charge_control_", move |_, _| {
                        hf.store(true, Ordering::SeqCst);
                        b.mark_suspending_immediate();
                    });
            }
            Stage::Ctgp => {
                rig.sysfs.set_on_write_matching("ctgp_offset", move |_, _| {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                });
            }
            Stage::DynamicBoost => {
                *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
            Stage::Keyboard => {
                *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
                    hf.store(true, Ordering::SeqCst);
                    b.mark_suspending_immediate();
                }));
            }
        }

        let applied = rig.backend.set_active_profile(&prof_a.id);
        assert!(
            hook_fired.load(Ordering::SeqCst),
            "stage {stage:?} fault-injection hook must fire"
        );
        assert!(!applied, "stage {stage:?} live suspend abort must fail");
        assert_eq!(
            rig.backend
                .facade()
                .state_store()
                .snapshot()
                .transition_status,
            ucc_daemon_core::TransitionStatus::PartialDegraded,
            "stage {stage:?} live suspend abort must mark PartialDegraded"
        );

        // Resume to clear suspending fence before next stage.
        rig.platform.reset_faults();
        let ep = rig.backend.begin_sleep_epoch();
        rig.backend.on_system_resume_epoch(ep);
    }

    // Sweep 2: Concurrent supersede at ODM, TDP, TCC, and Webcam stages.
    for target_stage in 0..4 {
        rig.platform.reset_faults();
        assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));
        let gate = Gate::new();
        let g = Arc::clone(&gate);
        match target_stage {
            0 => {
                rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    g.arrive_and_wait();
                }));
            }
            1 => {
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    g.arrive_and_wait();
                }));
            }
            2 => {
                *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                    g.arrive_and_wait();
                }));
            }
            _ => {
                *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                    g.arrive_and_wait();
                }));
            }
        }

        let b1 = Arc::clone(&rig.backend);
        let id_a = prof_a.id.clone();
        let t1 = std::thread::spawn(move || b1.set_active_profile(&id_a));
        gate.wait_until_entered();

        // Commit `prof_b` concurrently to supersede `t1`.
        assert!(rig.backend.set_active_profile(&prof_b.id));
        gate.release();
        let _ = t1.join().unwrap();

        let active: UccProfile =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(active.id, prof_b.id);
    }
}

// ============================================================================
// 15. Phase 3 Dirty-Seq Re-Verification Failures Roll Back Under `hw_reconcile_lock`
// ============================================================================

#[test]
fn phase3_dirty_seq_reverification_failures_roll_back_cleanly() {
    let rig = build_rig(true);
    seed_keyboard_profiles(&rig.backend);

    let prof_a = make_full_profile("p3-fail-a", "P3 Fail A");
    let mut prof_b = make_full_profile("p3-fail-b", "P3 Fail B");
    prof_b.cpu.governor = "powersave".into();
    prof_b.odm_profile_name = Some("overboost".into());
    prof_b.odm_power_limits = vec![50, 70, 90];
    prof_b.cpu.max_temp_c = Some(90);
    prof_b.display.brightness = 70;
    prof_b.webcam.status = true;
    prof_b.nvidia_ctgp_offset = Some(15);
    prof_b.nvidia_dynamic_boost_w = Some(15);
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_a).unwrap()));
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_b).unwrap()));

    // Test Phase 3 re-verification failure on: ODM, TDP, Charging, cTGP, CPU, TCC, Brightness, Webcam, Dynamic Boost.
    for fail_kind in 0..9 {
        rig.platform.reset_faults();
        rig.sysfs.set_fail_write(None);
        rig.lighting.fail_kb_write.store(false, Ordering::SeqCst);
        assert!(rig.backend.set_active_profile(PROFILE_ID_OFFICE));

        let gate1 = Gate::new();
        let gate2 = Gate::new();
        let g1 = Arc::clone(&gate1);
        let g2 = Arc::clone(&gate2);

        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            g1.arrive_and_wait();
        }));
        let b1 = Arc::clone(&rig.backend);
        let id_a = prof_a.id.clone();
        let t1 = std::thread::spawn(move || b1.set_active_profile(&id_a));
        gate1.wait_until_entered();

        // Tx2 dirties all hardware write seqs and pauses before Phase 3.
        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            g2.arrive_and_wait();
        }));
        let b2 = Arc::clone(&rig.backend);
        let id_b = prof_b.id.clone();
        let t2 = std::thread::spawn(move || b2.set_active_profile(&id_b));
        gate2.wait_until_entered();

        // Arm the targeted Phase 3 re-verification failure before releasing Tx1!
        match fail_kind {
            0 => rig
                .platform
                .fail_set_perf_profile
                .store(true, Ordering::SeqCst),
            1 => *rig.platform.fail_set_tdp_channel.lock().unwrap() = Some(0),
            2 => rig
                .sysfs
                .set_fail_write(Some("charge_control_end_threshold")),
            3 => rig.sysfs.set_fail_write(Some("ctgp_offset")),
            4 => rig.sysfs.set_fail_write(Some("scaling_governor")),
            5 => rig
                .platform
                .fail_set_tcc_offset
                .store(true, Ordering::SeqCst),
            6 => rig.sysfs.set_fail_write(Some("intel_backlight/brightness")),
            7 => rig.platform.fail_set_webcam.store(true, Ordering::SeqCst),
            _ => rig
                .platform
                .fail_set_dynamic_boost
                .store(true, Ordering::SeqCst),
        }

        gate1.release();
        let r1 = t1.join().unwrap();
        assert!(
            !r1,
            "fail_kind {fail_kind} must fail Phase 3 re-verification"
        );

        rig.platform.reset_faults();
        rig.sysfs.set_fail_write(None);
        gate2.release();
        let _ = t2.join().unwrap();
    }
}

// ============================================================================
// 16. Remaining `backend.rs` & `profile_tx.rs` Edge Cases:
//     Lightbar Restart Restore, Empty state_map Fallback, DC Adapter Fallback,
//     Lid-Closed Resume When Running, Emergency Startup P0 Triad, Delete Fallback TDP
// ============================================================================

#[test]
fn lightbar_restart_restore_empty_state_map_dc_fallback_and_startup_emergency_handoff() {
    // Part A: Persisted lightbar config restored on daemon restart (`backend.rs:2467-2472`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_full_sysfs(&root, &raw_sysfs);
        let make_backend = || {
            let raw_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
            raw_p.set_fan_temp(0, 50);
            raw_p.set_fan_temp(1, 48);
            raw_p.set_tdp_limits(0, (15, 90));
            raw_p.set_tdp_limits(1, (20, 120));
            raw_p.set_tdp_limits(2, (25, 140));
            raw_p.set_tdp(0, 45).unwrap();
            raw_p.set_tdp(1, 65).unwrap();
            raw_p.set_tdp(2, 85).unwrap();
            raw_p.set_perf_profile(2).unwrap();
            let raw_l = Arc::new(MockLightingTransport::new());
            raw_l.set_keyboard_caps(Some(KeyboardCapabilities {
                zones: 1,
                max_brightness: 255,
                max_red: 255,
                max_green: 255,
                max_blue: 255,
                led_ids: vec![0],
            }));
            raw_l.set_lightbar_caps(Some(LightbarCapabilities {
                zones: 4,
                max_brightness: 255,
            }));
            Arc::new(LiveUccdBackend::new(UccdDependencies {
                device_name: "Restart LB Laptop".into(),
                platform: raw_p,
                sysfs: raw_sysfs.clone(),
                lighting_transport: raw_l,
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
                lid_policy: LidPolicyConfig::default(),
            }))
        };

        let b1 = make_backend();
        b1.activate_hardware();
        let lb_cfg = json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 200, "color_mode": [0, 128, 255] }
            }
        });
        assert!(b1.set_lightbar_settings_json(&lb_cfg.to_string()));
        drop(b1);

        // Second session reads persisted `settings.lightbar` and configures lightbar during `activate_hardware()`.
        let b2 = make_backend();
        b2.activate_hardware();
        assert!(b2.was_hardware_activated());
        let restored_lb: serde_json::Value =
            serde_json::from_str(&b2.get_lightbar_settings_json()).unwrap();
        assert_eq!(restored_lb["managed"], true);
        assert_eq!(restored_lb["power_settings"]["ac"]["brightness_val"], 200);
    }

    // Part B: Empty `state_map` fallback (`backend.rs:2551-2555`, `profile_tx.rs:2267, 2865, 2917`),
    // `dc_adapter_changed` fallback (`backend.rs:1432-1436`), and lid-closed resume while `Running`
    // (`backend.rs:3005-3006, 3048-3051`).
    {
        let rig = build_rig(true);
        // Clearing `power_ac` mapping removes the key from `state_map`.
        assert!(rig.backend.set_state_map("power_ac", ""));
        rig.backend.reconcile_power_state(true);
        rig.backend.reconcile_expired_temp_profile_leases();

        // With `temp_profile` active and empty `state_map`, `base_profile_id_for_decision` hits Office fallback.
        assert!(rig.backend.set_temp_profile(PROFILE_ID_QUIET));
        rig.backend.reconcile_temp_profile_leases_on_power_change();
        assert!(rig.backend.set_temp_profile(""));

        // `dc_adapter_changed` when `reconcile_power_state_checked` fails (due to ODM failure)
        // falls back to `apply_charging_settings_for_profile` (`backend.rs:1432-1436`).
        assert!(rig.backend.set_state_map("power_ac", PROFILE_ID_OFFICE));
        let mut odm_prof = default_office_profile();
        odm_prof.id = "dc-fail-odm".into();
        odm_prof.name = "DC Fail ODM".into();
        odm_prof.odm_profile_name = Some("enthusiast".into());
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&odm_prof).unwrap()));
        assert!(rig.backend.set_state_map("power_ac", &odm_prof.id));
        rig.platform
            .fail_set_perf_profile
            .store(true, Ordering::SeqCst);
        rig.backend.handle_wmi_system_event(
            "dc_adapter_changed",
            UwccWmiEvent {
                timestamp_ns: 99,
                code: 0x00AB,
                payload: 0,
            },
            None,
        );
        rig.platform
            .fail_set_perf_profile
            .store(false, Ordering::SeqCst);

        // Lid-closed resume while lifecycle is `Running` (`allows_resume_reconcile() == true`)
        // hits `lightbar_resume_pending` & `keyboard_resume_pending` (`backend.rs:3005-3006, 3048-3051`).
        assert!(rig.backend.on_lid_state_changed(true));
        let ep = rig.backend.begin_sleep_epoch();
        rig.backend.on_system_resume_epoch(ep);
        assert!(rig.backend.on_lid_state_changed(false));
    }

    // Part C: `emergency_ec_handoff()` during `Starting` (before `activate_hardware()`) triggers
    // `run_direct_p0_triad_guarded(false)` with error/panic isolation (`backend.rs:3335-3362, 3395-3396`).
    {
        let rig = build_rig(false);
        rig.platform.p0_pwup_mode.store(1, Ordering::SeqCst); // Io error
        rig.platform.p0_mode_enable_mode.store(2, Ordering::SeqCst); // panic caught
        rig.platform.p0_fans_auto_mode.store(1, Ordering::SeqCst); // Io error
        let handoff_res = rig.backend.emergency_ec_handoff_checked();
        assert!(
            handoff_res.is_err(),
            "emergency_ec_handoff_checked must surface caught P0 triad panic as Err"
        );
        assert!(
            !rig.backend.was_hardware_activated(),
            "emergency_ec_handoff during Starting must not activate hardware"
        );
    }

    // Part D: `delete_custom_profile` where fallback has `odm_profile_name = Some(...)` and
    // EC resets channel 0 TDP while channel 1 fails `write_tdp_verified` (`profile_tx.rs:3422-3447`).
    {
        let rig = build_rig(true);
        let mut fallback = default_office_profile();
        fallback.id = "del-fallback-odm".into();
        fallback.name = "Del Fallback ODM".into();
        fallback.odm_profile_name = Some("enthusiast".into());
        fallback.odm_power_limits.clear();
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&fallback).unwrap()));

        let mut active_del = default_quiet_profile();
        active_del.id = "del-custom-tdp-2".into();
        active_del.name = "Del Custom TDP 2".into();
        active_del.odm_power_limits = vec![30, 50, 70];
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&active_del).unwrap()));
        assert!(rig.backend.set_state_map("power_ac", &fallback.id));
        assert!(rig.backend.set_active_profile(&active_del.id));

        // When fallback applies its ODM profile, simulate EC resetting channel 0 to 55W (different from 30W)
        // and inject a one-shot failure on channel 1 TDP restore.
        let raw_p = Arc::clone(&rig.raw_platform);
        let hook_p = Arc::clone(&rig.platform);
        *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
            let _ = raw_p.set_tdp(0, 55);
            *hook_p.fail_set_tdp_channel.lock().unwrap() = Some(1);
        }));
        assert!(rig.backend.delete_custom_profile(&active_del.id));
        // Channel 0 preserved ODM firmware value 55W (not clobbered with 45W!).
        assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 55);
    }

    // Part E: `apply_profile` (pending_settings_save == None) where terminal journal `finish` fails
    // (`profile_tx.rs:2421-2423, 3635-3643`).
    {
        let rig = build_rig(true);
        let jp = rig.backend.tx_journal().path().to_path_buf();
        *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
            let _ = std::fs::remove_file(&jp);
            let _ = std::fs::create_dir_all(&jp);
        }));
        let mut p = default_quiet_profile();
        p.cpu.max_temp_c = Some(91);
        assert!(!rig
            .backend
            .apply_profile(&serde_json::to_string(&p).unwrap()));
        assert!(rig.backend.facade().is_profile_journal_blocked());
    }
}

// ============================================================================
// 15. UCC-05 & UCC-23 Regressions: Fan/Device Journal Boundary & DurabilityUncertain
// ============================================================================

#[test]
fn ucc_05_and_ucc_23_journal_commit_waits_for_fan_device_and_blocks_confirmed_on_durability_error()
{
    fn latest_resource_state(
        entries: &[(u64, ucc_contracts::JournalEntry)],
        tx_id: u64,
        resource: &str,
    ) -> Option<WriteState> {
        entries
            .iter()
            .rev()
            .find(|(id, entry)| *id == tx_id && entry.resource.0 == resource)
            .map(|(_, entry)| entry.state)
    }

    // Part A (UCC-05): Terminal ConfirmedApplied MUST NOT appear in TxJournal before
    // `apply_fan_and_device_state_locked` completes, while `profile:settings` is already staged.
    {
        let rig = build_rig(true);
        let mut auto_prof = default_office_profile();
        auto_prof.id = "ucc05-auto-fans".into();
        auto_prof.name = "UCC05 Auto Fans".into();
        auto_prof.fan.use_control = false;
        let prof_json = serde_json::to_string(&auto_prof).expect("serialize auto_prof");
        assert!(rig.backend.save_custom_profile(&prof_json));

        #[derive(Clone, Copy)]
        struct MidTxSnapshot {
            tx_id: u64,
            unresolved: bool,
            active: Option<WriteState>,
            settings: Option<WriteState>,
            fan_device: Option<WriteState>,
        }

        let observed_mid_tx = Arc::new(Mutex::new(None::<MidTxSnapshot>));
        let observed_clone = Arc::clone(&observed_mid_tx);
        let journal_clone = Arc::clone(rig.backend.tx_journal());
        *rig.platform
            .on_set_fans_auto
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            let replay = journal_clone
                .replay_and_recover()
                .expect("replay journal mid fan/device stage");
            let tx_id = replay.max_tx_id;
            *observed_clone.lock().unwrap_or_else(|e| e.into_inner()) = Some(MidTxSnapshot {
                tx_id,
                unresolved: replay.unresolved_tx_ids.contains(&tx_id),
                active: latest_resource_state(&replay.valid_entries, tx_id, "profile:active"),
                settings: latest_resource_state(&replay.valid_entries, tx_id, "profile:settings"),
                fan_device: latest_resource_state(
                    &replay.valid_entries,
                    tx_id,
                    "profile:fan_device",
                ),
            });
        }));

        assert!(rig.backend.set_active_profile(&auto_prof.id));

        let mid = observed_mid_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect(
                "on_set_fans_auto hook must have fired during apply_fan_and_device_state_locked",
            );
        assert!(
            mid.unresolved,
            "tx {} must remain unresolved in TxJournal during fan/device stage",
            mid.tx_id
        );
        assert_eq!(
            mid.active,
            Some(WriteState::Dispatched),
            "profile:active must NOT be ConfirmedApplied before fan/device stage finishes"
        );
        assert_eq!(
            mid.settings,
            Some(WriteState::ConfirmedApplied),
            "profile:settings stage should be recorded as ConfirmedApplied after settings save"
        );
        assert_eq!(
            mid.fan_device,
            Some(WriteState::Dispatched),
            "profile:fan_device must NOT be ConfirmedApplied before fan/device stage finishes"
        );

        // After set_active_profile finishes cleanly, all per-resource entries reach ConfirmedApplied.
        let post = rig
            .backend
            .tx_journal()
            .replay_and_recover()
            .expect("replay journal after commit");
        assert!(post.unresolved_tx_ids.is_empty());
        assert_eq!(
            latest_resource_state(&post.valid_entries, mid.tx_id, "profile:active"),
            Some(WriteState::ConfirmedApplied)
        );
        assert_eq!(
            latest_resource_state(&post.valid_entries, mid.tx_id, "profile:settings"),
            Some(WriteState::ConfirmedApplied)
        );
        assert_eq!(
            latest_resource_state(&post.valid_entries, mid.tx_id, "profile:fan_device"),
            Some(WriteState::ConfirmedApplied)
        );
    }

    // Part B (UCC-05): Failed fan/device stage (!device_ok) MUST NOT record clean ConfirmedApplied
    // for profile:active / profile:fan_device; it must record OutcomeUnknown + PartialDegraded.
    {
        let rig = build_rig(true);
        let mut auto_prof = default_office_profile();
        auto_prof.id = "ucc05-auto-fans-fail".into();
        auto_prof.name = "UCC05 Auto Fans Fail".into();
        auto_prof.fan.use_control = false;
        let prof_json = serde_json::to_string(&auto_prof).expect("serialize auto_prof");
        assert!(rig.backend.save_custom_profile(&prof_json));

        rig.platform
            .fail_set_fans_auto
            .store(true, Ordering::SeqCst);
        assert!(rig.backend.set_active_profile(&auto_prof.id));
        rig.platform
            .fail_set_fans_auto
            .store(false, Ordering::SeqCst);

        let snap = rig.backend.facade().state_store().load();
        assert!(snap.applied.mode_reapply_pending);
        assert_eq!(snap.transition_status, TransitionStatus::PartialDegraded);

        let replay = rig
            .backend
            .tx_journal()
            .replay_and_recover()
            .expect("replay journal after fan/device failure");
        let tx_id = replay.max_tx_id;
        assert!(replay.unresolved_tx_ids.contains(&tx_id));
        assert_eq!(
            latest_resource_state(&replay.valid_entries, tx_id, "profile:active"),
            Some(WriteState::OutcomeUnknown)
        );
        assert_eq!(
            latest_resource_state(&replay.valid_entries, tx_id, "profile:fan_device"),
            Some(WriteState::OutcomeUnknown)
        );
    }

    // Part C (UCC-23): DurabilityUncertain classification + post-gate settings persistence failure
    // must never publish ConfirmedApplied in TxJournal and must latch durability_unknown.
    {
        let err = ucc_config::ConfigError::DurabilityUncertain {
            path: PathBuf::from("settings.json"),
            source: std::io::Error::other("dir flush failed"),
        };
        assert!(err.is_durability_uncertain());

        let rig = build_rig(true);
        assert!(rig.backend.set_active_profile(PROFILE_ID_QUIET));

        let bak_path = rig.root.join("settings.json.bak");
        let _ = std::fs::remove_file(&bak_path);
        std::fs::create_dir(&bak_path).expect("create blocking bak dir");

        assert!(!rig.backend.set_active_profile(PROFILE_ID_OFFICE));
        assert!(rig.backend.facade().is_profile_journal_blocked());
        assert!(
            rig.backend
                .facade()
                .state_store()
                .load()
                .applied
                .durability_unknown
        );

        let replay = rig
            .backend
            .tx_journal()
            .replay_and_recover()
            .expect("replay journal after settings durability failure");
        let tx_id = replay.max_tx_id;
        assert!(replay.unresolved_tx_ids.contains(&tx_id));
        assert_ne!(
            latest_resource_state(&replay.valid_entries, tx_id, "profile:active"),
            Some(WriteState::ConfirmedApplied),
            "Durability/post-gate settings failure must never publish ConfirmedApplied"
        );
        assert_eq!(
            latest_resource_state(&replay.valid_entries, tx_id, "profile:active"),
            Some(WriteState::OutcomeUnknown)
        );
        assert_eq!(
            latest_resource_state(&replay.valid_entries, tx_id, "profile:settings"),
            Some(WriteState::OutcomeUnknown)
        );

        let _ = std::fs::remove_dir(&bak_path);
    }

    // Part D (UCC-23 / R4-P2 #4): Exercise the real `Err(err) if err.is_durability_uncertain()`
    // branch in Phase 3 (`PersistOutcome::AppliedButDurabilityUnknown`): must never publish
    // ConfirmedApplied, must NOT roll back already-applied hardware, and must block subsequent
    // profile mutations via `is_profile_journal_blocked()`.
    {
        let rig = build_rig(true);

        let mut prof_a = default_office_profile();
        prof_a.id = "ucc23-tdp-a".into();
        prof_a.name = "UCC23 TDP A".into();
        prof_a.odm_power_limits = vec![30, 50, 70];
        let prof_a_json = serde_json::to_string(&prof_a).expect("serialize prof_a");
        assert!(rig.backend.save_custom_profile(&prof_a_json));

        let mut prof_b = default_office_profile();
        prof_b.id = "ucc23-tdp-b".into();
        prof_b.name = "UCC23 TDP B".into();
        prof_b.odm_power_limits = vec![50, 70, 90];
        let prof_b_json = serde_json::to_string(&prof_b).expect("serialize prof_b");
        assert!(rig.backend.save_custom_profile(&prof_b_json));

        assert!(rig.backend.set_active_profile(&prof_a.id));
        assert_eq!(rig.platform.read_tdp(0).ok(), Some(30));

        // Inject a post-rename `ConfigError::DurabilityUncertain` from `save_with_gate`.
        rig.backend
            .inject_next_settings_durability_uncertain_for_test();
        assert!(!rig.backend.set_active_profile(&prof_b.id));

        // Hardware applied in Phase 2 MUST NOT be rolled back when durability is uncertain.
        assert_eq!(
            rig.platform.read_tdp(0).ok(),
            Some(50),
            "DurabilityUncertain after atomic replace must NOT roll back already-applied hardware"
        );
        assert_eq!(rig.platform.read_tdp(1).ok(), Some(70));
        assert_eq!(rig.platform.read_tdp(2).ok(), Some(90));

        // Durability-unknown fence must be latched and block subsequent mutations.
        assert!(rig.backend.facade().is_profile_journal_blocked());
        assert!(
            rig.backend
                .facade()
                .state_store()
                .load()
                .applied
                .durability_unknown
        );

        let replay = rig
            .backend
            .tx_journal()
            .replay_and_recover()
            .expect("replay journal after DurabilityUncertain");
        let tx_id = replay.max_tx_id;
        assert!(replay.unresolved_tx_ids.contains(&tx_id));
        for res in ["profile:active", "profile:settings", "profile:fan_device"] {
            let state = latest_resource_state(&replay.valid_entries, tx_id, res);
            assert_ne!(
                state,
                Some(WriteState::ConfirmedApplied),
                "DurabilityUncertain must never publish ConfirmedApplied for {res}"
            );
            assert_eq!(state, Some(WriteState::OutcomeUnknown));
        }

        // Follow-up mutations must remain blocked and must not modify hardware.
        assert!(
            !rig.backend.set_active_profile(&prof_a.id),
            "subsequent mutations must be blocked while is_profile_journal_blocked() is true"
        );
        assert_eq!(rig.platform.read_tdp(0).ok(), Some(50));
    }
}

#[test]
fn unsupported_tdp_write_does_not_attempt_zero_watt_rollback_or_latch_tx_journal() {
    let rig = build_rig(true);
    // Simulate firmware unapplied baseline returning 0W while legacy uwcc_rs rejects TDP writes
    // fail-closed with PlatformError::Unsupported before issuing any hardware mutation.
    rig.platform
        .tdp_readback_override
        .lock()
        .unwrap()
        .insert(0, 0);
    rig.platform
        .fail_set_tdp_unsupported
        .store(true, Ordering::SeqCst);

    let mut prof = default_office_profile();
    prof.id = "legacy-uwcc-tdp".into();
    prof.name = "Legacy UWCC TDP".into();
    prof.odm_profile_name = None;
    prof.odm_power_limits = vec![45];
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    // Apply fails because set_tdp(0, 45) returns Unsupported, but since no hardware channel was
    // written, rollback MUST NOT try to write 0W and MUST NOT leave unresolved TxJournal entries.
    assert!(!rig.backend.set_active_profile(&prof.id));

    let replay = rig
        .backend
        .tx_journal()
        .replay_and_recover()
        .expect("replay tx journal after Unsupported set_tdp");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "Unsupported set_tdp must not leave unresolved TxJournal entries: {:?}",
        replay.unresolved_tx_ids
    );
    assert!(
        !rig.backend.facade().is_profile_journal_blocked(),
        "Unsupported set_tdp must not latch profile journal into fail-closed"
    );
}
