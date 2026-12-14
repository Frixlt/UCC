// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave-3 deterministic integration tests for `ucc-hardware`.
//!
//! Covers remaining uncovered behavioral paths across `drm_kms`, `traits`, `winrt_cooler`,
//! `cpu::controller`, `cpu::worker`, `telemetry::collector`, `platform`, `devices::controller`,
//! `windows_wmi`, and `sysfs` without touching host `/sys`, `/proc`, or `/dev`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use ucc_core::UccProfile;
use ucc_hardware::drm_kms::{compute_mode_refresh_hz, group_drm_kms_modes, DrmKmsMode};
use ucc_hardware::winrt_cooler::{
    UnsupportedWinRtGattBridge, WinRtBleError, WinRtCoolerTransport, WinRtGattBridge,
    NORDIC_UART_RX_CHAR_GUID, NORDIC_UART_SERVICE_GUID, NORDIC_UART_TX_CHAR_GUID,
};
use ucc_hardware::{
    default_process_runner, dgpu_to_legacy_json_string, ec_reg, retry_eintr_bounded, uwcc_ec_reg,
    BleTransport, CpuController, CpuWorker, DGpuSnapshot, DeviceCapabilities, GpuVendor,
    MetricsHistoryStore, MockPlatformBackend, MockSysfs, MockWmiEcTransport, PlatformBackend,
    PlatformBackendKind, PlatformCapabilities, PlatformError, PowerDeviceController, ScopedSysfs,
    Sysfs, SysfsRoot, TelemetryCollector, TelemetryConfig, ThermalCycleEvidence, ThermalCycleProof,
    ThermalPolicyVerdict, WindowsWmiEcBackend, WmiPlatformLimits, CHASSIS_PROJECT_0X1A,
    DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
};

// ============================================================================
// 1. DRM KMS (`crates/ucc-hardware/src/drm_kms.rs`)
// ============================================================================

#[test]
fn drm_kms_compute_mode_refresh_hz_out_of_range_falls_back_to_vrefresh() {
    // clock = 1000 kHz, htotal = 100, vtotal = 5 -> computed Hz = 2000 (> 1000),
    // so it falls through to the vrefresh fallback.
    assert_eq!(compute_mode_refresh_hz(1000, 100, 5, 0, 0, 120), Some(120));

    // clock = 1 kHz, htotal = 4000, vtotal = 4000 -> computed Hz = 0 (< 1),
    // falls through to valid vrefresh fallback.
    assert_eq!(compute_mode_refresh_hz(1, 4000, 4000, 0, 0, 60), Some(60));

    // Out-of-range computed Hz AND out-of-range vrefresh -> None.
    assert_eq!(compute_mode_refresh_hz(1000, 100, 5, 0, 0, 0), None);
    assert_eq!(compute_mode_refresh_hz(1000, 100, 5, 0, 0, 1001), None);

    // Grouping deduplicates and sorts refresh rates per resolution.
    let (resolutions, by_res) = group_drm_kms_modes(&[
        DrmKmsMode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        },
        DrmKmsMode {
            width: 1920,
            height: 1080,
            refresh_hz: 144,
        },
        DrmKmsMode {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        },
    ]);
    assert_eq!(resolutions, vec![(1920, 1080)]);
    assert_eq!(by_res.get(&(1920, 1080)), Some(&vec![144, 60]));
}

// ============================================================================
// 2. Traits (`crates/ucc-hardware/src/traits.rs`)
// ============================================================================

#[test]
fn retry_eintr_bounded_exhausts_budget_and_returns_interrupted() {
    let mut attempts = 0usize;
    let err = retry_eintr_bounded(3, || -> io::Result<()> {
        attempts += 1;
        Err(io::Error::new(io::ErrorKind::Interrupted, "always eintr"))
    })
    .expect_err("must fail after exhausting EINTR budget");
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(attempts, 4);
}

// ============================================================================
// 3. WinRT Cooler (`crates/ucc-hardware/src/winrt_cooler.rs`)
// ============================================================================

