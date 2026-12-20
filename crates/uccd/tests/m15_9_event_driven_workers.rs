// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for `M15.9` event-driven workers and sysfs power_supply TTL caching.

#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;
use ucc_config::ConfigManager;
#[cfg(unix)]
use ucc_dbus::UccdBackend;
#[cfg(unix)]
use ucc_dbus::{AllowAllAuthorizer, UccdProxy, DBUS_PATH};
use ucc_hardware::{
    default_process_runner, MockClock, MockPlatformBackend, MockSysfs, PlatformCapabilities,
    PowerDeviceController, TelemetryConfig,
};
use ucc_lighting::MockLightingTransport;
use uccd::backend::{LiveUccdBackend, UccdDependencies};
#[cfg(unix)]
use uccd::DaemonRuntime;

#[cfg(unix)]
struct PrivateDbusDaemon {
    child: Child,
    address: String,
}

#[cfg(unix)]
impl PrivateDbusDaemon {
    async fn spawn() -> Self {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run private D-Bus worker tests");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().expect("piped stdout");
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                reader
                    .read_line(&mut line)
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
}

#[cfg(unix)]
impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn build_backend_for_runtime(dir: &Path) -> Arc<LiveUccdBackend> {
    let sysfs = Arc::new(MockSysfs::new());
    let platform = Arc::new(MockPlatformBackend::new(PlatformCapabilities::default()));
    let lighting = Arc::new(MockLightingTransport::new());
    Arc::new(LiveUccdBackend::new(UccdDependencies {
        device_name: "m15-9-runtime-test".into(),
        platform,
        sysfs,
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
        lid_policy: Default::default(),
    }))
}

fn build_backend_with_clock(
    dir: &Path,
    clock: Arc<MockClock>,
) -> (Arc<LiveUccdBackend>, Arc<MockSysfs>) {
    let sysfs = Arc::new(MockSysfs::new());
    let platform = Arc::new(MockPlatformBackend::new(PlatformCapabilities::default()));
    let lighting = Arc::new(MockLightingTransport::new());
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "m15-9-test".into(),
        platform,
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
        lid_policy: Default::default(),
    })
    .with_clock(clock);
    (Arc::new(backend), sysfs)
}

#[test]
fn m15_9_power_supply_dir_cache_respects_5s_ttl_and_invalidates_on_power_event() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let clock = Arc::new(MockClock::new());
    let (backend, sysfs) = build_backend_with_clock(tmp.path(), Arc::clone(&clock));

    let ps_dir = tmp.path().join("sys/class/power_supply");
    let ac = ps_dir.join("AC");
    let bat = ps_dir.join("BAT0");
    sysfs.set_file(ac.join("type"), "Mains\n");
    sysfs.set_file(ac.join("online"), "1\n");

    let first = backend
        .read_power_supply_entries_cached()
        .expect("initial read_dir should succeed");
    assert_eq!(first.len(), 1);

    // Add BAT0 while within the 5-second TTL window — cached directory listing must be served.
    sysfs.set_file(bat.join("type"), "Battery\n");
    clock.advance(Duration::from_secs(4));
    let within_ttl = backend
        .read_power_supply_entries_cached()
        .expect("cached read_dir should succeed");
    assert_eq!(
        within_ttl.len(),
        1,
        "entries should still be served from 5 s TTL cache at t+4s"
    );

    // Advancing past 5 s expires the cache and discovers BAT0.
    clock.advance(Duration::from_secs(2));
    let after_ttl = backend
        .read_power_supply_entries_cached()
        .expect("refreshed read_dir should succeed");
    assert_eq!(
        after_ttl.len(),
        2,
        "cache must refresh after 5 s TTL expires"
    );

    // Adding a Type-C supply and firing notify_power_event() invalidates the cache immediately.
    let usb = ps_dir.join("ucsi-source-psy-USBC000:001");
    sysfs.set_file(usb.join("type"), "USB\n");
    sysfs.set_file(usb.join("online"), "1\n");
    backend.notify_power_event();

    let after_event = backend
        .read_power_supply_entries_cached()
        .expect("post-event read_dir should succeed");
    assert_eq!(
        after_event.len(),
        3,
        "notify_power_event() must invalidate power_supply dir cache immediately"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m15_9_telemetry_status_toggle_and_shutdown_are_non_blocking() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend_for_runtime(tmp.path());
    let daemon = PrivateDbusDaemon::spawn().await;
    let bus_name = format!("org.test.uccd.m15_9_workers_{}", std::process::id());

    let server_conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let runtime = DaemonRuntime::start_on_connection(
        server_conn,
        &bus_name,
        Arc::clone(&backend),
        Arc::new(AllowAllAuthorizer),
        true,
    )
    .await
    .expect("DaemonRuntime should start with spawn_workers = true");

    let client_conn = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = UccdProxy::builder(&client_conn)
        .destination(bus_name.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Confirm the D-Bus runtime is servicing requests and yield to let background workers
    // park on their event-driven wake channels without a blind wall-clock sleep.
    assert!(
        proxy
            .get_sensor_data_collection_status()
            .await
            .expect("initial GetSensorDataCollectionStatus should succeed"),
        "sensor data collection should default to enabled"
    );
    tokio::task::yield_now().await;

    // Toggling SetSensorDataCollectionStatus over D-Bus updates state and wakes the telemetry worker.
    proxy
        .set_sensor_data_collection_status(false)
        .await
        .expect("SetSensorDataCollectionStatus(false) should succeed");
    assert!(!proxy
        .get_sensor_data_collection_status()
        .await
        .expect("GetSensorDataCollectionStatus should succeed"));
    assert!(!backend.get_sensor_data_collection_status());

    proxy
        .set_sensor_data_collection_status(true)
        .await
        .expect("SetSensorDataCollectionStatus(true) should succeed");
    assert!(proxy
        .get_sensor_data_collection_status()
        .await
        .expect("GetSensorDataCollectionStatus should succeed"));
    assert!(backend.get_sensor_data_collection_status());

    // Event-driven workers must wake and exit promptly on DaemonRuntime::shutdown.
    let shutdown_started = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(2),
        runtime.shutdown(Duration::from_secs(2)),
    )
    .await
    .expect("DaemonRuntime::shutdown timed out waiting for event-driven workers");
    let elapsed = shutdown_started.elapsed();

    assert!(backend.is_shutting_down());
    assert!(
        elapsed < Duration::from_secs(1),
        "DaemonRuntime::shutdown with spawn_workers=true took {:?}, expected < 1 s",
        elapsed
    );
}

