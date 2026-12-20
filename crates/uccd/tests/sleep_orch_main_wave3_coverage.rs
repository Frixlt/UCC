// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 3 deterministic integration coverage tests for:
//! - `crates/uccd/src/bin/ucc-sleep.rs`
//! - `crates/uccd/src/main.rs`
//! - `crates/uccd/src/orchestrator.rs`
//!
//! Zero real host `/sys` or real system D-Bus mutations: all tests use `TempDir`, `MockSysfs`,
//! `MockClock`, `MockLightingTransport`, mock `PlatformBackend`, `UCC_READ_ONLY_PREVIEW=1`, and
//! isolated private session D-Bus (`dbus-run-session`).

#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use ucc_config::ConfigManager;
use ucc_dbus::{
    AllowAllAuthorizer, UccdBackend, DBUS_INTERFACE, DBUS_PATH, DBUS_SERVICE, DBUS_SERVICE_ALT,
};
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockClock, MockPlatformBackend,
    MockSysfs, PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError,
    PowerDeviceController, TelemetryConfig, UwccWmiEvent,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::backend::{LiveUccdBackend, UccdDependencies};
use uccd::PidLock;
use uccd::{
    prepare_sleep, prepare_sleep_with_ec_handoff, resume_sleep, DaemonRuntime, LidPolicyConfig,
    SleepOperations, SleepState, SleepStateStore,
};

/// Serialize tests that acquire shared well-known names on the test session bus
/// (`com.uniwill.uccd`, `de.uniwill.uccd`, `org.freedesktop.login1`, `org.freedesktop.UPower`).
fn dbus_name_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

// ---------------------------------------------------------------------------
// Configurable mock PlatformBackend & harness
// ---------------------------------------------------------------------------

type ReleaseGate = Arc<(Mutex<bool>, Condvar)>;

struct Wave3Platform {
    inner: MockPlatformBackend,
    override_kind: Option<PlatformBackendKind>,
    panic_on_set_fans_auto: AtomicBool,
    delay_set_fans_auto_ms: AtomicUsize,
    on_set_fans_auto_notify: Mutex<Option<Arc<Notify>>>,
    set_fans_auto_release: Mutex<Option<ReleaseGate>>,
    delay_activate_tdp_ms: AtomicUsize,
    on_activate_tdp_notify: Mutex<Option<Arc<Notify>>>,
}

impl Wave3Platform {
    fn new(caps: PlatformCapabilities) -> Self {
        Self {
            inner: MockPlatformBackend::new(caps),
            override_kind: None,
            panic_on_set_fans_auto: AtomicBool::new(false),
            delay_set_fans_auto_ms: AtomicUsize::new(0),
            on_set_fans_auto_notify: Mutex::new(None),
            set_fans_auto_release: Mutex::new(None),
            delay_activate_tdp_ms: AtomicUsize::new(0),
            on_activate_tdp_notify: Mutex::new(None),
        }
    }

    fn with_kind(mut self, kind: PlatformBackendKind) -> Self {
        self.override_kind = Some(kind);
        self
    }
}

impl PlatformBackend for Wave3Platform {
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
        if let Some(notify) = self.on_set_fans_auto_notify.lock().unwrap().clone() {
            notify.notify_one();
        }
        if let Some(gate) = self.set_fans_auto_release.lock().unwrap().clone() {
            let (lock, cvar) = &*gate;
            let mut released = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !*released {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = cvar.wait_timeout(released, remaining).unwrap();
                released = g;
            }
        }
        let delay = self.delay_set_fans_auto_ms.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay as u64));
        }
        if self.panic_on_set_fans_auto.load(Ordering::SeqCst) {
            panic!("injected set_fans_auto panic for wave3 coverage");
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
        if let Some(notify) = self.on_activate_tdp_notify.lock().unwrap().take() {
            notify.notify_one();
            let delay = self.delay_activate_tdp_ms.load(Ordering::SeqCst);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay as u64));
            }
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

    fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
        self.inner.set_pwup(enable, level)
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

    fn poll_wmi_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
        self.inner.poll_wmi_event()
    }
}

struct TestHarness {
    backend: Arc<LiveUccdBackend>,
    platform: Arc<Wave3Platform>,
    sysfs: Arc<MockSysfs>,
}

fn build_harness(
    dir: &Path,
    kind_override: Option<PlatformBackendKind>,
    lid_policy: LidPolicyConfig,
) -> TestHarness {
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        dir.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(dir.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(dir.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(dir.join("sys/class/hwmon/hwmon0/temp1_input"), "54000");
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

    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            water_cooler_supported: true,
            webcam_switch: true,
            ctgp_supported: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    };

    let mut platform = Wave3Platform::new(caps);
    if let Some(kind) = kind_override {
        platform = platform.with_kind(kind);
    }
    platform.inner.set_fan_temp(0, 54);
    platform.inner.set_fan_temp(1, 49);
    platform.inner.set_fan_speed(0, 40);
    platform.inner.set_fan_speed(1, 35);
    platform.inner.set_fan_rpm(0, 2400);
    platform.inner.set_fan_rpm(1, 2100);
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
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave3 Test Uniwill".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting,
        config_manager: ConfigManager::with_custom_path(dir.join("settings.json")),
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
        lid_policy,
    })
    .with_clock(clock);

    TestHarness {
        backend: Arc::new(backend),
        platform,
        sysfs,
    }
}

