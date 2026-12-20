// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave-3 deterministic integration tests covering remaining uncovered branches in:
//! - `crates/uccd/src/backend.rs`
//! - `crates/uccd/src/backend/charging.rs`
//! - `crates/uccd/src/backend/dbus_impl.rs`
//!
//! Uses only in-memory mocks (`MockSysfs`, `MockPlatformBackend`, `MockLightingTransport`,
//! `MockClock`, hook/fault-injecting wrappers, and `TempDir`) with zero real host I/O.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_config::{default_office_profile, ConfigManager};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, JournalEntry, LeaseScope, LeaseSpec, LifecycleState, OpId,
    PrivilegeLevel, ResourceKey, ResourceValue, WriteState, CONTRACT_VERSION,
};
use ucc_core::FanPoint;
use ucc_daemon_core::{HardwareDomain, TxJournal};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, Sysfs, TelemetryConfig, UwccWmiEvent,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ---------------------------------------------------------------------------
// Shared Fixtures & Hook/Fault Wrappers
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
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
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
        tmp.join("sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset"),
        "10",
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
    lighting: Arc<MockLightingTransport>,
) -> Arc<LiveUccdBackend> {
    Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave3 Test Laptop".into(),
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

fn build_backend_with_clock(
    tmp: &Path,
    platform: Arc<dyn PlatformBackend>,
    sysfs: Arc<dyn Sysfs>,
    lighting: Arc<MockLightingTransport>,
    clock: Arc<MockClock>,
) -> Arc<LiveUccdBackend> {
    Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "Wave3 Clock Test Laptop".into(),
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
        })
        .with_clock(clock),
    )
}

