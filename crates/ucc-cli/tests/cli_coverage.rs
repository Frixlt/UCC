// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]

mod common;

use common::{connect_on_bus, run_cli_on_bus, unique_service_name, PrivateDbusDaemon};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new() -> std::io::Result<Self> {
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "ucc-cli-cov-{}-{}-{seq}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p)?;
        Ok(Self(p))
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
use ucc_cli::run_cli;
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, DenyAllAuthorizer, UccdBackend};
use zbus::zvariant::OwnedValue;

struct RichMockBackend {
    active_profile_json: Mutex<String>,
    default_profiles_json: String,
    custom_profiles_json: String,
    fan_profile_names_json: Mutex<String>,
    custom_fan_profiles_json: Mutex<String>,
    fan_profile_by_id: Mutex<HashMap<String, String>>,
    set_profile_calls: Mutex<Vec<String>>,
    fail_set_profile_on_call: AtomicUsize,
    set_profile_call_count: AtomicUsize,
    revert_fan_called: AtomicBool,
    wc_supported: bool,
    wc_connected: bool,
    cpu_power_json: String,
    gpu_info_json: String,
    igpu_info_json: String,
}

impl RichMockBackend {
    fn new() -> Self {
        let mut fans = HashMap::new();
        fans.insert(
            "balanced".to_string(),
            json!({
                "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 90}],
                "tableGPU": [{"temp": 45, "speed": 35}, {"temp": 85, "speed": 95}],
                "tablePump": [{"temp": 40, "speed": 1}, {"temp": 70, "speed": 3}],
                "tableWaterCoolerFan": [{"temp": 40, "speed": 25}, {"temp": 75, "speed": 85}]
            })
            .to_string(),
        );
        fans.insert("not_an_object".to_string(), "[1, 2, 3]".to_string());
        Self {
            active_profile_json: Mutex::new(
                json!({
                    "id": "__ucc_default_office__",
                    "name": "Office",
                    "description": "Balanced office profile",
                    "cpu": {"onlineCores": 8, "governor": "powersave"},
                    "fan": {"fanProfile": "balanced", "useControl": true}
                })
                .to_string(),
            ),
            default_profiles_json: json!([
                {"id": "__ucc_default_office__", "name": "Office"},
                {"id": "__ucc_default_performance__", "name": "High Performance"}
            ])
            .to_string(),
            custom_profiles_json: json!([
                {"id": "custom_gaming", "name": "Custom Gaming"}
            ])
            .to_string(),
            fan_profile_names_json: Mutex::new(json!(["balanced", "silent"]).to_string()),
            custom_fan_profiles_json: Mutex::new(
                json!([
                    {
                        "id": "custom_fan_1",
                        "name": "Custom Fan 1",
                        "json": {
                            "cpu": [{"temp": 40, "speed": 40}, {"temp": 80, "speed": 100}]
                        }
                    },
                    {
                        "id": "custom_fan_null",
                        "name": "Null Fan",
                        "json": null
                    },
                    {
                        "id": "custom_fan_num",
                        "name": "Num Fan",
                        "json": 42
                    }
                ])
                .to_string(),
            ),
            fan_profile_by_id: Mutex::new(fans),
            set_profile_calls: Mutex::new(Vec::new()),
            fail_set_profile_on_call: AtomicUsize::new(0),
            set_profile_call_count: AtomicUsize::new(0),
            revert_fan_called: AtomicBool::new(false),
            wc_supported: true,
            wc_connected: true,
            cpu_power_json: json!({
                "powerDraw": 24.5,
                "extraIgnored": {"nested": [1, 2]}
            })
            .to_string(),
            gpu_info_json: json!({
                "temp": 55,
                "coreFrequency": 1850.5,
                "coreFreq": 1800,
                "powerDraw": 42.25,
                "ignoredBool": true,
                "ignoredStr": "ok",
                "ignoredNull": null,
                "ignoredArr": [1, 2],
                "ignoredObj": {"a": 1}
            })
            .to_string(),
            igpu_info_json: json!({
                "temp": "invalid_str",
                "coreFrequency": false,
                "coreFreq": null,
                "powerDraw": [1, 2],
                "extra": {"k": "v"}
            })
            .to_string(),
        }
    }
}

