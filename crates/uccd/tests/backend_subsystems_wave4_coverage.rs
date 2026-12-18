// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic wave-4 integration tests targeting remaining uncovered patch branches across:
//! - `crates/uccd/src/backend.rs`
//! - `crates/uccd/src/backend/lighting_power.rs`
//! - `crates/uccd/src/backend/system_info.rs`
//! - `crates/uccd/src/backend/cpu.rs`
//! - `crates/uccd/src/backend/cooling.rs`
//! - `crates/uccd/src/backend/nvml_cache.rs`
//! - `crates/uccd/src/backend/display_mux.rs`
//!
//! Uses only in-memory mocks (`MockSysfs`, `MockPlatformBackend`, `MockLightingTransport`,
//! `MockClock`, fault-injecting wrappers, and `TempDir`).

use serde_json::{json, Value};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_config::{default_high_performance_profile, default_office_profile, ConfigManager};
use ucc_contracts::{
    ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto,
    LeaseScope, LeaseSpec, PrivilegeLevel, CONTRACT_VERSION,
};
use ucc_core::FanPoint;
use ucc_daemon_core::HardwareDomain;
use ucc_dbus::UccdBackend;
use ucc_hardware::efi_mux::{
    UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET, UNIWILL_OEM_MAGIC_EFIVAR_ATTRS,
    UNIWILL_OEM_MAGIC_EFIVAR_LEN, UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH,
};
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, MuxActiveGpu, MuxBootMode, MuxState, PlatformBackend, PlatformBackendKind,
    PlatformCapabilities, PlatformError, PowerDeviceController, Sysfs, TelemetryConfig,
    UwccWmiEvent,
};
use ucc_lighting::{
    KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport,
    MockLightingTransport, RgbColor,
};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ---------------------------------------------------------------------------
// Shared Fixtures & Fault-Injecting Wrappers
// ---------------------------------------------------------------------------

fn init_test_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
}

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

fn seed_basic_sysfs(root: &Path, sysfs: &MockSysfs) {
    sysfs.set_file(root.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(root.join("sys/devices/system/cpu/online"), "0-1");
    for cpu in ["cpu0", "cpu1"] {
        let base = root.join("sys/devices/system/cpu").join(cpu);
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
        root.join("sys/devices/system/cpu/intel_pstate/hwp_dynamic_boost"),
        "0",
    );
    sysfs.set_file(root.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(root.join("sys/class/hwmon/hwmon0/temp1_input"), "55000");
    sysfs.set_file(root.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(root.join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(root.join("sys/class/power_supply/BAT0/type"), "Battery");
    sysfs.set_file(
        root.join("sys/class/power_supply/BAT0/charge_control_start_threshold"),
        "40",
    );
    sysfs.set_file(
        root.join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
        "80",
    );
    sysfs.set_file(
        root.join("sys/class/power_supply/BAT0/charge_type"),
        "Standard",
    );
    sysfs.set_file(
        root.join("sys/class/backlight/intel_backlight/max_brightness"),
        "100",
    );
    sysfs.set_file(
        root.join("sys/class/backlight/intel_backlight/brightness"),
        "60",
    );
    sysfs.set_file(root.join("sys/devices/platform/uniwill/fn_lock"), "0");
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
    config_root: &Path,
    sys_root: PathBuf,
    platform: Arc<dyn PlatformBackend>,
    sysfs: Arc<dyn Sysfs>,
    lighting: Arc<dyn LightingTransport>,
    clock: Option<Arc<MockClock>>,
) -> Arc<LiveUccdBackend> {
    let deps = UccdDependencies {
        device_name: "Wave4 Coverage Laptop".into(),
        platform,
        sysfs,
        lighting_transport: lighting,
        config_manager: ConfigManager::with_custom_path(config_root.join("settings.json")),
        sys_root: sys_root.clone(),
        telemetry_config: TelemetryConfig {
            sys_root,
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            config_root.join("sys"),
            config_root.join("proc"),
            default_process_runner(),
            config_root.join("bin"),
        ),
        lid_policy: LidPolicyConfig {
            ignore_lid_on_ac: true,
            ac_unplug_debounce: Duration::from_secs(3),
        },
    };
    let backend = match clock {
        Some(c) => LiveUccdBackend::new(deps).with_clock(c),
        None => LiveUccdBackend::new(deps),
    };
    Arc::new(backend)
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

fn exec_core_cmd_with_lease(
    backend: &LiveUccdBackend,
    cmd: CoreCommand,
    caller: &str,
    lease: Option<LeaseSpec>,
) -> ExecuteActionResponseDto {
    let req = ActionRequest {
        id: ActionId::new(cmd.action_id_str()),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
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
    serde_json::from_str(&raw).expect("valid ExecuteActionResponseDto")
}

fn platform_io_err(ctx: &'static str) -> PlatformError {
    PlatformError::Io {
        context: ctx,
        source: io::Error::other(ctx),
    }
}

type SysfsHook = Arc<dyn Fn(&Path) -> Option<io::Error> + Send + Sync>;

struct HookSysfs {
    inner: Arc<MockSysfs>,
    read_hooks: Mutex<Vec<(String, SysfsHook)>>,
    write_hooks: Mutex<Vec<(String, SysfsHook)>>,
    fail_read_dir_suffix: Mutex<Option<String>>,
}

impl HookSysfs {
    fn new(inner: Arc<MockSysfs>) -> Self {
        Self {
            inner,
            read_hooks: Mutex::new(Vec::new()),
            write_hooks: Mutex::new(Vec::new()),
            fail_read_dir_suffix: Mutex::new(None),
        }
    }

    fn add_read_hook<F>(&self, suffix: &str, hook: F)
    where
        F: Fn(&Path) -> Option<io::Error> + Send + Sync + 'static,
    {
        self.read_hooks
            .lock()
            .unwrap()
            .push((suffix.to_string(), Arc::new(hook)));
    }

    fn add_write_hook<F>(&self, suffix: &str, hook: F)
    where
        F: Fn(&Path) -> Option<io::Error> + Send + Sync + 'static,
    {
        self.write_hooks
            .lock()
            .unwrap()
            .push((suffix.to_string(), Arc::new(hook)));
    }

    fn clear_hooks(&self) {
        self.read_hooks.lock().unwrap().clear();
        self.write_hooks.lock().unwrap().clear();
    }
}

impl Sysfs for HookSysfs {
    fn read(&self, path: &Path) -> io::Result<String> {
        let path_str = path.to_string_lossy().to_string();
        let hooks: Vec<SysfsHook> = self
            .read_hooks
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| path_str.ends_with(s.as_str()))
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for h in hooks {
            if let Some(err) = h(path) {
                return Err(err);
            }
        }
        self.inner.read(path)
    }

    fn write(&self, path: &Path, content: &str) -> io::Result<()> {
        let path_str = path.to_string_lossy().to_string();
        let hooks: Vec<SysfsHook> = self
            .write_hooks
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| path_str.ends_with(s.as_str()))
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for h in hooks {
            if let Some(err) = h(path) {
                return Err(err);
            }
        }
        self.inner.write(path, content)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        if let Some(ref suf) = *self.fail_read_dir_suffix.lock().unwrap() {
            if path.to_string_lossy().ends_with(suf.as_str()) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "injected not found",
                ));
            }
        }
        self.inner.read_dir(path)
    }
}

struct HookLightingTransport {
    inner: Arc<MockLightingTransport>,
    fail_lightbar_after: Mutex<Option<usize>>,
    lightbar_calls: AtomicUsize,
}

impl HookLightingTransport {
    fn new(inner: Arc<MockLightingTransport>) -> Self {
        Self {
            inner,
            fail_lightbar_after: Mutex::new(None),
            lightbar_calls: AtomicUsize::new(0),
        }
    }

    fn set_fail_lightbar_after(&self, after: Option<usize>) {
        self.lightbar_calls.store(0, Ordering::SeqCst);
        *self.fail_lightbar_after.lock().unwrap() = after;
    }

    fn lightbar_calls(&self) -> usize {
        self.lightbar_calls.load(Ordering::SeqCst)
    }

    fn check_lightbar(&self) -> Result<(), LightingError> {
        let n = self.lightbar_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .fail_lightbar_after
            .lock()
            .unwrap()
            .is_some_and(|after| n >= after)
        {
            return Err(LightingError::WriteFailed(format!(
                "injected lightbar failure on call #{n}"
            )));
        }
        Ok(())
    }
}

impl LightingTransport for HookLightingTransport {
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
        self.check_lightbar()?;
        self.inner.write_lightbar_brightness(brightness)
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        self.check_lightbar()?;
        self.inner.write_lightbar_color(rgb)
    }

    fn write_lightbar_zones(&self, zones: &[RgbColor]) -> Result<(), LightingError> {
        self.check_lightbar()?;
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
        self.check_lightbar()
    }
}