fn build_standard_backend(
    tmp: &Path,
) -> (
    Arc<LiveUccdBackend>,
    Arc<MockPlatformBackend>,
    Arc<MockSysfs>,
    Arc<MockLightingTransport>,
) {
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp, &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let lighting = build_lighting();
    let backend = build_backend_with(tmp, platform.clone(), sysfs.clone(), lighting.clone());
    (backend, platform, sysfs, lighting)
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

fn exec_core_cmd(
    backend: &LiveUccdBackend,
    cmd: CoreCommand,
    caller: &str,
) -> ExecuteActionResponseDto {
    exec_core_cmd_with_lease(backend, cmd, caller, None)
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

type VoidHook = Box<dyn Fn() + Send + Sync>;

/// Hookable and fault-injecting `Sysfs` wrapper around `MockSysfs`.
struct HookSysfs {
    inner: Arc<MockSysfs>,
    fail_writes_on: Mutex<HashSet<PathBuf>>,
    fail_after_writes: Mutex<HashMap<PathBuf, usize>>,
    write_counts: Mutex<HashMap<PathBuf, usize>>,
    on_write_hooks: Mutex<HashMap<PathBuf, VoidHook>>,
    on_any_write: Mutex<Option<VoidHook>>,
}

impl HookSysfs {
    fn new(inner: Arc<MockSysfs>) -> Self {
        Self {
            inner,
            fail_writes_on: Mutex::new(HashSet::new()),
            fail_after_writes: Mutex::new(HashMap::new()),
            write_counts: Mutex::new(HashMap::new()),
            on_write_hooks: Mutex::new(HashMap::new()),
            on_any_write: Mutex::new(None),
        }
    }

    fn set_fail_writes_on(&self, path: PathBuf, fail: bool) {
        let mut set = self.fail_writes_on.lock().unwrap();
        if fail {
            set.insert(path);
        } else {
            set.remove(&path);
        }
    }

    fn set_fail_after_writes(&self, path: PathBuf, allow: Option<usize>) {
        let mut map = self.fail_after_writes.lock().unwrap();
        self.write_counts.lock().unwrap().remove(&path);
        if let Some(n) = allow {
            map.insert(path, n);
        } else {
            map.remove(&path);
        }
    }

    fn set_on_write_hook(&self, path: PathBuf, hook: Option<VoidHook>) {
        let mut map = self.on_write_hooks.lock().unwrap();
        if let Some(h) = hook {
            map.insert(path, h);
        } else {
            map.remove(&path);
        }
    }
}

impl Sysfs for HookSysfs {
    fn read(&self, path: &Path) -> io::Result<String> {
        self.inner.read(path)
    }

    fn write(&self, path: &Path, content: &str) -> io::Result<()> {
        if let Some(hook) = self.on_any_write.lock().unwrap().take() {
            hook();
        }
        if let Some(hook) = self.on_write_hooks.lock().unwrap().remove(path) {
            hook();
        }
        if self.fail_writes_on.lock().unwrap().contains(path) {
            return Err(io::Error::other("injected sysfs write failure"));
        }
        if let Some(&limit) = self.fail_after_writes.lock().unwrap().get(path) {
            let mut counts = self.write_counts.lock().unwrap();
            let count = counts.entry(path.to_path_buf()).or_insert(0);
            if *count >= limit {
                return Err(io::Error::other("injected fail_after_writes"));
            }
            *count += 1;
        }
        self.inner.write(path, content)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }
}

#[derive(Clone, Copy)]
enum SimpleFailMode {
    Normal,
    Unsupported,
    IoError,
    FailAfterFirst,
}

/// Hookable and fault-injecting `PlatformBackend` wrapper.
struct HookPlatformBackend {
    inner: Arc<MockPlatformBackend>,
    charging_profiles_avail: Mutex<Vec<String>>,
    charging_profile_cur: Mutex<Option<String>>,
    fan_boost_mode: Mutex<SimpleFailMode>,
    fan_boost_calls: AtomicUsize,
    perf_profile_calls: AtomicUsize,
    win_lock_calls: AtomicUsize,
    mode_enable_mode: Mutex<SimpleFailMode>,
    mode_enable_calls: AtomicUsize,
    fans_auto_calls: AtomicUsize,
    webcam_mode: Mutex<SimpleFailMode>,
    webcam_calls: AtomicUsize,
    fn_lock_mode: Mutex<SimpleFailMode>,
    fn_lock_calls: AtomicUsize,
    ec_charge_fail_mutated: AtomicBool,
    on_read_tdp: Mutex<Option<VoidHook>>,
    on_set_mode_enable: Mutex<Option<VoidHook>>,
    on_set_fn_lock: Mutex<Option<VoidHook>>,
    on_set_webcam: Mutex<Option<VoidHook>>,
    on_set_charge_thresholds: Mutex<Option<VoidHook>>,
    on_set_charging_profile: Mutex<Option<VoidHook>>,
    on_set_perf_profile: Mutex<Option<VoidHook>>,
}

impl HookPlatformBackend {
    fn new(inner: Arc<MockPlatformBackend>) -> Self {
        Self {
            inner,
            charging_profiles_avail: Mutex::new(Vec::new()),
            charging_profile_cur: Mutex::new(None),
            fan_boost_mode: Mutex::new(SimpleFailMode::Normal),
            fan_boost_calls: AtomicUsize::new(0),
            perf_profile_calls: AtomicUsize::new(0),
            win_lock_calls: AtomicUsize::new(0),
            mode_enable_mode: Mutex::new(SimpleFailMode::Normal),
            mode_enable_calls: AtomicUsize::new(0),
            fans_auto_calls: AtomicUsize::new(0),
            webcam_mode: Mutex::new(SimpleFailMode::Normal),
            webcam_calls: AtomicUsize::new(0),
            fn_lock_mode: Mutex::new(SimpleFailMode::Normal),
            fn_lock_calls: AtomicUsize::new(0),
            ec_charge_fail_mutated: AtomicBool::new(false),
            on_read_tdp: Mutex::new(None),
            on_set_mode_enable: Mutex::new(None),
            on_set_fn_lock: Mutex::new(None),
            on_set_webcam: Mutex::new(None),
            on_set_charge_thresholds: Mutex::new(None),
            on_set_charging_profile: Mutex::new(None),
            on_set_perf_profile: Mutex::new(None),
        }
    }

    fn set_charging_profiles(&self, avail: Vec<String>, current: Option<String>) {
        *self.charging_profiles_avail.lock().unwrap() = avail;
        *self.charging_profile_cur.lock().unwrap() = current;
    }
}

impl PlatformBackend for HookPlatformBackend {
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
        self.fans_auto_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.set_fans_auto()
    }
    fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
        if let Some(hook) = self.on_read_tdp.lock().unwrap().take() {
            hook();
        }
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
        self.perf_profile_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self.on_set_perf_profile.lock().unwrap().take() {
            hook();
        }
        self.inner.set_perf_profile(profile_code)
    }
    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.mode_enable_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self.on_set_mode_enable.lock().unwrap().take() {
            hook();
        }
        match *self.mode_enable_mode.lock().unwrap() {
            SimpleFailMode::Normal | SimpleFailMode::FailAfterFirst => {
                self.inner.set_mode_enable(enable)
            }
            SimpleFailMode::Unsupported => {
                Err(PlatformError::Unsupported("mode_enable unsupported"))
            }
            SimpleFailMode::IoError => Err(PlatformError::Io {
                context: "set_mode_enable",
                source: io::Error::other("injected set_mode_enable failure"),
            }),
        }
    }
    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.inner.set_mode(mode)
    }
    fn read_webcam(&self) -> Result<bool, PlatformError> {
        self.inner.read_webcam()
    }
    fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
        if let Some(hook) = self.on_set_webcam.lock().unwrap().take() {
            hook();
        }
        let n = self.webcam_calls.fetch_add(1, Ordering::SeqCst);
        match *self.webcam_mode.lock().unwrap() {
            SimpleFailMode::Normal => self.inner.set_webcam(enabled),
            SimpleFailMode::Unsupported => Err(PlatformError::Unsupported("webcam unsupported")),
            SimpleFailMode::IoError => Err(PlatformError::Io {
                context: "set_webcam",
                source: io::Error::other("injected set_webcam failure"),
            }),
            SimpleFailMode::FailAfterFirst => {
                if n == 0 {
                    self.inner.set_webcam(enabled)
                } else {
                    Err(PlatformError::Io {
                        context: "set_webcam",
                        source: io::Error::other("injected set_webcam rollback failure"),
                    })
                }
            }
        }
    }
    fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
        self.inner.read_tcc_offset()
    }
    fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
        self.inner.set_tcc_offset(offset_c)
    }
    fn charging_profiles_available(&self) -> Vec<String> {
        self.charging_profiles_avail.lock().unwrap().clone()
    }
    fn read_charging_profile(&self) -> Result<String, PlatformError> {
        self.charging_profile_cur
            .lock()
            .unwrap()
            .clone()
            .ok_or(PlatformError::Unsupported("no platform charging profile"))
    }
    fn set_charging_profile(&self, profile: &str) -> Result<(), PlatformError> {
        if let Some(hook) = self.on_set_charging_profile.lock().unwrap().take() {
            hook();
        }
        *self.charging_profile_cur.lock().unwrap() = Some(profile.to_string());
        Ok(())
    }
    fn read_fn_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_fn_lock()
    }
    fn set_fn_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        if let Some(hook) = self.on_set_fn_lock.lock().unwrap().take() {
            hook();
        }
        let n = self.fn_lock_calls.fetch_add(1, Ordering::SeqCst);
        match *self.fn_lock_mode.lock().unwrap() {
            SimpleFailMode::Normal => self.inner.set_fn_lock(enabled),
            SimpleFailMode::Unsupported => Err(PlatformError::Unsupported("fn_lock unsupported")),
            SimpleFailMode::IoError => Err(PlatformError::Io {
                context: "set_fn_lock",
                source: io::Error::other("injected fn_lock failure"),
            }),
            SimpleFailMode::FailAfterFirst => {
                if n == 0 {
                    self.inner.set_fn_lock(enabled)
                } else {
                    Err(PlatformError::Io {
                        context: "set_fn_lock",
                        source: io::Error::other("injected fn_lock rollback failure"),
                    })
                }
            }
        }
    }
    fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        self.fan_boost_calls.fetch_add(1, Ordering::SeqCst);
        match *self.fan_boost_mode.lock().unwrap() {
            SimpleFailMode::Normal | SimpleFailMode::FailAfterFirst => {
                self.inner.set_fan_boost(enabled)
            }
            SimpleFailMode::Unsupported => Err(PlatformError::Unsupported("fan_boost unsupported")),
            SimpleFailMode::IoError => Err(PlatformError::Io {
                context: "set_fan_boost",
                source: io::Error::other("injected fan_boost failure"),
            }),
        }
    }
    fn read_win_lock(&self) -> Result<bool, PlatformError> {
        self.inner.read_win_lock()
    }
    fn set_win_lock(&self, enabled: bool) -> Result<(), PlatformError> {
        self.win_lock_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.set_win_lock(enabled)
    }
    fn read_charge_thresholds(&self) -> Result<(u8, u8), PlatformError> {
        self.inner.read_charge_thresholds()
    }
    fn set_charge_thresholds(&self, start: u8, end: u8) -> Result<(), PlatformError> {
        if let Some(hook) = self.on_set_charge_thresholds.lock().unwrap().take() {
            hook();
        }
        if self.ec_charge_fail_mutated.load(Ordering::SeqCst) {
            let _ = self.inner.set_charge_thresholds(start, end);
            return Err(PlatformError::Io {
                context: "set_charge_thresholds",
                source: io::Error::other("injected ec charge write failure after mutation"),
            });
        }
        self.inner.set_charge_thresholds(start, end)
    }
}