#[test]
fn winrt_unsupported_bridge_and_preview_transport_fail_closed() {
    let bridge = UnsupportedWinRtGattBridge;
    assert!(!bridge.is_supported());
    assert!(matches!(
        bridge.scan_devices(),
        Err(WinRtBleError::Unsupported(_))
    ));
    assert!(matches!(
        bridge.connect(0x1122_3344_5566),
        Err(WinRtBleError::Unsupported(_))
    ));
    assert!(matches!(
        bridge.resolve_gatt_service(
            0x1122_3344_5566,
            NORDIC_UART_SERVICE_GUID,
            NORDIC_UART_TX_CHAR_GUID,
            NORDIC_UART_RX_CHAR_GUID,
        ),
        Err(WinRtBleError::Unsupported(_))
    ));
    assert!(matches!(
        bridge.write_characteristic(0x1122_3344_5566, 1, &[0xFE, 0x19]),
        Err(WinRtBleError::Unsupported(_))
    ));
    assert!(bridge.disconnect(0x1122_3344_5566).is_ok());
    assert!(!bridge.is_connected(0x1122_3344_5566));

    let transport = WinRtCoolerTransport::unsupported_preview();
    assert!(!transport.is_supported());
    assert!(matches!(
        transport.discover_lct_coolers(),
        Err(WinRtBleError::Unsupported(_))
    ));
    assert!(matches!(
        transport.connect_address(0x1122_3344_5566),
        Err(WinRtBleError::Unsupported(_))
    ));
    assert!(!transport.is_connected());
    assert!(transport.disconnect().is_ok());
}

// ============================================================================
// 4. CPU Controller (`crates/ucc-hardware/src/cpu/controller.rs`)
// ============================================================================

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture file");
}

fn setup_cpu_fixture(root: &Path, core_count: u32, with_pstate: bool, with_acpi_boost: bool) {
    let range = if core_count <= 1 {
        "0".to_string()
    } else {
        format!("0-{}", core_count - 1)
    };
    write_file(&root.join("possible"), &range);
    write_file(&root.join("present"), &range);

    if with_pstate {
        write_file(&root.join("intel_pstate/no_turbo"), "0\n");
        write_file(&root.join("intel_pstate/hwp_dynamic_boost"), "0\n");
    }
    if with_acpi_boost {
        write_file(&root.join("cpufreq/boost"), "1\n");
    }

    for idx in 0..core_count {
        let cpu_dir = root.join(format!("cpu{idx}"));
        if idx > 0 {
            write_file(&cpu_dir.join("online"), "1\n");
        }
        let cpufreq = cpu_dir.join("cpufreq");
        write_file(&cpufreq.join("cpuinfo_min_freq"), "800000\n");
        write_file(&cpufreq.join("cpuinfo_max_freq"), "4500000\n");
        write_file(&cpufreq.join("scaling_min_freq"), "800000\n");
        write_file(&cpufreq.join("scaling_max_freq"), "4500000\n");
        write_file(
            &cpufreq.join("scaling_available_frequencies"),
            "3200000 2400000 800000\n",
        );
        write_file(
            &cpufreq.join("scaling_available_governors"),
            "powersave performance\n",
        );
        write_file(&cpufreq.join("scaling_governor"), "powersave\n");
        write_file(
            &cpufreq.join("energy_performance_available_preferences"),
            "default performance balance_performance balance_power power\n",
        );
        write_file(
            &cpufreq.join("energy_performance_preference"),
            "balance_performance\n",
        );
        write_file(
            &cpufreq.join("scaling_driver"),
            if with_pstate {
                "intel_pstate\n"
            } else {
                "acpi-cpufreq\n"
            },
        );
    }
}

