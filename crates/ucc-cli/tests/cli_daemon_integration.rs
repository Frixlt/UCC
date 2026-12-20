// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]
mod common;

use common::{cli_async_command_on_bus, connect_on_bus, unique_service_name, PrivateDbusDaemon};
use std::sync::Arc;
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend};

struct CliTestBackend;

impl UccdBackend for CliTestBackend {
    fn get_power_state(&self) -> String {
        "power_ac".to_string()
    }

    fn get_active_profile_json(&self) -> String {
        r#"{"id":"office","name":"Office Mode","tdpPl1":45,"tdpPl2":65}"#.to_string()
    }

    fn get_profiles_json(&self) -> String {
        r#"[{"id":"office","name":"Office"},{"id":"balanced","name":"Balanced"},{"id":"performance","name":"Performance"}]"#.to_string()
    }

    fn get_default_profiles_json(&self) -> String {
        r#"[{"id":"office","name":"Office"},{"id":"balanced","name":"Balanced"},{"id":"performance","name":"Performance"}]"#.to_string()
    }

    fn get_custom_profiles_json(&self) -> String {
        "[]".to_string()
    }

    fn get_display_brightness(&self) -> i32 {
        85
    }

    fn get_water_cooler_connected(&self) -> bool {
        false
    }

    fn get_current_charging_profile(&self) -> String {
        "balanced".to_string()
    }

    fn get_charging_profiles_available(&self) -> String {
        r#"["standard","express","balanced"]"#.to_string()
    }

    fn get_fan_profile_names(&self) -> String {
        r#"[{"id":"office","name":"office"},{"id":"balanced","name":"balanced"},{"id":"turbo","name":"turbo"}]"#.to_string()
    }

    fn get_fan_profile(&self, name: &str) -> String {
        match name {
            "office" | "balanced" | "turbo" => format!(
                r#"{{"name":"{name}","tableCPU":[{{"temp":40,"speed":25}},{{"temp":80,"speed":95}}]}}"#
            ),
            _ => "{}".to_string(),
        }
    }
}