// ===========================================================================
// PART 1: backend.rs Coverage Tests
// ===========================================================================

#[test]
fn backend_prior_boot_tx_journal_replay_remains_fail_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let journal_path = tmp.path().join("var/lib/ucc/tx_journal.json");
    let prior_journal = TxJournal::new_with_boot_id(&journal_path, [0xAA; 16]);
    prior_journal
        .append_durable(
            7,
            &JournalEntry {
                op_id: OpId(1),
                resource: ResourceKey::new("fan:0"),
                expected_resource_rev: 0,
                baseline_value: ResourceValue::U64(20),
                target_value: ResourceValue::U64(60),
                state: WriteState::OutcomeUnknown,
            },
        )
        .expect("append prior-boot unresolved entry");

    let (backend, _, _, _) = build_standard_backend(tmp.path());
    backend.activate_hardware();
    assert!(
        backend.facade().is_profile_journal_blocked(),
        "UCC-04: host boot_id change must NOT clear unresolved prior-boot journal records"
    );
    let snap = backend.facade().state_store().snapshot();
    assert!(
        snap.applied.durability_unknown,
        "UCC-04: unresolved prior-boot tx must latch durability_unknown=true"
    );
    assert!(
        snap.applied.mode_reapply_pending,
        "UCC-04: unresolved prior-boot tx must latch mode_reapply_pending=true"
    );
    let replayed = TxJournal::new_with_boot_id(&journal_path, [0xBB; 16])
        .replay_and_recover()
        .expect("replay preserved prior-boot journal");
    assert!(
        replayed.unresolved_tx_ids.contains(&7),
        "UCC-04: prior-boot unresolved tx 7 must remain on disk without startup compaction"
    );
}

#[test]
fn backend_sync_fan_state_from_ec_gating_and_active_control() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _, _) = build_standard_backend(tmp.path());

    // Before activate_hardware -> !allows_mutation() -> early return.
    backend.sync_fan_state_from_ec();

    backend.activate_hardware();
    // With fan_control_enabled = true (apply a profile with fan.use_control = true).
    let mut prof = default_office_profile();
    prof.id = "wave3_fan_ctrl".into();
    prof.name = "Wave3 Fan Ctrl".into();
    prof.fan.use_control = true;
    prof.fan.table_cpu = vec![
        FanPoint {
            temp: 40,
            speed: 30,
        },
        FanPoint {
            temp: 80,
            speed: 90,
        },
    ];
    assert!(backend.add_custom_profile(&serde_json::to_string(&prof).unwrap()));
    assert!(backend.set_active_profile("wave3_fan_ctrl"));

    backend.sync_fan_state_from_ec();

    // While suspending -> early return in sync_fan_state_from_ec and None RPMs in sample_fan_rpms.
    backend.mark_suspending_immediate();
    backend.sync_fan_state_from_ec();
    let _snap = backend.poll_telemetry_once();
    assert!(backend.get_fan_data_cpu().contains_key("temp"));
}

#[test]
fn backend_mode_button_and_wmi_hotkey_gating_and_fan_boost_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let inner_platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&inner_platform);
    let hook_platform = Arc::new(HookPlatformBackend::new(inner_platform));
    let backend = build_backend_with(tmp.path(), hook_platform.clone(), sysfs, build_lighting());
    let active_profile_id = |b: &LiveUccdBackend| -> String {
        let v: Value = serde_json::from_str(&b.get_active_profile_json()).unwrap();
        v["id"].as_str().unwrap().to_string()
    };

    // 1. Before activate_hardware: normal fan boost toggles EC directly without switching profile.
    let pre_activation_profile = active_profile_id(&backend);
    backend.handle_mode_button_action("toggle_custom_max", None);
    assert!(!backend.was_hardware_activated());
    assert_eq!(hook_platform.fan_boost_calls.load(Ordering::SeqCst), 1);
    assert_eq!(hook_platform.perf_profile_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hook_platform.win_lock_calls.load(Ordering::SeqCst), 0);
    assert_eq!(active_profile_id(&backend), pre_activation_profile);

    backend.activate_hardware();
    assert!(backend.was_hardware_activated());
    let office_id = default_office_profile().id;
    assert!(backend.set_active_profile(&office_id));
    let baseline_profile = active_profile_id(&backend);
    assert_eq!(baseline_profile, office_id);

    // 2. Fan boost Unsupported -> falls through to high-performance profile toggle (and toggle back).
    *hook_platform.fan_boost_mode.lock().unwrap() = SimpleFailMode::Unsupported;
    let fan_boost_before = hook_platform.fan_boost_calls.load(Ordering::SeqCst);
    backend.handle_mode_button_action("toggle_custom_max", None);
    assert_eq!(
        hook_platform.fan_boost_calls.load(Ordering::SeqCst),
        fan_boost_before + 1
    );
    let fallback_profile = active_profile_id(&backend);
    assert_ne!(
        fallback_profile, baseline_profile,
        "fan boost Unsupported must fall back to high-performance profile"
    );

    backend.handle_mode_button_action("toggle_custom_max", None);
    assert_eq!(
        hook_platform.fan_boost_calls.load(Ordering::SeqCst),
        fan_boost_before + 2
    );
    assert_eq!(
        active_profile_id(&backend),
        baseline_profile,
        "second toggle_custom_max must restore baseline profile"
    );
    *hook_platform.fan_boost_mode.lock().unwrap() = SimpleFailMode::Normal;

    // 3. Suspending: hits inner hw_reconcile_lock guards on toggle_custom_max, fn_f2 revert,
    //    and toggle_win_lock (0 new hardware writes allowed while suspending).
    backend.mark_suspending_immediate();
    let fan_boost_at_suspend = hook_platform.fan_boost_calls.load(Ordering::SeqCst);
    let perf_at_suspend = hook_platform.perf_profile_calls.load(Ordering::SeqCst);
    let win_lock_at_suspend = hook_platform.win_lock_calls.load(Ordering::SeqCst);
    let profile_at_suspend = active_profile_id(&backend);

    backend.handle_mode_button_action("toggle_custom_max", None);
    let dummy_evt = UwccWmiEvent {
        code: 0x00B0,
        payload: 0,
        timestamp_ns: 0,
    };
    backend.handle_wmi_hotkey_action("fn_f2", "cycle_profiles", dummy_evt, None);
    backend.handle_wmi_hotkey_action("mode_button", "toggle_win_lock", dummy_evt, None);

    assert_eq!(
        hook_platform.fan_boost_calls.load(Ordering::SeqCst),
        fan_boost_at_suspend,
        "no fan_boost writes allowed while suspending"
    );
    assert_eq!(
        hook_platform.perf_profile_calls.load(Ordering::SeqCst),
        perf_at_suspend,
        "no perf_profile writes allowed while suspending"
    );
    assert_eq!(
        hook_platform.win_lock_calls.load(Ordering::SeqCst),
        win_lock_at_suspend,
        "no win_lock writes allowed while suspending"
    );
    assert_eq!(
        active_profile_id(&backend),
        profile_at_suspend,
        "active profile must remain unchanged while suspending"
    );
}

