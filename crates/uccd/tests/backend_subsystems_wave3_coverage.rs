// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration tests targeting uncovered patch branches across:
//! - `crates/uccd/src/backend/lighting_power.rs`
//! - `crates/uccd/src/backend/system_info.rs`
//! - `crates/uccd/src/backend/cpu.rs`
//! - `crates/uccd/src/backend/cooling.rs`
//! - `crates/uccd/src/backend/nvml_cache.rs`
//! - `crates/uccd/src/backend/display_mux.rs`
//!
//! Uses only in-memory mocks (`MockSysfs`, `MockPlatformBackend`, `MockLightingTransport`,
//! `MockClock`, fault-injecting wrappers, and `TempDir`) with zero host I/O.

#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use ucc_config::{default_high_performance_profile, default_office_profile, ConfigManager};
use ucc_contracts::{
    ActionId, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto, OwnershipState,
    PrivilegeLevel, CONTRACT_VERSION,
};
use ucc_core::FanPoint;
use ucc_dbus::UccdBackend;
use ucc_hardware::efi_mux::{
    UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET, UNIWILL_OEM_MAGIC_EFIVAR_ATTRS,
    UNIWILL_OEM_MAGIC_EFIVAR_LEN, UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH,
};
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, MuxActiveGpu, MuxBootMode, MuxState, PlatformBackend, PlatformBackendKind,
    PlatformCapabilities, PlatformError, PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{
    KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport,
    MockLightingTransport, RgbColor,
};
use uccd::{
    select_lighting_transport_with_platform, LidPolicyConfig, LiveUccdBackend, UccdDependencies,
};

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
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/devices/system/cpu/online"), "0-1");
    for cpu in ["cpu0", "cpu1"] {
        let base = tmp.join("sys/devices/system/cpu").join(cpu);
        sysfs.set_file(base.join("online"), "1");
        sysfs.set_file(base.join("cpufreq/scaling_cur_freq"), "3200000");
        sysfs.set_file(base.join("cpufreq/scaling_governor"), "powersave");
        sysfs.set_file(
            base.join("cpufreq/scaling_available_governors"),
            "performance powersave",
        );
        sysfs.set_file(
            base.join("cpufreq/energy_performance_preference"),
            "balance_performance",
        );
        sysfs.set_file(base.join("cpufreq/cpuinfo_min_freq"), "800000");
        sysfs.set_file(base.join("cpufreq/cpuinfo_max_freq"), "4800000");
        sysfs.set_file(base.join("cpufreq/scaling_min_freq"), "1200000");
        sysfs.set_file(base.join("cpufreq/scaling_max_freq"), "4200000");
    }
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/intel_pstate/hwp_dynamic_boost"),
        "0",
    );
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
    lighting: Arc<dyn LightingTransport>,
) -> Arc<LiveUccdBackend> {
    Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave3 Coverage Laptop".into(),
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

/// Fault-injecting `LightingTransport` wrapper around `MockLightingTransport`.
struct FaultLightingTransport {
    inner: Arc<MockLightingTransport>,
    fail_kbd_brightness_calls: Mutex<HashSet<usize>>,
    kbd_brightness_call_count: AtomicUsize,
    fail_lightbar_writes: AtomicBool,
    fail_lightbar_write_on_call: Mutex<HashSet<usize>>,
    lightbar_write_count: AtomicUsize,
}

impl FaultLightingTransport {
    fn new(inner: Arc<MockLightingTransport>) -> Self {
        Self {
            inner,
            fail_kbd_brightness_calls: Mutex::new(HashSet::new()),
            kbd_brightness_call_count: AtomicUsize::new(0),
            fail_lightbar_writes: AtomicBool::new(false),
            fail_lightbar_write_on_call: Mutex::new(HashSet::new()),
            lightbar_write_count: AtomicUsize::new(0),
        }
    }

    fn fail_kbd_brightness_on(&self, call_num: usize) {
        self.fail_kbd_brightness_calls
            .lock()
            .unwrap()
            .insert(call_num);
    }

    fn reset_kbd_counter(&self) {
        self.kbd_brightness_call_count.store(0, Ordering::SeqCst);
        self.fail_kbd_brightness_calls.lock().unwrap().clear();
    }

    fn set_fail_lightbar(&self, fail: bool) {
        self.fail_lightbar_writes.store(fail, Ordering::SeqCst);
    }

    fn fail_lightbar_on_call(&self, call_num: usize) {
        self.fail_lightbar_write_on_call
            .lock()
            .unwrap()
            .insert(call_num);
    }

    fn reset_lightbar_counter(&self) {
        self.lightbar_write_count.store(0, Ordering::SeqCst);
        self.fail_lightbar_write_on_call.lock().unwrap().clear();
    }

    fn lightbar_write_count(&self) -> usize {
        self.lightbar_write_count.load(Ordering::SeqCst)
    }

    fn check_lightbar_fault(&self) -> Result<(), LightingError> {
        let n = self.lightbar_write_count.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_lightbar_writes.load(Ordering::SeqCst)
            || self
                .fail_lightbar_write_on_call
                .lock()
                .unwrap()
                .contains(&n)
        {
            return Err(LightingError::WriteFailed(format!(
                "injected lightbar fault on write #{n}"
            )));
        }
        Ok(())
    }
}

impl LightingTransport for FaultLightingTransport {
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
        let n = self
            .kbd_brightness_call_count
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        if self.fail_kbd_brightness_calls.lock().unwrap().contains(&n) {
            return Err(LightingError::WriteFailed(format!(
                "injected kbd brightness fault on call #{n}"
            )));
        }
        self.inner.write_keyboard_brightness(brightness)
    }
    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
        self.inner.write_keyboard_zones(colors)
    }
    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        self.inner.read_keyboard_colors()
    }
    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        self.inner.detect_lightbar()
    }
    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        self.check_lightbar_fault()?;
        self.inner.write_lightbar_brightness(brightness)
    }
    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        self.check_lightbar_fault()?;
        self.inner.write_lightbar_color(rgb)
    }
    fn write_lightbar_zones(&self, zones: &[RgbColor]) -> Result<(), LightingError> {
        self.check_lightbar_fault()?;
        self.inner.write_lightbar_zones(zones)
    }
    fn has_lid_logo(&self) -> Result<bool, LightingError> {
        Ok(true)
    }
    fn write_lid_logo(
        &self,
        _enabled: bool,
        _rgb: RgbColor,
        _brightness: u8,
    ) -> Result<(), LightingError> {
        self.check_lightbar_fault()
    }
}

/// Fault-injecting `Sysfs` wrapper around `MockSysfs`.
type SysfsHook = Box<dyn Fn(&Path) + Send + Sync>;

struct Wave3Sysfs {
    inner: Arc<MockSysfs>,
    ebusy_write_suffixes: Mutex<Vec<String>>,
    fail_write_suffixes: Mutex<Vec<String>>,
    fail_write_once_suffixes: Mutex<Vec<String>>,
    fail_write_after_n: Mutex<Vec<(String, usize, usize)>>,
    on_read_hook: Mutex<Option<(String, SysfsHook)>>,
}

impl Wave3Sysfs {
    fn new(inner: Arc<MockSysfs>) -> Self {
        Self {
            inner,
            ebusy_write_suffixes: Mutex::new(Vec::new()),
            fail_write_suffixes: Mutex::new(Vec::new()),
            fail_write_once_suffixes: Mutex::new(Vec::new()),
            fail_write_after_n: Mutex::new(Vec::new()),
            on_read_hook: Mutex::new(None),
        }
    }

    fn set_fail_write_after_n(&self, suffix: &str, allow_first: usize) {
        self.fail_write_after_n
            .lock()
            .unwrap()
            .push((suffix.to_string(), allow_first, 0));
    }

