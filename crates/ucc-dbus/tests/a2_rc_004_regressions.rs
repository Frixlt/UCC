// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Regression tests for A2-RC-004 (`F-04`, `F-18`, `F-27`, `F-37`, `F-38`):
//! - `F-04`: Differential parity between `ucc_dbus::ipc` and `ucc_contracts` on JSON depth 17,
//!   float thresholds (`0.4`, `0.6`), aliases (`waterCoolerFan`, `pump`, `cpu`, `gpu`), and
//!   256 KiB payload limits.
//! - `F-38`: D-Bus `ExecuteActionJSON` enforces baseline `AuthAction::Read` before returning
//!   parse errors or `CancelledBeforeExecution` (`deadline_ms: 1`), returning `AuthDenied`.
//! - `F-27`: `PrivilegeLevel::ManagePlugins` and `Control` denial parity in `ipc.rs`, plus
//!   public `ucc_dbus::interface::acquires_session_bound` (including `RegisterPowerRequest`).
//! - `F-18`: `SetWaterCoolerLEDColor` accepts `mode` in `0..=3` and rejects `< 0` and `4..=10`
//!   over both IPC and D-Bus.
//! - `F-37`: XML parity check for `uccd/com.uniwill.uccd.conf` verifying symmetry of `own`,
//!   `send_destination`, and `receive_sender` between `com.uniwill.uccd` and `de.uniwill.uccd`.

use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, LeaseResource, LeaseScope, LeaseSpec, CONTRACT_VERSION,
    MAX_ACTION_JSON_DEPTH, MAX_ACTION_REQUEST_BYTES,
};
use ucc_dbus::interface::{acquires_session_bound, MAX_DBUS_JSON_PAYLOAD_BYTES};
use ucc_dbus::ipc::{
    access_denied_message, fan_points_require_manage_hardware,
    fan_profile_requires_manage_hardware, profile_requires_manage_hardware,
    validate_and_classify_fan_profile_json, validate_and_classify_profile_json,
    validate_fan_profile_pump_table,
};
use ucc_dbus::{
    dispatch_json_rpc_authorized, dispatch_json_rpc_with_identity, CallerIdentity,
    DefaultUccdBackend, IpcAccessLevel, IpcRequest, UccdBackend, MAX_IPC_FRAME_BYTES,
    MAX_JSON_PAYLOAD_BYTES,
};

struct RecordingLedBackend {
    calls: AtomicUsize,
}

impl UccdBackend for RecordingLedBackend {
    fn set_water_cooler_led_color(&self, _red: i32, _green: i32, _blue: i32, _mode: i32) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }
}

