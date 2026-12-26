// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Golden superset contract tests (`M16.IPC`, `M16.5`):
//! - Verifies that all 130 legacy D-Bus methods + 7 signals remain intact on BOTH
//!   `com.uniwill.uccd` and `de.uniwill.uccd` across `/com/uniwill/uccd` and `/de/uniwill/uccd`.
//! - Verifies the 4 additive M16 methods (`GetCapabilitiesJSON`, `ExecuteActionJSON`,
//!   `GetActiveLeasesJSON`, `GetDiagnosticsJSON`) are present on both interfaces and paths.
//! - Verifies JSON-RPC / Named Pipe access classification for `ExecuteActionJSON`
//!   (`Read`/`Control`/`ManageHardware` fail-closed) and EOF disconnect propagation.

#[cfg(unix)]
mod common;

use serde_json::json;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use ucc_contracts::{ActionId, ActionPayload, ActionRequest, CoreCommand, CONTRACT_VERSION};
#[cfg(unix)]
use ucc_contracts::{
    GetActiveLeasesResponseDto, GetCapabilitiesResponseDto, GetDiagnosticsResponseDto,
};
use ucc_dbus::{
    dispatch_json_rpc_authorized, required_access_level, DefaultUccdBackend, IpcAccessLevel,
    IpcRequest, MockNamedPipeTransport, NamedPipeServer, UccdBackend,
};

#[cfg(unix)]
const GOLDEN_ADDITIVE_M16_METHODS: &[&str] = &[
    "GetCapabilitiesJSON",
    "ExecuteActionJSON",
    "GetActiveLeasesJSON",
    "GetDiagnosticsJSON",
];

#[cfg(unix)]
const GOLDEN_V2_EC_METHODS: &[&str] = &[
    "GetEcExtendedStatusJSON",
    "GetEcDiagnosticsJSON",
    "GetCpuLoadL2JSON",
    "GetHasDiscreteGpuEc",
    "GetWinKeyLock",
    "SetWinKeyLock",
    "GetTouchpadLocked",
    "SetTouchpadLocked",
    "GetTypeCPowerPriority",
    "SetTypeCPowerPriority",
    "GetAcAutoBoot",
    "SetAcAutoBoot",
    "GetLightbarBatteryStateJSON",
    "SetLightbarBatteryStateJSON",
    "GetStorageDrainJSON",
    "SetStorageDrainJSON",
    "GetFanSwitchSpeedJSON",
    "SetFanSwitchSpeed",
    "GetTccTargetTempAmd",
    "SetTccTargetTempAmd",
    "SetTurboMode0x1A",
    "GetDGpuTuningJSON",
    "SetDGpuTuningJSON",
    "ResetDGpuTuning",
];

#[cfg(unix)]
const GOLDEN_SIGNALS: &[&str] = &[
    "ProfileChanged",
    "ModeReapplyPendingChanged",
    "PowerStateChanged",
    "PowerPolicyChanged",
    "PowerDeviceStatusChanged",
    "LightbarSettingsChanged",
    "WaterCoolerStatusChanged",
];

