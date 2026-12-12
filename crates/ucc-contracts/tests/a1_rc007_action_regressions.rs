// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for F-07 / A1-RC-007, W1-01 (RC-P01), and W1-19 (R1-02) in `ucc-contracts`:
//! - 0% speed in `tableCPU` / `cpu` / `tableGPU` / `gpu` ALWAYS requires `ManageHardware`,
//!   even when `tableWaterCoolerFan` / `waterCoolerFan` is present and non-empty.
//! - Non-zero CPU/GPU/WC fan tables remain `Control`.
//! - Forbidden `PumpVoltage::V12` (`0x01`) stays rejected across all contract entrypoints,
//!   including stringified `payload["fan_profiles_json"]` in `AcquireLease(TempFanCurves)`.
//! - `SetChargeThresholds` and `SetNvidiaPowerOffset` enforce `ucc-core` SSOT bounds.

use serde_json::{json, Value};
use ucc_contracts::{
    fan_profile_requires_manage_hardware, profile_requires_manage_hardware, ActionErrorCode,
    ActionId, ActionPayload, ActionRequest, CoreCommand, LeaseResource, LeaseScope, PrivilegeLevel,
    CONTRACT_VERSION, MAX_ACTION_JSON_DEPTH,
};

fn temp_fan_curves_lease_request(payload: Value) -> ActionRequest {
    ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload,
        }),
        lease: None,
    }
}

#[test]
fn f07_zero_speed_cpu_or_gpu_always_requires_manage_hardware_even_with_non_empty_wc_fan() {
    let valid_wc_fan = json!([
        {"temp": 40, "speed": 30},
        {"temp": 80, "speed": 100}
    ]);

    for key in ["tableCPU", "cpu", "tableGPU", "gpu"] {
        for zero_speed in [json!(0), json!(0.0), json!(0.4), json!(-1)] {
            // 1. Non-empty `tableWaterCoolerFan` + 0% CPU/GPU table must require ManageHardware.
            let fan_with_primary_wc = json!({
                "useControl": true,
                "tableWaterCoolerFan": valid_wc_fan,
                key: [{"temp": 40, "speed": zero_speed}, {"temp": 80, "speed": 80}]
            });
            assert!(
                fan_profile_requires_manage_hardware(&fan_with_primary_wc.to_string()),
                "F-07 bypass: {key} with speed={zero_speed} and non-empty tableWaterCoolerFan must require ManageHardware"
            );

            // 2. Non-empty `waterCoolerFan` alias + 0% CPU/GPU table must require ManageHardware.
            let fan_with_alias_wc = json!({
                "useControl": true,
                "waterCoolerFan": valid_wc_fan,
                key: [{"temp": 40, "speed": zero_speed}, {"temp": 80, "speed": 80}]
            });
            assert!(
                fan_profile_requires_manage_hardware(&fan_with_alias_wc.to_string()),
                "F-07 bypass: {key} with speed={zero_speed} and non-empty waterCoolerFan must require ManageHardware"
            );

            // 3. Full profile wrapper must also escalate to ManageHardware.
            let profile = json!({
                "id": "p-f07",
                "name": "F-07 Bypass Attempt",
                "fan": fan_with_primary_wc
            });
            assert!(
                profile_requires_manage_hardware(&profile.to_string()),
                "F-07 bypass: profile with {key} speed={zero_speed} and non-empty WC fan must require ManageHardware"
            );

            // 4. ActionRequest::required_privilege for SaveCustomProfile must return ManageHardware.
            let req = ActionRequest {
                id: ActionId::new("core.profile.save_custom"),
                schema_version: CONTRACT_VERSION,
                idempotency_key: None,
                expected_revision: None,
                deadline_ms: None,
                payload: ActionPayload::Core(CoreCommand::SaveCustomProfile {
                    profile_json: profile.to_string(),
                }),
                lease: None,
            };
            assert_eq!(
                req.payload.required_privilege(),
                PrivilegeLevel::ManageHardware,
                "SaveCustomProfile with {key} speed={zero_speed} must require ManageHardware"
            );
        }
    }
}