async fn wait_for_bus_name_owned(conn: &zbus::Connection, name: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let Ok(proxy) = zbus::fdo::DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(wb) = zbus::names::WellKnownName::try_from(name) else {
        return false;
    };
    while Instant::now() < deadline {
        if proxy
            .name_has_owner(wb.clone().into())
            .await
            .unwrap_or(false)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

async fn wait_child_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status.code().unwrap_or(-1));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

// ===========================================================================
// SECTION 1: `ucc-sleep` CLI, user-namespace root check & session D-Bus capture
// ===========================================================================

#[test]
fn ucc_sleep_cli_preview_and_non_root_arg_validation() {
    let bin = env!("CARGO_BIN_EXE_ucc-sleep");

    for preview_val in ["1", "true"] {
        for args in [&["prepare"][..], &["resume"][..], &[][..]] {
            let mut cmd = Command::new(bin);
            cmd.env("UCC_READ_ONLY_PREVIEW", preview_val).args(args);
            let out = common::run_output_with_timeout(cmd, Duration::from_secs(15))
                .expect("spawn ucc-sleep in preview mode");
            assert!(!out.status.success());
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("Sleep integration is disabled in read-only previews"),
                "unexpected stderr for preview={preview_val}, args={args:?}: {stderr}"
            );
        }
    }

    for args in [
        &[][..],
        &["-h"][..],
        &["--help"][..],
        &["-v"][..],
        &["--version"][..],
        &["unknown"][..],
        &["prepare", "extra"][..],
        &["resume", "extra"][..],
    ] {
        let mut cmd = Command::new(bin);
        cmd.env_remove("UCC_READ_ONLY_PREVIEW")
            .env("UCCD_DBUS_SESSION", "1")
            .env("UCCD_DBUS_SERVICE", "com.uniwill.uccd.Wave3Unused")
            .args(args);
        let out = common::run_output_with_timeout(cmd, Duration::from_secs(15))
            .expect("spawn ucc-sleep non-root");
        assert!(!out.status.success(), "expected failure for args {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Usage (root only): ucc-sleep prepare|resume"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ucc_sleep_root_namespace_cli_args_and_resume_no_snapshot() {
    let mut unshare_probe = Command::new("unshare");
    unshare_probe.args([
        "-r",
        "-m",
        "sh",
        "-c",
        "mount -t tmpfs tmpfs /run && ([ ! -d /sys/devices ] || mount -t tmpfs tmpfs /sys/devices)",
    ]);
    let unshare_ok = common::run_output_with_timeout(unshare_probe, Duration::from_secs(10))
        .is_ok_and(|o| o.status.success());
    if !unshare_ok {
        assert!(
            !common::require_userns_tests(),
            "unshare -r -m failed (required when UCC_REQUIRE_USERNS_TESTS=1 unless UCC_ALLOW_SKIP_USERNS_TESTS=1)"
        );
        eprintln!("skipping ucc_sleep_root_namespace_cli_args_and_resume_no_snapshot: unshare -r -m unavailable");
        return;
    }

    let bin = env!("CARGO_BIN_EXE_ucc-sleep");

    // With euid == 0 in an unprivileged user namespace, arg validation lines are evaluated
    // without touching /run, /sys, or D-Bus.
    for args in [
        &[][..],
        &["--help"][..],
        &["--version"][..],
        &["bogus"][..],
        &["prepare", "extra"][..],
    ] {
        let mut cmd = Command::new("unshare");
        cmd.arg("-r")
            .arg(bin)
            .args(args)
            .env("UCC_PLATFORM_BACKEND", "unsupported")
            .env_remove("UCC_READ_ONLY_PREVIEW");
        let out = common::run_output_with_timeout(cmd, Duration::from_secs(15))
            .expect("spawn ucc-sleep under unshare -r");
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Usage (root only): ucc-sleep prepare|resume"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }

    // Run `ucc-sleep resume` inside an isolated mount namespace with fresh tmpfs `/run`
    // (and `/sys/devices` when present) plus `UCC_PLATFORM_BACKEND=unsupported`, so host
    // `/run/ucc` and hardware EC/sysfs are never touched and no host-dependent skip occurs.
    let resume_script = r#"
set -e
mount -t tmpfs tmpfs /run
if [ -d /sys/devices ]; then
    mount -t tmpfs tmpfs /sys/devices
fi
exec "$UCC_SLEEP_BIN" resume
"#;
    let mut cmd = Command::new("unshare");
    cmd.args(["-r", "-m", "sh", "-c", resume_script])
        .env("UCC_SLEEP_BIN", bin)
        .env("UCC_PLATFORM_BACKEND", "unsupported")
        .env_remove("UCC_READ_ONLY_PREVIEW");
    let out = common::run_output_with_timeout(cmd, Duration::from_secs(15))
        .expect("spawn ucc-sleep resume under unshare -r -m");
    assert!(
        out.status.success(),
        "expected ucc-sleep resume with isolated empty /run to succeed; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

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
                std::io::BufRead::read_line(&mut reader, &mut line)
                    .expect("failed reading dbus-daemon address");
                line
            }),
        )
        .await
        .expect("timed out reading dbus-daemon address")
        .expect("dbus-daemon address reader panicked");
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

struct SessionDbusSleepOps {
    bus_address: String,
    bus_name: String,
    active: AtomicBool,
    fail_stop: AtomicBool,
    stopped: AtomicBool,
    started: AtomicBool,
}

impl SleepOperations for SessionDbusSleepOps {
    fn is_daemon_active(&self) -> Result<bool, String> {
        Ok(self.active.load(Ordering::SeqCst))
    }

    fn capture_runtime_state(&self) -> Result<SleepState, String> {
        let conn = zbus::blocking::connection::Builder::address(self.bus_address.as_str())
            .map_err(|e| format!("session bus address error: {e}"))?
            .build()
            .map_err(|e| format!("session bus error: {e}"))?;
        let proxy = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(&conn)
            .destination(self.bus_name.as_str())
            .map_err(|e| e.to_string())?
            .path(DBUS_PATH)
            .map_err(|e| e.to_string())?
            .interface(DBUS_INTERFACE)
            .map_err(|e| e.to_string())?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .map_err(|e| e.to_string())?;
        let policy_json: String = proxy
            .call("GetPowerPolicyJSON", &())
            .map_err(|e| e.to_string())?;
        let cooler_enabled: bool = proxy
            .call("IsWaterCoolerEnabled", &())
            .map_err(|e| e.to_string())?;
        let parsed: serde_json::Value =
            serde_json::from_str(&policy_json).map_err(|e| e.to_string())?;
        let manual_mode = parsed
            .get("manual_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string();
        assert!(SleepState::valid_mode(&manual_mode));
        Ok(SleepState {
            was_active: true,
            manual_mode,
            cooler_enabled,
        })
    }

    fn stop_daemon(&self) -> Result<(), String> {
        if self.fail_stop.load(Ordering::SeqCst) {
            return Err("injected stop_daemon failure".to_string());
        }
        self.stopped.store(true, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn start_daemon(&self) -> Result<(), String> {
        self.started.store(true, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn ucc_sleep_mock_dbus_capture_and_state_store_roundtrip() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
    let bus_name = "com.uniwill.uccd.Wave3SleepCapture";
    let conn = daemon.connect().await;

    let runtime = DaemonRuntime::start_on_connection(
        conn,
        bus_name,
        h.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .expect("start mock uccd on session bus");

    let state_dir = tmp.path().join("sleep-state");
    fs::create_dir_all(&state_dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let state_path = state_dir.join("sleep-state.json");
    let uid = nix::unistd::geteuid().as_raw();

    // Run blocking D-Bus capture + SleepStateStore transitions on a blocking thread so the
    // tokio server serving `bus_name` stays responsive.
    let bus_address_owned = daemon.address.clone();
    let bus_name_owned = bus_name.to_string();
    let state_path_clone = state_path.clone();
    tokio::task::spawn_blocking(move || {
        let store = SleepStateStore::new(&state_path_clone, uid);

        // 1. Corrupted JSON snapshot is tolerated and overwritten during prepare_sleep.
        fs::write(&state_path_clone, "{corrupted-json").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state_path_clone, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let ops = SessionDbusSleepOps {
            bus_address: bus_address_owned.clone(),
            bus_name: bus_name_owned.clone(),
            active: AtomicBool::new(true),
            fail_stop: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            started: AtomicBool::new(false),
        };
        let ec_handoff = AtomicBool::new(false);
        prepare_sleep_with_ec_handoff(&store, &ops, || {
            ec_handoff.store(true, Ordering::SeqCst);
        })
        .expect("prepare_sleep_with_ec_handoff succeeds");
        assert!(ops.stopped.load(Ordering::SeqCst));
        assert!(ec_handoff.load(Ordering::SeqCst));

        let saved = store.load().unwrap().expect("snapshot persisted");
        assert!(saved.was_active);
        assert!(SleepState::valid_mode(&saved.manual_mode));

        // 2. Resume restarts daemon.
        resume_sleep(&store, &ops).expect("resume_sleep restarts daemon");
        assert!(ops.started.load(Ordering::SeqCst));
        store.clear().unwrap();

        // 3. stop_daemon failure while daemon remains active clears snapshot and skips EC handoff.
        ops.fail_stop.store(true, Ordering::SeqCst);
        let ec_handoff_fail = AtomicBool::new(false);
        let err = prepare_sleep_with_ec_handoff(&store, &ops, || {
            ec_handoff_fail.store(true, Ordering::SeqCst);
        })
        .unwrap_err();
        assert!(err.contains("injected stop_daemon failure"));
        assert!(!ec_handoff_fail.load(Ordering::SeqCst));
        assert!(store.load().unwrap().is_none());

        // 4. Inactive daemon saves default snapshot and resume_sleep clears it.
        ops.active.store(false, Ordering::SeqCst);
        ops.fail_stop.store(false, Ordering::SeqCst);
        prepare_sleep(&store, &ops).expect("prepare_sleep when inactive");
        let inactive_snap = store.load().unwrap().expect("inactive snapshot saved");
        assert!(!inactive_snap.was_active);
        resume_sleep(&store, &ops).expect("resume_sleep clears inactive snapshot");
        assert!(store.load().unwrap().is_none());
    })
    .await
    .unwrap();

    runtime.shutdown(Duration::from_secs(2)).await;
}

// ===========================================================================
// SECTION 2: `uccd` CLI flags, PID lock, `--stop`, signals & bus-loss
// ===========================================================================

#[test]
fn uccd_cli_help_version_invalid_flags_debug_and_pid_lock_contention() {
    let bin = env!("CARGO_BIN_EXE_uccd");

    for flag in ["-h", "--help"] {
        let mut cmd = Command::new(bin);
        cmd.arg(flag);
        let out =
            common::run_output_with_timeout(cmd, Duration::from_secs(15)).expect("run uccd --help");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage:"));
        assert!(stdout.contains("--debug"));
        assert!(stdout.contains("--start"));
        assert!(stdout.contains("--stop"));
    }

    for flag in ["-v", "--version"] {
        let mut cmd = Command::new(bin);
        cmd.arg(flag);
        let out = common::run_output_with_timeout(cmd, Duration::from_secs(15))
            .expect("run uccd --version");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("uccd version"));
        assert!(stdout.contains(env!("CARGO_PKG_VERSION")));
    }

    let mut cmd_bad = Command::new(bin);
    cmd_bad.arg("--invalid-wave3-flag");
    let out_bad = common::run_output_with_timeout(cmd_bad, Duration::from_secs(15))
        .expect("run uccd with invalid flag");
    assert!(!out_bad.status.success());
    let stderr_bad = String::from_utf8_lossy(&out_bad.stderr);
    let stdout_bad = String::from_utf8_lossy(&out_bad.stdout);
    assert!(stderr_bad.contains("Unknown argument: --invalid-wave3-flag"));
    assert!(stdout_bad.contains("Usage:"));

    // `--debug --start` and PidLock contention require `/run` isolation so `resolve_pid_file()`
    // always uses `XDG_RUNTIME_DIR` even under root or writable `/run`.
    let Some(mut cmd_dbg) = uccd_cmd_isolated_run_no_dbus(bin) else {
        assert!(
            !common::require_run_isolation(),
            "/run isolation required for uccd --debug/--start PID lock tests under CI/GITHUB_ACTIONS or UCC_REQUIRE_NON_ROOT_TESTS"
        );
        eprintln!("skipping --debug/--start PID lock subcases: /run is not isolated");
        return;
    };
    let tmp_dbg = tempfile::tempdir().unwrap();
    cmd_dbg
        .args(["--debug", "--start"])
        .env("XDG_RUNTIME_DIR", tmp_dbg.path())
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            "unix:path=/nonexistent/uccd_wave3_dbg.sock",
        )
        .env_remove("UCC_ALLOW_SESSION_BUS");
    let out_dbg = common::run_output_with_timeout(cmd_dbg, Duration::from_secs(15))
        .expect("run uccd --debug --start");
    assert!(!out_dbg.status.success());
    let stderr_dbg = String::from_utf8_lossy(&out_dbg.stderr);
    assert!(
        stderr_dbg.contains("System D-Bus unavailable"),
        "unexpected stderr: {stderr_dbg}"
    );

    // Held PidLock forces immediate exit(1) at PidLock::acquire error path.
    let mut cmd_lock = uccd_cmd_isolated_run_no_dbus(bin).expect("isolated /run command");
    let tmp_lock = tempfile::tempdir().unwrap();
    let pid_file = tmp_lock.path().join("uccd.pid");
    let _held = PidLock::acquire(&pid_file).expect("acquire test PidLock");
    cmd_lock
        .arg("--start")
        .env("XDG_RUNTIME_DIR", tmp_lock.path())
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            "unix:path=/nonexistent/uccd_wave3_lock.sock",
        )
        .env_remove("UCC_ALLOW_SESSION_BUS");
    let out_lock = common::run_output_with_timeout(cmd_lock, Duration::from_secs(15))
        .expect("run uccd while PID lock held");
    assert!(!out_lock.status.success());
    let combined_lock = format!(
        "{}{}",
        String::from_utf8_lossy(&out_lock.stdout),
        String::from_utf8_lossy(&out_lock.stderr)
    );
    assert!(
        combined_lock.contains("Daemon is already running with PID")
            || combined_lock.contains("PID lock"),
        "expected PidLock contention error in stdout/stderr, got: {combined_lock}"
    );
    assert!(
        !combined_lock.contains("System D-Bus unavailable"),
        "expected PidLock failure before D-Bus init, got: {combined_lock}"
    );
}

fn host_run_has_uccd_pid_or_is_writable() -> (bool, bool) {
    use nix::unistd::{access, geteuid, AccessFlags};
    let writable =
        access("/run/ucc", AccessFlags::W_OK).is_ok() || access("/run", AccessFlags::W_OK).is_ok();
    let user_pid = format!("/run/user/{}/uccd.pid", geteuid().as_raw());
    let has_pid = fs::symlink_metadata("/run/ucc/uccd.pid").is_ok()
        || fs::symlink_metadata("/run/uccd.pid").is_ok()
        || fs::symlink_metadata(&user_pid).is_ok();
    (writable, has_pid)
}

fn unshare_ro_run_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut cmd = Command::new("unshare");
        cmd.args(["-r", "-m", "sh", "-c", "mount -t tmpfs -o ro tmpfs /run"]);
        common::run_output_with_timeout(cmd, Duration::from_secs(10))
            .is_ok_and(|o| o.status.success())
    })
}

/// Builds a `Command` for `uccd` with `/run` isolated as an empty read-only `tmpfs` via
/// `unshare -r -m` (for non-D-Bus CLI/PID tests), or directly when `/run` is already
/// read-only and contains no host `uccd.pid`. Returns `None` if isolation is required but
/// unavailable so tests never touch host `/run/uccd.pid` or signal a host `uccd`.
fn uccd_cmd_isolated_run_no_dbus(bin: &str) -> Option<Command> {
    if unshare_ro_run_supported() {
        let mut cmd = Command::new("unshare");
        cmd.args([
            "-r",
            "-m",
            "sh",
            "-c",
            "mount -t tmpfs -o ro tmpfs /run && exec \"$@\"",
            "--",
            bin,
        ]);
        return Some(cmd);
    }
    let (writable, has_pid) = host_run_has_uccd_pid_or_is_writable();
    if !writable && !has_pid {
        Some(Command::new(bin))
    } else {
        None
    }
}

/// Builds a `Command` for `uccd` that must also authenticate to the test session `dbus-daemon`.
/// Uses direct execution when `/run` is non-writable (so `resolve_pid_file` uses
/// `XDG_RUNTIME_DIR`), or `unshare -r -m` when running as root (`geteuid() == 0`, preserving
/// UID 0 for D-Bus EXTERNAL auth) and the session bus socket is not under `/run/`.
async fn unshare_ro_run_supported_async() -> bool {
    static SUPPORTED: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
    *SUPPORTED
        .get_or_init(|| async {
            tokio::time::timeout(
                Duration::from_secs(10),
                tokio::process::Command::new("unshare")
                    .args(["-r", "-m", "sh", "-c", "mount -t tmpfs -o ro tmpfs /run"])
                    .kill_on_drop(true)
                    .status(),
            )
            .await
            .is_ok_and(|r| r.is_ok_and(|s| s.success()))
        })
        .await
}

async fn uccd_cmd_isolated_run_dbus(bin: &str, bus_addr: &str) -> Option<Command> {
    use nix::unistd::geteuid;
    let (writable, _) = host_run_has_uccd_pid_or_is_writable();
    if !writable {
        return Some(Command::new(bin));
    }
    let bus_under_run = bus_addr.contains("=/run/");
    if !bus_under_run && geteuid().is_root() && unshare_ro_run_supported_async().await {
        let mut cmd = Command::new("unshare");
        cmd.args([
            "-r",
            "-m",
            "sh",
            "-c",
            "mount -t tmpfs -o ro tmpfs /run && exec \"$@\"",
            "--",
            bin,
        ]);
        Some(cmd)
    } else {
        None
    }
}

#[test]
fn uccd_stop_pid_file_validation_and_stale_inode_cleanup() {
    let bin = env!("CARGO_BIN_EXE_uccd");
    let run_stop = |dir: &Path| -> Option<std::process::Output> {
        let mut cmd = uccd_cmd_isolated_run_no_dbus(bin)?;
        cmd.arg("--stop").env("XDG_RUNTIME_DIR", dir);
        Some(
            common::run_output_with_timeout(cmd, Duration::from_secs(15)).expect("run uccd --stop"),
        )
    };
    let tmp = tempfile::tempdir().unwrap();
    let pid_path = tmp.path().join("uccd.pid");

    // 1. Missing PID file -> exit 1.
    let Some(out_missing) = run_stop(tmp.path()) else {
        assert!(
            !common::require_run_isolation(),
            "/run isolation required for uccd --stop PID tests under CI/GITHUB_ACTIONS or UCC_REQUIRE_NON_ROOT_TESTS"
        );
        eprintln!(
            "skipping uccd_stop_pid_file_validation_and_stale_inode_cleanup: /run is not isolated"
        );
        return;
    };
    assert!(!out_missing.status.success());
    assert!(String::from_utf8_lossy(&out_missing.stderr).contains("PID file not found"));

    // 2. Symlink PID file -> refused.
    let target = tmp.path().join("real.pid");
    fs::write(&target, "99999\n").unwrap();
    std::os::unix::fs::symlink(&target, &pid_path).unwrap();
    let out_sym = run_stop(tmp.path()).expect("isolated /run stop");
    assert!(!out_sym.status.success());
    assert!(String::from_utf8_lossy(&out_sym.stderr).contains("is a symlink"));
    fs::remove_file(&pid_path).unwrap();

    // 3. Non-numeric PID -> exit 1.
    fs::write(&pid_path, "not-a-pid\n").unwrap();
    let out_nan = run_stop(tmp.path()).expect("isolated /run stop");
    assert!(!out_nan.status.success());
    assert!(String::from_utf8_lossy(&out_nan.stderr).contains("Invalid PID in file"));

    // 4. PID <= 1 -> refused.
    for sys_pid in ["0\n", "1\n"] {
        fs::write(&pid_path, sys_pid).unwrap();
        let out_sys = run_stop(tmp.path()).expect("isolated /run stop");
        assert!(!out_sys.status.success());
        assert!(
            String::from_utf8_lossy(&out_sys.stderr).contains("refusing to send signal to system")
        );
    }

    // 5a. Unlocked recycled live PID -> cleaned up safely and exits 0.
    fs::write(&pid_path, format!("{}\n", std::process::id())).unwrap();
    let out_unlocked = run_stop(tmp.path()).expect("isolated /run stop");
    assert!(out_unlocked.status.success());
    assert!(
        String::from_utf8_lossy(&out_unlocked.stderr).contains("is not locked by a running daemon")
    );
    assert!(
        !pid_path.exists(),
        "unlocked recycled PID file should have been unlinked"
    );

    // 5b. Locked live non-uccd process (our own test binary PID) -> refused by comm check.
    fs::write(&pid_path, format!("{}\n", std::process::id())).unwrap();
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pid_path)
        .unwrap();
    let _pid_lock = nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .expect("acquire exclusive flock on test PID file");
    let out_self = run_stop(tmp.path()).expect("isolated /run stop");
    assert!(!out_self.status.success());
    assert!(String::from_utf8_lossy(&out_self.stderr).contains("does not match daemon name 'uccd'"));
    drop(_pid_lock);

    // 6. Stale exited PID -> ESRCH -> remove_pid_file_if_same_inode removes file and exits 0.
    let mut short_child = Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("spawn short-lived child");
    let dead_pid = short_child.id();
    let _ = short_child.wait();
    fs::write(&pid_path, format!("{dead_pid}\n")).unwrap();
    let out_stale = run_stop(tmp.path()).expect("isolated /run stop");
    assert!(
        out_stale.status.success(),
        "expected stale PID cleanup to exit 0; stderr={}",
        String::from_utf8_lossy(&out_stale.stderr)
    );
    assert!(
        !pid_path.exists(),
        "stale PID file should have been unlinked"
    );
}

#[tokio::test]
async fn uccd_session_bus_lifecycle_stop_sigterm_sigint_and_bus_loss() {
    let _guard = dbus_name_lock().lock().await;
    let daemon = PrivateDbusDaemon::spawn().await;
    let bin = env!("CARGO_BIN_EXE_uccd");
    if uccd_cmd_isolated_run_dbus(bin, &daemon.address)
        .await
        .is_none()
    {
        assert!(
            !common::require_run_isolation(),
            "/run is writable and unshare isolation is unavailable under CI/GITHUB_ACTIONS or UCC_REQUIRE_NON_ROOT_TESTS"
        );
        eprintln!(
            "skipping uccd_session_bus_lifecycle_stop_sigterm_sigint_and_bus_loss: /run is writable without unshare isolation"
        );
        return;
    }
    let session_conn = daemon.connect().await;

    struct ChildGuard(Option<std::process::Child>);
    impl ChildGuard {
        fn new(child: std::process::Child) -> Self {
            Self(Some(child))
        }
        fn as_mut(&mut self) -> &mut std::process::Child {
            self.0.as_mut().expect("child already taken")
        }
    }
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    // --- Subcase A: `--start` + `--stop` (verifies verify_daemon_process, parse_proc_starttime,
    // SIGTERM signal watcher, /proc/<pid>/stat wait loop, and PID file removal) ---
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut child = ChildGuard::new(
            uccd_cmd_isolated_run_dbus(bin, &daemon.address)
                .await
                .expect("isolated /run command")
                .arg("--start")
                .env("UCC_READ_ONLY_PREVIEW", "1")
                .env("UCC_ALLOW_SESSION_BUS", "1")
                .env("DBUS_SESSION_BUS_ADDRESS", &daemon.address)
                .env("UCC_PLATFORM_BACKEND", "unsupported")
                .env(
                    "DBUS_SYSTEM_BUS_ADDRESS",
                    "unix:path=/nonexistent/uccd_wave3_stop.sock",
                )
                .env("XDG_RUNTIME_DIR", tmp.path())
                .env("XDG_CONFIG_HOME", tmp.path())
                .env("HOME", tmp.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn uccd --start"),
        );

        assert!(
            wait_for_bus_name_owned(&session_conn, DBUS_SERVICE, Duration::from_secs(5)).await,
            "uccd failed to acquire {DBUS_SERVICE} on session bus"
        );

        let mut stop_cmd = uccd_cmd_isolated_run_dbus(bin, &daemon.address)
            .await
            .expect("isolated /run command");
        stop_cmd.arg("--stop").env("XDG_RUNTIME_DIR", tmp.path());
        let stop_out = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::task::spawn_blocking(move || {
                common::run_output_with_timeout(stop_cmd, Duration::from_secs(14))
            }),
        )
        .await
        .expect("uccd --stop timed out")
        .expect("join uccd --stop")
        .expect("run uccd --stop");
        assert!(
            stop_out.status.success(),
            "uccd --stop failed: stdout={} stderr={}",
            String::from_utf8_lossy(&stop_out.stdout),
            String::from_utf8_lossy(&stop_out.stderr)
        );

        let code = wait_child_with_timeout(child.as_mut(), Duration::from_secs(5)).await;
        assert_eq!(code, Some(0), "uccd should exit 0 on SIGTERM from --stop");
        assert!(!tmp.path().join("uccd.pid").exists());
    }

    // --- Subcase B: `--start` + `SIGINT` (covers SIGINT arm of signal_watcher) ---
    {
        let tmp = tempfile::tempdir().unwrap();
        let mut child = ChildGuard::new(
            uccd_cmd_isolated_run_dbus(bin, &daemon.address)
                .await
                .expect("isolated /run command")
                .arg("--start")
                .env("UCC_READ_ONLY_PREVIEW", "1")
                .env("UCC_ALLOW_SESSION_BUS", "1")
                .env("DBUS_SESSION_BUS_ADDRESS", &daemon.address)
                .env("UCC_PLATFORM_BACKEND", "unsupported")
                .env(
                    "DBUS_SYSTEM_BUS_ADDRESS",
                    "unix:path=/nonexistent/uccd_wave3_int.sock",
                )
                .env("XDG_RUNTIME_DIR", tmp.path())
                .env("XDG_CONFIG_HOME", tmp.path())
                .env("HOME", tmp.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn uccd for SIGINT"),
        );

        assert!(
            wait_for_bus_name_owned(&session_conn, DBUS_SERVICE, Duration::from_secs(5)).await,
            "uccd failed to acquire {DBUS_SERVICE} for SIGINT test"
        );

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.as_mut().id() as i32),
            nix::sys::signal::Signal::SIGINT,
        )
        .expect("send SIGINT to uccd");

        let code = wait_child_with_timeout(child.as_mut(), Duration::from_secs(5)).await;
        assert_eq!(code, Some(0), "uccd should exit 0 on SIGINT");
    }

    // --- Subcase C: private dbus-daemon killed while uccd is running (covers NameLost / bus loss) ---
    match Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(bus_child_raw) => {
            let mut bus_child = ChildGuard::new(bus_child_raw);
            use std::io::{BufRead, BufReader};
            let mut addr = String::new();
            if let Some(stdout) = bus_child.as_mut().stdout.take() {
                if let Ok(Ok(line)) = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::task::spawn_blocking(move || {
                        let mut reader = BufReader::new(stdout);
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        line
                    }),
                )
                .await
                {
                    addr = line;
                }
            }
            let addr = addr.trim().to_string();
            if !addr.is_empty() {
                let tmp = tempfile::tempdir().unwrap();
                let mut uccd_child = ChildGuard::new(
                    uccd_cmd_isolated_run_dbus(bin, &addr)
                        .await
                        .expect("isolated /run command")
                        .arg("--start")
                        .env("UCC_READ_ONLY_PREVIEW", "1")
                        .env("UCC_ALLOW_SESSION_BUS", "1")
                        .env("UCC_PLATFORM_BACKEND", "unsupported")
                        .env("DBUS_SESSION_BUS_ADDRESS", &addr)
                        .env(
                            "DBUS_SYSTEM_BUS_ADDRESS",
                            "unix:path=/nonexistent/uccd_wave3_lost.sock",
                        )
                        .env("XDG_RUNTIME_DIR", tmp.path())
                        .env("XDG_CONFIG_HOME", tmp.path())
                        .env("HOME", tmp.path())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .expect("spawn uccd against private dbus-daemon"),
                );

                let priv_conn = zbus::connection::Builder::address(addr.as_str())
                    .expect("valid private bus address")
                    .build()
                    .await
                    .expect("connect to private dbus-daemon");
                let owned =
                    wait_for_bus_name_owned(&priv_conn, DBUS_SERVICE, Duration::from_secs(5)).await;
                assert!(owned, "uccd failed to own {DBUS_SERVICE} on private bus");
                drop(priv_conn);

                // Kill private dbus-daemon -> uccd observes NameLost stream close and exits non-zero.
                drop(bus_child);

                let code =
                    wait_child_with_timeout(uccd_child.as_mut(), Duration::from_secs(5)).await;
                assert!(
                    matches!(code, Some(c) if c != 0),
                    "uccd should exit non-zero when D-Bus connection is lost; got {code:?}"
                );
            } else {
                drop(bus_child);
                assert!(
                    !common::require_dbus_tests(),
                    "Subcase C: dbus-daemon returned empty address under CI/GITHUB_ACTIONS or UCC_REQUIRE_DBUS_TESTS"
                );
                eprintln!("skipping Subcase C: dbus-daemon returned empty address");
            }
        }
        Err(err) => {
            assert!(
                !common::require_dbus_tests(),
                "Subcase C: dbus-daemon unavailable under CI/GITHUB_ACTIONS or UCC_REQUIRE_DBUS_TESTS: {err}"
            );
            eprintln!("skipping Subcase C: dbus-daemon unavailable ({err})");
        }
    }
}

