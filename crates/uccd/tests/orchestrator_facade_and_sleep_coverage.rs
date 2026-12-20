// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration coverage tests for:
//! - `crates/uccd/src/orchestrator.rs`
//! - `crates/uccd/src/facade.rs`
//! - `crates/uccd/src/backend/lighting_power.rs`
//! - `crates/uccd/src/backend/system_info.rs`
//! - `crates/uccd/src/backend/cooling.rs`
//! - `crates/uccd/src/backend/display_mux.rs`
//! - `crates/uccd/src/backend/nvml_cache.rs`
//! - `crates/uccd/src/bin/ucc-sleep.rs` & `sleep_state.rs`
//!
//! Zero real host I/O: all tests use `TempDir`, `MockSysfs`, `MockClock`, `MockLightingTransport`,
//! custom mock `PlatformBackend`, and the private D-Bus session bus (`dbus-run-session`).

#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use ucc_config::ConfigManager;
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CapabilitySnapshot,
    CoreCommand, ExecuteActionResponseDto, LeaseResource, LeaseScope, LeaseSpec, LifecycleState,
    PrivilegeLevel, CONTRACT_VERSION,
};
use ucc_daemon_core::state::TransitionStatus;
use ucc_dbus::{AllowAllAuthorizer, UccdBackend, DBUS_SERVICE, DBUS_SERVICE_ALT};
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, MuxActiveGpu, MuxBootMode, MuxState, PlatformBackend, PlatformBackendKind,
    PlatformCapabilities, PlatformError, PowerDeviceController, TelemetryConfig, ThermalCycleProof,
    UwccWmiEvent,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::backend::{LiveUccdBackend, UccdDependencies};
use uccd::{
    prepare_sleep_with_ec_handoff, resume_sleep, DaemonRuntime, LidPolicyConfig, SleepOperations,
    SleepState, SleepStateStore, UccdFacade,
};

// Serialize tests that acquire the well-known `DBUS_SERVICE` name on the shared test session bus.
fn dbus_name_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

// ---------------------------------------------------------------------------
// Shared mock platform wrapper & test harness helpers
// ---------------------------------------------------------------------------

fn injected_io_err(ctx: &'static str) -> PlatformError {
    PlatformError::Io {
        context: ctx,
        source: std::io::Error::other(ctx),
    }
}

struct ConfigurablePlatform {
    inner: MockPlatformBackend,
    override_kind: Option<PlatformBackendKind>,
    ctgp_limits: Mutex<Option<(i32, i32)>>,
    ctgp_watts: Mutex<i32>,
    fail_set_ctgp: AtomicBool,
    ctgp_readback_mismatch: AtomicBool,
    mux_state: Mutex<Option<MuxState>>,
    fail_set_mux: AtomicBool,
    deadman_gen: AtomicU64,
    deadman_proof_count: AtomicU64,
    fail_wmi_poll: AtomicBool,
    wmi_events_drained: AtomicU64,
    wmi_poll_errors: AtomicU64,
    fail_set_fans_auto: AtomicBool,
    fail_set_pwup: AtomicBool,
    fail_set_mode_enable: AtomicBool,
    fail_read_tcc: AtomicBool,
}

impl ConfigurablePlatform {
    fn new(caps: PlatformCapabilities) -> Self {
        Self {
            inner: MockPlatformBackend::new(caps),
            override_kind: None,
            ctgp_limits: Mutex::new(None),
            ctgp_watts: Mutex::new(15),
            fail_set_ctgp: AtomicBool::new(false),
            ctgp_readback_mismatch: AtomicBool::new(false),
            mux_state: Mutex::new(Some(MuxState {
                boot_mode: MuxBootMode::MsHybrid,
                active_gpu: MuxActiveGpu::Igpu,
            })),
            fail_set_mux: AtomicBool::new(false),
            deadman_gen: AtomicU64::new(0),
            deadman_proof_count: AtomicU64::new(0),
            fail_wmi_poll: AtomicBool::new(false),
            wmi_events_drained: AtomicU64::new(0),
            wmi_poll_errors: AtomicU64::new(0),
            fail_set_fans_auto: AtomicBool::new(false),
            fail_set_pwup: AtomicBool::new(false),
            fail_set_mode_enable: AtomicBool::new(false),
            fail_read_tcc: AtomicBool::new(false),
        }
    }

    fn with_kind(mut self, kind: PlatformBackendKind) -> Self {
        self.override_kind = Some(kind);
        self
    }

    fn set_ctgp_limits(&self, limits: Option<(i32, i32)>) {
        *self.ctgp_limits.lock().unwrap() = limits;
    }

    fn set_ctgp_watts_value(&self, watts: i32) {
        *self.ctgp_watts.lock().unwrap() = watts;
    }

    fn current_ctgp_watts(&self) -> i32 {
        *self.ctgp_watts.lock().unwrap()
    }

    fn set_mux_state(&self, state: Option<MuxState>) {
        *self.mux_state.lock().unwrap() = state;
    }
}

impl PlatformBackend for ConfigurablePlatform {
    fn kind(&self) -> PlatformBackendKind {
        self.override_kind.unwrap_or_else(|| self.inner.kind())
    }

    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        let mut c = self.inner.capabilities();
        if let Some(k) = self.override_kind {
            c.backend = k;
        }
        c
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
        if self.fail_set_fans_auto.load(Ordering::SeqCst) {
            return Err(injected_io_err("injected set_fans_auto failure"));
        }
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
        if self.fail_set_mode_enable.load(Ordering::SeqCst) {
            return Err(injected_io_err("injected set_mode_enable failure"));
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
        self.inner.set_webcam(enabled)
    }

    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        if self.fail_read_tcc.load(Ordering::SeqCst) {
            return Err(PlatformError::Unavailable);
        }
        self.inner.read_tcc_offset()
    }

    fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
        self.inner.set_tcc_offset(offset_c)
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        if self.fail_set_pwup.load(Ordering::SeqCst) {
            return Err(injected_io_err("injected set_pwup failure"));
        }
        self.inner.set_pwup(enable, level)
    }

    fn read_ctgp_limits(&self) -> Option<(i32, i32)> {
        *self.ctgp_limits.lock().unwrap()
    }

    fn read_ctgp_watts(&self) -> Result<i32, PlatformError> {
        let w = *self.ctgp_watts.lock().unwrap();
        if self.ctgp_readback_mismatch.load(Ordering::SeqCst) {
            return Ok(w.saturating_sub(1));
        }
        Ok(w)
    }

    fn set_ctgp_watts(&self, watts: i32) -> Result<(), PlatformError> {
        if self.fail_set_ctgp.load(Ordering::SeqCst) {
            return Err(injected_io_err("injected set_ctgp_watts failure"));
        }
        *self.ctgp_watts.lock().unwrap() = watts;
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

    fn poll_wmi_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        if self.fail_wmi_poll.load(Ordering::SeqCst) {
            self.wmi_poll_errors.fetch_add(1, Ordering::SeqCst);
            return Err(injected_io_err("injected wmi poll failure"));
        }
        let res = self.inner.poll_wmi_event()?;
        if res.is_some() {
            self.wmi_events_drained.fetch_add(1, Ordering::SeqCst);
        }
        Ok(res)
    }

    fn read_mux_state(&self) -> Result<MuxState, PlatformError> {
        (*self.mux_state.lock().unwrap()).ok_or(PlatformError::Unavailable)
    }

    fn set_mux_boot_mode(&self, mode: MuxBootMode) -> Result<(), PlatformError> {
        if self.fail_set_mux.load(Ordering::SeqCst) {
            return Err(injected_io_err("injected set_mux_boot_mode failure"));
        }
        if let Some(ref mut st) = *self.mux_state.lock().unwrap() {
            st.boot_mode = mode;
        }
        Ok(())
    }

    fn is_deadman_lease_claimed(&self) -> bool {
        self.inner.is_deadman_lease_claimed() || self.deadman_gen.load(Ordering::SeqCst) > 0
    }

    fn deadman_owner_generation(&self) -> Option<u64> {
        let g = self.deadman_gen.load(Ordering::SeqCst);
        (g > 0).then_some(g)
    }

    fn heartbeat_deadman_with_proof(&self, _proof: ThermalCycleProof) -> Result<(), PlatformError> {
        self.deadman_proof_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn default_caps(vendor: DeviceVendor) -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor,
            number_of_fans: 2,
            water_cooler_supported: true,
            webcam_switch: true,
            ctgp_supported: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    }
}

struct TestHarness {
    backend: Arc<LiveUccdBackend>,
    platform: Arc<ConfigurablePlatform>,
    sysfs: Arc<MockSysfs>,
    lighting: Arc<MockLightingTransport>,
    clock: Arc<MockClock>,
}

