// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Reproduction tests for confirmed `ucc-session-agent` findings on commit `1d07126`:
//! - R11: `NotificationMonitorParser` must not filter prefix-colliding unique bus names (`:1.7` vs `:1.70`, `:1.77`)
//! - R12: `LidDisplayHandler` and `internal_monitors_from_config` must handle `DSI-1` consistently and never fabricate `"eDP-1"`
//! - R10: Initial `spawn_monitor()` failure in `main.rs` must schedule `restart_at = Some(...)`

use std::path::PathBuf;
use std::time::{Duration, Instant};
use ucc_session_agent::{LidDisplayHandler, NotificationMonitorParser, RefreshBackend};

/// R11: `NotificationMonitorParser::new(Some(":1.7".into()))` must filter exact self-sender `:1.7`
/// without filtering distinct unique bus names sharing the prefix (`:1.70`, `:1.77`).
#[test]
fn r11_notification_parser_does_not_filter_prefix_colliding_bus_name() {
    let mut parser = NotificationMonitorParser::new(Some(":1.7".to_string()));
    let t0 = Instant::now();

    let from_self = b"method call time=1.0 sender=:1.7 -> destination=:1.5 serial=1 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"ExternalApp\"\n";
    assert_eq!(
        parser.feed_bytes(from_self, t0),
        0,
        "exact own bus name :1.7 must be filtered"
    );

    let from_1_70 = b"method call time=1.2 sender=:1.70 -> destination=:1.5 serial=2 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Firefox\"\n";
    assert_eq!(
        parser.feed_bytes(from_1_70, t0 + Duration::from_millis(200)),
        1,
        "R11: sender=:1.70 must NOT be filtered when own_bus_name is :1.7"
    );

    let from_1_77 = b"method call time=1.5 sender=:1.77 -> destination=:1.5 serial=3 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Thunderbird\"\n";
    assert_eq!(
        parser.feed_bytes(from_1_77, t0 + Duration::from_millis(450)),
        1,
        "R11: sender=:1.77 must NOT be filtered when own_bus_name is :1.7"
    );
}

/// R12: `LidDisplayHandler` must accept internal `DSI-*` panels (matching `notifications.rs`),
/// and `internal_monitors_from_config(None)` must not fabricate a fake `"eDP-1"` fallback.
#[test]
fn r12_lid_handler_and_detector_handle_dsi_consistently_without_fake_edp1() {
    let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
    handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
    let monitors = vec!["DSI-1".to_string(), "HDMI-A-1".to_string()];

    // Initial seed produces no commands.
    assert!(handler.on_lid_state_changed(false, &monitors).is_empty());

    let close_cmds = handler.on_lid_state_changed(true, &monitors);
    assert_eq!(
        close_cmds.len(),
        1,
        "R12: LidDisplayHandler must emit a DPMS command for internal panel DSI-1, got {close_cmds:?}"
    );
    assert_eq!(close_cmds[0].0, "hyprctl");
    assert_eq!(close_cmds[0].1, vec!["dispatch", "dpms", "off", "DSI-1"]);

    // Behaviorally verify `internal_monitors_from_config` never synthesizes fake "eDP-1".
    assert!(
        ucc_session_agent::notifications::internal_monitors_from_config(None).is_empty(),
        "R12: internal_monitors_from_config(None) must return empty vec without fabricating eDP-1"
    );
    let external_cfg = serde_json::json!({
        "outputs": [
            { "name": "HDMI-A-1", "connected": true, "enabled": true },
            { "name": "DP-1", "connected": true, "enabled": true }
        ]
    });
    assert!(
        ucc_session_agent::notifications::internal_monitors_from_config(Some(&external_cfg))
            .is_empty(),
        "R12: external-only config must return empty vec"
    );
    let dsi_cfg = serde_json::json!({
        "outputs": [
            { "name": "HDMI-A-1", "connected": true, "enabled": true },
            { "name": "DSI-1", "connected": true, "enabled": true }
        ]
    });
    assert_eq!(
        ucc_session_agent::notifications::internal_monitors_from_config(Some(&dsi_cfg)),
        vec!["DSI-1".to_string()]
    );
}