type PlatformHook = Arc<dyn Fn() -> Result<(), PlatformError> + Send + Sync>;
type VoidHook = Arc<dyn Fn() + Send + Sync>;

struct HookPlatformBackend {
    inner: Arc<MockPlatformBackend>,
    on_read_fan_temp: Mutex<Option<PlatformHook>>,
    on_set_mode_enable: Mutex<Option<PlatformHook>>,
    on_set_ctgp_watts: Mutex<Option<PlatformHook>>,
    on_read_ctgp_limits: Mutex<Option<VoidHook>>,
    on_reset_deadman_lease: Mutex<Option<VoidHook>>,
    ctgp_limits_override: Mutex<Option<Option<(i32, i32)>>>,
    ctgp_watts: Mutex<i32>,
    mux_state_override: Mutex<Option<MuxState>>,
    fail_all_fan_temps: AtomicBool,
}

impl HookPlatformBackend {
    fn new(inner: Arc<MockPlatformBackend>) -> Self {
        Self {
            inner,
            on_read_fan_temp: Mutex::new(None),
            on_set_mode_enable: Mutex::new(None),
            on_set_ctgp_watts: Mutex::new(None),
            on_read_ctgp_limits: Mutex::new(None),
            on_reset_deadman_lease: Mutex::new(None),
            ctgp_limits_override: Mutex::new(None),
            ctgp_watts: Mutex::new(0),
            mux_state_override: Mutex::new(None),
            fail_all_fan_temps: AtomicBool::new(false),
        }
    }
}

impl PlatformBackend for HookPlatformBackend {
    fn kind(&self) -> PlatformBackendKind {
        // Respect capabilities().backend so Uwcc / Unsupported code paths can be exercised.
        self.inner.capabilities().backend
    }

    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }

    fn reset_deadman_lease(&self) {
        if let Some(h) = self.on_reset_deadman_lease.lock().unwrap().clone() {
            h();
        }
        self.inner.reset_deadman_lease();
    }

    fn read_fan_temp(&self, fan_index: usize) -> Result<i32, PlatformError> {
        if let Some(h) = self.on_read_fan_temp.lock().unwrap().clone() {
            h()?;
        }
        if self.fail_all_fan_temps.load(Ordering::SeqCst) {
            return Err(platform_io_err("injected fan temp failure"));
        }
        self.inner.read_fan_temp(fan_index)
    }

    fn read_fan_speed_percent(&self, fan_index: usize) -> Result<u8, PlatformError> {
        self.inner.read_fan_speed_percent(fan_index)
    }

    fn read_fan_rpm(&self, fan_index: usize) -> Result<u32, PlatformError> {
        self.inner.read_fan_rpm(fan_index)
    }

    fn set_fan_speed_percent(&self, fan_index: usize, percent: u8) -> Result<(), PlatformError> {
        self.inner.set_fan_speed_percent(fan_index, percent)
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.inner.set_fans_auto()
    }

    fn read_tdp(&self, channel: usize) -> Result<i32, PlatformError> {
        self.inner.read_tdp(channel)
    }

    fn read_tdp_limits(&self, channel: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(channel)
    }

    fn set_tdp(&self, channel: usize, watts: i32) -> Result<(), PlatformError> {
        self.inner.set_tdp(channel, watts)
    }

    fn read_perf_profile(&self) -> Result<i32, PlatformError> {
        self.inner.read_perf_profile()
    }

    fn set_perf_profile(&self, profile: i32) -> Result<(), PlatformError> {
        self.inner.set_perf_profile(profile)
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

    fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
        if let Some(h) = self.on_read_ctgp_limits.lock().unwrap().clone() {
            h();
        }
        if let Some(ovr) = *self.ctgp_limits_override.lock().unwrap() {
            return ovr;
        }
        self.inner.read_ctgp_limits()
    }

    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        if self
            .ctgp_limits_override
            .lock()
            .unwrap()
            .flatten()
            .is_some()
        {
            return Ok(*self.ctgp_watts.lock().unwrap());
        }
        self.inner.read_ctgp_watts()
    }

    fn set_ctgp_watts(&self, watts: i32) -> Result<(), PlatformError> {
        if let Some(h) = self.on_set_ctgp_watts.lock().unwrap().clone() {
            h()?;
        }
        if self
            .ctgp_limits_override
            .lock()
            .unwrap()
            .flatten()
            .is_some()
        {
            *self.ctgp_watts.lock().unwrap() = watts;
            return Ok(());
        }
        self.inner.set_ctgp_watts(watts)
    }

    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        self.inner.read_tcc_offset()
    }

    fn set_tcc_offset(&self, offset: u8) -> Result<(), PlatformError> {
        self.inner.set_tcc_offset(offset)
    }

    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        self.inner.read_charge_thresholds()
    }

    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        self.inner.set_charge_thresholds(start, end)
    }

    fn read_mux_state(&self) -> Result<MuxState, PlatformError> {
        if let Some(st) = *self.mux_state_override.lock().unwrap() {
            return Ok(st);
        }
        self.inner.read_mux_state()
    }

    fn set_mux_boot_mode(&self, mode: MuxBootMode) -> Result<(), PlatformError> {
        self.inner.set_mux_boot_mode(mode)
    }

    fn set_mode_enable(&self, enabled: bool) -> Result<(), PlatformError> {
        if let Some(h) = self.on_set_mode_enable.lock().unwrap().clone() {
            h()?;
        }
        self.inner.set_mode_enable(enabled)
    }

    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fan_boost(enabled)
    }

    fn read_win_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_win_lock()
    }

    fn set_win_lock(&self, locked: bool) -> Result<(), PlatformError> {
        self.inner.set_win_lock(locked)
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.set_pwup(enable, level)
    }

    fn read_pwup_level(&self) -> Result<u32, PlatformError> {
        self.inner.read_pwup_level()
    }
}