fn build_harness(
    dir: &Path,
    vendor: DeviceVendor,
    config_path_override: Option<std::path::PathBuf>,
    kind_override: Option<PlatformBackendKind>,
) -> TestHarness {
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        dir.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(dir.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(dir.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(dir.join("sys/class/hwmon/hwmon0/temp1_input"), "55000");
    sysfs.set_file(dir.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(dir.join("sys/class/power_supply/AC/online"), "1");
    sysfs.set_file(
        dir.join("sys/class/backlight/intel_backlight/max_brightness"),
        "1000",
    );
    sysfs.set_file(
        dir.join("sys/class/backlight/intel_backlight/brightness"),
        "500",
    );
    sysfs.set_file(dir.join("sys/class/backlight/intel_backlight/type"), "raw");

    let mut platform = ConfigurablePlatform::new(default_caps(vendor));
    if let Some(k) = kind_override {
        platform = platform.with_kind(k);
    }
    platform.inner.set_fan_temp(0, 55);
    platform.inner.set_fan_temp(1, 50);
    platform.inner.set_fan_speed(0, 40);
    platform.inner.set_fan_speed(1, 35);
    platform.inner.set_tdp_limits(0, (15, 90));
    platform.inner.set_tdp_limits(1, (20, 120));
    platform.inner.set_tdp_limits(2, (25, 140));
    let platform = Arc::new(platform);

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

    let clock = Arc::new(MockClock::new());
    let config_path = config_path_override.unwrap_or_else(|| dir.join("settings.json"));
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "Test Uniwill Coverage".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting.clone(),
        config_manager: ConfigManager::with_custom_path(config_path),
        sys_root: dir.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: dir.to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            dir.join("sys"),
            dir.join("proc"),
            default_process_runner(),
            dir.join("bin"),
        ),
        lid_policy: LidPolicyConfig::default(),
    })
    .with_clock(clock.clone());

    TestHarness {
        backend: Arc::new(backend),
        platform,
        sysfs,
        lighting,
        clock,
    }
}

fn encode_dtd(
    h_active: u16,
    h_blank: u16,
    v_active: u16,
    v_blank: u16,
    pclk_10khz: u16,
) -> [u8; 18] {
    let mut d = [0u8; 18];
    let pclk = pclk_10khz.to_le_bytes();
    d[0] = pclk[0];
    d[1] = pclk[1];
    d[2] = (h_active & 0xFF) as u8;
    d[3] = (h_blank & 0xFF) as u8;
    d[4] = (((h_active >> 8) & 0x0F) << 4) as u8 | ((h_blank >> 8) & 0x0F) as u8;
    d[5] = (v_active & 0xFF) as u8;
    d[6] = (v_blank & 0xFF) as u8;
    d[7] = (((v_active >> 8) & 0x0F) << 4) as u8 | ((v_blank >> 8) & 0x0F) as u8;
    d
}

// ===========================================================================
// SECTION 1: UccdFacade coverage (`crates/uccd/src/facade.rs`)
// ===========================================================================

#[test]
fn facade_from_hardware_clock_accessors_calendar_now_and_sidecar_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(MockClock::new());
    clock.set_system_time(UNIX_EPOCH + Duration::from_secs(1_700_000_000));

    let facade = UccdFacade::from_hardware_clock(
        clock.clone(),
        tmp.path().join("tx.journal"),
        CapabilitySnapshot::default(),
        false,
    );

    // Calendar timestamp after epoch and before epoch (saturating_neg path).
    assert!(facade.clock().calendar_now().as_nanos() > 0);
    clock.set_system_time(UNIX_EPOCH - Duration::from_secs(5));
    assert!(facade.clock().calendar_now().as_nanos() < 0);

    // Accessors
    assert_eq!(facade.capabilities().snapshot().entries.len(), 0);
    let _tx = facade.tx_engine();
    let _tel = facade.telemetry_store();
    assert_eq!(facade.revoke_session_leases(""), 0);

    // Sidecar idempotency store failure fallback: parent path is a regular file.
    let blocker_file = tmp.path().join("not_a_dir");
    fs::write(&blocker_file, "x").unwrap();
    let fallback_facade = UccdFacade::from_hardware_clock(
        clock,
        blocker_file.join("tx.journal"),
        CapabilitySnapshot::default(),
        false,
    );
    assert_eq!(
        fallback_facade.get_diagnostics_dto().lifecycle,
        LifecycleState::Starting
    );
}

