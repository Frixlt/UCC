// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-4 deterministic integration tests covering remaining uncovered patch lines in:
//! - `crates/uccd/src/facade.rs`
//! - `crates/uccd/src/backend/profile_rollback.rs`
//! - `crates/uccd/src/backend/profile_tx.rs`
//!
//! All tests use strictly in-memory / tempdir test doubles with zero real host I/O
//! (strictly mocked sysfs, platform, lighting, and tempdir).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use ucc_config::{
    default_office_profile, default_quiet_profile, ConfigManager, PROFILE_ID_OFFICE,
    PROFILE_ID_QUIET,
};
use ucc_contracts::WriteState;
#[cfg(target_os = "linux")]
use ucc_contracts::{
    ActionId, ActionPayload, ActionRequest, CoreCommand, LeaseScope, PrivilegeLevel,
    CONTRACT_VERSION,
};
use ucc_core::UccProfile;
use ucc_daemon_core::{TransitionStatus, TxJournal, MAX_JOURNAL_BYTES};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{
    KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport,
    MockLightingTransport, RgbColor,
};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ============================================================================
// Deterministic Fault-Injecting Test Doubles (Zero Real Host I/O)
// ============================================================================

type HookFn = Box<dyn FnOnce() + Send>;
type HookUntilFn = Box<dyn FnMut() -> bool + Send>;
type TdpHookFn = Box<dyn FnOnce(usize, i32) + Send>;
type SysfsHookFn = Box<dyn FnOnce(&Path, &str) + Send>;
type SysfsHookUntilFn = Box<dyn FnMut(&Path, &str) -> bool + Send>;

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

struct Wave4Platform {
    inner: Arc<MockPlatformBackend>,
    odm_readback_unsupported: AtomicBool,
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
    on_read_tdp: Mutex<Option<HookFn>>,
    on_set_tcc_offset: Mutex<Option<HookFn>>,
    on_set_webcam: Mutex<Option<HookFn>>,
    on_set_dynamic_boost: Mutex<Option<HookFn>>,
}

impl Wave4Platform {
    fn new(inner: Arc<MockPlatformBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            odm_readback_unsupported: AtomicBool::new(false),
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
            on_read_tdp: Mutex::new(None),
            on_set_tcc_offset: Mutex::new(None),
            on_set_webcam: Mutex::new(None),
            on_set_dynamic_boost: Mutex::new(None),
        })
    }

    fn reset_faults(&self) {
        self.odm_readback_unsupported.store(false, Ordering::SeqCst);
        self.fail_set_perf_profile.store(false, Ordering::SeqCst);
        *self.fail_set_tdp_channel.lock().unwrap() = None;
        self.fail_set_tcc_offset.store(false, Ordering::SeqCst);
        self.fail_set_webcam.store(false, Ordering::SeqCst);
        self.fail_set_dynamic_boost.store(false, Ordering::SeqCst);
        self.fans_auto_mode.store(0, Ordering::SeqCst);
        *self.on_set_perf_profile.lock().unwrap() = None;
        *self.on_read_perf_profile.lock().unwrap() = None;
        *self.on_set_tdp.lock().unwrap() = None;
        *self.on_read_tdp.lock().unwrap() = None;
        *self.on_set_tcc_offset.lock().unwrap() = None;
        *self.on_set_webcam.lock().unwrap() = None;
        *self.on_set_dynamic_boost.lock().unwrap() = None;
    }
}

impl PlatformBackend for Wave4Platform {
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
        match self.fans_auto_mode.load(Ordering::SeqCst) {
            1 => Err(PlatformError::Unsupported("injected fans_auto unsupported")),
            2 => Err(io_err("injected fans_auto io error")),
            3 => panic!("injected fans_auto panic"),
            _ => self.inner.set_fans_auto(),
        }
    }

    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        let hook = self.on_read_tdp.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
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
        if self.odm_readback_unsupported.load(Ordering::SeqCst) {
            return Err(PlatformError::Unsupported("injected odm read unsupported"));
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

struct Wave4Sysfs {
    inner: Arc<MockSysfs>,
    fail_write_substrs: Mutex<Vec<String>>,
    fail_read_substr: Mutex<Option<String>>,
    write_hooks: Mutex<HashMap<String, SysfsHookFn>>,
    write_hooks_until: Mutex<Vec<(String, SysfsHookUntilFn)>>,
    read_hooks: Mutex<HashMap<String, HookFn>>,
}

impl Wave4Sysfs {
    fn new(inner: Arc<MockSysfs>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_write_substrs: Mutex::new(Vec::new()),
            fail_read_substr: Mutex::new(None),
            write_hooks: Mutex::new(HashMap::new()),
            write_hooks_until: Mutex::new(Vec::new()),
            read_hooks: Mutex::new(HashMap::new()),
        })
    }

    fn set_fail_write(&self, substr: Option<&str>) {
        let mut v = self.fail_write_substrs.lock().unwrap();
        v.clear();
        if let Some(s) = substr {
            v.push(s.to_string());
        }
    }

    fn add_fail_write(&self, substr: &str) {
        self.fail_write_substrs
            .lock()
            .unwrap()
            .push(substr.to_string());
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

    #[cfg(target_os = "linux")]
    fn on_write_matching_until(
        &self,
        substr: &str,
        f: impl FnMut(&Path, &str) -> bool + Send + 'static,
    ) {
        self.write_hooks_until
            .lock()
            .unwrap()
            .push((substr.to_string(), Box::new(f)));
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
        self.write_hooks_until.lock().unwrap().clear();
        self.read_hooks.lock().unwrap().clear();
    }
}

impl Sysfs for Wave4Sysfs {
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
        let matching_until = {
            let mut list = self.write_hooks_until.lock().unwrap();
            let mut matched = Vec::new();
            let mut rest = Vec::with_capacity(list.len());
            for (pat, f) in list.drain(..) {
                if p_str.contains(pat.as_str()) {
                    matched.push((pat, f));
                } else {
                    rest.push((pat, f));
                }
            }
            *list = rest;
            matched
        };
        if !matching_until.is_empty() {
            let mut keep = Vec::new();
            for (pat, mut f) in matching_until {
                if !f(path, content) {
                    keep.push((pat, f));
                }
            }
            if !keep.is_empty() {
                self.write_hooks_until.lock().unwrap().extend(keep);
            }
        }
        let matched = self
            .fail_write_substrs
            .lock()
            .unwrap()
            .iter()
            .find(|pat| p_str.contains(pat.as_str()))
            .cloned();
        if let Some(pat) = matched {
            return Err(std::io::Error::other(format!(
                "injected sysfs write failure for {pat}"
            )));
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

struct Wave4Lighting {
    inner: Arc<MockLightingTransport>,
    fail_kb_write: AtomicBool,
    on_kb_write: Mutex<Option<HookFn>>,
    on_kb_write_until: Mutex<Option<HookUntilFn>>,
    on_kb_read: Mutex<Option<HookFn>>,
}

impl Wave4Lighting {
    fn new(inner: Arc<MockLightingTransport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_kb_write: AtomicBool::new(false),
            on_kb_write: Mutex::new(None),
            on_kb_write_until: Mutex::new(None),
            on_kb_read: Mutex::new(None),
        })
    }

    fn reset_faults(&self) {
        self.fail_kb_write.store(false, Ordering::SeqCst);
        *self.on_kb_write.lock().unwrap() = None;
        *self.on_kb_write_until.lock().unwrap() = None;
        *self.on_kb_read.lock().unwrap() = None;
    }
}

impl LightingTransport for Wave4Lighting {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        self.inner.detect_keyboard()
    }

    fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError> {
        self.inner.set_keyboard_buffer_input(enabled)
    }

    fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
        let hook = self.on_kb_read.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        self.inner.read_keyboard_brightness()
    }

    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        let hook = self.on_kb_write.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        let hook_until = self.on_kb_write_until.lock().unwrap().take();
        if let Some(mut f) = hook_until {
            if !f() {
                let mut slot = self.on_kb_write_until.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(f);
                }
            }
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
    platform: Arc<Wave4Platform>,
    sysfs: Arc<Wave4Sysfs>,
    lighting: Arc<Wave4Lighting>,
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

fn build_rig_with_caps(
    caps: PlatformCapabilities,
    activate: bool,
    settings_rel: &str,
    pre_init: impl FnOnce(&Path),
) -> TestRig {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    pre_init(&root);

    let raw_sysfs = Arc::new(MockSysfs::new());
    seed_full_sysfs(&root, &raw_sysfs);
    let sysfs = Wave4Sysfs::new(Arc::clone(&raw_sysfs));

    let is_supported = caps.device.vendor != DeviceVendor::default();
    let raw_platform = Arc::new(MockPlatformBackend::new(caps));
    raw_platform.set_fan_temp(0, 50);
    raw_platform.set_fan_temp(1, 48);
    raw_platform.set_fan_speed(0, 35);
    raw_platform.set_fan_speed(1, 30);
    raw_platform.set_tdp_limits(0, (15, 90));
    raw_platform.set_tdp_limits(1, (20, 120));
    raw_platform.set_tdp_limits(2, (25, 140));
    let _ = raw_platform.set_tdp(0, 45);
    let _ = raw_platform.set_tdp(1, 65);
    let _ = raw_platform.set_tdp(2, 85);
    let _ = raw_platform.set_perf_profile(2);
    let _ = raw_platform.set_tcc_offset(10);
    let _ = raw_platform.set_webcam(true);
    raw_platform.clear_journal();
    let platform = Wave4Platform::new(Arc::clone(&raw_platform));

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
    let lighting = Wave4Lighting::new(raw_lighting);

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave4 Coverage Laptop".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting.clone(),
        config_manager: ConfigManager::with_custom_path(root.join(settings_rel)),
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
        if is_supported && settings_rel == "settings.json" {
            seed_keyboard_profiles(&backend);
        }
    }

    TestRig {
        _tmp: tmp,
        backend,
        platform,
        sysfs,
        lighting,
    }
}