fn encode_edid_dtd(w: u16, h: u16, refresh_hz: u32) -> [u8; 18] {
    let h_blank: u16 = 160;
    let v_blank: u16 = 40;
    let total_px = u64::from(w + h_blank) * u64::from(h + v_blank);
    let pclk_10khz = ((total_px * u64::from(refresh_hz)) / 10_000) as u16;
    let mut dtd = [0u8; 18];
    dtd[0..2].copy_from_slice(&pclk_10khz.to_le_bytes());
    dtd[2] = (w & 0xFF) as u8;
    dtd[3] = (h_blank & 0xFF) as u8;
    dtd[4] = (((w >> 8) & 0x0F) << 4) as u8 | ((h_blank >> 8) & 0x0F) as u8;
    dtd[5] = (h & 0xFF) as u8;
    dtd[6] = (v_blank & 0xFF) as u8;
    dtd[7] = (((h >> 8) & 0x0F) << 4) as u8 | ((v_blank >> 8) & 0x0F) as u8;
    dtd
}

fn make_edid_base_with_rates(w: u16, h: u16, hz1: u32, hz2: u32) -> [u8; 128] {
    let mut b = [0u8; 128];
    b[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    b[54..72].copy_from_slice(&encode_edid_dtd(w, h, hz1));
    b[72..90].copy_from_slice(&encode_edid_dtd(w, h, hz2));
    b
}

// ---------------------------------------------------------------------------
// 1. system_info.rs + lighting_power.rs host-root paths (with MockSysfs)
// ---------------------------------------------------------------------------

#[test]
fn system_info_modinfo_cache_and_host_root_power_supply_paths() {
    init_test_tracing();
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    let root = PathBuf::from("/");
    seed_basic_sysfs(&root, &sysfs);
    // Seed uwcc_rs directory + srcversion + /dev/uwcc in MockSysfs under `/`.
    sysfs.set_file(root.join("sys/module/uwcc_rs"), "");
    sysfs.set_file(
        root.join("sys/module/uwcc_rs/srcversion"),
        "AAAA1111BBBB2222",
    );
    sysfs.set_file(root.join("dev/uwcc"), "");
    sysfs.set_file(root.join("proc/sys/kernel/osrelease"), "6.11.0-wave4-test");

    let mut caps = default_uniwill_caps();
    caps.backend = PlatformBackendKind::Uwcc;
    let raw_p = Arc::new(MockPlatformBackend::new(caps));
    seed_platform_defaults(&raw_p);
    // Wrap in HookPlatformBackend so kind() returns PlatformBackendKind::Uwcc!
    let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
    let clock = Arc::new(MockClock::new());
    let backend = build_backend_with(
        tmp.path(),
        root,
        hook_p,
        sysfs,
        build_lighting(),
        Some(clock.clone()),
    );
    backend.activate_hardware();

    // First call misses MODINFO_CACHE and executes query_modinfo_srcversion_cached + exe_deleted check.
    let health1: Value = serde_json::from_str(&backend.get_driver_health_json()).unwrap();
    assert!(health1.get("healthy").is_some());

    // Second call within TTL hits MODINFO_CACHE directly.
    clock.advance(Duration::from_secs(1));
    let health2: Value = serde_json::from_str(&backend.get_driver_health_json()).unwrap();
    assert_eq!(health1["healthy"], health2["healthy"]);

    // Host-root detect_physical_power_source with /sys/class/power_supply present (Some(entries)).
    let ps_entries = backend.read_power_supply_entries_cached();
    assert!(ps_entries.is_some());
    backend.on_lid_state_changed(true);
    backend.on_lid_state_changed(false);

    // Host-root detect_physical_power_source when /sys/class/power_supply is missing (None -> Ac).
    let tmp2 = tempfile::tempdir().unwrap();
    let empty_sysfs = Arc::new(MockSysfs::new());
    let hook_empty = Arc::new(HookSysfs::new(empty_sysfs));
    *hook_empty.fail_read_dir_suffix.lock().unwrap() = Some("power_supply".to_string());
    let platform2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform2);
    let backend2 = build_backend_with(
        tmp2.path(),
        PathBuf::from("/"),
        platform2,
        hook_empty,
        build_lighting(),
        None,
    );
    backend2.activate_hardware();
    assert!(backend2.read_power_supply_entries_cached().is_none());
    backend2.on_lid_state_changed(true);
    backend2.on_lid_state_changed(false);
}

// ---------------------------------------------------------------------------
// 2. lighting_power.rs: lid errors, EC-poisoned lid gates, rollback & power_devices
// ---------------------------------------------------------------------------