#[test]
fn facade_direct_execute_action_unbound_hardware_and_lifecycle_rejections() {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(MockClock::new());
    let facade = UccdFacade::from_hardware_clock(
        clock,
        tmp.path().join("tx.journal"),
        CapabilitySnapshot::default(),
        false,
    );
    facade.mark_running(false);

    // Direct execute_action_json without SCOPED_M16_DISPATCH_TX hits CapabilityUnavailable
    // on both SetDisplayBrightness and SetFnLockStatus.
    let bright_req = ActionRequest {
        id: ActionId::new("core.display.set_brightness"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: Some(5_000),
        payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 60 }),
        lease: None,
    };
    let resp_raw = facade.execute_action_json(
        &serde_json::to_string(&bright_req).unwrap(),
        ":1.42",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let resp: ExecuteActionResponseDto = serde_json::from_str(&resp_raw).unwrap();
    assert!(matches!(
        resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::CapabilityUnavailable
    ));

    let fn_req = ActionRequest {
        id: ActionId::new("core.display.set_fn_lock"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetFnLockStatus { enabled: true }),
        lease: None,
    };
    let fn_resp: ExecuteActionResponseDto = serde_json::from_str(&facade.execute_action_json(
        &serde_json::to_string(&fn_req).unwrap(),
        ":1.42",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(
        fn_resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::CapabilityUnavailable
    ));

    // Invalid JSON hits prepare_action_envelope Err path directly inside UccdFacade::execute_action_json.
    let bad_resp: ExecuteActionResponseDto = serde_json::from_str(&facade.execute_action_json(
        "{not-json",
        ":1.42",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(bad_resp.outcome, ActionOutcome::Rejected(_)));

    // Now test through LiveUccdBackend (hardware bound), session generation reuse, and shutdown rejection.
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    let bright_applied: ExecuteActionResponseDto =
        serde_json::from_str(&h.backend.execute_action_json(
            &serde_json::to_string(&bright_req).unwrap(),
            ":1.50",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(matches!(
        bright_applied.outcome,
        ActionOutcome::Applied { .. }
    ));

    let fn_applied: ExecuteActionResponseDto =
        serde_json::from_str(&h.backend.execute_action_json(
            &serde_json::to_string(&fn_req).unwrap(),
            ":1.50",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(matches!(fn_applied.outcome, ActionOutcome::Applied { .. }));

    // Acquire two SessionBound leases from the same (caller, uid) to exercise session generation reuse.
    let lease_req_1 = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({ "reason": "first" }),
        }),
        lease: None,
    };
    let l1: ExecuteActionResponseDto = serde_json::from_str(&h.backend.execute_action_json(
        &serde_json::to_string(&lease_req_1).unwrap(),
        ":1.50",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(l1.outcome, ActionOutcome::Applied { .. }));

    let lease_req_2 = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let l2: ExecuteActionResponseDto = serde_json::from_str(&h.backend.execute_action_json(
        &serde_json::to_string(&lease_req_2).unwrap(),
        ":1.50",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(l2.outcome, ActionOutcome::Applied { .. }));

    // Shutdown transitions lifecycle to Stopped; mutations must be rejected with HardwareUnavailable.
    h.backend.shutdown();
    let after_stop: ExecuteActionResponseDto =
        serde_json::from_str(&h.backend.facade().execute_action_json(
            &serde_json::to_string(&bright_req).unwrap(),
            ":1.50",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(matches!(
        after_stop.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
}

#[test]
fn facade_temp_profile_revocation_reconcile_and_epoch_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();
    let facade = h.backend.facade();

    // Empty profile_id and None name -> 0 revoked.
    assert_eq!(
        facade.revoke_temp_profile_leases_for_profile("   ", None),
        0
    );

    // Acquire a non-TempProfile lease (must be skipped) and a TempProfile lease.
    let inhibit_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "reason": "keep" }),
        }),
        lease: None,
    };
    let r1: ExecuteActionResponseDto = serde_json::from_str(&h.backend.execute_action_json(
        &serde_json::to_string(&inhibit_req).unwrap(),
        ":1.60",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(r1.outcome, ActionOutcome::Applied { .. }));

    let temp_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let r2: ExecuteActionResponseDto = serde_json::from_str(&h.backend.execute_action_json(
        &serde_json::to_string(&temp_req).unwrap(),
        ":1.60",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(r2.outcome, ActionOutcome::Applied { .. }));

    // Stale epoch guard rejects commit_reconciled_temp_profile_with_pending_at_epoch.
    let epoch = AtomicU64::new(5);
    assert!(
        !facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            "performance",
            "balanced",
            false,
            Some((&epoch, 4)),
        )
    );

    // Mismatched target_id (active lease is "performance", not "silent") -> false.
    assert!(
        !facade.commit_reconciled_temp_profile_with_pending_at_epoch(
            "silent",
            "balanced",
            false,
            Some((&epoch, 5)),
        )
    );

    let active_target = facade
        .active_temp_profile_lease_target()
        .expect("active TempProfile lease target");

    // mode_reapply_pending = true transitions status to PartialDegraded.
    let _ = facade.commit_reconciled_temp_profile_with_pending_at_epoch(
        &active_target,
        "balanced",
        true,
        Some((&epoch, 5)),
    );
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::PartialDegraded
    );

    // Clearing mode_reapply_pending converges back via commit_reconciled_temp_profile.
    let _ = facade.commit_reconciled_temp_profile(&active_target, "balanced");
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::Converged
    );

    // sync_committed_base_profile_at_epoch_with_emission:
    // 1) Stale epoch guard -> rejected (not_rejected=false, emitted=false).
    let (not_rejected, emitted) = facade.sync_committed_base_profile_at_epoch_with_emission(
        "balanced",
        false,
        false,
        Some((&epoch, 4)),
    );
    assert!(!not_rejected && !emitted);

    // 2) Active TempProfile lease present while syncing base profile (covers lines 1073-1078).
    let (ok_with_lease, _) = facade.sync_committed_base_profile_at_epoch_with_emission(
        "balanced",
        false,
        false,
        Some((&epoch, 5)),
    );
    assert!(ok_with_lease);

    // Revoke by profile_name (case-insensitive match on "PERFORMANCE" while id doesn't match).
    let revoked =
        facade.revoke_temp_profile_leases_for_profile("non-matching-id", Some("PERFORMANCE"));
    assert_eq!(revoked, 1);

    // Re-acquire and verify pending_power_change_temp_profile_target sees active TempProfile lease.
    let r3: ExecuteActionResponseDto = serde_json::from_str(&h.backend.execute_action_json(
        &serde_json::to_string(&temp_req).unwrap(),
        ":1.60",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(r3.outcome, ActionOutcome::Applied { .. }));
    assert!(facade
        .pending_power_change_temp_profile_target("balanced")
        .is_some());

    // 3) Now with no active TempProfile lease, mode_reapply_pending = true -> marks PartialDegraded.
    let (ok_degraded, _) = facade.sync_committed_base_profile_at_epoch_with_emission(
        "silent",
        false,
        true,
        Some((&epoch, 5)),
    );
    assert!(ok_degraded);
    assert_eq!(
        facade.state_store().load().transition_status,
        TransitionStatus::PartialDegraded
    );
}

#[test]
fn facade_suspend_degraded_and_lifecycle_error_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();
    let facade = h.backend.facade();

    // Inject P0 handoff failure on set_fans_auto -> degraded suspend succeeds with warning.
    h.platform.fail_set_fans_auto.store(true, Ordering::SeqCst);
    h.platform.fail_set_pwup.store(true, Ordering::SeqCst);
    let (first_res, _ran_fans_auto) = facade.suspend_with_platform(h.platform.clone(), false);
    assert!(first_res.is_ok());
    let report = first_res.unwrap();
    assert!(!report.fans_auto_ok);

    // Second suspend while already Suspended -> rejected by lifecycle coordinator.
    let (second_res, _) = facade.suspend_with_platform(h.platform.clone(), false);
    assert!(second_res.is_err());

    // Transition to Resuming without completing resume preconditions: try_mark_running must reject
    // Resuming -> Running (R6-P1), and only try_mark_running_from_resume with AutoVerified succeeds.
    facade.mark_resuming();
    assert!(!facade.try_mark_running(false));
    assert_eq!(
        facade.state_store().load().observed.lifecycle,
        LifecycleState::Resuming
    );
    assert!(facade.try_mark_running_from_resume(
        false,
        ucc_daemon_core::lifecycle::ResumeSafetyCheck::AutoVerified,
        true,
    ));
    assert_eq!(
        facade.state_store().load().observed.lifecycle,
        LifecycleState::Running
    );
}

// ===========================================================================
// SECTION 2: backend/nvml_cache.rs coverage
// ===========================================================================

#[test]
fn nvml_cache_platform_ctgp_guards_and_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.platform.set_ctgp_limits(Some((15, 35)));
    h.platform.set_ctgp_watts_value(20);
    h.backend.activate_hardware();

    // Out-of-range offsets rejected by platform cTGP guard.
    assert!(!h.backend.set_nvidia_power_offset(-5));
    assert!(!h.backend.set_nvidia_power_offset(200));

    // Valid offset applies cleanly (15 + 10 = 25W).
    assert!(h.backend.set_nvidia_power_offset(10));
    assert_eq!(h.platform.current_ctgp_watts(), 25);

    // Readback mismatch triggers rollback to prev_w read before set_ctgp_watts (24W).
    h.platform
        .ctgp_readback_mismatch
        .store(true, Ordering::SeqCst);
    assert!(!h.backend.set_nvidia_power_offset(15));
    h.platform
        .ctgp_readback_mismatch
        .store(false, Ordering::SeqCst);
    assert_eq!(h.platform.current_ctgp_watts(), 24);

    // Journal durability block rejects set_nvidia_power_offset immediately.
    h.backend.facade().mark_journal_durability_unknown();
    assert!(!h.backend.set_nvidia_power_offset(5));

    // Separate harness with unwritable settings path (directory instead of file) triggers
    // platform cTGP rollback to previous wattage on persistence failure.
    let tmp2 = tempfile::tempdir().unwrap();
    let dir_as_file = tmp2.path().join("settings_dir");
    fs::create_dir_all(&dir_as_file).unwrap();
    let h2 = build_harness(tmp2.path(), DeviceVendor::Uniwill, Some(dir_as_file), None);
    h2.platform.set_ctgp_limits(Some((15, 35)));
    h2.platform.set_ctgp_watts_value(18);
    h2.backend.activate_hardware();
    assert!(!h2.backend.set_nvidia_power_offset(10));
    assert_eq!(h2.platform.current_ctgp_watts(), 18);

    // Suspended (!allows_mutation) rejects set_nvidia_power_offset.
    h2.backend.on_system_suspend();
    assert!(!h2.backend.set_nvidia_power_offset(5));
}

#[test]
fn nvml_cache_d3cold_and_ec_poisoned_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.sysfs.set_file(
        tmp.path().join("sys/bus/pci/devices/0000:01:00.0/vendor"),
        "0x10de",
    );
    h.sysfs.set_file(
        tmp.path().join("sys/bus/pci/devices/0000:01:00.0/class"),
        "0x030000",
    );
    h.sysfs.set_file(
        tmp.path()
            .join("sys/bus/pci/devices/0000:01:00.0/power/runtime_status"),
        "suspended",
    );

    h.backend.activate_hardware();
    let snap = h.backend.poll_telemetry_once();
    assert!(
        snap.timestamp_ms > 0,
        "telemetry snapshot must carry a valid timestamp"
    );
    assert!(
        snap.dgpu.as_ref().is_none_or(|d| d.temp_c.is_none()
            && d.power_w.is_none()
            && d.default_power_limit_w.is_none()),
        "D3cold-suspended NVIDIA dGPU must not report awake telemetry/power limits: {:?}",
        snap.dgpu
    );
    assert_ne!(
        h.backend
            .facade()
            .arbiter()
            .domain_health(ucc_daemon_core::HardwareDomain::Ec),
        ucc_daemon_core::state::HardwareHealth::Poisoned,
        "EC domain must start healthy before poisoning"
    );

    // Poison HardwareDomain::Ec and mark journal blocked, then poll again to verify
    // nvml_cache early-exit guards and mutation rejection.
    h.backend
        .facade()
        .arbiter()
        .mark_domain_poisoned(ucc_daemon_core::HardwareDomain::Ec);
    assert_eq!(
        h.backend
            .facade()
            .arbiter()
            .domain_health(ucc_daemon_core::HardwareDomain::Ec),
        ucc_daemon_core::state::HardwareHealth::Poisoned,
        "HardwareDomain::Ec must be marked poisoned"
    );
    h.backend.facade().mark_journal_durability_unknown();
    assert!(
        h.backend.facade().is_profile_journal_blocked(),
        "marking journal durability unknown must block profile journal"
    );

    let snap2 = h.backend.poll_telemetry_once();
    assert!(
        snap2.timestamp_ms >= snap.timestamp_ms,
        "second telemetry poll must not regress timestamp ({} < {})",
        snap2.timestamp_ms,
        snap.timestamp_ms
    );
    assert!(
        snap2.dgpu.as_ref().is_none_or(|d| d.temp_c.is_none()
            && d.power_w.is_none()
            && d.default_power_limit_w.is_none()),
        "D3cold-suspended dGPU must remain guarded after EC poison + journal block: {:?}",
        snap2.dgpu
    );
    assert!(
        !h.backend.set_nvidia_power_offset(5),
        "NVIDIA power offset writes must be rejected when EC is poisoned / journal blocked"
    );
}

// ===========================================================================
// SECTION 3: backend/display_mux.rs coverage
// ===========================================================================