#[test]
fn f07_non_zero_cpu_gpu_and_wc_fan_tables_stay_control_privilege() {
    let profile = json!({
        "id": "p-safe-fans",
        "name": "Safe Non-Zero Fans",
        "fan": {
            "useControl": true,
            "autoControlWC": true,
            "tableWaterCoolerFan": [{"temp": 40, "speed": 25}, {"temp": 80, "speed": 100}],
            "tableCPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 90}],
            "tableGPU": [{"temp": 40, "speed": 25}, {"temp": 80, "speed": 95}]
        }
    });

    assert!(
        !profile_requires_manage_hardware(&profile.to_string()),
        "non-zero CPU/GPU/WC fan tables must remain Control tier"
    );

    let req = ActionRequest {
        id: ActionId::new("core.profile.save_custom"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SaveCustomProfile {
            profile_json: profile.to_string(),
        }),
        lease: None,
    };
    assert_eq!(req.payload.required_privilege(), PrivilegeLevel::Control);
}

#[test]
fn w1_01_temp_fan_curves_fan_profiles_json_requires_manage_hardware() {
    let privileged_cases = [
        ("useControl: false", json!({"useControl": false})),
        (
            "tableCPU speed: 0",
            json!({
                "useControl": true,
                "tableCPU": [{"temp": 40, "speed": 0}, {"temp": 80, "speed": 80}]
            }),
        ),
        (
            "manualPumpVoltage: 2",
            json!({
                "useControl": true,
                "manualPumpVoltage": 2
            }),
        ),
    ];

    for (label, inner) in privileged_cases {
        let req = temp_fan_curves_lease_request(json!({
            "fan_profiles_json": inner.to_string()
        }));
        assert_eq!(
            req.payload.required_privilege(),
            PrivilegeLevel::ManageHardware,
            "W1-01 bypass: TempFanCurves fan_profiles_json ({label}) must require ManageHardware"
        );
        assert_eq!(
            req.validate_pre_auth_and_privilege(),
            Ok(PrivilegeLevel::ManageHardware),
            "W1-01 bypass: validate_pre_auth_and_privilege for ({label}) must return ManageHardware"
        );
    }

    // Non-string fan_profiles_json must fail-closed to ManageHardware and fail pre-auth validation.
    for bad_value in [json!(123), json!(true), json!(null), json!({})] {
        let req = temp_fan_curves_lease_request(json!({
            "fan_profiles_json": bad_value
        }));
        assert_eq!(
            req.payload.required_privilege(),
            PrivilegeLevel::ManageHardware,
            "non-string fan_profiles_json ({bad_value}) must fail-closed to ManageHardware"
        );
        assert_eq!(
            req.payload.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::ValidationError,
            "non-string fan_profiles_json ({bad_value}) must fail validate_pre_auth"
        );
    }

    // Safe non-zero fan_profiles_json stays Control tier.
    let safe_inner = json!({
        "useControl": true,
        "autoControlWC": true,
        "tableCPU": [{"temp": 40, "speed": 25}, {"temp": 80, "speed": 90}],
        "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 95}]
    });
    let safe_req = temp_fan_curves_lease_request(json!({
        "fan_profiles_json": safe_inner.to_string()
    }));
    assert_eq!(
        safe_req.validate_pre_auth_and_privilege(),
        Ok(PrivilegeLevel::Control)
    );
}

#[test]
fn w1_01_temp_fan_curves_fan_profiles_json_rejects_v12_safety() {
    let v12_cases = [
        (
            "manualPumpVoltage: 1",
            json!({
                "useControl": true,
                "manualPumpVoltage": 1
            }),
        ),
        (
            "tablePump speed: 4",
            json!({
                "useControl": true,
                "tablePump": [{"temp": 40, "speed": 4}]
            }),
        ),
    ];

    for (label, inner) in v12_cases {
        let req = temp_fan_curves_lease_request(json!({
            "fan_profiles_json": inner.to_string()
        }));
        assert_eq!(
            req.payload.validate_safety().unwrap_err().code,
            ActionErrorCode::SafetyRejected,
            "W1-01 safety bypass: validate_safety must reject V12 in fan_profiles_json ({label})"
        );
        assert_eq!(
            req.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::SafetyRejected,
            "W1-01 safety bypass: ActionRequest::validate_pre_auth must reject V12 ({label})"
        );
    }
}

