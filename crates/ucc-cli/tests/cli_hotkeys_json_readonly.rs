// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]

//! Live mock D-Bus tests covering:
//! - `hotkeys list` and `hotkeys set` (typed `UccdProxy` methods, human & `--json`)
//! - `--json` output for all write commands and `version --json`
//! - `UCC_READ_ONLY_PREVIEW` blocking writes in text & `--json` modes while allowing reads
//! - `fan set` rejecting profiles with no fan curve tables
//! - Broken JSON from daemon failing with non-zero exit code
//! - `monitor` exiting non-zero when all telemetry RPCs fail

mod common;

use common::{
    cli_async_command_on_bus, connect_on_bus, run_cli_on_bus, run_cli_on_bus_timeout,
    unique_service_name, PrivateDbusDaemon,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend, DBUS_PATH};

#[derive(Default)]
struct FullWriteMockBackend {
    hotkeys: Mutex<HashMap<String, String>>,
    writes: Mutex<Vec<String>>,
    broken_json: bool,
}

impl FullWriteMockBackend {
    fn with_default_hotkeys() -> Self {
        let mut hk = HashMap::new();
        hk.insert("mode_button".to_string(), "firmware".to_string());
        hk.insert("fn_f2".to_string(), "default".to_string());
        hk.insert("fn_f4".to_string(), "cycle_profiles".to_string());
        hk.insert("fn_f6".to_string(), "default".to_string());
        hk.insert("fn_f7".to_string(), "default".to_string());
        hk.insert("camera".to_string(), "toggle_webcam".to_string());
        hk.insert("fan_boost".to_string(), "toggle_custom_max".to_string());
        Self {
            hotkeys: Mutex::new(hk),
            writes: Mutex::new(Vec::new()),
            broken_json: false,
        }
    }

    fn record(&self, op: &str) {
        self.writes.lock().unwrap().push(op.to_string());
    }
}

impl UccdBackend for FullWriteMockBackend {
    fn get_hotkey_actions_json(&self) -> String {
        if self.broken_json {
            return "{broken".to_string();
        }
        let hk = self.hotkeys.lock().unwrap();
        serde_json::to_string(&*hk).unwrap()
    }

    fn set_hotkey_action(&self, key: String, action: String) -> bool {
        self.record(&format!("hotkey:{key}={action}"));
        self.hotkeys.lock().unwrap().insert(key, action);
        true
    }

    fn set_active_profile(&self, id: &str) -> bool {
        self.record(&format!("profile_set:{id}"));
        true
    }

    fn set_charging_profile(&self, profile_descriptor: &str) -> bool {
        self.record(&format!("charging_profile:{profile_descriptor}"));
        true
    }

    fn set_charging_priority(&self, priority_descriptor: &str) -> bool {
        self.record(&format!("charging_priority:{priority_descriptor}"));
        true
    }

    fn get_charge_start_threshold(&self) -> i32 {
        60
    }

    fn get_charge_end_threshold(&self) -> i32 {
        80
    }

    fn set_charge_start_threshold(&self, value: i32) -> bool {
        self.record(&format!("charge_start:{value}"));
        true
    }

    fn set_charge_end_threshold(&self, value: i32) -> bool {
        self.record(&format!("charge_end:{value}"));
        true
    }

    fn set_state_map(&self, state: &str, profile_id: &str) -> bool {
        self.record(&format!("statemap:{state}={profile_id}"));
        true
    }

    fn get_fan_profile(&self, name: &str) -> String {
        match name {
            "balanced" => r#"{"tableCPU":[{"temp":50,"speed":40}]}"#.to_string(),
            "empty_curves" => r#"{"name":"empty_curves"}"#.to_string(),
            _ => "{}".to_string(),
        }
    }

    fn get_fan_profile_names(&self) -> String {
        if self.broken_json {
            return "not-json".to_string();
        }
        r#"["balanced"]"#.to_string()
    }

    fn apply_fan_profiles(&self, _json: &str) -> bool {
        self.record("fan_apply");
        true
    }

    fn revert_fan_profiles(&self) -> bool {
        self.record("fan_revert");
        true
    }

    fn get_keyboard_backlight_capabilities_json(&self) -> String {
        if self.broken_json {
            return "{not-json".to_string();
        }
        r#"{"zones":1,"maxBrightness":255}"#.to_string()
    }

    fn set_keyboard_backlight_states_json(&self, _json: &str) -> bool {
        self.record("keyboard_set");
        true
    }

    fn enable_water_cooler(&self, enable: bool) -> bool {
        self.record(&format!("cooler_enable:{enable}"));
        true
    }

    fn set_display_brightness(&self, brightness: i32) -> bool {
        self.record(&format!("brightness:{brightness}"));
        true
    }