#[test]
fn display_mux_edid_parsing_backlight_scoring_and_connectors() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);

    // Add a second lower-scored backlight entry to hit `score <= best_score`.
    h.sysfs.set_file(
        tmp.path()
            .join("sys/class/backlight/acpi_video0/max_brightness"),
        "100",
    );
    h.sysfs.set_file(
        tmp.path()
            .join("sys/class/backlight/acpi_video0/brightness"),
        "50",
    );
    h.sysfs.set_file(
        tmp.path().join("sys/class/backlight/acpi_video0/type"),
        "firmware",
    );
    // Before activate_hardware, intel_backlight (500/1000 = 50%) wins over acpi_video0.
    assert_eq!(h.backend.get_display_brightness(), 50);
    h.backend.activate_hardware();

    // 1. No DRM dir -> EMPTY_DISPLAY_MODES_JSON.
    let empty_modes: Value = serde_json::from_str(&h.backend.get_display_modes_json()).unwrap();
    assert!(empty_modes["displayModes"].as_array().unwrap().is_empty());

    // 2. Populate connectors: external, missing status, disconnected, connected w/ empty modes.
    let drm = tmp.path().join("sys/class/drm");
    h.sysfs
        .set_file(drm.join("card0-HDMI-A-1/status"), "disconnected");
    h.sysfs
        .set_file(drm.join("card0-DP-1/modes"), "1920x1080\n"); // missing status file
    h.sysfs
        .set_file(drm.join("card0-eDP-1/status"), "connected");
    h.sysfs.set_file(drm.join("card0-eDP-1/modes"), "\n"); // empty modes
    let still_empty: Value = serde_json::from_str(&h.backend.get_display_modes_json()).unwrap();
    assert!(still_empty["displayModes"].as_array().unwrap().is_empty());

    // 3. Populate valid modes + short EDID (<128 bytes -> read_connector_edid_bytes None).
    h.sysfs
        .set_file(drm.join("card0-eDP-1/modes"), "2560x1600\n1920x1080\n");
    let edid_dir = drm.join("card0-eDP-1");
    fs::create_dir_all(&edid_dir).unwrap();
    fs::write(edid_dir.join("edid"), [0u8; 64]).unwrap();
    let short_edid_modes: Value =
        serde_json::from_str(&h.backend.get_display_modes_json()).unwrap();
    assert!(!short_edid_modes["displayModes"]
        .as_array()
        .unwrap()
        .is_empty());

    // 4. Write a multi-block EDID:
    //    - Base block (128 bytes): DTD0 h_active=0, DTD1 out-of-range Hz, DTD2 & DTD3 valid
    //    - Block 1: CEA-861 (0x02) with dtd_start=4, 1 valid DTD + 0x00,0x00 terminator
    //    - Block 2: DisplayID (0x70) with Type I zero timing, unknown tag, Type VII invalid Hz
    //    - Block 3: Unknown extension tag (0xFF)
    let mut edid = vec![0u8; 512];
    edid[126] = 3; // 3 extension blocks
    edid[54..72].copy_from_slice(&encode_dtd(0, 160, 1600, 40, 1000));
    edid[72..90].copy_from_slice(&encode_dtd(100, 10, 100, 10, 65000));
    edid[90..108].copy_from_slice(&encode_dtd(2560, 160, 1600, 50, 65000));
    edid[108..126].copy_from_slice(&encode_dtd(2560, 160, 1600, 46, 26863));

    // Block 1: CEA-861 (tag 0x02)
    let b1 = 128;
    edid[b1] = 0x02;
    edid[b1 + 1] = 0x03;
    edid[b1 + 2] = 4; // dtd_start = 4
    edid[b1 + 4..b1 + 22].copy_from_slice(&encode_dtd(1920, 160, 1080, 31, 27731));
    edid[b1 + 22] = 0;
    edid[b1 + 23] = 0; // terminator

    // Block 2: DisplayID (tag 0x70)
    let b2 = 256;
    edid[b2] = 0x70;
    edid[b2 + 1] = 0x13; // version
    edid[b2 + 2] = 60; // section payload length
    edid[b2 + 6] = 0x03;
    edid[b2 + 7] = 0x00;
    edid[b2 + 8] = 20;
    edid[b2 + 29] = 0x99;
    edid[b2 + 30] = 0x00;
    edid[b2 + 31] = 2;
    edid[b2 + 34] = 0x22;
    edid[b2 + 35] = 0x00;
    edid[b2 + 36] = 20;
    edid[b2 + 37] = 0xFF;
    edid[b2 + 38] = 0xFF;
    edid[b2 + 39] = 0x0F;

    // Block 3: Unknown extension tag (0xFF)
    edid[384] = 0xFF;

    fs::write(edid_dir.join("edid"), &edid).unwrap();

    // Test with MUX active_gpu = Unknown & boot_mode = MsHybrid (hits line 719).
    h.platform.set_mux_state(Some(MuxState {
        boot_mode: MuxBootMode::MsHybrid,
        active_gpu: MuxActiveGpu::Unknown,
    }));
    let with_edid: Value = serde_json::from_str(&h.backend.get_display_modes_json()).unwrap();
    assert!(!with_edid["displayModes"].as_array().unwrap().is_empty());

    // Also test with platform unavailable (hits line 581: mux = None).
    h.platform.inner.set_available(false);
    let no_mux_edid: Value = serde_json::from_str(&h.backend.get_display_modes_json()).unwrap();
    assert!(!no_mux_edid["displayModes"].as_array().unwrap().is_empty());
}

#[test]
fn display_mux_state_pending_clear_and_suspending_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    // Set MUX boot mode ("dgpu_only") -> stages pending_mux_boot_mode.
    assert!(h.backend.set_mux_boot_mode("dgpu_only"));
    // Platform now reports DgpuOnly -> get_mux_state_json clears pending_mux_boot_mode.
    let st: Value = serde_json::from_str(&h.backend.get_mux_state_json()).unwrap();
    assert_eq!(st["bootMode"], "dgpu_only");

    // During suspend, get_mux_state_json must not touch EC (hits line 912).
    h.backend.on_system_suspend();
    let susp_st: Value = serde_json::from_str(&h.backend.get_mux_state_json()).unwrap();
    assert!(susp_st.is_object());
}

// ===========================================================================
// SECTION 4: backend/cooling.rs coverage
// ===========================================================================

#[test]
fn cooling_watchdog_fence_recovery_and_deadman_proof() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.platform.deadman_gen.store(7, Ordering::SeqCst);
    h.backend.activate_hardware();

    // Healthy tick issues ThermalCycleProof heartbeat via deadman_owner_generation().
    let ok_tick = h.backend.tick_fans_once();
    assert!(!ok_tick.fallback_auto);
    assert!(h.platform.deadman_proof_count.load(Ordering::SeqCst) >= 1);

    // Inject sensor errors on both fans and fail set_fans_auto to cover error fallback path.
    h.platform.inner.set_fan_temp_error(0);
    h.platform.inner.set_fan_temp_error(1);
    h.platform.fail_set_fans_auto.store(true, Ordering::SeqCst);

    // First tick records sensor-loss start; advance MockClock > 3s to trip watchdog.
    let _ = h.backend.tick_fans_once();
    h.clock.advance(Duration::from_secs(4));
    let fenced_tick = h.backend.tick_fans_once();
    assert!(fenced_tick.fallback_auto);

    // Subsequent tick while already fenced hits the `!should_fence_and_restore` early return.
    let fenced_again = h.backend.tick_fans_once();
    assert!(fenced_again.fallback_auto);

    // Manual thermal overrides are blocked while watchdog-fenced.
    assert!(!h.backend.set_water_cooler_auto_control(false));
    assert!(!h.backend.set_water_cooler_fan_speed(50));
    assert!(!h.backend.set_water_cooler_pump_voltage(2));
    assert!(!h.backend.turn_off_water_cooler_fan());
    assert!(!h.backend.turn_off_water_cooler_pump());
    assert!(!h.backend.apply_fan_profiles(
        r#"{"tableCPU":[{"temp":40,"speed":30}],"tableGPU":[{"temp":40,"speed":30}]}"#
    ));

    // Restore sensors and clear set_fans_auto failure -> watchdog recovers!
    h.platform.fail_set_fans_auto.store(false, Ordering::SeqCst);
    h.platform.inner.set_fan_temp(0, 52);
    h.platform.inner.set_fan_temp(1, 48);
    let recovered_tick = h.backend.tick_fans_once();
    assert!(!recovered_tick.fallback_auto);
}

#[test]
fn cooling_mutation_guards_and_custom_fan_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    // Save custom fan profile with empty tables to exercise fallback to profile tables.
    let _ = h.backend.save_custom_fan_profile(
        "empty_tables_test",
        "Empty Tables",
        r#"{"tableCPU":[],"tableGPU":[]}"#,
    );

    // Delete a non-existent custom fan profile (covers delete_custom_fan_profile_impl).
    let _ = h.backend.delete_custom_fan_profile("nonexistent-id");

    // Suspend (!allows_mutation) -> all water-cooler mutations return false.
    h.backend.on_system_suspend();
    assert!(!h.backend.set_water_cooler_led_color(255, 0, 0, 1));
    assert!(!h.backend.turn_off_water_cooler_led());
    assert!(!h.backend.turn_off_water_cooler_fan());
    assert!(!h.backend.turn_off_water_cooler_pump());
    assert!(!h.backend.set_water_cooler_auto_control(true));
    assert!(!h.backend.set_water_cooler_fan_speed(60));
    assert!(!h.backend.set_water_cooler_pump_voltage(2));
    h.backend.on_system_resume();

    // Mark journal blocked -> revert_fan_profiles & delete_custom_fan_profile return false.
    h.backend.facade().mark_journal_durability_unknown();
    assert!(!h.backend.revert_fan_profiles());
    assert!(!h.backend.delete_custom_fan_profile("empty_tables_test"));
}

// ===========================================================================
// SECTION 5: backend/system_info.rs coverage
// ===========================================================================