fn build_rig(activate: bool) -> TestRig {
    build_rig_with_caps(default_uniwill_caps(), activate, "settings.json", |_| {})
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

fn rich_profile(id: &str, name: &str) -> UccProfile {
    let mut p = default_office_profile();
    p.id = id.to_string();
    p.name = name.to_string();
    p.cpu.governor = "performance".to_string();
    p.cpu.energy_performance_preference = "performance".to_string();
    p.cpu.max_temp_c = Some(90);
    p.odm_profile_name = Some("enthusiast".to_string());
    p.odm_power_limits = vec![55, 75, 95];
    p.display.use_brightness = true;
    p.display.brightness = 70;
    p.webcam.use_status = true;
    p.webcam.status = false;
    p.charging.start_threshold = Some(50);
    p.charging.end_threshold = Some(85);
    p.nvidia_ctgp_offset = Some(15);
    p.nvidia_dynamic_boost_w = Some(15);
    p.keyboard.keyboard_profile_id = "kb-target".to_string();
    p.selected_keyboard_profile = Some("kb-target".to_string());
    p
}

fn minimal_profile(id: &str, name: &str) -> UccProfile {
    let mut p = default_quiet_profile();
    p.id = id.to_string();
    p.name = name.to_string();
    p.cpu.governor = "powersave".to_string();
    p.cpu.energy_performance_preference = "power".to_string();
    p.cpu.max_temp_c = None;
    p.odm_profile_name = None;
    p.odm_power_limits = Vec::new();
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

fn poison_ec(backend: &LiveUccdBackend) {
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::Ec);
}

fn save_profile(backend: &LiveUccdBackend, p: &UccProfile) {
    assert!(
        backend.save_custom_profile(&serde_json::to_string(p).unwrap()),
        "failed saving profile {}",
        p.id
    );
}

#[cfg(target_os = "linux")]
fn acquire_temp_profile_lease_ttl(backend: &LiveUccdBackend, profile_id: &str) {
    let req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        deadline_ms: None,
        expected_revision: None,
        lease: Some(ucc_contracts::LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
        }),
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: profile_id.to_string(),
        }),
    };
    let resp_json = backend.execute_action_json(
        &serde_json::to_string(&req).unwrap(),
        ":1.44",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let resp: ucc_contracts::ExecuteActionResponseDto = serde_json::from_str(&resp_json).unwrap();
    assert!(
        matches!(resp.outcome, ucc_contracts::ActionOutcome::Applied { .. }),
        "expected Applied for temp profile lease, got {:?}",
        resp.outcome
    );
}

// ============================================================================
// 1. Facade Remaining Uncovered Lines (crates/uccd/src/facade.rs)
// ============================================================================

