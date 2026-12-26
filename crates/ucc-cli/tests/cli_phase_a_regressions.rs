// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]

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
    cli_async_command_on_bus, connect_and_serve_on_bus, connect_on_bus, run_cli_on_bus_timeout,
    unique_service_name, PrivateDbusDaemon,
};
use serde_json::{json, Value};
use std::collections::HashMap;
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
    register_uccd_service, AllowAllAuthorizer, DenyAllAuthorizer, UccdBackend, DBUS_PATH,
    DBUS_SERVICE,
};
use zbus::zvariant::OwnedValue;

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
    let daemon = PrivateDbusDaemon::spawn().await;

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
    )
    .await;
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
    )
    .await;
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
    )
    .await;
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

struct EndOnlyChargingBackend {
    ops: Mutex<Vec<String>>,
}

impl UccdBackend for EndOnlyChargingBackend {
    fn get_charge_start_available_thresholds(&self) -> String {
        "[]".to_string()
    }

    fn get_charge_end_available_thresholds(&self) -> String {
        "[60, 80, 100]".to_string()
    }

    fn set_charge_start_threshold(&self, value: i32) -> bool {
        self.ops.lock().unwrap().push(format!("start:{value}"));
        true
    }

    fn set_charge_end_threshold(&self, value: i32) -> bool {
        self.ops.lock().unwrap().push(format!("end:{value}"));
        true
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn charging_set_thresholds_end_only_emits_partial_json_indicator() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(EndOnlyChargingBackend {
        ops: Mutex::new(Vec::new()),
    });
    let svc = unique_service_name("ch_end_only");
    let _conn = connect_on_bus(&daemon.address, &svc).await;
    register_uccd_service(&_conn, backend.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let out = run_cli_on_bus_timeout(
        &daemon.address,
        &svc,
        "10s",
        &["charging", "set-thresholds", "40", "80", "--json"],
    )
    .await;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(backend.ops.lock().unwrap().as_slice(), ["end:80"]);

    let json: Value = serde_json::from_slice(&out.stdout).expect("JSON output");
    assert_eq!(json["ok"], json!(true));
    assert_eq!(json["partial"], json!(true));
    assert_eq!(json["appliedStart"], json!(false));
    assert_eq!(json["appliedEnd"], json!(true));
    let warning = json["warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("start threshold (40) was not applied"),
        "unexpected warning: {warning}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Warning:"),
        "expected stderr warning: {stderr}"
    );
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

    let daemon = PrivateDbusDaemon::spawn().await;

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
    )
    .await;
    assert!(ok_default.status.success(), "{ok_default:?}");
    let payload: Value =
        serde_json::from_str(&kb100.written.lock().unwrap()[0]).expect("valid payload JSON");
    assert_eq!(payload["brightness"].as_i64(), Some(100));

    let too_high = run_cli_on_bus_timeout(
        &daemon.address,
        &svc100,
        "10s",
        &["keyboard", "color", "10", "20", "30", "150"],
    )
    .await;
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
    )
    .await;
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
    let daemon = PrivateDbusDaemon::spawn().await;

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
    )
    .await;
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
    let offline_out =
        run_cli_on_bus_timeout(&daemon.address, &missing_svc, "10s", &["status"]).await;
    assert_eq!(offline_out.status.code(), Some(2));
    let offline_stderr = String::from_utf8_lossy(&offline_out.stderr);
    assert!(
        offline_stderr.contains(&missing_svc) && offline_stderr.contains("session bus"),
        "connect error must reference actual service and session bus, got: {offline_stderr}"
    );

    // 3. Invalid BusName -> rejected with exit code 2 before NameHasOwner
    let invalid_name_out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(&daemon.address, "not valid bus name!")
            .arg("status")
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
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

    let status_out =
        run_cli_on_bus_timeout(&daemon.address, &ok_svc, "10s", &["status", "--json"]).await;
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
        let out = run_cli_on_bus_timeout(&daemon.address, &ok_svc, "10s", args).await;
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

#[derive(Clone, Copy)]
enum FaultMode {
    AccessDenied,
    ServiceUnknown,
}

struct MockFaultyUccd {
    mode: FaultMode,
    wc_ok_false: bool,
    charging_fail_end: bool,
}

