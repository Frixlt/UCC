// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Wave 3 deterministic integration tests for `ucc-session-agent` covering remaining
//! uncovered branches in `crates/ucc-session-agent/src/main.rs`:
//! - Uncached & cached lightbar notification handling: DND inhibition skip, RPC error fallback,
//!   legacy `TriggerLightbarAnimation` failure logging, success path, and write RPC timeout.
//! - Initial seed & `state_tick` `requested_hz` changes, `state_tick` dirty-flag error arms
//!   across policy/profile/device-settings/lightbar, and `GetDriverHealthJSON` `AccessDenied`.
//! - `login1` late activation deactivating `UPower`, unseeded lid-state seeding, and lid
//!   property read error handling on both `login1` and `UPower`.
//! - Refresh advisor scheduling with a mock KDE compositor (`kscreen-doctor`) queueing
//!   concurrent refresh checks.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("{prefix}_{}_{nanos}_{seq}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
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
fn create_fake_dbus_monitor(bin_dir: &Path, feed_path: &Path) -> PidGuard {
    fs::write(feed_path, "").expect("init monitor feed");
    let pid_file = bin_dir.join("dbus-monitor.pid");
    let script = bin_dir.join("dbus-monitor");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > \"{}\"\nexec tail -n 0 -f \"{}\"\n",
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

async fn terminate_agent(agent: &mut tokio::process::Child) -> std::process::ExitStatus {
    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    tokio::time::timeout(Duration::from_secs(3), agent.wait())
        .await
        .expect("agent must exit cleanly on SIGTERM")
        .expect("wait agent")
}

#[derive(Clone, Default)]
struct MockNotifState {
    inhibited: bool,
    next_id: u32,
}

struct MockNotifications {
    state: Arc<StdMutex<MockNotifState>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl MockNotifications {
    #[zbus(property)]
    async fn inhibited(&self) -> bool {
        self.state.lock().unwrap().inhibited
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        _summary: String,
        _body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        let mut st = self.state.lock().unwrap();
        st.next_id += 1;
        st.next_id
    }

    async fn close_notification(&self, _id: u32) {}
}

#[derive(Clone, Copy, Default)]
enum RpcBehavior {
    #[default]
    Ok,
    Fail,
}

#[derive(Clone, Copy, Default)]
enum LbTriggerBehavior {
    #[default]
    Ok,
    UnknownMethod,
    SleepTimeout,
}

#[derive(Clone, Default)]
struct MockUccdState {
    policy_json: String,
    profile_json: String,
    dev_settings_json: String,
    lightbar_json: String,
    policy_behavior: RpcBehavior,
    profile_behavior: RpcBehavior,
    dev_behavior: RpcBehavior,
    lightbar_behavior: RpcBehavior,
    health_access_denied: bool,
    lb_trigger_behavior: LbTriggerBehavior,
    lb_legacy_fail: bool,
    health_calls: usize,
    policy_calls: usize,
    profile_calls: usize,
    dev_calls: usize,
    lightbar_settings_calls: usize,
    lb_notify_calls: usize,
    lb_anim_calls: usize,
}

struct MockUccd {
    state: Arc<StdMutex<MockUccdState>>,
}

#[zbus::interface(name = "com.uniwill.uccd")]
impl MockUccd {
    #[zbus(name = "GetPowerPolicyJSON")]
    async fn get_power_policy_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.policy_calls += 1;
        match st.policy_behavior {
            RpcBehavior::Ok => Ok(st.policy_json.clone()),
            RpcBehavior::Fail => Err(zbus::fdo::Error::Failed("policy fail".into())),
        }
    }

    #[zbus(name = "GetPowerDeviceSettingsJSON")]
    async fn get_power_device_settings_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.dev_calls += 1;
        match st.dev_behavior {
            RpcBehavior::Ok => Ok(st.dev_settings_json.clone()),
            RpcBehavior::Fail => Err(zbus::fdo::Error::Failed("dev fail".into())),
        }
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.profile_calls += 1;
        match st.profile_behavior {
            RpcBehavior::Ok => Ok(st.profile_json.clone()),
            RpcBehavior::Fail => Err(zbus::fdo::Error::Failed("profile fail".into())),
        }
    }

    #[zbus(name = "GetLightbarSettingsJSON")]
    async fn get_lightbar_settings_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.lightbar_settings_calls += 1;
        match st.lightbar_behavior {
            RpcBehavior::Ok => Ok(st.lightbar_json.clone()),
            RpcBehavior::Fail => Err(zbus::fdo::Error::Failed("lb fail".into())),
        }
    }

    #[zbus(name = "GetDriverHealthJSON")]
    async fn get_driver_health_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.health_calls += 1;
        if st.health_access_denied {
            return Err(zbus::fdo::Error::AccessDenied("denied".into()));
        }
        Ok(r#"{"healthy":true}"#.to_string())
    }

    #[zbus(name = "TriggerLightbarNotification")]
    async fn trigger_lightbar_notification(&self, _dnd: bool) -> zbus::fdo::Result<bool> {
        let behavior = {
            let mut st = self.state.lock().unwrap();
            st.lb_notify_calls += 1;
            st.lb_trigger_behavior
        };
        match behavior {
            LbTriggerBehavior::Ok => Ok(true),
            LbTriggerBehavior::UnknownMethod => {
                Err(zbus::fdo::Error::UnknownMethod("legacy daemon".into()))
            }
            LbTriggerBehavior::SleepTimeout => {
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(true)
            }
        }
    }

    #[zbus(name = "TriggerLightbarAnimation")]
    async fn trigger_lightbar_animation(&self, _force: bool) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.lb_anim_calls += 1;
        if st.lb_legacy_fail {
            return Err(zbus::fdo::Error::Failed("legacy anim failed".into()));
        }
        Ok(true)
    }

    #[zbus(signal)]
    async fn profile_changed(
        emitter: &SignalEmitter<'_>,
        profile_id: String,
        keyboard_profile_id: String,
        fan_profile_id: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn power_policy_changed(emitter: &SignalEmitter<'_>, json: String) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn power_device_status_changed(
        emitter: &SignalEmitter<'_>,
        json: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn lightbar_settings_changed(
        emitter: &SignalEmitter<'_>,
        json: String,
    ) -> zbus::Result<()>;
}

#[derive(Clone, Default)]
struct MockLidState {
    closed: bool,
    fail: bool,
    reads: usize,
}

struct MockLogin1 {
    state: Arc<StdMutex<MockLidState>>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl MockLogin1 {
    #[zbus(property)]
    async fn lid_closed(&self) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.reads += 1;
        if st.fail {
            return Err(zbus::fdo::Error::Failed("login1 lid err".into()));
        }
        Ok(st.closed)
    }
}

struct MockUPower {
    state: Arc<StdMutex<MockLidState>>,
}

#[zbus::interface(name = "org.freedesktop.UPower")]
impl MockUPower {
    #[zbus(property)]
    async fn lid_is_closed(&self) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.reads += 1;
        if st.fail {
            return Err(zbus::fdo::Error::Failed("upower lid err".into()));
        }
        Ok(st.closed)
    }
}