// ===========================================================================
// SECTION 3: `orchestrator.rs` startup abort, predecessor panic, workers,
//            power-source switching, water-cooler reconnect & login1 restart
// ===========================================================================

#[tokio::test]
async fn orchestrator_startup_cancel_before_and_during_activate_releases_alt_name() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let _guard = dbus_name_lock().lock().await;

    // --- Subcase A: Cancel after acquiring DBUS_SERVICE + DBUS_SERVICE_ALT while waiting for
    // predecessor shutdown (`hw_cleanup_needed == false`, `release_name == true`). ---
    {
        let tmp1 = tempfile::tempdir().unwrap();
        let h1 = build_harness(tmp1.path(), None, LidPolicyConfig::default());
        let fan_auto_started = Arc::new(Notify::new());
        let fan_auto_release = Arc::new((Mutex::new(false), Condvar::new()));
        *h1.platform.on_set_fans_auto_notify.lock().unwrap() = Some(fan_auto_started.clone());
        *h1.platform.set_fans_auto_release.lock().unwrap() = Some(fan_auto_release.clone());

        let conn1 = daemon.connect().await;
        let rt1 = DaemonRuntime::start_on_connection(
            conn1,
            DBUS_SERVICE,
            h1.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
        )
        .await
        .expect("start predecessor runtime");

        // Start predecessor shutdown in background; it releases DBUS_SERVICE before blocking
        // inside `set_fans_auto()`, keeping an in-flight shutdown token registered deterministically.
        let shutdown_task = tokio::spawn(async move {
            rt1.shutdown(Duration::from_secs(3)).await;
        });

        tokio::time::timeout(Duration::from_secs(2), fan_auto_started.notified())
            .await
            .expect("timed out waiting for set_fans_auto notification");

        let tmp2 = tempfile::tempdir().unwrap();
        let h2 = build_harness(tmp2.path(), None, LidPolicyConfig::default());
        let conn2 = daemon.connect().await;
        let cancel_notify = Arc::new(Notify::new());
        let cancel_trigger = cancel_notify.clone();
        let watch_conn = daemon.connect().await;
        let watcher = tokio::spawn(async move {
            let owned =
                wait_for_bus_name_owned(&watch_conn, DBUS_SERVICE_ALT, Duration::from_secs(2))
                    .await;
            assert!(
                owned,
                "successor must acquire DBUS_SERVICE_ALT before cancellation"
            );
            cancel_trigger.notify_one();
        });

        let res = DaemonRuntime::start_on_connection_cancellable(
            conn2,
            DBUS_SERVICE,
            h2.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
            async move {
                cancel_notify.notified().await;
            },
        )
        .await
        .expect("cancellable startup should return Ok(None)");
        assert!(res.is_none());

        watcher.await.expect("watcher task panicked");
        let verify_conn = daemon.connect().await;
        assert!(
            !wait_for_bus_name_owned(&verify_conn, DBUS_SERVICE_ALT, Duration::from_millis(100))
                .await,
            "DBUS_SERVICE_ALT must be released when successor startup is cancelled"
        );

        {
            let (lock, cvar) = &*fan_auto_release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        shutdown_task.await.unwrap();
    }

    // --- Subcase B: Cancel during `activate_hardware()` (`hw_cleanup_needed == true`,
    // `release_name == true`, `name == DBUS_SERVICE`) -> releases both primary & alt names. ---
    {
        let tmp = tempfile::tempdir().unwrap();
        let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
        let activate_started = Arc::new(Notify::new());
        *h.platform.on_activate_tdp_notify.lock().unwrap() = Some(activate_started.clone());
        h.platform
            .delay_activate_tdp_ms
            .store(150, Ordering::SeqCst);

        let conn = daemon.connect().await;
        let res = DaemonRuntime::start_on_connection_cancellable(
            conn,
            DBUS_SERVICE,
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
            async move {
                activate_started.notified().await;
            },
        )
        .await
        .expect("cancelled during activate should return Ok(None)");
        assert!(res.is_none());
        assert!(h.backend.is_shutting_down());
        let verify_conn = daemon.connect().await;
        assert!(
            !wait_for_bus_name_owned(&verify_conn, DBUS_SERVICE_ALT, Duration::from_millis(100))
                .await,
            "DBUS_SERVICE_ALT must be released when cancelled during activate_hardware"
        );
    }
}