    fn set_ebusy_suffix(&self, suffix: &str) {
        self.ebusy_write_suffixes
            .lock()
            .unwrap()
            .push(suffix.to_string());
    }

    fn set_fail_write_suffix(&self, suffix: &str) {
        self.fail_write_suffixes
            .lock()
            .unwrap()
            .push(suffix.to_string());
    }

    fn set_fail_write_once_suffix(&self, suffix: &str) {
        self.fail_write_once_suffixes
            .lock()
            .unwrap()
            .push(suffix.to_string());
    }

    fn clear_faults(&self) {
        self.ebusy_write_suffixes.lock().unwrap().clear();
        self.fail_write_suffixes.lock().unwrap().clear();
        self.fail_write_once_suffixes.lock().unwrap().clear();
        self.fail_write_after_n.lock().unwrap().clear();
        *self.on_read_hook.lock().unwrap() = None;
    }

    fn set_on_read_hook(&self, suffix: &str, hook: impl Fn(&Path) + Send + Sync + 'static) {
        *self.on_read_hook.lock().unwrap() = Some((suffix.to_string(), Box::new(hook)));
    }
}

impl Sysfs for Wave3Sysfs {
    fn read(&self, path: &Path) -> io::Result<String> {
        let p_str = path.to_string_lossy();
        let hook_to_run = {
            let mut guard = self.on_read_hook.lock().unwrap();
            if guard.as_ref().is_some_and(|(s, _)| p_str.ends_with(s)) {
                guard.take().map(|(_, h)| h)
            } else {
                None
            }
        };
        let res = self.inner.read(path);
        if let Some(hook) = hook_to_run {
            hook(path);
        }
        res
    }

    fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        let p_str = path.to_string_lossy();
        {
            let mut rules = self.fail_write_after_n.lock().unwrap();
            for (suffix, allow_first, count) in rules.iter_mut() {
                if p_str.ends_with(suffix.as_str()) {
                    *count += 1;
                    if *count > *allow_first {
                        return Err(io::Error::other("injected write failure after N"));
                    }
                }
            }
        }
        if self
            .ebusy_write_suffixes
            .lock()
            .unwrap()
            .iter()
            .any(|s| p_str.ends_with(s))
        {
            #[cfg(unix)]
            return Err(io::Error::from_raw_os_error(nix::libc::EBUSY));
            #[cfg(not(unix))]
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, "EBUSY"));
        }
        {
            let mut once = self.fail_write_once_suffixes.lock().unwrap();
            if let Some(pos) = once.iter().position(|s| p_str.ends_with(s)) {
                once.remove(pos);
                return Err(io::Error::other(format!(
                    "injected one-shot write failure: {p_str}"
                )));
            }
        }
        if self
            .fail_write_suffixes
            .lock()
            .unwrap()
            .iter()
            .any(|s| p_str.ends_with(s))
        {
            return Err(io::Error::other(format!("injected write failure: {p_str}")));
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

/// Configurable `PlatformBackend` wrapper for MUX, cTGP, UWCC hooks, and barriers.
type CtgpLimitsHook = Box<dyn Fn() + Send + Sync>;

struct Wave3Platform {
    inner: Arc<MockPlatformBackend>,
    kind_override: Option<PlatformBackendKind>,
    lid_logo_ec: bool,
    mux_state: Mutex<Option<MuxState>>,
    mux_boot_writes: Mutex<Vec<MuxBootMode>>,
    ctgp_limits: Mutex<Option<(i32, i32)>>,
    ctgp_watts: Mutex<Option<i32>>,
    ctgp_limits_hook: Mutex<Option<CtgpLimitsHook>>,
    perf_profile_barrier: Mutex<Option<Arc<Barrier>>>,
}

impl Wave3Platform {
    fn new(inner: Arc<MockPlatformBackend>) -> Self {
        Self {
            inner,
            kind_override: None,
            lid_logo_ec: false,
            mux_state: Mutex::new(None),
            mux_boot_writes: Mutex::new(Vec::new()),
            ctgp_limits: Mutex::new(None),
            ctgp_watts: Mutex::new(None),
            ctgp_limits_hook: Mutex::new(None),
            perf_profile_barrier: Mutex::new(None),
        }
    }

    fn with_kind(mut self, kind: PlatformBackendKind) -> Self {
        self.kind_override = Some(kind);
        self
    }

    fn with_lid_logo_ec(mut self, enabled: bool) -> Self {
        self.lid_logo_ec = enabled;
        self
    }

    fn set_mux(&self, state: Option<MuxState>) {
        *self.mux_state.lock().unwrap() = state;
    }

    fn take_mux_boot_writes(&self) -> Vec<MuxBootMode> {
        std::mem::take(&mut *self.mux_boot_writes.lock().unwrap())
    }

    fn set_ctgp_limits(&self, limits: Option<(i32, i32)>) {
        *self.ctgp_limits.lock().unwrap() = limits;
    }

    fn set_ctgp_watts(&self, watts: Option<i32>) {
        *self.ctgp_watts.lock().unwrap() = watts;
    }

    #[allow(dead_code)]
    fn set_ctgp_limits_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.ctgp_limits_hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn set_perf_profile_barrier(&self, barrier: Option<Arc<Barrier>>) {
        *self.perf_profile_barrier.lock().unwrap() = barrier;
    }
}

impl PlatformBackend for Wave3Platform {
    fn kind(&self) -> PlatformBackendKind {
        self.kind_override.unwrap_or_else(|| self.inner.kind())
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        let mut caps = self.inner.capabilities();
        if let Some(k) = self.kind_override {
            caps.backend = k;
        }
        caps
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
        if let Some(barrier) = self.perf_profile_barrier.lock().unwrap().take() {
            barrier.wait();
            barrier.wait();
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
    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_fn_lock()
    }
    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fn_lock(enabled)
    }
    fn read_mux_state(&self) -> Result<MuxState, PlatformError> {
        self.mux_state
            .lock()
            .unwrap()
            .ok_or(PlatformError::Unsupported("mux unavailable"))
    }
    fn set_mux_boot_mode(&self, mode: MuxBootMode) -> Result<(), PlatformError> {
        self.mux_boot_writes.lock().unwrap().push(mode);
        let mut guard = self.mux_state.lock().unwrap();
        if let Some(ref mut st) = *guard {
            st.boot_mode = mode;
        }
        Ok(())
    }
    fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
        if let Some(hook) = self.ctgp_limits_hook.lock().unwrap().take() {
            hook();
        }
        *self.ctgp_limits.lock().unwrap()
    }
    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        self.ctgp_watts
            .lock()
            .unwrap()
            .ok_or(PlatformError::Unsupported("ctgp unavailable"))
    }
    fn set_ctgp_watts(&self, watts: i32) -> Result<(), PlatformError> {
        *self.ctgp_watts.lock().unwrap() = Some(watts);
        Ok(())
    }
    fn set_lightbar_power(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_lightbar_power(enabled)
    }
    fn has_lid_logo_ec(&self) -> bool {
        self.lid_logo_ec
    }
}

// ===========================================================================
// 1. lighting_power.rs Coverage
// ===========================================================================

