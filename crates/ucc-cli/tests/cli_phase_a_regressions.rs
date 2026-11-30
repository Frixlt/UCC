// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for Phase A Round 1 hardening fixes in `ucc-cli`:
//! 1. RPC timeouts (`DEFAULT_RPC_TIMEOUT = 12s`, `WRITE_RPC_TIMEOUT = 45s`)
//! 2. Env parsing (`UCCD_DBUS_SESSION` / `UCCD_DBUS_SERVICE`), `BusName` validation, dynamic connect error
//! 3. Read concurrency semaphore (`MAX_CONCURRENT_READ_RPCS = 6 <= 8`)
//! 4. Charging threshold write ordering (when `prev_end == None`), fallback, and `RollbackStatus`
//! 5. Keyboard `color` validation against `maxBrightness`
//! 6. `AccessDenied` (exit 1) vs transport/connect error (exit 2), empty `get_power_state()`,
//!    and `val.is_array()` enforcement for `GetAvailableGovernors` / `GetAvailableEPPs`.

mod common;

use common::{
    cli_command_on_bus, connect_on_bus, run_cli_on_bus_timeout, unique_service_name,
    PrivateDbusDaemon,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use ucc_cli::client::{
    daemon_connect_error, parse_env_bool, resolve_dbus_target, DbusTarget, DEFAULT_RPC_TIMEOUT,
    MAX_CONCURRENT_READ_RPCS, WRITE_RPC_TIMEOUT,
};
use ucc_cli::commands::charging::{
    choose_threshold_write_order, format_threshold_rollback_error, RollbackStatus,
    ThresholdWriteOrder,
};
use ucc_cli::commands::cpu::parse_daemon_json_array;
use ucc_cli::commands::keyboard::resolve_keyboard_brightness;
use ucc_dbus::{
    register_uccd_service, AllowAllAuthorizer, DenyAllAuthorizer, UccdBackend, DBUS_SERVICE,
};

#[test]
fn timeout_and_semaphore_constants_match_phase_a_bounds() {
    assert_eq!(DEFAULT_RPC_TIMEOUT, std::time::Duration::from_secs(12));
    assert_eq!(WRITE_RPC_TIMEOUT, std::time::Duration::from_secs(45));
    assert_eq!(MAX_CONCURRENT_READ_RPCS, 6);
    const {
        assert!(MAX_CONCURRENT_READ_RPCS <= 8);
    }
}

#[test]
fn env_parsing_and_dynamic_connect_error_regression() {
    assert_eq!(parse_env_bool("1"), Some(true));
    assert_eq!(parse_env_bool("true"), Some(true));
    assert_eq!(parse_env_bool("yes"), Some(true));
    assert_eq!(parse_env_bool("on"), Some(true));
    assert_eq!(parse_env_bool("0"), Some(false));
    assert_eq!(parse_env_bool("false"), Some(false));
    assert_eq!(parse_env_bool("no"), Some(false));
    assert_eq!(parse_env_bool("off"), Some(false));
    assert_eq!(parse_env_bool(""), None);

    // Explicit UCCD_DBUS_SESSION overrides custom_service.is_some()
    assert_eq!(
        resolve_dbus_target(Some("  org.custom.uccd  "), Some("off")),
        DbusTarget {
            service_name: "org.custom.uccd".to_string(),
            use_session: false,
        }
    );
    assert_eq!(
        resolve_dbus_target(Some("   "), Some("on")),
        DbusTarget {
            service_name: DBUS_SERVICE.to_string(),
            use_session: true,
        }
    );

    let msg = daemon_connect_error("org.custom.uccd", true);
    assert!(msg.contains("org.custom.uccd on session bus"));
    assert!(!msg.contains("com.uniwill.uccd"));
}

struct ChargingOrderMockBackend {
    prev_start: i32,
    prev_end: i32,
    /// When true, `set_charge_end_threshold` rejects until `start` has been written first.
    require_start_before_end: bool,
    fail_start: bool,
    fail_second_end: bool,
    ops: Mutex<Vec<String>>,
}

impl UccdBackend for ChargingOrderMockBackend {
    fn get_charge_start_threshold(&self) -> i32 {
        self.prev_start
    }

    fn get_charge_end_threshold(&self) -> i32 {
        self.prev_end
    }

    fn set_charge_start_threshold(&self, value: i32) -> bool {
        self.ops.lock().unwrap().push(format!("start:{value}"));
        !self.fail_start
    }

    fn set_charge_end_threshold(&self, value: i32) -> bool {
        let mut ops = self.ops.lock().unwrap();
        let saw_start = ops.iter().any(|op| op.starts_with("start:"));
        let end_count = ops.iter().filter(|op| op.starts_with("end:")).count();
        ops.push(format!("end:{value}"));
        if self.require_start_before_end && !saw_start {
            return false;
        }
        if self.fail_second_end && end_count >= 1 {
            return false;
        }
        value >= 0
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charging_threshold_ordering_fallback_and_rollback_status() {
    let daemon = PrivateDbusDaemon::spawn();

    // 1. prev_start = 60, prev_end = -1 (None), target = (40, 50) -> writes start before end
    assert_eq!(
        choose_threshold_write_order(Some(60), None, 50),
        ThresholdWriteOrder::StartThenEnd
    );
    let b1 = Arc::new(ChargingOrderMockBackend {
        prev_start: 60,
        prev_end: -1,
        require_start_before_end: true,
        fail_start: false,
        fail_second_end: false,
        ops: Mutex::new(Vec::new()),
    });
    let svc1 = unique_service_name("ch_prev_end_none");
    let _c1 = connect_on_bus(&daemon.address, &svc1).await;
    register_uccd_service(&_c1, b1.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();
    let out1 = run_cli_on_bus_timeout(
        &daemon.address,
        &svc1,
        "10s",
        &["charging", "set-thresholds", "40", "50"],
    );
    assert!(out1.status.success(), "{out1:?}");
    assert_eq!(b1.ops.lock().unwrap().as_slice(), ["start:40", "end:50"]);

    // 2. Both prev_start and prev_end are None (-1): end fails first -> fallback to start then end
    let b2 = Arc::new(ChargingOrderMockBackend {
        prev_start: -1,
        prev_end: -1,
        require_start_before_end: true,
        fail_start: false,
        fail_second_end: false,
        ops: Mutex::new(Vec::new()),
    });
    let svc2 = unique_service_name("ch_fallback");
    let _c2 = connect_on_bus(&daemon.address, &svc2).await;
    register_uccd_service(&_c2, b2.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();
    let out2 = run_cli_on_bus_timeout(
        &daemon.address,
        &svc2,
        "10s",
        &["charging", "set-thresholds", "40", "80"],
    );
    assert!(out2.status.success(), "{out2:?}");
    assert_eq!(
        b2.ops.lock().unwrap().as_slice(),
        ["end:80", "start:40", "end:80"]
    );

    // 3. RollbackStatus::NotNeeded (prev_end = -1, start fails) -> JSON & stderr never claim rollback succeeded
    let b3 = Arc::new(ChargingOrderMockBackend {
        prev_start: -1,
        prev_end: -1,
        require_start_before_end: false,
        fail_start: true,
        fail_second_end: false,
        ops: Mutex::new(Vec::new()),
    });
    let svc3 = unique_service_name("ch_rb_none");
    let _c3 = connect_on_bus(&daemon.address, &svc3).await;
    register_uccd_service(&_c3, b3.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();
    let out3 = run_cli_on_bus_timeout(
        &daemon.address,
        &svc3,
        "10s",
        &["charging", "set-thresholds", "40", "80", "--json"],
    );
    assert!(!out3.status.success());
    let json3: Value = serde_json::from_slice(&out3.stdout).expect("JSON error payload");
    let err3 = json3["error"].as_str().unwrap_or("");
    assert!(
        err3.contains("rollback not performed") && !err3.contains("rolled back"),
        "expected NotNeeded rollback message, got: {err3}"
    );

    // 4. RollbackStatus::Succeeded vs Failed unit check
    let msg_ok = format_threshold_rollback_error("start", "end", None, RollbackStatus::Succeeded);
    assert!(msg_ok.contains("rolled back end threshold"));
    let msg_fail = format_threshold_rollback_error("start", "end", None, RollbackStatus::Failed);
    assert!(msg_fail.contains("failed to roll back end threshold"));
}

struct KeyboardMaxBrightnessBackend {
    max_brightness: i32,
    written: Mutex<Vec<String>>,
}

impl UccdBackend for KeyboardMaxBrightnessBackend {
    fn get_keyboard_backlight_capabilities_json(&self) -> String {
        json!({ "zones": 1, "maxBrightness": self.max_brightness }).to_string()
    }

    fn set_keyboard_backlight_states_json(&self, payload: &str) -> bool {
        self.written.lock().unwrap().push(payload.to_string());
        true
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_color_enforces_max_brightness_bounds() {
    assert!(resolve_keyboard_brightness(&json!({"maxBrightness": 0}), None).is_err());
    assert_eq!(
        resolve_keyboard_brightness(&json!({"maxBrightness": 100}), None),
        Ok(100)
    );
    assert!(resolve_keyboard_brightness(&json!({"maxBrightness": 100}), Some(101)).is_err());

    let daemon = PrivateDbusDaemon::spawn();

    // maxBrightness = 100: omitted brightness defaults to 100; explicit 150 is rejected.
    let kb100 = Arc::new(KeyboardMaxBrightnessBackend {
        max_brightness: 100,
        written: Mutex::new(Vec::new()),
    });
    let svc100 = unique_service_name("kb_max100");
    let _c1 = connect_on_bus(&daemon.address, &svc100).await;
    register_uccd_service(&_c1, kb100.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let ok_default = run_cli_on_bus_timeout(
        &daemon.address,
        &svc100,
        "10s",
        &["keyboard", "color", "10", "20", "30"],
    );
    assert!(ok_default.status.success(), "{ok_default:?}");
    let payload: Value =
        serde_json::from_str(&kb100.written.lock().unwrap()[0]).expect("valid payload JSON");
    assert_eq!(payload["brightness"].as_i64(), Some(100));

    let too_high = run_cli_on_bus_timeout(
        &daemon.address,
        &svc100,
        "10s",
        &["keyboard", "color", "10", "20", "30", "150"],
    );
    assert_eq!(too_high.status.code(), Some(1));

    // maxBrightness = 0: rejected as unsupported.
    let kb0 = Arc::new(KeyboardMaxBrightnessBackend {
        max_brightness: 0,
        written: Mutex::new(Vec::new()),
    });
    let svc0 = unique_service_name("kb_max0");
    let _c0 = connect_on_bus(&daemon.address, &svc0).await;
    register_uccd_service(&_c0, kb0.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();
    let unsupported = run_cli_on_bus_timeout(
        &daemon.address,
        &svc0,
        "10s",
        &["keyboard", "color", "10", "20", "30"],
    );
    assert_eq!(unsupported.status.code(), Some(1));
    assert!(kb0.written.lock().unwrap().is_empty());
}

struct EmptyPowerAndBadCpuBackend;

impl UccdBackend for EmptyPowerAndBadCpuBackend {
    fn get_power_state(&self) -> String {
        String::new()
    }

    fn get_display_brightness(&self) -> i32 {
        50
    }

    fn get_available_governors(&self) -> String {
        "{}".to_string()
    }

    fn get_available_epps(&self) -> String {
        "null".to_string()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn access_denied_vs_transport_exit_codes_empty_power_state_and_non_array_cpu_json() {
    let daemon = PrivateDbusDaemon::spawn();

    // 1. AccessDenied (DenyAllAuthorizer) -> exit code 1 with permission/Polkit message
    let denied_svc = unique_service_name("denied");
    let _cd = connect_on_bus(&daemon.address, &denied_svc).await;
    register_uccd_service(
        &_cd,
        Arc::new(EmptyPowerAndBadCpuBackend),
        Arc::new(DenyAllAuthorizer),
    )
    .await
    .unwrap();
    let denied_out = run_cli_on_bus_timeout(
        &daemon.address,
        &denied_svc,
        "10s",
        &["fnlock", "set", "on"],
    );
    assert_eq!(
        denied_out.status.code(),
        Some(1),
        "AccessDenied must exit with code 1, not 2: {denied_out:?}"
    );
    let denied_stderr = String::from_utf8_lossy(&denied_out.stderr);
    assert!(
        denied_stderr.contains("Permission denied") && denied_stderr.contains("Polkit"),
        "AccessDenied must print distinct permission/Polkit message, got: {denied_stderr}"
    );

    // 2. Unreachable service -> exit code 2 with dynamic service name and session bus
    let missing_svc = unique_service_name("offline");
    let offline_out = run_cli_on_bus_timeout(&daemon.address, &missing_svc, "10s", &["status"]);
    assert_eq!(offline_out.status.code(), Some(2));
    let offline_stderr = String::from_utf8_lossy(&offline_out.stderr);
    assert!(
        offline_stderr.contains(&missing_svc) && offline_stderr.contains("session bus"),
        "connect error must reference actual service and session bus, got: {offline_stderr}"
    );

    // 3. Invalid BusName -> rejected with exit code 2 before NameHasOwner
    let invalid_name_out = cli_command_on_bus(&daemon.address, "not valid bus name!")
        .arg("status")
        .output()
        .expect("run with invalid bus name");
    assert_eq!(invalid_name_out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&invalid_name_out.stderr).contains("Invalid D-Bus service name")
    );

    // 4. Empty power state "" treated as None + non-array governors/EPPs rejected
    let ok_svc = unique_service_name("empty_ps_bad_cpu");
    let _co = connect_on_bus(&daemon.address, &ok_svc).await;
    register_uccd_service(
        &_co,
        Arc::new(EmptyPowerAndBadCpuBackend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();

    let status_out = run_cli_on_bus_timeout(&daemon.address, &ok_svc, "10s", &["status", "--json"]);
    assert!(status_out.status.success(), "{status_out:?}");
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("valid status JSON");
    assert!(
        status_json.get("powerState").is_none(),
        "empty power state must be omitted/None, got: {status_json}"
    );

    assert_eq!(
        parse_daemon_json_array("{}", "CPU governors", false),
        Err(1)
    );
    assert_eq!(parse_daemon_json_array("null", "CPU EPPs", false), Err(1));

    for args in [
        &["cpu", "governor"][..],
        &["cpu", "governor", "--json"][..],
        &["cpu", "epp"][..],
        &["cpu", "status"][..],
    ] {
        let out = run_cli_on_bus_timeout(&daemon.address, &ok_svc, "10s", args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "non-array JSON for {args:?} must exit 1: {out:?}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("expected JSON array"),
            "stderr for {args:?} must report expected JSON array, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
