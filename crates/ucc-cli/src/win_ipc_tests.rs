// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::client::extract_variant_i32;

#[test]
fn json_to_fan_data_preserves_nested_objects() {
    let raw = serde_json::json!({
        "temp": { "timestamp": 1234567_i64, "data": 62 },
        "speed": { "timestamp": 1234567_i64, "data": 45 },
        "realRpm": { "timestamp": 1234567_i64, "data": 3200 }
    });
    let map = json_to_fan_data(raw).expect("fan data map");
    assert_eq!(extract_variant_i32(map.get("temp").unwrap()), Some(62));
    assert_eq!(extract_variant_i32(map.get("speed").unwrap()), Some(45));
    assert_eq!(extract_variant_i32(map.get("realRpm").unwrap()), Some(3200));
}

#[test]
fn map_named_pipe_error_maps_access_denied_io_to_fdo_access_denied() {
    let err = map_named_pipe_error(NamedPipeError::Io(
        "CreateFileW failed (win32 error 5): Access denied".into(),
    ));
    assert!(matches!(
        err,
        zbus::Error::FDO(ref inner) if matches!(**inner, zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(ucc_dbus::is_access_denied(&err));

    let non_denied = map_named_pipe_error(NamedPipeError::Io("pipe busy".into()));
    assert!(matches!(non_denied, zbus::Error::InputOutput(_)));
    assert!(!ucc_dbus::is_access_denied(&non_denied));
}

#[test]
fn map_ipc_failure_classifies_ucc_dbus_unknown_method_and_auth_denied() {
    assert!(matches!(
        map_ipc_failure("authorization denied: unknown IPC method 'ExecuteActionJSON'".into()),
        zbus::Error::FDO(err) if matches!(*err, zbus::fdo::Error::UnknownMethod(_))
    ));
    assert!(matches!(
        map_ipc_failure("unknown IPC method 'LegacyMethod'".into()),
        zbus::Error::FDO(err) if matches!(*err, zbus::fdo::Error::UnknownMethod(_))
    ));
    assert!(matches!(
        map_ipc_failure("authorization denied: method 'SetActiveProfile' requires control privilege".into()),
        zbus::Error::FDO(err) if matches!(*err, zbus::fdo::Error::AccessDenied(_))
    ));
}

#[test]
fn allow_reconnect_retry_covers_reads_and_idempotent_lease_release() {
    assert!(allow_reconnect_retry_for_call(
        "GetActiveProfileJSON",
        &json!({})
    ));
    assert!(allow_reconnect_retry_for_call(
        "IsWaterCoolerEnabled",
        &json!({})
    ));
    assert!(allow_reconnect_retry_for_call(
        "ODMPowerLimitsJSON",
        &json!({})
    ));
    assert!(allow_reconnect_retry_for_call(
        "SetTempProfile",
        &json!({ "profileName": "" })
    ));
    assert!(!allow_reconnect_retry_for_call(
        "SetTempProfile",
        &json!({ "profileName": "Balanced" })
    ));
    let release_req_json = serde_json::to_string(&ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.lease.release"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::ReleaseLease {
            lease_id: 42,
        }),
        lease: None,
    })
    .expect("serialize release lease request");
    assert!(allow_reconnect_retry_for_call(
        "ExecuteActionJSON",
        &json!({ "requestJson": release_req_json })
    ));
    let forged_id_req_json = serde_json::to_string(&ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.lease.release"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetActiveProfile {
            profile_id: "Balanced".to_string(),
        }),
        lease: None,
    })
    .expect("serialize forged id request");
    assert!(!allow_reconnect_retry_for_call(
        "ExecuteActionJSON",
        &json!({ "requestJson": forged_id_req_json })
    ));
    let set_active_req_json = serde_json::to_string(&ucc_contracts::ActionRequest {
        id: ucc_contracts::ActionId::new("core.profile.set_active"),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetActiveProfile {
            profile_id: "Balanced".to_string(),
        }),
        lease: None,
    })
    .expect("serialize set_active request");
    assert!(!allow_reconnect_retry_for_call(
        "ExecuteActionJSON",
        &json!({ "requestJson": set_active_req_json })
    ));
    assert!(!allow_reconnect_retry_for_call(
        "ExecuteActionJSON",
        &json!({
            "requestJson": r#"{"id":"core.lease.release","payload":{"Core":{"ReleaseLease":{"lease_id":"l1"}}}}"#
        })
    ));
    assert!(!allow_reconnect_retry_for_call(
        "SetActiveProfile",
        &json!({ "id": "Balanced" })
    ));
}

#[test]
fn json_to_fan_data_rejects_excessive_nesting_depth() {
    let mut at_limit = json!(42);
    for _ in 0..MAX_JSON_DEPTH {
        at_limit = json!({ "next": at_limit });
    }
    assert!(
        json_to_fan_data(at_limit).is_ok(),
        "JSON exactly at MAX_JSON_DEPTH must be accepted"
    );

    let mut nested = json!(42);
    for _ in 0..=MAX_JSON_DEPTH {
        nested = json!({ "next": nested });
    }
    let err = json_to_fan_data(nested).expect_err("deep JSON must fail closed");
    assert!(
        err.to_string().contains("depth"),
        "unexpected error for excessive nesting depth: {err}"
    );
}