#[test]
fn cpu_controller_invalid_booleans_unsupported_gov_and_acpi_boost() {
    let tmp = TempDir::new().expect("tempdir");
    setup_cpu_fixture(tmp.path(), 2, true, false);

    // Invalid intel_pstate booleans -> None
    write_file(&tmp.path().join("intel_pstate/no_turbo"), "notabool\n");
    write_file(
        &tmp.path().join("intel_pstate/hwp_dynamic_boost"),
        "notabool\n",
    );

    let ctrl = CpuController::new(tmp.path());
    assert_eq!(ctrl.read_intel_pstate_no_turbo(), None);
    assert_eq!(ctrl.read_intel_hwp_dynamic_boost(), None);
    assert!(!ctrl.has_boost());

    // Requesting an unsupported governor across online cores returns InvalidInput
    let err = ctrl
        .set_governor(Some("schedutil"))
        .expect_err("unsupported governor must fail");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Now test acpi-cpufreq boost fallback (no intel_pstate, cpufreq/boost present)
    let acpi_tmp = TempDir::new().expect("acpi tempdir");
    setup_cpu_fixture(acpi_tmp.path(), 2, false, true);
    let acpi_ctrl = CpuController::new(acpi_tmp.path());
    assert!(acpi_ctrl.has_boost());

    // Requesting max_freq <= maximum_available (3200000) disables cpufreq/boost
    acpi_ctrl
        .set_governor_scaling_max_frequency(Some(2_400_000))
        .expect("max freq below boost threshold");
    assert_eq!(
        fs::read_to_string(acpi_tmp.path().join("cpufreq/boost"))
            .expect("read boost")
            .trim(),
        "0"
    );

    // Requesting max_freq = None re-enables cpufreq/boost
    acpi_ctrl
        .set_governor_scaling_max_frequency(None)
        .expect("unbounded max freq enables boost");
    assert_eq!(
        fs::read_to_string(acpi_tmp.path().join("cpufreq/boost"))
            .expect("read boost")
            .trim(),
        "1"
    );

    // Requesting max_freq > maximum_available (3200000) enables cpufreq/boost
    acpi_ctrl.write_boost(false).expect("disable boost");
    acpi_ctrl
        .set_governor_scaling_max_frequency(Some(4_500_000))
        .expect("max freq above base enables boost");
    assert_eq!(
        fs::read_to_string(acpi_tmp.path().join("cpufreq/boost"))
            .expect("read boost")
            .trim(),
        "1"
    );
}

// ============================================================================
// 5. CPU Worker (`crates/ucc-hardware/src/cpu/worker.rs`)
// ============================================================================

#[cfg(unix)]
fn replace_file_with_unwritable_dir(path: &Path) {
    // Replacing a sysfs leaf file with a directory forces EISDIR on open(O_WRONLY)
    // deterministically under both non-root and root (CAP_DAC_OVERRIDE).
    fs::remove_file(path).expect("remove file");
    fs::create_dir(path).expect("create blocking dir");
}