#[tokio::test]
async fn session_agent_uncached_and_cached_lightbar_notifications_and_write_timeout() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_wave3_lb");
    let feed_path = tmp.path().join("dbus_monitor.feed");
    let _monitor_guard = create_fake_dbus_monitor(tmp.path(), &feed_path);

    let notif_state = Arc::new(StdMutex::new(MockNotifState {
        inhibited: true,
        next_id: 0,
    }));
    let _notif_conn = zbus::connection::Builder::address(dbus.address.as_str())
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
        .expect("start MockNotifications");

    let enabled_lb_json = r##"{"managed":true,"silent_mode":false,"power_settings":{"ac":{"enabled":true,"brightnessVal":128,"mode":"pulse","color":"#ff0000"}},"lid_logo":{"notify_enabled":false}}"##;

    // Start with empty `{}` lightbar_json so state.lightbar_notify stays None (uncached path).
    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"current_mode":"ac","effective_source":"ac"}"#.to_string(),
        profile_json: r#"{"id":"office","display":{"refreshRate":60}}"#.to_string(),
        dev_settings_json: r#"{"lidDisplayAction":"none"}"#.to_string(),
        lightbar_json: "{}".to_string(),
        ..Default::default()
    }));
    let svc = "org.test.uccd.sa.wave3.lb";
    let uccd_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name(svc)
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
        .expect("start MockUccd");

    let path_env = format!(
        "{}:{}",
        tmp.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "400")
        .env("UCC_DBUS_WRITE_TIMEOUT_MS", "200")
        .env("UCC_HEALTH_POLL_MS", "500")
        .env("RUST_LOG", "ucc_session_agent=debug")
        .env("PATH", &path_env)
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("KDE_SESSION_VERSION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");
    let stdout = agent.stdout.take().expect("piped agent stdout");
    let (log_tx, mut log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = log_tx.send(line);
        }
    });

    // Wait for initial seed to complete.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while uccd_state.lock().unwrap().lightbar_settings_calls == 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        uccd_state.lock().unwrap().lightbar_settings_calls > 0,
        "timed out waiting for initial GetLightbarSettingsJSON seed call"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 1. Uncached path + DND inhibited (lines 2739-2740, 2743-2744).
    {
        let mut st = uccd_state.lock().unwrap();
        st.lightbar_json = enabled_lb_json.to_string();
    }
    let lb_calls_before = uccd_state.lock().unwrap().lightbar_settings_calls;
    append_external_notify_event(&feed_path, 101);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_settings_calls <= lb_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        uccd_state.lock().unwrap().lightbar_settings_calls > lb_calls_before,
        "timed out waiting for uncached GetLightbarSettingsJSON call"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        uccd_state.lock().unwrap().lb_notify_calls,
        0,
        "inhibited notification should skip TriggerLightbarNotification"
    );

    // 2. Uncached path + GetLightbarSettingsJSON & GetPowerPolicyJSON failing (lines 2727, 2734).
    notif_state.lock().unwrap().inhibited = false;
    {
        let mut st = uccd_state.lock().unwrap();
        st.lightbar_behavior = RpcBehavior::Fail;
        st.policy_behavior = RpcBehavior::Fail;
    }
    let lb_calls_before = uccd_state.lock().unwrap().lightbar_settings_calls;
    append_external_notify_event(&feed_path, 102);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_settings_calls <= lb_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        uccd_state.lock().unwrap().lightbar_settings_calls > lb_calls_before,
        "timed out waiting for failing GetLightbarSettingsJSON call"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 3. Uncached path + UnknownMethod + legacy TriggerLightbarAnimation failure (line 2767).
    {
        let mut st = uccd_state.lock().unwrap();
        st.lightbar_behavior = RpcBehavior::Ok;
        st.policy_behavior = RpcBehavior::Ok;
        st.lb_trigger_behavior = LbTriggerBehavior::UnknownMethod;
        st.lb_legacy_fail = true;
    }
    append_external_notify_event(&feed_path, 103);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lb_anim_calls == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(uccd_state.lock().unwrap().lb_anim_calls >= 1);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 4. Uncached path + TriggerLightbarNotification Ok(true) (line 2773).
    {
        let mut st = uccd_state.lock().unwrap();
        st.lb_trigger_behavior = LbTriggerBehavior::Ok;
    }
    let notify_before = uccd_state.lock().unwrap().lb_notify_calls;
    append_external_notify_event(&feed_path, 104);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lb_notify_calls <= notify_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        uccd_state.lock().unwrap().lb_notify_calls > notify_before,
        "timed out waiting for TriggerLightbarNotification Ok(true) call"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 5. Write RPC timeout on TriggerLightbarNotification (line 864).
    {
        let mut st = uccd_state.lock().unwrap();
        st.lb_trigger_behavior = LbTriggerBehavior::SleepTimeout;
    }
    let notify_before = uccd_state.lock().unwrap().lb_notify_calls;
    append_external_notify_event(&feed_path, 105);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lb_notify_calls <= notify_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        uccd_state.lock().unwrap().lb_notify_calls > notify_before,
        "timed out waiting for TriggerLightbarNotification SleepTimeout call"
    );
    // Wait past UCC_DBUS_WRITE_TIMEOUT_MS (200ms) so timeout fires.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 6. Populate cached state.lightbar_notify via LightbarSettingsChanged signal, then hit
    // cached legacy TriggerLightbarAnimation failure (line 2697).
    {
        let mut st = uccd_state.lock().unwrap();
        st.lb_trigger_behavior = LbTriggerBehavior::UnknownMethod;
        st.lb_legacy_fail = true;
    }
    let iface = uccd_conn
        .object_server()
        .interface::<_, MockUccd>("/com/uniwill/uccd")
        .await
        .expect("uccd iface");
    while log_rx.try_recv().is_ok() {}
    MockUccd::lightbar_settings_changed(iface.signal_emitter(), enabled_lb_json.to_string())
        .await
        .expect("emit LightbarSettingsChanged");
    let sig_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut applied_signal = false;
    while tokio::time::Instant::now() < sig_deadline {
        let rem = sig_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, log_rx.recv()).await {
            Ok(Some(line)) if line.contains("Applied LightbarSettingsChanged") => {
                applied_signal = true;
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert!(
        applied_signal,
        "timed out waiting for Applied LightbarSettingsChanged log"
    );

    let lb_calls_before_cached = uccd_state.lock().unwrap().lightbar_settings_calls;
    let anim_before = uccd_state.lock().unwrap().lb_anim_calls;
    append_external_notify_event(&feed_path, 106);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lb_anim_calls <= anim_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(uccd_state.lock().unwrap().lb_anim_calls > anim_before);
    assert_eq!(
        uccd_state.lock().unwrap().lightbar_settings_calls,
        lb_calls_before_cached,
        "event 106 should use cached lightbar settings after LightbarSettingsChanged"
    );

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "agent should exit cleanly on SIGTERM");
}

