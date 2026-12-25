// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Wave 4 deterministic integration tests for `ucc-desktop` (`ucc-desktop-tray`) covering:
//! - Late `com.uniwill.uccd` D-Bus owner appearance on `owner_stream` (`uccd_owner.is_none()`
//!   and `!connected` path) followed by seamless owner swap to a new connection.
//! - `OpenGui` outer timeout (`rpc_timeout_duration() + 2s`) when the GUI D-Bus service stalls
//!   longer than the configured RPC timeout, keeping the tray responsive.
//! - `SelectProfile` FDO `Disconnected` error classification and clean `SIGTERM` shutdown.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use zbus::zvariant::{OwnedValue, Value};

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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone)]
struct MockUccdState {
    profiles_json: String,
    settings_json: String,
    active_id: String,
    disconnect_select_profile: bool,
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
        false
    }

    #[zbus(name = "GetWaterCoolerAvailable")]
    async fn get_water_cooler_available(&self) -> bool {
        false
    }

    #[zbus(name = "IsWaterCoolerEnabled")]
    async fn is_water_cooler_enabled(&self) -> bool {
        false
    }

    #[zbus(name = "GetWaterCoolerConnected")]
    async fn get_water_cooler_connected(&self) -> bool {
        false
    }

    #[zbus(name = "HasTemporaryFanCurves")]
    async fn has_temporary_fan_curves(&self) -> bool {
        false
    }

    #[zbus(name = "SetActiveProfile")]
    async fn set_active_profile(&self, id: String) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        if st.disconnect_select_profile {
            return Err(zbus::fdo::Error::Disconnected(
                "injected FDO disconnect on SetActiveProfile".into(),
            ));
        }
        st.active_id = id;
        Ok(true)
    }
}

struct MockStallingGui {
    calls: Arc<AtomicUsize>,
}

#[zbus::interface(name = "com.uniwill.UccGui")]
impl MockStallingGui {
    #[zbus(name = "Activate")]
    async fn activate(&self) -> zbus::fdo::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(6)).await;
        Ok(())
    }

    #[zbus(name = "ActivateWithToken")]
    async fn activate_with_token(&self, _token: String) -> zbus::fdo::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(6)).await;
        Ok(())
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

async fn fetch_menu_labels(conn: &zbus::Connection, sni_name: &str) -> Vec<(i32, String)> {
    let proxy = zbus::Proxy::new(conn, sni_name, "/MenuBar", "com.canonical.dbusmenu")
        .await
        .expect("dbusmenu proxy");
    let (_rev, root): (u32, DbusMenuItem) = proxy
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .expect("GetLayout");
    let mut out = Vec::new();
    collect_visible_menu_labels(&root, &mut out);
    out
}