#[tokio::test]
async fn orchestrator_predecessor_panic_releases_alt_name_and_recovers() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let _guard = dbus_name_lock().lock().await;

    // 1. Predecessor panics during shutdown() -> records ShutdownOutcome::Failed.
    let tmp1 = tempfile::tempdir().unwrap();
    let h1 = build_harness(tmp1.path(), None, LidPolicyConfig::default());
    let conn1 = daemon.connect().await;
    let rt1 = DaemonRuntime::start_on_connection(
        conn1,
        DBUS_SERVICE,
        h1.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .expect("start predecessor");
    struct ShutdownRegistryCleanupGuard(&'static str);
    impl Drop for ShutdownRegistryCleanupGuard {
        fn drop(&mut self) {
            uccd::orchestrator::clear_shutdown_registry_for_test(self.0);
        }
    }
    let _registry_cleanup = ShutdownRegistryCleanupGuard(DBUS_SERVICE);

    h1.platform
        .panic_on_set_fans_auto
        .store(true, Ordering::SeqCst);
    rt1.shutdown(Duration::from_secs(2)).await;

    // 2. Next startup on DBUS_SERVICE acquires primary + alt, sees predecessor failure,
    // releases both names (including DBUS_SERVICE_ALT), and returns Err.
    let tmp2 = tempfile::tempdir().unwrap();
    let h2 = build_harness(tmp2.path(), None, LidPolicyConfig::default());
    let conn2 = daemon.connect().await;
    let err = DaemonRuntime::start_on_connection(
        conn2,
        DBUS_SERVICE,
        h2.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .err()
    .expect("startup must fail after predecessor panic");
    assert!(
        err.to_string().contains("predecessor cleanup failed"),
        "unexpected error: {err}"
    );
    let check_conn = daemon.connect().await;
    assert!(
        !wait_for_bus_name_owned(&check_conn, DBUS_SERVICE_ALT, Duration::from_millis(50)).await,
        "DBUS_SERVICE_ALT must be released when predecessor cleanup fails"
    );

    // 3. R2-UCCD-04: Failed predecessor entry stays latched (fail-closed) so a second
    // restart attempt on the same bus name also fails instead of bypassing the barrier.
    let tmp3 = tempfile::tempdir().unwrap();
    let h3 = build_harness(tmp3.path(), None, LidPolicyConfig::default());
    let conn3 = daemon.connect().await;
    let err2 = DaemonRuntime::start_on_connection(
        conn3,
        DBUS_SERVICE,
        h3.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .err()
    .expect("second startup must remain fail-closed while predecessor failure is latched");
    assert!(
        err2.to_string().contains("predecessor cleanup failed"),
        "unexpected second error: {err2}"
    );
}

#[tokio::test]
async fn orchestrator_telemetry_power_switching_wmi_win_lock_and_water_cooler() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let _bus_guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(
        tmp.path(),
        Some(PlatformBackendKind::Uwcc),
        LidPolicyConfig::default(),
    );
    let conn = daemon.connect().await;
    let bus_name = "com.uniwill.uccd.Wave3Workers";

    let runtime = DaemonRuntime::start_on_connection(
        conn,
        bus_name,
        h.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        true,
    )
    .await
    .expect("start runtime with workers");

    // 1. Trigger daemon-initiated win_lock write, then queue WIN_LOCK_TOGGLE WMI event so
    // the WMI poller hits `is_recent_daemon_win_lock` echo suppression.
    use ucc_hardware::uwcc::wmi_events::wmi_code;
    h.backend.handle_wmi_hotkey_action(
        "fn_f4",
        "toggle_win_lock",
        UwccWmiEvent {
            timestamp_ns: 1,
            code: wmi_code::FN_F4_HOTKEY,
            payload: 0,
        },
        None,
    );
    assert!(
        h.backend.is_recent_daemon_win_lock(5_000),
        "daemon-initiated win_lock hotkey action must record recent win_lock timestamp"
    );
    h.platform.inner.push_wmi_event(UwccWmiEvent {
        timestamp_ns: 2,
        code: wmi_code::WIN_LOCK_TOGGLE,
        payload: 0,
    });

    // 2. Power-source switching (AC -> Battery -> AC) with rapid power-wake notifications so
    // `uccd-worker-pow` exercises both wake and coalesced `*guard != last_seq` paths.
    let ac_online = tmp.path().join("sys/class/power_supply/AC/online");
    let initial_power_state = h.backend.get_power_state();
    h.sysfs.set_file(&ac_online, "0");
    h.backend.invalidate_power_supply_cache();
    h.backend.notify_power_event();
    h.backend.notify_power_event();
    let bat_deadline = Instant::now() + Duration::from_secs(2);
    while h.backend.get_power_state() == initial_power_state && Instant::now() < bat_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let bat_power_state = h.backend.get_power_state();
    assert_ne!(
        bat_power_state, initial_power_state,
        "power state must transition away from {initial_power_state} when AC goes offline"
    );
    h.sysfs.set_file(&ac_online, "1");
    h.backend.invalidate_power_supply_cache();
    h.backend.notify_power_event();
    let ac_deadline = Instant::now() + Duration::from_secs(2);
    while h.backend.get_power_state() != initial_power_state && Instant::now() < ac_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.backend.get_power_state(),
        initial_power_state,
        "power state must return to {initial_power_state} when AC comes back online"
    );

    // 3. Exercise water-cooler enable / reconnect loop gracefully when no BlueZ daemon exists.
    let _ = h.backend.enable_water_cooler(true);

    // 4. Enable sensor collection and wait for `uccd-worker-tel` to complete a real
    // polling cycle and record a thermal sample, then disable to exercise 0 Hz parking.
    h.backend.set_sensor_data_collection_status(true).unwrap();
    let tel_deadline = Instant::now() + Duration::from_secs(3);
    let has_verified_temp = || {
        matches!(
            h.backend.facade().state_store().load().observed.cpu_temp_c,
            ucc_daemon_core::Observation::Verified { .. }
        )
    };
    while (h.backend.latest_fan_rpm(0).is_none() || !has_verified_temp())
        && Instant::now() < tel_deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        h.backend.latest_fan_rpm(0).is_some(),
        "fan worker must record a tachometer RPM sample"
    );
    assert!(
        has_verified_temp(),
        "telemetry worker must record a verified thermal sample while sensor collection is enabled"
    );
    h.backend.set_sensor_data_collection_status(false).unwrap();
    assert!(
        !h.backend.get_sensor_data_collection_status(),
        "sensor data collection status must reflect disabled state"
    );

    runtime.shutdown(Duration::from_secs(3)).await;
    assert!(h.backend.is_shutting_down());
}