#[tokio::test]
async fn session_agent_state_tick_errors_health_access_denied_and_requested_hz_changes() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_wave3_state");

    // Start with refreshRate=144 (hits initial seed requested_hz change at lines 996-997),
    // and GetDriverHealthJSON returning AccessDenied (hits line 2166).
    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"current_mode":"ac","effective_source":"ac"}"#.to_string(),
        profile_json: r#"{"id":"gaming","display":{"useRefRate":true,"refreshRate":144}}"#
            .to_string(),
        dev_settings_json: r#"{"lidDisplayAction":"none"}"#.to_string(),
        lightbar_json: "{}".to_string(),
        health_access_denied: true,
        ..Default::default()
    }));
    let svc = "org.test.uccd.sa.wave3.state";
    let uccd_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name(svc)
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
        .expect("start MockUccd");

    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "400")
        .env("UCC_HEALTH_POLL_MS", "200")
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("KDE_SESSION_VERSION")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    // Wait for initial seed and at least 2 AccessDenied health polls (connection must stay alive).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while uccd_state.lock().unwrap().health_calls < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(uccd_state.lock().unwrap().health_calls >= 2);

    // Emit ProfileChanged with new refreshRate=60 -> hits lines 2369-2376 when state_tick or
    // signal handler refreshes profile.
    {
        let mut st = uccd_state.lock().unwrap();
        st.profile_json = r#"{"id":"office","display":{"refreshRate":60}}"#.to_string();
    }
    let iface = uccd_conn
        .object_server()
        .interface::<_, MockUccd>("/com/uniwill/uccd")
        .await
        .expect("uccd iface");
    let prof_before = uccd_state.lock().unwrap().profile_calls;
    MockUccd::profile_changed(
        iface.signal_emitter(),
        "office".to_string(),
        String::new(),
        String::new(),
    )
    .await
    .expect("emit ProfileChanged");

    // Wait for profile refresh to observe the new 60 Hz rate.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while uccd_state.lock().unwrap().profile_calls <= prof_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        uccd_state.lock().unwrap().profile_calls > prof_before,
        "timed out waiting for profile refresh after ProfileChanged"
    );

    // Now mark all 4 state endpoints as failing and emit invalid/empty signals so dirty flags
    // are set and state_tick hits the Err arms (lines 2358, 2381, 2393, 2405).
    {
        let mut st = uccd_state.lock().unwrap();
        st.policy_behavior = RpcBehavior::Fail;
        st.profile_behavior = RpcBehavior::Fail;
        st.dev_behavior = RpcBehavior::Fail;
        st.lightbar_behavior = RpcBehavior::Fail;
    }
    let (pol_b, prof_b, dev_b, lb_b) = {
        let st = uccd_state.lock().unwrap();
        (
            st.policy_calls,
            st.profile_calls,
            st.dev_calls,
            st.lightbar_settings_calls,
        )
    };
    let emitter = iface.signal_emitter();
    let _ = MockUccd::power_policy_changed(emitter, "{}".to_string()).await;
    let _ =
        MockUccd::profile_changed(emitter, "bad".to_string(), String::new(), String::new()).await;
    let _ = MockUccd::power_device_status_changed(emitter, "{}".to_string()).await;
    let _ = MockUccd::lightbar_settings_changed(emitter, "{}".to_string()).await;

    // Wait for state_tick (runs every 5s) to poll the dirty endpoints while they return Err.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let all_polled = {
            let st = uccd_state.lock().unwrap();
            st.policy_calls > pol_b
                && st.profile_calls > prof_b
                && st.dev_calls > dev_b
                && st.lightbar_settings_calls > lb_b
        };
        if all_polled {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for dirty state_tick error polls"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "agent should exit cleanly on SIGTERM");
}

