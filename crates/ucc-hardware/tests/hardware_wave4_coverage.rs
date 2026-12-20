// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave-4 deterministic integration tests for `ucc-hardware`.
//!
//! Covers remaining uncovered behavioral paths across `traits`, `platform`, `ioctl`,
//! `devices::whitelist`, `uwcc` (`uapi`, `mod`, `ramfan`), `nvml`, `telemetry` (`gpu`,
//! `collector`, `cpu`, `history`), `fan_controller`, `windows_power`, `windows_lid`,
//! and `cpu::controller` using `MockSysfs`, `ScopedSysfs`, and `TempDir` with zero host I/O.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use ucc_core::{FanPoint, FanProfile, UccProfile};
use ucc_hardware::devices::is_valid_path;
use ucc_hardware::ioctl::TuxedoIoDevice;
#[cfg(unix)]
use ucc_hardware::nvml::NvmlWrapper;
use ucc_hardware::nvml::{
    GpuRuntimeStatus, NvidiaPowerGuard, NvmlError, WindowsD3ColdProbe, WindowsGpuPowerEntry,
};
use ucc_hardware::telemetry::{
    igpu_to_legacy_json_string, read_intel_igpu_sysfs, CpuTelemetryReader, MetricId,
};
use ucc_hardware::uwcc::ramfan::{RamFanCurve, RamFanTableMode};
use ucc_hardware::uwcc::uapi::{
    UwccHeartbeat, UwccInfo, UwccMuxState, UwccSmrw, UwccTransport, UwccWmiEvent, UWCC_API_VERSION,
    UWCC_FLAG_HAS_DEADMAN_TOKEN, UWCC_FLAG_HAS_EC, UWCC_FLAG_HAS_HWMON, UWCC_FLAG_HAS_MUX,
    UWCC_FLAG_HAS_PWBT, UWCC_FLAG_HAS_PWDB, UWCC_FLAG_HAS_PWUP, UWCC_FLAG_HAS_SMRW,
    UWCC_FLAG_HAS_WMI_EVENTS,
};
use ucc_hardware::windows_lid::{
    LidSwitchState, MockWindowsLidTransport, WindowsLidMonitor, GUID_LIDSWITCH_STATE_CHANGE_BYTES,
};
use ucc_hardware::windows_power::{
    ActiveSchemeScope, BoostMode, PowerGuid, WindowsPowerController, WindowsPowerError,
    WindowsPowerSource, WindowsPowerTransport, GUID_PROCESSOR_PERF_BOOST_MODE1,
    GUID_PROCESSOR_THROTTLE_MAXIMUM1, GUID_PROCESSOR_THROTTLE_MINIMUM1,
};
use ucc_hardware::{
    ec_reg, uwcc_ec_reg, CpuController, DeviceCapabilities, FanController, MetricsHistoryStore,
    MockPlatformBackend, MockSysfs, MockUwccTransport, PlatformBackend, PlatformBackendKind,
    PlatformCapabilities, PlatformError, ScopedSysfs, Sysfs, SysfsRoot, TelemetryCollector,
    TelemetryConfig, ThermalCycleEvidence, ThermalCycleProof, ThermalPolicyVerdict, UwccBackend,
    CHASSIS_PROJECT_0X1A, DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
};

// ============================================================================
// 1. Traits & Platform Default Methods (`traits.rs`, `platform.rs`, `ioctl.rs`)
// ============================================================================

struct MinimalSysfs;

impl Sysfs for MinimalSysfs {
    fn read(&self, _path: &Path) -> Result<String, io::Error> {
        Err(io::Error::new(io::ErrorKind::NotFound, "stub"))
    }

    fn write(&self, _path: &Path, _content: &str) -> Result<(), io::Error> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "stub"))
    }

    fn exists(&self, _path: &Path) -> bool {
        false
    }

    fn read_dir(&self, _path: &Path) -> Result<Vec<PathBuf>, io::Error> {
        Ok(Vec::new())
    }
}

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

    fn read_fan_speed_percent(&self, _fan_index: usize) -> Result<u8, PlatformError> {
        Ok(0)
    }

    fn read_fan_temp(&self, _fan_index: usize) -> Result<i32, PlatformError> {
        Ok(40)
    }

    fn set_fan_speed_percent(&self, _fan_index: usize, _percent: u8) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn read_tdp(&self, _index: usize) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported("tdp"))
    }

    fn read_tdp_limits(&self, _index: usize) -> Result<(i32, i32), PlatformError> {
        Err(PlatformError::Unsupported("tdp"))
    }

    fn set_tdp(&self, _index: usize, _watts: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("tdp"))
    }

    fn set_perf_profile(&self, _code: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("perf"))
    }

    fn set_mode_enable(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("mode_enable"))
    }

    fn set_mode(&self, _mode: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("mode"))
    }
}

#[test]
fn default_sysfs_is_host_flag_and_platform_deadman_proof_seq() {
    let sysfs = MinimalSysfs;
    assert!(!sysfs.is_host_sysfs());

    let backend = MinimalPlatformBackend;
    assert_eq!(backend.deadman_last_proof_cycle_seq(), 0);
}

