// SPDX-License-Identifier: GPL-3.0-or-later

//! Mandatory v1.0.0 P0/P1 security and contract regression tests for `ucc-dbus`.

use serde_json::json;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;
use ucc_dbus::{
    dispatch_json_rpc_authorized, encode_frame, is_valid_mode_button_action, required_access_level,
    should_try_legacy_action, validate_profile_json, CallerIdentity, DefaultUccdBackend,
    IpcAccessLevel, IpcRequest, MockNamedPipeTransport, NamedPipeServer, PipeAclError,
    PipeAclPolicy, UccdBackend, ACTION_CONTROL, ACTION_MANAGE_HARDWARE, ACTION_READ,
    WINDOWS_PIPE_SDDL,
};

#[test]
fn p0_required_access_level_is_fail_closed_for_unknown_methods() {
    let unknown_req = IpcRequest {
        id: 1,
        method: "TotallyUnknownDangerousMethod".to_string(),
        params: json!({}),
    };
    assert_eq!(
        required_access_level(&unknown_req),
        None,
        "unknown IPC methods must return None (fail-closed)"
    );

    let backend = DefaultUccdBackend;
    // Must be rejected for BOTH unprivileged and privileged callers
    for is_priv in [false, true] {
        let resp = dispatch_json_rpc_authorized(&backend, &unknown_req, is_priv);
        assert!(
            !resp.ok,
            "unknown method must be rejected when privileged={is_priv}"
        );
        let err = resp.error.as_deref().unwrap_or("");
        assert!(
            err.contains("authorization denied") && err.contains("unknown IPC method"),
            "unexpected error for unknown method: {err}"
        );
    }
}

#[test]
fn p0_turn_off_water_cooler_pump_and_fan_require_manage_hardware() {
    let backend = DefaultUccdBackend;

    for method in ["TurnOffWaterCoolerPump", "TurnOffWaterCoolerFan"] {
        let req = IpcRequest {
            id: 10,
            method: method.to_string(),
            params: json!({}),
        };
        assert_eq!(
            required_access_level(&req),
            Some(IpcAccessLevel::ManageHardware),
            "{method} must require ManageHardware"
        );

        let denied = dispatch_json_rpc_authorized(&backend, &req, false);
        assert!(!denied.ok, "unprivileged caller must be denied {method}");
        assert!(denied
            .error
            .as_deref()
            .unwrap_or("")
            .contains("authorization denied"));

        let allowed = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(allowed.ok, "privileged caller must be allowed {method}");
    }
}

#[test]
fn p0_windows_pipe_sddl_omits_grgw_for_iu_and_uses_0x0012019b() {
    assert!(
        !WINDOWS_PIPE_SDDL.contains("GRGW"),
        "WINDOWS_PIPE_SDDL must not grant GRGW (FILE_CREATE_PIPE_INSTANCE) to IU"
    );
    assert!(
        WINDOWS_PIPE_SDDL.contains("(A;;0x0012019b;;;IU)"),
        "WINDOWS_PIPE_SDDL must grant 0x0012019b to IU, got: {WINDOWS_PIPE_SDDL}"
    );

    let policy = PipeAclPolicy::parse_and_validate(WINDOWS_PIPE_SDDL)
        .expect("default WINDOWS_PIPE_SDDL must validate");
    assert_eq!(policy, PipeAclPolicy::default_policy());

    // Explicitly reject GRGW and GW for IU to prevent pipe-instance hijacking
    assert_eq!(
        PipeAclPolicy::parse_and_validate("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)"),
        Err(PipeAclError::ExcessiveInteractiveRights("GRGW".to_string()))
    );
    assert_eq!(
        PipeAclPolicy::parse_and_validate("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GW;;;IU)"),
        Err(PipeAclError::ExcessiveInteractiveRights("GW".to_string()))
    );
}