#[cfg(target_os = "linux")]
#[test]
fn m15_9_linux_eventfd_unblocks_poll_immediately() {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use nix::sys::eventfd::{EfdFlags, EventFd};
    use std::os::fd::AsFd;
    use std::sync::Barrier;
    use std::thread;
    use std::time::Instant;

    let efd = Arc::new(
        EventFd::from_value_and_flags(0, EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC)
            .expect("create eventfd"),
    );
    let ready = Arc::new(Barrier::new(2));
    let bg_tid = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let efd_bg = Arc::clone(&efd);
    let ready_bg = Arc::clone(&ready);
    let bg_tid_c = Arc::clone(&bg_tid);
    let handle = thread::spawn(move || {
        bg_tid_c.store(
            nix::unistd::gettid().as_raw(),
            std::sync::atomic::Ordering::Release,
        );
        let mut pfds = [PollFd::new(efd_bg.as_fd(), PollFlags::POLLIN)];
        ready_bg.wait();
        poll(&mut pfds, PollTimeout::NONE).expect("poll should succeed");
        pfds[0]
            .revents()
            .is_some_and(|r| r.contains(PollFlags::POLLIN))
    });

    ready.wait();
    // Wait deterministically for the background thread to sleep inside poll(2) before signaling.
    let raw_tid = bg_tid.load(std::sync::atomic::Ordering::Acquire);
    let stat_path = format!("/proc/self/task/{raw_tid}/stat");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut sleeping = false;
    while Instant::now() < deadline {
        match std::fs::read_to_string(&stat_path) {
            Ok(stat) => {
                if let Some(rparen) = stat.rfind(") ") {
                    if matches!(stat.as_bytes().get(rparen + 2), Some(b'S' | b'D')) {
                        sleeping = true;
                        break;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                panic!("poll thread {raw_tid} exited before entering poll(2) ({stat_path})");
            }
            Err(_) => {
                sleeping = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        sleeping,
        "timed out waiting for poll thread {raw_tid} to enter poll(2)"
    );
    let started = Instant::now();
    efd.write(1).expect("eventfd write");
    let woken = handle.join().expect("poll thread join");
    let elapsed = started.elapsed();

    assert!(woken, "eventfd POLLIN should wake poll(2)");
    assert!(
        elapsed < Duration::from_millis(500),
        "eventfd shutdown wake took {:?}, expected < 500 ms",
        elapsed
    );
}