#[test]
fn system_info_amd_gpu_classification_and_vendor_variants() {
    // Case A: AMD APU (Radeon 780M) + AMD dGPU (Radeon RX 7600M)
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Unsupported, None, None);
    let pci = tmp.path().join("sys/bus/pci/devices");
    h.sysfs.set_file(pci.join("0000:c4:00.0/class"), "0x030000");
    h.sysfs.set_file(pci.join("0000:c4:00.0/vendor"), "0x1002");
    h.sysfs.set_file(pci.join("0000:c4:00.0/device"), "0x15bf");
    h.sysfs
        .set_file(pci.join("0000:c4:00.0/label"), "AMD Radeon 780M Graphics");
    h.sysfs.set_file(pci.join("0000:c4:00.0/boot_vga"), "1");

    h.sysfs.set_file(pci.join("0000:03:00.0/class"), "0x030000");
    h.sysfs.set_file(pci.join("0000:03:00.0/vendor"), "0x1002");
    h.sysfs.set_file(pci.join("0000:03:00.0/device"), "0x7480");
    h.sysfs
        .set_file(pci.join("0000:03:00.0/label"), "AMD Radeon RX 7600M XT");

    h.backend.activate_hardware();
    let info: Value = serde_json::from_str(&h.backend.get_system_info_json()).unwrap();
    assert!(info.is_object());

    // Driver health on DeviceVendor::Unsupported hits `not_applicable` branch (line 859).
    let health: Value = serde_json::from_str(&h.backend.get_driver_health_json()).unwrap();
    assert!(health.is_object());

    // Case B: Intel iGPU (bus 0, 0x8086) + AMD dGPU (bus 1, 0x1002)
    let tmp2 = tempfile::tempdir().unwrap();
    let h2 = build_harness(tmp2.path(), DeviceVendor::Uniwill, None, None);
    let pci2 = tmp2.path().join("sys/bus/pci/devices");
    h2.sysfs
        .set_file(pci2.join("0000:00:02.0/class"), "0x030000");
    h2.sysfs
        .set_file(pci2.join("0000:00:02.0/vendor"), "0x8086");
    h2.sysfs
        .set_file(pci2.join("0000:00:02.0/label"), "Intel Iris Xe");
    h2.sysfs
        .set_file(pci2.join("0000:01:00.0/class"), "0x030000");
    h2.sysfs
        .set_file(pci2.join("0000:01:00.0/vendor"), "0x1002");
    h2.sysfs
        .set_file(pci2.join("0000:01:00.0/label"), "AMD Custom Discrete");
    h2.backend.activate_hardware();

    // Suspend so get_system_info_json hits `cooler_suspending` -> TCC offset Unavailable.
    h2.backend.on_system_suspend();
    let info2: Value = serde_json::from_str(&h2.backend.get_system_info_json()).unwrap();
    assert!(info2.is_object());
}

#[test]
fn system_info_dgpu_and_igpu_unknown_and_disabled_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    // Disable sensor data collection -> get_dgpu_info_values_json returns UNKNOWN_DGPU_JSON.
    h.backend.set_sensor_data_collection_status(false).unwrap();
    let dgpu_disabled: Value =
        serde_json::from_str(&h.backend.get_dgpu_info_values_json()).unwrap();
    assert_eq!(dgpu_disabled["vendor"], "unknown");
    assert_eq!(dgpu_disabled["temp"], -1.0);

    // Re-enable sensor data collection with no dGPU/iGPU telemetry -> neutral unknown DTOs.
    h.backend.set_sensor_data_collection_status(true).unwrap();
    let dgpu_unknown: Value = serde_json::from_str(&h.backend.get_dgpu_info_values_json()).unwrap();
    assert_eq!(dgpu_unknown["vendor"], "unknown");

    let igpu_unknown: Value = serde_json::from_str(&h.backend.get_igpu_info_values_json()).unwrap();
    assert_eq!(igpu_unknown["vendor"], "unknown");
}

// ===========================================================================
// SECTION 6: backend/lighting_power.rs coverage
// ===========================================================================

#[test]
fn lighting_power_lid_transitions_and_resume_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);

    // Add a broken power_supply entry (missing type/online) to hit skip branch in power detection.
    h.sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BROKEN/status"),
        "Unknown",
    );

    h.backend.activate_hardware();

    // seed_initial_lid_state with lightbar write error -> logs warning cleanly.
    h.lighting.set_fail_on_lightbar_write(true);
    h.backend.seed_initial_lid_state(true);
    assert!(h.backend.on_lid_state_changed(false));
    assert!(h.backend.on_lid_state_changed(true));

    // Clear write failure, suspend -> test !allows_mutation lid early return -> resume while lid
    // is closed -> open lid to trigger lightbar_resume_pending & keyboard_resume_pending restore!
    h.lighting.set_fail_on_lightbar_write(false);
    h.backend.on_system_suspend();
    h.backend.seed_initial_lid_state(true);
    assert!(!h.backend.on_lid_state_changed(true));
    h.backend.on_system_resume();
    assert!(h.backend.on_lid_state_changed(false));
}