#[test]
fn w1_01_temp_fan_curves_fan_profiles_json_rejects_invalid_and_deep_json() {
    // 1. Malformed JSON string.
    let malformed = temp_fan_curves_lease_request(json!({
        "fan_profiles_json": "{not valid json"
    }));
    assert_eq!(
        malformed.payload.required_privilege(),
        PrivilegeLevel::ManageHardware
    );
    assert_eq!(
        malformed.payload.validate_pre_auth().unwrap_err().code,
        ActionErrorCode::ValidationError
    );

    // 2. Deeply nested JSON exceeding MAX_ACTION_JSON_DEPTH.
    let deep_json = format!(
        "{}1{}",
        "{\"a\":".repeat(MAX_ACTION_JSON_DEPTH + 1),
        "}".repeat(MAX_ACTION_JSON_DEPTH + 1)
    );
    let deep_req = temp_fan_curves_lease_request(json!({
        "fan_profiles_json": deep_json
    }));
    assert_eq!(
        deep_req.payload.required_privilege(),
        PrivilegeLevel::ManageHardware
    );
    assert_eq!(
        deep_req.payload.validate_pre_auth().unwrap_err().code,
        ActionErrorCode::ValidationError
    );

    // 3. Valid JSON primitives (not an object or array) must be rejected.
    for primitive in ["42", "true", "null", "\"plain_string\""] {
        let prim_req = temp_fan_curves_lease_request(json!({
            "fan_profiles_json": primitive
        }));
        assert_eq!(
            prim_req.payload.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::ValidationError,
            "primitive fan_profiles_json ({primitive}) must be rejected"
        );
    }
}

#[test]
fn w1_19_set_charge_thresholds_ssot_boundaries() {
    for (start_percent, end_percent) in [(20, 21), (20, 100), (95, 100), (40, 80)] {
        let payload = ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent,
            end_percent,
        });
        assert!(
            payload.validate_pre_auth().is_ok(),
            "expected valid charge thresholds ({start_percent}, {end_percent})"
        );
    }

    for (start_percent, end_percent) in
        [(19, 80), (96, 100), (20, 19), (20, 101), (80, 80), (85, 80)]
    {
        let payload = ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent,
            end_percent,
        });
        assert_eq!(
            payload.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::ValidationError,
            "expected ValidationError for charge thresholds ({start_percent}, {end_percent})"
        );
    }
}

#[test]
fn w1_19_set_nvidia_power_offset_ssot_boundaries() {
    for offset_watts in [-50, 0, 100] {
        let payload = ActionPayload::Core(CoreCommand::SetNvidiaPowerOffset { offset_watts });
        assert!(
            payload.validate_pre_auth().is_ok(),
            "expected valid nvidia power offset {offset_watts}W"
        );
    }

    for offset_watts in [-51, 101, i32::MIN, i32::MAX] {
        let payload = ActionPayload::Core(CoreCommand::SetNvidiaPowerOffset { offset_watts });
        assert_eq!(
            payload.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::ValidationError,
            "expected ValidationError for nvidia power offset {offset_watts}W"
        );
    }
}

#[test]
fn w5_01_temporary_fan_curves_water_cooler_fan_zero_speed_requires_manage_hardware() {
    let zero_curves = ucc_core::TemporaryFanCurves {
        water_cooler_fan: vec![ucc_core::FanPoint::new(40, 0)],
        ..Default::default()
    };
    let zero_value = serde_json::to_value(&zero_curves).expect("serialize TemporaryFanCurves");
    let zero_json = serde_json::to_string(&zero_curves).expect("serialize TemporaryFanCurves");

    let lease_req = temp_fan_curves_lease_request(zero_value);
    assert_eq!(
        lease_req.payload.required_privilege(),
        PrivilegeLevel::ManageHardware,
        "W5-01: AcquireLease(TempFanCurves) with 0% water_cooler_fan must require ManageHardware"
    );

    let apply_payload = ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: zero_json,
    });
    assert_eq!(
        apply_payload.required_privilege(),
        PrivilegeLevel::ManageHardware,
        "W5-01: ApplyFanProfiles with 0% water_cooler_fan must require ManageHardware"
    );

    // Non-null, non-array water_cooler_fan must also fail-closed to ManageHardware.
    let malformed_wc = temp_fan_curves_lease_request(json!({
        "water_cooler_fan": "invalid"
    }));
    assert_eq!(
        malformed_wc.payload.required_privilege(),
        PrivilegeLevel::ManageHardware
    );

    // Non-zero water_cooler_fan curve remains Control tier.
    let safe_curves = ucc_core::TemporaryFanCurves {
        water_cooler_fan: vec![
            ucc_core::FanPoint::new(40, 30),
            ucc_core::FanPoint::new(80, 100),
        ],
        ..Default::default()
    };
    let safe_value = serde_json::to_value(&safe_curves).expect("serialize TemporaryFanCurves");
    let safe_json = serde_json::to_string(&safe_curves).expect("serialize TemporaryFanCurves");

    let safe_lease_req = temp_fan_curves_lease_request(safe_value);
    assert_eq!(
        safe_lease_req.payload.required_privilege(),
        PrivilegeLevel::Control,
        "W5-01: AcquireLease(TempFanCurves) with non-zero water_cooler_fan must remain Control"
    );

    let safe_apply_payload = ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: safe_json,
    });
    assert_eq!(
        safe_apply_payload.required_privilege(),
        PrivilegeLevel::Control,
        "W5-01: ApplyFanProfiles with non-zero water_cooler_fan must remain Control"
    );
}

