// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 4 deterministic integration coverage tests for:
//! - `crates/uccd/src/orchestrator.rs`
//! - `crates/uccd/src/bin/ucc-sleep.rs`
//! - `crates/uccd/src/main.rs`
//!
//! All tests use `MockSysfs`, `MockPlatformBackend`, `MockLightingTransport`, `MockClock`,
//! `TempDir`, `UCC_PLATFORM_BACKEND=unsupported`, and isolated private session D-Bus
//! (`dbus-run-session`) with zero host filesystem or hardware I/O.

#![cfg(unix)]

mod common;

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Notify;
use ucc_config::ConfigManager;
use ucc_dbus::{AllowAllAuthorizer, UccdBackend, DBUS_SERVICE, DBUS_SERVICE_ALT};
use ucc_hardware::{
    default_process_runner, Clock, DeviceCapabilities, DeviceVendor, MockClock,
    MockPlatformBackend, MockSysfs, PlatformBackend, PlatformBackendKind, PlatformCapabilities,
    PlatformError, PowerDeviceController, Sysfs, TelemetryConfig, UwccWmiEvent,
};
use ucc_lighting::{
    KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport,
    MockLightingTransport, RgbColor,
};
use uccd::backend::{LiveUccdBackend, UccdDependencies};
use uccd::{DaemonRuntime, LidPolicyConfig};

/// Serialize tests that acquire shared well-known names on the test session bus
/// (`com.uniwill.uccd`, `de.uniwill.uccd`, `org.freedesktop.login1`, `org.freedesktop.UPower`).
fn dbus_name_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
}

// ---------------------------------------------------------------------------
// Configurable mock PlatformBackend, Sysfs, Clock & LightingTransport
// ---------------------------------------------------------------------------

type ReleaseGate = Arc<(Mutex<bool>, Condvar)>;

struct Wave4Platform {
    inner: MockPlatformBackend,
    override_kind: Option<PlatformBackendKind>,
    delay_set_fans_auto_ms: AtomicUsize,
    on_set_fans_auto_notify: Mutex<Option<Arc<Notify>>>,
    set_fans_auto_release: Mutex<Option<ReleaseGate>>,
    on_set_fans_auto_finished: Mutex<Option<Arc<Notify>>>,
    wmi_queue: Mutex<VecDeque<UwccWmiEvent>>,
    wmi_polled_count: AtomicUsize,
    wmi_notify_at: AtomicUsize,
    wmi_notify: Mutex<Option<Arc<Notify>>>,
    on_activate_perf_notify: Mutex<Option<Arc<Notify>>>,
}

impl Wave4Platform {
    fn new(caps: PlatformCapabilities) -> Self {
        Self {
            inner: MockPlatformBackend::new(caps),
            override_kind: None,
            delay_set_fans_auto_ms: AtomicUsize::new(0),
            on_set_fans_auto_notify: Mutex::new(None),
            set_fans_auto_release: Mutex::new(None),
            on_set_fans_auto_finished: Mutex::new(None),
            wmi_queue: Mutex::new(VecDeque::new()),
            wmi_polled_count: AtomicUsize::new(0),
            wmi_notify_at: AtomicUsize::new(0),
            wmi_notify: Mutex::new(None),
            on_activate_perf_notify: Mutex::new(None),
        }
    }

    fn with_kind(mut self, kind: PlatformBackendKind) -> Self {
        self.override_kind = Some(kind);
        self
    }

    fn push_wmi_event(&self, evt: UwccWmiEvent) {
        self.wmi_queue.lock().unwrap().push_back(evt);
    }
}

impl PlatformBackend for Wave4Platform {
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
        let res = self.inner.set_fans_auto();
        if let Some(done) = self.on_set_fans_auto_finished.lock().unwrap().clone() {
            done.notify_one();
        }
        res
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
        let res = self.inner.set_perf_profile(profile_code);
        if let Some(notify) = self.on_activate_perf_notify.lock().unwrap().take() {
            notify.notify_one();
        }
        res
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
        let mut q = self.wmi_queue.lock().unwrap();
        if let Some(ev) = q.pop_front() {
            let count = self.wmi_polled_count.fetch_add(1, Ordering::SeqCst) + 1;
            let target = self.wmi_notify_at.load(Ordering::SeqCst);
            if target > 0 && count == target {
                if let Some(n) = self.wmi_notify.lock().unwrap().clone() {
                    n.notify_one();
                }
            }
            return Ok(Some(ev));
        }
        self.inner.poll_wmi_event()
    }
}

struct Wave4Sysfs {
    inner: Arc<MockSysfs>,
    power_read_release: Mutex<Option<ReleaseGate>>,
    on_power_read_notify: Mutex<Option<Arc<Notify>>>,
    panic_on_power_read_once: AtomicBool,
    power_read_panicked: AtomicBool,
    power_read_count: AtomicUsize,
    panic_on_tel_hwmon_once: AtomicBool,
    tel_hwmon_panicked: AtomicBool,
}

impl Wave4Sysfs {
    fn new(inner: Arc<MockSysfs>) -> Self {
        Self {
            inner,
            power_read_release: Mutex::new(None),
            on_power_read_notify: Mutex::new(None),
            panic_on_power_read_once: AtomicBool::new(false),
            power_read_panicked: AtomicBool::new(false),
            power_read_count: AtomicUsize::new(0),
            panic_on_tel_hwmon_once: AtomicBool::new(false),
            tel_hwmon_panicked: AtomicBool::new(false),
        }
    }
}

impl Sysfs for Wave4Sysfs {
    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        if path.to_string_lossy().contains("hwmon")
            && std::thread::current().name() == Some("uccd-worker-tel")
            && self.panic_on_tel_hwmon_once.swap(false, Ordering::SeqCst)
        {
            self.tel_hwmon_panicked.store(true, Ordering::SeqCst);
            panic!("injected telemetry hwmon panic for wave4 coverage");
        }
        if path.to_string_lossy().contains("power_supply") {
            self.power_read_count.fetch_add(1, Ordering::SeqCst);
            if let Some(n) = self.on_power_read_notify.lock().unwrap().clone() {
                n.notify_one();
            }
            if let Some(gate) = self.power_read_release.lock().unwrap().take() {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut released = gate.0.lock().unwrap();
                while !*released {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (guard, timeout) = gate.1.wait_timeout(released, remaining).unwrap();
                    released = guard;
                    if timeout.timed_out() {
                        break;
                    }
                }
            }
            if self.panic_on_power_read_once.swap(false, Ordering::SeqCst) {
                self.power_read_panicked.store(true, Ordering::SeqCst);
                panic!("injected power_supply sysfs panic for wave4 coverage");
            }
        }
        self.inner.read(path)
    }

    fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
        self.inner.write(path, content)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
        self.inner.read_dir(path)
    }
}