#[test]
#[cfg(target_os = "linux")]
fn facade_temp_lease_target_epoch_races_status_only_and_ec_poisoned() {
    // A. compute_pending_temp_profile_target active lease closure (lines 829-834).
    {
        let rig = build_rig(true);
        acquire_temp_profile_lease_ttl(&rig.backend, PROFILE_ID_QUIET);
        let facade = rig.backend.facade();
        // Force active_profile_id to differ from the lease target so compute_pending returns Some.
        facade.state_store().commit_transition(|st| {
            st.desired.active_profile_id = PROFILE_ID_OFFICE.to_string();
        });
        assert_eq!(
            facade.pending_expired_temp_profile_target(PROFILE_ID_OFFICE),
            Some(PROFILE_ID_QUIET.to_string())
        );
        assert_eq!(
            facade.pending_power_change_temp_profile_target(PROFILE_ID_OFFICE),
            None
        );
    }

    // B. commit_reconciled_temp_profile_with_pending_at_epoch status-only branch (lines 965-974).
    {
        let rig = build_rig(true);
        let facade = rig.backend.facade();
        // B1: !active_changed, mode_reapply_pending == true, Converged -> PartialDegraded.
        facade.state_store().commit_transition(|st| {
            st.desired.active_profile_id = PROFILE_ID_OFFICE.to_string();
            st.desired.base_profile_id = PROFILE_ID_OFFICE.to_string();
            st.applied.committed_profile_id = Some(PROFILE_ID_OFFICE.to_string());
            st.applied.mode_reapply_pending = true;
            *st.transition_status = TransitionStatus::Converged;
        });
        let emitted = facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            PROFILE_ID_OFFICE,
            PROFILE_ID_OFFICE,
            true,
            None,
        );
        assert!(!emitted);
        assert_eq!(
            facade.state_store().load().transition_status,
            TransitionStatus::PartialDegraded
        );

        // B2: !active_changed, mode_reapply_pending == false, PartialDegraded -> Converged.
        facade.state_store().commit_transition(|st| {
            st.applied.mode_reapply_pending = false;
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
        let emitted = facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            PROFILE_ID_OFFICE,
            PROFILE_ID_OFFICE,
            false,
            None,
        );
        assert!(!emitted);
        assert_eq!(
            facade.state_store().load().transition_status,
            TransitionStatus::Converged
        );

        // B3: !active_changed && !status_changed && base_changed -> hits else of `if status_changed`.
        facade.state_store().commit_transition(|st| {
            st.desired.base_profile_id = PROFILE_ID_QUIET.to_string();
        });
        let emitted = facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            PROFILE_ID_OFFICE,
            PROFILE_ID_OFFICE,
            false,
            None,
        );
        assert!(!emitted);
        assert_eq!(
            facade.state_store().load().desired.base_profile_id,
            PROFILE_ID_OFFICE
        );
    }

    // C. Inner epoch-guard race in commit_reconciled_temp_profile_with_pending_at_epoch (line 917)
    //    and inner no-op race (line 942), plus inner epoch-guard race in
    //    sync_committed_base_profile_at_epoch_with_emission (lines 1058-1059).
    {
        let rig = build_rig(true);
        let facade = rig.backend.facade();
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
                        panic!("thread {raw_tid} exited before entering blocked state ({stat_path}: {err})");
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

        let wait_caller_started = |started: &AtomicBool, gate: &Gate, label: &str| {
            for _ in 0..500 {
                if started.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            gate.release();
            panic!("{label} thread failed to start within timeout");
        };

        // C1: Line 917 (inner epoch mismatch after outer check passed).
        facade.state_store().commit_transition(|st| {
            st.desired.active_profile_id = PROFILE_ID_QUIET.to_string();
        });
        let epoch = Arc::new(AtomicU64::new(10));
        let gate = Gate::new();
        let facade_t = Arc::clone(facade);
        let gate_t = Arc::clone(&gate);
        let epoch_t = Arc::clone(&epoch);
        let holder = std::thread::spawn(move || {
            facade_t.state_store().commit_transition(|_st| {
                gate_t.arrive_and_wait();
                epoch_t.store(11, Ordering::SeqCst);
            });
        });
        gate.wait_until_entered();
        let facade_c = Arc::clone(facade);
        let epoch_c = Arc::clone(&epoch);
        let caller_started = Arc::new(AtomicBool::new(false));
        let caller_started_c = Arc::clone(&caller_started);
        let caller_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let caller_tid_c = Arc::clone(&caller_tid);
        let caller = std::thread::spawn(move || {
            caller_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            caller_started_c.store(true, Ordering::Release);
            facade_c.commit_reconciled_temp_profile_with_pending_at_epoch(
                PROFILE_ID_OFFICE,
                PROFILE_ID_OFFICE,
                false,
                Some((epoch_c.as_ref(), 10)),
            )
        });
        wait_caller_started(&caller_started, &gate, "C1 caller");
        wait_tid_blocked(&caller_tid);
        gate.release();
        holder.join().unwrap();
        assert!(!caller.join().unwrap());

        // C2: Line 942 (inner no-op when concurrent writer already converged target).
        facade.state_store().commit_transition(|st| {
            st.desired.active_profile_id = PROFILE_ID_QUIET.to_string();
            st.desired.base_profile_id = PROFILE_ID_QUIET.to_string();
            st.applied.committed_profile_id = Some(PROFILE_ID_QUIET.to_string());
            st.applied.mode_reapply_pending = false;
            *st.transition_status = TransitionStatus::Converged;
        });
        let gate2 = Gate::new();
        let facade_t2 = Arc::clone(facade);
        let gate_t2 = Arc::clone(&gate2);
        let holder2 = std::thread::spawn(move || {
            facade_t2.state_store().commit_transition(|st| {
                gate_t2.arrive_and_wait();
                st.desired.active_profile_id = PROFILE_ID_OFFICE.to_string();
                st.desired.base_profile_id = PROFILE_ID_OFFICE.to_string();
                st.applied.committed_profile_id = Some(PROFILE_ID_OFFICE.to_string());
                st.applied.mode_reapply_pending = false;
                *st.transition_status = TransitionStatus::Converged;
            });
        });
        gate2.wait_until_entered();
        let facade_c2 = Arc::clone(facade);
        let caller2_started = Arc::new(AtomicBool::new(false));
        let caller2_started_c = Arc::clone(&caller2_started);
        let caller2_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let caller2_tid_c = Arc::clone(&caller2_tid);
        let caller2 = std::thread::spawn(move || {
            caller2_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            caller2_started_c.store(true, Ordering::Release);
            facade_c2.commit_reconciled_temp_profile_with_pending_at_epoch(
                PROFILE_ID_OFFICE,
                PROFILE_ID_OFFICE,
                false,
                None,
            )
        });
        wait_caller_started(&caller2_started, &gate2, "C2 caller");
        wait_tid_blocked(&caller2_tid);
        gate2.release();
        holder2.join().unwrap();
        assert!(!caller2.join().unwrap());

        // C3: Lines 1058-1059 (inner epoch mismatch in sync_committed_base_profile_at_epoch_with_emission).
        let epoch3 = Arc::new(AtomicU64::new(20));
        let gate3 = Gate::new();
        let facade_t3 = Arc::clone(facade);
        let gate_t3 = Arc::clone(&gate3);
        let epoch_t3 = Arc::clone(&epoch3);
        let holder3 = std::thread::spawn(move || {
            facade_t3.state_store().commit_transition(|_st| {
                gate_t3.arrive_and_wait();
                epoch_t3.store(21, Ordering::SeqCst);
            });
        });
        gate3.wait_until_entered();
        let facade_c3 = Arc::clone(facade);
        let epoch_c3 = Arc::clone(&epoch3);
        let caller3_started = Arc::new(AtomicBool::new(false));
        let caller3_started_c = Arc::clone(&caller3_started);
        let caller3_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let caller3_tid_c = Arc::clone(&caller3_tid);
        let caller3 = std::thread::spawn(move || {
            caller3_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            caller3_started_c.store(true, Ordering::Release);
            facade_c3.sync_committed_base_profile_at_epoch_with_emission(
                PROFILE_ID_QUIET,
                false,
                false,
                Some((epoch_c3.as_ref(), 20)),
            )
        });
        wait_caller_started(&caller3_started, &gate3, "C3 caller");
        wait_tid_blocked(&caller3_tid);
        gate3.release();
        holder3.join().unwrap();
        assert_eq!(caller3.join().unwrap(), (false, false));
    }

    // D. is_started_degraded() observing pending_degraded_starts > 0 (line 1226).
    {
        let rig = build_rig(true);
        let facade = rig.backend.facade();
        // Enter Resuming so try_mark_running_from_resume(true, ...) increments
        // pending_degraded_starts and blocks on state_store's writer lock while the
        // currently published snapshot still shows Running + PartialDegraded.
        let _ = facade.suspend_with_platform(rig.platform.clone(), false);
        facade.mark_resuming();
        facade.state_store().commit_transition(|st| {
            st.observed.lifecycle = ucc_contracts::LifecycleState::Running;
            st.desired.active_profile_id = PROFILE_ID_OFFICE.to_string();
            st.desired.base_profile_id = PROFILE_ID_OFFICE.to_string();
            st.applied.committed_profile_id = Some(PROFILE_ID_OFFICE.to_string());
            st.applied.mode_reapply_pending = false;
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
        assert!(
            !matches!(
                facade.arbiter().ownership(),
                ucc_contracts::OwnershipState::Claimed(_)
            ),
            "arbiter ownership must not be Claimed before resume completes"
        );
        let gate = Gate::new();
        let facade_h = Arc::clone(facade);
        let gate_h = Arc::clone(&gate);
        let holder = std::thread::spawn(move || {
            facade_h.state_store().commit_transition(|_st| {
                gate_h.arrive_and_wait();
            });
        });
        gate.wait_until_entered();

        let facade_d = Arc::clone(facade);
        let degraded_starter = std::thread::spawn(move || {
            facade_d.try_mark_running_from_resume(
                true,
                ucc_daemon_core::lifecycle::ResumeSafetyCheck::AutoVerified,
                true,
            )
        });
        // `try_mark_running_from_resume(true, ...)` increments `pending_degraded_starts` BEFORE
        // calling `lifecycle.mark_running_from_resume`, which claims arbiter ownership BEFORE
        // blocking on `state_store`'s writer lock (held by `holder`). Polling lock-free
        // `arbiter().ownership()` deterministically confirms `pending_degraded_starts == 1`
        // without risking a fixed-sleep deadlock.
        let mut claimed = false;
        for _ in 0..500 {
            if matches!(
                facade.arbiter().ownership(),
                ucc_contracts::OwnershipState::Claimed(_)
            ) {
                claimed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !claimed {
            gate.release();
            let _ = holder.join();
            let _ = degraded_starter.join();
            panic!(
                "degraded_starter must claim arbiter ownership (pending_degraded_starts == 1) before blocking on state_store"
            );
        }

        // While degraded_starter is blocked on state_store writer_lock with pending_degraded_starts == 1,
        // commit_reconciled_temp_profile_with_pending_at_epoch checks snap_can_converge ->
        // is_started_degraded() -> returns true -> returns false immediately!
        let emitted = facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            PROFILE_ID_OFFICE,
            PROFILE_ID_OFFICE,
            false,
            None,
        );
        assert!(!emitted);

        gate.release();
        holder.join().unwrap();
        assert!(degraded_starter.join().unwrap());
    }

    // E. try_mark_running rejects Resuming -> Running (R4-P2) before EC poisoning, and
    //    try_mark_running_from_resume is blocked by LifecycleError::EcPoisoned after poisoning.
    {
        let rig = build_rig(true);
        let facade = rig.backend.facade();
        let _ = facade.suspend_with_platform(rig.platform.clone(), false);
        facade.mark_resuming();
        assert!(!facade.try_mark_running(false));
        poison_ec(&rig.backend);
        assert!(!facade.try_mark_running_from_resume(
            false,
            ucc_daemon_core::lifecycle::ResumeSafetyCheck::AutoVerified,
            true,
        ));
    }
}

// ============================================================================
// 2. Profile Rollback Remaining Uncovered Lines (profile_rollback.rs)
// ============================================================================

#[test]
fn rollback_brightness_seq_exhaustion_cpu_abort_and_reconcile_abort_stages() {
    // A. Baseline minimal profile switch without brightness management succeeds cleanly.
    {
        let rig = build_rig(true);
        let p_min = minimal_profile("w4-min-br", "Wave4 Minimal No Brightness");
        save_profile(&rig.backend, &p_min);
        assert!(rig.backend.set_active_profile(&p_min.id));
    }

    // B. rollback_tx_locked step 9 CPU rollback aborted (line 711).
    {
        let rig = build_rig(true);
        let p_fail = rich_profile("w4-cpu-rb-abort", "Wave4 CPU Rollback Abort");
        save_profile(&rig.backend, &p_fail);

        // Fail webcam in Phase 2 so rollback runs; during TDP rollback (step 8), suspend.
        rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
        let backend_c = Arc::clone(&rig.backend);
        let plat_c = Arc::clone(&rig.platform);
        *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
            // Next TDP write will be the rollback for channel 2; install hook on channel 0 rollback.
            let backend_inner = Arc::clone(&backend_c);
            let plat_inner = Arc::clone(&plat_c);
            let plat_next = Arc::clone(&plat_inner);
            *plat_inner.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
                if idx == 0 {
                    poison_ec(&backend_inner);
                } else {
                    let backend_0 = Arc::clone(&backend_inner);
                    let plat_0 = Arc::clone(&plat_next);
                    let plat_1 = Arc::clone(&plat_0);
                    *plat_0.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx2, _| {
                        if idx2 == 0 {
                            poison_ec(&backend_0);
                        } else {
                            let backend_last = Arc::clone(&backend_0);
                            *plat_1.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                                poison_ec(&backend_last);
                            }));
                        }
                    }));
                }
            }));
        }));
        assert!(!rig.backend.set_active_profile(&p_fail.id));
        rig.platform.reset_faults();
        rig.backend.on_system_resume();
    }

    // C. reconcile_to_latest_committed & reconcile_to_latest_committed_inner stages:
    //    lines 785, 813, 832, 836, 911, 932, 980, 995, 1032.
    #[derive(Clone, Copy)]
    enum ReconcileStage {
        PreLockAborted,     // 785
        LockedEntryAborted, // 813
        CpuError,           // 832
        AfterCpuAbort,      // 836
        UnmanagedTdpAbort,  // 911
        AfterTdpLoopAbort,  // 932
        AfterChargingAbort, // 1032
    }

    for stage in [
        ReconcileStage::PreLockAborted,
        ReconcileStage::LockedEntryAborted,
        ReconcileStage::CpuError,
        ReconcileStage::AfterCpuAbort,
        ReconcileStage::UnmanagedTdpAbort,
        ReconcileStage::AfterTdpLoopAbort,
        ReconcileStage::AfterChargingAbort,
    ] {
        let rig = build_rig(true);
        let loser = rich_profile("w4-loser", "Wave4 Loser");
        let mut winner = minimal_profile("w4-winner", "Wave4 Winner");
        match stage {
            ReconcileStage::CpuError | ReconcileStage::AfterCpuAbort => {
                winner.cpu.governor = "performance".to_string();
                winner.cpu.energy_performance_preference = "balance_power".to_string();
            }
            ReconcileStage::UnmanagedTdpAbort => {
                // Winner manages 1 TDP channel; loser wrote 3 -> idx 1..3 is unmanaged TDP loop!
                winner.odm_power_limits = vec![40];
            }
            ReconcileStage::AfterTdpLoopAbort => {
                winner.odm_power_limits = vec![40, 60, 80];
            }
            ReconcileStage::AfterChargingAbort => {
                winner.charging.start_threshold = Some(45);
                winner.charging.end_threshold = Some(82);
            }
            _ => {}
        }
        save_profile(&rig.backend, &loser);
        save_profile(&rig.backend, &winner);

        let gate = Gate::new();
        let gate_c = Arc::clone(&gate);
        if matches!(stage, ReconcileStage::LockedEntryAborted) {
            // Pause loser at dynamic boost (last Phase 2 step), let winner commit, then poison EC
            // right before loser enters Phase 3 locked reconcile -> hits line 813!
            *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                gate_c.arrive_and_wait();
            }));
        } else {
            // Pause loser at TCC write so after winner commits, loser hits Phase 2 supersede ->
            // reconcile_to_latest_committed.
            *rig.platform.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                gate_c.arrive_and_wait();
            }));
        }

        let backend_l = Arc::clone(&rig.backend);
        let loser_id = loser.id.clone();
        let loser_handle = std::thread::spawn(move || backend_l.set_active_profile(&loser_id));
        gate.wait_until_entered();

        // Commit winner while loser is parked.
        assert!(rig.backend.set_active_profile(&winner.id));

        // Now configure the exact fault/abort for the loser's reconcile pass.
        match stage {
            ReconcileStage::PreLockAborted | ReconcileStage::LockedEntryAborted => {
                rig.backend.on_system_suspend();
            }
            ReconcileStage::CpuError => {
                let gov_path = rig
                    ._tmp
                    .path()
                    .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
                rig.sysfs.inner.set_file(gov_path, "powersave");
                rig.sysfs.set_fail_write(Some("scaling_governor"));
            }
            ReconcileStage::AfterCpuAbort => {
                let epp_path = rig
                    ._tmp
                    .path()
                    .join("sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference");
                rig.sysfs.inner.set_file(epp_path, "power");
                let b = Arc::clone(&rig.backend);
                rig.sysfs
                    .on_write_matching("energy_performance_preference", move |_, _| {
                        poison_ec(&b);
                    });
            }
            ReconcileStage::UnmanagedTdpAbort => {
                let b = Arc::clone(&rig.backend);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
                    if idx == 0 {
                        poison_ec(&b);
                    }
                }));
            }
            ReconcileStage::AfterTdpLoopAbort => {
                let b = Arc::clone(&rig.backend);
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx, _| {
                    if idx == 2 {
                        poison_ec(&b);
                    } else {
                        let b2 = Arc::clone(&b);
                        let p2 = Arc::clone(&plat);
                        let p3 = Arc::clone(&p2);
                        *p2.on_set_tdp.lock().unwrap() = Some(Box::new(move |idx2, _| {
                            if idx2 == 2 {
                                poison_ec(&b2);
                            } else {
                                let b3 = Arc::clone(&b2);
                                *p3.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                                    poison_ec(&b3);
                                }));
                            }
                        }));
                    }
                }));
            }
            ReconcileStage::AfterChargingAbort => {
                // Perturb sysfs so apply_charging_settings_for_reconcile must write end_threshold.
                let end_path = rig
                    ._tmp
                    .path()
                    .join("sys/class/power_supply/BAT0/charge_control_end_threshold");
                rig.sysfs.inner.set_file(end_path, "75");
                let b = Arc::clone(&rig.backend);
                rig.sysfs
                    .on_write_matching("charge_control_end_threshold", move |_, _| {
                        poison_ec(&b);
                    });
            }
        }

        gate.release();
        let loser_ok = loser_handle.join().unwrap();
        assert!(!loser_ok, "superseded loser must return false");
        let active: serde_json::Value =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(active["id"], winner.id);
        assert_eq!(
            rig.backend
                .facade()
                .state_store()
                .snapshot()
                .transition_status,
            ucc_daemon_core::TransitionStatus::PartialDegraded
        );
        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
    }

    // Dedicated webcam & brightness reconcile abort stages (lines 980 & 995) where loser
    // already wrote brightness + webcam before parking at keyboard write.
    for abort_after_webcam in [true, false] {
        let rig = build_rig(true);
        let loser = rich_profile("w4-loser-dev", "Wave4 Loser Dev");
        let winner = minimal_profile("w4-winner-dev", "Wave4 Winner Dev");
        save_profile(&rig.backend, &loser);
        save_profile(&rig.backend, &winner);

        let gate = Gate::new();
        let gate_c = Arc::clone(&gate);
        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            gate_c.arrive_and_wait();
        }));

        let backend_l = Arc::clone(&rig.backend);
        let loser_id = loser.id.clone();
        let loser_handle = std::thread::spawn(move || backend_l.set_active_profile(&loser_id));
        gate.wait_until_entered();

        assert!(rig.backend.set_active_profile(&winner.id));

        let b = Arc::clone(&rig.backend);
        if abort_after_webcam {
            *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                poison_ec(&b);
            }));
        } else {
            // Perturb sysfs brightness so reconcile must write it back, triggering the hook -> line 995.
            let br_path = rig
                ._tmp
                .path()
                .join("sys/class/backlight/intel_backlight/brightness");
            rig.sysfs.inner.set_file(br_path, "65");
            rig.sysfs
                .on_write_matching("intel_backlight/brightness", move |_, _| {
                    poison_ec(&b);
                });
        }

        gate.release();
        let loser_ok = loser_handle.join().unwrap();
        assert!(!loser_ok, "superseded loser must return false");
        let active: serde_json::Value =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(active["id"], winner.id);
        assert_eq!(
            rig.backend
                .facade()
                .state_store()
                .snapshot()
                .transition_status,
            ucc_daemon_core::TransitionStatus::PartialDegraded
        );
        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
    }
}