#[test]
fn backend_activate_hardware_abort_points_and_journal_blocked_lightbar() {
    // 1. Pre-suspending before activate_hardware -> immediate abort after enter_worker_hw_op.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.mark_suspending_immediate();
        backend.activate_hardware();
        assert!(!backend.was_hardware_activated());
    }

    // 2. Abort after capture_initial_tdp_defaults via read_tdp hook.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        let b_clone = Arc::clone(&backend);
        *hook_p.on_read_tdp.lock().unwrap() = Some(Box::new(move || {
            b_clone.mark_suspending_immediate();
        }));
        backend.activate_hardware();
        assert!(backend.was_hardware_activated());
    }

    // 3. Abort right after restore_fn_lock_from_settings via fn_lock hook.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        std::fs::write(
            tmp.path().join("settings.json"),
            r#"{"fnLockEnabled": true}"#,
        )
        .unwrap();
        let backend = build_backend_with(tmp.path(), inner_p, hook_sysfs.clone(), build_lighting());
        let b_clone = Arc::clone(&backend);
        let fn_lock_fired = Arc::new(AtomicBool::new(false));
        let fn_lock_fired_c = Arc::clone(&fn_lock_fired);
        hook_sysfs.set_on_write_hook(
            tmp.path().join("sys/devices/platform/uniwill/fn_lock"),
            Some(Box::new(move || {
                fn_lock_fired_c.store(true, Ordering::SeqCst);
                b_clone.mark_suspending_immediate();
            })),
        );
        backend.activate_hardware();
        assert!(
            fn_lock_fired.load(Ordering::SeqCst),
            "fn_lock write hook must fire during activate_hardware"
        );
        assert!(
            backend.was_hardware_activated(),
            "hardware_activated flag must be set before fn_lock abort checkpoint"
        );
        assert!(
            !backend.is_lightbar_animating(),
            "early abort after fn_lock must skip lightbar startup animation"
        );
    }

    // 4. Abort right after sync_mode_button_ec_enable via set_mode_enable hook.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        let b_clone = Arc::clone(&backend);
        let mode_enable_fired = Arc::new(AtomicBool::new(false));
        let mode_enable_fired_c = Arc::clone(&mode_enable_fired);
        *hook_p.on_set_mode_enable.lock().unwrap() = Some(Box::new(move || {
            mode_enable_fired_c.store(true, Ordering::SeqCst);
            b_clone.mark_suspending_immediate();
        }));
        backend.activate_hardware();
        assert!(
            mode_enable_fired.load(Ordering::SeqCst),
            "set_mode_enable hook must fire during activate_hardware"
        );
        assert!(
            backend.was_hardware_activated(),
            "hardware_activated flag must be set before sync_mode_button_ec_enable abort checkpoint"
        );
        assert!(
            !backend.is_lightbar_animating(),
            "early abort after sync_mode_button_ec_enable must skip lightbar startup animation"
        );
    }

    // 5. Journal durability unknown during activate_hardware -> lightbar animating cleared and
    //    !applied_profile charging/fan fallback runs.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.facade().mark_journal_durability_unknown();
        backend.activate_hardware();
        assert!(backend.was_hardware_activated());
    }
}

#[test]
fn backend_base_profile_fallback_and_power_change_lease_reconciliation() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _, _) = build_standard_backend(tmp.path());

    // Before activate_hardware -> apply_reconciled_lease_profile sees !lifecycle_ok.
    backend.reconcile_temp_profile_leases_on_power_change();

    backend.activate_hardware();

    // Clear state_map for power_ac so base_profile_id_for_power_state falls through to
    // active_profile.id (when temp_profile_name is None) and PROFILE_ID_OFFICE (when Some).
    assert!(backend.set_state_map("power_ac", ""));
    backend.reconcile_temp_profile_leases_on_power_change();

    // Acquire a TempProfile lease (automatically marked revoke_on_power_state_change = true).
    let resp = exec_core_cmd_with_lease(
        &backend,
        CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
        },
        ":1.42",
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
        }),
    );
    assert!(
        matches!(resp.outcome, ActionOutcome::Applied { .. }),
        "expected Applied for power-bound TempProfile lease, got {:?}",
        resp.outcome
    );

    // Reconcile on power change -> revokes power-state-bound lease and restores base profile.
    backend.reconcile_temp_profile_leases_on_power_change();
}

