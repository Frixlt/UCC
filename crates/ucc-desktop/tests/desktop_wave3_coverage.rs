// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Wave 3 deterministic integration tests for `ucc-desktop` (`ucc-desktop-tray`) covering:
//! - Session D-Bus startup connect timeout (exit code 2).
//! - Singleton bus name (`com.uniwill.UccDesktopTray`) already owned clean exit (exit code 0).
//! - Late `com.uniwill.uccd` D-Bus owner appearance after tray startup (owner-stream reconnect).
//! - Disconnect error handling (`mark_disconnected!`) on Fan Auto/Max and Water Cooler toggles.
//! - `SelectProfile` mid-flight profile list removal triggering resync.
//! - `OpenGui` failure handling when no GUI D-Bus service or binary is available.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};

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

#[derive(Clone, Default)]
struct MockUccdState {
    profiles_json: String,
    settings_json: String,
    active_id: String,
    fan_temp_curves: bool,
    wc_enabled: bool,
    wc_connected: bool,
    disconnect_fan: bool,
    disconnect_wc: bool,
    drop_gaming_mid_flight: bool,
    fan_calls: u32,
    wc_calls: u32,
    profile_calls: Vec<String>,
}

struct MockUccd {
    state: Arc<StdMutex<MockUccdState>>,
}

#[zbus::interface(name = "com.uniwill.uccd")]
impl MockUccd {
    #[zbus(name = "GetDefaultProfilesJSON")]
    async fn get_default_profiles_json(&self) -> String {
        self.state.lock().unwrap().profiles_json.clone()
    }

    #[zbus(name = "GetCustomProfilesJSON")]
    async fn get_custom_profiles_json(&self) -> String {
        "[]".to_string()
    }

    #[zbus(name = "GetSettingsJSON")]
    async fn get_settings_json(&self) -> String {
        self.state.lock().unwrap().settings_json.clone()
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> String {
        let id = self.state.lock().unwrap().active_id.clone();
        format!(r#"{{"id":"{id}","name":"Active"}}"#)
    }

    #[zbus(name = "GetWaterCoolerSupported")]
    async fn get_water_cooler_supported(&self) -> bool {
        true
    }

    #[zbus(name = "GetWaterCoolerAvailable")]
    async fn get_water_cooler_available(&self) -> bool {
        true
    }

    #[zbus(name = "IsWaterCoolerEnabled")]
    async fn is_water_cooler_enabled(&self) -> bool {
        self.state.lock().unwrap().wc_enabled
    }

    #[zbus(name = "GetWaterCoolerConnected")]
    async fn get_water_cooler_connected(&self) -> bool {
        self.state.lock().unwrap().wc_connected
    }

    #[zbus(name = "HasTemporaryFanCurves")]
    async fn has_temporary_fan_curves(&self) -> bool {
        self.state.lock().unwrap().fan_temp_curves
    }

    #[zbus(name = "SetActiveProfile")]
    async fn set_active_profile(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        id: String,
    ) -> zbus::fdo::Result<bool> {
        let drop_mid = {
            let mut st = self.state.lock().unwrap();
            st.profile_calls.push(id.clone());
            if st.drop_gaming_mid_flight && id == "gaming" {
                st.profiles_json = r#"[{"id":"office","name":"Office"}]"#.to_string();
                st.settings_json =
                    r#"{"stateMap":{"power_ac":"office","power_bat":"office"}}"#.to_string();
                true
            } else {
                st.active_id = id;
                false
            }
        };
        if drop_mid {
            // Notify tray of profile list change while SetActiveProfile is still in flight so
            // state.profile_ids no longer contains "gaming" when SetActiveProfile returns Ok(true).
            let _ = Self::profile_changed(&emitter, "office").await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(true)
    }

    #[zbus(name = "ApplyFanProfiles")]
    async fn apply_fan_profiles(&self, _json: String) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.fan_calls += 1;
        if st.disconnect_fan {
            return Err(zbus::fdo::Error::Disconnected("fan bus lost".into()));
        }
        st.fan_temp_curves = true;
        Ok(true)
    }

    #[zbus(name = "RevertFanProfiles")]
    async fn revert_fan_profiles(&self) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.fan_calls += 1;
        if st.disconnect_fan {
            return Err(zbus::fdo::Error::Disconnected("fan bus lost".into()));
        }
        st.fan_temp_curves = false;
        Ok(true)
    }

    #[zbus(name = "EnableWaterCooler")]
    async fn enable_water_cooler(&self, enabled: bool) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.wc_calls += 1;
        if st.disconnect_wc {
            return Err(zbus::fdo::Error::Disconnected("wc bus lost".into()));
        }
        st.wc_enabled = enabled;
        Ok(true)
    }