#[test]
fn ioctl_is_device_available_checks_isolated_tempdir_only() {
    let tmp = TempDir::new().expect("tempdir");
    let present = tmp.path().join("fake_dev");
    let absent = tmp.path().join("missing_dev");
    fs::write(&present, b"").expect("create fake dev");

    // Regular file in tempdir is rejected on Unix (requires char device) and stubbed false on non-Unix
    assert!(!TuxedoIoDevice::is_device_available(&present));
    assert!(!TuxedoIoDevice::is_device_available(&absent));
}

// ============================================================================
// 2. Devices Whitelist (`devices/whitelist.rs`)
// ============================================================================

#[test]
fn devices_whitelist_rejects_pci_bdf_missing_colon_and_accepts_valid_vmd() {
    assert!(!is_valid_path(
        "pci",
        "/sys/bus/pci/devices/00000100.0/power/control"
    ));
    assert!(is_valid_path(
        "pci",
        "/sys/bus/pci/devices/0000:01:00.0/power/control"
    ));
    assert!(is_valid_path(
        "pci",
        "/sys/bus/pci/devices/10000:e0:06.0/power/control"
    ));
}

// ============================================================================
// 3. UWCC UAPI, Backend, and RamFan (`uwcc/uapi.rs`, `uwcc/mod.rs`, `uwcc/ramfan.rs`)
// ============================================================================

fn full_uwcc_flags() -> u32 {
    UWCC_FLAG_HAS_EC
        | UWCC_FLAG_HAS_SMRW
        | UWCC_FLAG_HAS_PWUP
        | UWCC_FLAG_HAS_WMI_EVENTS
        | UWCC_FLAG_HAS_HWMON
        | UWCC_FLAG_HAS_PWBT
        | UWCC_FLAG_HAS_PWDB
        | UWCC_FLAG_HAS_MUX
        | UWCC_FLAG_HAS_DEADMAN_TOKEN
}

fn uwcc_info_with(project_id: u32) -> UwccInfo {
    UwccInfo {
        api_version: UWCC_API_VERSION,
        project_id,
        flags: full_uwcc_flags(),
        ..Default::default()
    }
}

struct StubUwccTransport;

impl UwccTransport for StubUwccTransport {
    fn is_available(&self) -> bool {
        true
    }

    fn get_info(&self) -> Result<UwccInfo, PlatformError> {
        Ok(uwcc_info_with(CHASSIS_PROJECT_0X1A))
    }

    fn ec_read(&self, _addr: u16) -> Result<u8, PlatformError> {
        Ok(0)
    }

    fn ec_write(&self, _addr: u16, _val: u8) -> Result<(), PlatformError> {
        Ok(())
    }

    fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
        Ok(req)
    }

    fn pwup(&self, _enable: bool, _level: u32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        Ok(None)
    }
}

struct BadTokenUwccTransport {
    returned_gen: AtomicU64,
}

impl UwccTransport for BadTokenUwccTransport {
    fn is_available(&self) -> bool {
        true
    }

    fn get_info(&self) -> Result<UwccInfo, PlatformError> {
        Ok(uwcc_info_with(CHASSIS_PROJECT_0X1A))
    }

    fn ec_read(&self, _addr: u16) -> Result<u8, PlatformError> {
        Ok(0)
    }

    fn ec_write(&self, _addr: u16, _val: u8) -> Result<(), PlatformError> {
        Ok(())
    }

    fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
        Ok(req)
    }

    fn pwup(&self, _enable: bool, _level: u32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        Ok(None)
    }

    fn heartbeat(&self, mut req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
        req.owner_generation = self.returned_gen.load(Ordering::Relaxed);
        Ok(req)
    }
}

#[test]
fn uwcc_uapi_default_heartbeat_and_token_seq_validation() {
    // Default UwccTransport::heartbeat returns Unsupported
    let stub = StubUwccTransport;
    assert!(matches!(
        stub.heartbeat(UwccHeartbeat::default()),
        Err(PlatformError::Unsupported(_))
    ));

    // Kernel returning invalid owner_generation (0 or u64::MAX) on CLAIM fails closed
    let bad = BadTokenUwccTransport {
        returned_gen: AtomicU64::new(0),
    };
    assert!(matches!(
        bad.claim_fan_owner(0),
        Err(PlatformError::InvalidArgument(_))
    ));
    bad.returned_gen.store(u64::MAX, Ordering::Relaxed);
    assert!(matches!(
        bad.claim_fan_owner(0),
        Err(PlatformError::InvalidArgument(_))
    ));

    // send_fan_heartbeat rejects invalid owner_generation and seq == u64::MAX
    let mock = MockUwccTransport::new();
    mock.set_info(uwcc_info_with(CHASSIS_PROJECT_0X1A));
    assert!(matches!(
        mock.send_fan_heartbeat(1, 0, 0),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        mock.send_fan_heartbeat(1, u64::MAX, 0),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        mock.send_fan_heartbeat(u64::MAX, 1, 0),
        Err(PlatformError::InvalidArgument(_))
    ));
}

#[derive(Clone, Copy)]
enum InjectedWriteFault {
    None,
    EstaleOnce,
    PermissionDeniedOnce,
    EstaleAlways,
}

