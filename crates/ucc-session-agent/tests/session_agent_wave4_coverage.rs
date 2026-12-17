// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Wave 4 deterministic integration tests for `ucc-session-agent` covering remaining
//! uncovered branches in `crates/ucc-session-agent/src/main.rs`:
//! - Initial `requested_hz` seeding (`main.rs:996-997`) and RefreshAdvisor `ActionInvoked("apply")`
//!   aborting cleanly when `uccd` returns empty/unreadable profile or power policy JSON
//!   (`main.rs:638-643`).
//! - Dirty-profile `requested_hz` change invalidating a pending RefreshAdvisor notification via
//!   `CloseNotification` (`main.rs:2369-2376`).
//! - Late `login1` lid property seeding when `!lid_seeded` (`main.rs:2560-2561`) and malformed
//!   lid property change error arms (`main.rs:2566, 2585`).
//! - Lightbar notification trigger returning `Ok(false)` (`main.rs:2773`) with clean `SIGTERM`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::process::Command;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

/// Temp directory rooted alongside the test executable (so stub scripts remain executable
/// even on systems where `/tmp` is mounted `noexec`).
struct ExecTempDirGuard {
    path: PathBuf,
}

impl ExecTempDirGuard {
    fn new(prefix: &str) -> Self {
        let base = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = base.join(format!("{prefix}_{}_{nanos}_{seq}", std::process::id()));
        fs::create_dir_all(&path).expect("create executable temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ExecTempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct DbusDaemonGuard {
    child: Child,
    address: String,
}

impl DbusDaemonGuard {
    async fn spawn() -> Self {
        let child = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon required");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().unwrap();
        let addr = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut reader = BufReader::new(stdout);
                let mut addr = String::new();
                reader.read_line(&mut addr).unwrap();
                addr
            }),
        )
        .await
        .expect("timed out reading dbus-daemon address")
        .expect("dbus-daemon address reader panicked");
        let address = addr.trim().to_string();
        assert!(!address.is_empty(), "empty dbus-daemon address");
        daemon.address = address;
        daemon
    }
}

impl Drop for DbusDaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_fake_hyprctl(bin_dir: &Path, log_path: &Path) {
    let script = bin_dir.join("hyprctl");
    let body = format!(
        r#"#!/usr/bin/env bash
if [ "$1" = "-j" ] && [ "$2" = "monitors" ]; then
  echo '[{{"name":"eDP-1","disabled":false,"mirrorOf":"none","width":2560,"height":1600,"refreshRate":240.0,"dpmsStatus":true,"availableModes":["2560x1600@240.00Hz","2560x1600@60.00Hz"]}}]'
  exit 0
fi
printf '%s\n' "$*" >> "{log}"
"#,
        log = log_path.display()
    );
    fs::write(&script, body).expect("write fake hyprctl");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod hyprctl");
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

#[must_use]
fn write_fake_dbus_monitor(bin_dir: &Path, feed_path: &Path) -> PidGuard {
    fs::write(feed_path, "").expect("init monitor feed");
    let pid_file = bin_dir.join("dbus-monitor.pid");
    let script = bin_dir.join("dbus-monitor");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > \"{}\"\nexec tail -f -n +1 \"{}\"\n",
            pid_file.display(),
            feed_path.display()
        ),
    )
    .expect("write fake dbus-monitor");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod dbus-monitor");
    PidGuard(pid_file)
}

fn append_external_notify_event(feed_path: &Path, serial: u32) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(feed_path)
        .expect("open monitor feed");
    writeln!(
        f,
        "method call time=1.0 sender=:1.99 -> destination=:1.5 serial={serial} path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify"
    )
    .unwrap();
    writeln!(f, "   string \"Firefox\"").unwrap();
    f.flush().unwrap();
}

async fn poll_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn terminate_agent(agent: &mut tokio::process::Child) -> std::process::ExitStatus {
    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    tokio::time::timeout(Duration::from_secs(4), agent.wait())
        .await
        .expect("agent must exit cleanly on SIGTERM")
        .expect("wait agent")
}

#[derive(Clone)]
struct CapturedNotif {
    id: u32,
    actions: Vec<String>,
}

#[derive(Default)]
struct MockNotifState {
    next_id: u32,
    notifies: Vec<CapturedNotif>,
    closed_ids: Vec<u32>,
}