#[test]
fn r1_f1_enable_water_cooler_false_escalates_to_manage_hardware() {
    // enableWaterCooler: false must escalate to ManageHardware (matching useControl, autoControlWC,
    // and CoreCommand::EnableWaterCooler { enabled: false }).
    let profile_disabled = json!({
        "id": "wc-off",
        "name": "WC Off",
        "fan": {
            "useControl": true,
            "autoControlWC": true,
            "enableWaterCooler": false
        }
    })
    .to_string();
    assert!(profile_requires_manage_hardware(&profile_disabled));

    for cmd in [
        CoreCommand::ApplyProfile {
            profile_json: profile_disabled.clone(),
        },
        CoreCommand::AddCustomProfile {
            profile_json: profile_disabled.clone(),
        },
        CoreCommand::SaveCustomProfile {
            profile_json: profile_disabled.clone(),
        },
        CoreCommand::UpdateCustomProfile {
            profile_json: profile_disabled.clone(),
        },
    ] {
        let payload = ActionPayload::Core(cmd);
        assert_eq!(payload.required_privilege(), PrivilegeLevel::ManageHardware);
        let req = ActionRequest {
            id: payload.action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload,
            lease: None,
        };
        let raw = serde_json::to_string(&req).expect("serialize ActionRequest");
        let (_, priv_level) =
            ActionRequest::parse_pre_auth_and_privilege(&raw).expect("valid request");
        assert_eq!(priv_level, PrivilegeLevel::ManageHardware);
    }

    // ApplyFanProfiles and AcquireLease(TempFanCurves) with enableWaterCooler: false also escalate.
    let fan_disabled = json!({"enableWaterCooler": false}).to_string();
    assert!(fan_profile_requires_manage_hardware(&fan_disabled));
    assert_eq!(
        ActionPayload::Core(CoreCommand::ApplyFanProfiles {
            fan_profiles_json: fan_disabled.clone(),
        })
        .required_privilege(),
        PrivilegeLevel::ManageHardware
    );
    assert_eq!(
        temp_fan_curves_lease_request(json!({"enableWaterCooler": false}))
            .payload
            .required_privilege(),
        PrivilegeLevel::ManageHardware
    );
    assert_eq!(
        temp_fan_curves_lease_request(json!({"fan_profiles_json": fan_disabled}))
            .payload
            .required_privilege(),
        PrivilegeLevel::ManageHardware
    );

    // Null (deserializes to false via deserialize_null_default in ucc-core) and malformed
    // non-boolean values must fail closed to ManageHardware (R6-F1).
    for bad in [
        json!(null),
        json!("true"),
        json!("false"),
        json!(0),
        json!(1),
        json!({}),
    ] {
        assert!(
            fan_profile_requires_manage_hardware(&json!({"enableWaterCooler": bad}).to_string()),
            "enableWaterCooler={bad} must escalate to ManageHardware"
        );
        let bad_profile = json!({
            "id": "wc-bad",
            "name": "WC Bad",
            "fan": {
                "useControl": true,
                "autoControlWC": true,
                "enableWaterCooler": bad
            }
        })
        .to_string();
        assert!(
            profile_requires_manage_hardware(&bad_profile),
            "profile with enableWaterCooler={bad} must escalate to ManageHardware"
        );
    }

    // Only explicit enableWaterCooler: true remains Control.
    let safe_fan = json!({
        "useControl": true,
        "autoControlWC": true,
        "enableWaterCooler": true
    });
    assert!(
        !fan_profile_requires_manage_hardware(&safe_fan.to_string()),
        "enableWaterCooler=true must remain Control"
    );
    let safe_profile = json!({
        "id": "wc-ok",
        "name": "WC OK",
        "fan": safe_fan
    })
    .to_string();
    assert!(
        !profile_requires_manage_hardware(&safe_profile),
        "profile with enableWaterCooler=true must remain Control"
    );
}
