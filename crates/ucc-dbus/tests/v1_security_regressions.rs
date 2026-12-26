// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Mandatory v1.0.0 P0/P1 security and contract regression tests for `ucc-dbus`.

#[cfg(unix)]
mod common;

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

    let backend = DefaultUccdBackend::new();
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
    let backend = DefaultUccdBackend::new();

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
        params: json!({ "name": "game", "reason": "gaming", "mode": "ac" }),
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

    let daemon = common::PrivateDbusDaemon::spawn().await;
    let service_name = format!("org.test.uccd.v1_reg_{}", std::process::id());
    let server_conn = daemon
        .builder()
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

    let client_conn = daemon.connect().await;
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
    let pre_actions: Vec<AuthAction> = tracker
        .recorded_actions()
        .into_iter()
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        pre_actions,
        vec![AuthAction::Control, AuthAction::Control],
        "ApplyProfile checks Control before JSON parsing, while invalid SetModeButtonAction is rejected before auth"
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
            AuthAction::Control,
            AuthAction::Control,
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
        entered_notify: Arc<tokio::sync::Notify>,
        release_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl UccdBackend for SlowReadBackend {
        fn get_system_info_json(&self) -> String {
            self.entered.store(true, Ordering::SeqCst);
            self.entered_notify.notify_waiters();
            let released = self
                .release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .is_ok();
            if released {
                r#"{"slow":true,"released":true}"#.to_string()
            } else {
                r#"{"slow":true,"released":false}"#.to_string()
            }
        }
    }

    let daemon = common::PrivateDbusDaemon::spawn().await;
    let service_name = format!("org.test.uccd.v1_nonblock_{}", std::process::id());
    let server_conn = daemon
        .builder()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let entered = Arc::new(AtomicBool::new(false));
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let backend = Arc::new(SlowReadBackend {
        entered: entered.clone(),
        entered_notify: entered_notify.clone(),
        release_rx: std::sync::Mutex::new(release_rx),
    });
    register_uccd_service(&server_conn, backend, Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let client_conn = daemon.connect().await;
    let proxy = UccdProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Run blocking Read RPC and an async releaser on a single-threaded runtime:
    // if the Read RPC blocked the Tokio executor, the releaser could never wake up to send ().
    let notified = entered_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    let rpc_fut = proxy.get_system_info_json();
    let releaser_fut = async {
        if !entered.load(Ordering::SeqCst) {
            tokio::time::timeout(Duration::from_secs(2), notified)
                .await
                .expect("Read RPC never entered backend");
        }
        release_tx.send(()).unwrap();
    };
    let (res, ()) = tokio::join!(rpc_fut, releaser_fut);
    assert!(entered.load(Ordering::SeqCst));
    assert_eq!(res.unwrap(), r#"{"slow":true,"released":true}"#);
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

#[test]
fn p1_hotkey_actions_ipc_auth_and_validation() {
    use std::collections::BTreeMap;
    use ucc_dbus::{is_valid_hotkey_action, is_valid_hotkey_id};

    struct HotkeyActionsBackend {
        actions: Mutex<BTreeMap<String, String>>,
        set_calls: AtomicUsize,
    }

    impl UccdBackend for HotkeyActionsBackend {
        fn get_hotkey_actions_json(&self) -> String {
            serde_json::to_string(&*self.actions.lock().unwrap()).unwrap()
        }

        fn set_hotkey_action(&self, key: String, action: String) -> bool {
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            self.actions.lock().unwrap().insert(key, action);
            true
        }
    }

    let mut initial = BTreeMap::new();
    initial.insert("fn_f2".to_string(), "default".to_string());
    let backend = HotkeyActionsBackend {
        actions: Mutex::new(initial),
        set_calls: AtomicUsize::new(0),
    };

    // GetHotkeyActionsJSON is Read
    let get_req = IpcRequest {
        id: 1,
        method: "GetHotkeyActionsJSON".to_string(),
        params: json!({}),
    };
    assert_eq!(
        required_access_level(&get_req),
        Some(IpcAccessLevel::Read),
        "GetHotkeyActionsJSON must require Read"
    );
    let get_resp = dispatch_json_rpc_authorized(&backend, &get_req, false);
    assert!(get_resp.ok);
    assert_eq!(get_resp.result, Some(json!(r#"{"fn_f2":"default"}"#)));

    // SetHotkeyAction is ManageHardware
    let set_req = IpcRequest {
        id: 2,
        method: "SetHotkeyAction".to_string(),
        params: json!({ "key": "fn_f2", "action": "lock_screen" }),
    };
    assert_eq!(
        required_access_level(&set_req),
        Some(IpcAccessLevel::ManageHardware),
        "SetHotkeyAction must require ManageHardware"
    );
    // Unauthorized (Control-tier / non-privileged) caller must be rejected
    let denied = dispatch_json_rpc_authorized(&backend, &set_req, false);
    assert!(!denied.ok, "unprivileged SetHotkeyAction must be denied");
    assert!(
        denied
            .error
            .as_deref()
            .unwrap_or("")
            .contains("authorization denied"),
        "unexpected error for unauthorized SetHotkeyAction: {:?}",
        denied.error
    );
    assert_eq!(backend.set_calls.load(Ordering::SeqCst), 0);

    // Missing 'key' or 'action' rejected for privileged caller without hitting backend
    let missing_key_req = IpcRequest {
        id: 3,
        method: "SetHotkeyAction".to_string(),
        params: json!({ "action": "lock_screen" }),
    };
    let missing_key_resp = dispatch_json_rpc_authorized(&backend, &missing_key_req, true);
    assert!(!missing_key_resp.ok, "missing 'key' must be rejected");
    assert!(
        missing_key_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains("key"),
        "missing 'key' error should mention key: {:?}",
        missing_key_resp.error
    );

    let missing_action_req = IpcRequest {
        id: 4,
        method: "SetHotkeyAction".to_string(),
        params: json!({ "key": "fn_f2" }),
    };
    let missing_action_resp = dispatch_json_rpc_authorized(&backend, &missing_action_req, true);
    assert!(!missing_action_resp.ok, "missing 'action' must be rejected");
    assert!(
        missing_action_resp
            .error
            .as_deref()
            .unwrap_or("")
            .contains("action"),
        "missing 'action' error should mention action: {:?}",
        missing_action_resp.error
    );

    // Invalid key or invalid action rejected even for privileged caller without hitting backend
    let invalid_key_req = IpcRequest {
        id: 5,
        method: "SetHotkeyAction".to_string(),
        params: json!({ "key": "unknown_hotkey", "action": "lock_screen" }),
    };
    assert!(!is_valid_hotkey_id("unknown_hotkey"));
    let invalid_key_resp = dispatch_json_rpc_authorized(&backend, &invalid_key_req, true);
    assert!(!invalid_key_resp.ok, "invalid hotkey id must be rejected");

    let invalid_action_req = IpcRequest {
        id: 6,
        method: "SetHotkeyAction".to_string(),
        params: json!({ "key": "fn_f2", "action": "exec_shell" }),
    };
    assert!(!is_valid_hotkey_action("exec_shell"));
    let invalid_action_resp = dispatch_json_rpc_authorized(&backend, &invalid_action_req, true);
    assert!(
        !invalid_action_resp.ok,
        "invalid hotkey action must be rejected"
    );
    assert_eq!(backend.set_calls.load(Ordering::SeqCst), 0);

    // Valid (key, action) pairs succeed for privileged caller
    for (key, action) in [
        ("fn_f2", "lock_screen"),
        ("camera", "toggle_webcam"),
        ("fan_boost", "toggle_custom_max"),
        ("mode_button", "emit_key_f14"),
    ] {
        assert!(is_valid_hotkey_id(key));
        assert!(is_valid_hotkey_action(action));
        let req = IpcRequest {
            id: 7,
            method: "SetHotkeyAction".to_string(),
            params: json!({ "key": key, "action": action }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(
            resp.ok,
            "valid hotkey mapping '{key}' -> '{action}' must succeed: {:?}",
            resp.error
        );
        assert_eq!(resp.result, Some(json!(true)));
    }
    assert_eq!(backend.set_calls.load(Ordering::SeqCst), 4);

    let updated_resp = dispatch_json_rpc_authorized(&backend, &get_req, false);
    assert!(updated_resp.ok);
    let updated_json = updated_resp.result.unwrap();
    let parsed: BTreeMap<String, String> =
        serde_json::from_str(updated_json.as_str().unwrap()).unwrap();
    assert_eq!(parsed.get("fn_f2").map(String::as_str), Some("lock_screen"));
    assert_eq!(
        parsed.get("camera").map(String::as_str),
        Some("toggle_webcam")
    );
    assert_eq!(
        parsed.get("fan_boost").map(String::as_str),
        Some("toggle_custom_max")
    );
    assert_eq!(
        parsed.get("mode_button").map(String::as_str),
        Some("emit_key_f14")
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_dbus_boundary_hotkey_actions_auth_and_validation() {
    use std::collections::BTreeMap;
    use ucc_dbus::{register_uccd_service, AuthAction, TrackingAuthorizer, UccdProxy, DBUS_PATH};

    struct HotkeyBoundaryBackend {
        get_calls: AtomicUsize,
        set_calls: AtomicUsize,
        actions: Mutex<BTreeMap<String, String>>,
    }

    impl UccdBackend for HotkeyBoundaryBackend {
        fn get_hotkey_actions_json(&self) -> String {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            serde_json::to_string(&*self.actions.lock().unwrap()).unwrap()
        }

        fn set_hotkey_action(&self, key: String, action: String) -> bool {
            self.set_calls.fetch_add(1, Ordering::SeqCst);
            self.actions.lock().unwrap().insert(key, action);
            true
        }
    }

    let make_backend = || {
        let mut initial = BTreeMap::new();
        initial.insert("fn_f2".to_string(), "default".to_string());
        Arc::new(HotkeyBoundaryBackend {
            get_calls: AtomicUsize::new(0),
            set_calls: AtomicUsize::new(0),
            actions: Mutex::new(initial),
        })
    };

    // 1. Read denial on GetHotkeyActionsJSON must return "{}" without hitting backend
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let deny_service = format!("org.test.uccd.v1_hotkey_deny_{}", std::process::id());
    let deny_server_conn = daemon
        .builder()
        .name(deny_service.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let deny_backend = make_backend();
    let deny_tracker = Arc::new(TrackingAuthorizer::new(false));
    register_uccd_service(
        &deny_server_conn,
        deny_backend.clone(),
        deny_tracker.clone(),
    )
    .await
    .unwrap();

    let client_conn = daemon.connect().await;
    let deny_proxy = UccdProxy::builder(&client_conn)
        .destination(deny_service.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    assert_eq!(
        deny_proxy.get_hotkey_actions_json().await.unwrap(),
        "{}",
        "GetHotkeyActionsJSON must return \"{{}}\" when Read auth is denied"
    );
    assert_eq!(deny_backend.get_calls.load(Ordering::SeqCst), 0);
    let deny_actions: Vec<AuthAction> = deny_tracker
        .recorded_actions()
        .into_iter()
        .map(|(_, a)| a)
        .collect();
    assert_eq!(deny_actions, vec![AuthAction::Read]);

    // 2. Authorized service: invalid & oversized (>64 bytes) key/action rejected BEFORE Polkit
    let allow_service = format!("org.test.uccd.v1_hotkey_allow_{}", std::process::id());
    let allow_server_conn = daemon
        .builder()
        .name(allow_service.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let allow_backend = make_backend();
    let allow_tracker = Arc::new(TrackingAuthorizer::new(true));
    register_uccd_service(
        &allow_server_conn,
        allow_backend.clone(),
        allow_tracker.clone(),
    )
    .await
    .unwrap();

    let allow_proxy = UccdProxy::builder(&client_conn)
        .destination(allow_service.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    let oversized_key = "k".repeat(65);
    let oversized_action = "a".repeat(65);
    assert!(!allow_proxy
        .set_hotkey_action("invalid_key", "lock_screen")
        .await
        .unwrap());
    assert!(!allow_proxy
        .set_hotkey_action("fn_f2", "invalid_action")
        .await
        .unwrap());
    assert!(!allow_proxy
        .set_hotkey_action(&oversized_key, "lock_screen")
        .await
        .unwrap());
    assert!(!allow_proxy
        .set_hotkey_action("fn_f2", &oversized_action)
        .await
        .unwrap());
    assert_eq!(
        allow_tracker.recorded_actions().len(),
        0,
        "invalid or oversized (>64 bytes) hotkey payloads must be rejected BEFORE Polkit ManageHardware"
    );
    assert_eq!(allow_backend.set_calls.load(Ordering::SeqCst), 0);

    // 3. Valid authorized GetHotkeyActionsJSON (Read) and SetHotkeyAction (ManageHardware)
    assert_eq!(
        allow_proxy.get_hotkey_actions_json().await.unwrap(),
        r#"{"fn_f2":"default"}"#
    );
    assert!(allow_proxy
        .set_hotkey_action("fn_f2", "lock_screen")
        .await
        .unwrap());
    assert_eq!(
        allow_proxy.get_hotkey_actions_json().await.unwrap(),
        r#"{"fn_f2":"lock_screen"}"#
    );
    assert_eq!(allow_backend.set_calls.load(Ordering::SeqCst), 1);

    let allow_actions: Vec<AuthAction> = allow_tracker
        .recorded_actions()
        .into_iter()
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        allow_actions,
        vec![
            AuthAction::Read,
            AuthAction::ManageHardware,
            AuthAction::Read
        ]
    );
}

#[test]
fn p1_profile_requires_manage_hardware_fails_closed_on_malformed_json() {
    assert!(
        ucc_dbus::ipc::profile_requires_manage_hardware("{malformed-json"),
        "malformed profile JSON must fail closed by requiring ManageHardware"
    );
}

#[test]
fn r3_ipc_payload_size_limit_and_error_truncation() {
    let backend = DefaultUccdBackend::new();
    let oversized = "x".repeat(ucc_dbus::MAX_IPC_FRAME_BYTES + 1);

    for (method, key) in [("GetFanProfile", "name"), ("SetMuxBootMode", "mode")] {
        let req = IpcRequest {
            id: 910,
            method: method.to_string(),
            params: json!({ key: oversized }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(!resp.ok, "{method} must reject >256 KiB '{key}' param");
        let err = resp.error.as_deref().unwrap_or("");
        assert!(
            err.contains("exceeds max size") || err.contains("exceeds max length"),
            "unexpected oversized payload error for {method}: {err}"
        );
    }

    let long_invalid = "A".repeat(200);
    let unknown_req = IpcRequest {
        id: 911,
        method: long_invalid.clone(),
        params: json!({}),
    };
    let unknown_resp = dispatch_json_rpc_authorized(&backend, &unknown_req, true);
    assert!(!unknown_resp.ok);
    let unknown_err = unknown_resp.error.as_deref().unwrap_or("");
    assert!(
        unknown_err.contains("...") && !unknown_err.contains(&"A".repeat(65)),
        "unknown method error must truncate reflected input: {unknown_err}"
    );

    let bad_mode_req = IpcRequest {
        id: 912,
        method: "SetModeButtonAction".to_string(),
        params: json!({ "action": long_invalid }),
    };
    let bad_mode_resp = dispatch_json_rpc_authorized(&backend, &bad_mode_req, true);
    assert!(!bad_mode_resp.ok);
    let bad_mode_err = bad_mode_resp.error.as_deref().unwrap_or("");
    assert!(
        bad_mode_err.contains("...") && !bad_mode_err.contains(&"A".repeat(65)),
        "invalid mode button action error must truncate reflected input: {bad_mode_err}"
    );
}

#[tokio::test]
async fn r3_uid_read_auth_guard_per_uid_isolation() {
    use ucc_dbus::auth::{UidReadAuthGuard, MAX_PER_UID_READ_AUTH};

    let uid_a = format!("r3-test-{}:uid:1001", std::process::id());
    let uid_b = format!("r3-test-{}:uid:1002", std::process::id());

    let mut guards_a = Vec::with_capacity(MAX_PER_UID_READ_AUTH);
    for _ in 0..MAX_PER_UID_READ_AUTH {
        guards_a.push(
            UidReadAuthGuard::acquire(&uid_a)
                .await
                .expect("acquire within per-UID cap must succeed"),
        );
    }

    assert!(
        UidReadAuthGuard::acquire(&uid_a).await.is_none(),
        "saturated UID must be rejected beyond MAX_PER_UID_READ_AUTH"
    );

    let guard_b = UidReadAuthGuard::acquire(&uid_b).await;
    assert!(
        guard_b.is_some(),
        "saturated UID must not block another UID from acquiring UidReadAuthGuard"
    );
    drop(guard_b);

    drop(guards_a);
    assert!(
        UidReadAuthGuard::acquire(&uid_a).await.is_some(),
        "UID quota must be released once guards drop"
    );
}