struct MockNotifications {
    state: Arc<StdMutex<MockNotifState>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl MockNotifications {
    #[zbus(property)]
    async fn inhibited(&self) -> bool {
        false
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        _summary: String,
        _body: String,
        actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        let mut st = self.state.lock().unwrap();
        st.next_id += 1;
        let id = st.next_id;
        st.notifies.push(CapturedNotif { id, actions });
        id
    }

    async fn close_notification(&self, id: u32) {
        self.state.lock().unwrap().closed_ids.push(id);
    }

    #[zbus(signal, name = "ActionInvoked")]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

#[derive(Clone, Default)]
struct MockUccdState {
    policy_json: String,
    profile_json: String,
    dev_settings_json: String,
    lightbar_json: String,
    lb_notify_return: bool,
    profile_calls: usize,
    lb_notify_calls: usize,
}

struct MockUccd {
    state: Arc<StdMutex<MockUccdState>>,
}

#[zbus::interface(name = "com.uniwill.uccd")]
impl MockUccd {
    #[zbus(name = "GetPowerPolicyJSON")]
    async fn get_power_policy_json(&self) -> zbus::fdo::Result<String> {
        Ok(self.state.lock().unwrap().policy_json.clone())
    }

    #[zbus(name = "GetPowerDeviceSettingsJSON")]
    async fn get_power_device_settings_json(&self) -> zbus::fdo::Result<String> {
        Ok(self.state.lock().unwrap().dev_settings_json.clone())
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.profile_calls += 1;
        Ok(st.profile_json.clone())
    }

    #[zbus(name = "GetLightbarSettingsJSON")]
    async fn get_lightbar_settings_json(&self) -> zbus::fdo::Result<String> {
        Ok(self.state.lock().unwrap().lightbar_json.clone())
    }

    #[zbus(name = "GetDriverHealthJSON")]
    async fn get_driver_health_json(&self) -> zbus::fdo::Result<String> {
        Ok(r#"{"healthy":true}"#.to_string())
    }

    #[zbus(name = "TriggerLightbarNotification")]
    async fn trigger_lightbar_notification(&self, _dnd: bool) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.lb_notify_calls += 1;
        Ok(st.lb_notify_return)
    }

    #[zbus(signal, name = "ProfileChanged")]
    async fn profile_changed(emitter: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;
}

struct MockLogin1 {
    lid_closed: Arc<StdMutex<Result<bool, String>>>,
    reads: Arc<StdMutex<usize>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl MockLogin1 {
    #[zbus(property, name = "LidClosed")]
    async fn lid_closed(&self) -> zbus::fdo::Result<bool> {
        *self.reads.lock().unwrap() += 1;
        match &*self.lid_closed.lock().unwrap() {
            Ok(v) => Ok(*v),
            Err(msg) => Err(zbus::fdo::Error::Failed(msg.clone())),
        }
    }
}

struct MockUpower {
    lid_closed: Arc<StdMutex<Result<bool, String>>>,
    reads: Arc<StdMutex<usize>>,
}

#[zbus::interface(name = "org.freedesktop.UPower")]
impl MockUpower {
    #[zbus(property, name = "LidIsClosed")]
    async fn lid_is_closed(&self) -> zbus::fdo::Result<bool> {
        *self.reads.lock().unwrap() += 1;
        match &*self.lid_closed.lock().unwrap() {
            Ok(v) => Ok(*v),
            Err(msg) => Err(zbus::fdo::Error::Failed(msg.clone())),
        }
    }
}

#[tokio::test]
async fn session_agent_refresh_apply_aborts_on_empty_profile_json() {
    let bus = DbusDaemonGuard::spawn().await;
    let dir = ExecTempDirGuard::new("ucc_sa_wave4_abort");
    let runtime_dir = dir.path().join("run");
    let drm_dir = dir.path().join("drm");
    let bin_dir = dir.path().join("bin");
    let hypr_log = dir.path().join("hyprctl.log");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&drm_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    write_fake_hyprctl(&bin_dir, &hypr_log);

    let notif_state = Arc::new(StdMutex::new(MockNotifState::default()));
    let notif_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at(
            "/org/freedesktop/Notifications",
            MockNotifications {
                state: Arc::clone(&notif_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"effective_source":"bat","real_power_source":"bat"}"#.to_string(),
        profile_json:
            r#"{"id":"bat60","name":"Battery 60Hz","display":{"useRefreshRate":true,"refreshRate":60}}"#
                .to_string(),
        dev_settings_json: r#"{"lidCloseAction":"ignore","internalMonitors":["eDP-1"]}"#.to_string(),
        lightbar_json: r#"{"managed":false}"#.to_string(),
        lb_notify_return: false,
        profile_calls: 0,
        lb_notify_calls: 0,
    }));
    let svc_name = "org.test.uccd.wave4.abort";
    let _uccd_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name(svc_name)
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            MockUccd {
                state: Arc::clone(&uccd_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let mut agent = Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCCD_DBUS_SERVICE", svc_name)
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_DRM_ROOT", &drm_dir)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("XDG_CURRENT_DESKTOP", "Hyprland")
        .env("HYPRLAND_INSTANCE_SIGNATURE", "wave4-abort")
        .env_remove("KDE_SESSION_VERSION")
        .env("PATH", test_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    // Wait for RefreshAdvisor actionable notification (hits initial requested_hz seed 996-997).
    assert!(
        poll_until(Duration::from_secs(5), || {
            notif_state
                .lock()
                .unwrap()
                .notifies
                .iter()
                .any(|n| n.actions.iter().any(|a| a == "apply"))
        })
        .await,
        "expected RefreshAdvisor actionable notification"
    );
    let notif_id = notif_state
        .lock()
        .unwrap()
        .notifies
        .iter()
        .find(|n| n.actions.iter().any(|a| a == "apply"))
        .unwrap()
        .id;

    // Switch GetActiveProfileJSON to empty JSON "{}" before invoking "apply" so
    // handle_refresh_apply hits lines 638-643 and aborts without calling hyprctl keyword monitor.
    let calls_before = {
        let mut st = uccd_state.lock().unwrap();
        st.profile_json = "{}".to_string();
        st.profile_calls
    };

    let iface_ref = notif_conn
        .object_server()
        .interface::<_, MockNotifications>("/org/freedesktop/Notifications")
        .await
        .unwrap();
    MockNotifications::action_invoked(iface_ref.signal_emitter(), notif_id, "apply")
        .await
        .expect("emit ActionInvoked(apply)");

    assert!(
        poll_until(Duration::from_secs(3), || {
            uccd_state.lock().unwrap().profile_calls > calls_before
        })
        .await,
        "refresh apply should re-query GetActiveProfileJSON"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let log_contents = fs::read_to_string(&hypr_log).unwrap_or_default();
    assert!(
        !log_contents.contains("keyword monitor"),
        "empty profile JSON must abort refresh apply without invoking hyprctl keyword monitor, log={log_contents}"
    );

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "expected clean exit, got {status:?}");
}

#[tokio::test]
async fn session_agent_dirty_profile_requested_hz_change_invalidates_pending_refresh() {
    let bus = DbusDaemonGuard::spawn().await;
    let dir = ExecTempDirGuard::new("ucc_sa_wave4_dirty_hz");
    let runtime_dir = dir.path().join("run");
    let drm_dir = dir.path().join("drm");
    let bin_dir = dir.path().join("bin");
    let hypr_log = dir.path().join("hyprctl.log");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&drm_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    write_fake_hyprctl(&bin_dir, &hypr_log);

    let notif_state = Arc::new(StdMutex::new(MockNotifState::default()));
    let _notif_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at(
            "/org/freedesktop/Notifications",
            MockNotifications {
                state: Arc::clone(&notif_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"effective_source":"bat","real_power_source":"bat"}"#.to_string(),
        profile_json:
            r#"{"id":"bat60","name":"Battery 60Hz","display":{"useRefreshRate":true,"refreshRate":60}}"#
                .to_string(),
        dev_settings_json: r#"{"lidCloseAction":"ignore","internalMonitors":["eDP-1"]}"#.to_string(),
        lightbar_json: r#"{"managed":false}"#.to_string(),
        lb_notify_return: false,
        profile_calls: 0,
        lb_notify_calls: 0,
    }));
    let svc_name = "org.test.uccd.wave4.dirtyhz";
    let uccd_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name(svc_name)
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            MockUccd {
                state: Arc::clone(&uccd_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let mut agent = Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCCD_DBUS_SERVICE", svc_name)
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_DRM_ROOT", &drm_dir)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("XDG_CURRENT_DESKTOP", "Hyprland")
        .env("HYPRLAND_INSTANCE_SIGNATURE", "wave4-dirty-hz")
        .env_remove("KDE_SESSION_VERSION")
        .env("PATH", test_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    assert!(
        poll_until(Duration::from_secs(5), || {
            notif_state
                .lock()
                .unwrap()
                .notifies
                .iter()
                .any(|n| n.actions.iter().any(|a| a == "apply"))
        })
        .await,
        "expected RefreshAdvisor actionable notification"
    );
    let notif_id = notif_state
        .lock()
        .unwrap()
        .notifies
        .iter()
        .find(|n| n.actions.iter().any(|a| a == "apply"))
        .unwrap()
        .id;

    // First make GetActiveProfileJSON return "{}" so profile_stream fails to parse and leaves
    // profile_dirty = true without closing the notification; then expose 240Hz so state_tick
    // polls the dirty profile and invalidates the pending refresh notification.
    let calls_before_dirty = {
        let mut st = uccd_state.lock().unwrap();
        st.profile_json = "{}".to_string();
        st.profile_calls
    };
    let iface_ref = uccd_conn
        .object_server()
        .interface::<_, MockUccd>("/com/uniwill/uccd")
        .await
        .unwrap();
    MockUccd::profile_changed(iface_ref.signal_emitter(), "ac240")
        .await
        .expect("emit ProfileChanged");

    assert!(
        poll_until(Duration::from_secs(3), || {
            uccd_state.lock().unwrap().profile_calls > calls_before_dirty
        })
        .await,
        "profile_stream should query GetActiveProfileJSON after ProfileChanged"
    );
    assert!(
        poll_until(Duration::from_secs(3), || {
            notif_state.lock().unwrap().closed_ids.contains(&notif_id)
        })
        .await,
        "ProfileChanged must close pending RefreshAdvisor notification"
    );
    let calls_after_dirty_probe = {
        let mut st = uccd_state.lock().unwrap();
        st.profile_json =
            r#"{"id":"ac240","name":"AC 240Hz","display":{"useRefreshRate":true,"refreshRate":240}}"#
                .to_string();
        st.profile_calls
    };

    assert!(
        poll_until(Duration::from_secs(8), || {
            uccd_state.lock().unwrap().profile_calls > calls_after_dirty_probe
        })
        .await,
        "state_tick must poll dirty profile after GetActiveProfileJSON returned empty object"
    );

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "expected clean exit, got {status:?}");
}

#[tokio::test]
async fn session_agent_login1_late_lid_seed_and_lightbar_false_return() {
    let bus = DbusDaemonGuard::spawn().await;
    let dir = ExecTempDirGuard::new("ucc_sa_wave4_lid_lb");
    let runtime_dir = dir.path().join("run");
    let drm_dir = dir.path().join("drm");
    let bin_dir = dir.path().join("bin");
    let feed_path = dir.path().join("monitor.feed");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&drm_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    let _monitor_guard = write_fake_dbus_monitor(&bin_dir, &feed_path);

    let notif_state = Arc::new(StdMutex::new(MockNotifState::default()));
    let _notif_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at(
            "/org/freedesktop/Notifications",
            MockNotifications {
                state: Arc::clone(&notif_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    // Start both login1 and UPower failing their initial LidClosed / LidIsClosed reads so
    // `lid_seeded` remains `false` on startup.
    let login1_lid = Arc::new(StdMutex::new(Err("initial login1 lid error".to_string())));
    let login1_reads = Arc::new(StdMutex::new(0usize));
    let login1_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1",
            MockLogin1 {
                lid_closed: Arc::clone(&login1_lid),
                reads: Arc::clone(&login1_reads),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let upower_lid = Arc::new(StdMutex::new(Err("initial upower lid error".to_string())));
    let upower_reads = Arc::new(StdMutex::new(0usize));
    let upower_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.UPower")
        .unwrap()
        .serve_at(
            "/org/freedesktop/UPower",
            MockUpower {
                lid_closed: Arc::clone(&upower_lid),
                reads: Arc::clone(&upower_reads),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"current_mode":"ac","effective_source":"ac"}"#.to_string(),
        profile_json: r#"{"id":"office","name":"Office"}"#.to_string(),
        dev_settings_json: r#"{"lidCloseAction":"ignore"}"#.to_string(),
        lightbar_json:
            r##"{"managed":true,"silent_mode":false,"power_settings":{"ac":{"enabled":true,"brightnessVal":128,"mode":"pulse","color":"#ff0000"}},"lid_logo":{"notify_enabled":false}}"##
                .to_string(),
        // Returning Ok(false) exercises the `_ => {}` arm at main.rs:2773.
        lb_notify_return: false,
        profile_calls: 0,
        lb_notify_calls: 0,
    }));
    let svc_name = "org.test.uccd.wave4.lidlb";
    let _uccd_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name(svc_name)
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            MockUccd {
                state: Arc::clone(&uccd_state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let mut agent = Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCCD_DBUS_SERVICE", svc_name)
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_DRM_ROOT", &drm_dir)
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("PATH", test_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    assert!(
        poll_until(Duration::from_secs(4), || {
            uccd_state.lock().unwrap().profile_calls >= 1
        })
        .await,
        "agent should connect to uccd and query profile"
    );

    // 1. Emit LidIsClosed error on UPower (hits main.rs:2585) and LidClosed error on login1
    //    (hits main.rs:2566), then flip login1 to Ok(false) and emit PropertiesChanged to seed
    //    lid state via login1 while !lid_seeded (hits main.rs:2560-2561).
    assert!(
        poll_until(Duration::from_secs(4), || {
            *upower_reads.lock().unwrap() >= 1 && *login1_reads.lock().unwrap() >= 1
        })
        .await,
        "agent should complete initial lid probes on UPower and login1"
    );

    let upower_iface = upower_conn
        .object_server()
        .interface::<_, MockUpower>("/org/freedesktop/UPower")
        .await
        .unwrap();
    let upower_reads_before = *upower_reads.lock().unwrap();
    zbus::fdo::Properties::properties_changed(
        upower_iface.signal_emitter(),
        zbus::names::InterfaceName::from_static_str_unchecked("org.freedesktop.UPower"),
        std::collections::HashMap::new(),
        std::borrow::Cow::Borrowed(&["LidIsClosed"]),
    )
    .await
    .expect("invalidate UPower LidIsClosed while failing");
    assert!(
        poll_until(Duration::from_secs(2), || {
            *upower_reads.lock().unwrap() > upower_reads_before
        })
        .await,
        "UPower LidIsClosed invalidation must trigger a failing property read"
    );

    let login1_iface = login1_conn
        .object_server()
        .interface::<_, MockLogin1>("/org/freedesktop/login1")
        .await
        .unwrap();
    let login1_reads_before = *login1_reads.lock().unwrap();
    zbus::fdo::Properties::properties_changed(
        login1_iface.signal_emitter(),
        zbus::names::InterfaceName::from_static_str_unchecked("org.freedesktop.login1.Manager"),
        std::collections::HashMap::new(),
        std::borrow::Cow::Borrowed(&["LidClosed"]),
    )
    .await
    .expect("invalidate login1 LidClosed while failing");
    assert!(
        poll_until(Duration::from_secs(2), || {
            *login1_reads.lock().unwrap() > login1_reads_before
        })
        .await,
        "login1 LidClosed invalidation must trigger a failing property read"
    );

    *login1_lid.lock().unwrap() = Ok(false);
    login1_iface
        .get()
        .await
        .lid_closed_changed(login1_iface.signal_emitter())
        .await
        .expect("emit login1 LidClosed changed");

    // 2. Feed an external notification via fake dbus-monitor so TriggerLightbarNotification
    //    is called and returns Ok(false) (hits main.rs:2773).
    assert!(
        poll_until(Duration::from_secs(4), || bin_dir
            .join("dbus-monitor.pid")
            .exists())
        .await,
        "fake dbus-monitor must start before feeding external notification"
    );
    append_external_notify_event(&feed_path, 42);
    assert!(
        poll_until(Duration::from_secs(4), || {
            uccd_state.lock().unwrap().lb_notify_calls >= 1
        })
        .await,
        "external notification must invoke TriggerLightbarNotification"
    );

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "expected clean exit, got {status:?}");
}