struct Wave4Clock {
    inner: MockClock,
    panic_on_activate_thread: AtomicBool,
}

impl Wave4Clock {
    fn new() -> Self {
        Self {
            inner: MockClock::new(),
            panic_on_activate_thread: AtomicBool::new(false),
        }
    }
}

impl Clock for Wave4Clock {
    fn now(&self) -> Instant {
        if self.panic_on_activate_thread.load(Ordering::SeqCst)
            && std::thread::current().name() == Some("uccd-activate")
        {
            self.panic_on_activate_thread.store(false, Ordering::SeqCst);
            panic!("injected pre-activation clock panic for wave4 coverage");
        }
        self.inner.now()
    }

    fn system_time(&self) -> SystemTime {
        self.inner.system_time()
    }

    fn awake_now(&self) -> u64 {
        self.inner.awake_now()
    }

    fn boot_time_ns(&self) -> u64 {
        self.inner.boot_time_ns()
    }

    fn boot_id(&self) -> [u8; 16] {
        self.inner.boot_id()
    }
}

struct Wave4Lighting {
    inner: MockLightingTransport,
    lid_seed_delay_ms: AtomicUsize,
    on_lid_seed_notify: Mutex<Option<Arc<Notify>>>,
}

impl Wave4Lighting {
    fn new() -> Self {
        let inner = MockLightingTransport::new();
        inner.set_keyboard_caps(Some(KeyboardCapabilities {
            zones: 1,
            max_brightness: 255,
            max_red: 255,
            max_green: 255,
            max_blue: 255,
            led_ids: vec![0],
        }));
        inner.set_lightbar_caps(Some(LightbarCapabilities {
            zones: 4,
            max_brightness: 255,
        }));
        Self {
            inner,
            lid_seed_delay_ms: AtomicUsize::new(0),
            on_lid_seed_notify: Mutex::new(None),
        }
    }

    fn maybe_hook_lid_seed(&self) {
        if std::thread::current().name() == Some("uccd-lid-seed") {
            if let Some(n) = self.on_lid_seed_notify.lock().unwrap().clone() {
                n.notify_one();
            }
            let delay = self.lid_seed_delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay as u64));
            }
        }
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
        self.maybe_hook_lid_seed();
        self.inner.write_lightbar_brightness(brightness)
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        self.maybe_hook_lid_seed();
        self.inner.write_lightbar_color(rgb)
    }

    fn write_lightbar_zones(&self, zones: &[RgbColor]) -> Result<(), LightingError> {
        self.maybe_hook_lid_seed();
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
        self.maybe_hook_lid_seed();
        Ok(())
    }
}

struct TestHarness {
    backend: Arc<LiveUccdBackend>,
    platform: Arc<Wave4Platform>,
    sysfs: Arc<Wave4Sysfs>,
    clock: Arc<Wave4Clock>,
    lighting: Arc<Wave4Lighting>,
}