#[test]
fn lighting_power_lid_ec_poisoned_transport_errors_and_rollback_paths() {
    init_test_tracing();
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let raw_lighting = build_lighting();
    let hook_lighting = Arc::new(HookLightingTransport::new(raw_lighting));

    let backend = build_backend_with(
        tmp.path(),
        tmp.path().to_path_buf(),
        platform,
        sysfs,
        hook_lighting.clone(),
        None,
    );
    backend.activate_hardware();

    // While Suspended: !allows_mutation() gates on power device setters/scan.
    backend.on_system_suspend();
    assert!(!backend.set_power_device_settings_json("{}"));
    assert!(!backend.scan_power_devices());
    backend.on_system_resume();

    // Configure lightbar with lid_logo enabled so set_lid_closed issues real transport writes (`W7-06`).
    let mut lb_cfg: Value = serde_json::from_str(&backend.get_lightbar_settings_json()).unwrap();
    lb_cfg["managed"] = json!(true);
    lb_cfg["lid_logo"] = json!({
        "enabled": true,
        "brightness": 200,
        "color": [255, 255, 255]
    });
    assert!(backend.set_lightbar_settings_json(&lb_cfg.to_string()));

    // Fail all lightbar writes -> seed_initial_lid_state(true), on_lid_state_changed(true/false) log warnings.
    hook_lighting.set_fail_lightbar_after(Some(0));
    backend.seed_initial_lid_state(true);
    assert!(
        hook_lighting.lightbar_calls() >= 1,
        "seed_initial_lid_state(true) must attempt a real lid-logo/lightbar hardware write"
    );
    assert!(backend.on_lid_state_changed(false));
    let calls_before_close = hook_lighting.lightbar_calls();
    assert!(backend.on_lid_state_changed(true));
    assert!(
        hook_lighting.lightbar_calls() > calls_before_close,
        "on_lid_state_changed(true) must attempt a real hardware write"
    );
    // Let lid close succeed so LightbarController records lid_closed == true, then fault lid open.
    hook_lighting.set_fail_lightbar_after(None);
    backend.seed_initial_lid_state(true);
    hook_lighting.set_fail_lightbar_after(Some(0));
    assert!(backend.on_lid_state_changed(false));
    assert!(
        hook_lighting.lightbar_calls() >= 1,
        "on_lid_state_changed(false) must attempt a real hardware write"
    );
    let lb_status: Value = serde_json::from_str(&backend.get_lightbar_status_json()).unwrap();
    assert_eq!(
        lb_status["ok"].as_bool(),
        Some(false),
        "injected lid-logo transport faults must record ok == false"
    );
    hook_lighting.set_fail_lightbar_after(None);

    // Persist failure + rollback hardware failure (initial configure succeeds, rollback fails) (`W5-02`/`W6-05`/`W7-08`).
    let prev_lb_cfg = backend.get_lightbar_settings_json();
    poison_settings_path(tmp.path());
    hook_lighting.set_fail_lightbar_after(Some(3));
    let lb_update = json!({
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
    assert!(!backend.set_lightbar_settings_json(&lb_update.to_string()));
    assert_eq!(
        backend.get_lightbar_settings_json(),
        prev_lb_cfg,
        "persistence failure must restore previous lightbar settings"
    );
    assert!(
        !backend.is_lightbar_animating(),
        "failed lightbar rollback must clear lightbar_animating"
    );
    assert!(
        hook_lighting.lightbar_calls() >= 4,
        "initial configure + failed rollback must invoke at least 4 lightbar/lid-logo writes (got {})",
        hook_lighting.lightbar_calls()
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
    hook_lighting.set_fail_lightbar_after(None);
    restore_settings_path(tmp.path());

    // EC-poisoned lid close & lid open hit inner is_ec_poisoned() branches.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::Ec);
    assert!(backend.on_lid_state_changed(true));
    assert!(backend.on_lid_state_changed(false));

    // Journal-blocked gates on set_power_device_settings_json.
    backend.facade().mark_journal_durability_unknown();
    let pd_json = backend.get_power_device_settings_json();
    assert!(!backend.set_power_device_settings_json(&pd_json));

    // Shutdown gate on set_keyboard_backlight_states_json.
    backend.begin_shutdown();
    assert!(!backend.set_keyboard_backlight_states_json("[]"));

    // Passive (Unsupported vendor) lightbar persistence failure hits restore_config_preserving_error.
    let tmp_passive = tempfile::tempdir().unwrap();
    let sysfs_p = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp_passive.path(), &sysfs_p);
    let mut passive_caps = default_uniwill_caps();
    passive_caps.device.vendor = DeviceVendor::Unsupported;
    let platform_p = Arc::new(MockPlatformBackend::new(passive_caps));
    let backend_p = build_backend_with(
        tmp_passive.path(),
        tmp_passive.path().to_path_buf(),
        platform_p,
        sysfs_p,
        build_lighting(),
        None,
    );
    backend_p.activate_hardware();
    let prev_lb_passive = backend_p.get_lightbar_settings_json();
    poison_settings_path(tmp_passive.path());
    let lb_passive = json!({
        "managed": true,
        "power_settings": {
            "ac": {
                "enabled": true,
                "mode": "Pulse (stays on)",
                "brightness_val": 120,
                "color_mode": [1, 2, 3]
            }
        }
    });
    assert!(!backend_p.set_lightbar_settings_json(&lb_passive.to_string()));
    assert_eq!(
        backend_p.get_lightbar_settings_json(),
        prev_lb_passive,
        "passive persistence failure must restore previous lightbar settings"
    );
    restore_settings_path(tmp_passive.path());
}

// ---------------------------------------------------------------------------
// 3. cpu.rs: shutdown/suspend aborts, ordering errors, rollback fail
// ---------------------------------------------------------------------------

#[test]
fn cpu_shutdown_suspend_ordering_errors_and_rollback_failure_paths() {
    init_test_tracing();

    // Case A: scaling_min_freq and scaling_max_freq error paths + rollback write failure.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs.clone()));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            hook_sysfs.clone(),
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        // Raise cur_min to 2_500_000 so target_max (2_000_000) < cur_min triggers `min_first == true` (lines 728, 739).
        for cpu in ["cpu0", "cpu1"] {
            raw_sysfs.set_file(
                tmp.path()
                    .join("sys/devices/system/cpu")
                    .join(cpu)
                    .join("cpufreq/scaling_min_freq"),
                "2500000",
            );
        }
        hook_sysfs.add_write_hook("scaling_min_freq", |_| {
            Some(io::Error::other("injected min freq write fail"))
        });
        let mut min_fail = default_office_profile();
        min_fail.id = "custom_min_fail".to_string();
        min_fail.name = "Custom Min Fail".to_string();
        min_fail.cpu.min_freq_khz = Some(900_000);
        min_fail.cpu.max_freq_khz = Some(2_000_000);
        assert!(backend.save_custom_profile(&serde_json::to_string(&min_fail).unwrap()));
        assert!(!backend.set_active_profile("custom_min_fail"));
        hook_sysfs.clear_hooks();

        // Fail scaling_max_freq write AND fail rollback write to hit sync_active_profile_from_hw_readback().
        let min_writes = Arc::new(AtomicUsize::new(0));
        let min_writes_c = Arc::clone(&min_writes);
        hook_sysfs.add_write_hook("scaling_min_freq", move |_| {
            let n = min_writes_c.fetch_add(1, Ordering::SeqCst);
            if n >= 1 {
                Some(io::Error::other("injected rollback min fail"))
            } else {
                None
            }
        });
        hook_sysfs.add_write_hook("scaling_max_freq", |_| {
            Some(io::Error::other("injected max freq write fail"))
        });
        assert!(!backend.set_active_profile("custom_min_fail"));
        hook_sysfs.clear_hooks();

        // Shutdown restores CPU defaults (allow_during_shutdown_rollback == true, prev == target).
        backend.shutdown();
    }

    // Case B: Suspend triggered during CPU sysfs write hits cooler_suspending error path (lines 804-808).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            hook_sysfs.clone(),
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        hook_sysfs.add_write_hook("scaling_max_freq", move |_| {
            b_clone.mark_suspending_immediate();
            Some(io::Error::other("injected write fail during suspend"))
        });
        let mut p = default_office_profile();
        p.id = "custom_suspend_cpu".to_string();
        p.name = "Custom Suspend CPU".to_string();
        p.cpu.min_freq_khz = Some(1_000_000);
        p.cpu.max_freq_khz = Some(3_000_000);
        assert!(backend.save_custom_profile(&serde_json::to_string(&p).unwrap()));
        assert!(!backend.set_active_profile("custom_suspend_cpu"));
    }

    // Case C: Shutdown triggered mid-read of scaling_governor (line 326).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            hook_sysfs.clone(),
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        hook_sysfs.add_read_hook("scaling_governor", move |_| {
            b_clone.begin_shutdown();
            None
        });
        let mut p = default_high_performance_profile();
        p.id = "custom_shut_read".to_string();
        p.name = "Custom Shut Read".to_string();
        p.cpu.governor = "performance".to_string();
        assert!(backend.save_custom_profile(&serde_json::to_string(&p).unwrap()));
        assert!(!backend.set_active_profile("custom_shut_read"));
    }
}

// ---------------------------------------------------------------------------
// 4. cooling.rs: custom fan fallback, watchdog fence/recovery, WC LED & mutation gates
// ---------------------------------------------------------------------------

