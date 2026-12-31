// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for hybrid EC + NVML negative cTGP limits (`30..80 W`, `ADR-04` D3cold-safe).

use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ucc_config::{default_quiet_profile, ConfigManager};
use ucc_core::UccProfile;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::MockLightingTransport;
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

struct HybridCtgpPlatform {
    inner: Arc<MockPlatformBackend>,
    ctgp_limits: Option<(i32, i32)>,
    ctgp_watts: AtomicI32,
}

impl PlatformBackend for HybridCtgpPlatform {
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
    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        self.inner.read_charge_thresholds()
    }
    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        self.inner.set_charge_thresholds(start, end)
    }
    fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
        self.ctgp_limits
    }
    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        if self.ctgp_limits.is_some() {
            Ok(self.ctgp_watts.load(Ordering::SeqCst))
        } else {
            Err(PlatformError::Unsupported("no EC cTGP"))
        }
    }
    fn set_ctgp_watts(&self, watts: i32) -> Result<(), PlatformError> {
        if self.ctgp_limits.is_some() {
            self.ctgp_watts.store(watts, Ordering::SeqCst);
            Ok(())
        } else {
            Err(PlatformError::Unsupported("no EC cTGP"))
        }
    }
}

fn build_hybrid_backend(
    tmp: &Path,
    min_w: i32,
    max_w: i32,
    gpu_status: Option<&str>,
) -> (
    Arc<LiveUccdBackend>,
    Arc<HybridCtgpPlatform>,
    Arc<MockSysfs>,
) {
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
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference"),
        "power",
    );
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/energy_performance_available_preferences"),
        "default performance balance_performance balance_power power",
    );
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "50000");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");

    if let Some(status) = gpu_status {
        let gpu_dir = tmp.join("sys/bus/pci/devices/0000:02:00.0");
        sysfs.set_file(gpu_dir.join("vendor"), "0x10de");
        sysfs.set_file(gpu_dir.join("class"), "0x030000");
        sysfs.set_file(gpu_dir.join("power/runtime_status"), status);
    }

    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            fans_min_speed: 20,
            fans_off_available: true,
            fan_control: true,
            water_cooler_supported: false,
            webcam_switch: true,
            ctgp_supported: true,
            hwp_dynamic_boost_supported: true,
            tdp_control: true,
            charging_thresholds: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };
    let inner = Arc::new(MockPlatformBackend::new(caps));
    inner.set_fan_temp(0, 50);
    inner.set_fan_temp(1, 48);
    inner.set_fan_speed(0, 30);
    inner.set_fan_speed(1, 30);
    inner.set_tdp_limits(0, (15, 90));
    inner.set_tdp_limits(1, (20, 120));
    inner.set_tdp_limits(2, (25, 140));
    let _ = inner.set_tdp(0, 45);
    let _ = inner.set_tdp(1, 65);
    let _ = inner.set_tdp(2, 85);
    let _ = inner.set_tcc_offset(10);
    let _ = inner.set_perf_profile(2);
    let platform = Arc::new(HybridCtgpPlatform {
        inner,
        ctgp_limits: Some((min_w, max_w)),
        ctgp_watts: AtomicI32::new(min_w),
    });

    let lighting = Arc::new(MockLightingTransport::new());
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "X6AR55xY".into(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::clone(&sysfs) as Arc<dyn Sysfs>,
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
    }));
    backend.activate_hardware();
    (backend, platform, sysfs)
}

#[test]
fn hybrid_negative_ctgp_defers_cleanly_while_dgpu_is_d3cold() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform, _sysfs) = build_hybrid_backend(tmp.path(), 80, 150, Some("suspended"));

    assert!(backend.set_nvidia_power_offset(-50));
    assert_eq!(platform.read_ctgp_watts().unwrap(), 80);

    let active: UccProfile = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active.nvidia_ctgp_offset, Some(-50));

    let mut prof = default_quiet_profile();
    prof.id = "hybrid-bat".into();
    prof.nvidia_ctgp_offset = Some(-50);
    assert!(backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
    assert_eq!(platform.read_ctgp_watts().unwrap(), 80);
    let after: UccProfile = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(after.nvidia_ctgp_offset, Some(-50));
}

#[test]
fn hybrid_negative_ctgp_rejects_missing_dgpu_and_sub_5w_targets() {
    let tmp_no_gpu = tempfile::tempdir().unwrap();
    let (no_gpu, _p1, _s1) = build_hybrid_backend(tmp_no_gpu.path(), 80, 150, None);
    assert!(!no_gpu.set_nvidia_power_offset(-50));

    let tmp_low = tempfile::tempdir().unwrap();
    let (low, _p2, _s2) = build_hybrid_backend(tmp_low.path(), 80, 150, Some("suspended"));
    assert!(!low.set_nvidia_power_offset(-76));
    assert!(!low.set_nvidia_power_offset(-100));
}

#[test]
fn hybrid_negative_ctgp_fails_closed_when_runtime_status_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, platform, sysfs) = build_hybrid_backend(tmp.path(), 80, 150, Some("suspended"));
    let status_path = tmp
        .path()
        .join("sys/bus/pci/devices/0000:02:00.0/power/runtime_status");
    sysfs.remove_file(&status_path);

    // Unreadable/missing runtime_status must be treated as NOT active (never wake dGPU).
    assert!(backend.set_nvidia_power_offset(-30));
    assert_eq!(platform.read_ctgp_watts().unwrap(), 80);
    let active: UccProfile = serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active.nvidia_ctgp_offset, Some(-30));
}