struct FaultingUwccTransport {
    inner: Arc<MockUwccTransport>,
    target_reg: Mutex<Option<u16>>,
    fault: Mutex<InjectedWriteFault>,
}

impl FaultingUwccTransport {
    fn new(inner: Arc<MockUwccTransport>) -> Self {
        Self {
            inner,
            target_reg: Mutex::new(None),
            fault: Mutex::new(InjectedWriteFault::None),
        }
    }

    fn inject(&self, reg: u16, fault: InjectedWriteFault) {
        *self.target_reg.lock().unwrap() = Some(reg);
        *self.fault.lock().unwrap() = fault;
    }

    fn clear(&self) {
        *self.target_reg.lock().unwrap() = None;
        *self.fault.lock().unwrap() = InjectedWriteFault::None;
    }
}

impl UwccTransport for FaultingUwccTransport {
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn get_info(&self) -> Result<UwccInfo, PlatformError> {
        self.inner.get_info()
    }

    fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
        self.inner.ec_read(addr)
    }

    fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
        let matched = *self.target_reg.lock().unwrap() == Some(addr);
        if matched {
            let mut fault = self.fault.lock().unwrap();
            match *fault {
                InjectedWriteFault::None => {}
                InjectedWriteFault::EstaleOnce => {
                    *fault = InjectedWriteFault::None;
                    #[cfg(unix)]
                    let source = io::Error::from_raw_os_error(libc::ESTALE);
                    #[cfg(not(unix))]
                    let source = io::Error::new(io::ErrorKind::BrokenPipe, "stale lease");
                    return Err(PlatformError::Io {
                        context: "injected ESTALE",
                        source,
                    });
                }
                InjectedWriteFault::PermissionDeniedOnce => {
                    *fault = InjectedWriteFault::None;
                    return Err(PlatformError::Io {
                        context: "injected PermissionDenied",
                        source: io::Error::new(io::ErrorKind::PermissionDenied, "lease required"),
                    });
                }
                InjectedWriteFault::EstaleAlways => {
                    #[cfg(unix)]
                    let source = io::Error::from_raw_os_error(libc::ESTALE);
                    #[cfg(not(unix))]
                    let source = io::Error::new(io::ErrorKind::BrokenPipe, "stale lease");
                    return Err(PlatformError::Io {
                        context: "injected ESTALE",
                        source,
                    });
                }
            }
        }
        self.inner.ec_write(addr, val)
    }

    fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
        self.inner.smrw(req)
    }

    fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.pwup(enable, level)
    }

    fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
        self.inner.set_gpu_power(op, value)
    }

    fn mux_get(&self) -> Result<UwccMuxState, PlatformError> {
        self.inner.mux_get()
    }

    fn mux_set(&self, boot_mode: u32) -> Result<(), PlatformError> {
        self.inner.mux_set(boot_mode)
    }

    fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
        self.inner.heartbeat(req)
    }

    fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        self.inner.poll_event()
    }
}

#[test]
fn uwcc_tcc_compat_lease_rejected_and_deadman_last_proof_seq() {
    let mock = Arc::new(MockUwccTransport::new());
    mock.set_info(uwcc_info_with(CHASSIS_PROJECT_0X1A));
    let transport = Arc::new(FaultingUwccTransport::new(Arc::clone(&mock)));
    let sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, Some(sysfs));

    // 1. ESTALE on 0x0786 triggers is_deadman_lease_rejected -> claim + retry succeeds
    transport.inject(uwcc_ec_reg::TCC_OFFSET_C, InjectedWriteFault::EstaleOnce);
    backend
        .set_tcc_offset(10)
        .expect("tcc offset succeeds after ESTALE claim");
    assert!(backend.is_deadman_lease_claimed());
    let owner_gen = backend
        .deadman_owner_generation()
        .expect("claimed owner_generation");
    assert!(owner_gen >= 1);

    // 2. Consuming a ThermalCycleProof updates deadman_last_proof_cycle_seq
    let proof = ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: owner_gen,
        cycle_seq: 7,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .expect("valid proof");
    backend
        .heartbeat_deadman_with_proof(proof)
        .expect("proof heartbeat succeeds");
    assert_eq!(backend.deadman_last_proof_cycle_seq(), 7);

    // 3. PermissionDenied (no raw_os_error) on 0x0786 hits ErrorKind::PermissionDenied fallback
    transport.inject(
        uwcc_ec_reg::TCC_OFFSET_C,
        InjectedWriteFault::PermissionDeniedOnce,
    );
    backend
        .set_tcc_offset(12)
        .expect("tcc offset succeeds after PermissionDenied claim");
    assert_eq!(mock.get_reg(uwcc_ec_reg::TCC_OFFSET_C), Some(12 | 0x80));
}