#[test]
fn cooling_custom_fan_fallback_watchdog_and_wc_led_mutation_gates() {
    init_test_tracing();

    // Case A: Custom fan profile with empty tableCpu/tableGpu loaded from settings.json,
    // missing key, no-calculated tick, and watchdog fence under EC poison.
    {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = ucc_config::UccSettings::default();
        let mut custom_prof = default_office_profile();
        custom_prof.id = "custom_partial_fp_prof".to_string();
        custom_prof.name = "Custom Partial FP".to_string();
        custom_prof.fan.fan_profile = "partial_empty_fp".to_string();
        custom_prof.fan.use_control = true;
        settings
            .profiles
            .insert(custom_prof.id.clone(), custom_prof);
        settings
            .custom_fan_profiles
            .get_or_insert_with(Default::default)
            .insert(
                "partial_empty_fp".to_string(),
                ucc_config::CustomFanProfile {
                    id: "partial_empty_fp".to_string(),
                    name: "Partial Empty".to_string(),
                    json: json!({
                        "tableCpu": [],
                        "tableGpu": [],
                        "tablePump": [{ "temp": 40, "speed": 1 }, { "temp": 80, "speed": 2 }]
                    }),
                },
            );
        cfg_mgr.save(&settings).unwrap();

        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let raw_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&raw_p);
        let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
        let clock = Arc::new(MockClock::new());
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            hook_p.clone(),
            sysfs,
            build_lighting(),
            Some(clock.clone()),
        );
        backend.activate_hardware();

        // Apply profile referencing partial_empty_fp -> hits empty table_cpu & table_gpu fallbacks (lines 760, 765).
        assert!(backend.set_active_profile("custom_partial_fp_prof"));
        let _ = backend.tick_fans_once();

        // Profile referencing nonexistent custom fan profile -> hits line 781.
        let mut missing_fp = default_office_profile();
        missing_fp.id = "custom_missing_fp_prof".to_string();
        missing_fp.name = "Custom Missing FP".to_string();
        missing_fp.fan.fan_profile = "nonexistent_custom_fp_key".to_string();
        missing_fp.fan.use_control = true;
        assert!(backend.save_custom_profile(&serde_json::to_string(&missing_fp).unwrap()));
        assert!(backend.set_active_profile("custom_missing_fp_prof"));

        // Seed a valid tick first so watchdog has a baseline, then induce sensor loss >3s and poison EC.
        assert!(backend.enable_water_cooler(true));
        let _ = backend.tick_fans_once();
        hook_p.fail_all_fan_temps.store(true, Ordering::SeqCst);
        let snap_fail = backend.tick_fans_once();
        assert!(snap_fail.calculated_speeds.iter().all(Option::is_none));

        clock.advance(Duration::from_secs(5));
        let b_clone = Arc::clone(&backend);
        *hook_p.on_read_fan_temp.lock().unwrap() = Some(Arc::new(move || {
            b_clone
                .facade()
                .arbiter()
                .mark_domain_poisoned(HardwareDomain::Ec);
            Err(platform_io_err("injected temp fail"))
        }));
        let snap_escalated = backend.tick_fans_once();
        assert!(
            snap_escalated.fallback_auto
                || snap_escalated.calculated_speeds.iter().all(Option::is_none)
        );
        *hook_p.on_read_fan_temp.lock().unwrap() = None;
        hook_p.fail_all_fan_temps.store(false, Ordering::SeqCst);

        // sync_water_cooler_pwup while EC is poisoned (via set_cooler_connected_state).
        backend.set_cooler_connected_state(true);
    }

    // Case B: Watchdog fence recovery while lifecycle is Resuming (lines 875, 1007-1009, 1019).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let raw_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&raw_p);
        let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
        let clock = Arc::new(MockClock::new());
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            hook_p.clone(),
            sysfs,
            build_lighting(),
            Some(clock.clone()),
        );
        backend.activate_hardware();

        // Seed valid tick -> fail temps -> advance >3s -> watchdog fences!
        assert!(backend.enable_water_cooler(true));
        let _ = backend.tick_fans_once();
        hook_p.fail_all_fan_temps.store(true, Ordering::SeqCst);
        let _ = backend.tick_fans_once();
        clock.advance(Duration::from_secs(4));
        let fenced = backend.tick_fans_once();
        assert!(fenced.fallback_auto);

        // Put lifecycle into Resuming, restore valid temps, tick -> exercises Resuming recovery arm!
        backend.on_system_suspend();
        backend.facade().mark_resuming();
        hook_p.fail_all_fan_temps.store(false, Ordering::SeqCst);
        let _ = backend.tick_fans_once();
    }

    // Case C: Journal-blocked mutation gates on cooling setters.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            sysfs,
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        backend.facade().mark_journal_durability_unknown();
        assert!(!backend.set_water_cooler_led_color(10, 20, 30, 0));
        assert!(!backend.turn_off_water_cooler_led());
        assert!(!backend.turn_off_water_cooler_fan());
        assert!(!backend.turn_off_water_cooler_pump());
        assert!(!backend.set_water_cooler_auto_control(false));
        let pts = vec![
            FanPoint {
                temp: 40,
                speed: 30,
            },
            FanPoint {
                temp: 80,
                speed: 90,
            },
        ];
        let fp_json = json!({
            "tableCpu": pts,
            "tableGpu": pts,
            "tablePump": pts
        })
        .to_string();
        assert!(!backend.apply_fan_profiles(&fp_json));
        assert!(!backend.set_fan_profile("tmp_blocked", &fp_json));
        assert!(!backend.revert_fan_profiles());
    }
}

// ---------------------------------------------------------------------------
// 5. display_mux.rs: short EDID, Unknown active GPU + MsHybrid + 300Hz, EFI tracing
// ---------------------------------------------------------------------------