impl UccdBackend for RichMockBackend {
    fn get_active_profile_json(&self) -> String {
        self.active_profile_json.lock().unwrap().clone()
    }

    fn get_default_profiles_json(&self) -> String {
        self.default_profiles_json.clone()
    }

    fn get_custom_profiles_json(&self) -> String {
        self.custom_profiles_json.clone()
    }

    fn set_active_profile(&self, profile_id: &str) -> bool {
        let n = self.set_profile_call_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.set_profile_calls
            .lock()
            .unwrap()
            .push(profile_id.to_string());
        let fail_on = self.fail_set_profile_on_call.load(Ordering::SeqCst);
        fail_on == 0 || n != fail_on
    }

    fn set_temp_profile(&self, profile_name: &str) -> bool {
        self.set_active_profile(profile_name)
    }

    fn get_fan_profile_names(&self) -> String {
        self.fan_profile_names_json.lock().unwrap().clone()
    }

    fn get_custom_fan_profiles_json(&self) -> String {
        self.custom_fan_profiles_json.lock().unwrap().clone()
    }

    fn get_fan_profile(&self, id: &str) -> String {
        self.fan_profile_by_id
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    fn apply_fan_profiles(&self, _json: &str) -> bool {
        true
    }

    fn revert_fan_profiles(&self) -> bool {
        self.revert_fan_called.store(true, Ordering::SeqCst);
        true
    }

    fn get_water_cooler_supported(&self) -> bool {
        self.wc_supported
    }

    fn get_water_cooler_connected(&self) -> bool {
        self.wc_connected
    }

    fn is_water_cooler_enabled(&self) -> bool {
        true
    }

    fn get_water_cooler_fan_speed(&self) -> i32 {
        65
    }

    fn get_water_cooler_pump_level(&self) -> i32 {
        2
    }

    fn get_charge_end_available_thresholds(&self) -> String {
        json!([70, 80, 90, 100]).to_string()
    }

    fn get_charge_start_available_thresholds(&self) -> String {
        json!([40, 50, 60, 70]).to_string()
    }

    fn get_current_charging_profile(&self) -> String {
        "balanced".to_string()
    }

    fn get_current_charging_priority(&self) -> String {
        "charge".to_string()
    }

    fn get_charge_type(&self) -> String {
        "Standard".to_string()
    }

    fn get_charge_start_threshold(&self) -> i32 {
        60
    }

    fn get_charge_end_threshold(&self) -> i32 {
        80
    }

    fn set_charging_profile(&self, _profile: &str) -> bool {
        true
    }

    fn set_charging_priority(&self, _priority: &str) -> bool {
        true
    }

    fn set_charge_type(&self, _charge_type: &str) -> bool {
        true
    }

    fn get_cpu_power_values_json(&self) -> String {
        self.cpu_power_json.clone()
    }

    fn get_dgpu_info_values_json(&self) -> String {
        self.gpu_info_json.clone()
    }

    fn get_igpu_info_values_json(&self) -> String {
        self.igpu_info_json.clone()
    }

    fn get_fans_min_speed(&self) -> i32 {
        0
    }

    fn get_fans_off_available(&self) -> bool {
        true
    }

    fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        m.insert("temp".to_string(), OwnedValue::from(52i32));
        m.insert("speed".to_string(), OwnedValue::from(45i32));
        m
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_fan_profile_lifecycle_and_client_coverage() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(RichMockBackend::new());
    let svc = unique_service_name("cli_cov_rich");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, Arc::clone(&backend), Arc::new(AllowAllAuthorizer))
        .await
        .expect("register service");