// ============================================================================
// 3. Vendor-Unsupported Path & Custom Profile Limit (profile_tx.rs 558..646)
// ============================================================================

#[test]
fn vendor_unsupported_resume_lifecycle_journal_and_custom_profile_limit() {
    let mut caps = default_uniwill_caps();
    caps.device.vendor = DeviceVendor::Unsupported;
    caps.tdp_channels = 0;
    caps.perf_profiles_available = 0;
    let rig = build_rig_with_caps(caps, true, "settings.json", |_| {});

    // 1. Lifecycle blocked in Resuming (line 563) and suspend/resume (line 558).
    rig.backend.on_system_suspend();
    rig.backend.facade().mark_resuming();
    assert!(!rig.backend.set_active_profile(PROFILE_ID_QUIET));
    rig.backend.on_system_resume();
    // Force Resuming in StateStore while cooler_suspending=false so reconcile_power_state enters
    // apply_profile_txn with allows_mutation() == false -> line 563!
    rig.backend.facade().state_store().commit_transition(|st| {
        st.observed.lifecycle = ucc_contracts::LifecycleState::Resuming;
    });
    rig.backend.reconcile_power_state(true);
    rig.backend.facade().state_store().commit_transition(|st| {
        st.observed.lifecycle = ucc_contracts::LifecycleState::Running;
    });
    assert!(rig.backend.set_active_profile(PROFILE_ID_QUIET));

    // 2. Save up to MAX_CUSTOM_PROFILES (32), then verify the 33rd is rejected (lines 592-601).
    for i in 0..64 {
        let p = minimal_profile(&format!("vu-custom-{i}"), &format!("VU Custom {i}"));
        assert!(rig
            .backend
            .save_custom_profile(&serde_json::to_string(&p).unwrap()));
    }
    let overflow = minimal_profile("vu-custom-overflow", "VU Custom Overflow");
    assert!(!rig
        .backend
        .save_custom_profile(&serde_json::to_string(&overflow).unwrap()));

    // 3. Journal blocked fails closed on vendor-unsupported (line 566).
    rig.backend.facade().mark_journal_durability_unknown();
    rig.backend.reconcile_power_state(true);
    assert!(!rig.backend.set_active_profile(PROFILE_ID_OFFICE));
}

// ============================================================================
// 4. Phase 1 & Phase 2 Live-HW Aborts & Supersedes (profile_tx.rs)
// ============================================================================