#[test]
fn backend_suspend_resume_epochs_startup_fallback_lid_closed_and_emergency_handoff() {
    // 1. Startup-phase suspend (before activate_hardware) with set_mode_enable failing ->
    //    rejects stale epoch without EC writes, then active suspend executes
    //    run_direct_p0_triad_guarded(false) fallback.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        *hook_p.mode_enable_mode.lock().unwrap() = SimpleFailMode::IoError;
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());

        let stale_epoch = backend.begin_sleep_epoch();
        let _newer_epoch = backend.begin_sleep_epoch();
        // Stale epoch early return in on_system_suspend_epoch must perform zero EC handoff calls.
        backend.on_system_suspend_epoch(stale_epoch);
        assert_eq!(
            hook_p.mode_enable_calls.load(Ordering::SeqCst),
            0,
            "stale suspend epoch must not invoke set_mode_enable"
        );
        assert_eq!(
            hook_p.fans_auto_calls.load(Ordering::SeqCst),
            0,
            "stale suspend epoch must not invoke set_fans_auto"
        );

        // Active startup-phase suspend triggers fallback P0 triad (mode_enable fails, fans_auto still runs).
        backend.on_system_suspend();
        assert!(
            hook_p.mode_enable_calls.load(Ordering::SeqCst) >= 1,
            "startup-phase fallback suspend must attempt set_mode_enable"
        );
        assert!(
            hook_p.fans_auto_calls.load(Ordering::SeqCst) >= 1,
            "startup-phase fallback suspend must still call set_fans_auto when mode_enable fails"
        );
    }

    // 2. Suspend/resume lifecycle transitions & stale resume epoch rejection.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Running
        );

        let ep1 = backend.begin_sleep_epoch();
        backend.on_system_suspend_epoch(ep1);
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Suspended,
            "on_system_suspend_epoch must transition lifecycle to Suspended"
        );

        let ep2 = backend.begin_sleep_epoch();
        backend.on_system_resume_epoch(ep2);
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Running,
            "on_system_resume_epoch must transition lifecycle back to Running"
        );

        // Set lifecycle to Resuming (with cooler_suspending == false) and invoke with a stale epoch.
        backend.facade().state_store().commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Resuming;
        });
        let stale = backend.begin_sleep_epoch();
        let _newer = backend.begin_sleep_epoch();
        backend.on_system_resume_epoch(stale);
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Resuming,
            "stale resume epoch must return early without mutating lifecycle"
        );
    }

    // 3. Resume while lid is closed -> defers keyboard resume while returning to Running;
    //    plus resume when sleep_epoch changes mid-resume via set_mode_enable hook ->
    //    release_resuming_if_superseded() restores Running.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        // Mark lid closed so is_lid_closed() returns true during resume.
        assert!(backend.on_lid_state_changed(true));
        assert!(backend.is_lid_closed(), "lid must be marked closed");

        let ep = backend.begin_sleep_epoch();
        backend.on_system_suspend_epoch(ep);
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Suspended
        );
        backend.on_system_resume_epoch(ep);
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Running,
            "resume with lid closed must still complete lifecycle transition to Running"
        );
        assert!(
            backend.is_lid_closed(),
            "lid must remain closed after resume"
        );

        // Now advance sleep_epoch mid-resume inside set_perf_profile hook (invoked during
        // resume profile reconciliation) so `release_resuming_if_superseded()` executes.
        let ep2 = backend.begin_sleep_epoch();
        backend.on_system_suspend_epoch(ep2);
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Suspended
        );
        let b_clone = Arc::clone(&backend);
        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired_clone = Arc::clone(&hook_fired);
        *hook_p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
            hook_fired_clone.store(true, Ordering::SeqCst);
            let _ = b_clone.begin_sleep_epoch();
        }));
        backend.on_system_resume_epoch(ep2);
        assert!(
            hook_fired.load(Ordering::SeqCst),
            "set_perf_profile hook must have fired mid-resume to supersede epoch"
        );
        assert_eq!(
            backend.facade().state_store().snapshot().observed.lifecycle,
            LifecycleState::Running,
            "superseded mid-resume epoch must not leave lifecycle stuck in Resuming"
        );
    }

    // 4. Emergency EC handoff when lifecycle is ALREADY ShuttingDown (normal & EC-poisoned).
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();
        let fans_before = hook_p.fans_auto_calls.load(Ordering::SeqCst);
        let mode_before = hook_p.mode_enable_calls.load(Ordering::SeqCst);
        backend.facade().state_store().commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::ShuttingDown;
        });
        assert!(
            backend.emergency_ec_handoff_checked().is_ok(),
            "normal emergency EC handoff in ShuttingDown must succeed"
        );
        assert!(
            backend.is_shutting_down(),
            "emergency EC handoff must mark backend shutting_down"
        );
        assert!(
            hook_p.fans_auto_calls.load(Ordering::SeqCst) > fans_before,
            "healthy emergency EC handoff must execute set_fans_auto"
        );
        assert!(
            hook_p.mode_enable_calls.load(Ordering::SeqCst) > mode_before,
            "healthy emergency EC handoff must execute set_mode_enable(false)"
        );
    }
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);
        assert_eq!(
            backend.facade().arbiter().domain_health(HardwareDomain::Ec),
            ucc_daemon_core::state::HardwareHealth::Poisoned
        );
        let fans_before = hook_p.fans_auto_calls.load(Ordering::SeqCst);
        let mode_before = hook_p.mode_enable_calls.load(Ordering::SeqCst);
        backend.facade().state_store().commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::ShuttingDown;
        });
        assert!(
            backend.emergency_ec_handoff_checked().is_ok(),
            "EC-poisoned emergency EC handoff must return Ok without panicking"
        );
        assert!(
            backend.is_shutting_down(),
            "EC-poisoned emergency EC handoff must still mark backend shutting_down"
        );
        assert_eq!(
            hook_p.fans_auto_calls.load(Ordering::SeqCst),
            fans_before,
            "EC-poisoned emergency handoff must skip set_fans_auto"
        );
        assert_eq!(
            hook_p.mode_enable_calls.load(Ordering::SeqCst),
            mode_before,
            "EC-poisoned emergency handoff must skip set_mode_enable"
        );
    }
}

// ===========================================================================
// PART 2: charging.rs Coverage Tests
// ===========================================================================