/// R10: When the initial `spawn_monitor()` returns `None` at agent startup (e.g. `dbus-monitor`
/// not yet present on `PATH`), `ucc-session-agent` must schedule a retry and spawn `dbus-monitor`
/// once it becomes available.
#[tokio::test]
async fn r10_initial_dbus_monitor_spawn_failure_schedules_restart() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command as StdCommand, Stdio};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    struct PidGuard(PathBuf);
    impl Drop for PidGuard {
        fn drop(&mut self) {
            if let Ok(text) = std::fs::read_to_string(&self.0) {
                if let Ok(raw) = text.trim().parse::<i32>() {
                    if raw > 1 {
                        let _ = nix::sys::signal::kill(
                            nix::unistd::Pid::from_raw(raw),
                            nix::sys::signal::Signal::SIGKILL,
                        );
                    }
                }
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    let drm_dir = tmp.path().join("drm");
    let bin_dir = tmp.path().join("bin");
    let monitor_pid_file = tmp.path().join("dbus-monitor.pid");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::create_dir_all(&drm_dir).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    let mut dbus_guard = ChildGuard(
        StdCommand::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon"),
    );
    let stdout = dbus_guard.0.stdout.take().unwrap();
    let bus_addr = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let mut bus_addr = String::new();
            BufReader::new(stdout).read_line(&mut bus_addr).unwrap();
            bus_addr
        }),
    )
    .await
    .expect("timed out reading dbus-daemon address")
    .expect("dbus-daemon address reader panicked");
    let bus_addr = bus_addr.trim().to_string();
    let _monitor_guard = PidGuard(monitor_pid_file.clone());

    // Start agent with PATH pointing only to an empty directory so initial spawn_monitor() fails.
    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("UCCD_DBUS_SERVICE", "org.test.uccd.session.r10.absent")
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_DRM_ROOT", &drm_dir)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("PATH", &bin_dir)
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("KDE_SESSION_VERSION")
        .env_remove("XDG_CURRENT_DESKTOP")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    // Wait until the agent is running (singleton lock created) and initial spawn_monitor() failed.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !runtime_dir.join("ucc-session-agent.lock").exists() {
        assert!(
            Instant::now() < deadline,
            "agent never acquired singleton lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Atomically install a stub dbus-monitor into bin_dir so the scheduled retry can spawn it.
    let stub_tmp = bin_dir.join("dbus-monitor.tmp");
    let stub = bin_dir.join("dbus-monitor");
    let pid_tmp = format!("{}.tmp", monitor_pid_file.display());
    std::fs::write(
        &stub_tmp,
        format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$$\" > \"{pid_tmp}\" && mv -f \"{pid_tmp}\" \"{}\"\nexec sleep 30\n",
            monitor_pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub_tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&stub_tmp, &stub).unwrap();

    // Retry backoff starts at 1s; stub dbus-monitor must be spawned within 4s.
    let retry_deadline = Instant::now() + Duration::from_secs(4);
    let mut spawned_pid = None;
    while Instant::now() < retry_deadline {
        if let Ok(raw) = std::fs::read_to_string(&monitor_pid_file) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                spawned_pid = Some(pid);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        spawned_pid.is_some(),
        "R10: ucc-session-agent never retried spawning dbus-monitor after initial spawn failure"
    );

    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    let _ = tokio::time::timeout(Duration::from_secs(2), agent.wait()).await;
}

#[test]
fn notification_parser_reset_clears_pending_header_and_dropping_state() {
    let mut parser = NotificationMonitorParser::new(Some(":1.7".to_string()));
    let t0 = Instant::now();

    // 1. reset() after a complete Notify header clears awaiting_app_name.
    let header_only = b"method call time=1.0 sender=:1.88 -> destination=:1.5 serial=11 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n";
    assert_eq!(parser.feed_bytes(header_only, t0), 0);
    parser.reset();
    assert_eq!(
        parser.feed_bytes(b"   string \"Firefox\"\n", t0 + Duration::from_millis(200)),
        0,
        "reset() must clear awaiting_app_name so following string line does not emit"
    );

    // 2. reset() mid-line discards partial buffered header bytes.
    let partial_first = b"method call time=1.1 sender=:1.88 -> destination=:1.5 serial=12 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications;";
    let partial_rest = b" member=Notify\n   string \"Firefox\"\n";
    assert_eq!(
        parser.feed_bytes(partial_first, t0 + Duration::from_millis(300)),
        0
    );
    parser.reset();
    assert_eq!(
        parser.feed_bytes(partial_rest, t0 + Duration::from_millis(450)),
        0,
        "reset() must clear partial line buffer"
    );

    // 3. reset() while dropping an oversized line restores normal parsing immediately.
    let oversized_no_newline = vec![b'x'; 5000];
    assert_eq!(
        parser.feed_bytes(&oversized_no_newline, t0 + Duration::from_millis(600)),
        0
    );
    parser.reset();
    let valid_external = b"method call time=1.5 sender=:1.88 -> destination=:1.5 serial=13 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Thunderbird\"\n";
    assert_eq!(
        parser.feed_bytes(valid_external, t0 + Duration::from_millis(800)),
        1,
        "reset() must clear dropping state so subsequent Notify events are parsed"
    );
}