#[test]
fn uwcc_tdp_boost_and_ramfan_unified_and_error_rollbacks() {
    // Part A: Chassis 0x1A TDP ESTALE lease invalidation, fan boost ESTALE, RamFan Unified & rollback
    let mock = Arc::new(MockUwccTransport::new());
    mock.set_info(uwcc_info_with(CHASSIS_PROJECT_0X1A));
    mock.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    mock.set_reg(ec_reg::PL1_WATTS, 45);
    mock.set_reg(ec_reg::PL2_WATTS, 65);
    mock.set_reg(ec_reg::PL4_WATTS, 90);
    let transport = Arc::new(FaultingUwccTransport::new(Arc::clone(&mock)));
    let sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, Some(sysfs));

    // Claim deadman lease via fan speed write
    backend.set_fan_speed_percent(0, 60).expect("claim deadman");
    assert!(backend.is_deadman_lease_claimed());

    // TDP write fails with ESTALE -> invalidates deadman lease and rolls back custom mode
    transport.inject(ec_reg::PL1_WATTS, InjectedWriteFault::EstaleAlways);
    assert!(backend.set_tdp(0, 50).is_err());
    assert!(!backend.is_deadman_lease_claimed());
    transport.clear();

    // set_fan_boost(true) fails on FAN_MANUAL_MODE with ESTALE -> invalidates deadman lease
    mock.set_reg(ec_reg::FAN_MANUAL_MODE, 0x00);
    transport.inject(ec_reg::FAN_MANUAL_MODE, InjectedWriteFault::EstaleOnce);
    assert!(backend.set_fan_boost(true).is_err());
    assert!(!backend.is_deadman_lease_claimed());
    transport.clear();

    // Apply RamFan curve with RamFanTableMode::Unified (clears SPLIT_TABLES bit)
    let unified_curve = RamFanCurve::balanced_default().with_table_mode(RamFanTableMode::Unified);
    backend
        .apply_ramfan_curve(&unified_curve)
        .expect("apply unified ramfan curve");
    assert_eq!(
        mock.get_reg(uwcc_ec_reg::OEM_BYTE5).unwrap_or(0) & 0x80,
        0,
        "Unified mode must clear SPLIT_TABLES bit"
    );

    // Apply RamFan curve failure when custom mode is already active & AP_OEM_6 has UNIVERSAL_FAN_BIT == 0
    // triggers FAN_MODE_USER_BIT cleanup in error handler.
    mock.set_reg(ec_reg::AP_OEM, ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT);
    mock.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_CTRL,
        uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
    );
    mock.set_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_reg::CUSTOM_MODE_CUME_BIT);
    mock.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
    );
    mock.set_reg(uwcc_ec_reg::AP_OEM_6, 0x00);
    mock.set_reg(ec_reg::FAN_MANUAL_MODE, uwcc_ec_reg::FAN_MODE_USER_BIT);
    let split_curve = RamFanCurve::balanced_default().with_table_mode(RamFanTableMode::Split);
    transport.inject(0x0F00, InjectedWriteFault::EstaleOnce);
    assert!(backend.apply_ramfan_curve(&split_curve).is_err());
    assert_eq!(
        mock.get_reg(ec_reg::FAN_MANUAL_MODE).unwrap_or(0) & uwcc_ec_reg::FAN_MODE_USER_BIT,
        0,
        "failed RamFan apply with disarmed AP_OEM_6 must clear FAN_MODE_USER_BIT"
    );
    transport.clear();

    // Part B: Non-0x1A chassis set_tdp when AP_OEM_ENABLE_MANUAL_CTRL_BIT is initially 0
    let legacy_mock = Arc::new(MockUwccTransport::new());
    legacy_mock.set_info(uwcc_info_with(0x0001));
    legacy_mock.set_reg(ec_reg::AP_OEM, 0x00);
    legacy_mock.set_reg(ec_reg::PL1_WATTS, 45);
    let legacy_sysfs: Arc<dyn Sysfs> = Arc::new(MockSysfs::new());
    let legacy_backend = UwccBackend::new(legacy_mock.clone(), None, Some(legacy_sysfs));
    legacy_backend
        .set_tdp(0, 50)
        .expect("non-0x1a set_tdp succeeds");
    assert_ne!(
        legacy_mock.get_reg(ec_reg::AP_OEM).unwrap_or(0) & ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
        0
    );
}

// ============================================================================
// 4. NVML Windows Probe Edge Paths (`nvml.rs`)
// ============================================================================

struct ScriptedWindowsProbe {
    state: Mutex<Result<Vec<WindowsGpuPowerEntry>, NvmlError>>,
}