#[cfg(unix)]
#[test]
fn cpu_worker_rollback_paths_on_write_errors() {
    // 1. no_turbo write failure rolls back online cores
    {
        let tmp = TempDir::new().expect("tempdir");
        setup_cpu_fixture(tmp.path(), 2, true, false);
        let mut worker = CpuWorker::new(tmp.path());
        let no_turbo_path = tmp.path().join("intel_pstate/no_turbo");
        replace_file_with_unwritable_dir(&no_turbo_path);

        let mut profile = UccProfile::new("w3-1", "w3-1");
        profile.cpu.online_cores = Some(1);
        profile.cpu.no_turbo = true;

        let err = worker
            .apply_cpu_profile(&profile)
            .expect_err("unwritable no_turbo must fail");
        assert!(err.contains("no_turbo"));
        // cpu1 must be rolled back to online ("1")
        assert_eq!(
            fs::read_to_string(tmp.path().join("cpu1/online"))
                .expect("read online")
                .trim(),
            "1"
        );
    }

    // 2. hwp_dynamic_boost write failure rolls back no_turbo and online cores
    {
        let tmp = TempDir::new().expect("tempdir");
        setup_cpu_fixture(tmp.path(), 2, true, false);
        let mut worker = CpuWorker::new(tmp.path());
        let hwp_path = tmp.path().join("intel_pstate/hwp_dynamic_boost");
        replace_file_with_unwritable_dir(&hwp_path);

        let mut profile = UccProfile::new("w3-2", "w3-2");
        profile.cpu.online_cores = Some(1);
        profile.cpu.no_turbo = true;
        profile.cpu.hwp_dynamic_boost = true;

        let err = worker
            .apply_cpu_profile(&profile)
            .expect_err("unwritable hwp_dynamic_boost must fail");
        assert!(err.contains("hwp_dynamic_boost"));
        assert_eq!(
            fs::read_to_string(tmp.path().join("intel_pstate/no_turbo"))
                .expect("read no_turbo")
                .trim(),
            "0"
        );
    }

    // 3. EPP write failure rolls back prev_epp, prev_gov, and online cores
    {
        let tmp = TempDir::new().expect("tempdir");
        setup_cpu_fixture(tmp.path(), 2, true, false);
        let mut worker = CpuWorker::new(tmp.path());
        let epp_path = tmp
            .path()
            .join("cpu0/cpufreq/energy_performance_preference");
        replace_file_with_unwritable_dir(&epp_path);

        let mut profile = UccProfile::new("w3-3", "w3-3");
        profile.cpu.governor = "powersave".to_string();
        profile.cpu.energy_performance_preference = "power".to_string();

        let err = worker
            .apply_cpu_profile(&profile)
            .expect_err("unwritable EPP must fail");
        assert!(err.contains("EPP"));
    }

    // 4. scaling_min_freq write failure rolls back pstate, freqs, gov, epp, online cores
    // (scaling_min_freq must remain readable so compute_effective_min_freq_cached attempts write)
    {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().expect("tempdir");
        setup_cpu_fixture(tmp.path(), 2, true, false);
        let mut worker = CpuWorker::new(tmp.path());
        let min_freq_path = tmp.path().join("cpu0/cpufreq/scaling_min_freq");
        fs::set_permissions(&min_freq_path, fs::Permissions::from_mode(0o444)).expect("chmod");

        if fs::OpenOptions::new()
            .write(true)
            .open(&min_freq_path)
            .is_err()
        {
            let mut profile = UccProfile::new("w3-4", "w3-4");
            profile.cpu.governor = "performance".to_string();
            profile.cpu.energy_performance_preference = "performance".to_string();
            profile.cpu.min_freq_khz = Some(2_400_000);

            let err = worker
                .apply_cpu_profile(&profile)
                .expect_err("read-only scaling_min_freq must fail");
            assert!(err.contains("min frequency"));
            assert_eq!(
                fs::read_to_string(tmp.path().join("cpu0/cpufreq/scaling_governor"))
                    .expect("read gov")
                    .trim(),
                "powersave"
            );
        }
        fs::set_permissions(&min_freq_path, fs::Permissions::from_mode(0o644)).expect("chmod");
    }

    // 5. scaling_max_freq write failure rolls back gov and epp
    // (scaling_max_freq must remain readable so compute_effective_max_freq_cached attempts write)
    {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().expect("tempdir");
        setup_cpu_fixture(tmp.path(), 2, true, false);
        let mut worker = CpuWorker::new(tmp.path());
        let max_freq_path = tmp.path().join("cpu0/cpufreq/scaling_max_freq");
        fs::set_permissions(&max_freq_path, fs::Permissions::from_mode(0o444)).expect("chmod");

        if fs::OpenOptions::new()
            .write(true)
            .open(&max_freq_path)
            .is_err()
        {
            let mut profile = UccProfile::new("w3-5", "w3-5");
            profile.cpu.governor = "performance".to_string();
            profile.cpu.energy_performance_preference = "performance".to_string();
            profile.cpu.max_freq_khz = Some(3_000_000);

            let err = worker
                .apply_cpu_profile(&profile)
                .expect_err("read-only scaling_max_freq must fail");
            assert!(err.contains("max frequency"));
            assert_eq!(
                fs::read_to_string(tmp.path().join("cpu0/cpufreq/scaling_governor"))
                    .expect("read gov")
                    .trim(),
                "powersave"
            );
        }
        fs::set_permissions(&max_freq_path, fs::Permissions::from_mode(0o644)).expect("chmod");
    }
}

#[test]
fn cpu_worker_unavailable_gov_epp_warnings_and_validation_drift() {
    let tmp = TempDir::new().expect("tempdir");
    setup_cpu_fixture(tmp.path(), 2, true, false);

    let mut worker = CpuWorker::new(tmp.path());

    // Unavailable governor and unavailable explicit EPP succeed with one-shot warning tracking.
    let mut unavail_profile = UccProfile::new("w3-unavail", "w3-unavail");
    unavail_profile.cpu.governor = "nonexistent_gov".to_string();
    unavail_profile.cpu.energy_performance_preference = "nonexistent_epp".to_string();
    worker
        .apply_cpu_profile(&unavail_profile)
        .expect("unavailable gov/epp should warn and succeed");
    // Second call exercises already-warned deduplication path.
    worker
        .apply_cpu_profile(&unavail_profile)
        .expect("second unavailable gov/epp apply");

    // Validation with EPP drift when powersave governor is active -> returns false
    let mut drift_profile = UccProfile::new("w3-drift", "w3-drift");
    drift_profile.cpu.governor = "powersave".to_string();
    drift_profile.cpu.energy_performance_preference = "power".to_string();
    // Fixture currently has EPP = "balance_performance" != "power"
    assert!(!worker.validate_cpu_freq(&drift_profile));

    // Validation when intel_pstate + performance governor owns EPP ("performance") -> returns true
    write_file(
        &tmp.path().join("cpu0/cpufreq/scaling_governor"),
        "performance\n",
    );
    write_file(
        &tmp.path().join("cpu1/cpufreq/scaling_governor"),
        "performance\n",
    );
    write_file(
        &tmp.path()
            .join("cpu0/cpufreq/energy_performance_preference"),
        "performance\n",
    );
    write_file(
        &tmp.path()
            .join("cpu1/cpufreq/energy_performance_preference"),
        "performance\n",
    );
    let mut perf_profile = UccProfile::new("w3-perf", "w3-perf");
    perf_profile.cpu.governor = "performance".to_string();
    perf_profile.cpu.energy_performance_preference = "balance_performance".to_string();
    assert!(worker.validate_cpu_freq(&perf_profile));

    // Missing scaling_governor node is tolerated (None arm) when EPP matches
    perf_profile.cpu.energy_performance_preference = "performance".to_string();
    fs::remove_file(tmp.path().join("cpu0/cpufreq/scaling_governor")).expect("rm gov");
    assert!(worker.validate_cpu_freq(&perf_profile));

    // Invalid online file content on cpu1 -> read_online_state returns (true, None) -> false
    write_file(&tmp.path().join("cpu1/online"), "corrupt\n");
    assert!(!worker.validate_cpu_freq(&perf_profile));
}

