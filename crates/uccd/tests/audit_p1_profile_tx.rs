// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for P1-09..P1-13 in `profile_tx.rs` and `profile_rollback.rs`:
//! - P1-09: Partial webcam mutation (`set_webcam` returns `Err` after mutating hardware)
//!   must still set `wrote_webcam = true` and roll back to `prev_webcam`.
//! - P1-10: Partial TCC / Dynamic Boost writes returning non-Unsupported / non-InvalidArgument
//!   errors must set `wrote_tcc` / `wrote_dynamic_boost` so rollback restores captured baselines.
//! - P1-11: ODM `Unsupported`/`InvalidArgument` errors must not set `wrote_odm = true`, and
//!   missing `hw_odm_prev` on platforms where `read_perf_profile()` returns `Unavailable` must
//!   not force `CompensationFailed`.
//! - P1-12: Pre-hardware failures (before Phase 1) must record `WriteState::ConfirmedNotApplied`
//!   instead of `Compensated`.
//! - P1-13: `deferred_by_active_lease` with applied `profile:settings` must finish the journal
//!   cleanly under a single `io_lock` section so `replay_and_recover()` reports no unresolved txs.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ucc_config::{default_office_profile, ConfigManager, PROFILE_ID_OFFICE};
use ucc_contracts::{
    ActionId, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto, LeaseScope,
    PrivilegeLevel, WriteState, CONTRACT_VERSION,
};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

fn io_err(msg: &'static str) -> PlatformError {
    PlatformError::Io {
        context: msg,
        source: std::io::Error::other(msg),
    }
}

struct AuditPlatform {
    inner: Arc<MockPlatformBackend>,
    /// 0 = normal, 1 = mutate then Io error
    webcam_fault_mode: AtomicU8,
    /// 0 = normal, 1 = mutate then Io error
    tcc_fault_mode: AtomicU8,
    /// 0 = normal, 1 = mutate then Io error
    dynamic_boost_fault_mode: AtomicU8,
    dynamic_boost_w: AtomicI32,
    /// 0 = normal, 1 = Unsupported, 2 = InvalidArgument
    odm_set_fault_mode: AtomicU8,
    odm_unavailable: AtomicBool,
}

impl AuditPlatform {
    fn new(inner: Arc<MockPlatformBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            webcam_fault_mode: AtomicU8::new(0),
            tcc_fault_mode: AtomicU8::new(0),
            dynamic_boost_fault_mode: AtomicU8::new(0),
            dynamic_boost_w: AtomicI32::new(10),
            odm_set_fault_mode: AtomicU8::new(0),
            odm_unavailable: AtomicBool::new(false),
        })
    }
}

impl PlatformBackend for AuditPlatform {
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
        if self.odm_unavailable.load(Ordering::SeqCst) {
            return Err(PlatformError::Unavailable);
        }
        self.inner.read_perf_profile()
    }

    fn set_perf_profile(&self, profile: i32) -> Result<(), PlatformError> {
        match self.odm_set_fault_mode.load(Ordering::SeqCst) {
            1 => Err(PlatformError::Unsupported("injected ODM unsupported")),
            2 => Err(PlatformError::InvalidArgument("injected ODM invalid")),
            _ => self.inner.set_perf_profile(profile),
        }
    }

    fn read_webcam(&self) -> Result<bool, PlatformError> {
        self.inner.read_webcam()
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        if self.webcam_fault_mode.swap(0, Ordering::SeqCst) == 1 {
            // Simulate partial hardware mutation before returning I/O error.
            let _ = self.inner.set_webcam(enabled);
            return Err(io_err("injected partial webcam mutation failure"));
        }
        self.inner.set_webcam(enabled)
    }

    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        self.inner.read_tcc_offset()
    }

    fn set_tcc_offset(&self, offset: u8) -> Result<(), PlatformError> {
        if self.tcc_fault_mode.swap(0, Ordering::SeqCst) == 1 {
            let _ = self.inner.set_tcc_offset(offset);
            return Err(io_err("injected partial tcc mutation failure"));
        }
        self.inner.set_tcc_offset(offset)
    }

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.set_pwup(enable, level)
    }

    fn read_dynamic_boost_watts(&self) -> Result<i32, PlatformError> {
        Ok(self.dynamic_boost_w.load(Ordering::SeqCst))
    }

    fn set_dynamic_boost_watts(&self, watts: i32) -> Result<(), PlatformError> {
        if self.dynamic_boost_fault_mode.swap(0, Ordering::SeqCst) == 1 {
            self.dynamic_boost_w.store(watts, Ordering::SeqCst);
            return Err(io_err("injected partial dynamic boost mutation failure"));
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

    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.inner.set_mode_enable(enable)
    }

    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.inner.set_mode(mode)
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    backend: Arc<LiveUccdBackend>,
    platform: Arc<AuditPlatform>,
    raw_platform: Arc<MockPlatformBackend>,
}