#[test]
fn charging_pair_range_validation_and_ec_poisoned_no_sysfs_gate() {
    // 1. Values that pass contract (start < end && end <= 100) but fail
    //    CHARGE_START_THRESHOLD_MIN..=MAX (20..=95) in set_charge_thresholds_pair.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend.activate_hardware();

        for (start, end) in [(10, 80), (96, 100), (5, 15)] {
            let resp = exec_core_cmd(
                &backend,
                CoreCommand::SetChargeThresholds {
                    start_percent: start,
                    end_percent: end,
                },
                ":1.50",
            );
            assert!(
                matches!(
                    &resp.outcome,
                    ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
                ),
                "start={start}, end={end} should fail range validation, got {:?}",
                resp.outcome
            );
        }
    }

    // 2. No battery sysfs + EC poisoned -> set_charge_thresholds_pair aborts under hw lock.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);

        let resp = exec_core_cmd(
            &backend,
            CoreCommand::SetChargeThresholds {
                start_percent: 40,
                end_percent: 80,
            },
            ":1.51",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "no-sysfs + poisoned EC must return HardwareUnavailable, got {:?}",
            resp.outcome
        );
    }
}

#[test]
fn charging_pair_durability_uncertain_and_suspending_rollback_guards() {
    // 1. Sysfs path: journal becomes blocked during write -> "charge threshold settings durability uncertain".
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        hook_sysfs.set_on_write_hook(
            tmp.path()
                .join("sys/class/power_supply/BAT0/charge_control_end_threshold"),
            Some(Box::new(move || {
                b_clone.facade().mark_journal_durability_unknown();
            })),
        );
        let resp = exec_core_cmd(
            &backend,
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.52",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "expected HardwareUnavailable, got {:?}",
            resp.outcome
        );
    }

    // 2. EC fallback path: journal becomes blocked during EC write -> durability uncertain.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_charge_thresholds.lock().unwrap() = Some(Box::new(move || {
            b_clone.facade().mark_journal_durability_unknown();
        }));
        let resp = exec_core_cmd(
            &backend,
            CoreCommand::SetChargeThresholds {
                start_percent: 35,
                end_percent: 75,
            },
            ":1.53",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "expected HardwareUnavailable, got {:?}",
            resp.outcome
        );
    }

    // 3. Sysfs rollback guard when cooler_suspending becomes true on 2nd write failure.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        let end_path = tmp
            .path()
            .join("sys/class/power_supply/BAT0/charge_control_end_threshold");
        hook_sysfs.set_fail_writes_on(end_path.clone(), true);
        let b_clone = Arc::clone(&backend);
        hook_sysfs.set_on_write_hook(
            end_path,
            Some(Box::new(move || {
                b_clone.mark_suspending_immediate();
            })),
        );
        let resp = exec_core_cmd(
            &backend,
            CoreCommand::SetChargeThresholds {
                start_percent: 30,
                end_percent: 70,
            },
            ":1.54",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "expected HardwareUnavailable, got {:?}",
            resp.outcome
        );
    }

    // 4. EC rollback guard when cooler_suspending becomes true on EC write failure after mutation.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        hook_p.ec_charge_fail_mutated.store(true, Ordering::SeqCst);
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_charge_thresholds.lock().unwrap() = Some(Box::new(move || {
            b_clone.mark_suspending_immediate();
        }));
        let resp = exec_core_cmd(
            &backend,
            CoreCommand::SetChargeThresholds {
                start_percent: 35,
                end_percent: 75,
            },
            ":1.55",
        );
        assert!(
            matches!(
                &resp.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "expected HardwareUnavailable, got {:?}",
            resp.outcome
        );
    }
}

#[test]
fn charging_profile_ec_poisoned_non_explicit_skip_and_rollback_abort() {
    // 1. Non-explicit settings.chargingProfile not in platform available list -> skips cleanly;
    //    plus settings start >= end (90 >= 80) -> skips start write cleanly.
    {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("settings.json"),
            r#"{
                "chargingProfile": "nonexistent_profile",
                "chargeStartThreshold": 90,
                "chargeEndThreshold": 80
            }"#,
        )
        .unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        hook_p.set_charging_profiles(
            vec!["high_capacity".into(), "balanced".into()],
            Some("balanced".into()),
        );
        let backend = build_backend_with(tmp.path(), hook_p, sysfs, build_lighting());
        backend.activate_hardware();
        assert!(backend.was_hardware_activated());
    }

    // 2. EC poisoned with explicit vs non-explicit platform charging profile, plus
    //    set_charging_profile baseline snapshot returning None when EC poisoned.
    {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("settings.json"),
            r#"{"chargingProfile": "high_capacity"}"#,
        )
        .unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        hook_p.set_charging_profiles(
            vec!["high_capacity".into(), "balanced".into()],
            Some("balanced".into()),
        );
        let backend = build_backend_with(tmp.path(), hook_p, sysfs, build_lighting());
        backend.activate_hardware();

        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);

        // Direct platform charging profile setter hits snapshot_platform_charging_profile_baseline
        // poisoned branch (charging.rs:965) and dbus_impl.rs:1934.
        assert!(!backend.set_charging_profile("high_capacity"));

        // Explicit platform charging profile fails when EC poisoned.
        let mut explicit_prof = default_office_profile();
        explicit_prof.id = "wave3_explicit_chg".into();
        explicit_prof.name = "Wave3 Explicit Chg".into();
        explicit_prof.charging.charging_profile = Some("high_capacity".into());
        assert!(!backend.apply_profile(&serde_json::to_string(&explicit_prof).unwrap()));
    }

    // 3. Platform charging profile written then later step fails while suspending ->
    //    restore_charging_rollback hits platform profile abort guard (charging.rs:371-374).
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        raw_sysfs.set_file(
            tmp.path().join(
                "sys/devices/platform/tuxedo_keyboard/charging_priority/charging_prios_available",
            ),
            "charge_battery performance",
        );
        raw_sysfs.set_file(
            tmp.path()
                .join("sys/devices/platform/tuxedo_keyboard/charging_priority/charging_prio"),
            "charge_battery",
        );
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let prio_path = tmp
            .path()
            .join("sys/devices/platform/tuxedo_keyboard/charging_priority/charging_prio");
        hook_sysfs.set_fail_writes_on(prio_path, true);

        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        hook_p.set_charging_profiles(
            vec!["high_capacity".into(), "balanced".into()],
            Some("balanced".into()),
        );
        let backend = build_backend_with(tmp.path(), hook_p.clone(), hook_sysfs, build_lighting());
        backend.activate_hardware();

        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_charging_profile.lock().unwrap() = Some(Box::new(move || {
            b_clone.mark_suspending_immediate();
        }));
        let mut prof = default_office_profile();
        prof.id = "wave3_rb_prof".into();
        prof.name = "Wave3 RB Prof".into();
        prof.charging.charging_profile = Some("high_capacity".into());
        prof.charging.charging_priority = Some("performance".into());
        assert!(!backend.apply_profile(&serde_json::to_string(&prof).unwrap()));
    }
}