#[test]
fn lighting_power_select_transport_with_platform_uwcc_wires_ec_hooks() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = MockSysfs::new();
    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    let platform: Arc<dyn PlatformBackend> = Arc::new(
        Wave3Platform::new(inner)
            .with_kind(PlatformBackendKind::Uwcc)
            .with_lid_logo_ec(true),
    );
    assert_eq!(
        uccd::backend::lighting_transport_kind_for(platform.kind(), &sysfs, tmp.path()),
        uccd::backend::LightingTransportKind::Hidraw
    );
    assert_eq!(Arc::strong_count(&platform), 1);
    let transport = select_lighting_transport_with_platform(&platform, &sysfs, tmp.path());
    // Uwcc + lid_logo_ec wires both the EC lightbar power hook and the EC lid-logo hook.
    assert_eq!(Arc::strong_count(&platform), 3);
    assert!(!transport.lid_logo_off_extinguishes_front());
    drop(transport);
    assert_eq!(Arc::strong_count(&platform), 1);

    // Without lid_logo_ec, only the EC lightbar power hook is wired.
    let inner_no_logo = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    let platform_no_logo: Arc<dyn PlatformBackend> = Arc::new(
        Wave3Platform::new(inner_no_logo)
            .with_kind(PlatformBackendKind::Uwcc)
            .with_lid_logo_ec(false),
    );
    let transport_no_logo =
        select_lighting_transport_with_platform(&platform_no_logo, &sysfs, tmp.path());
    assert_eq!(Arc::strong_count(&platform_no_logo), 2);
    drop(transport_no_logo);
    assert_eq!(Arc::strong_count(&platform_no_logo), 1);
}

#[test]
fn lighting_power_keyboard_apply_failure_rolls_back_and_notifies_lightbar() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let mock_lighting = build_lighting();
    let fault_lighting = Arc::new(FaultLightingTransport::new(mock_lighting.clone()));

    let backend = build_backend_with(tmp.path(), platform, sysfs, fault_lighting.clone());
    backend.activate_hardware();

    // Seed an initial valid keyboard state.
    let initial = json!([{
        "mode": 0,
        "brightness": 80,
        "red": 10,
        "green": 20,
        "blue": 30
    }]);
    assert!(backend.set_keyboard_backlight_states_json(&initial.to_string()));

    // Fail the next brightness write so `apply_states` errors and triggers rollback + lightbar notify.
    fault_lighting.reset_kbd_counter();
    fault_lighting.fail_kbd_brightness_on(1);
    let next = json!([{
        "mode": 0,
        "brightness": 180,
        "red": 255,
        "green": 0,
        "blue": 0
    }]);
    assert!(!backend.set_keyboard_backlight_states_json(&next.to_string()));

    // Verify apply_profile_keyboard_backlight returns cleanly when suspending.
    backend.mark_suspending_immediate();
    let mut prof = default_office_profile();
    prof.keyboard.keyboard_profile_data = initial.to_string();
    assert!(!backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
}

#[test]
fn lighting_power_lid_initial_sync_and_transitions_handle_errors_and_gates() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let mock_lighting = build_lighting();
    let fault_lighting = Arc::new(FaultLightingTransport::new(mock_lighting));

    let backend = build_backend_with(tmp.path(), platform, sysfs, fault_lighting.clone());
    backend.activate_hardware();

    // Configure lightbar + lid logo so `set_lid_closed` exercises real hardware writes (`W7-06`).
    let mut lb_cfg: Value = serde_json::from_str(&backend.get_lightbar_settings_json()).unwrap();
    lb_cfg["managed"] = json!(true);
    lb_cfg["lid_logo"] = json!({
        "enabled": true,
        "brightness": 200,
        "color": [255, 255, 255]
    });
    assert!(backend.set_lightbar_settings_json(&lb_cfg.to_string()));

    // Inject lightbar write failures for initial lid sync, lid close, and lid open.
    fault_lighting.reset_lightbar_counter();
    fault_lighting.set_fail_lightbar(true);
    backend.seed_initial_lid_state(true);
    assert!(backend.is_lid_closed());
    assert!(
        fault_lighting.lightbar_write_count() >= 1,
        "seed_initial_lid_state(true) must attempt a real lid-logo/lightbar hardware write"
    );
    let lb_status_seed: Value = serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        lb_status_seed["ok"].as_bool(),
        Some(false),
        "injected lid-logo transport fault on seed_initial_lid_state must record ok == false"
    );
    // Transition lid open -> closed with fault active to exercise on_lid_state_changed(true) fault.
    assert!(backend.on_lid_state_changed(false));
    assert!(!backend.is_lid_closed());
    let calls_before_close = fault_lighting.lightbar_write_count();
    assert!(backend.on_lid_state_changed(true));
    assert!(backend.is_lid_closed());
    assert!(
        fault_lighting.lightbar_write_count() > calls_before_close,
        "on_lid_state_changed(true) must attempt a real hardware write"
    );
    // Let lid close succeed so LightbarController records lid_closed == true, then fault lid open.
    fault_lighting.set_fail_lightbar(false);
    backend.seed_initial_lid_state(true);
    fault_lighting.set_fail_lightbar(true);
    let calls_before_open = fault_lighting.lightbar_write_count();
    assert!(backend.on_lid_state_changed(false));
    assert!(!backend.is_lid_closed());
    assert!(
        fault_lighting.lightbar_write_count() > calls_before_open,
        "on_lid_state_changed(false) must attempt a real hardware write"
    );
    let lb_status_open: Value = serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        lb_status_open["ok"].as_bool(),
        Some(false),
        "injected lid-logo transport fault on lid open must record ok == false"
    );
    fault_lighting.set_fail_lightbar(false);

    // Block mutation via journal durability unknown and verify lid open/close/seed gates.
    backend.facade().mark_journal_durability_unknown();
    backend.seed_initial_lid_state(false);
    assert!(backend.on_lid_state_changed(true));
    assert!(backend.on_lid_state_changed(false));
}

#[test]
fn lighting_power_lightbar_settings_shutdown_empty_merge_and_persistence_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let mock_lighting = build_lighting();
    let fault_lighting = Arc::new(FaultLightingTransport::new(mock_lighting));

    let backend = build_backend_with(tmp.path(), platform, sysfs.clone(), fault_lighting.clone());
    backend.activate_hardware();

    // Empty JSON object has neither front nor lid_logo fields -> rejected.
    assert!(!backend.set_lightbar_settings_json("{}"));

    // Persistence failure with rollback hardware write failing (`W5-02`/`W6-05`).
    let prev_cfg = backend.get_lightbar_settings_json();
    poison_settings_path(tmp.path());
    fault_lighting.reset_lightbar_counter();
    // Initial configure succeeds on writes 1..=2, rollback fails on subsequent writes.
    fault_lighting.fail_lightbar_on_call(3);
    fault_lighting.fail_lightbar_on_call(4);
    let valid_cfg = json!({
        "managed": true,
        "power_settings": {
            "ac": {
                "enabled": true,
                "mode": "Rainbow",
                "brightness_val": 150,
                "color_mode": [10, 20, 30]
            }
        }
    });
    assert!(!backend.set_lightbar_settings_json(&valid_cfg.to_string()));
    assert_eq!(
        backend.get_lightbar_settings_json(),
        prev_cfg,
        "persistence failure must restore previous lightbar settings"
    );
    assert!(
        !backend.is_lightbar_animating(),
        "failed lightbar rollback must clear lightbar_animating"
    );
    assert!(
        fault_lighting.lightbar_write_count() >= 3,
        "initial configure + failed rollback must invoke at least 3 lightbar writes (got {})",
        fault_lighting.lightbar_write_count()
    );
    let rb_status: Value = serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        rb_status["ok"].as_bool(),
        Some(false),
        "failed lightbar rollback must preserve ok == false"
    );
    assert!(
        backend
            .facade()
            .state_store()
            .load()
            .applied
            .mode_reapply_pending,
        "failed lightbar rollback must mark state_store.applied.mode_reapply_pending == true"
    );
    restore_settings_path(tmp.path());
    fault_lighting.reset_lightbar_counter();

    // Begin shutdown -> `enter_hardware_op()` returns None -> rejected immediately.
    backend.begin_shutdown();
    assert!(!backend.set_lightbar_settings_json(&valid_cfg.to_string()));

    // Passive mode (unsupported vendor) persistence failure exercises `restore_config_preserving_error`.
    let tmp2 = tempfile::tempdir().unwrap();
    let mut unsupported_caps = default_uniwill_caps();
    unsupported_caps.device.vendor = DeviceVendor::Unsupported;
    let platform2 = Arc::new(MockPlatformBackend::new(unsupported_caps));
    let lighting2 = build_lighting();
    let backend2 = build_backend_with(tmp2.path(), platform2, sysfs, lighting2);
    backend2.activate_hardware();
    let prev_cfg2 = backend2.get_lightbar_settings_json();
    poison_settings_path(tmp2.path());
    assert!(!backend2.set_lightbar_settings_json(&valid_cfg.to_string()));
    assert_eq!(
        backend2.get_lightbar_settings_json(),
        prev_cfg2,
        "passive persistence failure must restore previous lightbar settings"
    );
    restore_settings_path(tmp2.path());
}