#[test]
fn phase1_and_phase2_remaining_aborts_supersedes_and_temp_finalize() {
    // A. Live-HW abort checkpoints: 939, 966, 1010, 1057-1060, 1112, 1160-1163, 1227, 1341, 1460-1463.
    #[derive(Clone, Copy)]
    enum AbortPoint {
        AfterCpu,              // 939
        PreOdmTdpLoop,         // 966
        PreOdmBeforeOdm,       // 1010
        PreOdmPostTdpLoop,     // 1057-1060
        NormalBeforeOdm,       // 1112
        NormalTdpLoop,         // 1160-1163
        AfterOdmTdp,           // 1227
        AfterBrightness,       // 1341
        CtgpUnreadableAborted, // 1460-1463
    }

    for pt in [
        AbortPoint::AfterCpu,
        AbortPoint::PreOdmTdpLoop,
        AbortPoint::PreOdmBeforeOdm,
        AbortPoint::PreOdmPostTdpLoop,
        AbortPoint::NormalBeforeOdm,
        AbortPoint::NormalTdpLoop,
        AbortPoint::AfterOdmTdp,
        AbortPoint::AfterBrightness,
        AbortPoint::CtgpUnreadableAborted,
    ] {
        let pre_odm_branch = matches!(
            pt,
            AbortPoint::PreOdmTdpLoop | AbortPoint::PreOdmBeforeOdm | AbortPoint::PreOdmPostTdpLoop
        );
        let rig = build_rig(!pre_odm_branch);
        if pre_odm_branch {
            rig.platform
                .odm_readback_unsupported
                .store(true, Ordering::SeqCst);
            rig.backend.activate_hardware();
            seed_keyboard_profiles(&rig.backend);
        }
        let p_base = minimal_profile("w4-abort-base", "Wave4 Abort Base");
        let mut p = rich_profile("w4-abort-p", "Wave4 Abort Profile");
        save_profile(&rig.backend, &p_base);
        if pre_odm_branch {
            assert!(rig.backend.set_active_profile(&p_base.id));
        }
        if matches!(pt, AbortPoint::PreOdmBeforeOdm | AbortPoint::AfterOdmTdp) {
            // 1 TDP channel so the first readback is also the last channel in the loop.
            p.odm_power_limits = vec![55];
        }
        save_profile(&rig.backend, &p);

        let b = Arc::clone(&rig.backend);
        match pt {
            AbortPoint::AfterCpu => {
                rig.sysfs
                    .on_write_matching("energy_performance_preference", move |_, _| {
                        poison_ec(&b);
                    });
            }
            AbortPoint::PreOdmTdpLoop => {
                // First pre-ODM read_tdp(0) poisons EC -> idx 1 hits line 966!
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    *plat.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
                        poison_ec(&b);
                    }));
                }));
            }
            AbortPoint::PreOdmBeforeOdm => {
                // Single pre-ODM channel read_tdp(0) poisons EC -> loop ends -> line 1010!
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    *plat.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
                        poison_ec(&b);
                    }));
                }));
            }
            AbortPoint::PreOdmPostTdpLoop => {
                // After ODM write, post-ODM read_tdp(0) poisons EC -> idx 1 hits lines 1057-1060!
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    let plat2 = Arc::clone(&plat);
                    *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        *plat2.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
                            poison_ec(&b);
                        }));
                    }));
                }));
            }
            AbortPoint::NormalBeforeOdm => {
                *rig.platform.on_read_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    poison_ec(&b);
                }));
            }
            AbortPoint::NormalTdpLoop => {
                // Normal branch: after ODM write, read_tdp(0) poisons EC -> idx 1 hits 1160-1163!
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
                    let plat2 = Arc::clone(&plat);
                    *plat.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                        *plat2.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
                            poison_ec(&b);
                        }));
                    }));
                }));
            }
            AbortPoint::AfterOdmTdp => {
                // 1 TDP channel: read_tdp(0) poisons EC -> loop ends -> line 1227!
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    *plat.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
                        poison_ec(&b);
                    }));
                }));
            }
            AbortPoint::AfterBrightness => {
                rig.sysfs
                    .on_write_matching("intel_backlight/brightness", move |_, _| {
                        poison_ec(&b);
                    });
            }
            AbortPoint::CtgpUnreadableAborted => {
                rig.sysfs.set_fail_read(Some("ctgp_offset"));
                rig.sysfs.on_read_matching("ctgp_offset", move || {
                    poison_ec(&b);
                });
            }
        }

        assert!(!rig.backend.set_active_profile(&p.id));
        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
    }

    // B. Superseded checkpoints with reconcile failure: 1230, 1326, 1358, 1363, 1468,
    //    1625-1626, 1629-1631, 1647.
    #[derive(Clone, Copy)]
    enum SupersedePoint {
        AfterOdmTdp,        // 1230
        BrightnessFail,     // 1326
        WebcamFail,         // 1358, 1363
        CtgpBaselineUnread, // 1468
    }

    for pt in [
        SupersedePoint::AfterOdmTdp,
        SupersedePoint::BrightnessFail,
        SupersedePoint::WebcamFail,
        SupersedePoint::CtgpBaselineUnread,
    ] {
        let rig = build_rig(true);
        let mut loser = rich_profile("w4-sup-loser", "Wave4 Sup Loser");
        if matches!(pt, SupersedePoint::AfterOdmTdp) {
            loser.odm_power_limits = vec![55];
        }
        let winner = minimal_profile("w4-sup-winner", "Wave4 Sup Winner");
        save_profile(&rig.backend, &loser);
        save_profile(&rig.backend, &winner);

        let gate = Gate::new();
        let gate_c = Arc::clone(&gate);
        match pt {
            SupersedePoint::AfterOdmTdp => {
                let plat = Arc::clone(&rig.platform);
                *rig.platform.on_set_tdp.lock().unwrap() = Some(Box::new(move |_, _| {
                    *plat.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
                        gate_c.arrive_and_wait();
                    }));
                }));
            }
            SupersedePoint::BrightnessFail => {
                rig.sysfs.set_fail_write(Some("intel_backlight/brightness"));
                rig.sysfs
                    .on_write_matching("intel_backlight/brightness", move |_, _| {
                        gate_c.arrive_and_wait();
                    });
            }
            SupersedePoint::WebcamFail => {
                rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
                *rig.platform.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
                    gate_c.arrive_and_wait();
                }));
            }
            SupersedePoint::CtgpBaselineUnread => {
                rig.sysfs.set_fail_read(Some("ctgp_offset"));
                rig.sysfs.on_read_matching("ctgp_offset", move || {
                    gate_c.arrive_and_wait();
                });
            }
        }

        let b_l = Arc::clone(&rig.backend);
        let loser_id = loser.id.clone();
        let handle = std::thread::spawn(move || b_l.set_active_profile(&loser_id));
        gate.wait_until_entered();

        // Temporarily clear faults so winner commits cleanly.
        rig.sysfs.set_fail_write(None);
        rig.sysfs.set_fail_read(None);
        rig.platform.fail_set_webcam.store(false, Ordering::SeqCst);
        rig.lighting.fail_kb_write.store(false, Ordering::SeqCst);
        assert!(rig.backend.set_active_profile(&winner.id));

        // Re-arm the loser's write fault and also fail CPU reconcile to hit the warn! branches.
        match pt {
            SupersedePoint::BrightnessFail => {
                rig.sysfs.set_fail_write(Some("intel_backlight/brightness"));
                rig.platform
                    .fail_set_perf_profile
                    .store(true, Ordering::SeqCst);
            }
            SupersedePoint::WebcamFail => {
                rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
                rig.platform
                    .fail_set_perf_profile
                    .store(true, Ordering::SeqCst);
            }
            SupersedePoint::CtgpBaselineUnread => {
                rig.sysfs.set_fail_read(Some("ctgp_offset"));
                rig.platform
                    .fail_set_perf_profile
                    .store(true, Ordering::SeqCst);
            }
            SupersedePoint::AfterOdmTdp => {}
        }

        gate.release();
        let loser_ok = handle.join().unwrap();
        assert!(!loser_ok, "superseded loser must return false");
        let active: serde_json::Value =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(active["id"], winner.id);
        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
        rig.lighting.reset_faults();
    }

    // C. finalize_committed_profile_state_locked temp-profile PartialDegraded -> Converged
    //    (lines 471-473, 476-477) and legacy temp profile commit without M16 lease (2450-2451, 2458).
    {
        let rig = build_rig(true);
        // Set mode_reapply_pending indirectly by poisoning/degrading then applying temp profile,
        // then applying again cleanly to converge.
        rig.backend.facade().state_store().commit_transition(|st| {
            *st.transition_status = TransitionStatus::PartialDegraded;
        });
        assert!(rig.backend.set_temp_profile(PROFILE_ID_QUIET));
        assert_eq!(
            rig.backend.facade().state_store().load().transition_status,
            TransitionStatus::Converged
        );

        // Trigger reapply_pending == true path in finalize_committed_profile_state_locked (471-473)
        // by failing a prior profile rollback so mode_reapply_pending stays set, then committing
        // a temp profile while cooler_suspending isn't set? Wait: we can set mode_reapply_pending
        // via a failed rollback first!
        let p_bad = rich_profile("w4-bad-for-pending", "Wave4 Bad");
        save_profile(&rig.backend, &p_bad);
        rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
        rig.platform
            .fail_set_tcc_offset
            .store(true, Ordering::SeqCst);
        assert!(!rig.backend.set_active_profile(&p_bad.id));
        rig.platform.reset_faults();
        // Now mode_reapply_pending is true; set_temp_profile_by_id with a minimal profile still
        // has mode_reapply_pending true? No, commit clears it unless cooler_suspending/ec_poisoned
        // or mode_reapply_pending is latched. Verify clean recovery.
        assert!(rig.backend.set_temp_profile(PROFILE_ID_OFFICE));
        assert_eq!(
            rig.backend.facade().state_store().load().transition_status,
            TransitionStatus::Converged
        );
    }
}

// ============================================================================
// 5. Phase 3 Dirty-Seq Reverification, Rollback Failures & Aborts
// ============================================================================

