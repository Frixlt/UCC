// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ucc_desktop::{activate_or_launch_gui, launch_gui, SessionPaths, SessionReader};
use zbus::zvariant::{OwnedValue, Value};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = base.join(format!("{prefix}_{}_{nanos}_{seq}", std::process::id()));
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

struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, prev }
    }

    fn remove(key: &'static str) -> Self {
        let prev = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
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
    active_id: String,
    fan_temp_curves: bool,
    wc_enabled: bool,
    wc_connected: bool,
    set_profile_mode: WriteMode,
    fan_mode: WriteMode,
    wc_mode: WriteMode,
    profile_calls: Vec<String>,
    fan_apply_calls: u32,
    fan_revert_calls: u32,
    wc_calls: Vec<bool>,
    default_profiles_calls: u32,
}

#[derive(Clone, Copy, Default)]
enum WriteMode {
    #[default]
    Accept,
    Reject,
    TransientErr,
    DisconnectErr,
}

struct MockUccd {
    state: Arc<StdMutex<MockUccdState>>,
}

#[zbus::interface(name = "com.uniwill.uccd")]
impl MockUccd {
    #[zbus(name = "GetDefaultProfilesJSON")]
    async fn get_default_profiles_json(&self) -> String {
        let mut st = self.state.lock().unwrap();
        st.default_profiles_calls += 1;
        r#"[{"id":"office","name":"Office"},{"id":"gaming","name":"Gaming"}]"#.to_string()
    }

    #[zbus(name = "GetCustomProfilesJSON")]
    async fn get_custom_profiles_json(&self) -> String {
        "[]".to_string()
    }

    #[zbus(name = "GetSettingsJSON")]
    async fn get_settings_json(&self) -> String {
        r#"{"stateMap":{"power_ac":"office","power_bat":"gaming"}}"#.to_string()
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
    async fn set_active_profile(&self, id: String) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.profile_calls.push(id.clone());
        match st.set_profile_mode {
            WriteMode::Accept => {
                st.active_id = id;
                st.fan_temp_curves = false;
                Ok(true)
            }
            WriteMode::Reject => Ok(false),
            WriteMode::TransientErr => {
                Err(zbus::fdo::Error::Failed("transient profile error".into()))
            }
            WriteMode::DisconnectErr => Err(zbus::fdo::Error::Disconnected("bus lost".into())),
        }
    }