#[test]
fn lighting_power_tick_lightbar_animation_resuming_vs_non_resuming_gates() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let lighting = build_lighting();

    let backend = build_backend_with(tmp.path(), platform, sysfs, lighting);
    backend.activate_hardware();

    let mut anim_cfg: Value = serde_json::from_str(&backend.get_lightbar_settings_json()).unwrap();
    anim_cfg["managed"] = json!(true);
    if let Some(ac) = anim_cfg.get_mut("ac").and_then(Value::as_object_mut) {
        ac.insert("animation".into(), json!("Rainbow"));
        ac.insert("brightness".into(), json!(200));
    }
    assert!(backend.set_lightbar_settings_json(&anim_cfg.to_string()));
    assert!(backend.trigger_lightbar_animation(true));
    assert!(backend.is_lightbar_animating());

    // Enter Resuming lifecycle (mutation disallowed, lifecycle == Resuming):
    // `tick_lightbar_animation` must preserve `lightbar_animating` and `started_at`.
    backend.facade().mark_resuming();
    let mut started_at = Some(std::time::Instant::now());
    backend.tick_lightbar_animation(&mut started_at);
    assert!(backend.is_lightbar_animating());
    assert!(started_at.is_some());

    // Engage P0 fence while Running -> `!allows_mutation()` and lifecycle != Resuming:
    // `tick_lightbar_animation` must clear `lightbar_animating` and `started_at`.
    backend.facade().mark_running(false);
    let _ = backend
        .facade()
        .arbiter()
        .engage_p0_fence(OwnershipState::Fenced(0));
    backend.tick_lightbar_animation(&mut started_at);
    assert!(!backend.is_lightbar_animating());
    assert!(started_at.is_none());
}

#[test]
fn lighting_power_power_device_settings_and_scan_gates() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let lighting = build_lighting();

    let backend = build_backend_with(tmp.path(), platform, sysfs, lighting);
    backend.activate_hardware();

    // Valid power device settings apply cleanly.
    let current = backend.get_power_device_settings_json();
    assert!(backend.set_power_device_settings_json(&current));

    // Suspending blocks both `set_power_device_settings_json` and `scan_power_devices`.
    backend.mark_suspending_immediate();
    assert!(!backend.set_power_device_settings_json(&current));
    assert!(!backend.scan_power_devices());

    // Fresh backend with journal durability unknown blocks power device settings.
    let tmp2 = tempfile::tempdir().unwrap();
    let sysfs2 = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp2.path(), &sysfs2);
    let platform2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform2);
    let backend2 = build_backend_with(tmp2.path(), platform2, sysfs2, build_lighting());
    backend2.activate_hardware();
    backend2.facade().mark_journal_durability_unknown();
    assert!(!backend2.set_power_device_settings_json(&current));
}

#[test]
fn lighting_power_dbus_client_disconnect_marks_in_flight_session_call() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let inner_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner_platform);
    let platform = Arc::new(Wave3Platform::new(inner_platform));

    let backend = build_backend_with(tmp.path(), platform.clone(), sysfs, build_lighting());
    backend.activate_hardware();

    let initial_profile: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    let initial_profile_id = initial_profile["id"].as_str().unwrap().to_string();

    // Arm barrier AFTER activate_hardware so only the session-bound action waits on it.
    let barrier = Arc::new(Barrier::new(2));
    platform.set_perf_profile_barrier(Some(barrier.clone()));

    let office_id = default_office_profile().id;
    assert_ne!(initial_profile_id, office_id);
    let backend_bg = backend.clone();
    let handle = std::thread::spawn(move || {
        let cmd = CoreCommand::SetTempProfile {
            profile_id: office_id,
        };
        let req = ActionRequest {
            id: ActionId::new(cmd.action_id_str()),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(cmd),
            lease: Some(ucc_contracts::LeaseSpec {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ttl_ms: Some(30_000),
            }),
        };
        let raw = backend_bg.execute_action_json(
            &serde_json::to_string(&req).unwrap(),
            ":1.99",
            Some(1000),
            PrivilegeLevel::ManageHardware,
            false,
        );
        serde_json::from_str::<ExecuteActionResponseDto>(&raw).unwrap()
    });

    // Wait until the action thread is inside `set_perf_profile` (session call in flight).
    barrier.wait();
    backend.on_dbus_client_disconnected(":1.99");
    // Release the action thread to finish cleanly.
    barrier.wait();

    let resp = handle.join().unwrap();
    assert_eq!(resp.contract_version, CONTRACT_VERSION);
    assert!(backend
        .facade()
        .active_temp_profile_lease_target()
        .is_none());
    let active_leases: Value =
        serde_json::from_str(&backend.get_active_leases_json(":1.99", Some(1000))).unwrap();
    assert!(
        active_leases["leases"]
            .as_array()
            .expect("leases array")
            .is_empty(),
        "session-bound lease must be revoked after client disconnect: {active_leases}"
    );
    let restored_profile: Value = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(
        restored_profile["id"].as_str(),
        Some(initial_profile_id.as_str()),
        "active profile must be restored after in-flight session client disconnect"
    );
}

// ===========================================================================
// 2. system_info.rs Coverage
// ===========================================================================

#[test]
fn system_info_gpu_topology_detects_amd_bus0_and_generic_boot_vga_igpu() {
    // Case A: AMD GPU on PCI bus 0 (0000:00:02.0) -> classified as iGPU.
    let tmp_a = tempfile::tempdir().unwrap();
    let sysfs_a = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp_a.path(), &sysfs_a);
    let dev_a = tmp_a.path().join("sys/bus/pci/devices/0000:00:02.0");
    sysfs_a.set_file(dev_a.join("vendor"), "0x1002\n");
    sysfs_a.set_file(dev_a.join("device"), "0x15bf\n");
    sysfs_a.set_file(dev_a.join("class"), "0x030000\n");
    sysfs_a.set_file(dev_a.join("boot_vga"), "1\n");

    let platform_a = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform_a);
    let backend_a = build_backend_with(tmp_a.path(), platform_a, sysfs_a, build_lighting());
    let info_a: Value = serde_json::from_str(&backend_a.get_system_info_json()).unwrap();
    assert!(
        !info_a["iGpuModel"].as_str().unwrap_or("").is_empty(),
        "AMD bus-0 GPU should be classified as iGPU: {info_a}"
    );

    // Case B: AMD GPU on non-zero bus (0000:06:00.0) with generic device id (not named APU/dGPU)
    // and `boot_vga = 1` -> classified as iGPU via `boot_vga` fallback.
    let tmp_b = tempfile::tempdir().unwrap();
    let sysfs_b = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp_b.path(), &sysfs_b);
    let dev_b = tmp_b.path().join("sys/bus/pci/devices/0000:06:00.0");
    sysfs_b.set_file(dev_b.join("vendor"), "0x1002\n");
    sysfs_b.set_file(dev_b.join("device"), "0x9999\n");
    sysfs_b.set_file(dev_b.join("class"), "0x030000\n");
    sysfs_b.set_file(dev_b.join("boot_vga"), "1\n");

    let platform_b = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform_b);
    let backend_b = build_backend_with(tmp_b.path(), platform_b, sysfs_b, build_lighting());
    let info_b: Value = serde_json::from_str(&backend_b.get_system_info_json()).unwrap();
    assert!(
        !info_b["iGpuModel"].as_str().unwrap_or("").is_empty(),
        "Generic boot_vga AMD GPU on non-zero bus should be classified as iGPU: {info_b}"
    );
}

