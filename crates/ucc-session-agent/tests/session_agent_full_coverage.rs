// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::sync::watch;
use ucc_session_agent::notifications::{notifications_inhibited, NotificationsProxy};
use ucc_session_agent::{DriverAlertAction, DriverAlertState};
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

impl Drop for DbusDaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Default)]
struct MockNotifState {
    inhibited: bool,
    stall_inhibited: bool,
    inhibited_calls: usize,
    next_id: u32,
    notified_summaries: Vec<String>,
    closed_ids: Vec<u32>,
}

struct MockNotifications {
    state: Arc<StdMutex<MockNotifState>>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl MockNotifications {
    #[zbus(property)]
    async fn inhibited(&self) -> bool {
        let (inhibited, stall) = {
            let mut st = self.state.lock().unwrap();
            st.inhibited_calls += 1;
            (st.inhibited, st.stall_inhibited)
        };
        if stall {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        inhibited
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        _app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        summary: String,
        _body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        let mut st = self.state.lock().unwrap();
        st.next_id += 1;
        let id = st.next_id;
        st.notified_summaries.push(summary);
        id
    }

    async fn close_notification(&self, id: u32) {
        self.state.lock().unwrap().closed_ids.push(id);
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

#[derive(Clone, Copy, Default)]
enum LightbarRpcMode {
    #[default]
    Ok,
    UnknownMethod,
    Failed,
}

#[derive(Clone, Copy, Default)]
enum StateRpcMode {
    #[default]
    Ok,
    Empty,
    /// Policy/profile/dev fail while lightbar returns empty `{}` so `any_ok` is true
    /// and all 4 dirty flags are marked for `state_tick` polling.
    PartialDirty,
}

#[derive(Clone, Default)]
struct MockUccdState {
    policy_json: String,
    dev_settings_json: String,
    active_profile_json: String,
    lightbar_json: String,
    state_mode: StateRpcMode,
    health_responses: Vec<Result<String, &'static str>>,
    health_calls: usize,
    policy_calls: usize,
    profile_calls: usize,
    dev_calls: usize,
    lightbar_settings_calls: usize,
    lightbar_mode: LightbarRpcMode,
    lightbar_notify_calls: Vec<bool>,
    lightbar_anim_calls: Vec<bool>,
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
        match st.state_mode {
            StateRpcMode::Ok => Ok(st.policy_json.clone()),
            StateRpcMode::Empty => Ok("{}".to_string()),
            StateRpcMode::PartialDirty => Err(zbus::fdo::Error::Failed("policy err".into())),
        }
    }

    #[zbus(name = "GetPowerDeviceSettingsJSON")]
    async fn get_power_device_settings_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.dev_calls += 1;
        match st.state_mode {
            StateRpcMode::Ok => Ok(st.dev_settings_json.clone()),
            StateRpcMode::Empty => Ok("{}".to_string()),
            StateRpcMode::PartialDirty => Err(zbus::fdo::Error::Failed("dev err".into())),
        }
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.profile_calls += 1;
        match st.state_mode {
            StateRpcMode::Ok => Ok(st.active_profile_json.clone()),
            StateRpcMode::Empty => Ok("{}".to_string()),
            StateRpcMode::PartialDirty => Err(zbus::fdo::Error::Failed("profile err".into())),
        }
    }

    #[zbus(name = "GetLightbarSettingsJSON")]
    async fn get_lightbar_settings_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        st.lightbar_settings_calls += 1;
        match st.state_mode {
            StateRpcMode::Ok => Ok(st.lightbar_json.clone()),
            StateRpcMode::Empty | StateRpcMode::PartialDirty => Ok("{}".to_string()),
        }
    }

    #[zbus(name = "GetDriverHealthJSON")]
    async fn get_driver_health_json(&self) -> zbus::fdo::Result<String> {
        let mut st = self.state.lock().unwrap();
        let idx = st.health_calls;
        st.health_calls += 1;
        if let Some(resp) = st.health_responses.get(idx).cloned() {
            match resp {
                Ok(s) => Ok(s),
                Err("access_denied") => Err(zbus::fdo::Error::AccessDenied("polkit denied".into())),
                Err(msg) => Err(zbus::fdo::Error::Failed(msg.into())),
            }
        } else {
            Ok(r#"{"healthy":true}"#.to_string())
        }
    }

    #[zbus(name = "TriggerLightbarNotification")]
    async fn trigger_lightbar_notification(&self, dnd_active: bool) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.lightbar_notify_calls.push(dnd_active);
        match st.lightbar_mode {
            LightbarRpcMode::Ok => Ok(true),
            LightbarRpcMode::UnknownMethod => {
                Err(zbus::fdo::Error::UnknownMethod("legacy daemon".into()))
            }
            LightbarRpcMode::Failed => Err(zbus::fdo::Error::Failed("lightbar failed".into())),
        }
    }

    #[zbus(name = "TriggerLightbarAnimation")]
    async fn trigger_lightbar_animation(&self, force: bool) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.lightbar_anim_calls.push(force);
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

struct MockUPower {
    lid_is_closed: Arc<StdMutex<bool>>,
    reads: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.freedesktop.UPower")]
impl MockUPower {
    #[zbus(property)]
    async fn lid_is_closed(&self) -> bool {
        self.reads.fetch_add(1, Ordering::SeqCst);
        *self.lid_is_closed.lock().unwrap()
    }
}

struct MockLogin1 {
    lid_closed: Arc<StdMutex<bool>>,
    reads: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl MockLogin1 {
    #[zbus(property)]
    async fn lid_closed(&self) -> bool {
        self.reads.fetch_add(1, Ordering::SeqCst);
        *self.lid_closed.lock().unwrap()
    }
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

#[test]
fn driver_alert_state_on_notification_closed_clears_matching_id_only() {
    let mut state = DriverAlertState::default();
    let (gen, action) = state.evaluate(&json!({"healthy": false, "message": "EC offline"}));
    assert!(matches!(action, DriverAlertAction::Notify(_)));
    assert_eq!(state.on_notify_finished(gen, Some(42)), None);

    // Zero and non-matching IDs leave active notification tracked.
    state.on_notification_closed(0);
    state.on_notification_closed(99);
    // Matching ID clears active_id so recovery does not emit Close(42).
    state.on_notification_closed(42);

    let (_gen2, recover_action) = state.evaluate(&json!({"healthy": true}));
    assert_eq!(recover_action, DriverAlertAction::None);
}

#[tokio::test]
async fn notifications_inhibited_queries_dnd_property_and_respects_shutdown() {
    let dbus = DbusDaemonGuard::spawn().await;
    let notif_state = Arc::new(StdMutex::new(MockNotifState {
        inhibited: true,
        ..Default::default()
    }));
    let _server = zbus::connection::Builder::address(dbus.address.as_str())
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

    let client = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = NotificationsProxy::new(&client).await.unwrap();

    // 1. None proxy -> false
    assert!(!notifications_inhibited(None, None).await);

    // 2. Shutdown already active -> false
    let (shutdown_tx, shutdown_rx) = watch::channel(true);
    assert!(!notifications_inhibited(Some(&proxy), Some(&shutdown_rx)).await);
    shutdown_tx.send_replace(false);

    // 3. Inhibited = true -> true; Inhibited = false -> false
    assert!(notifications_inhibited(Some(&proxy), Some(&shutdown_rx)).await);
    notif_state.lock().unwrap().inhibited = false;
    assert!(!notifications_inhibited(Some(&proxy), Some(&shutdown_rx)).await);

    // 4. Stalled property query cancelled promptly by shutdown signal -> false
    notif_state.lock().unwrap().inhibited = true;
    notif_state.lock().unwrap().stall_inhibited = true;
    let tx_clone = shutdown_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        tx_clone.send_replace(true);
    });
    let res = tokio::time::timeout(
        Duration::from_millis(400),
        notifications_inhibited(Some(&proxy), Some(&shutdown_rx)),
    )
    .await
    .expect("shutdown must cancel stalled Inhibited query");
    assert!(!res);
}

#[tokio::test]
async fn session_agent_lightbar_notification_relay_cached_and_uncached_paths() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_lightbar");
    let feed_path = tmp.path().join("monitor.feed");
    fs::write(&feed_path, "").unwrap();

    let fake_bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let monitor_pid_file = tmp.path().join("dbus-monitor.pid");
    let _monitor_guard = PidGuard(monitor_pid_file.clone());
    let fake_monitor = fake_bin_dir.join("dbus-monitor");
    fs::write(
        &fake_monitor,
        format!(
            "#!/bin/sh\necho $$ > \"{}\"\nexec tail -f -n +1 \"{}\"\n",
            monitor_pid_file.display(),
            feed_path.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_monitor, fs::Permissions::from_mode(0o755)).unwrap();

    let notif_state = Arc::new(StdMutex::new(MockNotifState::default()));
    let _notif_srv = zbus::connection::Builder::address(dbus.address.as_str())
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

    let enabled_lb = json!({
        "managed": true,
        "silent_mode": false,
        "power_settings": {
            "ac": { "enabled": true },
            "bat": { "enabled": false },
            "type_c": { "enabled": false }
        },
        "lid_logo": {
            "notify_enabled": false,
            "silent_mode": false,
            "respect_dnd": true,
            "power_settings": { "ac": { "enabled": false } }
        }
    })
    .to_string();
    let dnd_sensitive_lb = json!({
        "managed": false,
        "silent_mode": false,
        "power_settings": { "ac": { "enabled": false } },
        "lid_logo": {
            "notify_enabled": true,
            "silent_mode": false,
            "respect_dnd": true,
            "power_settings": { "ac": { "enabled": true } }
        }
    })
    .to_string();
    let disabled_lb = json!({
        "managed": false,
        "silent_mode": true,
        "power_settings": { "ac": { "enabled": false } },
        "lid_logo": { "notify_enabled": false }
    })
    .to_string();

    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"current_mode":"ac","effective_source":"ac"}"#.to_string(),
        dev_settings_json: r#"{"lidCloseAction":"ignore"}"#.to_string(),
        active_profile_json: r#"{"id":"office","name":"Office","display":{"refreshRate":60}}"#
            .to_string(),
        lightbar_json: enabled_lb.clone(),
        ..Default::default()
    }));

    let svc = "org.test.uccd.sa.lightbar";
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
        .unwrap();
    let uccd_iface = uccd_conn
        .object_server()
        .interface::<_, MockUccd>("/com/uniwill/uccd")
        .await
        .unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_HEALTH_POLL_MS", "30000")
        .env("UCC_DBUS_TIMEOUT_MS", "1500")
        .env("RUST_LOG", "ucc_session_agent=debug")
        .env("PATH", format!("{}:{orig_path}", fake_bin_dir.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let agent_stdout = agent.stdout.take().unwrap();
    let (log_tx, mut stderr_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(agent_stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = log_tx.send(line);
        }
    });
    async fn wait_for_log(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>, needle: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for agent log: {needle}"
            );
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(line)) if line.contains(needle) => return,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("agent stdout closed before log: {needle}"),
                Err(_) => panic!("timed out waiting for agent log: {needle}"),
            }
        }
    }

    // Wait for initial hydration to complete.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while uccd_state.lock().unwrap().lightbar_settings_calls == 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(uccd_state.lock().unwrap().lightbar_settings_calls > 0);
    let monitor_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !monitor_pid_file.exists() && tokio::time::Instant::now() < monitor_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(monitor_pid_file.exists(), "fake dbus-monitor never started");

    // 1. Cached path: Success
    append_external_notify_event(&feed_path, 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_notify_calls.is_empty()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        uccd_state.lock().unwrap().lightbar_notify_calls,
        vec![false]
    );

    // 2. Cached path: UnknownMethod -> falls back to TriggerLightbarAnimation(false)
    uccd_state.lock().unwrap().lightbar_mode = LightbarRpcMode::UnknownMethod;
    // Exceed NotificationMonitorParser's 100ms DEBOUNCE_WINDOW and allow previous lightbar_task to finish.
    tokio::time::sleep(Duration::from_millis(160)).await;
    append_external_notify_event(&feed_path, 2);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_anim_calls.is_empty()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(uccd_state.lock().unwrap().lightbar_anim_calls, vec![false]);

    // 3. Cached path: Failed RPC -> logs warning without panicking
    uccd_state.lock().unwrap().lightbar_mode = LightbarRpcMode::Failed;
    // Exceed NotificationMonitorParser's 100ms DEBOUNCE_WINDOW and allow previous lightbar_task to finish.
    tokio::time::sleep(Duration::from_millis(160)).await;
    append_external_notify_event(&feed_path, 3);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_notify_calls.len() < 3
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(uccd_state.lock().unwrap().lightbar_notify_calls.len(), 3);

    // 4. Cached path: DND inhibited suppresses lid-logo-only lightbar notification
    while stderr_rx.try_recv().is_ok() {}
    MockUccd::lightbar_settings_changed(uccd_iface.signal_emitter(), dnd_sensitive_lb)
        .await
        .unwrap();
    notif_state.lock().unwrap().inhibited = true;
    let prev_inhibited_calls = notif_state.lock().unwrap().inhibited_calls;
    wait_for_log(&mut stderr_rx, "Applied LightbarSettingsChanged").await;
    // Exceed NotificationMonitorParser's 100ms DEBOUNCE_WINDOW and allow previous lightbar_task to finish.
    tokio::time::sleep(Duration::from_millis(160)).await;
    append_external_notify_event(&feed_path, 4);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while notif_state.lock().unwrap().inhibited_calls <= prev_inhibited_calls
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        notif_state.lock().unwrap().inhibited_calls > prev_inhibited_calls,
        "expected DND-inhibited lightbar notification check for event 4"
    );
    assert_eq!(uccd_state.lock().unwrap().lightbar_notify_calls.len(), 3);

    // 5. Cached path: disabled for mode skips immediately (verified again after FIFO event 6 below)
    while stderr_rx.try_recv().is_ok() {}
    MockUccd::lightbar_settings_changed(uccd_iface.signal_emitter(), disabled_lb)
        .await
        .unwrap();
    notif_state.lock().unwrap().inhibited = false;
    wait_for_log(&mut stderr_rx, "Applied LightbarSettingsChanged").await;
    // Exceed NotificationMonitorParser's 100ms DEBOUNCE_WINDOW and allow previous lightbar_task to finish.
    tokio::time::sleep(Duration::from_millis(160)).await;
    append_external_notify_event(&feed_path, 5);
    wait_for_log(
        &mut stderr_rx,
        "Skipping lightbar notification (disabled for current power mode)",
    )
    .await;

    // 6. Uncached path: clear cached_ctx via empty PowerPolicyChanged + LightbarSettingsChanged
    MockUccd::power_policy_changed(uccd_iface.signal_emitter(), "{}".to_string())
        .await
        .unwrap();
    wait_for_log(&mut stderr_rx, "Applied PowerPolicyChanged").await;
    MockUccd::lightbar_settings_changed(uccd_iface.signal_emitter(), "{}".to_string())
        .await
        .unwrap();
    wait_for_log(&mut stderr_rx, "Applied LightbarSettingsChanged").await;

    // 6a. Uncached path with UnknownMethod -> fallback to TriggerLightbarAnimation(false)
    uccd_state.lock().unwrap().lightbar_json = enabled_lb;
    uccd_state.lock().unwrap().lightbar_mode = LightbarRpcMode::UnknownMethod;
    // Exceed NotificationMonitorParser's 100ms DEBOUNCE_WINDOW and allow previous lightbar_task to finish.
    tokio::time::sleep(Duration::from_millis(160)).await;
    append_external_notify_event(&feed_path, 6);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_anim_calls.len() < 2
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        uccd_state.lock().unwrap().lightbar_anim_calls,
        vec![false, false]
    );
    assert_eq!(uccd_state.lock().unwrap().lightbar_notify_calls.len(), 4);

    // 6b. Uncached path with Failed RPC
    uccd_state.lock().unwrap().lightbar_mode = LightbarRpcMode::Failed;
    // Exceed NotificationMonitorParser's 100ms DEBOUNCE_WINDOW and allow previous lightbar_task to finish.
    tokio::time::sleep(Duration::from_millis(160)).await;
    append_external_notify_event(&feed_path, 7);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while uccd_state.lock().unwrap().lightbar_notify_calls.len() < 5
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        uccd_state.lock().unwrap().lightbar_notify_calls.len() >= 5,
        "timed out waiting for 5th TriggerLightbarNotification call (got {})",
        uccd_state.lock().unwrap().lightbar_notify_calls.len()
    );

    // Exit cleanly via SIGINT
    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), agent.wait())
        .await
        .expect("session agent must exit cleanly on SIGINT")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn session_agent_dirty_state_polling_health_errors_and_notification_closed() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_dirty");

    let notif_state = Arc::new(StdMutex::new(MockNotifState::default()));
    let notif_conn = zbus::connection::Builder::address(dbus.address.as_str())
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
    let notif_iface = notif_conn
        .object_server()
        .interface::<_, MockNotifications>("/org/freedesktop/Notifications")
        .await
        .unwrap();

    let uccd_state = Arc::new(StdMutex::new(MockUccdState {
        policy_json: r#"{"current_mode":"bat","effective_source":"battery"}"#.to_string(),
        dev_settings_json: r#"{"lidCloseAction":"ignore"}"#.to_string(),
        active_profile_json: r#"{"id":"gaming","name":"Gaming","display":{"refreshRate":144}}"#
            .to_string(),
        lightbar_json: r#"{"managed":false}"#.to_string(),
        // PartialDirty: policy/profile/dev fail while lightbar returns {} so any_ok is true
        // and all 4 dirty flags are set for state_tick!
        state_mode: StateRpcMode::PartialDirty,
        health_responses: vec![
            Err("access_denied"),
            Ok("{}".to_string()),
            Ok(r#"{"healthy":false,"message":"EC sensor fault"}"#.to_string()),
            Ok(r#"{"healthy":true}"#.to_string()),
        ],
        ..Default::default()
    }));

    let svc = "org.test.uccd.sa.dirty";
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
        .unwrap();
    let uccd_iface = uccd_conn
        .object_server()
        .interface::<_, MockUccd>("/com/uniwill/uccd")
        .await
        .unwrap();

    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_HEALTH_POLL_MS", "200")
        .env("UCC_DBUS_TIMEOUT_MS", "1500")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Wait for initial hydrate (PartialDirty) and 3 health polls (AccessDenied, {}, unhealthy->Notify).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while notif_state.lock().unwrap().notified_summaries.is_empty()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        notif_state
            .lock()
            .unwrap()
            .notified_summaries
            .iter()
            .any(|s| s.contains("UCC Driver Alert")),
        "expected driver alert notification after AccessDenied + empty health polls"
    );

    // Emit NotificationClosed for id=1 -> exercises driver_alert.on_notification_closed(1).
    MockNotifications::notification_closed(notif_iface.signal_emitter(), 1, 2)
        .await
        .unwrap();

    // Switch state RPCs to Ok and wait for the 5s state_tick to hydrate all 4 dirty flags.
    uccd_state.lock().unwrap().state_mode = StateRpcMode::Ok;
    let calls_before = uccd_state.lock().unwrap().profile_calls;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
    while uccd_state.lock().unwrap().profile_calls <= calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(uccd_state.lock().unwrap().profile_calls > calls_before);

    // Emit ProfileChanged and PowerDeviceStatusChanged with valid JSON, then empty JSON.
    let (prev_prof, prev_dev) = {
        let st = uccd_state.lock().unwrap();
        (st.profile_calls, st.dev_calls)
    };
    MockUccd::profile_changed(
        uccd_iface.signal_emitter(),
        "gaming".into(),
        "".into(),
        "".into(),
    )
    .await
    .unwrap();
    MockUccd::power_device_status_changed(uccd_iface.signal_emitter(), "{}".into())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while {
        let st = uccd_state.lock().unwrap();
        st.profile_calls <= prev_prof || st.dev_calls <= prev_dev
    } && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let st = uccd_state.lock().unwrap();
        assert!(st.profile_calls > prev_prof, "expected ProfileChanged RPC");
        assert!(
            st.dev_calls > prev_dev,
            "expected PowerDeviceStatusChanged RPC"
        );
    }

    uccd_state.lock().unwrap().state_mode = StateRpcMode::Empty;
    let (prev_prof, prev_dev) = {
        let st = uccd_state.lock().unwrap();
        (st.profile_calls, st.dev_calls)
    };
    MockUccd::profile_changed(
        uccd_iface.signal_emitter(),
        "gaming".into(),
        "".into(),
        "".into(),
    )
    .await
    .unwrap();
    MockUccd::power_device_status_changed(uccd_iface.signal_emitter(), "{}".into())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while {
        let st = uccd_state.lock().unwrap();
        st.profile_calls <= prev_prof || st.dev_calls <= prev_dev
    } && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let st = uccd_state.lock().unwrap();
        assert!(
            st.profile_calls > prev_prof,
            "expected ProfileChanged RPC (empty)"
        );
        assert!(
            st.dev_calls > prev_dev,
            "expected PowerDeviceStatusChanged RPC (empty)"
        );
    }

    // Exit cleanly via SIGHUP
    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGHUP).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), agent.wait())
        .await
        .expect("session agent must exit cleanly on SIGHUP")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn session_agent_upower_and_login1_lid_property_streams() {
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_sa_lid");

    // 1. Register UPower FIRST (login1 absent) so session agent subscribes to UPower LidIsClosed.
    let upower_lid = Arc::new(StdMutex::new(false));
    let upower_reads = Arc::new(AtomicUsize::new(0));
    let upower_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name("org.freedesktop.UPower")
        .unwrap()
        .serve_at(
            "/org/freedesktop/UPower",
            MockUPower {
                lid_is_closed: Arc::clone(&upower_lid),
                reads: Arc::clone(&upower_reads),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let upower_iface = upower_conn
        .object_server()
        .interface::<_, MockUPower>("/org/freedesktop/UPower")
        .await
        .unwrap();

    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SERVICE", "org.test.uccd.sa.lid.absent")
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_HEALTH_POLL_MS", "30000")
        .env("UCC_DBUS_TIMEOUT_MS", "1000")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Wait for initial UPower LidIsClosed seed read from the agent.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while upower_reads.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        upower_reads.load(Ordering::SeqCst) > 0,
        "timed out waiting for initial UPower LidIsClosed read"
    );

    // Emit UPower LidIsClosed property changes (false -> seeds, true -> schedules lid check).
    let reads_before_false = upower_reads.load(Ordering::SeqCst);
    upower_iface
        .get()
        .await
        .lid_is_closed_changed(upower_iface.signal_emitter())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while upower_reads.load(Ordering::SeqCst) <= reads_before_false
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        upower_reads.load(Ordering::SeqCst) > reads_before_false,
        "UPower LidIsClosed=false signal must be read/emitted"
    );

    let reads_before_true = upower_reads.load(Ordering::SeqCst);
    *upower_lid.lock().unwrap() = true;
    upower_iface
        .get()
        .await
        .lid_is_closed_changed(upower_iface.signal_emitter())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while upower_reads.load(Ordering::SeqCst) <= reads_before_true
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        upower_reads.load(Ordering::SeqCst) > reads_before_true,
        "UPower LidIsClosed=true signal must be read/emitted"
    );

    // 2. Now register login1 and wait for the agent to discover it and read LidClosed,
    //    then emit LidClosed property change -> activates login1 and deactivates UPower.
    let login1_lid = Arc::new(StdMutex::new(false));
    let login1_reads = Arc::new(AtomicUsize::new(0));
    let login1_conn = zbus::connection::Builder::address(dbus.address.as_str())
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
    let login1_iface = login1_conn
        .object_server()
        .interface::<_, MockLogin1>("/org/freedesktop/login1")
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while login1_reads.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        login1_reads.load(Ordering::SeqCst) > 0,
        "timed out waiting for agent to discover login1 and read LidClosed"
    );

    let login1_reads_before = login1_reads.load(Ordering::SeqCst);
    *login1_lid.lock().unwrap() = true;
    login1_iface
        .get()
        .await
        .lid_closed_changed(login1_iface.signal_emitter())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while login1_reads.load(Ordering::SeqCst) <= login1_reads_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        login1_reads.load(Ordering::SeqCst) > login1_reads_before,
        "login1 LidClosed=true property change must increment login1 reads"
    );

    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), agent.wait())
        .await
        .expect("session agent must exit cleanly on SIGTERM")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn session_agent_handles_unreachable_session_bus_gracefully() {
    let tmp = TempDirGuard::new("ucc_sa_nobus");
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let mut agent = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-session-agent"))
        .env("XDG_RUNTIME_DIR", tmp.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/ucc_session_agent_test_bus",
        )
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_LID_BUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "300")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let lock_path = tmp.path().join("ucc-session-agent.lock");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !lock_path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        lock_path.exists(),
        "expected lockfile after shutdown watch setup"
    );
    let pid = nix::unistd::Pid::from_raw(agent.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), agent.wait())
        .await
        .expect("session agent must exit cleanly on SIGTERM with unreachable bus")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}