#[test]
fn f04_differential_ipc_vs_contracts_depth_17_floats_aliases_and_payload_limits() {
    // 256 KiB payload limit consistency across ucc-dbus and ucc-contracts.
    assert_eq!(MAX_DBUS_JSON_PAYLOAD_BYTES, 256 * 1024);
    assert_eq!(MAX_JSON_PAYLOAD_BYTES, MAX_ACTION_REQUEST_BYTES);
    assert_eq!(MAX_IPC_FRAME_BYTES, MAX_ACTION_REQUEST_BYTES);
    assert_eq!(MAX_ACTION_JSON_DEPTH, 16);

    // 1. JSON nesting depth 17 (> MAX_ACTION_JSON_DEPTH = 16) must be rejected everywhere.
    let mut deep_obj = String::new();
    for i in 0..17 {
        deep_obj.push_str(&format!("{{\"k{i}\":"));
    }
    deep_obj.push('1');
    for _ in 0..17 {
        deep_obj.push('}');
    }
    assert_eq!(
        profile_requires_manage_hardware(&deep_obj),
        ucc_contracts::profile_requires_manage_hardware(&deep_obj)
    );
    assert!(profile_requires_manage_hardware(&deep_obj));
    assert!(
        validate_and_classify_profile_json(&deep_obj).is_err(),
        "depth-17 profile JSON must be rejected by validate_and_classify_profile_json"
    );

    assert_eq!(
        fan_profile_requires_manage_hardware(&deep_obj),
        ucc_contracts::fan_profile_requires_manage_hardware(&deep_obj)
    );
    assert!(fan_profile_requires_manage_hardware(&deep_obj));
    let (fan_res, fan_mh) = validate_and_classify_fan_profile_json(&deep_obj);
    assert!(
        fan_res.is_err() && fan_mh,
        "depth-17 fan profile JSON must fail closed in validate_and_classify_fan_profile_json"
    );
    assert!(
        validate_fan_profile_pump_table(&deep_obj).is_err(),
        "depth-17 fan profile JSON must be rejected by validate_fan_profile_pump_table"
    );

    let deep_arr = format!("{}{}", "[".repeat(17), "]".repeat(17));
    assert!(
        fan_points_require_manage_hardware(&deep_arr),
        "depth-17 fan points JSON must fail closed to ManageHardware"
    );

    // 2. Float threshold parity (`0.4`, `0.6` -> ManageHardware; `1.0`, `50.0` -> Control).
    let float_cases = [
        (0.4_f64, true),
        (0.6_f64, true),
        (1.0_f64, false),
        (50.0_f64, false),
    ];
    for (speed, expected_mh) in float_cases {
        let profile_json = json!({
            "id": "f04_float",
            "name": "F04 Float",
            "fan": {
                "useControl": true,
                "tableWaterCoolerFan": [{"temp": 40, "speed": speed}]
            }
        })
        .to_string();

        let contract_mh = ucc_contracts::profile_requires_manage_hardware(&profile_json);
        let ipc_mh = profile_requires_manage_hardware(&profile_json);
        assert_eq!(
            ipc_mh, contract_mh,
            "ipc vs ucc-contracts mismatch on profile float speed {speed}"
        );
        assert_eq!(
            ipc_mh, expected_mh,
            "unexpected classification for profile float speed {speed}"
        );

        let points_json = json!([{"temp": 40, "speed": speed}]).to_string();
        assert_eq!(
            fan_points_require_manage_hardware(&points_json),
            expected_mh,
            "unexpected classification for fan points float speed {speed}"
        );
    }

    // 3. Alias parity (`waterCoolerFan`, `pump`, `cpu`, `gpu`).
    let alias_cases: [(&str, bool); 6] = [
        (
            r#"{"id":"a1","name":"A1","fan":{"useControl":true,"pump":[{"temp":40,"speed":3}]}}"#,
            true,
        ),
        (
            r#"{"id":"a2","name":"A2","fan":{"useControl":true,"waterCoolerFan":[{"temp":40,"speed":0}]}}"#,
            true,
        ),
        (
            r#"{"id":"a3","name":"A3","fan":{"useControl":true,"waterCoolerFan":[{"temp":40,"speed":0.6}]}}"#,
            true,
        ),
        (
            r#"{"id":"a4","name":"A4","fan":{"useControl":true,"tableWaterCoolerFan":[],"cpu":[{"temp":40,"speed":0}]}}"#,
            true,
        ),
        (
            r#"{"id":"a5","name":"A5","fan":{"useControl":true,"tableWaterCoolerFan":[],"gpu":[{"temp":40,"speed":0.4}]}}"#,
            true,
        ),
        (
            r#"{"id":"a6","name":"A6","fan":{"useControl":true,"waterCoolerFan":[{"temp":40,"speed":40}]}}"#,
            false,
        ),
    ];
    for (case, expected_mh) in alias_cases {
        let contract_mh = ucc_contracts::profile_requires_manage_hardware(case);
        let ipc_mh = profile_requires_manage_hardware(case);
        assert_eq!(
            ipc_mh, expected_mh,
            "unexpected ipc classification on alias case: {case}"
        );
        assert_eq!(
            contract_mh, expected_mh,
            "unexpected ucc-contracts classification on alias case: {case}"
        );
    }

    // 4. Oversized (> 256 KiB) payload fails closed everywhere.
    let oversized = " ".repeat(MAX_DBUS_JSON_PAYLOAD_BYTES + 1);
    assert!(profile_requires_manage_hardware(&oversized));
    assert!(validate_and_classify_profile_json(&oversized).is_err());
    assert!(fan_profile_requires_manage_hardware(&oversized));
    assert!(validate_and_classify_fan_profile_json(&oversized)
        .0
        .is_err());
    assert!(fan_points_require_manage_hardware(&oversized));
}