#[test]
fn display_mux_edid_short_unknown_active_gpu_and_efi_tracing_paths() {
    init_test_tracing();
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let edp_dir = tmp.path().join("sys/class/drm/card0-eDP-1");
    sysfs.set_file(edp_dir.join("status"), "connected");
    sysfs.set_file(edp_dir.join("enabled"), "enabled");
    sysfs.set_file(edp_dir.join("modes"), "1280x720\n2560x1600\n");
    std::fs::create_dir_all(&edp_dir).unwrap();
    // 1. Short (<128 byte) EDID -> parse_edid_refresh_rates early return (line 335).
    std::fs::write(edp_dir.join("edid"), vec![0u8; 64]).unwrap();

    let mut caps = default_uniwill_caps();
    caps.backend = PlatformBackendKind::Uwcc;
    let raw_p = Arc::new(MockPlatformBackend::new(caps));
    seed_platform_defaults(&raw_p);
    let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
    *hook_p.mux_state_override.lock().unwrap() = Some(MuxState {
        active_gpu: MuxActiveGpu::Unknown,
        boot_mode: MuxBootMode::MsHybrid,
    });

    let backend = build_backend_with(
        tmp.path(),
        tmp.path().to_path_buf(),
        hook_p,
        sysfs,
        build_lighting(),
        None,
    );
    backend.activate_hardware();

    let modes_short: Value = serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert!(modes_short.is_object());

    // 2. Valid 128-byte EDID with 60Hz + 300Hz and Unknown active_gpu + MsHybrid boot_mode (hits line 719).
    let edid_2560 = make_edid_base_with_rates(1280, 720, 60, 300);
    std::fs::write(edp_dir.join("edid"), edid_2560).unwrap();
    let modes_edid: Value = serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert!(modes_edid.is_object());

    // 3. Uniwill OEM EFI variable write path on Uwcc backend with tracing enabled (hits lines 1015, 1034).
    let efi_path = tmp.path().join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    std::fs::create_dir_all(efi_path.parent().unwrap()).unwrap();
    let mut efi_buf = vec![0u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
    efi_buf[0..4].copy_from_slice(&UNIWILL_OEM_MAGIC_EFIVAR_ATTRS);
    efi_buf[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = MuxBootMode::MsHybrid.to_raw().unwrap() as u8;
    std::fs::write(&efi_path, &efi_buf).unwrap();
    assert!(backend.set_mux_boot_mode("dgpu_only"));
    let updated_efi = std::fs::read(&efi_path).unwrap();
    assert_eq!(
        updated_efi[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET],
        MuxBootMode::DgpuOnly.to_raw().unwrap() as u8,
        "Uniwill OEM EFI display mode byte must be updated for dgpu_only"
    );

    // Corrupt length EFI variable triggers Err -> tracing::warn! fallback path (line 1034).
    std::fs::write(&efi_path, vec![0u8; 4]).unwrap();
    assert!(
        !backend.set_mux_boot_mode("mshybrid"),
        "corrupt EFI variable falls back to unsupported platform backend"
    );
}

// ---------------------------------------------------------------------------
// 6. nvml_cache.rs: journal/mutation/EC-poison gates, mid-call poison, telemetry fallback
// ---------------------------------------------------------------------------

#[test]
fn nvml_cache_gates_ec_poison_d3cold_and_telemetry_fallback_paths() {
    init_test_tracing();
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);

    let dgpu_dir = tmp.path().join("sys/bus/pci/devices/0000:01:00.0");
    sysfs.set_file(dgpu_dir.join("vendor"), "0x10de");
    sysfs.set_file(dgpu_dir.join("class"), "0x030000");
    sysfs.set_file(dgpu_dir.join("power/runtime_status"), "suspended");

    let raw_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&raw_p);
    let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
    *hook_p.ctgp_limits_override.lock().unwrap() = Some(Some((0, 50)));

    let backend = build_backend_with(
        tmp.path(),
        tmp.path().to_path_buf(),
        hook_p.clone(),
        sysfs,
        build_lighting(),
        None,
    );
    backend.activate_hardware();

    // While Suspended: !allows_mutation() on set_nvidia_power_offset and refresh.
    backend.on_system_suspend();
    assert!(!backend.set_nvidia_power_offset(10));
    backend.refresh_nvml_power_telemetry_if_cleared();
    backend.on_system_resume();

    // Apply offset 30 (accepted by platform limits 0..=50, outside 0..=25 constant range -> line 321).
    assert!(backend.set_nvidia_power_offset(30));

    // Hook set_ctgp_watts to mark journal blocked mid-call -> hits post-persist journal gate (line 372).
    let b_clone = Arc::clone(&backend);
    *hook_p.on_set_ctgp_watts.lock().unwrap() = Some(Arc::new(move || {
        b_clone.facade().mark_journal_durability_unknown();
        Ok(())
    }));
    assert!(!backend.set_nvidia_power_offset(10));
    *hook_p.on_set_ctgp_watts.lock().unwrap() = None;

    // Already journal-blocked -> hits pre-lock journal gate (line 302).
    assert!(!backend.set_nvidia_power_offset(15));
    backend.refresh_nvml_power_telemetry_if_cleared();

    // Separate backend: poison EC inside read_ctgp_limits() -> hits line 450 inside set_nvidia_power_offset_internal_value!
    let tmp2 = tempfile::tempdir().unwrap();
    let sysfs2 = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp2.path(), &sysfs2);
    let raw_p2 = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&raw_p2);
    let hook_p2 = Arc::new(HookPlatformBackend::new(raw_p2));
    *hook_p2.ctgp_limits_override.lock().unwrap() = Some(Some((0, 25)));
    let backend2 = build_backend_with(
        tmp2.path(),
        tmp2.path().to_path_buf(),
        hook_p2.clone(),
        sysfs2,
        build_lighting(),
        None,
    );
    backend2.activate_hardware();
    let b2_clone = Arc::clone(&backend2);
    let ctgp_reads = Arc::new(AtomicUsize::new(0));
    let ctgp_reads_c = Arc::clone(&ctgp_reads);
    *hook_p2.on_read_ctgp_limits.lock().unwrap() = Some(Arc::new(move || {
        if ctgp_reads_c.fetch_add(1, Ordering::SeqCst) == 2 {
            b2_clone
                .facade()
                .arbiter()
                .mark_domain_poisoned(HardwareDomain::Ec);
        }
    }));
    assert!(!backend2.set_nvidia_power_offset(10));
    *hook_p2.on_read_ctgp_limits.lock().unwrap() = None;

    // With platform limits removed and no NVML/sysfs/cache, nvidia_power_offset() exercises telemetry fallback.
    *hook_p2.ctgp_limits_override.lock().unwrap() = Some(None);
    let snap = backend2.poll_telemetry_once();
    assert!(snap.dgpu.is_none());
    assert_eq!(backend2.nvidia_power_offset(), None);
}

// ---------------------------------------------------------------------------
// 7. backend.rs: sync_fan_state_from_ec, WMI gates, activate aborts, suspend/resume, P0 triad
// ---------------------------------------------------------------------------