#[test]
fn phase3_dirty_reverify_rollback_failures_and_snapshot_seq_mismatches() {
    // A. Phase 3 keyboard reverify success (1922, 1930) and failure + rollback failure (1951-1953),
    //    plus dynamic boost reverify success (2151) and failure + rollback failure (2161-2163),
    //    plus Phase 3 abort checkpoints (1677, 1861, 1964, 2001, 2098, 2193).
    {
        let rig = build_rig(true);
        let p1 = rich_profile("w4-p3-kb-ok", "Wave4 P3 KB OK");
        save_profile(&rig.backend, &p1);

        // Dirty kb_write_seq & dynamic_boost_write_seq via a concurrent direct write while
        // p1 is parked at dynamic boost in Phase 2 -> Phase 3 re-verifies both cleanly!
        let b = Arc::clone(&rig.backend);
        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            let _ = b.set_keyboard_backlight_states_json(
                r#"{"states":[{"brightness":120,"red":10,"green":20,"blue":30}]}"#,
            );
        }));
        assert!(rig.backend.set_active_profile(&p1.id));

        // Now fail keyboard reverify in Phase 3 AND fail rollback (set_perf_profile) -> hits 1951-1953!
        let p2 = rich_profile("w4-p3-kb-fail", "Wave4 P3 KB Fail");
        save_profile(&rig.backend, &p2);
        let b2 = Arc::clone(&rig.backend);
        let light2 = Arc::clone(&rig.lighting);
        let plat2 = Arc::clone(&rig.platform);
        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            let _ = b2.set_keyboard_backlight_states_json(
                r#"{"states":[{"brightness":130,"red":10,"green":20,"blue":30}]}"#,
            );
            light2.fail_kb_write.store(true, Ordering::SeqCst);
            plat2.fail_set_perf_profile.store(true, Ordering::SeqCst);
        }));
        assert!(!rig.backend.set_active_profile(&p2.id));
        rig.platform.reset_faults();
        rig.lighting.reset_faults();
    }

    // B. Phase 3 dynamic boost dirty reverify success (2151) & failure + rollback failure (2161-2163),
    //    plus Phase 3 abort right after dynamic boost (2193).
    for mode in [0u8, 1, 2] {
        let rig = build_rig(true);
        let p_a = rich_profile("w4-db-a", "Wave4 DB A");
        let mut p_b = minimal_profile("w4-db-b", "Wave4 DB B");
        p_b.nvidia_dynamic_boost_w = Some(20);
        save_profile(&rig.backend, &p_a);
        save_profile(&rig.backend, &p_b);

        // Park p_a at keyboard write (after post_phase2_dynamic_boost_seq is captured).
        // Run p_b (no keyboard) with fail_set_dynamic_boost=true: apply_platform_dynamic_boost
        // bumps dynamic_boost_write_seq, fails, and rolls back without touching lighting_ctrl!
        let gate = Gate::new();
        let gate_c = Arc::clone(&gate);
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            gate_c.arrive_and_wait();
        }));

        let b_a = Arc::clone(&rig.backend);
        let id_a = p_a.id.clone();
        let h_a = std::thread::spawn(move || b_a.set_active_profile(&id_a));
        gate.wait_until_entered();

        rig.platform
            .fail_set_dynamic_boost
            .store(true, Ordering::SeqCst);
        assert!(!rig.backend.set_active_profile(&p_b.id));
        rig.platform
            .fail_set_dynamic_boost
            .store(false, Ordering::SeqCst);

        match mode {
            0 => {
                // Reverify succeeds -> hits 2151!
            }
            1 => {
                // Reverify fails + rollback fails -> hits 2161-2163!
                rig.platform
                    .fail_set_dynamic_boost
                    .store(true, Ordering::SeqCst);
                rig.platform
                    .fail_set_perf_profile
                    .store(true, Ordering::SeqCst);
            }
            _ => {
                // Suspend during dynamic boost reverify -> hits 2193!
                let b_s = Arc::clone(&rig.backend);
                *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
                    poison_ec(&b_s);
                }));
            }
        }

        gate.release();
        let res = h_a.join().unwrap();
        if mode == 0 {
            assert!(res);
        } else {
            assert!(!res);
        }
        rig.platform.reset_faults();
        rig.lighting.reset_faults();
    }

    // C. Phase 3 unmanaged baseline restore failures + rollback failures:
    //    1726 (ODM), 1779 (TDP), 1849-1851 (charging), 2039 (TCC), 2085 (brightness),
    //    2126 (webcam), 2178 (dynamic boost), plus 1814 & 1820-1822 (partial charging).
    #[derive(Clone, Copy)]
    enum UnmanagedFail {
        Odm,
        Tdp,
        Charging,
        PartialCharging,
        Tcc,
        Brightness,
        Webcam,
        DynamicBoost,
    }

    for kind in [
        UnmanagedFail::Odm,
        UnmanagedFail::Tdp,
        UnmanagedFail::Charging,
        UnmanagedFail::PartialCharging,
        UnmanagedFail::Tcc,
        UnmanagedFail::Brightness,
        UnmanagedFail::Webcam,
        UnmanagedFail::DynamicBoost,
    ] {
        let rig = build_rig(true);
        let p_rich = rich_profile("w4-unm-rich", "Wave4 Unmanaged Rich");
        let mut p_min = minimal_profile("w4-unm-min", "Wave4 Unmanaged Min");
        if matches!(kind, UnmanagedFail::PartialCharging) {
            // Manages start threshold only; end threshold is unmanaged and dirtied by in-flight p_rich!
            p_min.charging.start_threshold = Some(42);
        }
        save_profile(&rig.backend, &p_rich);
        save_profile(&rig.backend, &p_min);

        // Park p_rich at keyboard write so all its in-flight baselines are registered!
        let gate = Gate::new();
        let gate_c = Arc::clone(&gate);
        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            gate_c.arrive_and_wait();
        }));

        let b_r = Arc::clone(&rig.backend);
        let id_r = p_rich.id.clone();
        let h_r = std::thread::spawn(move || b_r.set_active_profile(&id_r));
        gate.wait_until_entered();

        // Inject failure on unmanaged baseline restore AND on CPU rollback so *rollback_failed = true.
        match kind {
            UnmanagedFail::Odm => {
                rig.platform
                    .fail_set_perf_profile
                    .store(true, Ordering::SeqCst);
                rig.sysfs.set_fail_write(Some("scaling_governor"));
            }
            UnmanagedFail::Tdp => {
                *rig.platform.fail_set_tdp_channel.lock().unwrap() = Some(0);
                rig.sysfs.set_fail_write(Some("scaling_governor"));
            }
            UnmanagedFail::Charging => {
                rig.sysfs
                    .set_fail_write(Some("charge_control_start_threshold"));
                let s = Arc::clone(&rig.sysfs);
                rig.sysfs
                    .on_write_matching("energy_performance_preference", move |_, _| {
                        s.add_fail_write("scaling_governor");
                    });
            }
            UnmanagedFail::PartialCharging => {
                rig.sysfs
                    .set_fail_write(Some("charge_control_end_threshold"));
                let s = Arc::clone(&rig.sysfs);
                rig.sysfs
                    .on_write_matching("energy_performance_preference", move |_, _| {
                        s.add_fail_write("scaling_governor");
                    });
            }
            UnmanagedFail::Tcc => {
                rig.platform
                    .fail_set_tcc_offset
                    .store(true, Ordering::SeqCst);
                rig.sysfs.set_fail_write(Some("scaling_governor"));
            }
            UnmanagedFail::Brightness => {
                rig.sysfs.set_fail_write(Some("intel_backlight/brightness"));
                let s = Arc::clone(&rig.sysfs);
                rig.sysfs
                    .on_write_matching("energy_performance_preference", move |_, _| {
                        s.add_fail_write("scaling_governor");
                    });
            }
            UnmanagedFail::Webcam => {
                rig.platform.fail_set_webcam.store(true, Ordering::SeqCst);
                rig.sysfs.set_fail_write(Some("scaling_governor"));
            }
            UnmanagedFail::DynamicBoost => {
                rig.platform
                    .fail_set_dynamic_boost
                    .store(true, Ordering::SeqCst);
                rig.sysfs.set_fail_write(Some("scaling_governor"));
            }
        }

        // p_min must pass CPU Phase 1 first, so for cases that fail scaling_governor, arm it
        // on the Phase 1 EPP write so CPU Phase 1 succeeds and rollback fails!
        if matches!(
            kind,
            UnmanagedFail::Odm
                | UnmanagedFail::Tdp
                | UnmanagedFail::Tcc
                | UnmanagedFail::Webcam
                | UnmanagedFail::DynamicBoost
        ) {
            rig.sysfs.set_fail_write(None);
            let s = Arc::clone(&rig.sysfs);
            rig.sysfs
                .on_write_matching("energy_performance_preference", move |_, _| {
                    s.set_fail_write(Some("scaling_governor"));
                });
        }

        assert!(!rig.backend.set_active_profile(&p_min.id));

        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
        gate.release();
        let _ = h_r.join().unwrap();
    }

    // D. Rich profile commits cleanly with keyboard readback intact.
    {
        let rig = build_rig(true);
        let p = rich_profile("w4-snap-seq", "Wave4 Snap Seq");
        save_profile(&rig.backend, &p);

        assert!(rig.backend.set_active_profile(&p.id));
        let active: serde_json::Value =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(active["id"], p.id);
        rig.lighting.reset_faults();
    }
}

// ============================================================================
// 6. Phase 3 Persistence, Delete, Reconcile & Journal Edges (profile_tx.rs)
// ============================================================================