#[test]
fn p1_mode_button_action_ipc_auth_and_validation() {
    struct ModeButtonBackend {
        action: Mutex<String>,
        set_calls: AtomicUsize,
    }

    impl UccdBackend for ModeButtonBackend {
        fn get_mode_button_action(&self) -> String {
            self.action.lock().unwrap().clone()
        }

        fn set_mode_button_action(&self, action: String) -> bool {
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            *self.action.lock().unwrap() = action;
            true
        }
    }

    let backend = ModeButtonBackend {
        action: Mutex::new("firmware".to_string()),
        set_calls: AtomicUsize::new(0),
    };

    // GetModeButtonAction is Read
    let get_req = IpcRequest {
        id: 1,
        method: "GetModeButtonAction".to_string(),
        params: json!({}),
    };
    assert_eq!(
        required_access_level(&get_req),
        Some(IpcAccessLevel::Read),
        "GetModeButtonAction must require Read"
    );
    let get_resp = dispatch_json_rpc_authorized(&backend, &get_req, false);
    assert!(get_resp.ok);
    assert_eq!(get_resp.result, Some(json!("firmware")));

    // SetModeButtonAction is ManageHardware
    let set_req = IpcRequest {
        id: 2,
        method: "SetModeButtonAction".to_string(),
        params: json!({ "action": "cycle_profiles" }),
    };
    assert_eq!(
        required_access_level(&set_req),
        Some(IpcAccessLevel::ManageHardware),
        "SetModeButtonAction must require ManageHardware"
    );
    let denied = dispatch_json_rpc_authorized(&backend, &set_req, false);
    assert!(
        !denied.ok,
        "unprivileged SetModeButtonAction must be denied"
    );
    assert_eq!(backend.set_calls.load(Ordering::SeqCst), 0);

    // Invalid action rejected even for privileged caller without hitting backend
    let invalid_req = IpcRequest {
        id: 3,
        method: "SetModeButtonAction".to_string(),
        params: json!({ "action": "exec_shell" }),
    };
    assert!(!is_valid_mode_button_action("exec_shell"));
    let invalid_resp = dispatch_json_rpc_authorized(&backend, &invalid_req, true);
    assert!(
        !invalid_resp.ok,
        "invalid mode button action must be rejected"
    );
    assert_eq!(backend.set_calls.load(Ordering::SeqCst), 0);

    // Valid actions succeed for privileged caller
    for valid in [
        "firmware",
        "cycle_profiles",
        "toggle_custom_max",
        "emit_key_f14",
    ] {
        assert!(is_valid_mode_button_action(valid));
        let req = IpcRequest {
            id: 4,
            method: "SetModeButtonAction".to_string(),
            params: json!({ "action": valid }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(
            resp.ok,
            "valid action '{valid}' must succeed: {:?}",
            resp.error
        );
        assert_eq!(resp.result, Some(json!(true)));
    }
    assert_eq!(backend.set_calls.load(Ordering::SeqCst), 4);
}

#[test]
fn p1_should_try_legacy_action_does_not_match_arbitrary_action_word() {
    let dummy_msg = zbus::Message::method_call("/com/uniwill/uccd", "GetDeviceName")
        .unwrap()
        .build(&())
        .unwrap();

    // Arbitrary error containing "Action" must NOT trigger legacy fallback
    let arbitrary_cancelled = zbus::Error::MethodError(
        zbus::names::OwnedErrorName::try_from("org.freedesktop.PolicyKit1.Error.Failed").unwrap(),
        Some("Action cancelled by user".to_string()),
        dummy_msg.clone(),
    );
    assert!(
        !should_try_legacy_action(&arbitrary_cancelled),
        "arbitrary error containing 'Action' must not trigger legacy fallback"
    );

    let arbitrary_denied = zbus::Error::MethodError(
        zbus::names::OwnedErrorName::try_from("org.freedesktop.PolicyKit1.Error.Cancelled")
            .unwrap(),
        Some("Action com.uniwill.uccd.control was cancelled".to_string()),
        dummy_msg.clone(),
    );
    assert!(
        !should_try_legacy_action(&arbitrary_denied),
        "Polkit Cancelled error must not trigger legacy fallback"
    );

    let unrelated_action_missing = zbus::Error::MethodError(
        zbus::names::OwnedErrorName::try_from("org.freedesktop.PolicyKit1.Error.Failed").unwrap(),
        Some("Action org.example.other is not registered".to_string()),
        dummy_msg.clone(),
    );
    assert!(
        !should_try_legacy_action(&unrelated_action_missing),
        "unregistered error for unrelated action ID must not trigger legacy fallback"
    );

    let generic_failure = zbus::Error::Failure("Action failed unexpectedly".to_string());
    assert!(!should_try_legacy_action(&generic_failure));

    // Genuine unregistered canonical action IDs MUST trigger legacy fallback
    for action_id in [ACTION_READ, ACTION_CONTROL, ACTION_MANAGE_HARDWARE] {
        let missing = zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from("org.freedesktop.PolicyKit1.Error.Failed")
                .unwrap(),
            Some(format!("Action {action_id} is not registered")),
            dummy_msg.clone(),
        );
        assert!(
            should_try_legacy_action(&missing),
            "unregistered canonical action '{action_id}' must trigger legacy fallback"
        );
    }

    let explicit_not_found = zbus::Error::MethodError(
        zbus::names::OwnedErrorName::try_from("org.freedesktop.PolicyKit1.Error.NotFound").unwrap(),
        Some("not found".to_string()),
        dummy_msg,
    );
    assert!(should_try_legacy_action(&explicit_not_found));
}

#[test]
fn p1_invalid_profile_json_and_int_ranges_rejected_at_ipc_boundary() {
    struct CountingBackend {
        calls: AtomicUsize,
    }
    impl UccdBackend for CountingBackend {
        fn apply_profile(&self, _profile_json: &str) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            true
        }
        fn save_custom_profile(&self, _profile_json: &str) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            true
        }
        fn set_display_brightness(&self, _brightness: i32) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            true
        }
        fn set_charge_start_threshold(&self, _value: i32) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    let backend = CountingBackend {
        calls: AtomicUsize::new(0),
    };

    // Malformed JSON, missing required fields, and out-of-range profile fields rejected before backend
    for bad_json in [
        "NOT_JSON",
        "[]",
        r#"{"id":"p1"}"#, // missing name
        r#"{"id":"p1","name":"Bad","display":{"useBrightness":true,"brightness":250}}"#,
    ] {
        assert!(
            validate_profile_json(bad_json).is_err(),
            "expected invalid profile JSON to fail validation: {bad_json}"
        );
        let req = IpcRequest {
            id: 50,
            method: "ApplyProfile".to_string(),
            params: json!({ "profileJson": bad_json }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(
            !resp.ok,
            "bad profile JSON must fail at IPC boundary: {bad_json}"
        );
    }

    // Out-of-range integers rejected before backend
    let bad_brightness = IpcRequest {
        id: 51,
        method: "SetDisplayBrightness".to_string(),
        params: json!({ "brightness": 101 }),
    };
    assert!(!dispatch_json_rpc_authorized(&backend, &bad_brightness, true).ok);

    let bad_charge = IpcRequest {
        id: 52,
        method: "SetChargeStartThreshold".to_string(),
        params: json!({ "value": -5 }),
    };
    assert!(!dispatch_json_rpc_authorized(&backend, &bad_charge, true).ok);

    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        0,
        "backend must never be invoked when IPC boundary validation fails"
    );
}