    fn set_webcam(&self, enabled: bool) -> bool {
        self.record(&format!("webcam:{enabled}"));
        true
    }

    fn set_fn_lock_status(&self, status: bool) -> Result<(), String> {
        self.record(&format!("fnlock:{status}"));
        Ok(())
    }

    fn get_lightbar_settings_json(&self) -> String {
        if self.broken_json {
            return "[broken".to_string();
        }
        r#"{"managed":false}"#.to_string()
    }

    fn trigger_lightbar_animation(&self, force: bool) -> bool {
        self.record(&format!("lightbar_anim:{force}"));
        true
    }

    fn get_power_device_status_json(&self) -> String {
        if self.broken_json {
            return "{bad".to_string();
        }
        r#"{"devices":[]}"#.to_string()
    }

    fn scan_power_devices(&self) -> bool {
        self.record("devices_scan");
        true
    }

    fn get_power_policy_json(&self) -> String {
        if self.broken_json {
            return "{bad".to_string();
        }
        r#"{"mode":"auto"}"#.to_string()
    }

    fn set_manual_power_mode(&self, mode: &str) -> bool {
        self.record(&format!("power_mode:{mode}"));
        true
    }

    fn odm_power_limits_json(&self) -> String {
        if self.broken_json {
            return "{bad".to_string();
        }
        "[]".to_string()
    }

    fn get_default_profiles_json(&self) -> String {
        if self.broken_json {
            return "{bad".to_string();
        }
        "[]".to_string()
    }