struct Wave3MockLogin1 {
    lid_closed: AtomicBool,
    lid_closed_reads: Arc<AtomicUsize>,
    inhibit_calls: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Wave3MockLogin1 {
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
        self.lid_closed_reads.fetch_add(1, Ordering::SeqCst);
        self.lid_closed.load(Ordering::SeqCst)
    }
}

struct Wave3MockUPower;

#[zbus::interface(name = "org.freedesktop.UPower")]
impl Wave3MockUPower {
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn orchestrator_login1_owner_restart_malformed_upower_and_suspend_resume() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), None, LidPolicyConfig::default());

    let holder1_lid_reads = Arc::new(AtomicUsize::new(0));
    let holder1_inhibit_calls = Arc::new(AtomicUsize::new(0));
    let holder1 = daemon.connect().await;
    holder1
        .object_server()
        .at(
            "/org/freedesktop/login1",
            Wave3MockLogin1 {
                lid_closed: AtomicBool::new(false),
                lid_closed_reads: holder1_lid_reads.clone(),
                inhibit_calls: holder1_inhibit_calls.clone(),
            },
        )
        .await
        .unwrap();
    holder1
        .request_name("org.freedesktop.login1")
        .await
        .expect("acquire mock login1 on holder1");

    holder1
        .object_server()
        .at("/org/freedesktop/UPower", Wave3MockUPower)
        .await
        .unwrap();
    holder1
        .request_name("org.freedesktop.UPower")
        .await
        .expect("acquire mock UPower");

    let daemon_conn = daemon.connect().await;
    let runtime = DaemonRuntime::start_on_connection(
        daemon_conn,
        "com.uniwill.uccd.Wave3Login1",
        h.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        true,
    )
    .await
    .expect("start runtime with mock login1/UPower");

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while holder1_inhibit_calls.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < ready_deadline,
            "timed out waiting for logind monitor to acquire initial inhibitor on holder1"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 1. Emit PrepareForSleep(true) -> suspend, then PrepareForSleep(false) -> resume.
    // Completing this round-trip also guarantees that `upower_props_stream` and `login_noc_stream`
    // are subscribed and active inside the orchestrator main select! loop.
    assert!(
        h.backend.set_webcam(true),
        "webcam write should succeed before PrepareForSleep(true)"
    );
    let login_iface = holder1
        .object_server()
        .interface::<_, Wave3MockLogin1>("/org/freedesktop/login1")
        .await
        .unwrap();
    Wave3MockLogin1::prepare_for_sleep(login_iface.signal_emitter(), true)
        .await
        .unwrap();
    let susp_deadline = Instant::now() + Duration::from_secs(2);
    while h.backend.set_webcam(false) && Instant::now() < susp_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !h.backend.set_webcam(false),
        "PrepareForSleep(true) must engage P0 suspend fence and block hardware writes"
    );
    Wave3MockLogin1::prepare_for_sleep(login_iface.signal_emitter(), false)
        .await
        .unwrap();
    let resume_deadline = Instant::now() + Duration::from_secs(2);
    while !h.backend.set_webcam(true) && Instant::now() < resume_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.backend.set_webcam(true),
        "PrepareForSleep(false) must clear P0 suspend fence and re-allow hardware writes"
    );

    // 2. Emit malformed PropertiesChanged on /org/freedesktop/UPower (wrong signature)
    // so `has_invalidated_property` hits its deserialize error fallback.
    holder1
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/UPower",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &("malformed-payload-only",),
        )
        .await
        .unwrap();

    // 3. Emit valid PropertiesChanged with unrelated property to cover non-matching path.
    let changed: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    let invalidated: Vec<&str> = vec!["DaemonVersion"];
    holder1
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/UPower",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &("org.freedesktop.UPower", changed, invalidated),
        )
        .await
        .unwrap();

    // 4. Simulate systemd-logind restart: holder1 releases `org.freedesktop.login1` and
    // holder2 acquires it -> triggers `login_noc_stream` NameOwnerChanged re-seed & re-inhibit.
    holder1
        .release_name("org.freedesktop.login1")
        .await
        .expect("release mock login1 on holder1");

    let holder2_lid_reads = Arc::new(AtomicUsize::new(0));
    let holder2_inhibit_calls = Arc::new(AtomicUsize::new(0));
    let holder2 = daemon.connect().await;
    holder2
        .object_server()
        .at(
            "/org/freedesktop/login1",
            Wave3MockLogin1 {
                lid_closed: AtomicBool::new(true),
                lid_closed_reads: holder2_lid_reads.clone(),
                inhibit_calls: holder2_inhibit_calls.clone(),
            },
        )
        .await
        .unwrap();
    holder2
        .request_name("org.freedesktop.login1")
        .await
        .expect("acquire mock login1 on holder2");

    let reseed_deadline = Instant::now() + Duration::from_secs(2);
    while (holder2_lid_reads.load(Ordering::SeqCst) == 0
        || holder2_inhibit_calls.load(Ordering::SeqCst) == 0)
        && Instant::now() < reseed_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        holder2_lid_reads.load(Ordering::SeqCst) > 0,
        "logind restart must re-seed LidClosed property from the new owner"
    );
    assert!(
        holder2_inhibit_calls.load(Ordering::SeqCst) > 0,
        "logind restart must re-acquire sleep inhibitor from the new owner"
    );

    runtime.shutdown(Duration::from_secs(3)).await;
    let _ = holder2.release_name("org.freedesktop.login1").await;
    let _ = holder1.release_name("org.freedesktop.UPower").await;
}

#[test]
fn uccd_main_invalid_config_path_and_temp_dir_isolation() {
    // Verify ConfigManager rejects/recovers cleanly on an unwritable or directory config path
    // without touching host config directories.
    let tmp = tempfile::tempdir().unwrap();
    let dir_as_cfg = PathBuf::from(tmp.path()).join("config_is_a_dir");
    fs::create_dir_all(&dir_as_cfg).unwrap();
    let mgr = ConfigManager::with_custom_path(&dir_as_cfg);
    assert!(ConfigManager::load_with_recovery(&mgr.resolve_write_path()).is_err());
}