#[test]
fn notification_parser_drops_lines_over_4096_bytes_and_recovers() {
    let mut parser = NotificationMonitorParser::new(None);
    let t0 = Instant::now();

    // 1. Oversized Notify header (> 4096 bytes) is dropped and does not arm awaiting_app_name.
    let padding = "a".repeat(4100);
    let huge_header = format!(
        "method call time=1.0 {padding} interface=org.freedesktop.Notifications; member=Notify\n   string \"Firefox\"\n"
    );
    assert_eq!(
        parser.feed_bytes(huge_header.as_bytes(), t0),
        0,
        "oversized header (>4096 bytes) must be dropped"
    );

    // 2. Valid header followed by oversized (> 4096 bytes) argument line drops the huge line
    //    and clears awaiting_app_name so subsequent arguments are not misinterpreted as app_name.
    let valid_header = b"method call time=2.0 sender=:1.42 -> destination=:1.5 serial=20 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n";
    assert_eq!(
        parser.feed_bytes(valid_header, t0 + Duration::from_millis(200)),
        0
    );
    let huge_arg = format!("   string \"{}\"\n", "b".repeat(4100));
    assert_eq!(
        parser.feed_bytes(huge_arg.as_bytes(), t0 + Duration::from_millis(210)),
        0,
        "oversized arg line (>4096 bytes) must be dropped without emitting"
    );
    assert_eq!(
        parser.feed_bytes(b"   string \"Signal\"\n", t0 + Duration::from_millis(220)),
        0,
        "awaiting_app_name must be reset when an oversized line is truncated"
    );

    // 3. Oversized unrelated noise line followed by a normal Notify event parses normally.
    let mut noise = vec![b'z'; 5000];
    noise.push(b'\n');
    assert_eq!(
        parser.feed_bytes(&noise, t0 + Duration::from_millis(400)),
        0
    );
    let valid_after_noise = b"method call time=3.0 sender=:1.99 -> destination=:1.5 serial=21 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Element\"\n";
    assert_eq!(
        parser.feed_bytes(valid_after_noise, t0 + Duration::from_millis(550)),
        1
    );
}

#[test]
fn notification_parser_handles_malformed_and_partial_dbus_output() {
    // Header validator rejects malformed/non-Notify lines.
    assert!(!NotificationMonitorParser::is_notify_header(""));
    assert!(!NotificationMonitorParser::is_notify_header(
        "signal time=1.0 interface=org.freedesktop.Notifications; member=Notify"
    ));
    assert!(!NotificationMonitorParser::is_notify_header(
        "method call time=1.0 interface=org.freedesktop.Notifications; member=CloseNotification"
    ));
    assert!(!NotificationMonitorParser::is_notify_header(
        "method call time=1.0 interface=org.example.Other; member=Notify"
    ));
    assert!(NotificationMonitorParser::is_notify_header(
        "  method call time=1.0 interface=org.freedesktop.Notifications; member=Notify  "
    ));

    let mut parser = NotificationMonitorParser::new(Some(":1.9".to_string()));
    let t0 = Instant::now();

    // 1. Invalid UTF-8 line is ignored without panicking.
    let invalid_utf8 = b"method call \xff\xfe interface=org.freedesktop.Notifications; member=Notify\n   string \"Firefox\"\n";
    assert_eq!(parser.feed_bytes(invalid_utf8, t0), 0);

    // 2. Partial/chunked delivery across multiple feed_bytes calls emits once complete.
    let chunk1 = b"method call time=1.0 sender=:1.42 -> destination=:1.5 ";
    let chunk2 = b"path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   str";
    let chunk3 = b"ing \"Slack\"\n";
    assert_eq!(
        parser.feed_bytes(chunk1, t0 + Duration::from_millis(150)),
        0
    );
    assert_eq!(
        parser.feed_bytes(chunk2, t0 + Duration::from_millis(160)),
        0
    );
    assert_eq!(
        parser.feed_bytes(chunk3, t0 + Duration::from_millis(170)),
        1
    );

    // 3. Malformed / non-string arg line after Notify header emits conservatively.
    let no_string_arg = b"method call time=2.0 sender=:1.42 -> destination=:1.5 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   uint32 42\n";
    assert_eq!(
        parser.feed_bytes(no_string_arg, t0 + Duration::from_millis(350)),
        1
    );

    // 4. Back-to-back Notify headers without an intervening string line emit for the first
    //    and keep awaiting_app_name armed for the second.
    let header = b"method call time=3.0 sender=:1.42 -> destination=:1.5 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n";
    assert_eq!(
        parser.feed_bytes(header, t0 + Duration::from_millis(550)),
        0
    );
    assert_eq!(
        parser.feed_bytes(header, t0 + Duration::from_millis(700)),
        1
    );
    assert_eq!(
        parser.feed_bytes(b"   string \"Discord\"\n", t0 + Duration::from_millis(850)),
        1
    );
}