    fn get_custom_fan_profiles_json(&self) -> String {
        if self.broken_json {
            return "{bad-custom-fan".to_string();
        }
        "[]".to_string()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_hotkeys_list_and_set_human_and_json() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend::with_default_hotkeys());
    let svc = unique_service_name("hotkeys");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    // 1. Human hotkeys list
    let list_out = run_cli_on_bus(&daemon.address, &svc, &["hotkeys", "list"]).await;
    assert!(list_out.status.success(), "{list_out:?}");
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_stdout.contains("Hardware Hotkeys:"));
    assert!(list_stdout.contains("mode_button"));
    assert!(list_stdout.contains("firmware"));

    // 2. JSON hotkeys list
    let list_json_out = run_cli_on_bus(&daemon.address, &svc, &["hotkeys", "list", "--json"]).await;
    assert!(list_json_out.status.success(), "{list_json_out:?}");
    let list_val: Value = serde_json::from_slice(&list_json_out.stdout).unwrap();
    assert_eq!(list_val["mode_button"], "firmware");
    assert_eq!(list_val["fn_f2"], "default");

    // 3. Hotkeys set (text)
    let set_out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &["hotkeys", "set", "fn_f2", "lock_screen"],
    )
    .await;
    assert!(set_out.status.success(), "{set_out:?}");
    assert_eq!(String::from_utf8_lossy(&set_out.stdout).trim(), "OK");

    // 4. Hotkeys set (--json)
    let set_json_out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &["hotkeys", "set", "mode_button", "emit_key_f20", "--json"],
    )
    .await;
    assert!(set_json_out.status.success(), "{set_json_out:?}");
    let set_val: Value = serde_json::from_slice(&set_json_out.stdout).unwrap();
    assert_eq!(set_val, json!({ "ok": true }));

    // 5. Verify updated state via list --json
    let after = run_cli_on_bus(&daemon.address, &svc, &["hotkeys", "list", "--json"]).await;
    assert!(after.status.success());
    let after_val: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(after_val["fn_f2"], "lock_screen");
    assert_eq!(after_val["mode_button"], "emit_key_f20");

    // 6. Reject `firmware` on non-mode_button key
    let bad = run_cli_on_bus(
        &daemon.address,
        &svc,
        &["hotkeys", "set", "fn_f2", "firmware"],
    )
    .await;
    assert!(!bad.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_commands_and_version_emit_valid_json_when_json_flag_set() {
    // 1. version --json (offline)
    let ver_out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-cli"))
            .args(["version", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli version --json");
    assert!(ver_out.status.success(), "{ver_out:?}");
    let ver_val: Value =
        serde_json::from_slice(&ver_out.stdout).expect("version --json must emit valid JSON");
    assert_eq!(ver_val["version"], env!("CARGO_PKG_VERSION"));

    // 2. All write commands with --json
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend::with_default_hotkeys());
    let svc = unique_service_name("write_json");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let commands: &[&[&str]] = &[
        &["hotkeys", "set", "fn_f2", "lock_screen", "--json"],
        &["charging", "set-profile", "balanced", "--json"],
        &["charging", "set-priority", "balanced", "--json"],
        &["charging", "set-thresholds", "50", "85", "--json"],
        &["profile", "set", "balanced", "--json"],
        &["statemap", "set", "power_ac", "balanced", "--json"],
        &["fan", "set", "balanced", "--json"],
        &["fan", "apply", r#"{"cpu":[]}"#, "--json"],
        &["fan", "revert", "--json"],
        &["keyboard", "set", "[]", "--json"],
        &["keyboard", "color", "10", "20", "30", "--json"],
        &["cooler", "enable", "--json"],
        &["brightness", "set", "75", "--json"],
        &["webcam", "set", "on", "--json"],
        &["fnlock", "set", "on", "--json"],
        &["lightbar", "test", "--json"],
        &["devices", "scan", "--json"],
        &["power", "mode", "ac", "--json"],
    ];

    for args in commands {
        let out = run_cli_on_bus(&daemon.address, &svc, args).await;
        assert!(
            out.status.success(),
            "command {args:?} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "command {args:?} did not emit valid JSON: {e}; stdout={}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(parsed, json!({ "ok": true }), "command {args:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_preview_blocks_writes_in_text_and_json_while_allowing_reads() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend::with_default_hotkeys());
    let svc = unique_service_name("readonly");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    // Read command must still succeed under UCC_READ_ONLY_PREVIEW=1
    let read_out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .args(["hotkeys", "list", "--json"])
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run read command");
    assert!(read_out.status.success(), "{read_out:?}");

    // Write command in text mode must fail with clear stderr
    let text_write = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .args(["profile", "set", "balanced"])
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run write command text");
    assert!(!text_write.status.success());
    let stderr = String::from_utf8_lossy(&text_write.stderr);
    assert!(
        stderr.contains("UCC_READ_ONLY_PREVIEW"),
        "expected read-only error on stderr, got: {stderr}"
    );

    // Write command in --json mode must fail AND emit valid JSON
    let json_write = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &svc)
            .args(["hotkeys", "set", "fn_f2", "lock_screen", "--json"])
            .env("UCC_READ_ONLY_PREVIEW", "1")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run write command json");
    assert!(!json_write.status.success());
    let val: Value = serde_json::from_slice(&json_write.stdout)
        .expect("read-only error in --json mode must output valid JSON");
    assert_eq!(val["ok"], json!(false));
    assert!(
        val["error"]
            .as_str()
            .is_some_and(|s| s.contains("UCC_READ_ONLY_PREVIEW")),
        "expected error message in JSON, got: {val}"
    );

    // Verify backend received zero writes
    assert!(
        backend.writes.lock().unwrap().is_empty(),
        "no write RPC may be sent when UCC_READ_ONLY_PREVIEW is set"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_set_rejects_profile_without_curve_tables() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend::with_default_hotkeys());
    let svc = unique_service_name("fan_empty_curves");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "set", "empty_curves"]).await;
    assert!(
        !out.status.success(),
        "fan set with no curve tables must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no fan curve tables"),
        "expected empty curve error on stderr, got: {stderr}"
    );
    assert!(backend.writes.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_json_from_daemon_returns_nonzero_error() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend {
        broken_json: true,
        ..Default::default()
    });
    let svc = unique_service_name("broken_json");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    for args in [
        &["lightbar", "get", "--json"][..],
        &["devices", "status", "--json"][..],
        &["power", "status", "--json"][..],
        &["power-limits", "--json"][..],
        &["keyboard", "info", "--json"][..],
        &["profile", "defaults", "--json"][..],
        &["fan", "list", "--json"][..],
        &["hotkeys", "list", "--json"][..],
    ] {
        let out = run_cli_on_bus(&daemon.address, &svc, args).await;
        assert!(
            !out.status.success(),
            "command {args:?} must fail on malformed JSON from daemon; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

struct MonitorAllRpcFailService;

#[zbus::interface(name = "com.uniwill.uccd")]
impl MonitorAllRpcFailService {
    #[zbus(name = "GetDeviceName")]
    fn device_name(&self) -> &str {
        "monitor-fail-device"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_exits_nonzero_when_all_rpcs_fail() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let svc = unique_service_name("monitor_fail");
    let conn = connect_on_bus(&daemon.address, &svc).await;
    conn.object_server()
        .at(DBUS_PATH, MonitorAllRpcFailService)
        .await
        .unwrap();

    let out = run_cli_on_bus_timeout(&daemon.address, &svc, "5s", &["monitor", "-n", "1"]).await;
    assert!(
        !out.status.success(),
        "monitor must exit non-zero when all telemetry RPCs fail; stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error:"),
        "monitor must report error on stderr, got: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_errors_for_writes_clap_and_dbus_connect() {
    // 1. Clap parse errors with --json / -j emit {"ok":false,"error":"..."}
    for args in [
        &["nonexistent_cmd", "--json"][..],
        &["fan", "apply", "{not-json", "-j"][..],
    ] {
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-cli"))
                .args(args)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("ucc-cli command timed out")
        .expect("run clap error with json");
        assert_eq!(out.status.code(), Some(1), "args={args:?}");
        let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "clap error {args:?} must emit valid JSON: {e}; stdout={}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(val["ok"], json!(false));
        assert!(val["error"].as_str().is_some_and(|s| !s.is_empty()));
    }

    // 2. D-Bus connection failure with --json emits {"ok":false,"error":"..."} and exits 2
    let daemon = PrivateDbusDaemon::spawn().await;
    let offline = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, "com.uniwill.uccd.offline_json_test")
            .args(["profile", "set", "balanced", "--json"])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run offline json");
    assert_eq!(offline.status.code(), Some(2));
    let off_val: Value = serde_json::from_slice(&offline.stdout)
        .expect("D-Bus connect error in --json mode must emit valid JSON");
    assert_eq!(off_val["ok"], json!(false));
    assert!(off_val["error"]
        .as_str()
        .is_some_and(|s| s.contains("Cannot connect")));

    // 3. Write command validation/execution errors in --json mode emit {"ok":false,"error":"..."}
    let backend = Arc::new(FullWriteMockBackend::with_default_hotkeys());
    let svc = unique_service_name("write_err_json");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    for args in [
        &["charging", "set-thresholds", "80", "50", "--json"][..],
        &["hotkeys", "set", "fn_f2", "firmware", "--json"][..],
        &["fan", "set", "empty_curves", "--json"][..],
        &["webcam", "set", "maybe", "--json"][..],
        &["cpu", "governor", "performance", "--json"][..],
        &["cpu", "epp", "power", "--json"][..],
        &["cpu", "frequency", "800", "2500", "--json"][..],
        &["keyboard", "activate", "missing-kb", "--json"][..],
    ] {
        let out = run_cli_on_bus(&daemon.address, &svc, args).await;
        assert_eq!(out.status.code(), Some(1), "args={args:?}");
        let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "write error {args:?} must emit valid JSON: {e}; stdout={}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(val["ok"], json!(false), "args={args:?}");
        assert!(
            val["error"].as_str().is_some_and(|s| !s.is_empty()),
            "args={args:?}, val={val}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_json_in_fan_get_set_and_profile_get_reports_parse_error() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend {
        broken_json: true,
        ..Default::default()
    });
    let svc = unique_service_name("broken_json_lookup");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    // fan get missing -> falls back to custom fan profiles -> must report invalid JSON, not "not found"
    let fan_get = run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "missing"]).await;
    assert!(!fan_get.status.success());
    let fg_err = String::from_utf8_lossy(&fan_get.stderr);
    assert!(
        fg_err.contains("Invalid custom fan profiles JSON"),
        "expected invalid JSON error for fan get, got: {fg_err}"
    );

    // fan set missing --json -> must report invalid JSON in both stderr and stdout JSON
    let fan_set = run_cli_on_bus(&daemon.address, &svc, &["fan", "set", "missing", "--json"]).await;
    assert!(!fan_set.status.success());
    let fs_val: Value = serde_json::from_slice(&fan_set.stdout)
        .expect("fan set --json must emit valid JSON error on broken daemon JSON");
    assert_eq!(fs_val["ok"], json!(false));
    assert!(fs_val["error"]
        .as_str()
        .is_some_and(|s| s.contains("Invalid custom fan profiles JSON")));

    // profile get missing -> default profiles JSON is broken -> must report invalid JSON, not "not found"
    let prof_get = run_cli_on_bus(&daemon.address, &svc, &["profile", "get", "missing"]).await;
    assert!(!prof_get.status.success());
    let pg_err = String::from_utf8_lossy(&prof_get.stderr);
    assert!(
        pg_err.contains("Invalid default profiles JSON"),
        "expected invalid JSON error for profile get, got: {pg_err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_preview_blocks_cpu_mutations() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(FullWriteMockBackend::with_default_hotkeys());
    let svc = unique_service_name("readonly_cpu");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    for args in [
        &["cpu", "governor", "performance", "--json"][..],
        &["cpu", "epp", "power", "--json"][..],
        &["cpu", "frequency", "800", "2500", "--json"][..],
    ] {
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            cli_async_command_on_bus(&daemon.address, &svc)
                .args(args)
                .env("UCC_READ_ONLY_PREVIEW", "1")
                .output(),
        )
        .await
        .expect("ucc-cli command timed out")
        .expect("run cpu mutation under read-only preview");
        assert!(!out.status.success(), "args={args:?}");
        let val: Value = serde_json::from_slice(&out.stdout)
            .expect("cpu mutation under read-only preview must emit valid JSON");
        assert_eq!(val["ok"], json!(false));
        assert!(
            val["error"]
                .as_str()
                .is_some_and(|s| s.contains("UCC_READ_ONLY_PREVIEW")),
            "expected read-only error for {args:?}, got: {val}"
        );
    }
}