#[test]
fn f27_ipc_manage_plugins_and_control_denial_parity_and_session_bound_predicate() {
    let backend = DefaultUccdBackend::new();

    // ManagePlugins must return UnsupportedInVersion DTO for both interactive and privileged
    // local callers, never misreporting a ManageHardware authorization denial.
    let plugin_payload = ActionPayload::Core(CoreCommand::ManagePluginReserved {
        plugin_id: "sample-plugin".to_string(),
    });
    let plugin_req_json = serde_json::to_string(&ActionRequest {
        id: plugin_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: plugin_payload,
        lease: None,
    })
    .unwrap();
    let ipc_req = IpcRequest {
        id: 2701,
        method: "ExecuteActionJSON".to_string(),
        params: json!({ "requestJson": plugin_req_json }),
    };

    for caller in [
        CallerIdentity::interactive("IU:pid:1001"),
        CallerIdentity::privileged("BA:pid:1002"),
    ] {
        let resp = dispatch_json_rpc_with_identity(&backend, &ipc_req, &caller);
        assert!(
            resp.ok,
            "ManagePlugins for local caller {:?} must return structured DTO, got {:?}",
            caller.principal, resp
        );
        let raw_dto = resp
            .result
            .as_ref()
            .and_then(|v| v.as_str())
            .expect("ExecuteActionJSON result string");
        let dto: ExecuteActionResponseDto =
            serde_json::from_str(raw_dto).expect("valid ExecuteActionResponseDto");
        assert!(
            matches!(
                dto.outcome,
                ActionOutcome::Rejected(ref err)
                    if err.code == ActionErrorCode::UnsupportedInVersion
                        && err.message.contains("ManagePlugins")
                        && !err.message.contains("ManageHardware")
            ),
            "expected UnsupportedInVersion for ManagePlugins, got {:?}",
            dto.outcome
        );
    }

    // Denial messages must state the exact required level and never blame ManageHardware on Control/Read.
    let read_msg = access_denied_message("GetDiagnosticsJSON", IpcAccessLevel::Read);
    assert!(read_msg.contains("Read") && !read_msg.contains("ManageHardware"));
    let ctrl_msg = access_denied_message("SetActiveProfile", IpcAccessLevel::Control);
    assert!(ctrl_msg.contains("Control") && !ctrl_msg.contains("ManageHardware"));
    let mh_msg = access_denied_message("SetChargeStartThreshold", IpcAccessLevel::ManageHardware);
    assert!(mh_msg.contains("ManageHardware"));

    // Public `acquires_session_bound` predicate must cover RegisterPowerRequest and SessionBound leases.
    let power_req = ActionRequest {
        id: ActionId::new("core.power.register_request"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::RegisterPowerRequest {
            app_id: "game".to_string(),
            mode: "performance".to_string(),
            ttl_ms: Some(30_000),
        }),
        lease: None,
    };
    assert!(
        acquires_session_bound(&power_req),
        "RegisterPowerRequest must be classified as session-bound"
    );

    let session_lease_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(10_000),
            payload: json!({"profile_id": "quiet"}),
        }),
        lease: None,
    };
    assert!(acquires_session_bound(&session_lease_req));

    let attached_lease_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(5_000),
        }),
    };
    assert!(acquires_session_bound(&attached_lease_req));

    let plain_req = ActionRequest {
        id: ActionId::new("core.profile.set_active"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "balanced".to_string(),
        }),
        lease: None,
    };
    assert!(!acquires_session_bound(&plain_req));
}