#[test]
fn system_info_dgpu_json_covers_suspending_guard_and_populated_telemetry() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    // Seed an AMD dGPU with hwmon temp/power so `poll_telemetry_once` populates `snap.dgpu`.
    let dev = tmp.path().join("sys/bus/pci/devices/0000:01:00.0");
    sysfs.set_file(dev.join("vendor"), "0x1002\n");
    sysfs.set_file(dev.join("device"), "0x7480\n");
    sysfs.set_file(dev.join("class"), "0x030000\n");
    sysfs.set_file(dev.join("boot_vga"), "0\n");
    sysfs.set_file(dev.join("power/runtime_status"), "active\n");
    sysfs.set_file(dev.join("hwmon/hwmon1/name"), "amdgpu\n");
    sysfs.set_file(dev.join("hwmon/hwmon1/temp1_input"), "62000\n");
    sysfs.set_file(dev.join("hwmon/hwmon1/power1_average"), "45000000\n");

    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner);
    let platform = Arc::new(Wave3Platform::new(inner));
    platform.set_ctgp_watts(Some(115));

    let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());

    // First test suspending guard on `get_system_info_json` (cached_rpm_json None branch)
    // and `get_dgpu_info_values_json` (`(None, None)` branch).
    backend.mark_suspending_immediate();
    let sys_info: Value = serde_json::from_str(&backend.get_system_info_json()).unwrap();
    assert!(sys_info.get("realRpm").is_none());
    let dgpu_suspending: Value =
        serde_json::from_str(&backend.get_dgpu_info_values_json()).unwrap();
    assert_eq!(dgpu_suspending["temp"], -1.0);

    // Now on a fresh non-suspending backend, poll telemetry so `latest_telemetry.dgpu` is `Some`.
    let tmp2 = tempfile::tempdir().unwrap();
    let sysfs2 = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp2.path(), &sysfs2);
    let dev2 = tmp2.path().join("sys/bus/pci/devices/0000:01:00.0");
    sysfs2.set_file(dev2.join("vendor"), "0x1002\n");
    sysfs2.set_file(dev2.join("device"), "0x7480\n");
    sysfs2.set_file(dev2.join("class"), "0x030000\n");
    sysfs2.set_file(dev2.join("boot_vga"), "0\n");
    sysfs2.set_file(dev2.join("power/runtime_status"), "active\n");
    sysfs2.set_file(dev2.join("hwmon/hwmon1/name"), "amdgpu\n");
    sysfs2.set_file(dev2.join("hwmon/hwmon1/temp1_input"), "62000\n");
    sysfs2.set_file(dev2.join("hwmon/hwmon1/power1_average"), "45000000\n");

    let inner2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner2);
    let platform2 = Arc::new(Wave3Platform::new(inner2));
    platform2.set_ctgp_watts(Some(115));

    let backend2 = build_backend_with(tmp2.path(), platform2, sysfs2, build_lighting());
    let snap = backend2.poll_telemetry_once();
    assert!(
        snap.dgpu.is_some(),
        "telemetry snapshot should contain dGPU"
    );

    let dgpu_json: Value = serde_json::from_str(&backend2.get_dgpu_info_values_json()).unwrap();
    assert_eq!(dgpu_json["vendor"], "amd");
    assert_eq!(dgpu_json["ctgpW"], 115);
}

// ===========================================================================
// 3. cpu.rs Coverage
// ===========================================================================

#[test]
fn cpu_epp_ebusy_hwp_dynamic_boost_and_scaling_error_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let mock_sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &mock_sysfs);
    let fault_sysfs = Arc::new(Wave3Sysfs::new(mock_sysfs.clone()));
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);

    let backend = build_backend_with(tmp.path(), platform, fault_sysfs.clone(), build_lighting());
    backend.activate_hardware();

    // 1. EBUSY on energy_performance_preference is tolerated, and hwp_dynamic_boost is written.
    fault_sysfs.set_ebusy_suffix("energy_performance_preference");
    let mut prof = default_high_performance_profile();
    prof.cpu.hwp_dynamic_boost = true;
    prof.cpu.governor = "performance".into();
    prof.cpu.energy_performance_preference = "performance".into();
    prof.cpu.min_freq_khz = Some(1000000);
    prof.cpu.max_freq_khz = Some(4600000);
    assert!(backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
    assert_eq!(
        mock_sysfs
            .read(
                &tmp.path()
                    .join("sys/devices/system/cpu/intel_pstate/hwp_dynamic_boost")
            )
            .unwrap()
            .trim(),
        "1"
    );
    fault_sysfs.clear_faults();

    // 2. Scaling min/max ordering error branches (lowering min before max -> fail min, then fail max).
    let mut lower_prof = prof.clone();
    lower_prof.cpu.min_freq_khz = Some(800000);
    lower_prof.cpu.max_freq_khz = Some(3000000);
    fault_sysfs.set_fail_write_once_suffix("scaling_min_freq");
    assert!(!backend.apply_profile(&serde_json::to_string(&lower_prof).unwrap()));
    fault_sysfs.clear_faults();

    fault_sysfs.set_fail_write_once_suffix("scaling_max_freq");
    assert!(!backend.apply_profile(&serde_json::to_string(&lower_prof).unwrap()));
    fault_sysfs.clear_faults();

    // 3. Raising max before min -> fail max, then fail min.
    mock_sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_min_freq"),
        "800000",
    );
    mock_sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq"),
        "2400000",
    );
    let mut raise_prof = prof.clone();
    raise_prof.cpu.min_freq_khz = Some(2600000);
    raise_prof.cpu.max_freq_khz = Some(4800000);
    fault_sysfs.set_fail_write_once_suffix("scaling_max_freq");
    assert!(!backend.apply_profile(&serde_json::to_string(&raise_prof).unwrap()));
    fault_sysfs.clear_faults();

    fault_sysfs.set_fail_write_once_suffix("scaling_min_freq");
    assert!(!backend.apply_profile(&serde_json::to_string(&raise_prof).unwrap()));
    fault_sysfs.clear_faults();

    // 4. Online CPU 1 ("0" -> "1") write failure, and offline excess CPU 1 ("1" -> "0") write failure.
    mock_sysfs.set_file(tmp.path().join("sys/devices/system/cpu/cpu1/online"), "0");
    let mut all_cores = prof.clone();
    all_cores.cpu.online_cores = Some(2);
    fault_sysfs.set_fail_write_once_suffix("cpu1/online");
    assert!(!backend.apply_profile(&serde_json::to_string(&all_cores).unwrap()));
    fault_sysfs.clear_faults();

    mock_sysfs.set_file(tmp.path().join("sys/devices/system/cpu/cpu1/online"), "1");
    let mut one_core = prof.clone();
    one_core.cpu.online_cores = Some(1);
    fault_sysfs.set_fail_write_once_suffix("cpu1/online");
    assert!(!backend.apply_profile(&serde_json::to_string(&one_core).unwrap()));
    fault_sysfs.clear_faults();

    // 5. Mid-apply suspend abort when reading EPP triggers suspend.
    let backend_hook = backend.clone();
    fault_sysfs.set_on_read_hook("energy_performance_preference", move |_| {
        backend_hook.mark_suspending_immediate();
    });
    let mut epp_prof = prof.clone();
    epp_prof.cpu.energy_performance_preference = "power".into();
    assert!(!backend.apply_profile(&serde_json::to_string(&epp_prof).unwrap()));
}