#[test]
fn lighting_power_settings_rollback_passive_mode_and_guards() {
    // 1. Unsupported vendor -> lightbar passive_mode (seeds settings without animating).
    let tmp_other = tempfile::tempdir().unwrap();
    let h_other = build_harness(tmp_other.path(), DeviceVendor::Unsupported, None, None);
    h_other.backend.activate_hardware();
    assert!(h_other
        .backend
        .set_lightbar_settings_json(r#"{"managed":true,"silent_mode":false}"#));
    // Empty object with neither front fields nor lid_logo -> false.
    assert!(!h_other
        .backend
        .set_lightbar_settings_json(r#"{"unrelated":1}"#));

    // 2. Unwritable settings path (directory) -> triggers lightbar & keyboard hardware rollback!
    let tmp_ro = tempfile::tempdir().unwrap();
    let dir_as_cfg = tmp_ro.path().join("settings_is_dir");
    fs::create_dir_all(&dir_as_cfg).unwrap();
    let h_ro = build_harness(tmp_ro.path(), DeviceVendor::Uniwill, Some(dir_as_cfg), None);
    h_ro.backend.activate_hardware();
    assert!(!h_ro
        .backend
        .set_lightbar_settings_json(r#"{"managed":true,"silent_mode":true}"#));
    assert!(!h_ro.backend.set_keyboard_backlight_states_json(
        r#"[{"mode":0,"brightness":180,"red":255,"green":0,"blue":0}]"#
    ));

    // 3. Guards: !allows_mutation (suspended), journal-blocked, and shutdown on lighting & power_devices.
    let tmp_g = tempfile::tempdir().unwrap();
    let h_g = build_harness(tmp_g.path(), DeviceVendor::Uniwill, None, None);
    h_g.backend.activate_hardware();

    h_g.backend.on_system_suspend();
    assert!(!h_g.backend.set_power_device_settings_json("{}"));
    assert!(!h_g.backend.scan_power_devices());
    h_g.backend.on_system_resume();

    h_g.backend.facade().mark_journal_durability_unknown();
    assert!(!h_g.backend.set_keyboard_backlight_states_json(
        r#"[{"mode":0,"brightness":100,"red":10,"green":20,"blue":30}]"#
    ));
    assert!(!h_g
        .backend
        .set_power_device_settings_json(r#"{"devices":{}}"#));

    h_g.backend.shutdown();
    assert!(!h_g
        .backend
        .set_lightbar_settings_json(r#"{"managed":false}"#));
    // tick_lightbar_animation when Stopped (!allows_mutation && != Resuming) clears animation state.
    let mut started_at = Some(std::time::Instant::now());
    h_g.backend.tick_lightbar_animation(&mut started_at);
    assert!(started_at.is_none());
}

// ===========================================================================
// SECTION 7: orchestrator.rs coverage (private session bus)
// ===========================================================================

struct PrivateDbusDaemon {
    child: std::process::Child,
    address: String,
}

impl PrivateDbusDaemon {
    async fn spawn() -> Self {
        let child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run private D-Bus daemon tests");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().expect("piped stdout");
        let line = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut reader = std::io::BufReader::new(stdout);
                let mut line = String::new();
                std::io::BufRead::read_line(&mut reader, &mut line)?;
                Ok::<String, std::io::Error>(line)
            }),
        )
        .await
        .expect("timed out reading dbus-daemon address")
        .expect("dbus-daemon address reader task panicked")
        .expect("failed reading dbus-daemon address");
        let address = line.trim().to_string();
        assert!(!address.is_empty(), "empty dbus-daemon address");
        daemon.address = address;
        daemon
    }

    async fn connect(&self) -> zbus::Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .expect("valid private dbus address")
            .build()
            .await
            .expect("connect to private dbus-daemon")
    }
}

impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn orchestrator_primary_alt_bus_names_and_wmi_power_workers() {
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(
        tmp.path(),
        DeviceVendor::Uniwill,
        None,
        Some(PlatformBackendKind::Uwcc),
    );
    let daemon = PrivateDbusDaemon::spawn().await;
    let conn = daemon.connect().await;

    // Pre-queue WMI events before starting workers:
    // - 2x DC_ADAPTER_CHANGED (triggers debounce window on 2nd)
    // - 2x WIN_LOCK_TOGGLE (triggers win-lock dedup window)
    // - 16x OSD_CAPSLOCK (hits drained_events == 16 -> more_pending = true)
    use ucc_hardware::uwcc::wmi_events::wmi_code;
    h.platform.inner.push_wmi_event(UwccWmiEvent {
        timestamp_ns: 1,
        code: wmi_code::DC_ADAPTER_CHANGED,
        payload: 0,
    });
    h.platform.inner.push_wmi_event(UwccWmiEvent {
        timestamp_ns: 2,
        code: wmi_code::DC_ADAPTER_CHANGED,
        payload: 0,
    });
    h.platform.inner.push_wmi_event(UwccWmiEvent {
        timestamp_ns: 3,
        code: wmi_code::WIN_LOCK_TOGGLE,
        payload: 0,
    });
    h.platform.inner.push_wmi_event(UwccWmiEvent {
        timestamp_ns: 4,
        code: wmi_code::WIN_LOCK_TOGGLE,
        payload: 0,
    });
    for i in 0..16u64 {
        h.platform.inner.push_wmi_event(UwccWmiEvent {
            timestamp_ns: 10 + i,
            code: wmi_code::OSD_CAPSLOCK,
            payload: 0,
        });
    }

    h.backend.activate_hardware();
    let obs_conn = daemon.connect().await;
    let dbus_proxy = zbus::fdo::DBusProxy::new(&obs_conn).await.unwrap();

    let runtime = DaemonRuntime::start_on_connection(
        conn,
        DBUS_SERVICE,
        h.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        true,
    )
    .await
    .expect("start_on_connection with DBUS_SERVICE");

    // Verify both primary and alias well-known bus names are owned by the orchestrator.
    let primary_wb: zbus::names::WellKnownName<'_> = DBUS_SERVICE.try_into().unwrap();
    let alt_wb: zbus::names::WellKnownName<'_> = DBUS_SERVICE_ALT.try_into().unwrap();
    assert!(
        dbus_proxy
            .name_has_owner(primary_wb.clone().into())
            .await
            .unwrap(),
        "orchestrator must own primary bus name {DBUS_SERVICE}"
    );
    assert!(
        dbus_proxy
            .name_has_owner(alt_wb.clone().into())
            .await
            .unwrap(),
        "orchestrator must own alias bus name {DBUS_SERVICE_ALT}"
    );

    // Wait for WMI worker to drain all 20 pre-queued WMI events.
    let wmi_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.platform.wmi_events_drained.load(Ordering::SeqCst) < 20
        && tokio::time::Instant::now() < wmi_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.platform.wmi_events_drained.load(Ordering::SeqCst) >= 20,
        "WMI worker must drain all 20 pre-queued WMI events, drained={}",
        h.platform.wmi_events_drained.load(Ordering::SeqCst)
    );

    // Flip AC online -> 0 and wake power worker explicitly so it runs the non-timeout branch.
    h.sysfs
        .set_file(tmp.path().join("sys/class/power_supply/AC/online"), "0");
    h.sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/type"),
        "Battery",
    );
    h.sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/status"),
        "Discharging",
    );
    h.backend.notify_power_event();
    let pwr_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.backend.get_power_state() != "power_bat" && tokio::time::Instant::now() < pwr_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.backend.get_power_state(),
        "power_bat",
        "power worker must reconcile AC->battery transition after notify_power_event()"
    );

    // Trigger WMI poll error logging path and verify the worker actually observed the error.
    h.platform.fail_wmi_poll.store(true, Ordering::SeqCst);
    let err_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.platform.wmi_poll_errors.load(Ordering::SeqCst) == 0
        && tokio::time::Instant::now() < err_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.platform.wmi_poll_errors.load(Ordering::SeqCst) >= 1,
        "WMI worker must exercise poll error path when fail_wmi_poll is enabled"
    );
    h.platform.fail_wmi_poll.store(false, Ordering::SeqCst);

    // Clean shutdown releases both DBUS_SERVICE and DBUS_SERVICE_ALT and stops all workers.
    runtime.shutdown(Duration::from_secs(3)).await;
    assert!(h.backend.is_shutting_down());
    assert!(
        !dbus_proxy.name_has_owner(primary_wb.into()).await.unwrap(),
        "shutdown must release primary bus name {DBUS_SERVICE}"
    );
    assert!(
        !dbus_proxy.name_has_owner(alt_wb.into()).await.unwrap(),
        "shutdown must release alias bus name {DBUS_SERVICE_ALT}"
    );
}

struct MockLogin1 {
    inhibit_calls: Arc<AtomicU64>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl MockLogin1 {
    #[zbus(signal)]
    async fn prepare_for_sleep(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        start: bool,
    ) -> zbus::Result<()>;

    fn inhibit(
        &self,
        _what: &str,
        _who: &str,
        _why: &str,
        _mode: &str,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        self.inhibit_calls.fetch_add(1, Ordering::SeqCst);
        let (r, _w) = nix::unistd::pipe().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(zbus::zvariant::OwnedFd::from(r))
    }

    #[zbus(property)]
    fn lid_closed(&self) -> bool {
        false
    }
}

struct MockUPower;

#[zbus::interface(name = "org.freedesktop.UPower")]
impl MockUPower {
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn orchestrator_alias_already_owned_and_login1_upower_signals() {
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);

    let daemon = PrivateDbusDaemon::spawn().await;
    // Hold DBUS_SERVICE_ALT on a separate connection so DaemonRuntime logs the alias warning.
    let holder_conn = daemon.connect().await;
    holder_conn
        .request_name(DBUS_SERVICE_ALT)
        .await
        .expect("acquire alt name");

    h.backend.activate_hardware();
    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Running
    );

    let inhibit_calls = Arc::new(AtomicU64::new(0));
    // Export mock login1 and UPower on the same private session bus!
    holder_conn
        .object_server()
        .at(
            "/org/freedesktop/login1",
            MockLogin1 {
                inhibit_calls: Arc::clone(&inhibit_calls),
            },
        )
        .await
        .unwrap();
    holder_conn
        .request_name("org.freedesktop.login1")
        .await
        .expect("acquire mock login1");

    holder_conn
        .object_server()
        .at("/org/freedesktop/UPower", MockUPower)
        .await
        .unwrap();
    holder_conn
        .request_name("org.freedesktop.UPower")
        .await
        .expect("acquire mock UPower");

    let daemon_conn = daemon.connect().await;
    let runtime = DaemonRuntime::start_on_connection(
        daemon_conn,
        DBUS_SERVICE,
        h.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        true,
    )
    .await
    .expect("start_on_connection with mock login1/UPower");

    // Verify primary name is owned by daemon while alias remains owned by holder_conn.
    let dbus_proxy = zbus::fdo::DBusProxy::new(&holder_conn).await.unwrap();
    let primary_owner = dbus_proxy
        .get_name_owner(DBUS_SERVICE.try_into().unwrap())
        .await
        .expect("primary bus name must have an owner");
    let alt_owner = dbus_proxy
        .get_name_owner(DBUS_SERVICE_ALT.try_into().unwrap())
        .await
        .expect("alias bus name must still be owned by holder");
    assert_ne!(
        primary_owner.as_str(),
        alt_owner.as_str(),
        "already-owned alias must remain with holder_conn while daemon owns primary name"
    );

    // Wait for login1 watcher to acquire sleep inhibitor and subscribe to PrepareForSleep.
    let inhibit_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while inhibit_calls.load(Ordering::SeqCst) == 0
        && tokio::time::Instant::now() < inhibit_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        inhibit_calls.load(Ordering::SeqCst) >= 1,
        "login1 watcher must acquire delay inhibitor before PrepareForSleep"
    );

    // Emit PrepareForSleep(true) and verify backend transitions to Suspended.
    let login_iface = holder_conn
        .object_server()
        .interface::<_, MockLogin1>("/org/freedesktop/login1")
        .await
        .unwrap();
    MockLogin1::prepare_for_sleep(login_iface.signal_emitter(), true)
        .await
        .unwrap();
    let susp_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h
        .backend
        .facade()
        .state_store()
        .snapshot()
        .observed
        .lifecycle
        != LifecycleState::Suspended
        && tokio::time::Instant::now() < susp_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Suspended,
        "PrepareForSleep(true) must transition backend lifecycle to Suspended"
    );

    // Emit PrepareForSleep(false) and verify backend resumes back to Running.
    MockLogin1::prepare_for_sleep(login_iface.signal_emitter(), false)
        .await
        .unwrap();
    let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h
        .backend
        .facade()
        .state_store()
        .snapshot()
        .observed
        .lifecycle
        != LifecycleState::Running
        && tokio::time::Instant::now() < resume_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Running,
        "PrepareForSleep(false) must transition backend lifecycle back to Running"
    );

    // Switch sysfs to battery and emit PropertiesChanged on mock UPower with "OnBattery"
    // invalidated to verify `has_invalidated_property` triggers `backend.notify_power_event()`.
    assert_eq!(h.backend.get_power_state(), "power_ac");
    h.sysfs
        .set_file(tmp.path().join("sys/class/power_supply/AC/online"), "0");
    h.sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/type"),
        "Battery",
    );
    h.sysfs.set_file(
        tmp.path().join("sys/class/power_supply/BAT0/status"),
        "Discharging",
    );
    let changed: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    let invalidated: Vec<&str> = vec!["OnBattery"];
    holder_conn
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/UPower",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &("org.freedesktop.UPower", changed, invalidated),
        )
        .await
        .unwrap();
    let pwr_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.backend.get_power_state() != "power_bat" && tokio::time::Instant::now() < pwr_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.backend.get_power_state(),
        "power_bat",
        "UPower PropertiesChanged(OnBattery invalidated) must wake power worker and reconcile power_bat"
    );

    runtime.shutdown(Duration::from_secs(3)).await;
    assert!(h.backend.is_shutting_down());
    let _ = holder_conn.release_name("org.freedesktop.login1").await;
    let _ = holder_conn.release_name("org.freedesktop.UPower").await;
    let _ = holder_conn.release_name(DBUS_SERVICE_ALT).await;
}