impl MockFaultyUccd {
    fn fault(&self) -> zbus::fdo::Error {
        match self.mode {
            FaultMode::AccessDenied => {
                zbus::fdo::Error::AccessDenied("Polkit denied action".to_string())
            }
            FaultMode::ServiceUnknown => {
                zbus::fdo::Error::ServiceUnknown("uccd service vanished".to_string())
            }
        }
    }
}

#[zbus::interface(name = "com.uniwill.uccd")]
impl MockFaultyUccd {
    #[zbus(name = "GetDeviceName")]
    async fn get_device_name(&self) -> zbus::fdo::Result<String> {
        Ok("MockLaptop".to_string())
    }

    #[zbus(name = "GetDisplayBrightness")]
    async fn get_display_brightness(&self) -> zbus::fdo::Result<i32> {
        Err(self.fault())
    }

    #[zbus(name = "GetWebcamSWStatus")]
    async fn get_webcam_sw_status(&self) -> zbus::fdo::Result<bool> {
        Err(self.fault())
    }

    #[zbus(name = "GetFnLockStatus")]
    async fn get_fn_lock_status(&self) -> zbus::fdo::Result<bool> {
        Err(self.fault())
    }

    #[zbus(name = "GetWaterCoolerSupported")]
    async fn get_water_cooler_supported(&self) -> zbus::fdo::Result<bool> {
        if self.wc_ok_false {
            Ok(false)
        } else {
            Err(self.fault())
        }
    }

    #[zbus(name = "GetFanProfileNames")]
    async fn get_fan_profile_names(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetCustomFanProfilesJSON")]
    async fn get_custom_fan_profiles_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetFanProfile")]
    async fn get_fan_profile(&self, _name: &str) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetDefaultProfilesJSON")]
    async fn get_default_profiles_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetCustomProfilesJSON")]
    async fn get_custom_profiles_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetProfilesJSON")]
    async fn get_profiles_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetSettingsJSON")]
    async fn get_settings_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetSystemInfoJSON")]
    async fn get_system_info_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetPowerState")]
    async fn get_power_state(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn get_active_profile_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetPowerPolicyJSON")]
    async fn get_power_policy_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetFanDataCPU")]
    async fn get_fan_data_cpu(&self) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        Err(self.fault())
    }

    #[zbus(name = "GetCpuFrequencyMHz")]
    async fn get_cpu_frequency_mhz(&self) -> zbus::fdo::Result<i32> {
        Err(self.fault())
    }

    #[zbus(name = "GetCpuPowerValuesJSON")]
    async fn get_cpu_power_values_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetDGpuInfoValuesJSON")]
    async fn get_dgpu_info_values_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetFanDataGPU1")]
    async fn get_fan_data_gpu1(&self) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        Err(self.fault())
    }

    #[zbus(name = "GetFanDataGPU2")]
    async fn get_fan_data_gpu2(&self) -> zbus::fdo::Result<HashMap<String, OwnedValue>> {
        Err(self.fault())
    }