    #[zbus(name = "ApplyFanProfiles")]
    async fn apply_fan_profiles(&self, _json: String) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.fan_apply_calls += 1;
        match st.fan_mode {
            WriteMode::Accept => {
                st.fan_temp_curves = true;
                Ok(true)
            }
            WriteMode::Reject => Ok(false),
            WriteMode::TransientErr => Err(zbus::fdo::Error::Failed("transient fan error".into())),
            WriteMode::DisconnectErr => Err(zbus::fdo::Error::Disconnected("bus lost".into())),
        }
    }

    #[zbus(name = "RevertFanProfiles")]
    async fn revert_fan_profiles(&self) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.fan_revert_calls += 1;
        match st.fan_mode {
            WriteMode::Accept => {
                st.fan_temp_curves = false;
                Ok(true)
            }
            WriteMode::Reject => Ok(false),
            WriteMode::TransientErr => Err(zbus::fdo::Error::Failed("transient fan error".into())),
            WriteMode::DisconnectErr => Err(zbus::fdo::Error::Disconnected("bus lost".into())),
        }
    }

    #[zbus(name = "EnableWaterCooler")]
    async fn enable_water_cooler(&self, enable: bool) -> zbus::fdo::Result<bool> {
        let mut st = self.state.lock().unwrap();
        st.wc_calls.push(enable);
        match st.wc_mode {
            WriteMode::Accept => {
                st.wc_enabled = enable;
                st.wc_connected = enable;
                Ok(true)
            }
            WriteMode::Reject => Ok(false),
            WriteMode::TransientErr => Err(zbus::fdo::Error::Failed("transient wc error".into())),
            WriteMode::DisconnectErr => Err(zbus::fdo::Error::Disconnected("bus lost".into())),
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

type DbusMenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn collect_menu_labels(item: &DbusMenuItem, out: &mut Vec<(i32, String)>) {
    if let Some(label_val) = item.1.get("label") {
        if let Ok(label) = <&str>::try_from(label_val) {
            out.push((item.0, label.to_string()));
        }
    }
    for child in &item.2 {
        if let Ok(child_item) = DbusMenuItem::try_from(child.try_clone().unwrap()) {
            collect_menu_labels(&child_item, out);
        }
    }
}

async fn get_tray_menu_items(conn: &zbus::Connection, sni_name: &str) -> Vec<(i32, String)> {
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
    collect_menu_labels(&root, &mut labels);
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

#[tokio::test]
async fn launcher_tokio_paths_launch_normal_and_preview_gui_binaries() {
    let _env_lock = ENV_LOCK.lock().await;
    let tmp = TempDirGuard::new("ucc_launcher_cov");
    let dbus = DbusDaemonGuard::spawn().await;

    let normal_marker = tmp.path().join("normal_gui.out");
    let normal_bin = tmp.path().join("fake-ucc-gui");
    fs::write(
        &normal_bin,
        format!(
            "#!/bin/sh\necho \"args=$* tok=${{XDG_ACTIVATION_TOKEN:-}} prev=${{UCC_READ_ONLY_PREVIEW:-}}\" > \"{}\"\n",
            normal_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&normal_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let preview_marker = tmp.path().join("preview_gui.out");
    let preview_bin = tmp.path().join("fake-ucc-gui-preview");
    fs::write(
        &preview_bin,
        format!(
            "#!/bin/sh\necho \"args=$* tok=${{XDG_ACTIVATION_TOKEN:-}} prev=${{UCC_READ_ONLY_PREVIEW:-}}\" > \"{}\"\n",
            preview_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&preview_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let _bus_env = EnvVarGuard::set("DBUS_SESSION_BUS_ADDRESS", &dbus.address);
    let _gui_env = EnvVarGuard::set("UCC_GUI_BIN", &normal_bin);
    let _preview_env = EnvVarGuard::set("UCC_GUI_PREVIEW_BIN", &preview_bin);
    let _ro_env = EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");

    // 1. launch_gui inside a Tokio runtime uses spawn_gui_binary_tokio
    launch_gui(Some("tok-direct")).expect("launch_gui inside tokio runtime");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !normal_marker.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let content = fs::read_to_string(&normal_marker).expect("normal_gui marker written");
    assert!(content.contains("--show"), "got: {content}");
    assert!(content.contains("tok=tok-direct"), "got: {content}");
    let _ = fs::remove_file(&normal_marker);

    // 2. activate_or_launch_gui(false) falls back to spawn_gui_binary_tokio(preview=false)
    activate_or_launch_gui(Some("tok-norm"), false)
        .await
        .expect("activate_or_launch_gui normal fallback");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !normal_marker.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let content = fs::read_to_string(&normal_marker).expect("normal fallback marker written");
    assert!(content.contains("tok=tok-norm"), "got: {content}");

    // 3. activate_or_launch_gui(true) falls back to spawn_gui_binary_tokio(preview=true)
    activate_or_launch_gui(Some("tok-prev"), true)
        .await
        .expect("activate_or_launch_gui preview fallback");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !preview_marker.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let content = fs::read_to_string(&preview_marker).expect("preview fallback marker written");
    assert!(content.contains("prev=1"), "got: {content}");
    assert!(content.contains("tok=tok-prev"), "got: {content}");
}

#[test]
fn telemetry_reader_marks_processes_unsampled_when_proc_dir_missing() {
    let tmp = TempDirGuard::new("ucc_telemetry_cov");
    let supplies = tmp.path().join("power_supply");
    let pci = tmp.path().join("pci");
    let gpu_dev = pci.join("0000:01:00.0");
    fs::create_dir_all(&supplies).unwrap();
    fs::create_dir_all(gpu_dev.join("power")).unwrap();
    fs::write(gpu_dev.join("vendor"), "0x10de\n").unwrap();
    fs::write(gpu_dev.join("class"), "0x030000\n").unwrap();
    fs::write(gpu_dev.join("power").join("runtime_status"), "active\n").unwrap();

    let missing_proc = tmp.path().join("no_such_proc");
    let reader = SessionReader::new(SessionPaths {
        supplies,
        pci,
        proc: missing_proc,
        nvidia_prefix: "/dev/nvidia".to_string(),
    });
    let snap = reader.snapshot(true);
    assert_eq!(snap.gpu_state, "active");
    assert!(!snap.processes_sampled);
    assert!(snap.processes.is_empty());
}

#[tokio::test]
async fn tray_exits_with_code_2_when_session_bus_is_unreachable() {
    let _env_lock = ENV_LOCK.lock().await;
    let proc = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env_remove("UCC_READ_ONLY_PREVIEW")
        .env_remove("UCC_GUI_PREVIEW_BIN")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/ucc_desktop_tray_test_bus",
        )
        .env("UCC_DBUS_TIMEOUT_MS", "500")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let out = tokio::time::timeout(Duration::from_secs(3), proc.wait_with_output())
        .await
        .expect("tray must exit promptly on unreachable bus")
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to connect to session D-Bus"),
        "unexpected stderr: {stderr}"
    );
}

#[tokio::test]
async fn tray_handles_sigint_and_sighup_cleanly() {
    let _env_lock = ENV_LOCK.lock().await;
    for sig in [
        nix::sys::signal::Signal::SIGINT,
        nix::sys::signal::Signal::SIGHUP,
    ] {
        let dbus = DbusDaemonGuard::spawn().await;
        let state = Arc::new(StdMutex::new(MockUccdState {
            active_id: "office".to_string(),
            ..Default::default()
        }));
        let svc = "org.test.uccd.tray.signals";
        let _server = zbus::connection::Builder::address(dbus.address.as_str())
            .unwrap()
            .name(svc)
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

        let client = zbus::connection::Builder::address(dbus.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();

        let mut tray = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
            .env_remove("UCC_READ_ONLY_PREVIEW")
            .env_remove("UCC_GUI_PREVIEW_BIN")
            .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
            .env("UCCD_DBUS_SERVICE", svc)
            .env("UCCD_DBUS_SESSION", "1")
            .env("UCC_DBUS_TIMEOUT_MS", "2000")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let _ = wait_for_bus_name_prefix(
            &client,
            "org.kde.StatusNotifierItem-",
            Duration::from_secs(5),
        )
        .await;
        let pid = nix::unistd::Pid::from_raw(tray.id().unwrap() as i32);
        nix::sys::signal::kill(pid, sig).unwrap();

        let status = tokio::time::timeout(Duration::from_secs(3), tray.wait())
            .await
            .expect("tray must exit cleanly on signal")
            .unwrap();
        assert_eq!(status.code(), Some(0), "signal {sig:?} exited {status:?}");
    }
}

#[tokio::test]
async fn tray_end_to_end_menu_actions_and_open_gui_lifecycle() {
    let _env_lock = ENV_LOCK.lock().await;
    let dbus = DbusDaemonGuard::spawn().await;
    let tmp = TempDirGuard::new("ucc_tray_e2e");
    let fake_gui = tmp.path().join("fake-gui");
    let gui_marker = tmp.path().join("gui_invoked");
    fs::write(
        &fake_gui,
        format!(
            "#!/bin/sh\necho ok > \"{}\"\nexit 0\n",
            gui_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_gui, fs::Permissions::from_mode(0o755)).unwrap();

    let state = Arc::new(StdMutex::new(MockUccdState {
        active_id: "office".to_string(),
        ..Default::default()
    }));
    let svc = "org.test.uccd.tray.e2e";
    let _server = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name(svc)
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

    let client = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let mut tray = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env_remove("UCC_READ_ONLY_PREVIEW")
        .env_remove("UCC_GUI_PREVIEW_BIN")
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "2000")
        .env("UCC_GUI_BIN", &fake_gui)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let sni_name = wait_for_bus_name_prefix(
        &client,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;

    let items = get_tray_menu_items(&client, &sni_name).await;
    let find_id = |items: &[(i32, String)], prefix: &str| -> i32 {
        items
            .iter()
            .find(|(_, label)| label.starts_with(prefix))
            .unwrap_or_else(|| panic!("menu item starting with {prefix:?} not found in {items:?}"))
            .0
    };

    // 1. SelectProfile -> Accept
    let gaming_id = find_id(&items, "Gaming");
    click_menu_item(&client, &sni_name, gaming_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().active_id != "gaming" && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.lock().unwrap().active_id, "gaming");

    // 2. SelectProfile -> Reject, then TransientErr
    let office_id = find_id(&items, "Office");
    state.lock().unwrap().set_profile_mode = WriteMode::Reject;
    let profile_calls_before = state.lock().unwrap().profile_calls.len();
    click_menu_item(&client, &sni_name, office_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().profile_calls.len() <= profile_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        state.lock().unwrap().profile_calls.len(),
        profile_calls_before + 1,
        "Reject SetActiveProfile RPC must reach MockUccd"
    );
    assert_eq!(state.lock().unwrap().active_id, "gaming");

    state.lock().unwrap().set_profile_mode = WriteMode::TransientErr;
    let profile_calls_before = state.lock().unwrap().profile_calls.len();
    click_menu_item(&client, &sni_name, office_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().profile_calls.len() <= profile_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        state.lock().unwrap().profile_calls.len(),
        profile_calls_before + 1,
        "TransientErr SetActiveProfile RPC must reach MockUccd"
    );
    assert_eq!(state.lock().unwrap().active_id, "gaming");

    // 3. ToggleFanAuto -> Accept (Auto->Max), TransientErr, then Accept (Max->Auto)
    let fan_id = find_id(&items, "Fan:");
    click_menu_item(&client, &sni_name, fan_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !state.lock().unwrap().fan_temp_curves && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(state.lock().unwrap().fan_temp_curves);

    state.lock().unwrap().fan_mode = WriteMode::TransientErr;
    let items2 = get_tray_menu_items(&client, &sni_name).await;
    let fan_calls_before = {
        let st = state.lock().unwrap();
        st.fan_apply_calls + st.fan_revert_calls
    };
    click_menu_item(&client, &sni_name, find_id(&items2, "Fan:")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while {
        let st = state.lock().unwrap();
        st.fan_apply_calls + st.fan_revert_calls
    } <= fan_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        {
            let st = state.lock().unwrap();
            st.fan_apply_calls + st.fan_revert_calls
        } > fan_calls_before,
        "TransientErr fan toggle RPC must reach MockUccd"
    );
    assert!(state.lock().unwrap().fan_temp_curves);

    state.lock().unwrap().fan_mode = WriteMode::Accept;
    click_menu_item(&client, &sni_name, find_id(&items2, "Fan:")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().fan_temp_curves && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!state.lock().unwrap().fan_temp_curves);

    // 4. ToggleWaterCooler -> Accept, then TransientErr
    let items3 = get_tray_menu_items(&client, &sni_name).await;
    let wc_id = find_id(&items3, "Water Cooler:");
    click_menu_item(&client, &sni_name, wc_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !state.lock().unwrap().wc_enabled && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(state.lock().unwrap().wc_enabled);

    state.lock().unwrap().wc_mode = WriteMode::TransientErr;
    let items4 = get_tray_menu_items(&client, &sni_name).await;
    let wc_calls_before = state.lock().unwrap().wc_calls.len();
    click_menu_item(&client, &sni_name, find_id(&items4, "Water Cooler:")).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while state.lock().unwrap().wc_calls.len() <= wc_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        state.lock().unwrap().wc_calls.len(),
        wc_calls_before + 1,
        "TransientErr EnableWaterCooler RPC must reach MockUccd"
    );
    assert!(state.lock().unwrap().wc_enabled);

    // 5. StatusNotifierItem.Activate -> OpenGui (twice to exercise aborting previous open_gui_task)
    let sni_proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&client)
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
    let _: () = sni_proxy.call("Activate", &(0i32, 0i32)).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !gui_marker.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(gui_marker.exists(), "OpenGui action must launch fake GUI");

    // 6. Click Quit -> exits cleanly with code 0
    let items5 = get_tray_menu_items(&client, &sni_name).await;
    click_menu_item(&client, &sni_name, find_id(&items5, "Quit")).await;

    let status = tokio::time::timeout(Duration::from_secs(3), tray.wait())
        .await
        .expect("tray must exit on Quit")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn tray_reconnects_on_late_uccd_appearance_and_handles_disconnect_error() {
    let _env_lock = ENV_LOCK.lock().await;
    let dbus = DbusDaemonGuard::spawn().await;
    let svc = "org.test.uccd.tray.late";

    let client = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // Start tray BEFORE uccd owns `svc` -> initial snapshot hits Disconnected path.
    let mut tray = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env_remove("UCC_READ_ONLY_PREVIEW")
        .env_remove("UCC_GUI_PREVIEW_BIN")
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "1500")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let sni_name = wait_for_bus_name_prefix(
        &client,
        "org.kde.StatusNotifierItem-",
        Duration::from_secs(5),
    )
    .await;

    // Now start mock uccd on `svc` -> tray detects appearance and fetches snapshot.
    let state = Arc::new(StdMutex::new(MockUccdState {
        active_id: "office".to_string(),
        set_profile_mode: WriteMode::DisconnectErr,
        ..Default::default()
    }));
    let _server = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name(svc)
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

    // Wait for tray to fetch profiles from the newly appeared uccd (fast refresh is 3s).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut gaming_id = None;
    while tokio::time::Instant::now() < deadline {
        if state.lock().unwrap().default_profiles_calls > 0 {
            let items = get_tray_menu_items(&client, &sni_name).await;
            if let Some((id, _)) = items.iter().find(|(_, l)| l.starts_with("Gaming")) {
                gaming_id = Some(*id);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let gaming_id = gaming_id.expect("tray must reconnect and populate Gaming profile");

    // Click Gaming when MockUccd returns fdo::Error::Disconnected -> exercises FDO disconnect path.
    let profile_calls_before = state.lock().unwrap().profile_calls.len();
    click_menu_item(&client, &sni_name, gaming_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while state.lock().unwrap().profile_calls.len() <= profile_calls_before
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(state.lock().unwrap().profile_calls, vec!["gaming"]);
    assert_eq!(state.lock().unwrap().active_id, "office");

    let pid = nix::unistd::Pid::from_raw(tray.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(3), tray.wait())
        .await
        .expect("tray must exit on SIGTERM")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}