// ============================================================================
// 6. Telemetry Collector (`crates/ucc-hardware/src/telemetry/collector.rs`)
// ============================================================================

#[test]
fn telemetry_dgpu_legacy_json_string_and_record_fan_duties() {
    let now = Instant::now();
    let mut sample = DGpuSnapshot::empty(
        GpuVendor::Nvidia,
        Some("0000:01:00.0".into()),
        false,
        true,
        now,
    );
    sample.temp_c = Some(62.0);
    sample.power_w = Some(85.5);

    let with_extras = dgpu_to_legacy_json_string(&sample, Some(15), Some(20));
    let parsed: serde_json::Value = serde_json::from_str(&with_extras).expect("valid json");
    assert_eq!(parsed["ctgpW"], 15);
    assert_eq!(parsed["dynamicBoostW"], 20);

    let without_extras = dgpu_to_legacy_json_string(&sample, None, None);
    let parsed_plain: serde_json::Value =
        serde_json::from_str(&without_extras).expect("valid plain json");
    assert!(parsed_plain.get("ctgpW").is_none());

    // Test record_fan_duties with both, single, and neither present
    let sysfs = Arc::new(MockSysfs::new());
    let history = Arc::new(MetricsHistoryStore::new());
    let collector =
        TelemetryCollector::new(sysfs, TelemetryConfig::default(), Arc::clone(&history));

    collector.record_fan_duties(1_000, Some(45), Some(55));
    collector.record_fan_duties(2_000, Some(50), None);
    collector.record_fan_duties(3_000, None, Some(60));
    collector.record_fan_duties(4_000, None, None);

    let json_str = history.query_since_json(0);
    let hist_val: serde_json::Value = serde_json::from_str(&json_str).expect("history json");
    let cpu_fan = hist_val["cpuFanDuty"].as_array().expect("cpuFanDuty array");
    let gpu_fan = hist_val["gpuFanDuty"].as_array().expect("gpuFanDuty array");
    assert_eq!(cpu_fan.len(), 2);
    assert_eq!(gpu_fan.len(), 2);
}