impl ScriptedWindowsProbe {
    fn new(initial: Result<Vec<WindowsGpuPowerEntry>, NvmlError>) -> Self {
        Self {
            state: Mutex::new(initial),
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn set(&self, next: Result<Vec<WindowsGpuPowerEntry>, NvmlError>) {
        *self.state.lock().unwrap() = next;
    }
}

impl WindowsD3ColdProbe for ScriptedWindowsProbe {
    fn probe_nvidia_gpus(&self) -> Result<Vec<WindowsGpuPowerEntry>, NvmlError> {
        match &*self.state.lock().unwrap() {
            Ok(v) => Ok(v.clone()),
            Err(NvmlError::GpuSuspended) => Err(NvmlError::GpuSuspended),
            Err(NvmlError::NoGpuFound) => Err(NvmlError::NoGpuFound),
            Err(NvmlError::NvmlCall(c)) => Err(NvmlError::NvmlCall(*c)),
            Err(_) => Err(NvmlError::GpuSuspended),
        }
    }
}

#[test]
fn nvml_power_guard_windows_probe_error_and_root_path() {
    let probe = Arc::new(ScriptedWindowsProbe::new(Err(NvmlError::GpuSuspended)));
    let guard = NvidiaPowerGuard::with_windows_probe(probe.clone());

    // Error from probe -> Unknown runtime status (hits get_windows_status_by_bdf Err arm)
    assert_eq!(
        guard.get_runtime_status(Path::new("/sys/bus/pci/devices/0000:01:00.0")),
        GpuRuntimeStatus::Unknown
    );
    // Path with no file_name() -> Unknown
    assert_eq!(
        guard.get_runtime_status(Path::new("/")),
        GpuRuntimeStatus::Unknown
    );
    assert!(!guard.is_device_awake(0));
    assert!(!guard.is_dgpu_awake());
}

#[cfg(unix)]
fn compile_mock_so(dir: &Path, name: &str, c_source: &str) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let so_path = dir.join(format!("lib{name}.so"));
    fs::write(&c_path, c_source).expect("write c source");
    let status = std::process::Command::new("cc")
        .args(["-shared", "-fPIC", "-O2", "-o"])
        .arg(&so_path)
        .arg(&c_path)
        .status()
        .expect("invoke cc");
    assert!(status.success(), "cc failed for {name}");
    so_path
}

#[cfg(unix)]
#[test]
fn nvml_windows_probe_index_only_drift_and_nvapi_permanent_failure() {
    // Use CARGO_TARGET_TMPDIR so the compiled .so lives on an executable filesystem.
    let target_tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(&target_tmp).expect("create target tmp");
    let tmp = TempDir::new_in(&target_tmp).expect("tempdir in target tmp");

    let common_nvml = r#"
        #include <string.h>
        typedef struct { unsigned int gpu; unsigned int memory; } nvmlUtilization_t;
        typedef struct { unsigned long long total; unsigned long long free; unsigned long long used; } nvmlMemory_t;
        unsigned int nvmlInit_v2(void) { return 0; }
        unsigned int nvmlShutdown(void) { return 0; }
        unsigned int nvmlDeviceGetCount_v2(unsigned int *c) { *c = 1; return 0; }
        unsigned int nvmlDeviceGetHandleByIndex_v2(unsigned int idx, void **dev) {
            if (idx != 0) return 6;
            *dev = (void*)0x1234;
            return 0;
        }
        unsigned int nvmlDeviceGetName(void *dev, char *name, unsigned int len) {
            (void)dev; strncpy(name, "Mock GPU", len); if (len > 0) name[len - 1] = '\0'; return 0;
        }
        unsigned int nvmlDeviceGetTemperature(void *dev, unsigned int st, unsigned int *t) {
            (void)dev; (void)st; *t = 55; return 0;
        }
        unsigned int nvmlDeviceGetPowerUsage(void *dev, unsigned int *mw) { (void)dev; *mw = 40000; return 0; }
        unsigned int nvmlDeviceGetEnforcedPowerLimit(void *dev, unsigned int *mw) { (void)dev; *mw = 150000; return 0; }
        unsigned int nvmlDeviceGetPowerManagementLimitConstraints(void *dev, unsigned int *lo, unsigned int *hi) {
            (void)dev; *lo = 50000; *hi = 175000; return 0;
        }
        unsigned int nvmlDeviceSetPowerManagementLimit(void *dev, unsigned int mw) { (void)dev; (void)mw; return 0; }
        unsigned int nvmlDeviceGetUtilizationRates(void *dev, nvmlUtilization_t *u) { (void)dev; u->gpu = 20; u->memory = 10; return 0; }
        unsigned int nvmlDeviceGetMemoryInfo(void *dev, nvmlMemory_t *m) {
            (void)dev; m->total = 8000000000ULL; m->used = 1000000000ULL; m->free = 7000000000ULL; return 0;
        }
    "#;
    let nvml_idx_c = common_nvml.to_string();
    let nvml_bdf_c = format!(
        r#"{common_nvml}
        unsigned int nvmlDeviceGetHandleByPciBusId_v2(const char *bdf, void **dev) {{
            (void)bdf; *dev = (void*)0x1234; return 0;
        }}
        "#
    );
    let nvapi_fail_c = r#"
        #include <stdint.h>
        static int fake_init_fail(void) { return -1; }
        void *nvapi_QueryInterface(uint32_t id) {
            if (id == 0x0150E828U) return (void*)fake_init_fail;
            return 0;
        }
    "#;

    let idx_so = compile_mock_so(tmp.path(), "wave4_nvml_idx", &nvml_idx_c);
    let bdf_so = compile_mock_so(tmp.path(), "wave4_nvml_bdf", &nvml_bdf_c);
    let nvapi_so = compile_mock_so(tmp.path(), "wave4_nvapi_fail", nvapi_fail_c);

    // 1. Index-only NVML with Windows probe: start awake, then probe returns Err -> GpuSuspended
    let probe = Arc::new(ScriptedWindowsProbe::new(Ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }])));
    let guard = NvidiaPowerGuard::with_windows_probe(probe.clone());
    let idx_wrapper = unsafe {
        NvmlWrapper::with_library_path(guard, &idx_so).expect("load index-only mock nvml")
    };
    let snap = idx_wrapper
        .get_telemetry_snapshot(0)
        .expect("initial single active GPU read");
    assert_eq!(snap.temperature_c, Some(55));

    // Probe returns error -> are_all_dgpus_awake() returns false -> GpuSuspended
    probe.set(Err(NvmlError::GpuSuspended));
    assert!(matches!(
        idx_wrapper.get_telemetry_snapshot(0),
        Err(NvmlError::GpuSuspended)
    ));

    // 2. BDF-capable NVML + permanently failing NvAPI on Windows probe sets nvapi_available = false
    let probe2 = Arc::new(ScriptedWindowsProbe::new(Ok(vec![WindowsGpuPowerEntry {
        bdf: "0000:01:00.0".to_string(),
        status: GpuRuntimeStatus::Active,
    }])));
    let guard2 = NvidiaPowerGuard::with_windows_probe(probe2);
    let bdf_wrapper = unsafe {
        NvmlWrapper::with_library_paths(guard2, &bdf_so, Some(&nvapi_so))
            .expect("load bdf mock nvml + failing nvapi")
    };
    let snap2 = bdf_wrapper
        .get_telemetry_snapshot(0)
        .expect("telemetry succeeds even when NvAPI fails permanently");
    assert_eq!(snap2.temperature_c, Some(55));
    assert_eq!(snap2.core_voltage_mv, None);
    // Second call skips NvAPI cleanly via nvapi_available == false
    let snap3 = bdf_wrapper
        .get_telemetry_snapshot(0)
        .expect("second telemetry call succeeds");
    assert_eq!(snap3.core_voltage_mv, None);
}