fn build_harness(
    dir: &Path,
    kind_override: Option<PlatformBackendKind>,
    lid_policy: LidPolicyConfig,
) -> TestHarness {
    let raw_sysfs = Arc::new(MockSysfs::new());
    raw_sysfs.set_file(
        dir.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    raw_sysfs.set_file(dir.join("sys/devices/system/cpu/present"), "0-1");
    raw_sysfs.set_file(dir.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    raw_sysfs.set_file(dir.join("sys/class/hwmon/hwmon0/temp1_input"), "54000");
    raw_sysfs.set_file(dir.join("sys/class/power_supply/AC/type"), "Mains");
    raw_sysfs.set_file(dir.join("sys/class/power_supply/AC/online"), "1");
    raw_sysfs.set_file(
        dir.join("sys/class/backlight/intel_backlight/max_brightness"),
        "1000",
    );
    raw_sysfs.set_file(
        dir.join("sys/class/backlight/intel_backlight/brightness"),
        "500",
    );
    raw_sysfs.set_file(dir.join("sys/class/backlight/intel_backlight/type"), "raw");
    let sysfs = Arc::new(Wave4Sysfs::new(raw_sysfs));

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

    let mut platform = Wave4Platform::new(caps);
    if let Some(kind) = kind_override {
        platform = platform.with_kind(kind);
    }
    platform.inner.set_fan_temp(0, 54);
    platform.inner.set_fan_temp(1, 49);
    platform.inner.set_fan_speed(0, 40);
    platform.inner.set_fan_speed(1, 35);
    platform.inner.set_tdp_limits(0, (15, 90));
    platform.inner.set_tdp_limits(1, (20, 120));
    platform.inner.set_tdp_limits(2, (25, 140));
    let platform = Arc::new(platform);

    let lighting = Arc::new(Wave4Lighting::new());
    let clock = Arc::new(Wave4Clock::new());
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "Wave4 Test Uniwill".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting.clone(),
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
    .with_clock(clock.clone());

    TestHarness {
        backend: Arc::new(backend),
        platform,
        sysfs,
        clock,
        lighting,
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
        tokio::time::sleep(Duration::from_millis(20)).await;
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
// SECTION 1: `orchestrator.rs` startup/cleanup/alias/cancel edge paths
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

#[tokio::test]
async fn orchestrator_closed_connection_alias_contention_activate_panic_and_predecessor_cancel() {
    let daemon = PrivateDbusDaemon::spawn().await;
    init_tracing();
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();

    // Case A: closed zbus::Connection triggers DBusProxy / NameOwnerChanged error paths cleanly.
    {
        let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
        let conn = daemon.connect().await;
        conn.clone()
            .close()
            .await
            .expect("close session connection");
        let res = DaemonRuntime::start_on_connection(
            conn,
            "com.uniwill.uccd.Wave4ClosedConn",
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
        )
        .await;
        assert!(res.is_err(), "closed connection must fail startup cleanly");
    }

    // Case B: holding DBUS_SERVICE_ALT with DoNotQueue causes non-PrimaryOwner alias warning.
    {
        let alias_holder = daemon.connect().await;
        let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
        let reply = alias_holder
            .request_name_with_flags(DBUS_SERVICE_ALT, flags)
            .await
            .expect("hold alias name");
        assert_eq!(reply, zbus::fdo::RequestNameReply::PrimaryOwner);

        let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
        let conn = daemon.connect().await;
        let rt = DaemonRuntime::start_on_connection(
            conn,
            DBUS_SERVICE,
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
        )
        .await
        .expect("primary service should still start when alias is already held");
        rt.shutdown(Duration::from_secs(2)).await;
        let _ = alias_holder.release_name(DBUS_SERVICE_ALT).await;
    }

    // Case C: panic in activate_hardware BEFORE was_hardware_activated is set while
    // alt_name_acquired == true releases both DBUS_SERVICE and DBUS_SERVICE_ALT.
    {
        let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
        h.clock
            .panic_on_activate_thread
            .store(true, Ordering::SeqCst);
        let conn = daemon.connect().await;
        let res = DaemonRuntime::start_on_connection(
            conn,
            DBUS_SERVICE,
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
        )
        .await;
        match res {
            Ok(_) => panic!("expected activation panic to fail startup"),
            Err(err) => {
                assert!(
                    err.to_string()
                        .contains("Daemon hardware activation failed"),
                    "unexpected error: {err}"
                );
            }
        }
        let check_conn = daemon.connect().await;
        assert!(
            !wait_for_bus_name_owned(&check_conn, DBUS_SERVICE_ALT, Duration::from_millis(80))
                .await,
            "DBUS_SERVICE_ALT must be released on pre-activation panic"
        );
    }

    // Case D: cancelling successor on DBUS_SERVICE while waiting for slow predecessor shutdown
    // exercises abort_startup(release_name=true, hw_cleanup_needed=false) releasing DBUS_SERVICE_ALT.
    {
        let h1 = build_harness(tmp.path(), None, LidPolicyConfig::default());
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

        let fans_auto_started = Arc::new(Notify::new());
        let fans_auto_finished = Arc::new(Notify::new());
        let fans_auto_release = Arc::new((Mutex::new(false), Condvar::new()));
        *h1.platform.on_set_fans_auto_notify.lock().unwrap() = Some(fans_auto_started.clone());
        *h1.platform.on_set_fans_auto_finished.lock().unwrap() = Some(fans_auto_finished.clone());
        *h1.platform.set_fans_auto_release.lock().unwrap() = Some(fans_auto_release.clone());

        // Short shutdown budget so predecessor leaves an in-flight handoff entry on DBUS_SERVICE
        // while `set_fans_auto` remains deterministically parked on `fans_auto_release`.
        rt1.shutdown(Duration::from_millis(120)).await;
        tokio::time::timeout(Duration::from_secs(2), fans_auto_started.notified())
            .await
            .expect("predecessor set_fans_auto must have started");

        let h2 = build_harness(tmp.path(), None, LidPolicyConfig::default());
        let conn2 = daemon.connect().await;
        let cancel_notify = Arc::new(Notify::new());
        let cancel_wait = cancel_notify.clone();

        let check_conn = daemon.connect().await;
        let canceller = tokio::spawn(async move {
            let owned =
                wait_for_bus_name_owned(&check_conn, DBUS_SERVICE_ALT, Duration::from_secs(2))
                    .await;
            assert!(
                owned,
                "successor must acquire DBUS_SERVICE_ALT before cancellation"
            );
            cancel_notify.notify_one();
        });

        let res = DaemonRuntime::start_on_connection_cancellable(
            conn2,
            DBUS_SERVICE,
            h2.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            false,
            async move {
                cancel_wait.notified().await;
            },
        )
        .await
        .expect("cancelled startup should return Ok(None)");
        assert!(res.is_none(), "expected Ok(None) on cancellation");
        canceller.await.expect("canceller task panicked");

        let verify_conn = daemon.connect().await;
        assert!(
            !wait_for_bus_name_owned(&verify_conn, DBUS_SERVICE_ALT, Duration::from_millis(100))
                .await,
            "DBUS_SERVICE_ALT must be released after cancelled successor startup"
        );

        // Release predecessor cleanup barrier and wait deterministically for completion.
        {
            let (lock, cvar) = &*fans_auto_release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        tokio::time::timeout(Duration::from_secs(2), fans_auto_finished.notified())
            .await
            .expect("predecessor set_fans_auto did not finish after barrier release");
    }
}

// ===========================================================================
// SECTION 2: `orchestrator.rs` UWCC uinput cancel & WMI `more_pending` shutdown
// ===========================================================================

#[tokio::test]
async fn orchestrator_uwcc_uinput_cancel_and_wmi_more_pending_shutdown() {
    let daemon = PrivateDbusDaemon::spawn().await;
    init_tracing();
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();

    // Case A: notify shutdown_fut synchronously inside `set_perf_profile()` during
    // `activate_hardware()` on a UWCC backend so cancellation deterministically aborts
    // startup (either in the activation select or the biased uinput select) with Ok(None).
    {
        let h = build_harness(
            tmp.path(),
            Some(PlatformBackendKind::Uwcc),
            LidPolicyConfig::default(),
        );
        let cancel_notify = Arc::new(Notify::new());
        *h.platform.on_activate_perf_notify.lock().unwrap() = Some(cancel_notify.clone());
        let cancel_wait = cancel_notify.clone();
        let conn = daemon.connect().await;
        let res = DaemonRuntime::start_on_connection_cancellable(
            conn,
            "com.uniwill.uccd.Wave4UwccCancel",
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            true,
            async move {
                cancel_wait.notified().await;
            },
        )
        .await
        .expect("cancellable uwcc start should succeed with Ok(None)");
        assert!(
            res.is_none(),
            "expected Ok(None) when cancellation triggers during UWCC startup"
        );
        assert!(
            h.backend.is_shutting_down(),
            "backend must be marked shutting down after cancelled UWCC startup"
        );
    }

    // Case B: push 18 WMI events so `uccd-worker-wmi` drains 16 (`more_pending = true`),
    // then immediately shut down to hit the `more_pending` early-exit shutdown check.
    {
        let h = build_harness(
            tmp.path(),
            Some(PlatformBackendKind::Uwcc),
            LidPolicyConfig::default(),
        );
        let wmi_16_notify = Arc::new(Notify::new());
        *h.platform.wmi_notify.lock().unwrap() = Some(wmi_16_notify.clone());
        h.platform.wmi_notify_at.store(16, Ordering::SeqCst);
        for i in 0..18u32 {
            // Use ignored OSD code 0x00A4 so events drain fast without triggering hardware writes.
            h.platform.push_wmi_event(UwccWmiEvent {
                timestamp_ns: u64::from(i) + 1,
                code: 0x00A4,
                payload: 0,
            });
        }
        let conn = daemon.connect().await;
        let rt = DaemonRuntime::start_on_connection(
            conn,
            "com.uniwill.uccd.Wave4WmiMorePending",
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            true,
        )
        .await
        .expect("start uwcc runtime");

        tokio::time::timeout(Duration::from_secs(2), wmi_16_notify.notified())
            .await
            .expect("timed out waiting for 16 WMI events to be polled");
        rt.shutdown(Duration::from_secs(2)).await;
        assert!(
            h.platform.wmi_polled_count.load(Ordering::SeqCst) >= 16,
            "expected at least 16 WMI events to be polled"
        );
    }
}

// ===========================================================================
// SECTION 3: `orchestrator.rs` worker panic isolation, power coalescing & stop
// ===========================================================================

#[tokio::test]
async fn orchestrator_worker_panic_isolation_power_coalescing_and_disconnect_stop() {
    let daemon = PrivateDbusDaemon::spawn().await;
    init_tracing();
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
    let conn = daemon.connect().await;

    let rt = DaemonRuntime::start_on_connection(
        conn,
        "com.uniwill.uccd.Wave4Workers",
        h.backend.clone(),
        Arc::new(AllowAllAuthorizer),
        true,
    )
    .await
    .expect("start worker runtime");

    // 1. Telemetry worker panic isolation (`catch_unwind` error branch): enable sensor data
    // collection, arm single-shot panic on hwmon read in `uccd-worker-tel`, and wait for 800ms tick.
    h.sysfs
        .panic_on_tel_hwmon_once
        .store(true, Ordering::SeqCst);
    h.backend.set_sensor_data_collection_status(true).unwrap();
    let deadline3 = Instant::now() + Duration::from_secs(3);
    while !h.sysfs.tel_hwmon_panicked.load(Ordering::SeqCst) && Instant::now() < deadline3 {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        h.sysfs.tel_hwmon_panicked.load(Ordering::SeqCst),
        "telemetry worker should have hit injected panic and caught it"
    );
    h.backend.set_sensor_data_collection_status(false).unwrap();

    // 2. Power worker coalescing (`*guard != last_seq` branch): hold power_supply read on a
    // deterministic release gate so extra notify_power_event() calls arrive mid-reconcile.
    let pow_read_notify = Arc::new(Notify::new());
    let pow_read_release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    *h.sysfs.on_power_read_notify.lock().unwrap() = Some(pow_read_notify.clone());
    *h.sysfs.power_read_release.lock().unwrap() = Some(Arc::clone(&pow_read_release));
    h.backend.notify_power_event();
    tokio::time::timeout(Duration::from_secs(2), pow_read_notify.notified())
        .await
        .expect("timed out waiting for power read notification");
    // Queue two more power events while the worker is deterministically held inside the read.
    let reads_during_coalesce = h.sysfs.power_read_count.load(Ordering::SeqCst);
    h.backend.notify_power_event();
    h.backend.notify_power_event();
    *h.sysfs.on_power_read_notify.lock().unwrap() = None;
    {
        let mut released = pow_read_release.0.lock().unwrap();
        *released = true;
        pow_read_release.1.notify_all();
    }
    let coal_deadline = Instant::now() + Duration::from_secs(2);
    while h.sysfs.power_read_count.load(Ordering::SeqCst) <= reads_during_coalesce
        && Instant::now() < coal_deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.sysfs.power_read_count.load(Ordering::SeqCst) > reads_during_coalesce,
        "power worker must perform a follow-up read for coalesced power events"
    );

    // 3. Power worker panic isolation (`catch_unwind` error branch): inject single-shot panic
    // in sysfs power_supply read and verify the worker survives and handles a subsequent event.
    h.sysfs
        .panic_on_power_read_once
        .store(true, Ordering::SeqCst);
    h.backend.notify_power_event();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !h.sysfs.power_read_panicked.load(Ordering::SeqCst) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.sysfs.power_read_panicked.load(Ordering::SeqCst),
        "power worker should have hit injected panic"
    );
    let reads_before = h.sysfs.power_read_count.load(Ordering::SeqCst);
    h.backend.notify_power_event();
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while h.sysfs.power_read_count.load(Ordering::SeqCst) <= reads_before
        && Instant::now() < deadline2
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.sysfs.power_read_count.load(Ordering::SeqCst) > reads_before,
        "power worker must remain alive after catching a panic"
    );

    // 4. Trigger disconnect reconcile right as shutdown begins to exercise stop check.
    h.backend.notify_disconnect_reconcile();
    rt.shutdown(Duration::from_secs(3)).await;
    assert!(h.backend.is_shutting_down());
}

// ===========================================================================
// SECTION 4: `orchestrator.rs` login1 PrepareForSleep timeout & lid-seed cancel
// ===========================================================================

struct Wave4MockLogin1 {
    lid_closed: AtomicBool,
    inhibit_calls: Arc<AtomicUsize>,
    inhibit_rx: Arc<Mutex<Option<std::fs::File>>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Wave4MockLogin1 {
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
        let (r, w) = nix::unistd::pipe().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        *self.inhibit_rx.lock().unwrap() = Some(std::fs::File::from(r));
        Ok(zbus::zvariant::OwnedFd::from(w))
    }

    #[zbus(property)]
    fn lid_closed(&self) -> bool {
        self.lid_closed.load(Ordering::SeqCst)
    }
}

async fn wait_for_counter_gt_zero(counter: &AtomicUsize, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while counter.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label} to become > 0"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn orchestrator_logind_prepare_for_sleep_timeout_and_lid_seed_cancellation() {
    let daemon = PrivateDbusDaemon::spawn().await;
    init_tracing();
    let _guard = dbus_name_lock().lock().await;
    let tmp = tempfile::tempdir().unwrap();

    // Case A: PrepareForSleep(true) hardware teardown exceeds 4s timeout -> logs timeout warning
    // while keeping P0 fence active.
    {
        let case_a_inhibit_calls = Arc::new(AtomicUsize::new(0));
        let case_a_inhibit_rx: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let login_conn = daemon.connect().await;
        login_conn
            .object_server()
            .at(
                "/org/freedesktop/login1",
                Wave4MockLogin1 {
                    lid_closed: AtomicBool::new(false),
                    inhibit_calls: case_a_inhibit_calls.clone(),
                    inhibit_rx: case_a_inhibit_rx.clone(),
                },
            )
            .await
            .expect("export mock login1");
        login_conn
            .request_name("org.freedesktop.login1")
            .await
            .expect("acquire mock login1");

        let h = build_harness(tmp.path(), None, LidPolicyConfig::default());
        let daemon_conn = daemon.connect().await;
        let rt = DaemonRuntime::start_on_connection(
            daemon_conn,
            "com.uniwill.uccd.Wave4SleepTimeout",
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            true,
        )
        .await
        .expect("start daemon");

        // Wait deterministically for logind monitor to acquire its inhibitor (after subscribing to PrepareForSleep).
        wait_for_counter_gt_zero(&case_a_inhibit_calls, "case A login1 Inhibit").await;
        assert!(
            h.backend.set_webcam(true),
            "webcam write should succeed before PrepareForSleep(true)"
        );

        struct TimeoutRestore(u64);
        impl Drop for TimeoutRestore {
            fn drop(&mut self) {
                uccd::orchestrator::set_suspend_teardown_timeout_ms_for_test(self.0);
            }
        }
        let _timeout_guard =
            TimeoutRestore(uccd::orchestrator::set_suspend_teardown_timeout_ms_for_test(120));

        let fans_auto_started = Arc::new(Notify::new());
        let fans_auto_gate: ReleaseGate = Arc::new((Mutex::new(false), Condvar::new()));
        *h.platform.on_set_fans_auto_notify.lock().unwrap() = Some(fans_auto_started.clone());
        *h.platform.set_fans_auto_release.lock().unwrap() = Some(fans_auto_gate.clone());

        let iface_ref = login_conn
            .object_server()
            .interface::<_, Wave4MockLogin1>("/org/freedesktop/login1")
            .await
            .expect("login1 iface ref");
        Wave4MockLogin1::prepare_for_sleep(iface_ref.signal_emitter(), true)
            .await
            .expect("emit PrepareForSleep(true)");

        tokio::time::timeout(Duration::from_secs(2), fans_auto_started.notified())
            .await
            .expect("timed out waiting for fans_auto_started notification");
        // Wait deterministically for the 120ms teardown timeout to drop the sleep inhibitor FD
        // while `set_fans_auto` is still held at `fans_auto_gate`.
        let rx_file = case_a_inhibit_rx
            .lock()
            .unwrap()
            .take()
            .expect("sleep inhibitor pipe rx must be present");
        let eof_bytes = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                use std::io::Read;
                let mut f = rx_file;
                let mut buf = [0u8; 8];
                f.read(&mut buf)
            }),
        )
        .await
        .expect("timed out waiting for PrepareForSleep teardown timeout to release inhibitor")
        .expect("spawn_blocking join")
        .expect("read inhibitor pipe");
        assert_eq!(
            eof_bytes, 0,
            "sleep inhibitor pipe must reach EOF once teardown timeout releases inhibitor"
        );
        assert!(
            !h.backend.set_webcam(false),
            "P0 suspend fence must remain active after PrepareForSleep(true) teardown timeout"
        );
        {
            let (lock, cvar) = &*fans_auto_gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }

        rt.shutdown(Duration::from_secs(2)).await;
        let _ = login_conn.release_name("org.freedesktop.login1").await;
    }

    // Case B: shutdown while initial `seed_lid_state_blocking` is executing hits stop cancellation.
    {
        let login_conn = daemon.connect().await;
        login_conn
            .object_server()
            .at(
                "/org/freedesktop/login1",
                Wave4MockLogin1 {
                    lid_closed: AtomicBool::new(true),
                    inhibit_calls: Arc::new(AtomicUsize::new(0)),
                    inhibit_rx: Arc::new(Mutex::new(None)),
                },
            )
            .await
            .expect("export mock login1");
        login_conn
            .request_name("org.freedesktop.login1")
            .await
            .expect("acquire mock login1");

        let dir_b = tmp.path().join("case_b");
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(
            dir_b.join("settings.json"),
            r#"{"lightbar":{"managed":true,"lid_logo":{"enabled":true,"brightness":128,"color":[255,255,255]}}}"#,
        )
        .unwrap();
        let h = build_harness(&dir_b, None, LidPolicyConfig::default());
        let lid_seed_started = Arc::new(Notify::new());
        *h.lighting.on_lid_seed_notify.lock().unwrap() = Some(lid_seed_started.clone());
        h.lighting.lid_seed_delay_ms.store(300, Ordering::SeqCst);

        let daemon_conn = daemon.connect().await;
        let rt = DaemonRuntime::start_on_connection(
            daemon_conn,
            "com.uniwill.uccd.Wave4LidSeedStartCancel",
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            true,
        )
        .await
        .expect("start daemon");

        tokio::time::timeout(Duration::from_secs(2), lid_seed_started.notified())
            .await
            .expect("timed out waiting for lid_seed_started notification");
        rt.shutdown(Duration::from_secs(2)).await;
        let _ = login_conn.release_name("org.freedesktop.login1").await;
    }

    // Case C: shutdown while `seed_lid_state_blocking` runs after login1 owner restart.
    {
        let case_c_inhibit_calls = Arc::new(AtomicUsize::new(0));
        let login_conn1 = daemon.connect().await;
        login_conn1
            .object_server()
            .at(
                "/org/freedesktop/login1",
                Wave4MockLogin1 {
                    lid_closed: AtomicBool::new(false),
                    inhibit_calls: case_c_inhibit_calls.clone(),
                    inhibit_rx: Arc::new(Mutex::new(None)),
                },
            )
            .await
            .expect("export mock login1 #1");
        login_conn1
            .request_name("org.freedesktop.login1")
            .await
            .expect("acquire mock login1 #1");

        let dir_c = tmp.path().join("case_c");
        fs::create_dir_all(&dir_c).unwrap();
        fs::write(
            dir_c.join("settings.json"),
            r#"{"lightbar":{"managed":true,"lid_logo":{"enabled":true,"brightness":128,"color":[255,255,255]}}}"#,
        )
        .unwrap();
        let h = build_harness(&dir_c, None, LidPolicyConfig::default());
        let daemon_conn = daemon.connect().await;
        let rt = DaemonRuntime::start_on_connection(
            daemon_conn,
            "com.uniwill.uccd.Wave4LidSeedRestartCancel",
            h.backend.clone(),
            Arc::new(AllowAllAuthorizer),
            true,
        )
        .await
        .expect("start daemon");

        // Wait deterministically for initial login1 startup to acquire its inhibitor, then
        // synchronize on a PrepareForSleep round-trip so the orchestrator is guaranteed to have
        // subscribed to `login_noc_stream` (NameOwnerChanged) and entered its main select! loop.
        wait_for_counter_gt_zero(&case_c_inhibit_calls, "case C initial login1 Inhibit").await;
        let iface_ref1 = login_conn1
            .object_server()
            .interface::<_, Wave4MockLogin1>("/org/freedesktop/login1")
            .await
            .expect("login1 #1 iface ref");
        Wave4MockLogin1::prepare_for_sleep(iface_ref1.signal_emitter(), true)
            .await
            .expect("emit Case C barrier PrepareForSleep(true)");
        let fence_deadline = Instant::now() + Duration::from_secs(2);
        while h.backend.set_webcam(false) && Instant::now() < fence_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !h.backend.set_webcam(false),
            "Case C barrier PrepareForSleep(true) must engage P0 suspend fence"
        );
        Wave4MockLogin1::prepare_for_sleep(iface_ref1.signal_emitter(), false)
            .await
            .expect("emit Case C barrier PrepareForSleep(false)");
        let resume_deadline = Instant::now() + Duration::from_secs(2);
        while !h.backend.set_webcam(true) && Instant::now() < resume_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            h.backend.set_webcam(true),
            "Case C barrier PrepareForSleep(false) must clear P0 suspend fence"
        );

        let lid_seed_started = Arc::new(Notify::new());
        *h.lighting.on_lid_seed_notify.lock().unwrap() = Some(lid_seed_started.clone());
        h.lighting.lid_seed_delay_ms.store(300, Ordering::SeqCst);

        // Simulate login1 restart: release on conn1, re-acquire on conn2 with LidClosed=true.
        let _ = login_conn1.release_name("org.freedesktop.login1").await;
        drop(login_conn1);

        let login_conn2 = daemon.connect().await;
        login_conn2
            .object_server()
            .at(
                "/org/freedesktop/login1",
                Wave4MockLogin1 {
                    lid_closed: AtomicBool::new(true),
                    inhibit_calls: Arc::new(AtomicUsize::new(0)),
                    inhibit_rx: Arc::new(Mutex::new(None)),
                },
            )
            .await
            .expect("export mock login1 #2");
        login_conn2
            .request_name("org.freedesktop.login1")
            .await
            .expect("acquire mock login1 #2");

        tokio::time::timeout(Duration::from_secs(2), lid_seed_started.notified())
            .await
            .expect("timed out waiting for lid_seed_started notification");
        rt.shutdown(Duration::from_secs(2)).await;
        let _ = login_conn2.release_name("org.freedesktop.login1").await;
    }
}