// ===========================================================================
// SECTION 8: bin/ucc-sleep.rs CLI & temp-dir sleep_state coverage
// ===========================================================================

#[test]
fn ucc_sleep_cli_preview_and_usage_error_paths() {
    let bin = env!("CARGO_BIN_EXE_ucc-sleep");

    // 1. Read-only preview mode exits non-zero with preview message.
    let mut cmd_ro = std::process::Command::new(bin);
    cmd_ro.env("UCC_READ_ONLY_PREVIEW", "1").arg("prepare");
    let out_ro = run_output_with_timeout(&mut cmd_ro, std::time::Duration::from_secs(15))
        .expect("run ucc-sleep in read-only preview");
    assert!(!out_ro.status.success());
    let stderr_ro = String::from_utf8_lossy(&out_ro.stderr);
    assert!(
        stderr_ro.contains("read-only preview"),
        "unexpected stderr: {stderr_ro}"
    );

    // 2. Invalid arguments always exit non-zero with usage error (no systemctl or EC I/O).
    let mut usage_cases: Vec<&[&str]> = vec![
        &[][..],
        &["--help"][..],
        &["invalid"][..],
        &["prepare", "extra"][..],
    ];
    // Only test valid subcommands without isolation when running as non-root; as root,
    // ucc-sleep passes the euid == 0 gate and would touch real /sys, systemctl, and /run/ucc.
    if !nix::unistd::geteuid().is_root() {
        usage_cases.push(&["prepare"][..]);
        usage_cases.push(&["resume"][..]);
    }
    for args in usage_cases {
        let mut cmd = std::process::Command::new(bin);
        cmd.env_remove("UCC_READ_ONLY_PREVIEW").args(args);
        let out = run_output_with_timeout(&mut cmd, std::time::Duration::from_secs(15))
            .expect("run ucc-sleep");
        assert!(!out.status.success(), "expected failure for args {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Usage (root only): ucc-sleep prepare|resume"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }
}

struct MockSleepOps {
    active: AtomicBool,
    stopped: AtomicBool,
    started: AtomicBool,
}

impl SleepOperations for MockSleepOps {
    fn is_daemon_active(&self) -> Result<bool, String> {
        Ok(self.active.load(Ordering::SeqCst))
    }

    fn capture_runtime_state(&self) -> Result<SleepState, String> {
        Ok(SleepState {
            was_active: true,
            manual_mode: "ac".to_string(),
            cooler_enabled: true,
        })
    }

    fn stop_daemon(&self) -> Result<(), String> {
        self.stopped.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn start_daemon(&self) -> Result<(), String> {
        self.started.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn ucc_sleep_temp_dir_state_store_and_handoff_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let uid = nix::unistd::geteuid().as_raw();
    let state_dir = tmp.path().join("sleep-state");
    fs::create_dir_all(&state_dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let state_path = state_dir.join("sleep-state.json");
    let store = SleepStateStore::new(&state_path, uid);

    // 1. Oversized snapshot (>4096 bytes) rejected cleanly.
    fs::write(&state_path, vec![b' '; 5000]).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let err_big = store.load().unwrap_err();
    assert!(err_big.contains("size"), "unexpected error: {err_big}");

    // 2. Invalid version/mode payload rejected cleanly.
    fs::write(
        &state_path,
        r#"{"version":2,"wasActive":true,"manualMode":"bogus","coolerEnabled":false}"#,
    )
    .unwrap();
    let err_ver = store.load().unwrap_err();
    assert!(
        err_ver.contains("Invalid sleep snapshot"),
        "unexpected error: {err_ver}"
    );
    store.clear().unwrap();

    // 3. Full prepare_sleep_with_ec_handoff -> load -> resume_sleep roundtrip in TempDir.
    let ops = MockSleepOps {
        active: AtomicBool::new(true),
        stopped: AtomicBool::new(false),
        started: AtomicBool::new(false),
    };
    let handoff_called = AtomicBool::new(false);
    prepare_sleep_with_ec_handoff(&store, &ops, || {
        handoff_called.store(true, Ordering::SeqCst);
    })
    .unwrap();
    assert!(ops.stopped.load(Ordering::SeqCst));
    assert!(handoff_called.load(Ordering::SeqCst));

    let loaded = store.load().unwrap().expect("saved snapshot");
    assert!(loaded.was_active);
    assert_eq!(loaded.manual_mode, "ac");
    assert!(loaded.cooler_enabled);

    resume_sleep(&store, &ops).unwrap();
    assert!(ops.started.load(Ordering::SeqCst));
}

// ===========================================================================
// SECTION 9: UCC-03 & UCC-13 audit regression tests
// ===========================================================================

struct UnsupportedFansAutoPlatform {
    inner: MockPlatformBackend,
}

impl PlatformBackend for UnsupportedFansAutoPlatform {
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
        Err(PlatformError::Unsupported("set_fans_auto"))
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

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.set_pwup(enable, level)
    }

    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_fn_lock()
    }

    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_fn_lock(enabled)
    }
}

#[test]
fn ucc03_failed_fans_auto_holds_resuming_and_fence_until_fresh_confirmation() {
    use ucc_contracts::OwnershipState;
    use ucc_daemon_core::lifecycle::P0SafetyHardwarePort;
    use uccd::facade::PlatformP0SafetyPort;

    // 1. PlatformP0SafetyPort must NOT coerce PlatformError::Unsupported into Ok(()) on
    //    devices with fan_control == true, and must set ran_fans_auto only after Ok(Ok(()))
    //    or skip_hardware.
    let mut caps_with_fans = default_caps(DeviceVendor::Uniwill);
    caps_with_fans.device.fan_control = true;
    let unsup_platform: Arc<dyn PlatformBackend> = Arc::new(UnsupportedFansAutoPlatform {
        inner: MockPlatformBackend::new(caps_with_fans),
    });
    let port_strict = PlatformP0SafetyPort::new(Arc::clone(&unsup_platform), false, true);
    assert!(
        port_strict.set_fans_auto().is_err(),
        "UCC-03: Unsupported set_fans_auto must fail when has_fan_control == true"
    );
    assert!(
        !port_strict.ran_fans_auto(),
        "UCC-03: ran_fans_auto must remain false when set_fans_auto fails"
    );

    let port_no_fans = PlatformP0SafetyPort::new(Arc::clone(&unsup_platform), false, false);
    assert!(
        port_no_fans.set_fans_auto().is_ok(),
        "Unsupported set_fans_auto is tolerated when has_fan_control == false"
    );
    assert!(
        !port_no_fans.ran_fans_auto(),
        "UCC-03: ran_fans_auto must remain false on Unsupported when not skip_hardware"
    );

    let port_skip = PlatformP0SafetyPort::new(unsup_platform, true, true);
    assert!(port_skip.set_fans_auto().is_ok());
    assert!(port_skip.ran_fans_auto());

    // 2. Failed set_fans_auto during suspend + normal temperature on resume must keep
    //    LifecycleState::Resuming and arbiter fence active until a fresh set_fans_auto()
    //    succeeds at ThermalSafetyState::Normal.
    let tmp = tempfile::tempdir().expect("tempdir");
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();
    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Running
    );

    h.platform.fail_set_fans_auto.store(true, Ordering::SeqCst);
    h.backend.on_system_suspend();
    h.backend.on_system_resume();

    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Resuming,
        "UCC-03: failed suspend set_fans_auto must hold Resuming with SafetyPending"
    );
    assert!(
        !h.backend.facade().allows_mutation(),
        "UCC-03: mutations must stay blocked while SafetyPending fence is active"
    );
    assert!(
        matches!(
            h.backend.facade().arbiter().ownership(),
            OwnershipState::Fenced(_) | OwnershipState::Revoking(_)
        ),
        "UCC-03: arbiter must remain fenced until set_fans_auto is confirmed"
    );

    // Normal temperature tick while set_fans_auto still fails -> must remain Resuming & fenced.
    let _ = h.backend.tick_fans_once();
    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Resuming,
        "UCC-03: normal temperature alone must not clear SafetyPending while set_fans_auto fails"
    );
    assert!(!h.backend.facade().allows_mutation());

    // Once set_fans_auto recovers at Normal temperature, the next tick confirms it and resumes Running.
    h.platform.fail_set_fans_auto.store(false, Ordering::SeqCst);
    let _ = h.backend.tick_fans_once();
    assert_eq!(
        h.backend
            .facade()
            .state_store()
            .snapshot()
            .observed
            .lifecycle,
        LifecycleState::Running,
        "UCC-03: fresh set_fans_auto Ok(()) at Normal temp must recover to Running"
    );
    assert!(
        h.backend.facade().allows_mutation(),
        "UCC-03: arbiter ownership must be reclaimed after fresh set_fans_auto confirmation"
    );
    assert!(
        matches!(
            h.backend.facade().arbiter().ownership(),
            OwnershipState::Claimed(_)
        ),
        "UCC-03: arbiter ownership must be Claimed after fresh set_fans_auto confirmation"
    );
}

