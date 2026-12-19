// SPDX-License-Identifier: GPL-3.0-or-later

//! Dedicated 7-case private-bus fault matrix for `uccd` (`M8.7`):
//! 1. Daemon restart & settings/bus re-ownership handoff
//! 2. Corrupt primary config recovery from backup
//! 3. Unavailable/unsupported hardware passive mode (zero writes)
//! 4. D-Bus client disconnect eviction & client reconnection
//! 5. Slow Polkit/authorizer non-starvation across concurrent callers
//! 6. Charging lane queue overload vs isolated Lighting lane (`DEEP-02`)
//! 7. Sleep state handoff + shutdown deadline preemption (`DEEP-01`)

#[cfg(unix)]
mod common;

use serde_json::{json, Value};
#[cfg(unix)]
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::pin::Pin;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Condvar, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};
use ucc_config::{create_default_settings, ConfigManager};
use ucc_dbus::UccdBackend;
#[cfg(unix)]
use ucc_dbus::{AllowAllAuthorizer, AuthAction, Authorizer, UccdProxy, DBUS_PATH};
use ucc_hardware::{
    default_process_runner, DeviceCapabilities, DeviceVendor, MockPlatformBackend, MockSysfs,
    PlatformBackendKind, PlatformCapabilities, PowerDeviceController, Sysfs, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
#[cfg(unix)]
use uccd::{DaemonRuntime, SleepState, SleepStateStore};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

#[cfg(unix)]
static BUS_SEQ: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
fn next_bus_name(tag: &str) -> String {
    format!(
        "com.uniwill.uccd.FaultMatrix.{tag}.p{}.n{}",
        std::process::id(),
        BUS_SEQ.fetch_add(1, Ordering::SeqCst)
    )
}

fn build_backend_with_sysfs(
    root: &Path,
    vendor: DeviceVendor,
    sysfs: Arc<dyn Sysfs>,
) -> (Arc<LiveUccdBackend>, Arc<MockPlatformBackend>) {
    let caps = PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor,
            number_of_fans: if vendor == DeviceVendor::Unsupported {
                0
            } else {
                2
            },
            fans_min_speed: 20,
            fans_off_available: true,
            fan_control: vendor != DeviceVendor::Unsupported,
            water_cooler_supported: false,
            ctgp_supported: false,
            hwp_dynamic_boost_supported: false,
            tdp_control: vendor != DeviceVendor::Unsupported,
            ..Default::default()
        },
        tdp_channels: if vendor == DeviceVendor::Unsupported {
            0
        } else {
            2
        },
        perf_profiles_available: 3,
    };
    let platform = Arc::new(MockPlatformBackend::new(caps));
    platform.set_fan_temp(0, 50);
    platform.set_fan_speed(0, 40);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 110));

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
        zones: 2,
        max_brightness: 255,
    }));

    let card = root.join("sys/class/drm/card0");
    let backend = Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "Fault Matrix Test Laptop".into(),
        platform: platform.clone(),
        sysfs,
        lighting_transport: lighting,
        config_manager: ConfigManager::with_custom_path(root.join("settings.json")),
        sys_root: root.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: root.to_path_buf(),
            intel_card_path: Some(card),
            nvml: None,
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            root.join("sys"),
            root.join("proc"),
            default_process_runner(),
            root.join("bin"),
        ),
        lid_policy: LidPolicyConfig::default(),
    }));
    (backend, platform)
}

fn seed_basic_sysfs(root: &Path) -> Arc<MockSysfs> {
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        root.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "2800000",
    );
    sysfs.set_file(root.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(root.join("sys/class/power_supply/AC/online"), "1");
    let bat = root.join("sys/class/power_supply/BAT0");
    sysfs.set_file(bat.join("type"), "Battery");
    sysfs.set_file(bat.join("charge_control_start_threshold"), "40");
    sysfs.set_file(bat.join("charge_control_end_threshold"), "80");
    sysfs
}