async fn start_test_daemon() -> (PrivateDbusDaemon, String, zbus::connection::Connection) {
    let daemon = PrivateDbusDaemon::spawn().await;
    let bus_name = unique_service_name("cli_test");
    let server_conn = connect_on_bus(&daemon.address, &bus_name).await;

    register_uccd_service(
        &server_conn,
        Arc::new(CliTestBackend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .expect("register_uccd_service");

    (daemon, bus_name, server_conn)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cli_status_human_and_json() {
    let (daemon, bus_name, _server) = start_test_daemon().await;

    // 1. Text status output
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("status")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli status");

    assert!(output.status.success(), "Exit code must be 0 for status");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("=== UCC System Status ==="));
    assert!(stdout.contains("power_ac"));
    assert!(stdout.contains("85 %"));

    // 2. JSON status output
    let json_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("status")
            .arg("--json")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli status --json");

    assert!(
        json_output.status.success(),
        "Exit code must be 0 for status --json"
    );
    let json_str = String::from_utf8_lossy(&json_output.stdout);
    let json_val: serde_json::Value =
        serde_json::from_str(&json_str).expect("stdout must be valid JSON");

    assert_eq!(json_val["connected"].as_bool(), Some(true));
    assert_eq!(json_val["powerState"].as_str(), Some("power_ac"));
    assert_eq!(json_val["activeProfile"]["id"].as_str(), Some("office"));
    assert_eq!(
        json_val["activeProfile"]["name"].as_str(),
        Some("Office Mode")
    );
    assert_eq!(json_val["hardware"]["displayBrightness"].as_i64(), Some(85));
    assert_eq!(json_val["waterCooler"]["connected"].as_bool(), Some(false));
    assert_eq!(json_val["charging"]["profile"].as_str(), Some("balanced"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cli_profile_list_human_and_json() {
    let (daemon, bus_name, _server) = start_test_daemon().await;

    // 1. Text profile list output
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("profile")
            .arg("list")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli profile list");

    assert!(
        output.status.success(),
        "Exit code must be 0 for profile list"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Built-in profiles:"));
    assert!(stdout.contains("Office"));
    assert!(stdout.contains("Balanced"));
    assert!(stdout.contains("Performance"));

    // 2. JSON profile list output
    let json_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("profile")
            .arg("list")
            .arg("--json")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli profile list --json");

    assert!(
        json_output.status.success(),
        "Exit code must be 0 for profile list --json"
    );
    let json_str = String::from_utf8_lossy(&json_output.stdout);
    let json_val: serde_json::Value =
        serde_json::from_str(&json_str).expect("stdout must be valid JSON");

    let arr = json_val["builtin"]
        .as_array()
        .expect("must be a JSON array of builtin profiles");
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0]["id"].as_str(), Some("office"));
    assert_eq!(arr[1]["id"].as_str(), Some("balanced"));
    assert_eq!(arr[2]["id"].as_str(), Some("performance"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cli_profile_get_human_and_json() {
    let (daemon, bus_name, _server) = start_test_daemon().await;

    // 1. Text profile get
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("profile")
            .arg("get")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli profile get");

    assert!(
        output.status.success(),
        "Exit code must be 0 for profile get"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Profile:") || stdout.contains("Active Profile:"));
    assert!(stdout.contains("office") || stdout.contains("Office"));

    // 2. JSON profile get
    let json_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("profile")
            .arg("get")
            .arg("--json")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli profile get --json");

    assert!(
        json_output.status.success(),
        "Exit code must be 0 for profile get --json"
    );
    let json_str = String::from_utf8_lossy(&json_output.stdout);
    let json_val: serde_json::Value =
        serde_json::from_str(&json_str).expect("stdout must be valid JSON");

    assert_eq!(json_val["id"].as_str(), Some("office"));
    assert_eq!(json_val["name"].as_str(), Some("Office Mode"));
    assert_eq!(json_val["tdpPl1"].as_i64(), Some(45));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cli_fan_human_and_json() {
    let (daemon, bus_name, _server) = start_test_daemon().await;

    // 1. Text fan output
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("fan")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli fan");

    assert!(output.status.success(), "Exit code must be 0 for fan");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Fan profiles:"));
    assert!(stdout.contains("office"));

    // 2. JSON fan output
    let json_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("fan")
            .arg("--json")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli fan --json");

    assert!(
        json_output.status.success(),
        "Exit code must be 0 for fan --json"
    );
    let json_str = String::from_utf8_lossy(&json_output.stdout);
    let json_val: serde_json::Value =
        serde_json::from_str(&json_str).expect("stdout must be valid JSON");

    assert!(json_val["builtin"].is_array() || json_val["availableFanProfiles"].is_array());

    // 3. Text fan get profile output
    let get_text_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .args(["fan", "get", "office"])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli fan get office");
    assert!(
        get_text_output.status.success(),
        "Exit code must be 0 for fan get office"
    );
    let get_text = String::from_utf8_lossy(&get_text_output.stdout);
    assert!(
        get_text.contains("CPU fan curve:")
            && get_text.contains("40")
            && get_text.contains("25")
            && get_text.contains("80")
            && get_text.contains("95"),
        "fan get office must render tableCPU curve rows, got:\n{get_text}"
    );

    // 4. JSON fan get profile output
    let get_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("fan")
            .arg("get")
            .arg("office")
            .arg("--json")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli fan get office --json");

    assert!(
        get_output.status.success(),
        "Exit code must be 0 for fan get --json"
    );
    let get_json_str = String::from_utf8_lossy(&get_output.stdout);
    let get_json: serde_json::Value =
        serde_json::from_str(&get_json_str).expect("stdout must be valid JSON");
    assert_eq!(get_json["name"].as_str(), Some("office"));
    assert_eq!(get_json["tableCPU"].as_array().map(Vec::len), Some(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cli_exit_codes_on_errors() {
    let (daemon, bus_name, _server) = start_test_daemon().await;

    // 1. Unknown command -> non-zero exit code
    let unknown_cmd = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("nonexistent_command_xyz")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run unknown command");

    assert!(
        !unknown_cmd.status.success(),
        "Exit code must be non-zero for unknown command"
    );

    // 2. Unknown subcommand -> non-zero exit code
    let unknown_sub = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("profile")
            .arg("unsupported_subcmd")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run unknown subcommand");

    assert!(
        !unknown_sub.status.success(),
        "Exit code must be non-zero for unknown subcommand"
    );

    // 3. Daemon unavailable / unreachable service -> non-zero exit code
    let offline_output = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .arg("status")
            .env("UCCD_DBUS_SERVICE", "com.uniwill.uccd.offline_daemon_xyz")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run with offline daemon");

    assert!(
        !offline_output.status.success(),
        "Exit code must be non-zero when daemon is unreachable"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ta_18_fan_get_missing_profile_fails_in_text_and_json_modes() {
    let (daemon, bus_name, _server) = start_test_daemon().await;

    for extra_args in [&[][..], &["--json"][..]] {
        let mut cmd = cli_async_command_on_bus(&daemon.address, &bus_name);
        cmd.args(["fan", "get", "nonexistent-profile"]);
        cmd.args(extra_args);
        let out = tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
            .await
            .expect("ucc-cli fan get missing timed out")
            .expect("run ucc-cli fan get missing");

        assert!(
            !out.status.success(),
            "missing fan profile must fail with args {extra_args:?}"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if extra_args.is_empty() {
            assert!(
                stdout.trim().is_empty(),
                "missing fan profile must not emit stdout in text mode, got: {stdout}"
            );
            assert!(
                stderr.contains("nonexistent-profile") && stderr.contains("not found"),
                "stderr must explain missing fan profile, got: {stderr}"
            );
        } else {
            let val: serde_json::Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|e| panic!("expected JSON error on stdout, got '{stdout}': {e}"));
            assert_eq!(val.get("ok").and_then(|v| v.as_bool()), Some(false));
            let err = val.get("error").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                err.contains("nonexistent-profile") && err.contains("not found"),
                "JSON error must explain missing fan profile, got: {val}"
            );
        }
    }

    let valid = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, &bus_name)
            .args(["fan", "get", "balanced", "--json"])
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("run ucc-cli fan get balanced --json");
    assert!(valid.status.success());
}
