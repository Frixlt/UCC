// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for `M15.9` event-driven workers and sysfs power_supply TTL caching.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use ucc_config::ConfigManager;
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, MockClock, MockPlatformBackend, MockSysfs, PlatformCapabilities,
    PowerDeviceController, TelemetryConfig,
};
use ucc_lighting::MockLightingTransport;
use uccd::backend::{LiveUccdBackend, UccdDependencies};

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

#[test]
fn m15_9_telemetry_status_toggle_and_shutdown_are_non_blocking() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let clock = Arc::new(MockClock::new());
    let (backend, _sysfs) = build_backend_with_clock(tmp.path(), clock);
    backend.activate_hardware();

    // Toggling sensor_data_collection updates status and wakes telemetry worker cleanly.
    let _ = backend.set_sensor_data_collection_status(false);
    assert!(!backend.get_sensor_data_collection_status());
    let _ = backend.set_sensor_data_collection_status(true);
    assert!(backend.get_sensor_data_collection_status());

    // Shutdown sets shutting_down and wakes all parked condition variables.
    backend.begin_shutdown();
    assert!(backend.is_shutting_down());
}

#[cfg(target_os = "linux")]
#[test]
fn m15_9_linux_eventfd_unblocks_poll_immediately() {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use nix::sys::eventfd::{EfdFlags, EventFd};
    use std::os::fd::AsFd;
    use std::thread;
    use std::time::Instant;

    let efd = Arc::new(
        EventFd::from_value_and_flags(0, EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC)
            .expect("create eventfd"),
    );
    let efd_bg = Arc::clone(&efd);
    let handle = thread::spawn(move || {
        let mut pfds = [PollFd::new(efd_bg.as_fd(), PollFlags::POLLIN)];
        poll(&mut pfds, PollTimeout::NONE).expect("poll should succeed");
        pfds[0]
            .revents()
            .is_some_and(|r| r.contains(PollFlags::POLLIN))
    });

    thread::sleep(Duration::from_millis(15));
    let started = Instant::now();
    efd.write(1).expect("eventfd write");
    let woken = handle.join().expect("poll thread join");
    let elapsed = started.elapsed();

    assert!(woken, "eventfd POLLIN should wake poll(2)");
    assert!(
        elapsed < Duration::from_millis(100),
        "eventfd shutdown wake took {:?}, expected < 100 ms",
        elapsed
    );
}