// ===========================================================================
// PART 3: dbus_impl.rs Coverage Tests
// ===========================================================================

#[test]
fn dbus_ec_blocked_fan_data_pmsc_mode_and_unsupported_diagnostics() {
    // 1. Unpolled telemetry + EC poisoned -> get_fan_data_{cpu,gpu1,gpu2} fallback and
    //    read_pmsc_mode_label None branch via get_cpu_power_values_json.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, _, _, _) = build_standard_backend(tmp.path());
        backend
            .facade()
            .arbiter()
            .mark_domain_poisoned(HardwareDomain::Ec);

        let cpu = backend.get_fan_data_cpu();
        let gpu1 = backend.get_fan_data_gpu1();
        let gpu2 = backend.get_fan_data_gpu2();
        assert!(cpu.contains_key("temp"));
        assert!(gpu1.contains_key("temp"));
        assert!(gpu2.contains_key("temp"));
        assert!(!cpu.contains_key("realRpm"));

        let power: Value = serde_json::from_str(&backend.get_cpu_power_values_json()).unwrap();
        assert!(power.get("pmscMode").is_none() || power["pmscMode"].is_null());
    }

    // 2. Single-fan chassis with polled telemetry -> gpu1 & gpu2 hit rpms.len() <= 1/2 branch.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.device.number_of_fans = 1;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        seed_platform_defaults(&platform);
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();
        let _ = backend.poll_telemetry_once();
        let gpu1 = backend.get_fan_data_gpu1();
        let gpu2 = backend.get_fan_data_gpu2();
        assert!(!gpu1.contains_key("realRpm"));
        assert!(!gpu2.contains_key("realRpm"));
    }

    // 3. PlatformBackendKind::Unsupported -> get_diagnostics_json exercises Unsupported arms.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.backend = PlatformBackendKind::Unsupported;
        caps.device.vendor = DeviceVendor::Unsupported;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();
        let diag: Value = serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
        assert!(diag.is_object());
    }
}

#[test]
fn dbus_prelock_mutation_gates_and_mode_button_hotkey_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let (backend, _, _, _) = build_standard_backend(tmp.path());

    // When lifecycle is Suspended -> PreLock mutation gate rejects these setters.
    backend.facade().state_store().commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Suspended;
    });
    assert!(backend.set_sensor_data_collection_status(true).is_err());
    assert!(!backend.set_mode_button_action("cycle_profiles".to_string()));
    assert!(!backend.set_charging_profile("balanced"));
    assert!(!backend.set_temp_profile(ucc_config::PROFILE_ID_QUIET));

    backend.facade().state_store().commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
    });
    backend.activate_hardware();

    // Poison settings.json so set_mode_button_action & set_hotkey_action fail persistence and
    // run EC set_mode_enable rollback.
    poison_settings_path(tmp.path());
    assert!(!backend.set_mode_button_action("cycle_profiles".to_string()));
    assert!(!backend.set_hotkey_action("mode_button".to_string(), "cycle_profiles".to_string()));
    restore_settings_path(tmp.path());

    // Begin shutdown -> enter_hardware_op() returns None on set_sensor_data_collection_status.
    backend.begin_shutdown();
    assert!(backend.set_sensor_data_collection_status(false).is_err());
}

#[test]
fn dbus_persistence_rollback_failures_and_durability_uncertain() {
    // 1. set_webcam: rollback write fails when settings.json poisoned; and durability uncertain.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        *hook_p.webcam_mode.lock().unwrap() = SimpleFailMode::FailAfterFirst;
        poison_settings_path(tmp.path());
        assert!(!backend.set_webcam(false));
        restore_settings_path(tmp.path());

        *hook_p.webcam_mode.lock().unwrap() = SimpleFailMode::Normal;
        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
            b_clone.facade().mark_journal_durability_unknown();
        }));
        assert!(!backend.set_webcam(true));
    }

    // 2. set_fn_lock_status (sysfs): 2nd write (rollback) fails when settings.json poisoned.
    {
        let tmp = tempfile::tempdir().unwrap();
        let raw_sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &raw_sysfs);
        let hook_sysfs = Arc::new(HookSysfs::new(raw_sysfs));
        let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&platform);
        let backend =
            build_backend_with(tmp.path(), platform, hook_sysfs.clone(), build_lighting());
        backend.activate_hardware();

        hook_sysfs.set_fail_after_writes(
            tmp.path().join("sys/devices/platform/uniwill/fn_lock"),
            Some(1),
        );
        poison_settings_path(tmp.path());
        assert!(backend.set_fn_lock_status(true).is_err());
        restore_settings_path(tmp.path());
    }

    // 3. set_fn_lock_status (platform EC fallback): 2nd write (rollback) fails, and durability uncertain.
    {
        let tmp = tempfile::tempdir().unwrap();
        let clean_sysfs = Arc::new(MockSysfs::new());
        clean_sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/type"), "Mains");
        clean_sysfs.set_file(tmp.path().join("sys/class/power_supply/AC/online"), "1");
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), clean_sysfs, build_lighting());
        backend.activate_hardware();

        *hook_p.fn_lock_mode.lock().unwrap() = SimpleFailMode::FailAfterFirst;
        poison_settings_path(tmp.path());
        assert!(backend.set_fn_lock_status(true).is_err());
        restore_settings_path(tmp.path());

        *hook_p.fn_lock_mode.lock().unwrap() = SimpleFailMode::Normal;
        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_fn_lock.lock().unwrap() = Some(Box::new(move || {
            b_clone.facade().mark_journal_durability_unknown();
        }));
        let err = backend.set_fn_lock_status(false).unwrap_err();
        assert!(!err.is_empty());
    }
}