#[tokio::test]
async fn session_agent_lid_login1_late_activation_and_upower_error_paths() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_wave3_lid");

    // Start both login1 and UPower failing initial lid reads so login1_active=false and lid_seeded=false.
    let login1_state = Arc::new(StdMutex::new(MockLidState {
        closed: false,
        fail: true,
        reads: 0,
    }));
    let login1_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/login1",
            MockLogin1 {
                state: Arc::clone(&login1_state),
            },
        )
        .unwrap()
        .build()
        .await
        .expect("start MockLogin1");

    let upower_state = Arc::new(StdMutex::new(MockLidState {
        closed: false,
        fail: true,
        reads: 0,
    }));
    let upower_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name("org.freedesktop.UPower")
        .unwrap()
        .serve_at(
            "/org/freedesktop/UPower",
            MockUPower {
                state: Arc::clone(&upower_state),
            },
        )
        .unwrap()
        .build()
        .await
        .expect("start MockUPower");

    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("UCCD_DBUS_SERVICE", "org.test.uccd.sa.wave3.lid.absent")
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "300")
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("KDE_SESSION_VERSION")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    // Wait for initial lid probes on both login1 and UPower.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while upower_state.lock().unwrap().reads == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        upower_state.lock().unwrap().reads > 0,
        "timed out waiting for initial UPower lid probe"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let upower_iface = upower_conn
        .object_server()
        .interface::<_, MockUPower>("/org/freedesktop/UPower")
        .await
        .expect("upower iface");
    let login1_iface = login1_conn
        .object_server()
        .interface::<_, MockLogin1>("/org/freedesktop/login1")
        .await
        .expect("login1 iface");

    // 1. UPower property change while failing -> hits line 2585.
    let upower_reads_before = upower_state.lock().unwrap().reads;
    zbus::fdo::Properties::properties_changed(
        upower_iface.signal_emitter(),
        zbus::names::InterfaceName::from_static_str_unchecked("org.freedesktop.UPower"),
        std::collections::HashMap::new(),
        std::borrow::Cow::Borrowed(&["LidIsClosed"]),
    )
    .await
    .expect("invalidate UPower LidIsClosed while failing");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while upower_state.lock().unwrap().reads <= upower_reads_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        upower_state.lock().unwrap().reads > upower_reads_before,
        "timed out waiting for failing UPower lid read (reads={}, before={})",
        upower_state.lock().unwrap().reads,
        upower_reads_before
    );

    // 2. UPower property change succeeding while !lid_seeded -> hits lines 2579-2580.
    upower_state.lock().unwrap().fail = false;
    upower_state.lock().unwrap().closed = false;
    let upower_reads_before = upower_state.lock().unwrap().reads;
    upower_iface
        .get()
        .await
        .lid_is_closed_changed(upower_iface.signal_emitter())
        .await
        .expect("emit UPower LidIsClosed changed");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while upower_state.lock().unwrap().reads <= upower_reads_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        upower_state.lock().unwrap().reads > upower_reads_before,
        "timed out waiting for succeeding UPower lid read (reads={}, before={})",
        upower_state.lock().unwrap().reads,
        upower_reads_before
    );

    // 3. login1 property change while failing -> hits line 2566.
    let login1_reads_before = login1_state.lock().unwrap().reads;
    zbus::fdo::Properties::properties_changed(
        login1_iface.signal_emitter(),
        zbus::names::InterfaceName::from_static_str_unchecked("org.freedesktop.login1.Manager"),
        std::collections::HashMap::new(),
        std::borrow::Cow::Borrowed(&["LidClosed"]),
    )
    .await
    .expect("invalidate login1 LidClosed while failing");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while login1_state.lock().unwrap().reads <= login1_reads_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        login1_state.lock().unwrap().reads > login1_reads_before,
        "timed out waiting for failing login1 lid read (reads={}, before={})",
        login1_state.lock().unwrap().reads,
        login1_reads_before
    );

    // 4. login1 property change succeeding while !login1_active -> activates login1 and
    // deactivates UPower (hits lines 2556-2557).
    login1_state.lock().unwrap().fail = false;
    login1_state.lock().unwrap().closed = true;
    let reads_before = login1_state.lock().unwrap().reads;
    let _ = login1_iface
        .get()
        .await
        .lid_closed_changed(login1_iface.signal_emitter())
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while login1_state.lock().unwrap().reads <= reads_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        login1_state.lock().unwrap().reads > reads_before,
        "timed out waiting for login1 late-activation lid read (reads={}, before={})",
        login1_state.lock().unwrap().reads,
        reads_before
    );

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "agent should exit cleanly on SIGTERM");
}