#[cfg(unix)]
#[tokio::test]
async fn dbus_superset_contract_preserves_130_legacy_plus_4_m16_methods_and_7_signals() {
    use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdLegacyProxy, UccdProxy};
    use zbus::{connection::Builder, fdo::IntrospectableProxy};

    let daemon = common::PrivateDbusDaemon::spawn().await;
    let name = format!("com.uniwill.uccd.m16_superset_{}", std::process::id());
    let conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &conn,
        Arc::new(DefaultUccdBackend::new()),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();

    let client = daemon.connect().await;

    for path in ["/com/uniwill/uccd", "/de/uniwill/uccd"] {
        let intro = IntrospectableProxy::builder(&client)
            .destination(name.as_str())
            .unwrap()
            .path(path)
            .unwrap()
            .build()
            .await
            .unwrap();
        let xml = intro.introspect().await.unwrap();

        let mut iface_methods = std::collections::BTreeMap::new();
        for iface in ["com.uniwill.uccd", "de.uniwill.uccd"] {
            let start_tag = format!("<interface name=\"{iface}\">");
            let start = xml.find(&start_tag).expect("interface present");
            let rest = &xml[start..];
            let end = rest.find("</interface>").expect("interface closed");
            let block = &rest[..end];

            let mut methods = BTreeSet::new();
            let mut cursor = block;
            while let Some(idx) = cursor.find("<method name=\"") {
                cursor = &cursor[idx + "<method name=\"".len()..];
                let q = cursor.find('"').unwrap();
                methods.insert(cursor[..q].to_string());
                cursor = &cursor[q + 1..];
            }

            let mut signals = BTreeSet::new();
            let mut cursor = block;
            while let Some(idx) = cursor.find("<signal name=\"") {
                cursor = &cursor[idx + "<signal name=\"".len()..];
                let q = cursor.find('"').unwrap();
                signals.insert(cursor[..q].to_string());
                cursor = &cursor[q + 1..];
            }

            let expected_len = if iface == "com.uniwill.uccd" {
                161
            } else {
                137
            };
            assert_eq!(
                methods.len(),
                expected_len,
                "{path} {iface} method count mismatch"
            );
            for m in GOLDEN_ADDITIVE_M16_METHODS {
                assert!(methods.contains(*m), "{path} {iface} missing {m}");
            }
            for m in GOLDEN_V2_EC_METHODS {
                let expected_present = iface == "com.uniwill.uccd";
                assert_eq!(
                    methods.contains(*m),
                    expected_present,
                    "{path} {iface} v2 EC method {m} presence mismatch"
                );
            }
            assert_eq!(signals.len(), 7, "{path} {iface} must expose 7 signals");
            for s in GOLDEN_SIGNALS {
                assert!(signals.contains(*s), "{path} {iface} missing signal {s}");
            }
            iface_methods.insert(iface, methods);
        }
        assert!(
            iface_methods["de.uniwill.uccd"].is_subset(&iface_methods["com.uniwill.uccd"]),
            "{path} legacy (de.uniwill.uccd) must be a subset of primary (com.uniwill.uccd)"
        );
    }

    // Exercise all 4 additive methods over primary and legacy proxies.
    let primary = UccdProxy::builder(&client)
        .destination(name.as_str())
        .unwrap()
        .path("/com/uniwill/uccd")
        .unwrap()
        .build()
        .await
        .unwrap();
    let legacy = UccdLegacyProxy::builder(&client)
        .destination(name.as_str())
        .unwrap()
        .path("/de/uniwill/uccd")
        .unwrap()
        .build()
        .await
        .unwrap();

    for (caps_raw, leases_raw, diag_raw) in [
        (
            primary.get_capabilities_json().await.unwrap(),
            primary.get_active_leases_json().await.unwrap(),
            primary.get_diagnostics_json().await.unwrap(),
        ),
        (
            legacy.get_capabilities_json().await.unwrap(),
            legacy.get_active_leases_json().await.unwrap(),
            legacy.get_diagnostics_json().await.unwrap(),
        ),
    ] {
        let caps: GetCapabilitiesResponseDto = serde_json::from_str(&caps_raw).unwrap();
        assert_eq!(caps.contract_version, CONTRACT_VERSION);
        let leases: GetActiveLeasesResponseDto = serde_json::from_str(&leases_raw).unwrap();
        assert_eq!(leases.contract_version, CONTRACT_VERSION);
        let diag: GetDiagnosticsResponseDto = serde_json::from_str(&diag_raw).unwrap();
        assert_eq!(diag.contract_version, CONTRACT_VERSION);
    }

    let ctrl_payload = ActionPayload::Core(CoreCommand::SetTempProfile {
        profile_id: "quiet".to_string(),
    });
    let ctrl_req_json = serde_json::to_string(&ActionRequest {
        id: ctrl_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ctrl_payload,
        lease: None,
    })
    .unwrap();
    // Syntactically valid ActionRequest reflecting >256-byte multi-byte UTF-8 into pre-auth error
    // message so `err.message.len() > 256` char-boundary truncation is genuinely exercised.
    // Prefix with 1 ASCII byte so byte 256 falls mid-codepoint of a 2-byte 'я',
    // forcing `while !is_char_boundary(cut)` to step back to 255.
    let bad_utf8_inner = ActionPayload::Core(CoreCommand::SetModeButtonAction {
        action: format!("x{}", "я".repeat(180)),
    });
    let bad_utf8_payload = serde_json::to_string(&ActionRequest {
        id: bad_utf8_inner.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: bad_utf8_inner,
        lease: None,
    })
    .unwrap();
    for (exec_raw, bad_raw) in [
        (
            primary.execute_action_json(&ctrl_req_json).await.unwrap(),
            primary
                .execute_action_json(&bad_utf8_payload)
                .await
                .unwrap(),
        ),
        (
            legacy.execute_action_json(&ctrl_req_json).await.unwrap(),
            legacy.execute_action_json(&bad_utf8_payload).await.unwrap(),
        ),
    ] {
        let exec_dto: ucc_contracts::ExecuteActionResponseDto =
            serde_json::from_str(&exec_raw).expect("valid ExecuteActionResponseDto");
        assert_eq!(exec_dto.contract_version, CONTRACT_VERSION);

        let bad_dto: ucc_contracts::ExecuteActionResponseDto =
            serde_json::from_str(&bad_raw).expect("structured parse rejection DTO");
        assert!(
            matches!(
                bad_dto.outcome,
                ucc_contracts::ActionOutcome::Rejected(ref err)
                    if err.message.len() <= 256 && err.message.contains('я')
            ),
            "expected truncated multi-byte UTF-8 rejection DTO, got {:?}",
            bad_dto.outcome
        );
    }

    // Negative control: DenyAllAuthorizer rejects all 4 M16 methods on BOTH primary & legacy paths.
    let deny_name = format!("com.uniwill.uccd.m16_deny_{}", std::process::id());
    let deny_conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(deny_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &deny_conn,
        Arc::new(DefaultUccdBackend::new()),
        Arc::new(ucc_dbus::DenyAllAuthorizer),
    )
    .await
    .unwrap();
    let deny_primary = UccdProxy::builder(&client)
        .destination(deny_name.as_str())
        .unwrap()
        .path("/com/uniwill/uccd")
        .unwrap()
        .build()
        .await
        .unwrap();
    let deny_legacy = UccdLegacyProxy::builder(&client)
        .destination(deny_name.as_str())
        .unwrap()
        .path("/de/uniwill/uccd")
        .unwrap()
        .build()
        .await
        .unwrap();
    for err in [
        deny_primary.get_capabilities_json().await.unwrap_err(),
        deny_primary.get_active_leases_json().await.unwrap_err(),
        deny_primary.get_diagnostics_json().await.unwrap_err(),
        deny_legacy.get_capabilities_json().await.unwrap_err(),
        deny_legacy.get_active_leases_json().await.unwrap_err(),
        deny_legacy.get_diagnostics_json().await.unwrap_err(),
    ] {
        assert!(
            err.to_string().contains("AccessDenied"),
            "expected AccessDenied, got {err}"
        );
    }
    for denied_exec_raw in [
        deny_primary
            .execute_action_json(&ctrl_req_json)
            .await
            .unwrap(),
        deny_legacy
            .execute_action_json(&ctrl_req_json)
            .await
            .unwrap(),
    ] {
        let denied_exec: ucc_contracts::ExecuteActionResponseDto =
            serde_json::from_str(&denied_exec_raw).expect("structured rejection DTO");
        assert!(
            matches!(
                denied_exec.outcome,
                ucc_contracts::ActionOutcome::Rejected(ref err)
                    if err.code == ucc_contracts::ActionErrorCode::AuthDenied
            ),
            "expected AuthDenied rejection DTO, got {:?}",
            denied_exec.outcome
        );
    }
}