#[test]
fn telemetry_intel_igpu_hwmon_energy_32bit_wraparound_and_backward_jump() {
    let sysfs = Arc::new(MockSysfs::new());
    let sys_root = PathBuf::from("/mock_sys_root");
    let card_path = sys_root.join("sys/class/drm/card0");
    let energy_path = card_path.join("device/hwmon/hwmon0/energy1_input");

    sysfs.set_file(card_path.join("device/vendor"), "0x8086\n");
    sysfs.set_file(card_path.join("device/device"), "0x7d51\n");
    sysfs.set_file(card_path.join("device/class"), "0x030000\n");

    let initial_uj = u64::from(u32::MAX) - 2_000_000;
    sysfs.set_file(&energy_path, format!("{initial_uj}\n"));

    let history = Arc::new(MetricsHistoryStore::new());
    let config = TelemetryConfig {
        sys_root: sys_root.clone(),
        intel_card_path: Some(card_path.clone()),
        ..Default::default()
    };
    let mut collector = TelemetryCollector::new(sysfs.clone(), config, history);

    let t0 = Instant::now();
    // First poll establishes baseline
    let s0 = collector.poll(t0, 1_000);
    assert!(s0.igpu.as_ref().and_then(|g| g.power_w).is_none());

    // Second poll wraps across u32::MAX: delta = 2_000_001 + 3_000_000 = 5_000_001 uJ over 1s => ~5.0 W
    sysfs.set_file(&energy_path, "3000000\n");
    let s1 = collector.poll(t0 + Duration::from_secs(1), 2_000);
    let watts = s1
        .igpu
        .as_ref()
        .and_then(|g| g.power_w)
        .expect("32-bit wraparound must yield power_w");
    assert!(
        (watts - 5.0).abs() < 0.05,
        "unexpected wrapped watts: {watts}"
    );

    // Third poll jumps above u32::MAX to establish a >32-bit baseline
    let high_uj = u64::from(u32::MAX) + 10_000_000;
    sysfs.set_file(&energy_path, format!("{high_uj}\n"));
    let _ = collector.poll(t0 + Duration::from_secs(2), 3_000);

    // Fourth poll drops below high_uj: prev_uj > u32::MAX so wraparound is rejected (None)
    sysfs.set_file(&energy_path, "1000000\n");
    let s3 = collector.poll(t0 + Duration::from_secs(3), 4_000);
    assert!(s3.igpu.as_ref().and_then(|g| g.power_w).is_none());
}

// ============================================================================
// 7. Platform (`crates/ucc-hardware/src/platform.rs`)
// ============================================================================

struct MinimalPlatformBackend;

impl PlatformBackend for MinimalPlatformBackend {
    fn kind(&self) -> PlatformBackendKind {
        PlatformBackendKind::Mock
    }