// ============================================================================
// 5. Telemetry GPU, Collector, CPU, and History
// ============================================================================

#[test]
fn telemetry_intel_igpu_power1_input_fallback_and_cached_range_invalidation() {
    let sysfs = Arc::new(MockSysfs::new());
    let card = "/sys/class/drm/card0";
    sysfs.set_file(format!("{card}/device/vendor"), "0x8086\n");
    sysfs.set_file(
        format!("{card}/device/uevent"),
        "PCI_SLOT_NAME=0000:00:02.0\n",
    );
    sysfs.set_file(format!("{card}/gt_act_freq_mhz"), "950\n");
    sysfs.set_file(format!("{card}/gt_RP0_freq_mhz"), "1450\n");
    sysfs.set_file(format!("{card}/device/hwmon/hwmon0/temp1_input"), "48000\n");
    // Only power1_input (no power1_average) -> exercises power1_input fallback
    sysfs.set_file(
        format!("{card}/device/hwmon/hwmon0/power1_input"),
        "12500000\n",
    );

    let t0 = Instant::now();
    // Uncached direct reader hits power1_input fallback
    let direct = read_intel_igpu_sysfs(sysfs.as_ref(), Path::new(card), t0);
    assert_eq!(direct.temp_c, Some(48.0));
    assert_eq!(direct.power_w, Some(12.5));

    // Legacy JSON serializer helper
    let json = igpu_to_legacy_json_string(&direct);
    assert!(json.contains("\"temp\":48"));

    // Collector tick 1 discovers cached hwmon temp1_input + power1_input
    let cfg = TelemetryConfig {
        intel_card_path: Some(PathBuf::from(card)),
        ..TelemetryConfig::default()
    };
    let history = Arc::new(MetricsHistoryStore::new());
    let mut collector = TelemetryCollector::new(sysfs.clone(), cfg, history);
    let s1 = collector.poll(t0, 1_000);
    assert_eq!(s1.igpu.as_ref().and_then(|g| g.temp_c), Some(48.0));
    assert_eq!(s1.igpu.as_ref().and_then(|g| g.power_w), Some(12.5));

    // Tick 2 hits cached hwmon paths cleanly
    sysfs.set_file(format!("{card}/device/hwmon/hwmon0/temp1_input"), "51000\n");
    sysfs.set_file(
        format!("{card}/device/hwmon/hwmon0/power1_input"),
        "15000000\n",
    );
    let s2 = collector.poll(t0 + Duration::from_secs(1), 2_000);
    assert_eq!(s2.igpu.as_ref().and_then(|g| g.temp_c), Some(51.0));
    assert_eq!(s2.igpu.as_ref().and_then(|g| g.power_w), Some(15.0));

    // Tick 3 writes out-of-range values -> cached filter rejects them (had_error = true -> None)
    sysfs.set_file(
        format!("{card}/device/hwmon/hwmon0/temp1_input"),
        "250000\n",
    );
    sysfs.set_file(format!("{card}/device/hwmon/hwmon0/power1_input"), "-10\n");
    let s3 = collector.poll(t0 + Duration::from_secs(2), 3_000);
    assert_eq!(s3.igpu.as_ref().and_then(|g| g.temp_c), None);
    assert_eq!(s3.igpu.as_ref().and_then(|g| g.power_w), None);
}