#[test]
fn f18_ipc_set_water_cooler_led_color_enforces_mode_0_to_3() {
    let backend = RecordingLedBackend {
        calls: AtomicUsize::new(0),
    };

    for valid_mode in 0..=3 {
        let req = IpcRequest {
            id: 1800 + u64::try_from(valid_mode).unwrap(),
            method: "SetWaterCoolerLEDColor".to_string(),
            params: json!({ "red": 10, "green": 20, "blue": 30, "mode": valid_mode }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, false);
        assert!(
            resp.ok && resp.result == Some(json!(true)),
            "mode {valid_mode} must be accepted over IPC, got {resp:?}"
        );
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 4);

    for invalid_mode in [-1, 4, 5, 6, 7, 8, 9, 10] {
        let req = IpcRequest {
            id: 1850 + u64::try_from(invalid_mode + 1).unwrap(),
            method: "SetWaterCoolerLEDColor".to_string(),
            params: json!({ "red": 10, "green": 20, "blue": 30, "mode": invalid_mode }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, false);
        assert!(
            !resp.ok,
            "mode {invalid_mode} must be rejected over IPC, got {resp:?}"
        );
    }
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        4,
        "rejected LED modes must never reach backend"
    );
}

#[test]
fn f37_dbus_policy_xml_symmetry_between_com_and_de_uniwill_uccd() {
    let conf_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../uccd/com.uniwill.uccd.conf");
    let xml = std::fs::read_to_string(&conf_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", conf_path.display()));

    fn parse_attrs(tag: &str) -> BTreeMap<String, String> {
        let mut attrs = BTreeMap::new();
        let mut rest = tag;
        while let Some(eq) = rest.find('=') {
            let key_part = rest[..eq].trim();
            let key = key_part
                .rsplit(|c: char| c.is_whitespace() || c == '<')
                .next()
                .unwrap_or("")
                .trim();
            let after_eq = rest[eq + 1..].trim_start();
            let Some(after_q) = after_eq.strip_prefix('"') else {
                break;
            };
            let Some(end_q) = after_q.find('"') else {
                break;
            };
            attrs.insert(key.to_string(), after_q[..end_q].to_string());
            rest = &after_q[end_q + 1..];
        }
        attrs
    }

    fn extract_allow_tags(policy_block: &str) -> Vec<BTreeMap<String, String>> {
        let mut tags = Vec::new();
        let mut cursor = policy_block;
        while let Some(start) = cursor.find("<allow") {
            let rest = &cursor[start..];
            let end = rest.find("/>").expect("<allow ... /> must be closed");
            tags.push(parse_attrs(&rest[..end]));
            cursor = &rest[end + 2..];
        }
        tags
    }

    // Extract <policy user="root"> ... </policy>
    let root_start = xml
        .find("<policy user=\"root\">")
        .expect("missing root policy");
    let root_end = xml[root_start..]
        .find("</policy>")
        .expect("unclosed root policy")
        + root_start;
    let root_allows = extract_allow_tags(&xml[root_start..root_end]);

    let mut root_own = Vec::new();
    let mut root_send_dest = Vec::new();
    let mut root_recv_sender = Vec::new();
    for attrs in &root_allows {
        if let Some(v) = attrs.get("own") {
            root_own.push(v.as_str());
        }
        if let Some(v) = attrs.get("send_destination") {
            root_send_dest.push(v.as_str());
        }
        if let Some(v) = attrs.get("receive_sender") {
            root_recv_sender.push(v.as_str());
        }
    }
    let expected_pair = BTreeSet::from(["com.uniwill.uccd", "de.uniwill.uccd"]);
    assert_eq!(
        root_own.len(),
        2,
        "root <allow own> must have exactly 2 unique entries"
    );
    assert_eq!(root_own.into_iter().collect::<BTreeSet<_>>(), expected_pair);
    assert_eq!(
        root_send_dest.len(),
        2,
        "root <allow send_destination> must have exactly 2 unique entries"
    );
    assert_eq!(
        root_send_dest.into_iter().collect::<BTreeSet<_>>(),
        expected_pair
    );
    assert_eq!(
        root_recv_sender.len(),
        2,
        "root <allow receive_sender> must have exactly 2 unique entries (F-37)"
    );
    assert_eq!(
        root_recv_sender.into_iter().collect::<BTreeSet<_>>(),
        expected_pair
    );

    // Extract <policy context="default"> ... </policy>
    let def_start = xml
        .find("<policy context=\"default\">")
        .expect("missing default policy");
    let def_end = xml[def_start..]
        .find("</policy>")
        .expect("unclosed default policy")
        + def_start;
    let def_allows = extract_allow_tags(&xml[def_start..def_end]);

    let mut send_rules = Vec::new();
    let mut recv_rules = Vec::new();
    for attrs in &def_allows {
        if let Some(dest) = attrs.get("send_destination") {
            send_rules.push((
                dest.clone(),
                attrs.get("send_interface").cloned().unwrap_or_default(),
                attrs.get("send_type").cloned().unwrap_or_default(),
            ));
        }
        if let Some(sender) = attrs.get("receive_sender") {
            recv_rules.push((
                sender.clone(),
                attrs.get("receive_interface").cloned().unwrap_or_default(),
                attrs.get("receive_type").cloned().unwrap_or_default(),
            ));
        }
    }

    // No duplicate rules in default policy.
    let send_set: BTreeSet<_> = send_rules.iter().cloned().collect();
    assert_eq!(
        send_set.len(),
        send_rules.len(),
        "duplicate send_destination rules in default policy"
    );
    let recv_set: BTreeSet<_> = recv_rules.iter().cloned().collect();
    assert_eq!(
        recv_set.len(),
        recv_rules.len(),
        "duplicate receive_sender rules in default policy (F-37)"
    );

    // Symmetric send_destination rules for com.uniwill.uccd and de.uniwill.uccd.
    let com_send_ifaces: BTreeSet<_> = send_set
        .iter()
        .filter(|(d, _, _)| d == "com.uniwill.uccd")
        .map(|(_, i, t)| (i.clone(), t.clone()))
        .collect();
    let de_send_ifaces: BTreeSet<_> = send_set
        .iter()
        .filter(|(d, _, _)| d == "de.uniwill.uccd")
        .map(|(_, i, t)| (i.clone(), t.clone()))
        .collect();
    assert!(!com_send_ifaces.is_empty());
    assert_eq!(
        com_send_ifaces, de_send_ifaces,
        "send_destination interfaces must be symmetric between com.uniwill.uccd and de.uniwill.uccd"
    );

    // Symmetric receive_sender signal rules: full 2x2 matrix {com, de} x {com, de}.
    let expected_recv: BTreeSet<(String, String, String)> = BTreeSet::from([
        (
            "com.uniwill.uccd".to_string(),
            "com.uniwill.uccd".to_string(),
            "signal".to_string(),
        ),
        (
            "com.uniwill.uccd".to_string(),
            "de.uniwill.uccd".to_string(),
            "signal".to_string(),
        ),
        (
            "de.uniwill.uccd".to_string(),
            "com.uniwill.uccd".to_string(),
            "signal".to_string(),
        ),
        (
            "de.uniwill.uccd".to_string(),
            "de.uniwill.uccd".to_string(),
            "signal".to_string(),
        ),
    ]);
    assert_eq!(
        recv_set, expected_recv,
        "default receive_sender signal rules must be fully symmetric (F-37)"
    );
}

#[cfg(unix)]
mod unix_dbus_regressions {
    use super::*;
    use std::future::Future;
    use std::io::{BufRead, BufReader};
    use std::pin::Pin;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;
    use ucc_dbus::{
        register_uccd_service, AllowAllAuthorizer, AuthAction, Authorizer, UccdLegacyProxy,
        UccdProxy, DBUS_PATH, DBUS_PATH_ALT,
    };
    use zbus::connection::Builder;

    struct PrivateDbusDaemon {
        child: Child,
        address: String,
    }

    impl PrivateDbusDaemon {
        async fn spawn() -> Self {
            let child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed to run private D-Bus regression tests");
            let mut daemon = Self {
                child,
                address: String::new(),
            };
            let stdout = daemon.child.stdout.take().expect("piped stdout");
            let line = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    reader
                        .read_line(&mut line)
                        .expect("failed reading dbus-daemon address");
                    line
                }),
            )
            .await
            .expect("timed out reading dbus-daemon address")
            .expect("dbus-daemon address reader panicked");
            let address = line.trim().to_string();
            assert!(!address.is_empty(), "empty dbus-daemon address");
            daemon.address = address;
            daemon
        }
    }

    impl Drop for PrivateDbusDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Authorizer that denies `AuthAction::Read` after a short delay (15ms) so that even a
    /// `deadline_ms: 1` payload is proven to return `AuthDenied` rather than
    /// `CancelledBeforeExecution` (`F-38`).
    struct SlowDenyReadAuthorizer;

    impl Authorizer for SlowDenyReadAuthorizer {
        fn check_auth<'a>(
            &'a self,
            _conn: &'a zbus::Connection,
            _sender: Option<&'a str>,
            action: AuthAction,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                action != AuthAction::Read
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f38_dbus_execute_action_json_returns_auth_denied_before_parse_or_deadline() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let service = format!("org.test.uccd.f38_{}", std::process::id());
        let server = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(service.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        register_uccd_service(
            &server,
            Arc::new(DefaultUccdBackend::new()),
            Arc::new(SlowDenyReadAuthorizer),
        )
        .await
        .unwrap();

        let client = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let primary = UccdProxy::builder(&client)
            .destination(service.as_str())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let legacy = UccdLegacyProxy::builder(&client)
            .destination(service.as_str())
            .unwrap()
            .path(DBUS_PATH_ALT)
            .unwrap()
            .build()
            .await
            .unwrap();

        let tight_deadline_payload = serde_json::to_string(&ActionRequest {
            id: ActionId::new("core.profile.set_active"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: Some(1),
            payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "balanced".to_string(),
            }),
            lease: None,
        })
        .unwrap();

        let cases = [
            ("malformed_json", "{not-valid-json"),
            ("deadline_1ms", tight_deadline_payload.as_str()),
        ];

        for (label, raw_req) in cases {
            for resp_raw in [
                primary.execute_action_json(raw_req).await.unwrap(),
                legacy.execute_action_json(raw_req).await.unwrap(),
            ] {
                let dto: ExecuteActionResponseDto =
                    serde_json::from_str(&resp_raw).expect("valid ExecuteActionResponseDto");
                assert!(
                    matches!(
                        dto.outcome,
                        ActionOutcome::Rejected(ref err)
                            if err.code == ActionErrorCode::AuthDenied
                    ),
                    "F-38 ({label}): expected AuthDenied when Read is denied, got {:?}",
                    dto.outcome
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f18_dbus_set_water_cooler_led_color_enforces_mode_0_to_3() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let service = format!("org.test.uccd.f18_{}", std::process::id());
        let backend = Arc::new(RecordingLedBackend {
            calls: AtomicUsize::new(0),
        });
        let server = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(service.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        register_uccd_service(&server, backend.clone(), Arc::new(AllowAllAuthorizer))
            .await
            .unwrap();

        let client = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy = UccdProxy::builder(&client)
            .destination(service.as_str())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        for valid_mode in 0..=3 {
            assert!(
                proxy
                    .set_water_cooler_led_color(10, 20, 30, valid_mode)
                    .await
                    .unwrap(),
                "D-Bus SetWaterCoolerLEDColor must accept mode {valid_mode}"
            );
        }
        assert_eq!(backend.calls.load(Ordering::SeqCst), 4);

        for invalid_mode in [-1, 4, 5, 6, 7, 8, 9, 10] {
            assert!(
                !proxy
                    .set_water_cooler_led_color(10, 20, 30, invalid_mode)
                    .await
                    .unwrap(),
                "D-Bus SetWaterCoolerLEDColor must reject mode {invalid_mode}"
            );
        }
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            4,
            "rejected LED modes must never invoke backend over D-Bus"
        );
    }
}