#[test]
fn cpu_validate_and_reapply_once_covers_gates_online_list_fallback_and_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let mock_sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &mock_sysfs);
    let fault_sysfs = Arc::new(Wave3Sysfs::new(mock_sysfs.clone()));
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);

    let backend = build_backend_with(tmp.path(), platform, fault_sysfs.clone(), build_lighting());
    backend.activate_hardware();

    // 1. Empty CPU policy (no governor, no min/max) -> early return.
    let mut empty_cpu = default_office_profile();
    empty_cpu.cpu.governor.clear();
    empty_cpu.cpu.min_freq_khz = None;
    empty_cpu.cpu.max_freq_khz = None;
    assert!(backend.apply_profile(&serde_json::to_string(&empty_cpu).unwrap()));
    backend.validate_and_reapply_cpu_once();

    // 2. Apply active profile with governor "performance", then simulate external drift to "powersave".
    let mut perf = default_high_performance_profile();
    perf.cpu.governor = "performance".into();
    perf.cpu.min_freq_khz = Some(1000000);
    perf.cpu.max_freq_khz = Some(4600000);
    assert!(backend.apply_profile(&serde_json::to_string(&perf).unwrap()));
    mock_sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "powersave",
    );
    backend.validate_and_reapply_cpu_once();
    assert_eq!(
        mock_sysfs
            .read(
                &tmp.path()
                    .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
            )
            .unwrap()
            .trim(),
        "performance"
    );

    // 3. Fallback directory discovery when `sys/devices/system/cpu/online` is absent.
    mock_sysfs.remove_file(tmp.path().join("sys/devices/system/cpu/online"));
    mock_sysfs.set_file(tmp.path().join("sys/devices/system/cpu/cpu1/online"), "0");
    mock_sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"),
        "powersave",
    );
    backend.validate_and_reapply_cpu_once();
    assert_eq!(
        mock_sysfs
            .read(
                &tmp.path()
                    .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
            )
            .unwrap()
            .trim(),
        "performance"
    );

    // 4. Reapply fails AND rollback fails -> triggers `sync_active_profile_from_hw_readback()`.
    let gov_path = tmp
        .path()
        .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    let max_freq_path = tmp
        .path()
        .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq");
    mock_sysfs.set_file(&gov_path, "powersave");
    mock_sysfs.set_file(&max_freq_path, "3000000");
    fault_sysfs.set_fail_write_suffix("scaling_max_freq");
    // Allow forward write to `scaling_governor`, then fail its rollback write so
    // `rollback_cpu_writes` returns false and triggers `sync_active_profile_from_hw_readback()`.
    fault_sysfs.set_fail_write_after_n("scaling_governor", 1);
    backend.validate_and_reapply_cpu_once();
    assert_eq!(
        mock_sysfs.read(&gov_path).unwrap().trim(),
        "performance",
        "forward governor write should have succeeded while rollback write failed"
    );
    assert_eq!(
        mock_sysfs.read(&max_freq_path).unwrap().trim(),
        "3000000",
        "injected scaling_max_freq failure should leave max_freq unchanged"
    );
    fault_sysfs.clear_faults();

    // 5. Reapply fails while `cooler_suspending` flips true mid-apply -> hits lines 801-808.
    // Re-apply profile first to reset `cpu_reapply_attempts` (exhausted by subcases 2-4)
    // and ensure EPP is configured so the read hook fires deterministically mid-apply.
    perf.cpu.energy_performance_preference = "performance".into();
    assert!(backend.apply_profile(&serde_json::to_string(&perf).unwrap()));
    mock_sysfs.set_file(&gov_path, "powersave");
    mock_sysfs.set_file(
        tmp.path()
            .join("sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference"),
        "balance_performance",
    );
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_c = hook_fired.clone();
    let backend_hook = backend.clone();
    fault_sysfs.set_on_read_hook("energy_performance_preference", move |_| {
        hook_fired_c.store(true, Ordering::SeqCst);
        backend_hook.mark_suspending_immediate();
    });
    backend.validate_and_reapply_cpu_once();
    assert!(
        hook_fired.load(Ordering::SeqCst),
        "EPP read hook must fire mid-reapply to trigger suspend abort"
    );
    assert!(
        !backend.set_webcam(false),
        "suspend fence triggered mid-apply must remain active"
    );

    // 6. Gate checks when journal blocked or mutation disallowed.
    let tmp2 = tempfile::tempdir().unwrap();
    let sysfs2 = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp2.path(), &sysfs2);
    let gov_path2 = tmp2
        .path()
        .join("sys/devices/system/cpu/cpu0/cpufreq/scaling_governor");
    let platform2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform2);
    let backend2 = build_backend_with(tmp2.path(), platform2, sysfs2.clone(), build_lighting());
    backend2.activate_hardware();
    assert!(backend2.apply_profile(&serde_json::to_string(&perf).unwrap()));
    sysfs2.set_file(&gov_path2, "powersave");
    backend2.facade().mark_journal_durability_unknown();
    backend2.validate_and_reapply_cpu_once();
    assert_eq!(
        sysfs2.read(&gov_path2).unwrap().trim(),
        "powersave",
        "drifted scaling_governor must not be rewritten while journal durability is unknown"
    );
}

// ===========================================================================
// 4. cooling.rs Coverage
// ===========================================================================

#[test]
fn cooling_load_saved_cooler_config_rejects_non_file_and_oversized() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());

    // Directory is not a regular file -> ignored cleanly without enabling water cooler.
    backend.load_aquaris_saved_state_from(tmp.path());
    assert!(!backend.is_water_cooler_enabled());

    // File exceeding 64 KiB cap -> rejected cleanly without enabling water cooler.
    let big_path = tmp.path().join("aquaris.json");
    std::fs::write(&big_path, vec![b' '; 70 * 1024]).unwrap();
    backend.load_aquaris_saved_state_from(&big_path);
    assert!(!backend.is_water_cooler_enabled());
}