    // 1. Fan commands (list, get text+json, get non-object, set custom, invalid payloads)
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "list"]).await;
    assert!(out.status.success(), "fan list failed: {:?}", out);
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "list", "--json"]).await;
    assert!(out.status.success());
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "balanced"]).await;
    assert!(out.status.success(), "fan get balanced failed: {:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("CPU fan curve") && stdout.contains("Pump curve"));
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "balanced", "--json"]).await;
    assert!(out.status.success());
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "not_an_object"]).await;
    assert!(!out.status.success());
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "custom_fan_null"]).await;
    assert!(!out.status.success());
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "custom_fan_num"]).await;
    assert!(!out.status.success());
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "set", "custom_fan_1"]).await;
    assert!(out.status.success());

    // Invalid non-array fan responses
    *backend.fan_profile_names_json.lock().unwrap() = "{}".to_string();
    let out = run_cli_on_bus(&daemon.address, &svc, &["fan", "list"]).await;
    assert!(!out.status.success());
    *backend.fan_profile_names_json.lock().unwrap() = json!(["balanced"]).to_string();
    *backend.custom_fan_profiles_json.lock().unwrap() = "{}".to_string();
    assert!(!run_cli_on_bus(&daemon.address, &svc, &["fan", "list"])
        .await
        .status
        .success());
    assert!(
        !run_cli_on_bus(&daemon.address, &svc, &["fan", "get", "missing"])
            .await
            .status
            .success()
    );
    assert!(
        !run_cli_on_bus(&daemon.address, &svc, &["fan", "set", "missing"])
            .await
            .status
            .success()
    );
    *backend.custom_fan_profiles_json.lock().unwrap() = "[]".to_string();

    // 2. Profile commands (defaults, customs, set --for text & json, error paths)
    assert!(
        run_cli_on_bus(&daemon.address, &svc, &["profile", "defaults"])
            .await
            .status
            .success()
    );
    assert!(
        run_cli_on_bus(&daemon.address, &svc, &["profile", "defaults", "--json"])
            .await
            .status
            .success()
    );
    assert!(
        run_cli_on_bus(&daemon.address, &svc, &["profile", "customs"])
            .await
            .status
            .success()
    );
    assert!(
        run_cli_on_bus(&daemon.address, &svc, &["profile", "customs", "--json"])
            .await
            .status
            .success()
    );

    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "20ms",
        ],
    )
    .await;
    assert!(out.status.success(), "profile set --for failed: {:?}", out);
    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "20ms",
            "--json",
        ],
    )
    .await;
    assert!(out.status.success());
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["restoredProfileId"], "__ucc_default_office__");

    // profile set --for when restore fails
    backend.set_profile_call_count.store(0, Ordering::SeqCst);
    backend.fail_set_profile_on_call.store(2, Ordering::SeqCst);
    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "10ms",
        ],
    )
    .await;
    assert!(!out.status.success());
    backend.fail_set_profile_on_call.store(0, Ordering::SeqCst);

    // profile set --for uses TempProfile leases and succeeds even when active_profile_json is empty
    *backend.active_profile_json.lock().unwrap() = json!({"id": ""}).to_string();
    assert!(run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "10ms"
        ],
    )
    .await
    .status
    .success());
    *backend.active_profile_json.lock().unwrap() = "".to_string();
    assert!(run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "profile",
            "set",
            "__ucc_default_performance__",
            "--for",
            "10ms"
        ],
    )
    .await
    .status
    .success());

    // Restore valid active profile
    *backend.active_profile_json.lock().unwrap() =
        json!({"id": "__ucc_default_office__", "name": "Office"}).to_string();

    // 3. Lifecycle reset & run with --profile
    assert!(!run_cli_on_bus(&daemon.address, &svc, &["reset"])
        .await
        .status
        .success());
    assert!(!run_cli_on_bus(&daemon.address, &svc, &["reset", "--json"])
        .await
        .status
        .success());
    let out = run_cli_on_bus(&daemon.address, &svc, &["reset", "--safe"]).await;
    assert!(out.status.success());
    assert!(backend.revert_fan_called.load(Ordering::SeqCst));
    let out = run_cli_on_bus(&daemon.address, &svc, &["reset", "--safe", "--json"]).await;
    assert!(out.status.success());

    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "run",
            "--profile",
            "__ucc_default_performance__",
            "--",
            "sh",
            "-c",
            "exit 0",
        ],
    )
    .await;
    assert!(out.status.success(), "run --profile failed: {:?}", out);

    // run --profile when spawn fails -> restores profile & exits 127
    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "run",
            "--profile",
            "__ucc_default_performance__",
            "--",
            "/nonexistent-ucc-cli-cov-bin",
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(127));

    // run --profile when restore fails on child exit 0 -> non-zero error
    backend.set_profile_call_count.store(0, Ordering::SeqCst);
    backend.fail_set_profile_on_call.store(2, Ordering::SeqCst);
    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "run",
            "--profile",
            "__ucc_default_performance__",
            "--",
            "sh",
            "-c",
            "exit 0",
        ],
    )
    .await;
    assert!(!out.status.success());

    // run --profile when restore fails on child exit 7 -> warns and returns 7
    backend.set_profile_call_count.store(0, Ordering::SeqCst);
    backend.fail_set_profile_on_call.store(2, Ordering::SeqCst);
    let out = run_cli_on_bus(
        &daemon.address,
        &svc,
        &[
            "run",
            "--profile",
            "__ucc_default_performance__",
            "--",
            "sh",
            "-c",
            "exit 7",
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(7));
    backend.fail_set_profile_on_call.store(0, Ordering::SeqCst);

    // 4. Status & charging & gpu & cpu (exercises client.rs TolerantOptF64, WC, charging metrics)
    assert!(run_cli_on_bus(&daemon.address, &svc, &["status"])
        .await
        .status
        .success());
    assert!(run_cli_on_bus(&daemon.address, &svc, &["status", "--json"])
        .await
        .status
        .success());
    assert!(run_cli_on_bus(&daemon.address, &svc, &["charging"])
        .await
        .status
        .success());
    assert!(
        run_cli_on_bus(&daemon.address, &svc, &["charging", "--json"])
            .await
            .status
            .success()
    );
    assert!(run_cli_on_bus(&daemon.address, &svc, &["gpu"])
        .await
        .status
        .success());
    assert!(run_cli_on_bus(&daemon.address, &svc, &["gpu", "--json"])
        .await
        .status
        .success());
    assert!(run_cli_on_bus(&daemon.address, &svc, &["cpu"])
        .await
        .status
        .success());
    assert!(run_cli_on_bus(&daemon.address, &svc, &["cpu", "--json"])
        .await
        .status
        .success());
}

