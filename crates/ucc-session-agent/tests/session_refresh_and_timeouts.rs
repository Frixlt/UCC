// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for V2-P2-14, V2-P2-15, and Phase A Round 1 in `ucc-session-agent`:
//! - V2-P2-14 (R12 + NEW-05): `is_internal_panel()` matches `EDP-`/`LVDS-`/`DSI-` and bare
//!   `EDP`/`LVDS`/`DSI` case-insensitively, and invalid/non-matching earlier outputs do not
//!   abort scanning later outputs in `RefreshAdvisor::plan`.
//! - V2-P2-15: `send_notify` and `close_notify` use `Duration::from_secs(3)`, while
//!   `spawn_refresh_action` uses `rpc_timeout_duration()` (default 12s).

use serde_json::json;
use std::path::Path;
use ucc_session_agent::refresh_advisor::hyprland_configuration;
use ucc_session_agent::{valid_kde_mode_id, valid_output_name, RefreshAdvisor, RefreshBackend};

fn make_panel_output(name: &str, current_hz: f64, high_hz: f64) -> serde_json::Value {
    json!({
        "name": name,
        "connected": true,
        "enabled": true,
        "currentModeId": "mode-60",
        "modes": [
            {
                "id": "mode-60",
                "refreshRate": current_hz,
                "size": { "width": 2560, "height": 1600 }
            },
            {
                "id": "mode-high",
                "refreshRate": high_hz,
                "size": { "width": 2560, "height": 1600 }
            }
        ]
    })
}

#[test]
fn v2_p2_14_internal_panel_matching_supports_dsi_lvds_edp_case_insensitively() {
    let drm = Path::new("/nonexistent_drm_root");
    for panel_name in [
        "DSI-1", "dsi-1", "EDP-1", "edp-1", "LVDS-1", "EDP", "LVDS", "DSI",
    ] {
        let cfg = json!({
            "outputs": [make_panel_output(panel_name, 60.0, 120.0)]
        });
        let plan = RefreshAdvisor::plan(&cfg, "ac", drm, 0).unwrap_or_else(|| {
            panic!("V2-P2-14: expected RefreshPlan for internal panel `{panel_name}`")
        });
        assert_eq!(plan.output, panel_name);
        assert_eq!(plan.target_mode, "mode-high");
    }

    for ext_name in ["HDMI-A-1", "DP-1", "eDPFOO"] {
        let cfg = json!({
            "outputs": [make_panel_output(ext_name, 60.0, 120.0)]
        });
        assert!(
            RefreshAdvisor::plan(&cfg, "ac", drm, 0).is_none(),
            "External/non-internal output `{ext_name}` must not match"
        );
    }
}

#[test]
fn v2_p2_14_invalid_earlier_outputs_do_not_abort_scanning_subsequent_outputs() {
    let drm = Path::new("/nonexistent_drm_root");
    let cfg = json!({
        "outputs": [
            // Missing name -> previously triggered `?` early return!
            {
                "connected": true,
                "enabled": true
            },
            // Internal panel with missing currentModeId / modes -> previously triggered `?`!
            {
                "name": "eDP-1",
                "connected": true,
                "enabled": true
            },
            // Internal panel with current mode missing size -> previously triggered `?`!
            {
                "name": "LVDS-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "bad",
                "modes": [
                    { "id": "bad", "refreshRate": 60.0 }
                ]
            },
            // Valid internal panel later in list must still be planned.
            make_panel_output("DSI-1", 60.0, 144.0)
        ]
    });

    let plan = RefreshAdvisor::plan(&cfg, "ac", drm, 0).expect(
        "V2-P2-14: invalid earlier outputs must not abort scanning later valid DSI-1 panel",
    );
    assert_eq!(plan.output, "DSI-1");
    assert_eq!(plan.target_mode, "mode-high");
    assert!((plan.target_hz - 144.0).abs() < 0.01);
}

struct StalledNotifications;

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl StalledNotifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        _summary: &str,
        _body: &str,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        1
    }

    async fn close_notification(&self, _id: u32) {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

#[tokio::test]
async fn v2_p2_15_notifications_dbus_calls_are_behaviorally_time_bounded() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command as StdCommand, Stdio};
    use std::time::{Duration, Instant};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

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

    let addr: zbus::Address = bus_addr.parse().expect("valid dbus address");
    let _server = zbus::connection::Builder::address(addr.clone())
        .expect("server builder")
        .name("org.freedesktop.Notifications")
        .expect("claim Notifications name")
        .serve_at("/org/freedesktop/Notifications", StalledNotifications)
        .expect("serve StalledNotifications")
        .build()
        .await
        .expect("build stalled Notifications server");

    let client = zbus::connection::Builder::address(addr)
        .expect("client builder")
        .build()
        .await
        .expect("build client connection");
    let proxy = ucc_session_agent::notifications::NotificationsProxy::new(&client)
        .await
        .expect("build NotificationsProxy");

    let start = Instant::now();
    let (notify_res, ()) = tokio::join!(
        ucc_session_agent::notifications::send_notify(
            Some(&proxy),
            None,
            "dialog-information",
            "Title",
            "Body",
            &[],
            3000,
        ),
        ucc_session_agent::notifications::close_notify(Some(&proxy), None, 42),
    );
    let elapsed = start.elapsed();

    assert!(
        notify_res.is_none(),
        "V2-P2-15: stalled send_notify must time out and return None"
    );
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(10),
        "V2-P2-15: stalled send_notify/close_notify must time out around 3s, got {elapsed:?}"
    );
}

#[test]
fn hyprland_refresh_preserves_fractional_hz_and_monitor_layout_metadata() {
    let raw = br#"[{
        "name": "eDP-1",
        "disabled": false,
        "mirrorOf": "none",
        "width": 2560,
        "height": 1600,
        "refreshRate": 59.94,
        "x": 0,
        "y": 1440,
        "scale": 1.5,
        "transform": 3,
        "dpmsStatus": true,
        "availableModes": ["2560x1600@59.94Hz", "2560x1600@143.98Hz"]
    }]"#;
    let cfg = hyprland_configuration(raw).expect("valid hyprland config");
    let plan = RefreshAdvisor::plan(&cfg, "ac", Path::new("/nonexistent"), 0)
        .expect("should plan switch to 143.98Hz");
    let args = RefreshAdvisor::apply_command_args(RefreshBackend::Hyprland, &plan);
    assert_eq!(
        args,
        vec![
            "keyword",
            "monitor",
            "eDP-1,2560x1600@143.98,0x1440,1.5,transform,3"
        ]
    );
    assert!(valid_output_name("eDP-1"));
    assert!(!valid_output_name("eDP-1.mode.1"));
    assert!(valid_kde_mode_id("1"));
    assert!(!valid_kde_mode_id("1.disable"));
}