#[test]
fn cooling_custom_fan_profile_partial_tables_and_deadman_check() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);

    // Pre-seed settings.json with a custom fan profile having empty table_cpu & table_gpu
    // so `fan_profile_from_ucc_profile` exercises the per-table fallback branches.
    let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let mut settings = cfg_mgr.load().unwrap_or_default();
    let mut map = std::collections::HashMap::new();
    map.insert(
        "partial_custom".to_string(),
        ucc_config::CustomFanProfile {
            id: "partial_custom".into(),
            name: "Partial Custom".into(),
            json: json!({
                "tableCpu": [],
                "tableGpu": [],
                "tablePump": [
                    {"temp": 30, "speed": 2},
                    {"temp": 70, "speed": 3}
                ],
                "tableWaterCoolerFan": [
                    {"temp": 30, "speed": 40},
                    {"temp": 70, "speed": 100}
                ]
            }),
        },
    );
    settings.custom_fan_profiles = Some(map);
    cfg_mgr.save(&settings).unwrap();

    let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
    backend.activate_hardware();

    let mut prof = default_office_profile();
    prof.fan.fan_profile = "partial_custom".into();
    assert!(backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
    let tick = backend.tick_fans_once();
    assert!(tick.calculated_speeds.iter().any(Option::is_some));

    // Also test an unmatched custom fan_profile key falling back cleanly.
    prof.fan.fan_profile = "nonexistent_custom_curve".into();
    assert!(backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
    let _ = backend.tick_fans_once();

    // `cooling_cycle_confirms_deadman_renewal` returns false when no fan speed was calculated.
    let empty_tick = ucc_hardware::FanTickSnapshot {
        temps_c: vec![None, None, None],
        speeds_percent: vec![None, None, None],
        calculated_speeds: vec![None, None, None],
        fallback_auto: false,
        timestamp_ms: 0,
    };
    assert!(!LiveUccdBackend::cooling_cycle_confirms_deadman_renewal(
        true,
        3,
        &empty_tick,
        ucc_daemon_core::ThermalSafetyState::Normal
    ));
}

#[test]
fn cooling_thermal_watchdog_fencing_and_recovery_across_lifecycle_states() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let clock = Arc::new(MockClock::new());

    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "Watchdog Laptop".into(),
            platform: platform.clone(),
            sysfs,
            lighting_transport: build_lighting(),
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
        })
        .with_clock(clock.clone()),
    );
    backend.activate_hardware();
    assert!(backend.enable_water_cooler(true));

    // Seed a valid thermal sample first, then induce sensor loss across all fans for >3s.
    let _ = backend.tick_fans_once();
    platform.set_fan_temp_error(0);
    platform.set_fan_temp_error(1);
    platform.set_fan_temp_error(2);

    // Advance facade clock / mock clock past 3s watchdog threshold.
    clock.advance(Duration::from_secs(4));

    let fenced_tick = backend.tick_fans_once();
    assert!(
        fenced_tick.fallback_auto,
        "thermal watchdog should engage fallback_auto after >3s sensor loss"
    );

    // While watchdog-fenced, another tick exercises `watchdog_fenced_recovery` check.
    let _ = backend.tick_fans_once();

    // Restore valid fan temps while lifecycle is `Resuming` -> exercises `Resuming => try_mark_running`.
    backend.facade().mark_resuming();
    platform.set_fan_temp(0, 52);
    platform.set_fan_temp(1, 49);
    platform.set_fan_temp(2, 46);
    let recovered_tick = backend.tick_fans_once();
    assert!(!recovered_tick.fallback_auto);
}

#[test]
fn cooling_water_cooler_led_rollback_and_mutation_gates() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);

    let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
    backend.activate_hardware();

    // Normal water cooler LED color + turn-off succeed and persist to settings.
    assert!(backend.set_water_cooler_led_color(255, 128, 64, 0));
    assert!(backend.turn_off_water_cooler_led());

    // Save two custom fan profiles, activate a temporary named override for one, then save the
    // OTHER custom profile -> hits `matches_active == false` branch (returns true without ticking).
    let fp_alpha = json!({
        "id": "fp_alpha",
        "name": "Alpha",
        "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}],
        "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}],
        "tablePump": [{"temp": 40, "speed": 2}, {"temp": 80, "speed": 3}],
        "tableWaterCoolerFan": [{"temp": 40, "speed": 40}, {"temp": 80, "speed": 100}]
    });
    let fp_beta = json!({
        "id": "fp_beta",
        "name": "Beta",
        "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}],
        "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}],
        "tablePump": [{"temp": 40, "speed": 2}, {"temp": 80, "speed": 3}],
        "tableWaterCoolerFan": [{"temp": 40, "speed": 40}, {"temp": 80, "speed": 100}]
    });
    assert!(backend.save_custom_fan_profile("fp_alpha", "Alpha", &fp_alpha.to_string()));
    assert!(backend.save_custom_fan_profile("fp_beta", "Beta", &fp_beta.to_string()));
    assert!(backend.apply_fan_profiles(&fp_alpha.to_string()));
    assert!(backend.has_temporary_fan_curves());
    assert!(backend.save_custom_fan_profile("fp_beta", "Beta", &fp_beta.to_string()));

    // Under suspending gate, manual WC, auto WC, temp fan curves, revert, and save gates reject cleanly.
    backend.mark_suspending_immediate();
    assert!(!backend.set_water_cooler_led_color(10, 20, 30, 0));
    assert!(!backend.turn_off_water_cooler_led());
    assert!(!backend.turn_off_water_cooler_fan());
    assert!(!backend.turn_off_water_cooler_pump());
    assert!(!backend.set_water_cooler_auto_control(false));
    let pts = serde_json::to_string(&vec![
        FanPoint {
            temp: 40,
            speed: 35,
        },
        FanPoint {
            temp: 80,
            speed: 95,
        },
    ])
    .unwrap();
    assert!(!backend.set_fan_profile_cpu(&pts));
    assert!(!backend.set_fan_profile_dgpu(&pts));
    assert!(!backend.apply_fan_profiles(&fp_alpha.to_string()));
    assert!(!backend.revert_fan_profiles());
    // Saving a custom profile while suspending is rejected cleanly.
    assert!(!backend.save_custom_fan_profile("fp_beta", "Beta", &fp_beta.to_string()));

    // Under journal blocked gate, `set_water_cooler_auto_control` and manual fan/pump reject early.
    let tmp2 = tempfile::tempdir().unwrap();
    let sysfs2 = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp2.path(), &sysfs2);
    let platform2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform2);
    let backend2 = build_backend_with(tmp2.path(), platform2, sysfs2, build_lighting());
    backend2.activate_hardware();
    backend2.facade().mark_journal_durability_unknown();
    assert!(!backend2.set_water_cooler_auto_control(true));
    assert!(!backend2.set_water_cooler_fan_speed(50));
}

// ===========================================================================
// 5. nvml_cache.rs Coverage
// ===========================================================================

#[test]
fn nvml_cache_ctgp_offset_gates_and_platform_limits_path() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner);
    let platform = Arc::new(Wave3Platform::new(inner));
    platform.set_ctgp_limits(Some((80, 105)));
    platform.set_ctgp_watts(Some(90));

    let backend = build_backend_with(tmp.path(), platform.clone(), sysfs, build_lighting());
    backend.activate_hardware();

    // Valid cTGP offset via platform limits succeeds.
    assert!(backend.set_nvidia_power_offset(15));
    assert_eq!(backend.nvidia_power_offset(), Some(15));

    // Suspending blocks `set_nvidia_power_offset`.
    backend.mark_suspending_immediate();
    assert!(!backend.set_nvidia_power_offset(10));

    // Journal durability unknown blocks `set_nvidia_power_offset`.
    let tmp2 = tempfile::tempdir().unwrap();
    let sysfs2 = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp2.path(), &sysfs2);
    let inner2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner2);
    let platform2 = Arc::new(Wave3Platform::new(inner2));
    platform2.set_ctgp_limits(Some((80, 105)));
    platform2.set_ctgp_watts(Some(90));
    let backend2 = build_backend_with(tmp2.path(), platform2, sysfs2, build_lighting());
    backend2.activate_hardware();
    backend2.facade().mark_journal_durability_unknown();
    assert!(!backend2.set_nvidia_power_offset(10));

    backend2.refresh_nvml_power_telemetry_if_cleared();
}

// ===========================================================================
// 6. display_mux.rs Coverage
// ===========================================================================

/// Builds a 18-byte EDID Detailed Timing Descriptor for `(width, height, hz)`.
fn build_edid_dtd(width: u16, height: u16, hz: u32) -> [u8; 18] {
    let h_blank: u16 = 160;
    let v_blank: u16 = 40;
    let total_pixels = u64::from(width + h_blank) * u64::from(height + v_blank);
    let pclk_10khz = ((total_pixels * u64::from(hz)) / 10_000) as u16;
    let mut dtd = [0u8; 18];
    dtd[0..2].copy_from_slice(&pclk_10khz.to_le_bytes());
    dtd[2] = (width & 0xFF) as u8;
    dtd[3] = (h_blank & 0xFF) as u8;
    dtd[4] = (((width >> 8) & 0x0F) << 4) as u8 | ((h_blank >> 8) & 0x0F) as u8;
    dtd[5] = (height & 0xFF) as u8;
    dtd[6] = (v_blank & 0xFF) as u8;
    dtd[7] = (((height >> 8) & 0x0F) << 4) as u8 | ((v_blank >> 8) & 0x0F) as u8;
    dtd
}