    #[zbus(signal, name = "ProfileChanged")]
    async fn profile_changed(emitter: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;
}

async fn wait_for_bus_name_prefix(
    conn: &zbus::Connection,
    prefix: &str,
    timeout: Duration,
) -> String {
    let dbus_proxy = zbus::fdo::DBusProxy::new(conn).await.unwrap();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(names) = dbus_proxy.list_names().await {
            if let Some(found) = names.into_iter().find(|n| n.as_str().starts_with(prefix)) {
                return found.to_string();
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for bus name starting with {prefix}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

type DbusMenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn collect_visible_menu_labels(item: &DbusMenuItem, out: &mut Vec<(i32, String)>) {
    let is_hidden = item
        .1
        .get("visible")
        .and_then(|v| bool::try_from(v).ok())
        .is_some_and(|vis| !vis);
    if is_hidden {
        return;
    }
    if let Some(label_val) = item.1.get("label") {
        if let Ok(label) = <&str>::try_from(label_val) {
            out.push((item.0, label.to_string()));
        }
    }
    for child in &item.2 {
        if let Ok(child_item) = DbusMenuItem::try_from(child.try_clone().unwrap()) {
            collect_visible_menu_labels(&child_item, out);
        }
    }
}

async fn get_visible_tray_menu_items(
    conn: &zbus::Connection,
    sni_name: &str,
) -> Vec<(i32, String)> {
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(conn)
        .destination(sni_name)
        .unwrap()
        .path("/MenuBar")
        .unwrap()
        .interface("com.canonical.dbusmenu")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let (_rev, root): (u32, DbusMenuItem) = proxy
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .expect("DBusMenu GetLayout");
    let mut labels = Vec::new();
    collect_visible_menu_labels(&root, &mut labels);
    labels
}

async fn click_menu_item(conn: &zbus::Connection, sni_name: &str, id: i32) {
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(conn)
        .destination(sni_name)
        .unwrap()
        .path("/MenuBar")
        .unwrap()
        .interface("com.canonical.dbusmenu")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let _: () = proxy
        .call("Event", &(id, "clicked", Value::from(0i32), 0u32))
        .await
        .expect("DBusMenu Event");
}

async fn terminate_tray(tray: &mut tokio::process::Child) -> std::process::ExitStatus {
    let pid = nix::unistd::Pid::from_raw(tray.id().unwrap() as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    tokio::time::timeout(Duration::from_secs(3), tray.wait())
        .await
        .expect("tray must exit cleanly on SIGTERM")
        .expect("wait tray")
}

#[test]
fn tray_startup_times_out_connecting_to_stalled_session_bus() {
    let tmp = TempDirGuard::new("ucc_tray_stalled_bus");
    let sock_path = tmp.path().join("stalled.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    struct AcceptThreadGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for AcceptThreadGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    // Accept the socket connection and hold it open without speaking D-Bus SASL so the
    // tray's session D-Bus startup connect hits the timeout branch (lines 1345-1346).
    let accept_guard = AcceptThreadGuard {
        stop,
        handle: Some(std::thread::spawn(move || {
            let mut held = Vec::new();
            listener.set_nonblocking(true).ok();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !stop_bg.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                if let Ok((stream, _)) = listener.accept() {
                    held.push(stream);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })),
    };

    let bus_addr = format!("unix:path={}", sock_path.display());
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus_addr)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "200")
        .env("UCC_DBUS_WRITE_TIMEOUT_MS", "200")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ucc-desktop-tray");
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().expect("poll ucc-desktop-tray") {
            break st;
        }
        if std::time::Instant::now() >= wait_deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            panic!("ucc-desktop-tray timed out on stalled session bus");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let output = std::process::Output {
        status,
        stdout: out_reader.join().unwrap_or_default(),
        stderr: err_reader.join().unwrap_or_default(),
    };

    drop(accept_guard);

    assert_eq!(
        output.status.code(),
        Some(2),
        "stalled session bus connect must exit with code 2; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timed out connecting to session D-Bus"),
        "expected timeout message in stderr, got: {stderr}"
    );
}

#[tokio::test]
async fn tray_exits_cleanly_when_singleton_name_already_owned() {
    let dbus = DbusDaemonGuard::spawn().await;
    let conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .build()
        .await
        .expect("connect to private bus");
    conn.request_name("com.uniwill.UccDesktopTray")
        .await
        .expect("claim singleton tray name");

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "500")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn duplicate ucc-desktop-tray");

    let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("duplicate tray must exit promptly")
        .expect("wait duplicate tray");

    assert!(
        status.success(),
        "duplicate tray instance must exit cleanly (0), got {status:?}"
    );
}

#[tokio::test]
async fn tray_connects_on_late_uccd_owner_appearance_and_handles_fan_wc_disconnect_errors() {
    let dbus = DbusDaemonGuard::spawn().await;
    let client_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .build()
        .await
        .expect("connect client");

    // Start tray BEFORE com.uniwill.uccd is on the bus so uccd_owner is None and connected=false.
    let mut tray = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "300")
        .env("UCC_DBUS_WRITE_TIMEOUT_MS", "300")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-desktop-tray");

    let sni_name = wait_for_bus_name_prefix(
        &client_conn,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;

    // Verify disconnected state initially.
    let initial_items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
    assert!(
        initial_items
            .iter()
            .any(|(_, lbl)| lbl.contains("Service unavailable")),
        "expected disconnected menu before uccd appears: {initial_items:?}"
    );

    // Now register MockUccd on com.uniwill.uccd -> hits owner_stream Some(Some(new_owner))
    // with uccd_owner.is_none() && !connected (lines 1887-1894).
    let state = Arc::new(StdMutex::new(MockUccdState {
        profiles_json: r#"[{"id":"office","name":"Office"},{"id":"gaming","name":"Gaming"}]"#
            .to_string(),
        settings_json: r#"{"stateMap":{"power_ac":"office","power_bat":"gaming"}}"#.to_string(),
        active_id: "office".to_string(),
        ..Default::default()
    }));
    let uccd_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            MockUccd {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .name("com.uniwill.uccd")
        .unwrap()
        .build()
        .await
        .expect("start MockUccd");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let connected_items = loop {
        let items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
        if !items
            .iter()
            .any(|(_, lbl)| lbl.contains("Service unavailable"))
            && items.iter().any(|(_, lbl)| lbl == "Office")
        {
            break items;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tray to connect on owner appearance; last items={items:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // 1. Trigger Fan Auto/Max toggle with Disconnected error -> hits line 1834.
    state.lock().unwrap().disconnect_fan = true;
    let fan_id = connected_items
        .iter()
        .find(|(_, lbl)| lbl.contains("Fan"))
        .map(|(id, _)| *id)
        .expect("Fan menu item");
    click_menu_item(&client_conn, &sni_name, fan_id).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if state.lock().unwrap().fan_calls >= 1 {
            let items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
            if items
                .iter()
                .any(|(_, lbl)| lbl.contains("Service unavailable"))
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for disconnect after fan Disconnected error"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // 2. Wait for periodic refresh tick to reconnect, then trigger Water Cooler with Disconnected error -> hits line 1863.
    state.lock().unwrap().disconnect_fan = false;
    state.lock().unwrap().disconnect_wc = true;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let reconnected_items = loop {
        let items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
        if !items
            .iter()
            .any(|(_, lbl)| lbl.contains("Service unavailable"))
            && items.iter().any(|(_, lbl)| lbl.contains("Water Cooler"))
        {
            break items;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tray to reconnect; items={items:?}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    };

    let wc_id = reconnected_items
        .iter()
        .find(|(_, lbl)| lbl.contains("Water Cooler"))
        .map(|(id, _)| *id)
        .expect("Water Cooler menu item");
    click_menu_item(&client_conn, &sni_name, wc_id).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if state.lock().unwrap().wc_calls >= 1 {
            let items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
            if items
                .iter()
                .any(|(_, lbl)| lbl.contains("Service unavailable"))
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for disconnect after wc Disconnected error"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    drop(uccd_conn);
    let status = terminate_tray(&mut tray).await;
    assert!(status.success(), "tray should exit cleanly on SIGTERM");
}

#[tokio::test]
async fn tray_select_profile_resyncs_when_removed_mid_flight_and_open_gui_error_handled() {
    let dbus = DbusDaemonGuard::spawn().await;
    let state = Arc::new(StdMutex::new(MockUccdState {
        profiles_json: r#"[{"id":"office","name":"Office"},{"id":"gaming","name":"Gaming"}]"#
            .to_string(),
        settings_json: r#"{"stateMap":{"power_ac":"office","power_bat":"gaming"}}"#.to_string(),
        active_id: "office".to_string(),
        drop_gaming_mid_flight: true,
        ..Default::default()
    }));
    let _uccd_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            MockUccd {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .name("com.uniwill.uccd")
        .unwrap()
        .build()
        .await
        .expect("start MockUccd");

    let client_conn = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .build()
        .await
        .expect("connect client");

    // Set UCC_GUI_BIN to a nonexistent path and clear PATH so OpenGui hits the error branch (lines 1958-1959).
    let mut tray = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "300")
        .env("UCC_DBUS_WRITE_TIMEOUT_MS", "1000")
        .env("UCC_GUI_BIN", "/nonexistent/ucc-gui-wave3-missing")
        .env("RUST_LOG", "warn")
        .env("PATH", "")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn ucc-desktop-tray");
    let tray_stdout = tray.stdout.take().expect("tray stdout");
    let (log_tx, mut log_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(tray_stdout).lines();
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
                "timed out waiting for tray log: {needle}"
            );
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(line)) if line.contains(needle) => return,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("tray stdout closed before log: {needle}"),
                Err(_) => panic!("timed out waiting for tray log: {needle}"),
            }
        }
    }

    let sni_name = wait_for_bus_name_prefix(
        &client_conn,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let items = loop {
        let items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
        if items.iter().any(|(_, lbl)| lbl == "Gaming") {
            break items;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for Gaming menu item; items={items:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    };

    // 1. Click "Gaming" while MockUccd drops "gaming" from GetDefaultProfilesJSON mid-flight ->
    // hits lines 1777, 1780 ("Selected profile gaming no longer in cached profile list; resyncing").
    let gaming_id = items
        .iter()
        .find(|(_, lbl)| lbl == "Gaming")
        .map(|(id, _)| *id)
        .expect("Gaming menu item");
    click_menu_item(&client_conn, &sni_name, gaming_id).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let called = state
            .lock()
            .unwrap()
            .profile_calls
            .iter()
            .any(|p| p == "gaming");
        let cur_items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
        if called && !cur_items.iter().any(|(_, lbl)| lbl == "Gaming") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for mid-flight profile resync; called={called}, items={cur_items:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. Left-click StatusNotifierItem.Activate with missing GUI binary logs failure cleanly.
    let sni_proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&client_conn)
        .destination(sni_name.as_str())
        .unwrap()
        .path("/StatusNotifierItem")
        .unwrap()
        .interface("org.kde.StatusNotifierItem")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let _: () = sni_proxy.call("Activate", &(0i32, 0i32)).await.unwrap();
    wait_for_log(&mut log_rx, "Failed to activate or launch ucc-ui").await;

    // Tray must remain responsive after OpenGui failure.
    let after_items = get_visible_tray_menu_items(&client_conn, &sni_name).await;
    assert!(after_items.iter().any(|(_, lbl)| lbl == "Office"));

    let status = terminate_tray(&mut tray).await;
    assert!(status.success(), "tray should exit cleanly on SIGTERM");
}