#[test]
fn backend_sync_fan_wmi_gates_activate_aborts_and_suspend_resume_paths() {
    init_test_tracing();

    // Case A: Fallback P0 suspend handoff from Resuming lifecycle (lines 2894-2903, 3345)
    // + poisoned emergency_ec_handoff (line 3329).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let raw_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&raw_p);
        let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            hook_p.clone(),
            sysfs,
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        // Transition Running -> Suspended -> Resuming, then fail set_mode_enable and call on_system_suspend().
        // In Resuming, suspend_with_platform declines transition (ran_p0_triad == false, !already_suspended_or_stopping)
        // -> executes fallback run_direct_p0_triad_guarded(false) (lines 2894-2903, 3345)!
        backend.on_system_suspend();
        backend.facade().mark_resuming();
        let mode_enable_calls = Arc::new(AtomicUsize::new(0));
        let mode_enable_calls_c = Arc::clone(&mode_enable_calls);
        *hook_p.on_set_mode_enable.lock().unwrap() = Some(Arc::new(move || {
            mode_enable_calls_c.fetch_add(1, Ordering::SeqCst);
            Err(platform_io_err("injected mode_enable fail"))
        }));
        backend.on_system_suspend();
        assert!(
            mode_enable_calls.load(Ordering::SeqCst) >= 1,
            "fallback P0 suspend handoff from Resuming must invoke set_mode_enable"
        );

        // Poison EC then call emergency_ec_handoff -> hits run_direct_p0_triad_guarded early return (line 3329).
        let calls_before_handoff = mode_enable_calls.load(Ordering::SeqCst);
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);
        assert!(backend.emergency_ec_handoff_checked().is_ok());
        *hook_p.on_set_mode_enable.lock().unwrap() = None;
        assert_eq!(
            mode_enable_calls.load(Ordering::SeqCst),
            calls_before_handoff,
            "poisoned EC emergency_ec_handoff must return early without invoking P0 EC writes"
        );
        assert!(
            backend.facade().arbiter().domain_health(HardwareDomain::Ec)
                == ucc_daemon_core::HardwareHealth::Poisoned
        );
    }

    // Case B: Superseded on_system_resume_epoch during reset_deadman_lease() (lines 2937-2945, 2953-2955)
    // and during sync_mode_button_ec_enable (lines 3107-3108).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let raw_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&raw_p);
        let hook_p = Arc::new(HookPlatformBackend::new(raw_p));
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            hook_p.clone(),
            sysfs,
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        // 1. Supersede sleep_epoch inside reset_deadman_lease() while lifecycle is Resuming -> hits lines 2937-2955!
        backend.on_system_suspend();
        backend.facade().mark_resuming();
        let epoch1 = backend.begin_sleep_epoch();
        let b_clone = Arc::clone(&backend);
        *hook_p.on_reset_deadman_lease.lock().unwrap() = Some(Arc::new(move || {
            let _ = b_clone.begin_sleep_epoch();
        }));
        backend.on_system_resume_epoch(epoch1);
        *hook_p.on_reset_deadman_lease.lock().unwrap() = None;
        assert_ne!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            ucc_contracts::LifecycleState::Running,
            "superseded resume epoch1 must not transition lifecycle to Running"
        );

        // Recover back to Running cleanly, then test superseding sleep_epoch inside sync_mode_button_ec_enable().
        backend.on_system_resume();
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            ucc_contracts::LifecycleState::Running
        );
        assert!(backend.set_mode_button_action("cycle_profiles".to_string()));
        backend.on_system_suspend();
        let epoch2 = backend.begin_sleep_epoch();
        let b_clone2 = Arc::clone(&backend);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);
        *hook_p.on_set_mode_enable.lock().unwrap() = Some(Arc::new(move || {
            if !fired_c.swap(true, Ordering::SeqCst) {
                let _ = b_clone2.begin_sleep_epoch();
            }
            Ok(())
        }));
        backend.on_system_resume_epoch(epoch2);
        *hook_p.on_set_mode_enable.lock().unwrap() = None;
        assert!(
            fired.load(Ordering::SeqCst),
            "hook must have fired on epoch2"
        );
        assert_eq!(
            backend.begin_sleep_epoch(),
            epoch2 + 2,
            "superseded resume epoch2 hook must have incremented sleep_epoch"
        );
    }

    // Case C: activate_hardware abort checkpoints + journal-blocked lightbar (line 2468).
    for abort_target in ["scaling_cur_freq", "charge_control_end_threshold"] {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            hook_sysfs.clone(),
            build_lighting(),
            None,
        );
        let b_clone = Arc::clone(&backend);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_c = Arc::clone(&fired);
        hook_sysfs.add_read_hook(abort_target, move |_| {
            if !fired_c.swap(true, Ordering::SeqCst) {
                b_clone.begin_shutdown();
            }
            None
        });
        backend.activate_hardware();
    }

    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            sysfs,
            build_lighting(),
            None,
        );
        backend.facade().mark_journal_durability_unknown();
        backend.activate_hardware();
        assert!(!backend.is_lightbar_animating());
    }

    // Case D: sync_fan_state_from_ec (fan_control_enabled=false + EC poisoned -> line 1395),
    // sample_fan_rpms (EC poisoned -> line 1952).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.device.fan_control = false;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            sysfs,
            build_lighting(),
            None,
        );
        backend.activate_hardware();

        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);
        backend.sync_fan_state_from_ec();
        assert!(
            backend.facade().arbiter().domain_health(HardwareDomain::Ec)
                == ucc_daemon_core::HardwareHealth::Poisoned,
            "sync_fan_state_from_ec must preserve poisoned EC state"
        );
        let snap = backend.poll_telemetry_once();
        assert!(
            snap.timestamp_ms > 0,
            "poll_telemetry_once must still return a valid timestamped snapshot when EC is poisoned"
        );
        let fan_cpu = backend.get_fan_data_cpu();
        assert!(
            fan_cpu.contains_key("temp") && fan_cpu.contains_key("speed"),
            "fan data map must remain well-formed when EC is poisoned: {:?}",
            fan_cpu.keys().collect::<Vec<_>>()
        );
    }

    // Case E: WMI hotkey & mode_button journal-blocked gates (lines 1613, 1731, 1828, 1884).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            sysfs,
            build_lighting(),
            None,
        );
        backend.activate_hardware();
        assert!(backend.set_mode_button_action("toggle_custom_max".to_string()));
        assert!(backend.set_hotkey_action("fn_f2".to_string(), "toggle_win_lock".to_string()));
        assert!(backend.set_hotkey_action("camera".to_string(), "toggle_webcam".to_string()));
        assert!(backend.set_hotkey_action("fan_boost".to_string(), "toggle_custom_max".to_string()));

        backend.facade().mark_journal_durability_unknown();
        let wmi_evt = UwccWmiEvent {
            code: 0x00A8,
            payload: 0,
            timestamp_ns: 0,
        };
        backend.handle_mode_button_action("toggle_custom_max", None);
        backend.handle_wmi_hotkey_action("fan_boost", "toggle_custom_max", wmi_evt, None);
        backend.handle_wmi_hotkey_action("fn_f2", "toggle_win_lock", wmi_evt, None);
        backend.handle_wmi_hotkey_action("camera", "toggle_webcam", wmi_evt, None);
    }

    // Case F: on_system_resume with expired TempProfile lease (reconcile_power == false -> line 3100 & line 2645)
    // and non-resuming on_system_resume (lines 3277-3278).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let clock = Arc::new(MockClock::new());
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            sysfs,
            build_lighting(),
            Some(clock.clone()),
        );
        backend.activate_hardware();

        let resp = exec_core_cmd_with_lease(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
            },
            ":1.42",
            Some(LeaseSpec {
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(10_000),
            }),
        );
        assert!(
            matches!(resp.outcome, ActionOutcome::Applied { .. }),
            "expected Applied for TempProfile lease, got {:?}",
            resp.outcome
        );

        assert!(backend.on_lid_state_changed(true));
        backend.on_system_suspend();

        // Advance clock past lease TTL so lease is expired on resume.
        clock.advance(Duration::from_secs(30));

        // on_system_resume() (reconcile_power == false) -> hits line 3100 & line 2645!
        backend.on_system_resume();

        // Call on_system_resume() again while already Running (not Resuming) -> hits line 3277-3278.
        backend.on_system_resume();
    }

    // Case G: base_profile_id_for_state fallback when stateMap points to nonexistent profile (lines 2551-2555).
    {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_mgr = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = ucc_config::UccSettings::default();
        settings
            .state_map
            .insert("power_ac".to_string(), "nonexistent_profile_id".to_string());
        settings.state_map.insert(
            "power_bat".to_string(),
            "nonexistent_profile_id".to_string(),
        );
        cfg_mgr.save(&settings).unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(
            tmp.path(),
            tmp.path().to_path_buf(),
            platform,
            sysfs,
            build_lighting(),
            None,
        );
        backend.activate_hardware();
        backend.reconcile_expired_temp_profile_leases();
        assert!(backend.set_temp_profile(&default_high_performance_profile().name));
        backend.reconcile_expired_temp_profile_leases();
    }
}