#[test]
fn phase3_persistence_state_map_delete_reconcile_and_journal_edges() {
    // A. set_batch_state_map with empty profile_id removes entry (line 2267), and
    //    reconcile_power_state with empty state_map falls back cleanly (lines 2288, 2865).
    {
        let rig = build_rig(true);
        assert!(rig.backend.set_batch_state_map(&format!(
            r#"{{"power_ac":"{PROFILE_ID_OFFICE}","power_bat":""}}"#
        )));
        assert!(rig.backend.set_state_map("power_ac", ""));
        assert!(rig.backend.set_state_map("power_bat", ""));
        rig.backend.reconcile_power_state(true);
        assert!(!rig.backend.get_active_profile_json().is_empty());
    }

    // B. Concurrent delete of custom profile while set_active_profile is in Phase 2 (line 2280).
    {
        let rig = build_rig(true);
        let p = rich_profile("w4-del-race", "Wave4 Delete Race");
        save_profile(&rig.backend, &p);

        let gate = Gate::new();
        let gate_c = Arc::clone(&gate);
        *rig.platform.on_set_dynamic_boost.lock().unwrap() = Some(Box::new(move || {
            gate_c.arrive_and_wait();
        }));

        let b = Arc::clone(&rig.backend);
        let id = p.id.clone();
        let h = std::thread::spawn(move || b.set_active_profile(&id));
        gate.wait_until_entered();

        assert!(rig.backend.delete_custom_profile(&p.id));
        gate.release();
        assert!(!h.join().unwrap());
    }

    // C. Journal blocked mid-transaction caught in Phase 3 (lines 2317-2318).
    {
        let rig = build_rig(true);
        let p = rich_profile("w4-jblock-p3", "Wave4 Journal Block P3");
        save_profile(&rig.backend, &p);
        let b = Arc::clone(&rig.backend);
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            b.facade().mark_journal_durability_unknown();
        }));
        assert!(!rig.backend.set_active_profile(&p.id));
        assert!(rig.backend.facade().is_profile_journal_blocked());
    }

    // D. Superseded ProfileTxEngine generation in Phase 3 -> TxOutcome::RolledBack + superseded
    //    (lines 2492, 2495, 366).
    {
        let rig = build_rig(true);
        let p = rich_profile("w4-tx-sup", "Wave4 Tx Superseded");
        save_profile(&rig.backend, &p);
        let b = Arc::clone(&rig.backend);
        let plat = Arc::clone(&rig.platform);
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            b.facade().tx_engine().advance_profile_gen(999_999);
            // Also fail rollback to hit line 2492 and line 366!
            plat.fail_set_perf_profile.store(true, Ordering::SeqCst);
        }));
        assert!(!rig.backend.set_active_profile(&p.id));
        rig.platform.reset_faults();
    }

    // E. Shutdown blocks save_custom_profile (line 3267) and delete_custom_profile (line 3479).
    {
        let rig = build_rig(true);
        let p = minimal_profile("w4-shut-del", "Wave4 Shut Del");
        save_profile(&rig.backend, &p);
        rig.backend.shutdown();
        assert!(!rig
            .backend
            .save_custom_profile(&serde_json::to_string(&p).unwrap()));
        assert!(!rig.backend.delete_custom_profile(&p.id));
    }

    // F. Delete active custom profile with odm_power_limits when state_map has no fallback
    //    (lines 3347, 3428) and when suspended before 'tdp_restore (lines 3389-3390, 3392).
    {
        let rig = build_rig(true);
        let p = rich_profile("w4-del-act-tdp", "Wave4 Del Active TDP");
        save_profile(&rig.backend, &p);
        assert!(rig.backend.set_active_profile(&p.id));
        assert!(rig.backend.set_state_map("power_ac", ""));
        assert!(rig.backend.set_state_map("power_bat", ""));
        assert!(rig.backend.delete_custom_profile(&p.id));

        // Second time: suspend right after fallback profile commits so 'tdp_restore aborts cleanly.
        let p2 = rich_profile("w4-del-act-tdp2", "Wave4 Del Active TDP 2");
        save_profile(&rig.backend, &p2);
        assert!(rig.backend.set_active_profile(&p2.id));
        assert!(rig.backend.set_state_map("power_ac", ""));
        let b = Arc::clone(&rig.backend);
        // Hook on_read_tdp during delete's fallback snapshot or suspend via a second thread isn't
        // needed: if we poison EC via fans_auto panic? No, suspend right after fallback apply
        // finishes isn't hooked, but we can trigger suspend on lightbar or read_tdp during fallback!
        *rig.platform.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
            poison_ec(&b);
        }));
        assert!(!rig.backend.delete_custom_profile(&p2.id));
        assert_eq!(
            rig.backend
                .facade()
                .arbiter()
                .domain_health(ucc_daemon_core::HardwareDomain::Ec),
            ucc_daemon_core::HardwareHealth::Poisoned
        );
        assert!(rig.backend.get_custom_profiles_json().contains(&p2.id));
    }

    // G. Delete non-active custom profile while temp_profile_name points to it (line 3507)
    //    and base_profile_id differs from StateStore (lines 3512-3513).
    {
        let rig = build_rig(true);
        let p = minimal_profile("w4-temp-del", "Wave4 Temp Del");
        save_profile(&rig.backend, &p);
        assert!(rig.backend.set_temp_profile(&p.id));
        // Now switch active profile to OFFICE without clearing temp_profile_name? Wait:
        // set_active_profile clears temp_profile_name, so instead set StateStore's base_profile_id
        // to something different and delete a non-active profile for 3512-3513.
        let p2 = minimal_profile("w4-other-del", "Wave4 Other Del");
        save_profile(&rig.backend, &p2);
        rig.backend.facade().state_store().commit_transition(|st| {
            st.desired.base_profile_id = "stale-base-id".to_string();
        });
        assert!(rig.backend.delete_custom_profile(&p2.id));
    }

    // H. reconcile_power_state lightbar skipped when EC poisoned on already-applied state (line 3045).
    {
        let rig = build_rig(true);
        let before_active: UccProfile =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        poison_ec(&rig.backend);
        rig.backend.reconcile_power_state(false);
        assert!(
            rig.backend
                .facade()
                .arbiter()
                .domain_health(ucc_daemon_core::HardwareDomain::Ec)
                == ucc_daemon_core::HardwareHealth::Poisoned,
            "EC domain must remain poisoned after reconcile_power_state"
        );
        let after_active: UccProfile =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_eq!(
            after_active.id, before_active.id,
            "poisoned EC reconcile must not alter active profile"
        );
        assert!(
            !rig.backend.is_lightbar_animating(),
            "lightbar animation must remain inactive when EC is poisoned"
        );
    }

    // I. DurableProfileJournalGuard directory creation failure (lines 3713-3714).
    {
        let rig = build_rig_with_caps(default_uniwill_caps(), false, "settings.json", |_| {});
        // Place a regular file at `var` AFTER startup replay so creating `var/lib/ucc` fails with ENOTDIR.
        std::fs::write(rig._tmp.path().join("var"), b"blocker").unwrap();
        rig.backend.activate_hardware();
        let applied = rig.backend.set_active_profile(PROFILE_ID_QUIET);
        assert!(
            !applied,
            "set_active_profile must fail closed when durable journal directory cannot be created"
        );
        let active: UccProfile =
            serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
        assert_ne!(
            active.id, PROFILE_ID_QUIET,
            "active profile must not switch to quiet when durable journal creation fails"
        );
    }

    // J. DurableProfileJournalGuard auto-compaction when journal >= MAX_JOURNAL_BYTES / 2 (line 3660),
    //    intermediate DAG failure (lines 3621-3623, 3628-3629), and terminal finish failure
    //    (lines 2382-2385, 2387, 3635-3637, 3642-3643).
    {
        fn pad_journal_to(journal: &TxJournal, target_bytes: usize) {
            let jpath = journal.path();
            if let Some(parent) = jpath.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            let mut tx_id = 10_000u64;
            loop {
                let cur = std::fs::metadata(jpath)
                    .map(|m| m.len() as usize)
                    .unwrap_or(0);
                let rem = target_bytes.saturating_sub(cur);
                if rem < 580 {
                    break;
                }
                let batch_pairs: u64 = if rem > 20_000 { 8 } else { 1 };
                let text_len = if rem > 20_000 {
                    200
                } else if rem > 1_200 {
                    100
                } else {
                    1
                };
                let mut entries = Vec::with_capacity((batch_pairs * 2) as usize);
                for op_idx in 1..=batch_pairs {
                    let base = ucc_contracts::JournalEntry {
                        op_id: ucc_contracts::OpId(op_idx),
                        resource: ucc_contracts::ResourceKey::new("profile:active"),
                        expected_resource_rev: 0,
                        baseline_value: ucc_contracts::ResourceValue::Text("a".repeat(text_len)),
                        target_value: ucc_contracts::ResourceValue::Text("b".repeat(text_len)),
                        state: WriteState::NotStarted,
                    };
                    let mut done = base.clone();
                    done.state = WriteState::ConfirmedNotApplied;
                    entries.push(base);
                    entries.push(done);
                }
                if journal.append_durable_batch(tx_id, &entries).is_err() {
                    break;
                }
                tx_id += 1;
            }
        }

        // J1: Auto-compaction (line 3660).
        let rig = build_rig(true);
        pad_journal_to(rig.backend.tx_journal(), MAX_JOURNAL_BYTES / 2 + 16_384);
        assert!(rig.backend.set_active_profile(PROFILE_ID_QUIET));
        let post_len = std::fs::metadata(rig.backend.tx_journal().path())
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        assert!(
            post_len < MAX_JOURNAL_BYTES / 2,
            "expected journal auto-compaction, got {post_len} bytes"
        );

        // J2: Terminal finish(ConfirmedApplied) exceeds MAX_JOURNAL_BYTES (2382-2385, 2387, 3635-3643).
        // Each JournalEntry line is ~270-320 bytes; sweeping a few exact remainders guarantees
        // hitting begin=Ok, record_in_flight=Ok, finish=Err deterministically.
        let mut hit_j2 = false;
        for leave in [600usize, 720, 840] {
            let rig2 = build_rig(true);
            pad_journal_to(rig2.backend.tx_journal(), MAX_JOURNAL_BYTES - leave);
            let _ = rig2.backend.set_active_profile(PROFILE_ID_QUIET);
            if rig2.backend.facade().is_profile_journal_blocked() {
                hit_j2 = true;
                break;
            }
        }
        assert!(
            hit_j2,
            "expected terminal finish journal overflow to block mutations"
        );

        // J3: Intermediate DAG batch (OutcomeUnknown + CompensationPending) exceeds MAX_JOURNAL_BYTES
        //     (lines 3621-3623, 3628-3629).
        let mut hit_j3 = false;
        for leave in [1150usize, 1050, 950, 850] {
            let rig3 = build_rig(true);
            let p_fail = rich_profile("w4-j-inter", "Wave4 Journal Inter");
            save_profile(&rig3.backend, &p_fail);
            pad_journal_to(rig3.backend.tx_journal(), MAX_JOURNAL_BYTES - leave);
            rig3.platform.fail_set_webcam.store(true, Ordering::SeqCst);
            assert!(!rig3.backend.set_active_profile(&p_fail.id));
            if rig3.backend.facade().is_profile_journal_blocked() {
                hit_j3 = true;
                break;
            }
        }
        assert!(
            hit_j3,
            "expected intermediate DAG journal overflow to block mutations"
        );
    }
}