fn seed_sysfs(tmp: &Path, sysfs: &MockSysfs) {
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
}

fn build_rig() -> Rig {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    let raw_sysfs = Arc::new(MockSysfs::new());
    seed_sysfs(&root, &raw_sysfs);

    let caps = PlatformCapabilities {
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
    };
    let raw_platform = Arc::new(MockPlatformBackend::new(caps));
    raw_platform.set_fan_temp(0, 50);
    raw_platform.set_fan_temp(1, 48);
    raw_platform.set_fan_speed(0, 35);
    raw_platform.set_fan_speed(1, 30);
    raw_platform.set_tdp_limits(0, (15, 90));
    raw_platform.set_tdp_limits(1, (20, 120));
    raw_platform.set_tdp_limits(2, (25, 140));
    raw_platform.set_webcam(true).unwrap();
    raw_platform.set_tcc_offset(5).unwrap();
    raw_platform.set_tdp(0, 45).unwrap();
    raw_platform.set_tdp(1, 65).unwrap();
    raw_platform.set_tdp(2, 85).unwrap();
    raw_platform.set_perf_profile(2).unwrap();
    let platform = AuditPlatform::new(Arc::clone(&raw_platform));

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

    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Audit P1 Profile TX Test".into(),
        platform: platform.clone(),
        sysfs: raw_sysfs,
        lighting_transport: raw_lighting,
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
    backend.activate_hardware();

    Rig {
        _tmp: tmp,
        backend,
        platform,
        raw_platform,
    }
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

#[test]
fn p1_09_webcam_partial_mutation_rolls_back_baseline() {
    let rig = build_rig();
    assert!(rig.raw_platform.read_webcam().unwrap());

    let mut prof = default_office_profile();
    prof.id = "p1-09-wc".into();
    prof.name = "P1-09 WC".into();
    prof.webcam.use_status = true;
    prof.webcam.status = false;
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    rig.platform.webcam_fault_mode.store(1, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof.id));
    // Must have rolled back to baseline `true` despite `set_webcam` returning Err(Io).
    assert!(
        rig.raw_platform.read_webcam().unwrap(),
        "webcam baseline must be restored on partial mutation failure"
    );
}

#[test]
fn p1_10_tcc_and_dynamic_boost_io_error_rolls_back_baseline() {
    let rig = build_rig();
    assert_eq!(rig.raw_platform.read_tcc_offset().unwrap(), 5);
    assert_eq!(rig.platform.read_dynamic_boost_watts().unwrap(), 10);

    let mut prof_tcc = default_office_profile();
    prof_tcc.id = "p1-10-tcc".into();
    prof_tcc.name = "P1-10 TCC".into();
    prof_tcc.cpu.max_temp_c = Some(85); // offset 20
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_tcc).unwrap()));

    rig.platform.tcc_fault_mode.store(1, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof_tcc.id));
    assert_eq!(
        rig.raw_platform.read_tcc_offset().unwrap(),
        5,
        "TCC offset baseline must be restored on non-Unsupported/non-InvalidArgument error"
    );

    let mut prof_db = default_office_profile();
    prof_db.id = "p1-10-db".into();
    prof_db.name = "P1-10 DB".into();
    prof_db.nvidia_dynamic_boost_w = Some(20);
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof_db).unwrap()));

    rig.platform
        .dynamic_boost_fault_mode
        .store(1, Ordering::SeqCst);
    assert!(!rig.backend.set_active_profile(&prof_db.id));
    assert_eq!(
        rig.platform.read_dynamic_boost_watts().unwrap(),
        10,
        "Dynamic Boost baseline must be restored on non-Unsupported/non-InvalidArgument error"
    );
}