#[tokio::test]
async fn session_agent_refresh_backend_queues_concurrent_checks_with_fake_compositor() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_wave3_refresh");

    // Create a slow fake kscreen-doctor so a second schedule_refresh_check arrives while the
    // first refresh_task is still in flight (hits line 507: refresh_queued = true).
    let marker = tmp.path().join("kscreen_calls.log");
    let fake_kscreen = tmp.path().join("kscreen-doctor");
    fs::write(
        &fake_kscreen,
        format!(
            "#!/bin/sh\necho call >> \"{}\"\nsleep 0.25\necho '{{}}'\n",
            marker.display()
        ),
    )
    .expect("write fake kscreen-doctor");
    fs::set_permissions(&fake_kscreen, fs::Permissions::from_mode(0o755)).expect("chmod");

    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"current_mode":"ac","effective_source":"ac"}"#.to_string(),
        profile_json: r#"{"id":"gaming","display":{"useRefRate":true,"refreshRate":144}}"#
            .to_string(),
        dev_settings_json: r#"{"lidDisplayAction":"none"}"#.to_string(),
        lightbar_json: "{}".to_string(),
        ..Default::default()
    }));
    let svc = "org.test.uccd.sa.wave3.refresh";
    let uccd_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name(svc)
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
        .expect("start MockUccd");

    let path_env = format!(
        "{}:{}",
        tmp.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "400")
        .env("XDG_CURRENT_DESKTOP", "KDE")
        .env("KDE_SESSION_VERSION", "6")
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-session-agent");

    // Wait for first kscreen-doctor invocation from initial seed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while !marker.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        marker.exists(),
        "fake kscreen-doctor should have been invoked"
    );

    // Immediately emit ProfileChanged while kscreen-doctor is still sleeping (250ms) so
    // schedule_refresh_check sees an active refresh_task and sets refresh_queued = true.
    let iface = uccd_conn
        .object_server()
        .interface::<_, MockUccd>("/com/uniwill/uccd")
        .await
        .expect("uccd iface");
    MockUccd::profile_changed(
        iface.signal_emitter(),
        "office".to_string(),
        String::new(),
        String::new(),
    )
    .await
    .expect("emit ProfileChanged");

    // Wait for the queued second refresh check to run as well.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let count = fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .count();
        if count >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected queued second kscreen-doctor invocation; got {count}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let status = terminate_agent(&mut agent).await;
    assert!(status.success(), "agent should exit cleanly on SIGTERM");
}