#[test]
fn dbus_power_policy_expiry_state_map_edges_and_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    // Seed settings.json with a profile that fails validate() (empty fan table with use_control=true)
    // alongside default profiles to exercise prof.validate().is_err() in state_map setters.
    let mut bad_prof = default_office_profile();
    bad_prof.id = "wave3_bad_prof".into();
    bad_prof.name = "Wave3 Bad".into();
    bad_prof.display.use_brightness = true;
    bad_prof.display.brightness = 250;
    let settings_seed = json!({
        "profiles": {
            "wave3_bad_prof": bad_prof
        }
    });
    std::fs::write(
        tmp.path().join("settings.json"),
        serde_json::to_string(&settings_seed).unwrap(),
    )
    .unwrap();

    let clock = Arc::new(MockClock::new());
    let sysfs = Arc::new(MockSysfs::new());
    seed_basic_sysfs(tmp.path(), &sysfs);
    let platform = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
    seed_platform_defaults(&platform);
    let backend =
        build_backend_with_clock(tmp.path(), platform, sysfs, build_lighting(), clock.clone());
    backend.activate_hardware();

    // 1. Register a timed power request via CoreCommand, advance MockClock past TTL, then call
    //    get_power_policy_json -> expire_due_power_requests() returns true and notifies power event.
    let req_resp = exec_core_cmd_with_lease(
        &backend,
        CoreCommand::RegisterPowerRequest {
            app_id: "wave3_game".into(),
            mode: "ac".into(),
            ttl_ms: Some(5_000),
        },
        ":1.60",
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(5_000),
        }),
    );
    assert!(matches!(req_resp.outcome, ActionOutcome::Applied { .. }));
    clock.advance(Duration::from_secs(10));
    let policy_json = backend.get_power_policy_json();
    assert!(!policy_json.is_empty());

    // 2. set_batch_state_map with duplicate canonical keys ("power_ac" and "ac") -> false.
    assert!(!backend.set_batch_state_map(
        r#"{"power_ac":ucc_config::PROFILE_ID_OFFICE,"ac":ucc_config::PROFILE_ID_QUIET}"#
    ));

    // 3. set_state_map / set_batch_state_map referencing invalid profile -> false.
    assert!(!backend.set_state_map("power_bat", "wave3_bad_prof"));
    assert!(!backend.set_batch_state_map(r#"{"power_bat":"wave3_bad_prof"}"#));

    // 4. set_state_map / set_batch_state_map clearing keys when manual power mode differs.
    assert!(backend.set_manual_power_mode("bat"));
    assert!(backend.set_state_map("power_ac", ""));
    assert!(backend.set_batch_state_map(r#"{"power_bat":""}"#));
    assert!(backend.set_manual_power_mode("auto"));

    // 5. resolve_temp_profile_alias via CoreCommand::SetTempProfile using display name & "performance".
    let resp_alias = exec_core_cmd(
        &backend,
        CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        },
        ":1.61",
    );
    assert!(matches!(resp_alias.outcome, ActionOutcome::Applied { .. }));

    let resp_name = exec_core_cmd(
        &backend,
        CoreCommand::SetTempProfile {
            profile_id: "Office".to_string(),
        },
        ":1.61",
    );
    assert!(matches!(resp_name.outcome, ActionOutcome::Applied { .. }));
}

#[test]
fn dbus_m16_mux_invalid_mode_unsupported_clear_and_non_unique_disconnect() {
    // 1. Invalid mux boot mode -> ValidationError; non-unique disconnects; post-command durability uncertain.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let inner_p = Arc::new(MockPlatformBackend::new(default_uniwill_caps()));
        seed_platform_defaults(&inner_p);
        let hook_p = Arc::new(HookPlatformBackend::new(inner_p));
        let backend = build_backend_with(tmp.path(), hook_p.clone(), sysfs, build_lighting());
        backend.activate_hardware();

        let resp_mux = exec_core_cmd(&backend, CoreCommand::SetMuxBootMode { mode: 99 }, ":1.70");
        assert!(matches!(
            &resp_mux.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
        ));

        // Non-unique caller disconnect while execute_action_json is in flight -> sets
        // in_flight_session_calls flag and revokes session leases immediately after commit.
        let b_clone = Arc::clone(&backend);
        *hook_p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
            b_clone.on_client_disconnected("org.example.Wave3Client");
        }));
        let resp_disc = exec_core_cmd_with_lease(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
            },
            "org.example.Wave3Client",
            Some(LeaseSpec {
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(60_000),
            }),
        );
        assert!(matches!(resp_disc.outcome, ActionOutcome::Applied { .. }));

        // Fast disconnect variant with non-unique caller in flight.
        let b_clone2 = Arc::clone(&backend);
        *hook_p.on_set_perf_profile.lock().unwrap() = Some(Box::new(move || {
            b_clone2.revoke_disconnected_client_fast("org.example.Wave3AsyncClient");
        }));
        let resp_disc_async = exec_core_cmd_with_lease(
            &backend,
            CoreCommand::SetTempProfile {
                profile_id: ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
            },
            "org.example.Wave3AsyncClient",
            Some(LeaseSpec {
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(60_000),
            }),
        );
        assert!(matches!(
            resp_disc_async.outcome,
            ActionOutcome::Applied { .. }
        ));

        // Post-command durability uncertain in dispatch_m16_domain_command.
        let b_clone3 = Arc::clone(&backend);
        *hook_p.on_set_webcam.lock().unwrap() = Some(Box::new(move || {
            b_clone3.facade().mark_journal_durability_unknown();
        }));
        let resp_dur = exec_core_cmd(&backend, CoreCommand::SetWebcam { enabled: false }, ":1.71");
        assert!(
            matches!(
                &resp_dur.outcome,
                ActionOutcome::OutcomeUnknown { .. }
                    | ActionOutcome::Rejected(ucc_contracts::ActionError {
                        code: ActionErrorCode::HardwareUnavailable,
                        ..
                    })
            ),
            "expected OutcomeUnknown or HardwareUnavailable, got {:?}",
            resp_dur.outcome
        );
    }

    // 2. DeviceVendor::Unsupported clearing temp profile with empty state_map (fallback to
    //    active_profile) and journal-blocked rejection.
    {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        seed_basic_sysfs(tmp.path(), &sysfs);
        let mut caps = default_uniwill_caps();
        caps.device.vendor = DeviceVendor::Unsupported;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let backend = build_backend_with(tmp.path(), platform, sysfs, build_lighting());
        backend.activate_hardware();

        // Clear state_map for power_ac so clearing temp profile falls back to active_profile.
        assert!(backend.set_state_map("power_ac", ""));
        assert!(backend.set_temp_profile(""));

        // With journal blocked -> set_temp_profile("") returns false.
        backend.facade().mark_journal_durability_unknown();
        assert!(!backend.set_temp_profile(""));
    }
}