#[cfg(unix)]
#[tokio::test]
async fn m8_7_case_1_restart_reacquires_bus_and_reloads_persisted_state() {
    let root = tempfile::tempdir().unwrap();
    let sysfs = seed_basic_sysfs(root.path());
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let bus_name = next_bus_name("restart");
    let conn = daemon.connect().await;

    let (b1, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, sysfs.clone());
    let rt1 = DaemonRuntime::start_on_connection(
        conn.clone(),
        bus_name.clone(),
        b1,
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .unwrap();
    let p1 = UccdProxy::builder(&conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    assert!(p1.set_charge_end_threshold(85).await.unwrap());
    rt1.shutdown(Duration::from_secs(1)).await;

    let (b2, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, sysfs);
    let rt2 = DaemonRuntime::start_on_connection(
        conn.clone(),
        bus_name.clone(),
        b2,
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .unwrap();
    let p2 = UccdProxy::builder(&conn)
        .destination(bus_name)
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let settings: Value = serde_json::from_str(&p2.get_settings_json().await.unwrap()).unwrap();
    assert_eq!(settings["chargeEndThreshold"], json!(85));
    rt2.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn m8_7_case_2_corrupt_config_recovers_from_backup() {
    let root = tempfile::tempdir().unwrap();
    let sysfs = seed_basic_sysfs(root.path());

    // Save twice so primary has 88 and .bak holds 77.
    let cfg = ConfigManager::with_custom_path(root.path().join("settings.json"));
    let mut s = create_default_settings();
    s.charge_end_threshold = Some(77);
    cfg.save(&s).unwrap();
    s.charge_end_threshold = Some(88);
    cfg.save(&s).unwrap();

    // Corrupt primary settings.json; .bak still holds 77.
    std::fs::write(root.path().join("settings.json"), "{ invalid json !!!").unwrap();

    let (backend, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, sysfs);
    let loaded: Value = serde_json::from_str(&backend.get_settings_json()).unwrap();
    assert_eq!(loaded["chargeEndThreshold"], json!(77));
}

#[cfg(unix)]
#[tokio::test]
async fn m8_7_case_3_unavailable_device_runs_passive_with_zero_writes() {
    let root = tempfile::tempdir().unwrap();
    let sysfs = seed_basic_sysfs(root.path());
    let (backend, platform) =
        build_backend_with_sysfs(root.path(), DeviceVendor::Unsupported, sysfs.clone());
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let conn = daemon.connect().await;
    let bus_name = next_bus_name("unsupported");
    let runtime = DaemonRuntime::start_on_connection(
        conn.clone(),
        bus_name.clone(),
        backend,
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .unwrap();

    let proxy = UccdProxy::builder(&conn)
        .destination(bus_name)
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    assert!(!proxy.is_device_supported().await.unwrap());
    assert!(proxy.odm_profiles_available().await.unwrap().is_empty());
    assert_eq!(proxy.odm_power_limits_json().await.unwrap(), "[]");
    assert!(!proxy.set_webcam(true).await.unwrap());
    assert!(!proxy.set_temp_profile("missing-profile").await.unwrap());
    assert!(platform.journal().is_empty());
    assert!(sysfs.journal().is_empty());
    assert_eq!(
        sysfs
            .get_file(
                root.path()
                    .join("sys/class/power_supply/BAT0/charge_control_end_threshold")
            )
            .as_deref(),
        Some("80")
    );
    runtime.shutdown(Duration::from_secs(1)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn m8_7_case_4_dbus_client_disconnect_evicts_power_request_and_allows_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let sysfs = seed_basic_sysfs(root.path());
    let (backend, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, sysfs);
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let bus_name = next_bus_name("client_drop");
    let host_conn = daemon.connect().await;
    let runtime = DaemonRuntime::start_on_connection(
        host_conn,
        bus_name.clone(),
        backend,
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .unwrap();

    let ephemeral_conn = daemon.connect().await;
    let eph_proxy = UccdProxy::builder(&ephemeral_conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    assert!(eph_proxy
        .register_power_request("transient-game", "fault test", "ac")
        .await
        .unwrap());
    let registered_policy: Value =
        serde_json::from_str(&eph_proxy.get_power_policy_json().await.unwrap()).unwrap();
    assert!(registered_policy["registered_apps"]
        .as_array()
        .is_some_and(|a| a.len() == 1
            && a[0]["force_mode"] == "ac"
            && a[0]["name"] == "redacted"
            && a[0]["owner"] == "redacted"));
    drop(eph_proxy);
    drop(ephemeral_conn);

    // Reconnect from a fresh client and verify the disconnected client's request is evicted.
    let fresh_conn = daemon.connect().await;
    let fresh_proxy = UccdProxy::builder(&fresh_conn)
        .destination(bus_name)
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut evicted = false;
    while Instant::now() < deadline {
        let policy: Value =
            serde_json::from_str(&fresh_proxy.get_power_policy_json().await.unwrap()).unwrap();
        if policy["registered_apps"]
            .as_array()
            .is_some_and(|a| a.is_empty())
        {
            evicted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(evicted, "disconnected client power request was not evicted");
    runtime.shutdown(Duration::from_secs(1)).await;
}

#[cfg(unix)]
struct SlowControlAuthorizer {
    delayed: Arc<AtomicBool>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(unix)]
impl Authorizer for SlowControlAuthorizer {
    fn check_auth<'a>(
        &'a self,
        _conn: &'a zbus::Connection,
        _sender: Option<&'a str>,
        action: AuthAction,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        let delayed = Arc::clone(&self.delayed);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if matches!(action, AuthAction::Control | AuthAction::ManageHardware) {
                let notified = release.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                delayed.store(true, Ordering::SeqCst);
                // Hold until explicitly released by the test (with a generous safety timeout)
                // so concurrent read completion ordering is proven deterministically without CI jitter.
                tokio::time::timeout(Duration::from_secs(5), notified)
                    .await
                    .expect("SlowControlAuthorizer release barrier timed out");
            }
            true
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn m8_7_case_5_slow_authorization_does_not_block_concurrent_read_rpcs() {
    let root = tempfile::tempdir().unwrap();
    let sysfs = seed_basic_sysfs(root.path());
    let (backend, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, sysfs);
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let conn = daemon.connect().await;
    let bus_name = next_bus_name("slow_auth");
    let delayed = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let runtime = DaemonRuntime::start_on_connection(
        conn.clone(),
        bus_name.clone(),
        backend,
        Arc::new(SlowControlAuthorizer {
            delayed: Arc::clone(&delayed),
            release: Arc::clone(&release),
        }),
        false,
    )
    .await
    .unwrap();

    let ctrl_proxy = UccdProxy::builder(&conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let read_proxy = UccdProxy::builder(&conn)
        .destination(bus_name)
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    let slow_task = tokio::spawn(async move { ctrl_proxy.set_charge_end_threshold(75).await });
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !delayed.load(Ordering::SeqCst) && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        delayed.load(Ordering::SeqCst),
        "slow auth branch must have entered before measuring concurrent read latency"
    );
    let t0 = Instant::now();
    let device_name = tokio::time::timeout(Duration::from_secs(2), read_proxy.get_device_name())
        .await
        .expect("read RPC timed out while slow control auth was held")
        .unwrap();
    assert!(!device_name.is_empty());
    assert!(
        !slow_task.is_finished(),
        "read RPC must complete while slow control auth is still blocked"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "read RPC blocked behind slow control auth ({:?})",
        t0.elapsed()
    );
    release.notify_waiters();
    assert!(slow_task.await.unwrap().unwrap());
    assert!(
        delayed.load(Ordering::SeqCst),
        "slow auth branch must have executed"
    );
    runtime.shutdown(Duration::from_secs(1)).await;
}

#[cfg(unix)]
struct BlockingChargeSysfs {
    inner: Arc<MockSysfs>,
    armed: Arc<AtomicBool>,
    entered: Arc<Mutex<usize>>,
    signal: Arc<(Mutex<bool>, Condvar)>,
}

#[cfg(unix)]
impl Sysfs for BlockingChargeSysfs {
    fn read(&self, path: &Path) -> Result<String, std::io::Error> {
        if self.armed.load(Ordering::SeqCst) && path.ends_with("charge_control_start_threshold") {
            {
                let mut g = self.entered.lock().unwrap();
                *g += 1;
                self.signal.1.notify_all();
            }
            let mut open = self.signal.0.lock().unwrap();
            while !*open {
                let (g, timeout) = self
                    .signal
                    .1
                    .wait_timeout(open, Duration::from_secs(4))
                    .unwrap();
                open = g;
                if timeout.timed_out() {
                    break;
                }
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

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m8_7_case_6_queue_overload_rejects_excess_without_starving_independent_lanes() {
    let root = tempfile::tempdir().unwrap();
    let raw_sysfs = seed_basic_sysfs(root.path());
    let armed = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(Mutex::new(0_usize));
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let blocking: Arc<dyn Sysfs> = Arc::new(BlockingChargeSysfs {
        inner: Arc::clone(&raw_sysfs),
        armed: Arc::clone(&armed),
        entered: Arc::clone(&entered),
        signal: Arc::clone(&signal),
    });
    let (backend, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, blocking);
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let conn = daemon.connect().await;
    let bus_name = next_bus_name("overload");
    let runtime = DaemonRuntime::start_on_connection(
        conn.clone(),
        bus_name.clone(),
        backend,
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .unwrap();
    armed.store(true, Ordering::SeqCst);

    let mut sat = Vec::new();
    for _ in 0..4 {
        let p = UccdProxy::builder(&conn)
            .destination(bus_name.clone())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        sat.push(tokio::spawn(
            async move { p.set_charge_end_threshold(83).await },
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while *entered.lock().unwrap() < 4 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*entered.lock().unwrap(), 4);

    let light_proxy = UccdProxy::builder(&conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let t0 = Instant::now();
    let light_ok = tokio::time::timeout(
        Duration::from_secs(2),
        light_proxy
            .set_lightbar_settings_json(&json!({ "managed": false, "mode": "solid" }).to_string()),
    )
    .await
    .expect("independent lightbar RPC timed out while charging lane was saturated")
    .unwrap();
    assert!(light_ok);
    assert!(
        sat.iter().all(|h| !h.is_finished()),
        "independent lightbar lane must complete while saturated charging lane is still blocked"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "independent lightbar lane stalled under charging overload ({:?})",
        t0.elapsed()
    );

    let overflow_proxy = UccdProxy::builder(&conn)
        .destination(bus_name)
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    assert!(!overflow_proxy.set_charge_end_threshold(92).await.unwrap());

    *signal.0.lock().unwrap() = true;
    signal.1.notify_all();
    for h in sat {
        let _ = h.await.unwrap();
    }
    runtime.shutdown(Duration::from_secs(1)).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m8_7_case_7_sleep_handoff_and_shutdown_deadline_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let raw_sysfs = seed_basic_sysfs(root.path());
    let armed = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(Mutex::new(0_usize));
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let sysfs: Arc<dyn Sysfs> = Arc::new(BlockingChargeSysfs {
        inner: Arc::clone(&raw_sysfs),
        armed: Arc::clone(&armed),
        entered: Arc::clone(&entered),
        signal: Arc::clone(&signal),
    });
    #[cfg(unix)]
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let sleep_path = root.path().join("sleep-state.json");
    #[cfg(unix)]
    let uid = nix::unistd::geteuid().as_raw();
    #[cfg(not(unix))]
    let uid = 0;
    let store = SleepStateStore::new(&sleep_path, uid);
    store
        .save(&SleepState {
            was_active: true,
            manual_mode: "ac".to_string(),
            cooler_enabled: false,
        })
        .unwrap();

    let (backend, _) = build_backend_with_sysfs(root.path(), DeviceVendor::Uniwill, sysfs);
    assert!(backend.load_sleep_state_from(&store));
    let policy_json: serde_json::Value =
        serde_json::from_str(&backend.get_power_policy_json()).unwrap();
    assert_eq!(
        policy_json["manual_mode"].as_str(),
        Some("ac"),
        "sleep handoff must restore persisted manual_mode"
    );

    let daemon = common::PrivateDbusDaemon::spawn().await;
    let conn = daemon.connect().await;
    let bus_name = next_bus_name("shutdown");
    let runtime = DaemonRuntime::start_on_connection(
        conn,
        bus_name,
        Arc::clone(&backend),
        Arc::new(AllowAllAuthorizer),
        false,
    )
    .await
    .unwrap();

    // Hold an in-flight blocked hardware operation so shutdown genuinely exercises bounded
    // deadline preemption rather than returning immediately on an idle runtime.
    armed.store(true, Ordering::SeqCst);
    let b_inflight = Arc::clone(&backend);
    let inflight = tokio::task::spawn_blocking(move || b_inflight.set_charge_start_threshold(55));
    let enter_deadline = Instant::now() + Duration::from_secs(2);
    while *entered.lock().unwrap() == 0 && Instant::now() < enter_deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        *entered.lock().unwrap() >= 1,
        "in-flight hardware op must enter blocked sysfs read before shutdown"
    );

    // Shutdown with bounded 120ms deadline must preempt the blocked 4s op promptly and reject late writes.
    let t0 = Instant::now();
    runtime.shutdown(Duration::from_millis(120)).await;
    let elapsed = t0.elapsed();
    assert!(
        !inflight.is_finished(),
        "shutdown must preempt the 4s blocked hardware op instead of waiting for it to finish"
    );
    assert!(
        elapsed >= Duration::from_millis(60) && elapsed < Duration::from_millis(800),
        "shutdown must wait for bounded deadline and preempt blocked op, took {elapsed:?}"
    );
    assert!(!backend.set_charge_end_threshold(71));

    // Unblock and join the preempted worker thread cleanly.
    {
        let mut open = signal.0.lock().unwrap();
        *open = true;
        signal.1.notify_all();
    }
    let _ = inflight.await.unwrap();
}