#[test]
fn ucc13_lightbar_transient_resume_and_lid_open_retry_and_settings_cancel() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    assert!(
        h.backend.set_lightbar_settings_json(
            r#"{"managed":true,"silent_mode":false,"welcome_anim":false}"#,
        ),
        "initial managed lightbar configuration must succeed"
    );

    // 1. Transient failure on resume -> pending recovery preserved -> next tick restores lightbar.
    h.backend.on_system_suspend();
    h.lighting.clear_ops();
    h.lighting.set_fail_on_lightbar_write(true);
    h.backend.on_system_resume();
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: transient error on resume must keep lightbar recovery pending"
    );

    h.lighting.set_fail_on_lightbar_write(false);
    let mut started_at = None;
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: next tick after transient resume error must complete recovery"
    );
    assert!(
        !h.lighting.ops().is_empty(),
        "UCC-13: recovery tick must write lightbar idle state to transport"
    );

    // 2. Transient failure on lid-open after suspend/resume -> pending preserved -> next tick restores.
    assert!(h.backend.on_lid_state_changed(true));
    h.backend.on_system_suspend();
    h.backend.on_system_resume();
    h.lighting.clear_ops();
    h.lighting.set_fail_on_lightbar_write(true);
    assert!(h.backend.on_lid_state_changed(false));
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: transient error on lid-open must keep lightbar recovery pending"
    );

    h.lighting.set_fail_on_lightbar_write(false);
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: next tick after lid-open transient error must complete recovery"
    );
    assert!(
        !h.lighting.ops().is_empty(),
        "UCC-13: lid-open recovery tick must restore lightbar state"
    );

    // 3. Updating lightbar settings while recovery is pending increments lightbar_commit_seq
    //    and cancels the stale retry so subsequent ticks do not overwrite the new settings.
    h.backend.on_system_suspend();
    h.lighting.set_fail_on_lightbar_write(true);
    h.backend.on_system_resume();
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: resume error must arm pending recovery before settings update"
    );

    h.lighting.set_fail_on_lightbar_write(false);
    assert!(
        h.backend
            .set_lightbar_settings_json(r#"{"managed":false,"silent_mode":true}"#),
        "new lightbar settings commit must succeed"
    );
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: committing new lightbar settings must cancel stale pending recovery"
    );

    h.lighting.clear_ops();
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        h.lighting.ops().is_empty(),
        "UCC-13: cancelled stale retry must not overwrite newly committed lightbar settings"
    );
}

#[test]
fn ucc13_lightbar_recovery_backoff_exhaustion_clears_flags_and_prevents_lid_open_resurrection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    assert!(
        h.backend.set_lightbar_settings_json(
            r#"{"managed":true,"silent_mode":false,"welcome_anim":false}"#,
        ),
        "initial managed lightbar configuration must succeed"
    );

    // Measure the op count of a single lightbar idle apply for non-resurrection verification.
    h.backend.on_system_suspend();
    h.lighting.clear_ops();
    h.backend.on_system_resume();
    let single_apply_ops = h.lighting.ops().len();
    assert!(
        single_apply_ops > 0,
        "clean lightbar resume must emit at least one transport write"
    );

    // Arm resume recovery with persistent write failures.
    h.backend.on_system_suspend();
    h.lighting.clear_ops();
    h.lighting.set_fail_on_lightbar_write(true);
    h.backend.on_system_resume();
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: failed resume must arm pending lightbar recovery"
    );

    // Deterministic exponential backoff across 5 attempts: 50ms, 100ms, 200ms, 400ms.
    let mut started_at = None;
    let backoff_schedule_ms: [u64; 4] = [50, 100, 200, 400];
    for (idx, delay_ms) in backoff_schedule_ms.iter().enumerate() {
        h.backend.tick_lightbar_animation(&mut started_at);
        assert!(
            h.backend.has_pending_lightbar_recovery(),
            "UCC-13: recovery must remain pending after failed attempt {}",
            idx + 1
        );

        // One millisecond before the backoff deadline, the retry must not execute.
        h.clock.advance(Duration::from_millis(delay_ms - 1));
        h.lighting.set_fail_on_lightbar_write(false);
        h.lighting.clear_ops();
        h.backend.tick_lightbar_animation(&mut started_at);
        assert!(
            h.backend.has_pending_lightbar_recovery(),
            "UCC-13: retry must not execute before {delay_ms}ms MockClock backoff expires"
        );
        assert!(
            h.lighting.ops().is_empty(),
            "UCC-13: transport must not be written before {delay_ms}ms backoff expires"
        );

        // Re-enable fault injection and cross the exact backoff boundary for the next attempt.
        h.lighting.set_fail_on_lightbar_write(true);
        h.clock.advance(Duration::from_millis(1));
    }

    // 5th failed attempt exhausts LIGHTBAR_RECOVERY_MAX_ATTEMPTS and clears both flags.
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: exhausting 5 recovery attempts must clear pending recovery"
    );

    // Advancing MockClock well past backoff with writes healed must not trigger any further retry.
    h.clock.advance(Duration::from_secs(10));
    h.lighting.set_fail_on_lightbar_write(false);
    h.lighting.clear_ops();
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        h.lighting.ops().is_empty(),
        "UCC-13: exhausted recovery must not fire on subsequent ticks"
    );

    // Subsequent lid-close -> failing lid-open in the same sleep epoch must schedule ONLY
    // `needs_lid_open` without resurrecting the exhausted `needs_resume` flag.
    h.lighting.set_fail_on_lightbar_write(true);
    assert!(h.backend.on_lid_state_changed(true));
    assert!(h.backend.on_lid_state_changed(false));
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: failing lid-open must arm fresh lid-open recovery"
    );

    h.lighting.set_fail_on_lightbar_write(false);
    h.lighting.clear_ops();
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: lid-open recovery tick must clear pending state once writes succeed"
    );
    let recovery_ops = h.lighting.ops().len();
    assert!(
        recovery_ops > 0 && recovery_ops < single_apply_ops,
        "UCC-13: lid-open recovery must run only set_lid_closed(false) ({recovery_ops} ops) without resurrecting exhausted on_resume() ({single_apply_ops} ops)"
    );
}

#[test]
fn ucc13_lightbar_pending_recovery_hidden_when_runtime_mutation_disallowed() {
    use ucc_contracts::OwnershipState;

    let tmp = tempfile::tempdir().expect("tempdir");
    let h = build_harness(tmp.path(), DeviceVendor::Uniwill, None, None);
    h.backend.activate_hardware();

    assert!(
        h.backend.set_lightbar_settings_json(
            r#"{"managed":true,"silent_mode":false,"welcome_anim":false}"#,
        ),
        "initial managed lightbar configuration must succeed"
    );

    // Arm lightbar recovery via a failed resume write.
    h.backend.on_system_suspend();
    h.lighting.set_fail_on_lightbar_write(true);
    h.backend.on_system_resume();
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: failed resume must arm pending recovery while Claimed"
    );

    // Post-activation Free disallows runtime mutation: worker must see false and park.
    let _ = h
        .backend
        .facade()
        .arbiter()
        .release_ownership(OwnershipState::Free);
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: has_pending_lightbar_recovery must be false when !allows_runtime_mutation() (post-activation Free)"
    );

    let mut started_at = None;
    h.lighting.set_fail_on_lightbar_write(false);
    h.lighting.clear_ops();
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        h.lighting.ops().is_empty(),
        "UCC-13: tick_lightbar_animation must not write hardware while post-activation Free"
    );

    // Fenced arbiter must also hide pending recovery and block hardware writes.
    let _ = h
        .backend
        .facade()
        .arbiter()
        .engage_p0_fence(OwnershipState::Fenced(0));
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: has_pending_lightbar_recovery must be false while Fenced"
    );
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        h.lighting.ops().is_empty(),
        "UCC-13: tick_lightbar_animation must not write hardware while Fenced"
    );

    // Once ownership is reclaimed, pending recovery becomes visible again and completes on tick.
    assert!(
        h.backend.facade().arbiter().claim_ownership().is_ok(),
        "reclaiming arbiter ownership must succeed"
    );
    assert!(
        h.backend.has_pending_lightbar_recovery(),
        "UCC-13: pending recovery must resume once runtime mutation is allowed again"
    );
    h.backend.tick_lightbar_animation(&mut started_at);
    assert!(
        !h.backend.has_pending_lightbar_recovery(),
        "UCC-13: recovery tick after reclaiming ownership must complete and clear pending state"
    );
    assert!(
        !h.lighting.ops().is_empty(),
        "UCC-13: recovery tick after reclaiming ownership must restore lightbar hardware"
    );
}

fn run_output_with_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "subprocess timed out",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}