    #[zbus(name = "GetIGpuInfoValuesJSON")]
    async fn get_igpu_info_values_json(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetChargingProfilesAvailable")]
    async fn get_charging_profiles_available(&self) -> zbus::fdo::Result<String> {
        Err(self.fault())
    }

    #[zbus(name = "GetChargeStartThreshold")]
    async fn get_charge_start_threshold(&self) -> zbus::fdo::Result<i32> {
        Ok(40)
    }

    #[zbus(name = "GetChargeEndThreshold")]
    async fn get_charge_end_threshold(&self) -> zbus::fdo::Result<i32> {
        Ok(80)
    }

    #[zbus(name = "SetChargeStartThreshold")]
    async fn set_charge_start_threshold(&self, _value: i32) -> zbus::fdo::Result<bool> {
        if self.charging_fail_end {
            Ok(true)
        } else {
            Err(self.fault())
        }
    }

    #[zbus(name = "SetChargeEndThreshold")]
    async fn set_charge_end_threshold(&self, _value: i32) -> zbus::fdo::Result<bool> {
        if self.charging_fail_end {
            Err(self.fault())
        } else {
            Ok(true)
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round2_p2_access_denied_and_transport_exit_codes_across_commands() {
    let daemon = PrivateDbusDaemon::spawn().await;

    for (tag, mode, expected_code) in [
        ("denied", FaultMode::AccessDenied, 1),
        ("transport", FaultMode::ServiceUnknown, 2),
    ] {
        // 1. Standard faulty backend for hardware, cooler, fan, profile, and charging (end-then-start)
        let svc = unique_service_name(&format!("r2_{tag}"));
        let _conn = connect_and_serve_on_bus(
            &daemon.address,
            &svc,
            DBUS_PATH,
            MockFaultyUccd {
                mode,
                wc_ok_false: false,
                charging_fail_end: false,
            },
        )
        .await;

        let cases: &[&[&str]] = &[
            &["brightness", "get"],
            &["webcam", "get"],
            &["fnlock", "get"],
            &["cooler", "status"],
            &["fan", "list"],
            &["fan", "get", "silent"],
            &["fan", "set", "silent"],
            &["profile", "list"],
            &["profile", "get", "balanced"],
            &["charging", "set-thresholds", "50", "90"],
        ];

        for args in cases {
            let out = run_cli_on_bus_timeout(&daemon.address, &svc, "10s", args).await;
            assert_eq!(
                out.status.code(),
                Some(expected_code),
                "mode={tag} args={args:?} expected exit {expected_code}, got: {out:?}"
            );
            if matches!(mode, FaultMode::AccessDenied) {
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    stderr.contains("Permission denied") && stderr.contains("Polkit"),
                    "mode={tag} args={args:?} must report Polkit permission denied, got: {stderr}"
                );
            }
        }

        // 2. Charging start-then-end (lowering end threshold from 80 to 70 -> second write fails)
        let ch_svc = unique_service_name(&format!("r2_ch_end_{tag}"));
        let _ch_conn = connect_and_serve_on_bus(
            &daemon.address,
            &ch_svc,
            DBUS_PATH,
            MockFaultyUccd {
                mode,
                wc_ok_false: false,
                charging_fail_end: true,
            },
        )
        .await;
        let ch_out = run_cli_on_bus_timeout(
            &daemon.address,
            &ch_svc,
            "10s",
            &["charging", "set-thresholds", "30", "70"],
        )
        .await;
        assert_eq!(
            ch_out.status.code(),
            Some(expected_code),
            "charging start-then-end mode={tag} expected exit {expected_code}, got: {ch_out:?}"
        );
        if matches!(mode, FaultMode::AccessDenied) {
            let stderr = String::from_utf8_lossy(&ch_out.stderr);
            assert!(
                stderr.contains("Permission denied") && stderr.contains("Polkit"),
                "charging start-then-end must report Polkit permission denied, got: {stderr}"
            );
        }

        // 3. Status with GetWaterCoolerSupported=Ok(false) while all other status RPCs fail
        let st_svc = unique_service_name(&format!("r2_status_{tag}"));
        let _st_conn = connect_and_serve_on_bus(
            &daemon.address,
            &st_svc,
            DBUS_PATH,
            MockFaultyUccd {
                mode,
                wc_ok_false: true,
                charging_fail_end: false,
            },
        )
        .await;
        let st_out = run_cli_on_bus_timeout(&daemon.address, &st_svc, "10s", &["status"]).await;
        assert_eq!(
            st_out.status.code(),
            Some(expected_code),
            "status (wc_ok_false) mode={tag} expected exit {expected_code}, got: {st_out:?}"
        );
        if matches!(mode, FaultMode::AccessDenied) {
            let stderr = String::from_utf8_lossy(&st_out.stderr);
            assert!(
                stderr.contains("Permission denied") && stderr.contains("Polkit"),
                "status must report Polkit permission denied even when wc_ok_false, got: {stderr}"
            );
        }
    }
}

#[test]
fn offline_toggle_and_charging_threshold_args_exit_1_before_dbus() {
    let exe = env!("CARGO_BIN_EXE_ucc-cli");
    for args in [
        &["webcam", "set", "bogus"][..],
        &["fnlock", "set", "maybe"][..],
        &["charging", "set-thresholds", "80", "40"][..],
        &["charging", "set-thresholds", "50", "50"][..],
    ] {
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args)
            .env(
                "DBUS_SYSTEM_BUS_ADDRESS",
                "unix:path=/nonexistent/ucc-test-bus",
            )
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent/ucc-test-bus",
            );
        let out = run_output_with_timeout(&mut cmd, std::time::Duration::from_secs(15))
            .expect("spawn ucc-cli");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit code 1 (arg validation) for {args:?}, got {:?} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn end_only_charging_set_thresholds_skips_start_threshold_and_status_reports_thresholds() {
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
    use std::sync::Arc;

    struct EndOnlyChargingUccd {
        end_thr: Arc<AtomicI32>,
        start_writes: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "com.uniwill.uccd")]
    impl EndOnlyChargingUccd {
        #[zbus(name = "GetDeviceName")]
        async fn get_device_name(&self) -> String {
            "X6AR55xY".to_string()
        }
        #[zbus(name = "GetChargingProfilesAvailable")]
        async fn get_charging_profiles_available(&self) -> String {
            "[]".to_string()
        }
        #[zbus(name = "GetChargingPrioritiesAvailable")]
        async fn get_charging_priorities_available(&self) -> String {
            "[]".to_string()
        }
        #[zbus(name = "GetCurrentChargingProfile")]
        async fn get_current_charging_profile(&self) -> String {
            String::new()
        }
        #[zbus(name = "GetCurrentChargingPriority")]
        async fn get_current_charging_priority(&self) -> String {
            String::new()
        }
        #[zbus(name = "GetChargeType")]
        async fn get_charge_type(&self) -> String {
            String::new()
        }
        #[zbus(name = "GetChargeStartAvailableThresholds")]
        async fn get_charge_start_available_thresholds(&self) -> String {
            "[]".to_string()
        }
        #[zbus(name = "GetChargeEndAvailableThresholds")]
        async fn get_charge_end_available_thresholds(&self) -> String {
            "[80,90,100]".to_string()
        }
        #[zbus(name = "GetChargeStartThreshold")]
        async fn get_charge_start_threshold(&self) -> i32 {
            -1
        }
        #[zbus(name = "GetChargeEndThreshold")]
        async fn get_charge_end_threshold(&self) -> i32 {
            self.end_thr.load(Ordering::SeqCst)
        }
        #[zbus(name = "SetChargeStartThreshold")]
        async fn set_charge_start_threshold(&self, _val: i32) -> bool {
            self.start_writes.fetch_add(1, Ordering::SeqCst);
            false
        }
        #[zbus(name = "SetChargeEndThreshold")]
        async fn set_charge_end_threshold(&self, val: i32) -> bool {
            self.end_thr.store(val, Ordering::SeqCst);
            true
        }
    }

    let daemon = PrivateDbusDaemon::spawn().await;
    let addr = daemon.address.clone();
    let end_thr = Arc::new(AtomicI32::new(100));
    let start_writes = Arc::new(AtomicUsize::new(0));
    let svc = common::unique_service_name("endonly");
    let _conn = zbus::connection::Builder::address(addr.as_str())
        .unwrap()
        .name(svc.as_str())
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            EndOnlyChargingUccd {
                end_thr: Arc::clone(&end_thr),
                start_writes: Arc::clone(&start_writes),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    // Lowering end (100 -> 80) and raising end (80 -> 90) must both succeed without calling SetChargeStartThreshold.
    let exe = env!("CARGO_BIN_EXE_ucc-cli");
    for (s, e, expected) in [("40", "80", 80), ("60", "90", 90)] {
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio::process::Command::new(exe)
                .args(["charging", "set-thresholds", s, e])
                .env("DBUS_SESSION_BUS_ADDRESS", &addr)
                .env("UCCD_DBUS_SESSION", "1")
                .env("UCCD_DBUS_SERVICE", &svc)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("ucc-cli command timed out")
        .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "set-thresholds {s} {e} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(end_thr.load(Ordering::SeqCst), expected);
    }
    assert_eq!(start_writes.load(Ordering::SeqCst), 0);

    // charging status --json must report available=true and endThreshold=90 even with empty charging profiles.
    let status_out = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tokio::process::Command::new(exe)
            .args(["--json", "charging", "status"])
            .env("DBUS_SESSION_BUS_ADDRESS", &addr)
            .env("UCCD_DBUS_SESSION", "1")
            .env("UCCD_DBUS_SERVICE", &svc)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(parsed["available"], serde_json::json!(true));
    assert_eq!(parsed["endThreshold"], serde_json::json!(90));
}

fn run_output_with_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "subprocess timed out",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}