#[test]
fn telemetry_cpu_freq_cache_hit_and_online_list_rebuild() {
    let sysfs = MockSysfs::new();
    sysfs.set_file("/sys/devices/system/cpu/online", "0-1\n");
    sysfs.set_file(
        "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq",
        "2000000\n",
    );
    sysfs.set_file(
        "/sys/devices/system/cpu/cpu1/cpufreq/scaling_cur_freq",
        "3000000\n",
    );

    let reader = CpuTelemetryReader::new(Path::new("/"));
    // First read builds cache
    assert_eq!(reader.read_average_freq_mhz(&sysfs), Some(2500));
    // Second read hits cache (cached_raw == online_raw)
    assert_eq!(reader.read_average_freq_mhz(&sysfs), Some(2500));
    // Mutating online list triggers cache rebuild (cached_raw != online_raw)
    sysfs.set_file("/sys/devices/system/cpu/online", "0\n");
    assert_eq!(reader.read_average_freq_mhz(&sysfs), Some(2000));
}

#[test]
fn telemetry_history_wrapped_ring_to_json_since() {
    let store = MetricsHistoryStore::new();
    store.set_horizon_seconds(10);
    // Push samples spanning > 10s so oldest entries are evicted and VecDeque wraps its ring buffer
    for i in 0..30i64 {
        store.push(MetricId::CpuTemp, (i + 1) * 1_000, 40.0 + i as f64);
    }
    // Query a recent timestamp so serialization traverses the wrapped back slice
    let json = store.query_since_json(26_000);
    assert!(json.contains("26000"));
    assert!(json.contains("30000"));
    assert!(!json.contains("22000"));
}

// ============================================================================
// 6. FanController ThermalCycleProof Heartbeat (`fan_controller.rs`)
// ============================================================================

#[test]
fn fan_controller_tick_issues_thermal_cycle_proof_heartbeat() {
    let backend = Arc::new(MockPlatformBackend::uniwill_default());
    backend.set_fan_temp(0, 55);
    backend.set_fan_temp(1, 50);
    backend.set_mock_deadman_lease_claimed(true);

    let profile = FanProfile {
        id: "wave4-proof".to_string(),
        name: "wave4-proof".to_string(),
        table_cpu: vec![
            FanPoint {
                temp: 40,
                speed: 30,
            },
            FanPoint {
                temp: 80,
                speed: 90,
            },
        ],
        table_gpu: vec![
            FanPoint {
                temp: 40,
                speed: 30,
            },
            FanPoint {
                temp: 80,
                speed: 90,
            },
        ],
        table_pump: vec![],
        table_water_cooler_fan: vec![],
    };

    let mut ctrl = FanController::new(backend.as_ref(), profile, false);
    let snap = ctrl.tick(backend.as_ref(), true, 1_000);
    assert!(!snap.fallback_auto);
    assert!(backend.deadman_last_proof_cycle_seq() >= 1);
}

// ============================================================================
// 7. Windows Power Class-1 Error Propagation (`windows_power.rs`)
// ============================================================================

struct Class1FailingScheme {
    fail_guid: PowerGuid,
}

impl ActiveSchemeScope for Class1FailingScheme {
    fn read_value_index(
        &self,
        _source: WindowsPowerSource,
        _subgroup: PowerGuid,
        setting: PowerGuid,
    ) -> Result<u32, WindowsPowerError> {
        if setting == self.fail_guid {
            return Err(WindowsPowerError::Win32Error {
                api: "PowerReadACValueIndex",
                code: 5, // ERROR_ACCESS_DENIED (not absent)
            });
        }
        Ok(50)
    }

    fn write_value_index(
        &self,
        _source: WindowsPowerSource,
        _subgroup: PowerGuid,
        _setting: PowerGuid,
        _value: u32,
    ) -> Result<(), WindowsPowerError> {
        Ok(())
    }

    fn apply_scheme(&self) -> Result<(), WindowsPowerError> {
        Ok(())
    }
}

struct Class1FailingTransport {
    fail_guid: Mutex<PowerGuid>,
    writes: AtomicU32,
}

impl Class1FailingTransport {
    fn new(fail_guid: PowerGuid) -> Self {
        Self {
            fail_guid: Mutex::new(fail_guid),
            writes: AtomicU32::new(0),
        }
    }

    fn set_fail_guid(&self, guid: PowerGuid) {
        *self.fail_guid.lock().unwrap() = guid;
    }
}

impl WindowsPowerTransport for Class1FailingTransport {
    fn is_available(&self) -> bool {
        true
    }

    fn read_value_index(
        &self,
        _source: WindowsPowerSource,
        _subgroup: PowerGuid,
        _setting: PowerGuid,
    ) -> Result<u32, WindowsPowerError> {
        Ok(50)
    }

    fn write_value_index(
        &self,
        _source: WindowsPowerSource,
        _subgroup: PowerGuid,
        _setting: PowerGuid,
        _value: u32,
    ) -> Result<(), WindowsPowerError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn apply_active_scheme(&self) -> Result<(), WindowsPowerError> {
        Ok(())
    }

    fn with_active_scheme(
        &self,
        f: &mut dyn FnMut(&dyn ActiveSchemeScope) -> Result<(), WindowsPowerError>,
    ) -> Result<(), WindowsPowerError> {
        let scope = Class1FailingScheme {
            fail_guid: *self.fail_guid.lock().unwrap(),
        };
        f(&scope)
    }
}