#[test]
fn p0_named_pipe_server_calls_on_client_disconnected_on_eof() {
    struct DisconnectSpyBackend {
        disconnected: Mutex<Vec<String>>,
    }

    impl UccdBackend for DisconnectSpyBackend {
        fn on_client_disconnected(&self, sender: &str) {
            self.disconnected.lock().unwrap().push(sender.to_string());
        }
    }

    let transport = MockNamedPipeTransport::default_secure();
    let req_wire = encode_frame(&IpcRequest {
        id: 1,
        method: "RegisterPowerRequest".to_string(),
        params: json!({ "name": "game", "reason": "gaming", "mode": "high" }),
    })
    .unwrap();
    let _out =
        transport.enqueue_session(CallerIdentity::interactive("IU:pid:7777"), vec![req_wire]);

    let backend = Arc::new(DisconnectSpyBackend {
        disconnected: Mutex::new(Vec::new()),
    });
    let server = NamedPipeServer::new(transport, backend.clone());
    let stats = server.run_until_shutdown().unwrap();
    assert_eq!(stats.connections_served, 1);
    assert_eq!(stats.requests_served, 1);

    let disconnected = backend.disconnected.lock().unwrap().clone();
    assert_eq!(
        disconnected,
        vec!["IU:pid:7777".to_string()],
        "NamedPipeServer must invoke on_client_disconnected(&caller.principal) on EOF"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_p1_dbus_boundary_validation_and_mode_button_auth() {
    use ucc_dbus::{register_uccd_service, AuthAction, TrackingAuthorizer, UccdProxy, DBUS_PATH};

    struct BoundarySpyBackend {
        apply_calls: AtomicUsize,
        mode_btn_calls: AtomicUsize,
        mode_btn_action: Mutex<String>,
    }

    impl UccdBackend for BoundarySpyBackend {
        fn apply_profile(&self, _profile_json: &str) -> bool {
            self.apply_calls.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn get_mode_button_action(&self) -> String {
            self.mode_btn_action.lock().unwrap().clone()
        }

        fn set_mode_button_action(&self, action: String) -> bool {
            self.mode_btn_calls.fetch_add(1, Ordering::SeqCst);
            *self.mode_btn_action.lock().unwrap() = action;
            true
        }
    }

    let service_name = format!("org.test.uccd.v1_reg_{}", std::process::id());
    let server_conn = zbus::connection::Builder::session()
        .unwrap()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let backend = Arc::new(BoundarySpyBackend {
        apply_calls: AtomicUsize::new(0),
        mode_btn_calls: AtomicUsize::new(0),
        mode_btn_action: Mutex::new("firmware".to_string()),
    });
    let tracker = Arc::new(TrackingAuthorizer::new(true));

    register_uccd_service(&server_conn, backend.clone(), tracker.clone())
        .await
        .unwrap();

    let client_conn = zbus::connection::Builder::session()
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = UccdProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    // 1. Invalid profile JSON & invalid mode button action must be rejected BEFORE Polkit
    assert!(!proxy.apply_profile("NOT_JSON").await.unwrap());
    assert!(!proxy
        .apply_profile(r#"{"id":"x","name":"X","display":{"useBrightness":true,"brightness":999}}"#)
        .await
        .unwrap());
    assert!(!proxy
        .set_mode_button_action("invalid_action")
        .await
        .unwrap());
    assert_eq!(
        tracker.recorded_actions().len(),
        0,
        "invalid payloads must be rejected BEFORE Polkit check_auth"
    );
    assert_eq!(backend.apply_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.mode_btn_calls.load(Ordering::SeqCst), 0);

    // 2. Valid GetModeButtonAction (Read) and SetModeButtonAction (ManageHardware)
    assert_eq!(proxy.get_mode_button_action().await.unwrap(), "firmware");
    assert!(proxy.set_mode_button_action("emit_key_f14").await.unwrap());
    assert_eq!(
        proxy.get_mode_button_action().await.unwrap(),
        "emit_key_f14"
    );

    let actions: Vec<AuthAction> = tracker
        .recorded_actions()
        .into_iter()
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        actions,
        vec![
            AuthAction::Read,
            AuthAction::ManageHardware,
            AuthAction::Read
        ]
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn p0_dbus_read_rpc_does_not_block_tokio_executor() {
    use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdProxy, DBUS_PATH};

    struct SlowReadBackend {
        entered: Arc<AtomicBool>,
    }

    impl UccdBackend for SlowReadBackend {
        fn get_system_info_json(&self) -> String {
            self.entered.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            r#"{"slow":true}"#.to_string()
        }
    }

    let service_name = format!("org.test.uccd.v1_nonblock_{}", std::process::id());
    let server_conn = zbus::connection::Builder::session()
        .unwrap()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let entered = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(SlowReadBackend {
        entered: entered.clone(),
    });
    register_uccd_service(&server_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let client_conn = zbus::connection::Builder::session()
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = UccdProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Run slow Read RPC and a fast Tokio timer concurrently on a single-threaded runtime.
    let rpc_fut = proxy.get_system_info_json();
    let timer_fut = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        true
    };
    let (res, timer_ok) = tokio::join!(rpc_fut, timer_fut);
    assert!(timer_ok);
    assert!(entered.load(Ordering::SeqCst));
    assert_eq!(res.unwrap(), r#"{"slow":true}"#);
}

#[test]
fn r3_profile_dynamic_boost_and_tcc_require_manage_hardware() {
    struct MinimalBackend;
    impl UccdBackend for MinimalBackend {}
    let backend = MinimalBackend;
    let db_profile = serde_json::json!({
        "id": "p-db",
        "name": "Dynamic Boost",
        "nvidiaDynamicBoostW": 15
    })
    .to_string();
    let req_db = ucc_dbus::IpcRequest {
        id: 901,
        method: "ApplyProfile".to_string(),
        params: serde_json::json!({ "profileJson": db_profile }),
    };
    assert!(
        !ucc_dbus::dispatch_json_rpc_authorized(&backend, &req_db, false).ok,
        "nvidiaDynamicBoostW must require ManageHardware (privileged caller)"
    );
    assert!(
        ucc_dbus::dispatch_json_rpc_authorized(&backend, &req_db, true).ok,
        "nvidiaDynamicBoostW should succeed for privileged caller"
    );

    let tcc_profile = serde_json::json!({
        "id": "p-tcc",
        "name": "TCC Limit",
        "cpu": { "maxTempC": 85 }
    })
    .to_string();
    let req_tcc = ucc_dbus::IpcRequest {
        id: 902,
        method: "ApplyProfile".to_string(),
        params: serde_json::json!({ "profileJson": tcc_profile }),
    };
    assert!(
        !ucc_dbus::dispatch_json_rpc_authorized(&backend, &req_tcc, false).ok,
        "cpu.maxTempC must require ManageHardware (privileged caller)"
    );
    assert!(
        ucc_dbus::dispatch_json_rpc_authorized(&backend, &req_tcc, true).ok,
        "cpu.maxTempC should succeed for privileged caller"
    );

    let bad_pump_profile = serde_json::json!({
        "id": "p-bad-pump",
        "name": "Bad Pump",
        "fan": { "manualPumpVoltage": -2 }
    })
    .to_string();
    assert!(
        ucc_dbus::validate_profile_json(&bad_pump_profile).is_err(),
        "manualPumpVoltage -2 must be rejected on IPC/D-Bus boundary"
    );
}