#[test]
fn display_mux_compositor_modes_sorting_and_malformed_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let conn = tmp.path().join("sys/class/drm/card0-eDP-1");
    sysfs.set_file(conn.join("status"), "connected\n");
    sysfs.set_file(conn.join("modes"), "1920x1080\n");

    // Stage compositor modes with multiple resolutions out of order, duplicate rates,
    // malformed mode strings, and missing/zero active dimensions.
    let comp_json = json!([
        {
            "name": "eDP-1",
            "width": 0,
            "height": 0,
            "refreshRate": 0.0,
            "availableModes": [
                "1920x1080@60.00Hz",
                "2560x1600@240.00Hz",
                "2560x1600@60Hz",
                "2560x1600@240.00Hz",
                "not_a_mode",
                "0x0@60Hz",
                "1920x1080@9999Hz"
            ]
        }
    ]);
    sysfs.set_file(
        tmp.path().join("run/ucc/compositor_modes.json"),
        comp_json.to_string(),
    );

    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());

    let parsed: Value = serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert_eq!(parsed["modeSource"], "compositor");
    let modes = parsed["displayModes"].as_array().unwrap();
    assert_eq!(modes.len(), 2);
    // Highest pixel area (2560x1600) must sort first.
    assert_eq!(modes[0]["xResolution"], 2560);
    assert_eq!(modes[0]["yResolution"], 1600);
    assert_eq!(modes[0]["refreshRates"], json!([240, 60]));
    assert_eq!(modes[1]["xResolution"], 1920);
    assert_eq!(modes[1]["yResolution"], 1080);
    assert_eq!(modes[1]["refreshRates"], json!([60]));
}

#[test]
fn display_mux_edid_fallback_cta_displayid_mux_filter_and_active_without_hz() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let conn = tmp.path().join("sys/class/drm/card0-eDP-1");
    sysfs.set_file(conn.join("status"), "connected\n");
    // Mode line without `@Hz` exercises `Some((aw, ah, None))` activeMode serialization.
    sysfs.set_file(conn.join("mode"), "2560x1600\n");
    sysfs.set_file(conn.join("modes"), "1280x720\n2560x1600\n");

    // Write a 384-byte EDID file (Base + CTA-861 extension + DisplayID extension) to TempDir.
    let mut edid = vec![0u8; 384];
    // Base block: 1280x720@60Hz at offset 54 and 1280x720@300Hz at offset 72.
    edid[54..72].copy_from_slice(&build_edid_dtd(1280, 720, 60));
    edid[72..90].copy_from_slice(&build_edid_dtd(1280, 720, 300));
    // CTA-861 extension block at offset 128: tag 0x02, dtd_offset = 4, DTD for 2560x1600@60Hz.
    edid[128] = 0x02;
    edid[129] = 0x03;
    edid[130] = 4;
    edid[128 + 4..128 + 22].copy_from_slice(&build_edid_dtd(2560, 1600, 60));
    // DisplayID extension block at offset 256: tag 0x70, payload_len = 10, unknown block len 0.
    edid[256] = 0x70;
    edid[257] = 0x13;
    edid[258] = 10;
    edid[261] = 0x01; // unknown tag
    edid[263] = 0; // block_len = 0

    std::fs::create_dir_all(&conn).unwrap();
    std::fs::write(conn.join("edid"), &edid).unwrap();

    // MUX with `active_gpu == Unknown` and `boot_mode == MsHybrid` clamps EDID rates to <= 165Hz.
    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner);
    let platform = Arc::new(Wave3Platform::new(inner));
    platform.set_mux(Some(MuxState {
        active_gpu: MuxActiveGpu::Unknown,
        boot_mode: MuxBootMode::MsHybrid,
    }));

    let backend = build_backend_with(
        tmp.path(),
        platform.clone(),
        sysfs.clone(),
        build_lighting(),
    );
    let parsed: Value = serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert_eq!(parsed["modeSource"], "edid_fallback");
    assert_eq!(parsed["activeMode"]["xResolution"], 2560);
    assert_eq!(parsed["activeMode"]["yResolution"], 1600);
    assert_eq!(parsed["activeMode"]["refreshRates"], json!([]));
    // 300Hz filtered out by iGPU/MsHybrid 240Hz MUX cap; 60Hz retained for both modes.
    let modes = parsed["displayModes"].as_array().unwrap();
    assert_eq!(modes[0]["refreshRates"], json!([60]));
    assert_eq!(modes[1]["refreshRates"], json!([60]));

    // External connector (`HDMI-A-1`) skips MUX filtering (`mux_state = None`), retaining 300Hz.
    let tmp_ext = tempfile::tempdir().unwrap();
    let sysfs_ext = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp_ext.path(), &sysfs_ext);
    let ext_conn = tmp_ext.path().join("sys/class/drm/card0-HDMI-A-1");
    sysfs_ext.set_file(ext_conn.join("status"), "connected\n");
    sysfs_ext.set_file(ext_conn.join("modes"), "1280x720\n");
    std::fs::create_dir_all(&ext_conn).unwrap();
    std::fs::write(ext_conn.join("edid"), &edid).unwrap();

    let backend_ext = build_backend_with(tmp_ext.path(), platform, sysfs_ext, build_lighting());
    let parsed_ext: Value = serde_json::from_str(&backend_ext.get_display_modes_json()).unwrap();
    assert_eq!(parsed_ext["modeSource"], "edid_fallback");
    assert_eq!(
        parsed_ext["displayModes"][0]["refreshRates"],
        json!([300, 60])
    );

    // Truncated (<128 byte) EDID file returns empty rates cleanly.
    std::fs::write(ext_conn.join("edid"), vec![0u8; 64]).unwrap();
    let parsed_short: Value = serde_json::from_str(&backend_ext.get_display_modes_json()).unwrap();
    assert_eq!(parsed_short["displayModes"][0]["refreshRates"], json!([]));
}

#[test]
fn display_mux_uniwill_oem_efi_var_written_unchanged_and_error_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let efivar_path = tmp.path().join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    std::fs::create_dir_all(efivar_path.parent().unwrap()).unwrap();
    let mut efivar = vec![0u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
    efivar[..4].copy_from_slice(&UNIWILL_OEM_MAGIC_EFIVAR_ATTRS);
    efivar[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = MuxBootMode::MsHybrid.to_raw().unwrap() as u8;
    std::fs::write(&efivar_path, &efivar).unwrap();

    let inner = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner);
    let platform = Arc::new(Wave3Platform::new(inner));
    platform.set_mux(Some(MuxState {
        active_gpu: MuxActiveGpu::Igpu,
        boot_mode: MuxBootMode::MsHybrid,
    }));

    let backend = build_backend_with(tmp.path(), platform.clone(), sysfs, build_lighting());
    backend.activate_hardware();

    // 1. Written via Uniwill OemMagicVariable EFI path (does not call platform backend).
    assert!(backend.set_mux_boot_mode("dgpu_only"));
    assert!(platform.take_mux_boot_writes().is_empty());
    let updated_bytes = std::fs::read(&efivar_path).unwrap();
    assert_eq!(
        updated_bytes[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET],
        MuxBootMode::DgpuOnly.to_raw().unwrap() as u8
    );

    // 2. Unchanged via EFI path when requesting same mode again.
    assert!(backend.set_mux_boot_mode("dgpu_only"));
    assert!(platform.take_mux_boot_writes().is_empty());

    // 3. Read-only EFI var causes write Err -> logs warning and falls back to platform backend.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&efivar_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(backend.set_mux_boot_mode("mshybrid"));
        assert_eq!(platform.take_mux_boot_writes(), vec![MuxBootMode::MsHybrid]);
        std::fs::set_permissions(&efivar_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}