    fn is_available(&self) -> bool {
        true
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities::default(),
            tdp_channels: 0,
            perf_profiles_available: 0,
        }
    }

    fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
        Err(PlatformError::SensorUnavailable(fan_idx))
    }

    fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
        Err(PlatformError::SensorUnavailable(fan_idx))
    }

    fn set_fan_speed_percent(&self, _fan_idx: usize, _percent: u8) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn read_tdp_limits(&self, _index: usize) -> Result<(i32, i32), PlatformError> {
        Err(PlatformError::Unsupported("no tdp"))
    }

    fn read_tdp(&self, _index: usize) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported("no tdp"))
    }

    fn set_tdp(&self, _index: usize, _watts: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("no tdp"))
    }

    fn set_perf_profile(&self, _value: i32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_mode_enable(&self, _enabled: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_mode(&self, _mode: i32) -> Result<(), PlatformError> {
        Ok(())
    }
}

fn verified_proof(owner_generation: u64, cycle_seq: u64) -> Option<ThermalCycleProof> {
    ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation,
        cycle_seq,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
}

#[test]
fn platform_default_trait_methods_and_mock_deadman_validation_edges() {
    // ThermalCycleProof::issue_verified rejects zero generation or zero cycle_seq
    assert!(verified_proof(0, 1).is_none());
    assert!(verified_proof(1, 0).is_none());
    let valid_proof = verified_proof(1, 1).expect("non-zero proof");

    // Default trait methods on MinimalPlatformBackend fail closed for proof-gated heartbeat
    let minimal = MinimalPlatformBackend;
    assert!(!minimal.is_deadman_lease_claimed());
    assert!(matches!(
        minimal.heartbeat_deadman_with_proof(valid_proof),
        Err(PlatformError::Unsupported(_))
    ));

    // MockPlatformBackend argument validation
    let mock = MockPlatformBackend::uniwill_default();
    assert!(matches!(
        mock.set_tcc_offset(41),
        Err(PlatformError::InvalidArgument(_))
    ));
    for &(start, end) in &[(10, 80), (96, 100), (80, 80), (80, 101)] {
        assert!(matches!(
            mock.set_charge_thresholds(start, end),
            Err(PlatformError::InvalidArgument(_))
        ));
    }

    // Unclaimed deadman lease behaviors
    assert!(!mock.is_deadman_lease_claimed());
    assert_eq!(mock.deadman_last_proof_cycle_seq(), 0);
    assert!(mock.heartbeat_deadman().is_ok());
    assert_eq!(mock.mock_heartbeat_count(), 0);
    assert!(matches!(
        mock.heartbeat_deadman_with_proof(verified_proof(1, 1).expect("proof")),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Claimed deadman lease behaviors
    mock.set_mock_deadman_lease_claimed(true);
    let active_gen = mock.deadman_owner_generation().expect("active generation");
    assert!(mock.heartbeat_deadman().is_ok());
    assert_eq!(mock.mock_heartbeat_count(), 1);

    // Mismatched owner_generation rejected
    let wrong_gen = verified_proof(active_gen + 99, 1).expect("wrong gen proof");
    assert!(matches!(
        mock.heartbeat_deadman_with_proof(wrong_gen),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Valid proof accepted; replay of same cycle_seq rejected
    let p1 = verified_proof(active_gen, 5).expect("p1");
    assert!(mock.heartbeat_deadman_with_proof(p1).is_ok());
    assert_eq!(mock.deadman_last_proof_cycle_seq(), 5);
    let replay = verified_proof(active_gen, 5).expect("replay");
    assert!(matches!(
        mock.heartbeat_deadman_with_proof(replay),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Write failure during heartbeat_deadman_with_proof revokes lease
    mock.set_fail_writes(true);
    let p2 = verified_proof(active_gen, 6).expect("p2");
    assert!(matches!(
        mock.heartbeat_deadman_with_proof(p2),
        Err(PlatformError::Unavailable)
    ));
    assert!(!mock.is_deadman_lease_claimed());

    // Write failure during plain heartbeat_deadman also revokes lease
    mock.set_mock_deadman_lease_claimed(true);
    assert!(matches!(
        mock.heartbeat_deadman(),
        Err(PlatformError::Unavailable)
    ));
    assert!(!mock.is_deadman_lease_claimed());
}

// ============================================================================
// 8. Devices Controller (`crates/ucc-hardware/src/devices/controller.rs`)
// ============================================================================

#[test]
fn devices_default_process_runner_and_utf8_name_truncation() {
    let runner = default_process_runner();
    // Untrusted binary is rejected immediately
    assert!(!runner("/bin/sh", &["-c", "true"]));

    // Trusted binary (`systemctl --version`) populates and reuses the static path cache when present
    if Path::new("/usr/bin/systemctl").exists() || Path::new("/bin/systemctl").exists() {
        let _ = runner("systemctl", &["--version"]);
        let _ = runner("systemctl", &["--version"]);
    }

    // Multi-byte UTF-8 product name exceeding 512 bytes truncates on a valid char boundary
    let tmp = TempDir::new().expect("tempdir");
    let sys_dir = tmp.path().join("sys");
    let proc_dir = tmp.path().join("proc");
    fs::create_dir_all(&proc_dir).expect("mkdir proc");

    let usb_dev = sys_dir.join("bus/usb/devices/1-1");
    write_file(&usb_dev.join("power/control"), "on\n");
    // 511 ASCII bytes + multi-byte UTF-8 char ("é" = 2 bytes) forces char-boundary retreat
    let long_utf8_name = format!("{}{}", "a".repeat(511), "ééé");
    write_file(&usb_dev.join("product"), &long_utf8_name);

    let ctrl = PowerDeviceController::new(
        &sys_dir,
        &proc_dir,
        Arc::new(|_, _| true),
        tmp.path().join("bin"),
    );
    let scanned = ctrl.scan();
    let devices = scanned["devices"].as_array().expect("devices array");
    let usb = devices
        .iter()
        .find(|d| d["path"] == "/sys/bus/usb/devices/1-1/power/control")
        .expect("usb device discovered");
    let name = usb["name"].as_str().expect("device name");
    assert!(name.len() <= 512);
    assert!(name.ends_with('a'));
}

// ============================================================================
// 9. Windows WMI EC Backend (`crates/ucc-hardware/src/windows_wmi.rs`)
// ============================================================================

#[test]
fn windows_wmi_rollback_charge_thresholds_ctgp_boost_and_perf_profile_guards() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(uwcc_ec_reg::PROJECT_ID, CHASSIS_PROJECT_0X1A as u8);
    transport.set_reg(ec_reg::AP_OEM, 0x00);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x00);
    // Fail the second register write in enable_custom_mode_0x1a_locked so AP_OEM must roll back
    transport.set_fail_write_reg(Some(uwcc_ec_reg::CUSTOM_MODE_CTRL));

    let backend = WindowsWmiEcBackend::new(transport.clone(), WmiPlatformLimits::default());
    assert!(matches!(
        backend.set_perf_profile(3),
        Err(PlatformError::Unavailable)
    ));
    // AP_OEM must be restored to 0x00 by rollback_custom_mode_0x1a_locked
    assert_eq!(transport.get_reg(ec_reg::AP_OEM), Some(0x00));
    transport.set_fail_write_reg(None);

    // Invalid charge end threshold (raw 0 -> decoded <= 20) -> InvalidArgument
    transport.set_reg(ec_reg::CHARGE_END_THRESHOLD, 0x0A);
    assert!(matches!(
        backend.read_charge_thresholds(),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Valid end threshold (80) with out-of-range start threshold (0) falls back to end - 5 = 75
    transport.set_reg(ec_reg::CHARGE_END_THRESHOLD, 80 | 0x80);
    transport.set_reg(ec_reg::CHARGE_START_THRESHOLD, 0);
    assert_eq!(
        backend.read_charge_thresholds().expect("fallback start"),
        (75, 80)
    );

    // cTGP and Dynamic Boost 0xFF sentinel -> Unavailable; >100 -> InvalidArgument
    transport.set_reg(ec_reg::CTGP_OFFSET_WATTS, u8::MAX);
    assert!(matches!(
        backend.read_ctgp_offset_watts(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_ctgp_offset_watts(101),
        Err(PlatformError::InvalidArgument(_))
    ));

    transport.set_reg(ec_reg::DYNAMIC_BOOST_WATTS, u8::MAX);
    assert!(matches!(
        backend.read_dynamic_boost_watts(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_dynamic_boost_watts(101),
        Err(PlatformError::InvalidArgument(_))
    ));

    // perf_profiles_available < 2 -> Unsupported
    let limited = WindowsWmiEcBackend::new(
        transport,
        WmiPlatformLimits {
            perf_profiles_available: 1,
            ..WmiPlatformLimits::default()
        },
    );
    assert!(matches!(
        limited.set_perf_profile(1),
        Err(PlatformError::Unsupported(_))
    ));
}

// ============================================================================
// 10. Sysfs (`crates/ucc-hardware/src/sysfs.rs`)
// ============================================================================

#[test]
fn sysfs_large_read_overflow_invalid_utf8_and_long_path_readlink_fallback() {
    let tmp = TempDir::new().expect("tempdir");
    let root = SysfsRoot::custom(tmp.path());
    let scoped = ScopedSysfs::new(SysfsRoot::custom(tmp.path()));

    // 1. Valid UTF-8 file larger than the 512-byte stack buffer (>512 bytes, <=64 KiB)
    let large_text = "x".repeat(1024);
    write_file(&tmp.path().join("large.txt"), &format!("{large_text}\n"));
    assert_eq!(
        root.read_string("large.txt").expect("read >512B file"),
        large_text
    );
    assert_eq!(
        scoped
            .read(Path::new("large.txt"))
            .expect("scoped read >512B"),
        large_text
    );

    // 2. Oversized file (>64 KiB) rejected with InvalidData
    let oversized = vec![b'a'; 65 * 1024];
    fs::write(tmp.path().join("oversized.txt"), oversized).expect("write oversized");
    let err = root
        .read_string("oversized.txt")
        .expect_err("oversized file must fail");
    assert_eq!(io::Error::from(err).kind(), io::ErrorKind::InvalidData);

    // 3. Large (>512B) invalid UTF-8 file rejected with InvalidData
    let mut bad_utf8 = vec![b'a'; 600];
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    fs::write(tmp.path().join("bad_utf8.bin"), bad_utf8).expect("write bad utf8");
    let err = root
        .read_string("bad_utf8.bin")
        .expect_err("invalid utf8 must fail");
    assert_eq!(io::Error::from(err).kind(), io::ErrorKind::InvalidData);

    // 4. Deeply nested path >512 bytes triggers Linux-only fs::read_link fallback in verify_fd_in_root
    #[cfg(target_os = "linux")]
    {
        let mut deep_rel = PathBuf::new();
        for i in 0..20 {
            deep_rel.push(format!("segment_{i:02}_padding_for_long_path"));
        }
        let deep_file_rel = deep_rel.join("node.txt");
        write_file(&tmp.path().join(&deep_file_rel), "deep-ok\n");
        assert_eq!(
            root.read_string(&deep_file_rel)
                .expect("read deeply nested path"),
            "deep-ok"
        );
    }
}