// ===========================================================================
// SECTION 5: `ucc-sleep` end-to-end isolated namespace matrix
// ===========================================================================

#[cfg(target_os = "linux")]
#[test]
fn ucc_sleep_end_to_end_prepare_resume_dbus_targets_and_snapshot_matrix() {
    // Gracefully skip if unprivileged user+mount namespaces or dbus-run-session are unavailable.
    let mut ns_cmd = Command::new("unshare");
    ns_cmd.args([
        "-r",
        "-m",
        "sh",
        "-c",
        "[ -e /usr/bin/systemctl ] && mount -t tmpfs tmpfs /run && ([ ! -d /sys/devices ] || mount -t tmpfs tmpfs /sys/devices) && command -v dbus-run-session >/dev/null",
    ]);
    let ns_probe = common::run_output_with_timeout(ns_cmd, Duration::from_secs(10))
        .is_ok_and(|o| o.status.success());
    if !ns_probe {
        assert!(
            !common::require_userns_tests(),
            "unprivileged user/mount namespace probe failed (required when UCC_REQUIRE_USERNS_TESTS=1 unless UCC_ALLOW_SKIP_USERNS_TESTS=1)"
        );
        eprintln!(
            "skipping ucc-sleep namespace e2e test: unprivileged user/mount namespace unavailable"
        );
        return;
    }

    let sleep_bin = env!("CARGO_BIN_EXE_ucc-sleep");
    let uccd_bin = env!("CARGO_BIN_EXE_uccd");
    let exec_parent = Path::new(sleep_bin)
        .parent()
        .expect("ucc-sleep binary parent dir");
    let tmp = tempfile::tempdir_in(exec_parent).unwrap();
    let ns_root = tmp.path().join("ns");
    let run_dir = ns_root.join("run");
    let etc_ucc_dir = ns_root.join("etc_ucc");
    let xdg_cfg_dir = ns_root.join("xdg_config");
    let uccd_rt_dir = ns_root.join("uccd_rt");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&etc_ucc_dir).unwrap();
    fs::create_dir_all(xdg_cfg_dir.join("ucc")).unwrap();
    fs::create_dir_all(&uccd_rt_dir).unwrap();

    // Write valid settings with platformBackend="unsupported" and wakeOnlyLidAndKeyboard=false
    // so load_sleep_config() exercises its full JSON parsing path cleanly.
    let settings_json = serde_json::json!({
        "platformBackend": "unsupported",
        "powerDevices": {
            "lid": {
                "wakeOnlyLidAndKeyboard": false
            }
        }
    })
    .to_string();
    fs::write(xdg_cfg_dir.join("ucc/settings.json"), &settings_json).unwrap();
    fs::write(etc_ucc_dir.join("settings.json"), &settings_json).unwrap();
    let empty_wakeup = ns_root.join("empty_acpi_wakeup");
    fs::write(&empty_wakeup, "").unwrap();

    // Fake systemctl script driven by FAKE_SYSTEMCTL_MODE.
    let fake_systemctl = tmp.path().join("fake_systemctl.sh");
    fs::write(
        &fake_systemctl,
        r#"#!/bin/sh
verb="$1"
case "$FAKE_SYSTEMCTL_MODE:$verb" in
  active:show) echo "active"; exit 0 ;;
  inactive:show) echo "inactive"; exit 0 ;;
  failed:show) echo "failed"; exit 0 ;;
  unstable:show) echo "deactivating"; exit 0 ;;
  fail_show:show) echo "systemd bus unavailable" >&2; exit 1 ;;
  fail_stop:show) echo "active"; exit 0 ;;
  fail_stop:stop) echo "stop denied" >&2; exit 1 ;;
  fail_start_inactive:start) echo "start denied" >&2; exit 1 ;;
  fail_start_inactive:show) echo "inactive"; exit 0 ;;
  *:stop) exit 0 ;;
  *:start) exit 0 ;;
  *) echo "inactive"; exit 0 ;;