/// Zone 1 P1/P2 regressions:
/// 1. `set_lightbar_power_limit_percent` must route through `HardwareDomain::HidLighting` and
///    skip HID hardware writes when `HidLighting` is poisoned or the daemon is suspending.
/// 2. `nvml_cache` (`has_ctgp_controller`, `read_ctgp_baseline`) must not touch
///    `platform.read_ctgp_limits()` when `HardwareDomain::Ec` is poisoned.
#[test]
fn zone1_lightbar_power_limit_and_nvml_ctgp_respect_domain_poison_and_suspend() {
    struct CountingCtgpPlatform {
        inner: Arc<MockPlatformBackend>,
        ctgp_limit_reads: Arc<AtomicUsize>,
    }
    impl PlatformBackend for CountingCtgpPlatform {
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
        fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
            self.ctgp_limit_reads.fetch_add(1, Ordering::SeqCst);
            Some((115, 175))
        }
        fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
            Ok(130)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let inner_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner_platform);
    let ctgp_reads = Arc::new(AtomicUsize::new(0));
    let platform: Arc<dyn PlatformBackend> = Arc::new(CountingCtgpPlatform {
        inner: inner_platform,
        ctgp_limit_reads: Arc::clone(&ctgp_reads),
    });

    let lighting = build_lighting();
    let backend = build_backend_with(
        tmp.path(),
        tmp.path().to_path_buf(),
        platform,
        sysfs,
        lighting.clone(),
        None,
    );
    backend.activate_hardware();

    // Enable managed lightbar with non-black color so set_lightbar_power_limit_percent issues real HID writes.
    let mut lb_cfg: Value = serde_json::from_str(&backend.get_lightbar_settings_json()).unwrap();
    lb_cfg["managed"] = json!(true);
    lb_cfg["enabled"] = json!(true);
    lb_cfg["brightness"] = json!(200);
    lb_cfg["color"] = json!([255, 255, 255]);
    assert!(backend.set_lightbar_settings_json(&lb_cfg.to_string()));

    // Positive baseline: healthy HidLighting MUST perform HID writes on set_lightbar_power_limit_percent.
    let baseline_ops = lighting.ops().len();
    assert!(backend.set_lightbar_power_limit_percent(45));
    assert!(
        lighting.ops().len() > baseline_ops,
        "healthy HidLighting must emit HID writes when managed lightbar power limit changes"
    );

    // 1. Poison HidLighting -> set_lightbar_power_limit_percent must not perform any HID write.
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::HidLighting);
    let before_ops = lighting.ops().len();
    assert!(backend.set_lightbar_power_limit_percent(50));
    assert_eq!(
        lighting.ops().len(),
        before_ops,
        "poisoned HidLighting must block HID writes from set_lightbar_power_limit_percent"
    );

    // 2. Suspend -> set_lightbar_power_limit_percent must be rejected with 0 HID writes.
    backend.on_system_suspend();
    assert!(!backend.set_lightbar_power_limit_percent(60));
    assert_eq!(lighting.ops().len(), before_ops);

    // Resume before testing EC poison so cooler_suspending == false and EC poison guard is exercised directly.
    backend.on_system_resume();

    // 3. Poison EC -> NVML cTGP queries & write path must not call platform.read_ctgp_limits().
    backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(HardwareDomain::Ec);
    let reads_before = ctgp_reads.load(Ordering::SeqCst);
    let _ = backend.get_nvidia_power_ctrl_available();
    let _ = backend.get_nvidia_power_ctrl_default_power_limit();
    let _ = backend.get_nvidia_power_ctrl_max_power_limit();
    let _ = backend.set_nvidia_power_offset(10);
    assert_eq!(
        ctgp_reads.load(Ordering::SeqCst),
        reads_before,
        "poisoned EC must prevent nvml_cache from calling platform.read_ctgp_limits()"
    );
}

#[test]
fn zone1_set_lightbar_power_limit_re_reads_latest_persisted_value_under_lock() {
    struct RecordingLimitTransport {
        inner: Arc<MockLightingTransport>,
        recorded_limits: Arc<Mutex<Vec<u8>>>,
        first_call_entered: Arc<std::sync::atomic::AtomicBool>,
        release_first: Arc<std::sync::atomic::AtomicBool>,
    }
    impl LightingTransport for RecordingLimitTransport {
        fn detect_keyboard(
            &self,
        ) -> Result<Option<ucc_lighting::KeyboardCapabilities>, LightingError> {
            self.inner.detect_keyboard()
        }
        fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError> {
            self.inner.set_keyboard_buffer_input(enabled)
        }
        fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            self.inner.write_keyboard_brightness(brightness)
        }
        fn write_keyboard_zones(
            &self,
            colors: &[ucc_lighting::RgbColor],
        ) -> Result<(), LightingError> {
            self.inner.write_keyboard_zones(colors)
        }
        fn read_keyboard_colors(&self) -> Result<Vec<ucc_lighting::RgbColor>, LightingError> {
            self.inner.read_keyboard_colors()
        }
        fn detect_lightbar(
            &self,
        ) -> Result<Option<ucc_lighting::LightbarCapabilities>, LightingError> {
            self.inner.detect_lightbar()
        }
        fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            self.inner.write_lightbar_brightness(brightness)
        }
        fn write_lightbar_color(&self, color: ucc_lighting::RgbColor) -> Result<(), LightingError> {
            self.inner.write_lightbar_color(color)
        }
        fn write_lightbar_zones(
            &self,
            colors: &[ucc_lighting::RgbColor],
        ) -> Result<(), LightingError> {
            self.inner.write_lightbar_zones(colors)
        }
        fn set_lightbar_power_limit_percent(&self, percent: u8) {
            self.recorded_limits.lock().unwrap().push(percent);
            if percent == 50
                && !self
                    .first_call_entered
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while !self.release_first.load(std::sync::atomic::Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::yield_now();
                }
            }
            self.inner.set_lightbar_power_limit_percent(percent);
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let inner_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner_platform);
    let recorded_limits = Arc::new(Mutex::new(Vec::new()));
    let first_call_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release_first = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport: Arc<dyn LightingTransport> = Arc::new(RecordingLimitTransport {
        inner: build_lighting(),
        recorded_limits: Arc::clone(&recorded_limits),
        first_call_entered: Arc::clone(&first_call_entered),
        release_first: Arc::clone(&release_first),
    });
    let backend = Arc::new(build_backend_with(
        tmp.path(),
        tmp.path().to_path_buf(),
        inner_platform,
        sysfs,
        transport,
        None,
    ));
    backend.activate_hardware();
    recorded_limits.lock().unwrap().clear();

    // t0 enters RecordingLimitTransport(50) and holds HidLighting + lightbar_ctrl while t1(40)
    // and t2(90) persist their settings and queue behind the arbiter.
    let b0 = Arc::clone(&backend);
    let t0 = std::thread::spawn(move || {
        assert!(b0.set_lightbar_power_limit_percent(50));
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !first_call_entered.load(std::sync::atomic::Ordering::SeqCst)
        && std::time::Instant::now() < deadline
    {
        std::thread::yield_now();
    }
    assert!(
        first_call_entered.load(std::sync::atomic::Ordering::SeqCst),
        "blocker call t0 must enter lightbar transport"
    );

    // t1 persists stale value 40 and queues behind t0 before acquiring lightbar_ctrl.
    let b1 = Arc::clone(&backend);
    let t1 = std::thread::spawn(move || {
        assert!(b1.set_lightbar_power_limit_percent(40));
    });
    let t1_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while (backend.get_lightbar_power_limit_percent() != 40
        || backend
            .facade()
            .arbiter()
            .queued_count(HardwareDomain::HidLighting)
            < 1)
        && std::time::Instant::now() < t1_deadline
    {
        std::thread::yield_now();
    }
    assert_eq!(backend.get_lightbar_power_limit_percent(), 40);

    // t2 persists newer value 90 and also queues behind t0 before lightbar_ctrl is released.
    let b2 = Arc::clone(&backend);
    let t2 = std::thread::spawn(move || {
        assert!(b2.set_lightbar_power_limit_percent(90));
    });
    let t2_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while (backend.get_lightbar_power_limit_percent() != 90
        || backend
            .facade()
            .arbiter()
            .queued_count(HardwareDomain::HidLighting)
            < 2)
        && std::time::Instant::now() < t2_deadline
    {
        std::thread::yield_now();
    }
    assert_eq!(backend.get_lightbar_power_limit_percent(), 90);

    // Release t0: both queued callers (t1 and t2) must re-read live_pct == 90 under lightbar_ctrl,
    // so stale value 40 is NEVER written to hardware regardless of wakeup order.
    release_first.store(true, std::sync::atomic::Ordering::SeqCst);
    t0.join().unwrap();
    t1.join().unwrap();
    t2.join().unwrap();

    let limits = recorded_limits.lock().unwrap();
    assert!(
        !limits.contains(&40),
        "stale persisted value 40 must never be applied once 90 was persisted: {limits:?}"
    );
    assert_eq!(
        limits.as_slice(),
        &[50, 90, 90],
        "both queued callers must converge to latest persisted setting 90: {limits:?}"
    );
}