#[test]
fn windows_power_propagates_non_absent_class1_read_errors() {
    let transport = Arc::new(Class1FailingTransport::new(GUID_PROCESSOR_PERF_BOOST_MODE1));
    let ctrl = WindowsPowerController::new(transport.clone());

    // write_and_apply_setting propagates non-absent Class 1 read error
    assert!(matches!(
        ctrl.set_boost_mode(WindowsPowerSource::Ac, BoostMode::Aggressive),
        Err(WindowsPowerError::Win32Error { code: 5, .. })
    ));

    // set_throttle_bounds propagates non-absent THROTTLE_MINIMUM1 read error
    transport.set_fail_guid(GUID_PROCESSOR_THROTTLE_MINIMUM1);
    assert!(matches!(
        ctrl.set_throttle_bounds(WindowsPowerSource::Ac, 10, 90),
        Err(WindowsPowerError::Win32Error { code: 5, .. })
    ));

    // set_throttle_bounds propagates non-absent THROTTLE_MAXIMUM1 read error
    transport.set_fail_guid(GUID_PROCESSOR_THROTTLE_MAXIMUM1);
    assert!(matches!(
        ctrl.set_throttle_bounds(WindowsPowerSource::Ac, 10, 90),
        Err(WindowsPowerError::Win32Error { code: 5, .. })
    ));
}

// ============================================================================
// 8. Windows Lid Monitor Bounded History (`windows_lid.rs`)
// ============================================================================

#[test]
fn windows_lid_monitor_evicts_oldest_transition_when_full() {
    let transport = Arc::new(MockWindowsLidTransport::new(true));
    let monitor = WindowsLidMonitor::new(transport);
    let callback_fired = Arc::new(AtomicBool::new(false));
    let cb_flag = Arc::clone(&callback_fired);
    monitor.on_state_change(move |_state| {
        cb_flag.store(true, Ordering::Relaxed);
    });

    // Emit 1050 alternating lid transitions (> MAX_LID_TRANSITIONS = 1024)
    for i in 0..1050u32 {
        let val: u32 = i % 2;
        let expected = if val == 0 {
            LidSwitchState::Closed
        } else {
            LidSwitchState::Open
        };
        let got =
            monitor.handle_power_broadcast(&GUID_LIDSWITCH_STATE_CHANGE_BYTES, &val.to_le_bytes());
        assert_eq!(got, Some(expected));
    }
    assert!(callback_fired.load(Ordering::Relaxed));
    assert_eq!(monitor.current_state(), Some(LidSwitchState::Open));
    assert_eq!(monitor.transitions().len(), 1024);
}

// ============================================================================
// 9. CPU Controller acpi-cpufreq Boost Toggle (`cpu/controller.rs`)
// ============================================================================

#[test]
fn cpu_controller_acpi_cpufreq_boost_toggled_by_scaling_max_frequency() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let cpu_base = root.join("sys/devices/system/cpu");
    let cpufreq = cpu_base.join("cpufreq");
    let cpu0_freq = cpu_base.join("cpu0/cpufreq");
    fs::create_dir_all(&cpufreq).expect("mkdir cpufreq");
    fs::create_dir_all(&cpu0_freq).expect("mkdir cpu0/cpufreq");

    fs::write(cpu_base.join("present"), "0\n").expect("present");
    fs::write(cpu_base.join("online"), "0\n").expect("online");
    fs::write(cpu_base.join("possible"), "0\n").expect("possible");
    fs::write(cpu_base.join("cpu0/online"), "1\n").expect("cpu0 online");
    fs::write(cpufreq.join("boost"), "1\n").expect("boost");
    fs::write(cpu0_freq.join("scaling_driver"), "acpi-cpufreq\n").expect("driver");
    fs::write(cpu0_freq.join("cpuinfo_min_freq"), "800000\n").expect("min");
    fs::write(cpu0_freq.join("cpuinfo_max_freq"), "3600000\n").expect("max");
    fs::write(cpu0_freq.join("scaling_min_freq"), "800000\n").expect("smin");
    fs::write(cpu0_freq.join("scaling_max_freq"), "3600000\n").expect("smax");
    fs::write(
        cpu0_freq.join("scaling_available_frequencies"),
        "3600000 2400000 800000\n",
    )
    .expect("avail");
    fs::write(
        cpu0_freq.join("scaling_available_governors"),
        "performance powersave\n",
    )
    .expect("govs");
    fs::write(cpu0_freq.join("scaling_governor"), "performance\n").expect("gov");

    let scoped = ScopedSysfs::new(SysfsRoot::custom(root));
    assert!(!scoped.is_host_sysfs());

    let ctrl = CpuController::new(&cpu_base);
    // Requesting <= maximum_available (2400000 <= 3600000) writes boost = 0
    ctrl.set_governor_scaling_max_frequency(Some(2_400_000))
        .expect("set max freq");
    assert_eq!(
        fs::read_to_string(cpufreq.join("boost")).unwrap().trim(),
        "0"
    );

    // Requesting None (uncapped) writes boost = 1
    ctrl.set_governor_scaling_max_frequency(None)
        .expect("restore max freq");
    assert_eq!(
        fs::read_to_string(cpufreq.join("boost")).unwrap().trim(),
        "1"
    );

    // Ensure UccProfile is constructible for smoke parity
    let _profile = UccProfile::new("wave4", "Wave 4");
}