#[test]
fn p1_11_odm_unsupported_or_unavailable_does_not_force_compensation_failed() {
    let rig = build_rig();
    rig.platform.odm_unavailable.store(true, Ordering::SeqCst);
    rig.platform.odm_set_fault_mode.store(1, Ordering::SeqCst);

    let mut prof = default_office_profile();
    prof.id = "p1-11-odm".into();
    prof.name = "P1-11 ODM".into();
    prof.odm_profile_name = Some("overboost".into());
    prof.odm_power_limits = vec![60, 80, 100];
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    assert!(!rig.backend.set_active_profile(&prof.id));
    assert_eq!(rig.raw_platform.read_tdp(0).unwrap(), 45);
    assert_eq!(rig.raw_platform.read_tdp(1).unwrap(), 65);
    assert_eq!(rig.raw_platform.read_tdp(2).unwrap(), 85);

    let replay = rig
        .backend
        .tx_journal()
        .replay_and_recover()
        .expect("replay journal");
    assert!(
        replay
            .valid_entries
            .iter()
            .all(|(_, e)| e.state != WriteState::CompensationFailed),
        "ODM Unsupported with Unavailable baseline must not record CompensationFailed: {:?}",
        replay.valid_entries
    );
}

#[test]
fn p1_12_pre_hardware_failure_records_confirmed_not_applied() {
    let rig = build_rig();

    let mut prof = default_office_profile();
    prof.id = "p1-12-prehw".into();
    prof.name = "P1-12 PreHW".into();
    // Invalid ODM profile name fails before Phase 1 hardware dispatch.
    prof.odm_profile_name = Some("definitely_not_a_real_odm_profile".into());
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    assert!(!rig.backend.set_active_profile(&prof.id));

    let replay = rig
        .backend
        .tx_journal()
        .replay_and_recover()
        .expect("replay journal");
    let has_confirmed_not_applied = replay
        .valid_entries
        .iter()
        .any(|(_, e)| e.state == WriteState::ConfirmedNotApplied);
    assert!(
        has_confirmed_not_applied,
        "pre-hardware failure must record ConfirmedNotApplied, got: {:?}",
        replay.valid_entries
    );
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "pre-hardware ConfirmedNotApplied failure must leave no unresolved txs"
    );
}

#[test]
fn p1_13_deferred_by_active_lease_leaves_no_unresolved_tx() {
    let rig = build_rig();

    let lease_resp = acquire_temp_profile_lease(
        &rig.backend,
        ":1.99",
        PROFILE_ID_OFFICE,
        LeaseScope::ExplicitOrProfileBound,
        Some(60_000),
    );
    assert!(
        matches!(
            lease_resp.outcome,
            ucc_contracts::ActionOutcome::Applied { .. }
        ),
        "expected temp profile lease to be accepted: {lease_resp:?}"
    );

    // Save a custom profile while a TempProfile lease is active so deferred_by_active_lease fires
    // with `profile:settings` durably applied and hardware stages compensated.
    let mut prof = default_office_profile();
    prof.id = "p1-13-deferred".into();
    prof.name = "P1-13 Deferred".into();
    assert!(rig
        .backend
        .save_custom_profile(&serde_json::to_string(&prof).unwrap()));

    let replay = rig
        .backend
        .tx_journal()
        .replay_and_recover()
        .expect("replay journal");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "deferred_by_active_lease must leave no unresolved txs after replay: {:?}",
        replay.unresolved_tx_ids
    );
}