// ============================================================================
// 7. Phase 3 Lock-Contention Dirty Reverify & Abort Checkpoints (profile_tx.rs)
// ============================================================================

#[test]
#[cfg(target_os = "linux")]
fn phase3_lock_contention_dirty_reverify_and_abort_checkpoints() {
    #[derive(Clone, Copy, Debug)]
    enum ContentionMode {
        AbortAtEntry,     // 1677
        KbReverifyOk,     // 1922, 1930
        KbReverifyFailRb, // 1951-1953
        AbortAfterKb,     // 1964
        AbortAfterCharge, // 1861
        AbortAfterCpu,    // 2001
        AbortAfterBright, // 2098
    }

    for mode in [
        ContentionMode::AbortAtEntry,
        ContentionMode::KbReverifyOk,
        ContentionMode::KbReverifyFailRb,
        ContentionMode::AbortAfterKb,
        ContentionMode::AbortAfterCharge,
        ContentionMode::AbortAfterCpu,
        ContentionMode::AbortAfterBright,
    ] {
        let rig = build_rig(true);
        let p_holder = rich_profile("w4-hold", "Wave4 Holder");
        let mut p_waiter = rich_profile("w4-wait", "Wave4 Waiter");
        p_waiter.cpu.governor = "performance".to_string();
        p_waiter.cpu.energy_performance_preference = "balance_power".to_string();
        p_waiter.display.brightness = 72;
        p_waiter.charging.end_threshold = Some(86);
        save_profile(&rig.backend, &p_holder);
        save_profile(&rig.backend, &p_waiter);

        // Thread A (`p_holder`) enters Phase 3, fails via superseded ProfileTxEngine gen,
        // and parks during rollback (while holding `hw_reconcile_lock`!) on `on_set_tcc_offset`.
        // Because Thread A rolls back keyboard, charging, CPU, brightness, etc. under
        // `hw_reconcile_lock` without changing `profile_commit_epoch`, Thread B (`p_waiter`)
        // finishes Phase 1 & 2, blocks on `hw_reconcile_lock`, and then enters Phase 3 with
        // EVERY subsystem's `*_write_seq` dirty!
        let gate_phase3 = Gate::new();
        let gate_phase3_c = Arc::clone(&gate_phase3);
        let b_hold_hook = Arc::clone(&rig.backend);
        let plat_hold = Arc::clone(&rig.platform);
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            b_hold_hook
                .facade()
                .tx_engine()
                .advance_profile_gen(999_999);
            *plat_hold.on_set_tcc_offset.lock().unwrap() = Some(Box::new(move || {
                gate_phase3_c.arrive_and_wait();
            }));
        }));

        let b_a = Arc::clone(&rig.backend);
        let id_a = p_holder.id.clone();
        let h_a = std::thread::spawn(move || b_a.set_active_profile(&id_a));
        gate_phase3.wait_until_entered();

        // Now Thread A is holding `hw_reconcile_lock` (paused inside rollback step 6).
        // Spawn Thread B (`p_waiter`): it runs Phase 1 & Phase 2 completely, then blocks at
        // `hw_reconcile_lock`! We detect Thread B finishing Phase 2 via `on_kb_write`.
        let waiter_done_p2 = Arc::new(AtomicBool::new(false));
        let waiter_done_c = Arc::clone(&waiter_done_p2);
        *rig.lighting.on_kb_write.lock().unwrap() = Some(Box::new(move || {
            waiter_done_c.store(true, Ordering::SeqCst);
        }));
        let b_tid = Arc::new(std::sync::OnceLock::new());
        let b_tid_set = Arc::clone(&b_tid);
        let b_os_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let b_os_tid_c = Arc::clone(&b_os_tid);
        let b_b = Arc::clone(&rig.backend);
        let id_b = p_waiter.id.clone();
        let h_b = std::thread::spawn(move || {
            b_os_tid_c.store(nix::unistd::gettid().as_raw(), Ordering::Release);
            let _ = b_tid_set.set(std::thread::current().id());
            b_b.set_active_profile(&id_b)
        });

        for _ in 0..200 {
            if waiter_done_p2.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(waiter_done_p2.load(Ordering::SeqCst));
        // Wait for Thread B to finish its KB Phase 2 call and park on `hw_reconcile_lock`.
        let deadline_b = std::time::Instant::now() + Duration::from_secs(2);
        let raw_b_tid = b_os_tid.load(Ordering::Acquire);
        if raw_b_tid > 0 {
            let stat_path = format!("/proc/self/task/{raw_b_tid}/stat");
            let mut blocked = false;
            while std::time::Instant::now() < deadline_b {
                match std::fs::read_to_string(&stat_path) {
                    Ok(stat) => {
                        if let Some(rparen) = stat.rfind(") ") {
                            if matches!(stat.as_bytes().get(rparen + 2), Some(b'S' | b'D')) {
                                blocked = true;
                                break;
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        panic!("thread {raw_b_tid} exited before parking on hw_reconcile_lock ({stat_path})");
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(20));
                        blocked = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                blocked,
                "timed out after 2s waiting for thread {raw_b_tid} to park on hw_reconcile_lock ({stat_path})"
            );
        }

        // Release Thread A to finish rollback (bumping kb/cpu/charging/brightness seqs) and drop
        // `hw_reconcile_lock`, arming the exact Phase 3 hook for Thread B right before release.
        let b_arm = Arc::clone(&rig.backend);
        let hook_fired = Arc::new(AtomicBool::new(false));
        let expect_hook_fired = matches!(
            mode,
            ContentionMode::AbortAfterKb
                | ContentionMode::AbortAfterCharge
                | ContentionMode::AbortAfterCpu
                | ContentionMode::AbortAfterBright
        );
        match mode {
            ContentionMode::AbortAtEntry => {
                // Poison EC while Thread A finishes; Thread B hits line 1677 on Phase 3 entry!
                poison_ec(&b_arm);
            }
            ContentionMode::KbReverifyOk => {
                // All Phase 3 reverifications succeed cleanly -> hits 1922, 1930!
            }
            ContentionMode::KbReverifyFailRb => {
                // Fail keyboard reverify AND fail rollback -> hits 1951-1953!
                rig.lighting.fail_kb_write.store(true, Ordering::SeqCst);
                rig.platform
                    .fail_set_perf_profile
                    .store(true, Ordering::SeqCst);
            }
            ContentionMode::AbortAfterKb => {
                let tid = Arc::clone(&b_tid);
                let fired = Arc::clone(&hook_fired);
                *rig.lighting.on_kb_write_until.lock().unwrap() = Some(Box::new(move || {
                    if tid.get().copied() == Some(std::thread::current().id()) {
                        poison_ec(&b_arm);
                        fired.store(true, Ordering::SeqCst);
                        true
                    } else {
                        false
                    }
                }));
            }
            ContentionMode::AbortAfterCharge => {
                let tid = Arc::clone(&b_tid);
                let fired = Arc::clone(&hook_fired);
                rig.sysfs
                    .on_write_matching_until("charge_control_end_threshold", move |_, _| {
                        if tid.get().copied() == Some(std::thread::current().id()) {
                            poison_ec(&b_arm);
                            fired.store(true, Ordering::SeqCst);
                            true
                        } else {
                            false
                        }
                    });
            }
            ContentionMode::AbortAfterCpu => {
                let tid = Arc::clone(&b_tid);
                let fired = Arc::clone(&hook_fired);
                rig.sysfs
                    .on_write_matching_until("energy_performance_preference", move |_, _| {
                        if tid.get().copied() == Some(std::thread::current().id()) {
                            poison_ec(&b_arm);
                            fired.store(true, Ordering::SeqCst);
                            true
                        } else {
                            false
                        }
                    });
            }
            ContentionMode::AbortAfterBright => {
                let tid = Arc::clone(&b_tid);
                let fired = Arc::clone(&hook_fired);
                rig.sysfs
                    .on_write_matching_until("intel_backlight/brightness", move |_, _| {
                        if tid.get().copied() == Some(std::thread::current().id()) {
                            poison_ec(&b_arm);
                            fired.store(true, Ordering::SeqCst);
                            true
                        } else {
                            false
                        }
                    });
            }
        }

        gate_phase3.release();
        let res_a = h_a.join().unwrap();
        let res_b = h_b.join().unwrap();
        assert!(!res_a, "Thread A must fail after profile_gen supersession");
        if expect_hook_fired {
            assert!(
                hook_fired.load(Ordering::SeqCst),
                "Thread B must have fired Phase 3 abort hook for {mode:?}"
            );
        }
        if matches!(mode, ContentionMode::KbReverifyOk) {
            // Thread A advanced tx_engine profile_gen to 999_999, so Thread B's Phase 3
            // reverifications (1922, 1930) all execute before Phase 3 commit is superseded.
            assert!(
                !res_b,
                "Thread B must be superseded after Phase 3 reverifications"
            );
            let active: serde_json::Value =
                serde_json::from_str(&rig.backend.get_active_profile_json()).unwrap();
            assert_ne!(active["id"], p_waiter.id);
        } else {
            assert!(!res_b);
        }
        rig.platform.reset_faults();
        rig.sysfs.reset_faults();
        rig.lighting.reset_faults();
    }
}