#[test]
fn ipc_execute_action_json_enforces_privilege_tiers_and_named_pipe_eof_revokes_session() {
    let backend = DefaultUccdBackend::new();

    for method in [
        "GetCapabilitiesJSON",
        "GetActiveLeasesJSON",
        "GetDiagnosticsJSON",
    ] {
        let req = IpcRequest {
            id: 1,
            method: method.to_string(),
            params: json!({}),
        };
        assert_eq!(required_access_level(&req), Some(IpcAccessLevel::Read));
        let resp = dispatch_json_rpc_authorized(&backend, &req, false);
        assert!(resp.ok, "{method} should succeed for Read callers");
    }

    // Control action request
    let ctrl_action = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        lease: None,
    };
    let ctrl_req = IpcRequest {
        id: 2,
        method: "ExecuteActionJSON".to_string(),
        params: json!({ "requestJson": serde_json::to_string(&ctrl_action).unwrap() }),
    };
    assert_eq!(
        required_access_level(&ctrl_req),
        Some(IpcAccessLevel::Control)
    );
    let ctrl_resp = dispatch_json_rpc_authorized(&backend, &ctrl_req, false);
    assert!(
        ctrl_resp.ok,
        "Control ExecuteActionJSON should succeed for interactive callers"
    );

    // ManageHardware action request (pump voltage) must fail-closed for unprivileged callers.
    let priv_payload =
        ActionPayload::Core(CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 2 });
    let priv_action = ActionRequest {
        id: priv_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: priv_payload,
        lease: None,
    };
    let priv_req = IpcRequest {
        id: 3,
        method: "ExecuteActionJSON".to_string(),
        params: json!({ "requestJson": serde_json::to_string(&priv_action).unwrap() }),
    };
    assert_eq!(
        required_access_level(&priv_req),
        Some(IpcAccessLevel::ManageHardware)
    );
    let denied = dispatch_json_rpc_authorized(&backend, &priv_req, false);
    assert!(
        denied.ok,
        "ExecuteActionJSON returns structured DTO on denial"
    );
    let denied_dto: ucc_contracts::ExecuteActionResponseDto =
        serde_json::from_str(denied.result.as_ref().unwrap().as_str().unwrap()).unwrap();
    match denied_dto.outcome {
        ucc_contracts::ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ucc_contracts::ActionErrorCode::AuthDenied);
        }
        other => panic!("unprivileged ExecuteActionJSON must be denied, got {other:?}"),
    }
    let allowed = dispatch_json_rpc_authorized(&backend, &priv_req, true);
    assert!(allowed.ok, "privileged ExecuteActionJSON must be allowed");

    // Malformed ExecuteActionJSON must fail-closed to ManageHardware.
    let bad_req = IpcRequest {
        id: 4,
        method: "ExecuteActionJSON".to_string(),
        params: json!({ "requestJson": "{not-json" }),
    };
    assert_eq!(
        required_access_level(&bad_req),
        Some(IpcAccessLevel::ManageHardware)
    );

    // Named Pipe EOF triggers on_client_disconnected for session lease revocation.
    struct DisconnectSpy {
        disconnected: Mutex<Vec<String>>,
    }
    impl UccdBackend for DisconnectSpy {
        fn on_client_disconnected(&self, sender: &str) {
            self.disconnected.lock().unwrap().push(sender.to_string());
        }
    }

    let spy = Arc::new(DisconnectSpy {
        disconnected: Mutex::new(Vec::new()),
    });
    let transport = MockNamedPipeTransport::default_secure();
    let _rx = transport.enqueue_session(
        ucc_dbus::CallerIdentity::interactive("IU:pid:5555"),
        vec![ucc_dbus::encode_frame(&IpcRequest {
            id: 10,
            method: "GetDiagnosticsJSON".to_string(),
            params: json!({}),
        })
        .unwrap()],
    );
    let server = NamedPipeServer::new(transport, spy.clone());
    let stats = server.run_until_shutdown().expect("serve mock session");
    assert_eq!(stats.connections_served, 1);
    assert_eq!(
        *spy.disconnected.lock().unwrap(),
        vec!["IU:pid:5555".to_string()]
    );
}