esac
"#,
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Inner driver script executed inside `unshare -r -m` + `dbus-run-session`:
    // both `uccd` and `ucc-sleep` share the same userns (euid 0) and private session bus,
    // with `/usr/bin/systemctl`, `/run`, and `/etc/ucc` privately bind-mounted to TempDir.
    let driver = tmp.path().join("driver.sh");
    fs::write(
        &driver,
        r#"#!/bin/sh
set -e

# The production sleep helper always uses the system bus, ignoring UCCD_DBUS_*.
# Point both processes at the isolated bus, never the host system bus.
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
# Start live uccd in read-only preview + unsupported backend mode on the private bus.
UCC_READ_ONLY_PREVIEW=1 \
UCC_ALLOW_SESSION_BUS=1 \
UCC_PLATFORM_BACKEND=unsupported \
XDG_RUNTIME_DIR="$UCCD_RT_DIR" \
XDG_CONFIG_HOME="$XDG_CFG_DIR" \
HOME="$UCCD_RT_DIR" \
"$UCCD_BIN" --start >"$UCCD_RT_DIR/uccd.log" 2>&1 &
UCCD_PID=$!
trap 'kill -TERM "$UCCD_PID" 2>/dev/null || true; wait "$UCCD_PID" 2>/dev/null || true' EXIT

# Wait until uccd owns com.uniwill.uccd (up to 4s) by probing with ucc-sleep prepare dry check.
i=0
while [ "$i" -lt 40 ]; do
    if FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=1 UCCD_DBUS_SERVICE=com.uniwill.uccd \
        "$UCC_SLEEP_BIN" prepare 2>/dev/null; then
        break
    fi
    sleep 0.1
    i=$((i + 1))
done
if [ ! -f /run/ucc/sleep-state.json ]; then
    cat "$UCCD_RT_DIR/uccd.log" >&2 || true
    FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=1 UCCD_DBUS_SERVICE=com.uniwill.uccd "$UCC_SLEEP_BIN" prepare || true
    exit 1
fi

# 2. Production must ignore session and service overrides.
FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=yes UCCD_DBUS_SERVICE=de.uniwill.uccd \
    "$UCC_SLEEP_BIN" prepare

# 3. prepare with UCCD_DBUS_SERVICE unset + UCCD_DBUS_SESSION=true (default target list)
unset UCCD_DBUS_SERVICE
FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=true \
    "$UCC_SLEEP_BIN" prepare

# 4. prepare when daemon is inactive / failed / unstable
FAKE_SYSTEMCTL_MODE=inactive UCCD_DBUS_SESSION=on "$UCC_SLEEP_BIN" prepare
FAKE_SYSTEMCTL_MODE=failed UCCD_DBUS_SESSION=on "$UCC_SLEEP_BIN" prepare
if FAKE_SYSTEMCTL_MODE=unstable UCCD_DBUS_SESSION=1 "$UCC_SLEEP_BIN" prepare 2>/dev/null; then
    echo "expected unstable prepare to fail" >&2
    exit 1
fi

# 5. prepare when stop_daemon fails
if FAKE_SYSTEMCTL_MODE=fail_stop UCCD_DBUS_SESSION=1 UCCD_DBUS_SERVICE=com.uniwill.uccd \
    "$UCC_SLEEP_BIN" prepare 2>/dev/null; then
    echo "expected fail_stop prepare to fail" >&2
    exit 1
fi

# 6. prepare with UCCD_DBUS_SESSION=0 / false / bogus & invalid/nonexistent destinations
if FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=0 UCCD_DBUS_SERVICE=com.uniwill.uccd.Wave4Missing \
    DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nonexistent/sys.sock" \
    "$UCC_SLEEP_BIN" prepare 2>/dev/null; then
    echo "expected session=0 prepare to fail" >&2
    exit 1
fi
# Invalid service overrides cannot redirect this privileged helper. A dead
# session endpoint must not interfere while the private system bus is live.
FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=1 UCCD_DBUS_SERVICE="not a valid bus name!!!" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent/session.sock" "$UCC_SLEEP_BIN" prepare
FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=bogus UCCD_DBUS_SERVICE=com.uniwill.uccd.Wave4Missing \
    "$UCC_SLEEP_BIN" prepare
if FAKE_SYSTEMCTL_MODE=active UCCD_DBUS_SESSION=false UCCD_DBUS_SERVICE=com.uniwill.uccd.Wave4Missing \
    DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nonexistent/sys.sock" \
    "$UCC_SLEEP_BIN" prepare 2>/dev/null; then
    echo "expected session=false prepare to fail" >&2
    exit 1
fi

# 7. resume matrix:
# 7a: was_active == true, start succeeds
mkdir -p /run/ucc
chmod 0700 /run/ucc
printf '{"version":1,"wasActive":true,"manualMode":"auto","coolerEnabled":false}' > /run/ucc/sleep-state.json
chmod 0600 /run/ucc/sleep-state.json
FAKE_SYSTEMCTL_MODE=active "$UCC_SLEEP_BIN" resume

# 7b: was_active == true, start fails + inactive -> restore_if_inactive runs
if FAKE_SYSTEMCTL_MODE=fail_start_inactive "$UCC_SLEEP_BIN" resume 2>/dev/null; then
    echo "expected fail_start_inactive resume to fail" >&2
    exit 1
fi

# 7c: was_active == false -> clears snapshot + restore_if_inactive
printf '{"version":1,"wasActive":false,"manualMode":"auto","coolerEnabled":false}' > /run/ucc/sleep-state.json
chmod 0600 /run/ucc/sleep-state.json
FAKE_SYSTEMCTL_MODE=inactive "$UCC_SLEEP_BIN" resume
test ! -f /run/ucc/sleep-state.json

# 7d: corrupted JSON snapshot -> clears snapshot, calls restore_if_inactive, exits non-zero
printf '{corrupted-json' > /run/ucc/sleep-state.json
chmod 0600 /run/ucc/sleep-state.json
if FAKE_SYSTEMCTL_MODE=inactive "$UCC_SLEEP_BIN" resume 2>/dev/null; then
    echo "expected corrupted snapshot resume to fail" >&2
    exit 1
fi
test ! -f /run/ucc/sleep-state.json

# 7e: Ok(None) with inactive daemon -> restore_if_inactive runs, exits 0
FAKE_SYSTEMCTL_MODE=inactive "$UCC_SLEEP_BIN" resume
"#,
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let wrapper = r#"
set -e
mount --bind "$FAKE_SYSTEMCTL" /usr/bin/systemctl
if [ -e /bin/systemctl ] && [ ! -L /bin/systemctl ]; then
    mount --bind "$FAKE_SYSTEMCTL" /bin/systemctl
fi
mount --bind "$FAKE_RUN_DIR" /run
if [ -d /sys/devices ]; then
    mount -t tmpfs tmpfs /sys/devices
fi
if [ -d /etc/ucc ]; then
    mount --bind "$FAKE_ETC_UCC" /etc/ucc
fi
if [ -f /proc/acpi/wakeup ]; then
    mount --bind "$EMPTY_ACPI_WAKEUP" /proc/acpi/wakeup
fi
exec dbus-run-session -- "$DRIVER_SCRIPT"
"#;

    let mut cmd = Command::new("unshare");
    cmd.args(["-r", "-m", "sh", "-c", wrapper])
        .env_remove("UCC_READ_ONLY_PREVIEW")
        .env("FAKE_SYSTEMCTL", &fake_systemctl)
        .env("FAKE_RUN_DIR", &run_dir)
        .env("FAKE_ETC_UCC", &etc_ucc_dir)
        .env("EMPTY_ACPI_WAKEUP", &empty_wakeup)
        .env("XDG_CFG_DIR", &xdg_cfg_dir)
        .env("XDG_CONFIG_HOME", &xdg_cfg_dir)
        .env("UCCD_RT_DIR", &uccd_rt_dir)
        .env("HOME", &uccd_rt_dir)
        .env("XDG_DATA_HOME", &uccd_rt_dir)
        .env("UCC_SLEEP_BIN", sleep_bin)
        .env("UCCD_BIN", uccd_bin)
        .env("DRIVER_SCRIPT", &driver)
        .env("UCC_PLATFORM_BACKEND", "unsupported");
    let out = common::run_output_with_timeout(cmd, Duration::from_secs(30))
        .expect("run ucc-sleep isolated namespace matrix");

    assert!(
        out.status.success(),
        "isolated ucc-sleep matrix failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ===========================================================================
// SECTION 6: `main.rs` session-bus name contention & clean SIGTERM shutdown
// ===========================================================================

async fn uccd_dbus_command_isolated_run(bin: &str, bus_addr: &str) -> Option<Command> {
    use nix::unistd::{access, geteuid, AccessFlags};
    static UNSHARE_OK: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
    let run_writable =
        access("/run/ucc", AccessFlags::W_OK).is_ok() || access("/run", AccessFlags::W_OK).is_ok();
    if !run_writable {
        return Some(Command::new(bin));
    }
    let bus_under_run = bus_addr.contains("=/run/");
    let can_unshare_ro_run = !bus_under_run
        && geteuid().is_root()
        && *UNSHARE_OK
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
            .await;
    if can_unshare_ro_run {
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

#[tokio::test]
async fn uccd_main_session_bus_name_contention_and_clean_sigterm() {
    let _guard = dbus_name_lock().lock().await;
    let daemon = PrivateDbusDaemon::spawn().await;
    let bin = env!("CARGO_BIN_EXE_uccd");
    let Some(mut cmd1) = uccd_dbus_command_isolated_run(bin, &daemon.address).await else {
        assert!(
            !common::require_run_isolation(),
            "/run is writable and unshare -r -m isolation is unavailable under CI/GITHUB_ACTIONS or UCC_REQUIRE_NON_ROOT_TESTS"
        );
        eprintln!(
            "skipping uccd_main_session_bus_name_contention_and_clean_sigterm: /run is writable without unshare isolation"
        );
        return;
    };
    let mut cmd2 = uccd_dbus_command_isolated_run(bin, &daemon.address)
        .await
        .expect("isolated /run command for second uccd instance");
    let tmp1 = tempfile::tempdir().unwrap();
    let tmp2 = tempfile::tempdir().unwrap();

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

    let mut child1 = ChildGuard::new(
        cmd1.arg("--start")
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .env("UCC_ALLOW_SESSION_BUS", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", &daemon.address)
            .env("UCC_PLATFORM_BACKEND", "unsupported")
            .env(
                "DBUS_SYSTEM_BUS_ADDRESS",
                "unix:path=/nonexistent/uccd_wave4_contention.sock",
            )
            .env("XDG_RUNTIME_DIR", tmp1.path())
            .env("XDG_CONFIG_HOME", tmp1.path())
            .env("HOME", tmp1.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn first uccd instance"),
    );

    let conn = daemon.connect().await;
    assert!(
        wait_for_bus_name_owned(&conn, DBUS_SERVICE, Duration::from_secs(5)).await,
        "first uccd instance did not acquire DBUS_SERVICE"
    );

    // Second instance with its own runtime dir must fail cleanly due to exclusive bus ownership.
    cmd2.arg("--start")
        .env("UCC_READ_ONLY_PREVIEW", "1")
        .env("UCC_ALLOW_SESSION_BUS", "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &daemon.address)
        .env("UCC_PLATFORM_BACKEND", "unsupported")
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            "unix:path=/nonexistent/uccd_wave4_contention.sock",
        )
        .env("XDG_RUNTIME_DIR", tmp2.path())
        .env("XDG_CONFIG_HOME", tmp2.path())
        .env("HOME", tmp2.path());
    let out2 = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::task::spawn_blocking(move || {
            common::run_output_with_timeout(cmd2, Duration::from_secs(14))
        }),
    )
    .await
    .expect("second uccd instance timed out")
    .expect("join second uccd instance")
    .expect("spawn second uccd instance");
    assert!(
        !out2.status.success(),
        "second uccd instance should fail when DBUS_SERVICE is already owned"
    );
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr2.contains("already owned") || stderr2.contains(DBUS_SERVICE),
        "second uccd instance should fail due to D-Bus name contention, not PID lock; stderr={stderr2}"
    );
    assert!(
        !stderr2.contains("Daemon is already running with PID"),
        "second uccd instance unexpectedly hit PID lock instead of D-Bus contention; stderr={stderr2}"
    );

    // Cleanly stop first instance via SIGTERM.
    let _ = tokio::process::Command::new("kill")
        .args(["-TERM", &child1.as_mut().id().to_string()])
        .status()
        .await;
    let code = wait_child_with_timeout(child1.as_mut(), Duration::from_secs(5)).await;
    assert_eq!(
        code,
        Some(0),
        "first uccd instance should exit 0 on SIGTERM"
    );
}
