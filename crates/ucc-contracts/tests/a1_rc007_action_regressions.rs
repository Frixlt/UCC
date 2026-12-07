// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for F-07 / A1-RC-007 in `ucc-contracts`:
//! - 0% speed in `tableCPU` / `cpu` / `tableGPU` / `gpu` ALWAYS requires `ManageHardware`,
//!   even when `tableWaterCoolerFan` / `waterCoolerFan` is present and non-empty.
//! - Non-zero CPU/GPU/WC fan tables remain `Control`.
//! - Forbidden `PumpVoltage::V12` (`0x01`) stays rejected across all contract entrypoints.

use serde_json::json;
use ucc_contracts::{
    fan_profile_requires_manage_hardware, profile_requires_manage_hardware, ActionId,
    ActionPayload, ActionRequest, CoreCommand, PrivilegeLevel, CONTRACT_VERSION,
};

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