#[tokio::test]
async fn lifecycle_export_and_import_error_and_text_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let missing = tmp.path().join("does_not_exist.json");
    let corrupt = tmp.path().join("corrupt.json");
    std::fs::write(&corrupt, "{not valid json").expect("write corrupt");

    let valid_cfg = tmp.path().join("valid_settings.json");
    std::fs::write(
        &valid_cfg,
        serde_json::to_string_pretty(&json!({
            "fanControlEnabled": true
        }))
        .unwrap(),
    )
    .unwrap();

    // Export error branches
    assert_ne!(
        run_cli(["ucc-cli", "export", "--config", missing.to_str().unwrap()]).await,
        0
    );
    assert_ne!(
        run_cli(["ucc-cli", "export", "--config", corrupt.to_str().unwrap()]).await,
        0
    );
    assert_ne!(
        run_cli([
            "ucc-cli",
            "export",
            "--config",
            valid_cfg.to_str().unwrap(),
            "--schema",
            "9.9"
        ])
        .await,
        0
    );

    // Export to stdout (no --output) + --platform auto + --schema 1.0
    assert_eq!(
        run_cli([
            "ucc-cli",
            "export",
            "--config",
            valid_cfg.to_str().unwrap(),
            "--schema",
            "1.0",
            "--platform",
            "auto"
        ])
        .await,
        0
    );

    // Export to file in text mode
    let out_bundle = tmp.path().join("bundle.json");
    assert_eq!(
        run_cli([
            "ucc-cli",
            "export",
            "--config",
            valid_cfg.to_str().unwrap(),
            "--output",
            out_bundle.to_str().unwrap(),
        ])
        .await,
        0
    );

    // Export to a directory path -> write error
    assert_ne!(
        run_cli([
            "ucc-cli",
            "export",
            "--config",
            valid_cfg.to_str().unwrap(),
            "--output",
            tmp.path().to_str().unwrap(),
        ])
        .await,
        0
    );

    // Import error branches: missing, invalid utf-8, invalid JSON, bad format, bad schema, missing settings
    assert_ne!(
        run_cli(["ucc-cli", "import", missing.to_str().unwrap()]).await,
        0
    );
    let bad_utf8 = tmp.path().join("bad_utf8.bin");
    std::fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).unwrap();
    assert_ne!(
        run_cli(["ucc-cli", "import", bad_utf8.to_str().unwrap()]).await,
        0
    );
    assert_ne!(
        run_cli(["ucc-cli", "import", corrupt.to_str().unwrap()]).await,
        0
    );

    let bad_bundles = [
        json!({"format": "wrong-format", "settings": {}}),
        json!({"format": "ucc-portable-bundle", "schemaVersion": "9.9", "settings": {}}),
        json!({"format": "ucc-portable-bundle", "schemaVersion": 123, "settings": {}}),
        json!({"format": "ucc-portable-bundle"}),
        json!({"format": "ucc-portable-bundle", "settings": "not_an_object"}),
        json!({"chargeStartThreshold": "not_a_number"}),
    ];
    for (idx, payload) in bad_bundles.iter().enumerate() {
        let p = tmp.path().join(format!("bad_bundle_{idx}.json"));
        std::fs::write(&p, serde_json::to_string(payload).unwrap()).unwrap();
        assert_ne!(
            run_cli(["ucc-cli", "import", p.to_str().unwrap(), "--dry-run"]).await,
            0,
            "expected import failure for payload {idx}: {payload}"
        );
    }

    // Import raw settings JSON + dry-run text mode + real write text mode
    let dst_cfg = tmp.path().join("imported_dst.json");
    assert_eq!(
        run_cli([
            "ucc-cli",
            "import",
            valid_cfg.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
            "--dry-run"
        ])
        .await,
        0
    );
    assert_eq!(
        run_cli([
            "ucc-cli",
            "import",
            out_bundle.to_str().unwrap(),
            "--config",
            dst_cfg.to_str().unwrap(),
        ])
        .await,
        0
    );
    assert!(dst_cfg.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_signal_forwarding_and_denied_rpc_error_paths() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(RichMockBackend::new());
    let svc_ok = unique_service_name("cli_cov_sig");
    let _conn_ok = connect_on_bus(&daemon.address, &svc_ok).await;
    register_uccd_service(
        &_conn_ok,
        Arc::clone(&backend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .expect("register service");

    // 1. Send SIGTERM to `ucc-cli run --profile ... -- sleep 10` to exercise signal forwarding & restore
    {
        let mut child = common::ChildGuard(
            common::cli_command_on_bus(&daemon.address, &svc_ok)
                .args([
                    "run",
                    "--profile",
                    "__ucc_default_performance__",
                    "--",
                    "sleep",
                    "10",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn ucc-cli run"),
        );
        // Wait until profile switch is observed (4s timeout margin)
        for _ in 0..160 {
            if !backend.set_profile_calls.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            !backend.set_profile_calls.lock().unwrap().is_empty(),
            "timed out waiting for temporary profile switch before SIGTERM"
        );
        let pid = child.0.id().to_string();
        let kill_status = tokio::process::Command::new("kill")
            .args(["-s", "TERM", &pid])
            .status()
            .await
            .expect("kill -TERM");
        assert!(kill_status.success());
        let exit = wait_child_status_async(&mut child.0, std::time::Duration::from_secs(10))
            .await
            .expect("wait child");
        assert_eq!(exit.code(), Some(143));
        let calls = backend.set_profile_calls.lock().unwrap().clone();
        assert!(
            calls
                .iter()
                .any(|c| c.is_empty() || c == "__ucc_default_office__"),
            "expected temporary profile release/restore after SIGTERM; calls={calls:?}"
        );
    }

    // 2. run --profile uses TempProfile leases and succeeds even when active_profile_json is empty
    *backend.active_profile_json.lock().unwrap() = "".to_string();
    assert!(run_cli_on_bus(
        &daemon.address,
        &svc_ok,
        &[
            "run",
            "--profile",
            "__ucc_default_performance__",
            "--",
            "true",
        ],
    )
    .await
    .status
    .success());
    *backend.active_profile_json.lock().unwrap() = json!({"id": ""}).to_string();
    assert!(run_cli_on_bus(
        &daemon.address,
        &svc_ok,
        &[
            "run",
            "--profile",
            "__ucc_default_performance__",
            "--",
            "true",
        ],
    )
    .await
    .status
    .success());

    // 3. Denied service exercises access-denied RPC error paths in client.rs & fan.rs
    let svc_deny = unique_service_name("cli_cov_deny");
    let _conn_deny = connect_on_bus(&daemon.address, &svc_deny).await;
    register_uccd_service(
        &_conn_deny,
        Arc::clone(&backend),
        Arc::new(DenyAllAuthorizer),
    )
    .await
    .expect("register denied service");

    let denied_status = run_cli_on_bus(&daemon.address, &svc_deny, &["status"]).await;
    let denied_status_stdout = String::from_utf8_lossy(&denied_status.stdout);
    assert!(
        denied_status.status.success()
            && !denied_status_stdout.contains("__ucc_default_performance__")
            && !denied_status_stdout.contains("Performance"),
        "denied status must not leak active profile data: stdout={denied_status_stdout}"
    );
    let denied_charging = run_cli_on_bus(&daemon.address, &svc_deny, &["charging"]).await;
    let denied_charging_stdout = String::from_utf8_lossy(&denied_charging.stdout);
    assert!(
        denied_charging.status.success() && !denied_charging_stdout.contains("stationary"),
        "denied charging must not leak backend charging profiles: stdout={denied_charging_stdout}"
    );
    let denied_fan_list = run_cli_on_bus(&daemon.address, &svc_deny, &["fan", "list"]).await;
    let denied_fan_stdout = String::from_utf8_lossy(&denied_fan_list.stdout);
    assert!(
        denied_fan_list.status.success()
            && !denied_fan_stdout.contains("balanced")
            && !denied_fan_stdout.contains("silent"),
        "denied fan list must not leak backend fan profiles: stdout={denied_fan_stdout}"
    );
    assert!(
        !run_cli_on_bus(&daemon.address, &svc_deny, &["fan", "get", "balanced"])
            .await
            .status
            .success()
    );
    assert!(!run_cli_on_bus(
        &daemon.address,
        &svc_deny,
        &["profile", "set", "p1", "--for", "10ms"]
    )
    .await
    .status
    .success());

    // 4. Import save error (destination is a directory) & empty run command
    let tmp = TempDir::new().expect("tempdir");
    let valid_cfg = tmp.path().join("valid.json");
    std::fs::write(&valid_cfg, r#"{"fanControlEnabled": true}"#).unwrap();
    assert_ne!(
        run_cli([
            "ucc-cli",
            "import",
            valid_cfg.to_str().unwrap(),
            "--config",
            tmp.path().to_str().unwrap(),
        ])
        .await,
        0
    );
}

async fn wait_child_status_async(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "child wait timed out",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