#[test]
fn lid_handler_connector_matching_and_dpms_command_ordering() {
    let monitors = [
        "DP-1".to_string(),
        "eDP-1".to_string(),
        "HDMI-A-1".to_string(),
        "LVDS-1".to_string(),
        "DP-2".to_string(),
        "DSI-1".to_string(),
        "HDMI-2".to_string(),
    ];

    // Hyprland backend: only internal connectors matched, preserving input slice ordering.
    let mut hypr = LidDisplayHandler::new(RefreshBackend::Hyprland);
    hypr.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
    assert!(!hypr.is_lid_closed());
    assert!(hypr.on_lid_state_changed(false, &monitors).is_empty());

    let close_cmds = hypr.on_lid_state_changed(true, &monitors);
    assert!(hypr.is_lid_closed());
    assert_eq!(
        close_cmds,
        vec![
            (
                "hyprctl",
                vec![
                    "dispatch".to_string(),
                    "dpms".to_string(),
                    "off".to_string(),
                    "eDP-1".to_string()
                ]
            ),
            (
                "hyprctl",
                vec![
                    "dispatch".to_string(),
                    "dpms".to_string(),
                    "off".to_string(),
                    "LVDS-1".to_string()
                ]
            ),
            (
                "hyprctl",
                vec![
                    "dispatch".to_string(),
                    "dpms".to_string(),
                    "off".to_string(),
                    "DSI-1".to_string()
                ]
            ),
        ]
    );

    // Duplicate close event is a no-op.
    assert!(hypr.on_lid_state_changed(true, &monitors).is_empty());

    let open_cmds = hypr.on_lid_state_changed(false, &monitors);
    assert!(!hypr.is_lid_closed());
    assert_eq!(
        open_cmds,
        vec![
            (
                "hyprctl",
                vec![
                    "dispatch".to_string(),
                    "dpms".to_string(),
                    "on".to_string(),
                    "eDP-1".to_string()
                ]
            ),
            (
                "hyprctl",
                vec![
                    "dispatch".to_string(),
                    "dpms".to_string(),
                    "on".to_string(),
                    "LVDS-1".to_string()
                ]
            ),
            (
                "hyprctl",
                vec![
                    "dispatch".to_string(),
                    "dpms".to_string(),
                    "on".to_string(),
                    "DSI-1".to_string()
                ]
            ),
        ]
    );

    // KDE backend: kscreen-doctor disable/enable in matching connector order.
    let mut kde = LidDisplayHandler::new(RefreshBackend::Kde);
    kde.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
    assert!(kde.on_lid_state_changed(false, &monitors).is_empty());
    assert_eq!(
        kde.on_lid_state_changed(true, &monitors),
        vec![
            ("kscreen-doctor", vec!["output.eDP-1.disable".to_string()]),
            ("kscreen-doctor", vec!["output.LVDS-1.disable".to_string()]),
            ("kscreen-doctor", vec!["output.DSI-1.disable".to_string()]),
        ]
    );
    assert_eq!(
        kde.on_lid_state_changed(false, &monitors),
        vec![
            ("kscreen-doctor", vec!["output.eDP-1.enable".to_string()]),
            ("kscreen-doctor", vec!["output.LVDS-1.enable".to_string()]),
            ("kscreen-doctor", vec!["output.DSI-1.enable".to_string()]),
        ]
    );

    // External-only monitor list emits no commands.
    let external_only = ["DP-1".to_string(), "HDMI-A-1".to_string()];
    assert!(hypr.on_lid_state_changed(true, &external_only).is_empty());
    assert!(hypr.on_lid_state_changed(false, &external_only).is_empty());

    // Unsupported backend emits no commands even for internal panels.
    let mut unsupported = LidDisplayHandler::new(RefreshBackend::Unsupported);
    assert!(unsupported
        .on_lid_state_changed(false, &monitors)
        .is_empty());
    assert!(unsupported.on_lid_state_changed(true, &monitors).is_empty());
}