async fn wait_for_menu_label(
    conn: &zbus::Connection,
    sni_name: &str,
    needle: &str,
    timeout: Duration,
) -> Vec<(i32, String)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(proxy) =
            zbus::Proxy::new(conn, sni_name, "/MenuBar", "com.canonical.dbusmenu").await
        {
            if let Ok((_rev, root)) = proxy
                .call::<_, _, (u32, DbusMenuItem)>(
                    "GetLayout",
                    &(0i32, -1i32, Vec::<String>::new()),
                )
                .await
            {
                let mut labels = Vec::new();
                collect_visible_menu_labels(&root, &mut labels);
                if labels.iter().any(|(_, l)| l.contains(needle)) {
                    return labels;
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for menu label containing {needle:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn click_menu_item(conn: &zbus::Connection, sni_name: &str, item_id: i32) {
    let proxy = zbus::Proxy::new(conn, sni_name, "/MenuBar", "com.canonical.dbusmenu")
        .await
        .expect("dbusmenu proxy");
    let data = Value::from(0i32);
    proxy
        .call::<_, _, ()>("Event", &(item_id, "clicked", data, 0u32))
        .await
        .expect("dbusmenu Event clicked");
}

fn spawn_tray(bus_addr: &str, timeout_ms: u64) -> ChildGuard {
    let bin = env!("CARGO_BIN_EXE_ucc-desktop-tray");
    let child = std::process::Command::new(bin)
        .env("DBUS_SESSION_BUS_ADDRESS", bus_addr)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", timeout_ms.to_string())
        .env("UCC_READ_ONLY_PREVIEW", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ucc-desktop-tray");
    ChildGuard(child)
}

async fn terminate_and_wait(mut guard: ChildGuard) {
    let pid = nix::unistd::Pid::from_raw(guard.0.id() as i32);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(status)) = guard.0.try_wait() {
            assert!(status.success(), "unexpected tray exit status: {status:?}");
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "tray did not exit promptly after SIGTERM"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn tray_owner_stream_connects_on_late_uccd_appearance_and_handles_owner_swap() {
    let bus = DbusDaemonGuard::spawn().await;
    let client_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // Start tray BEFORE com.uniwill.uccd exists so uccd_owner is None and connected is false
    // while owner_stream is already subscribed.
    let tray = spawn_tray(&bus.address, 500);
    let sni_name = wait_for_bus_name_prefix(
        &client_conn,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;
    wait_for_menu_label(
        &client_conn,
        &sni_name,
        "Service unavailable",
        Duration::from_secs(5),
    )
    .await;

    // Now bring up com.uniwill.uccd on a dedicated connection: owner_stream receives
    // Some(Some(new_owner)) while uccd_owner.is_none() && !connected (main.rs:1887-1894).
    let state = Arc::new(StdMutex::new(MockUccdState {
        profiles_json: r#"[{"id":"office","name":"Office"},{"id":"gaming","name":"Gaming"}]"#
            .to_string(),
        settings_json: r#"{"stateMap":{"power_ac":"office","power_bat":"gaming"}}"#.to_string(),
        active_id: "office".to_string(),
        disconnect_select_profile: false,
    }));
    let uccd_conn1 = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("com.uniwill.uccd")
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            MockUccd {
                state: Arc::clone(&state),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    // Tray must immediately refresh and display "Office" well before the 5s disconnected poll.
    wait_for_menu_label(&client_conn, &sni_name, "Office", Duration::from_secs(3)).await;

    // Drop uccd_conn1 and claim com.uniwill.uccd from a second connection to exercise owner
    // disappearance and subsequent re-acquisition.
    drop(uccd_conn1);
    wait_for_menu_label(
        &client_conn,
        &sni_name,
        "Service unavailable",
        Duration::from_secs(5),
    )
    .await;

    let _uccd_conn2 = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("com.uniwill.uccd")
        .unwrap()
        .serve_at("/com/uniwill/uccd", MockUccd { state })
        .unwrap()
        .build()
        .await
        .unwrap();

    wait_for_menu_label(&client_conn, &sni_name, "Office", Duration::from_secs(6)).await;
    terminate_and_wait(tray).await;
}

#[tokio::test]
async fn tray_open_gui_outer_timeout_keeps_tray_responsive() {
    let bus = DbusDaemonGuard::spawn().await;
    let state = Arc::new(StdMutex::new(MockUccdState {
        profiles_json: r#"[{"id":"office","name":"Office"}]"#.to_string(),
        settings_json: r#"{"stateMap":{"power_ac":"office","power_bat":"office"}}"#.to_string(),
        active_id: "office".to_string(),
        disconnect_select_profile: false,
    }));
    let _uccd_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("com.uniwill.uccd")
        .unwrap()
        .serve_at("/com/uniwill/uccd", MockUccd { state })
        .unwrap()
        .build()
        .await
        .unwrap();

    // Register a stalling GUI D-Bus service whose Activate/ActivateWithToken sleeps 6s.
    let gui_calls = Arc::new(AtomicUsize::new(0));
    let _gui_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("com.uniwill.UccGui")
        .unwrap()
        .serve_at(
            "/com/uniwill/UccGui",
            MockStallingGui {
                calls: Arc::clone(&gui_calls),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let client_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // With UCC_DBUS_TIMEOUT_MS=200, outer OpenGui timeout is 200ms + 2s = 2.2s (< 3s launcher timeout).
    let tray = spawn_tray(&bus.address, 200);
    let sni_name = wait_for_bus_name_prefix(
        &client_conn,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;
    let _labels =
        wait_for_menu_label(&client_conn, &sni_name, "Office", Duration::from_secs(5)).await;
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

    let invoke_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while gui_calls.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < invoke_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        gui_calls.load(Ordering::SeqCst) >= 1,
        "stalling GUI D-Bus service should have been invoked"
    );
    // Wait past the 2.2s outer timeout (hits main.rs:1962) after GUI invocation is confirmed.
    tokio::time::sleep(Duration::from_millis(2400)).await;
    let after_labels = fetch_menu_labels(&client_conn, &sni_name).await;
    assert!(
        after_labels.iter().any(|(_, l)| l.contains("Office")),
        "tray must remain responsive after OpenGui timeout"
    );

    terminate_and_wait(tray).await;
}

#[tokio::test]
async fn tray_select_profile_fdo_disconnected_marks_service_unavailable() {
    let bus = DbusDaemonGuard::spawn().await;
    let state = Arc::new(StdMutex::new(MockUccdState {
        profiles_json: r#"[{"id":"office","name":"Office"},{"id":"gaming","name":"Gaming"}]"#
            .to_string(),
        settings_json: r#"{"stateMap":{"power_ac":"office","power_bat":"gaming"}}"#.to_string(),
        active_id: "office".to_string(),
        disconnect_select_profile: true,
    }));
    let _uccd_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .name("com.uniwill.uccd")
        .unwrap()
        .serve_at("/com/uniwill/uccd", MockUccd { state })
        .unwrap()
        .build()
        .await
        .unwrap();

    let client_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let tray = spawn_tray(&bus.address, 500);
    let sni_name = wait_for_bus_name_prefix(
        &client_conn,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;
    let labels =
        wait_for_menu_label(&client_conn, &sni_name, "Gaming", Duration::from_secs(5)).await;
    let gaming_id = labels
        .iter()
        .find(|(_, l)| l.contains("Gaming"))
        .map(|(id, _)| *id)
        .expect("Gaming profile menu item must exist");

    click_menu_item(&client_conn, &sni_name, gaming_id).await;
    wait_for_menu_label(
        &client_conn,
        &sni_name,
        "Service unavailable",
        Duration::from_secs(5),
    )
    .await;

    terminate_and_wait(tray).await;
}

#[tokio::test]
async fn tray_skips_startup_fetch_snapshot_when_uccd_has_no_owner() {
    let bus = DbusDaemonGuard::spawn().await;
    let client_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let bin = env!("CARGO_BIN_EXE_ucc-desktop-tray");
    let mut child = std::process::Command::new(bin)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "500")
        .env("UCC_READ_ONLY_PREVIEW", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ucc-desktop-tray");
    let stderr_pipe = child.stderr.take().expect("piped stderr");
    let tray = ChildGuard(child);

    let sni_name = wait_for_bus_name_prefix(
        &client_conn,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;
    wait_for_menu_label(
        &client_conn,
        &sni_name,
        "Service unavailable",
        Duration::from_secs(5),
    )
    .await;

    terminate_and_wait(tray).await;
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut std::io::BufReader::new(stderr_pipe), &mut stderr)
        .expect("read tray stderr");
    assert!(
        !stderr.contains("Initial uccd service absent"),
        "expected startup fetch_snapshot to be skipped when com.uniwill.uccd has no owner; stderr={stderr:?}"
    );
}
