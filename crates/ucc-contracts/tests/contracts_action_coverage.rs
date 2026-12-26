// SPDX-License-Identifier: GPL-3.0-or-later
//! Comprehensive coverage tests for `ucc-contracts` (`action`, `capability`, `lease`, `privilege`, `version`).

use serde_json::{json, Value};
use ucc_contracts::{
    fan_profile_requires_manage_hardware, fan_profile_value_requires_manage_hardware,
    profile_value_requires_manage_hardware, validate_fan_profile_pump_safety,
    validate_profile_pump_safety, ActionErrorCode, ActionId, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CapabilityAvailability, CapabilityConstraints,
    CapabilityDescriptor, CapabilityDomain, CapabilityId, CapabilitySnapshot, ContractVersion,
    CoreCommand, LeaseHandle, LeasePriority, LeaseResource, LeaseScope, PrivilegeLevel,
    SessionIdentity, TrustZone, CONTRACT_VERSION, MAX_ACTION_JSON_DEPTH, MAX_ACTION_REQUEST_BYTES,
    MAX_BATCH_STATE_MAP_ENTRIES, MAX_LEASE_TTL_MS,
};

fn make_request(payload: ActionPayload) -> ActionRequest {
    ActionRequest {
        id: payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload,
        lease: None,
    }
}

#[test]
fn capability_privilege_version_and_lease_helpers() {
    let cap_id = CapabilityId::new("cpu.tcc_offset");
    assert_eq!(cap_id.as_str(), "cpu.tcc_offset");

    assert!(CapabilityAvailability::Available.is_available());
    assert!(!CapabilityAvailability::Unavailable.is_available());
    assert!(!CapabilityAvailability::Degraded {
        reason: "thermal".to_string()
    }
    .is_available());

    let mut snap = CapabilitySnapshot::default();
    snap.entries.insert(
        "cap.ok".to_string(),
        CapabilityDescriptor {
            id: CapabilityId::new("cap.ok"),
            version: ContractVersion::default(),
            domain: CapabilityDomain::Cpu,
            supported: true,
            availability: CapabilityAvailability::Available,
            constraints: CapabilityConstraints::Bool,
            read_only: false,
        },
    );
    snap.entries.insert(
        "cap.unsup".to_string(),
        CapabilityDescriptor {
            id: CapabilityId::new("cap.unsup"),
            version: ContractVersion::default(),
            domain: CapabilityDomain::Gpu,
            supported: false,
            availability: CapabilityAvailability::Available,
            constraints: CapabilityConstraints::Bool,
            read_only: true,
        },
    );
    snap.entries.insert(
        "cap.deg".to_string(),
        CapabilityDescriptor {
            id: CapabilityId::new("cap.deg"),
            version: ContractVersion::default(),
            domain: CapabilityDomain::Cooling,
            supported: true,
            availability: CapabilityAvailability::Degraded {
                reason: "offline".to_string(),
            },
            constraints: CapabilityConstraints::Bool,
            read_only: false,
        },
    );
    assert!(snap.is_available("cap.ok"));
    assert!(!snap.is_available("cap.unsup"));
    assert!(!snap.is_available("cap.deg"));
    assert!(!snap.is_available("cap.missing"));

    let auth = AuthContext::core_internal("watchdog");
    assert_eq!(auth.granted, PrivilegeLevel::ManageHardware);
    assert_eq!(auth.trust_zone, TrustZone::Zone1Core);
    assert_eq!(auth.principal.quota_key, "internal:watchdog");

    assert_eq!(ContractVersion::default(), CONTRACT_VERSION);
    assert!(ContractVersion::new(1, 9, 0).is_compatible_for_read(CONTRACT_VERSION));
    assert!(!ContractVersion::new(2, 0, 0).is_compatible_for_read(CONTRACT_VERSION));

    let owner = CallerPrincipal::unix_uid(1000, Some(":1.42".to_string()));
    let admin = CallerPrincipal::unix_uid(0, None);
    let mut handle = LeaseHandle {
        lease_id: 7,
        resource: LeaseResource::TempProfile,
        scope: LeaseScope::SessionBound,
        priority: LeasePriority::User,
        principal: "uid:1000".to_string(),
        session: Some(SessionIdentity::new(":1.42", 1, "uid:1000")),
        acquired_seq: 1,
        acquired_at_awake_ns: 0,
        expires_at_awake_ns: Some(1_000_000),
        revoke_on_power_state_change: false,
        is_active_console: true,
        payload: json!({"profile_id": "balanced"}),
    };
    handle.redact_in_place(&owner);
    assert_eq!(handle.principal, "uid:1000");
    assert_eq!(handle.payload, json!({"profile_id": "balanced"}));
    handle.redact_in_place(&admin);
    assert_eq!(handle.principal, "uid:1000");
}

#[test]
fn all_core_command_action_ids_and_privileges() {
    let cases: Vec<(CoreCommand, &str, PrivilegeLevel)> = vec![
        (
            CoreCommand::AddCustomProfile {
                profile_json: r#"{"id":"c1"}"#.to_string(),
            },
            "core.profile.add_custom",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SaveCustomProfile {
                profile_json: r#"{"id":"c2","odmPowerLimits":[45]}"#.to_string(),
            },
            "core.profile.save_custom",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::UpdateCustomProfile {
                profile_json: r#"{"id":"c3"}"#.to_string(),
            },
            "core.profile.update_custom",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::DeleteCustomProfile {
                profile_id: "c1".to_string(),
            },
            "core.profile.delete_custom",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetStateMap {
                state_key: "power_ac".to_string(),
                profile_id: "balanced".to_string(),
            },
            "core.profile.set_state_map",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetChargeProfile {
                profile: "high_capacity".to_string(),
            },
            "core.power.set_charge_profile",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::SetPowerDeviceSettings {
                settings_json: "{}".to_string(),
            },
            "core.power.set_device_settings",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetKeyboardBacklightStates {
                states_json: "[]".to_string(),
            },
            "core.lighting.set_keyboard",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetLightbarSettings {
                settings_json: "{}".to_string(),
            },
            "core.lighting.set_lightbar",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetWaterCoolerFanSpeed { percent: 0 },
            "core.cooling.set_wc_fan_speed",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::SetWaterCoolerFanSpeed { percent: 50 },
            "core.cooling.set_wc_fan_speed",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetWaterCoolerAutoControl { enabled: true },
            "core.cooling.set_wc_auto_control",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetSensorDataCollectionStatus { enabled: true },
            "core.telemetry.set_collection",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::UnregisterPowerRequest {
                app_id: "app1".to_string(),
            },
            "core.power.unregister_request",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::ManagePluginReserved {
                plugin_id: "plug".to_string(),
            },
            "plugin.manage",
            PrivilegeLevel::ManagePlugins,
        ),
        (
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({"name": "benign"}),
            },
            "core.lease.acquire",
            PrivilegeLevel::Control,
        ),
    ];

    for (cmd, expected_id, expected_priv) in cases {
        let payload = ActionPayload::Core(cmd);
        assert_eq!(payload.action_id_str(), expected_id);
        assert_eq!(payload.action_id(), ActionId::new(expected_id));
        assert_eq!(payload.required_privilege(), expected_priv);
    }
}

#[test]
fn validate_pre_auth_covers_all_command_error_branches() {
    // Percent > 100
    for cmd in [
        CoreCommand::SetDisplayBrightness { percent: 101 },
        CoreCommand::SetWaterCoolerFanSpeed { percent: 101 },
    ] {
        let err = ActionPayload::Core(cmd).validate_pre_auth().unwrap_err();
        assert_eq!(err.code, ActionErrorCode::ValidationError);
    }

    // Invalid mode button action
    let err = ActionPayload::Core(CoreCommand::SetModeButtonAction {
        action: "invalid_action".to_string(),
    })
    .validate_pre_auth()
    .unwrap_err();
    assert_eq!(err.code, ActionErrorCode::ValidationError);

    // SetBatchStateMap: too many entries, invalid state_key, control char
    let too_many: Vec<(String, String)> = (0..=MAX_BATCH_STATE_MAP_ENTRIES)
        .map(|i| ("power_ac".to_string(), format!("p{i}")))
        .collect();
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetBatchStateMap { entries: too_many })
            .validate_pre_auth()
            .unwrap_err()
            .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetBatchStateMap {
            entries: vec![("power_invalid".to_string(), "balanced".to_string())]
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetBatchStateMap {
            entries: vec![("power_ac".to_string(), "bad\nid".to_string())]
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert!(ActionPayload::Core(CoreCommand::SetBatchStateMap {
        entries: vec![("power_ac".to_string(), "balanced".to_string())]
    })
    .validate_pre_auth()
    .is_ok());
    // RC-050: empty string clears a state-map entry; whitespace-only remains rejected.
    assert!(ActionPayload::Core(CoreCommand::SetBatchStateMap {
        entries: vec![
            ("power_ac".to_string(), String::new()),
            ("power_bat".to_string(), "balanced".to_string()),
        ]
    })
    .validate_pre_auth()
    .is_ok());
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetBatchStateMap {
            entries: vec![("power_ac".to_string(), "   ".to_string())]
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );

    // Profile & fan JSON object/malformed/oversized validation directly on ActionPayload
    let oversized = format!(r#"{{"x":"{}"}}"#, "a".repeat(MAX_ACTION_REQUEST_BYTES));
    for cmd in [
        CoreCommand::ApplyProfile {
            profile_json: "[1,2]".to_string(),
        },
        CoreCommand::AddCustomProfile {
            profile_json: "{bad".to_string(),
        },
        CoreCommand::SaveCustomProfile {
            profile_json: oversized.clone(),
        },
        CoreCommand::UpdateCustomProfile {
            profile_json: "42".to_string(),
        },
        CoreCommand::ApplyFanProfiles {
            fan_profiles_json: "[]".to_string(),
        },
        CoreCommand::SetPowerDeviceSettings {
            settings_json: "{bad".to_string(),
        },
        CoreCommand::SetLightbarSettings {
            settings_json: oversized.clone(),
        },
        CoreCommand::SetKeyboardBacklightStates {
            states_json: "{bad".to_string(),
        },
    ] {
        assert_eq!(
            ActionPayload::Core(cmd)
                .validate_pre_auth()
                .unwrap_err()
                .code,
            ActionErrorCode::ValidationError
        );
    }
    assert!(ActionPayload::Core(CoreCommand::SetPowerDeviceSettings {
        settings_json: "{}".to_string()
    })
    .validate_pre_auth()
    .is_ok());
    assert!(
        ActionPayload::Core(CoreCommand::SetKeyboardBacklightStates {
            states_json: "[]".to_string()
        })
        .validate_pre_auth()
        .is_ok()
    );

    // AcquireLease: ttl bounds, non-object payload, non-string/invalid profile_id, deep Value::Array & Value::Object
    for ttl in [0, MAX_LEASE_TTL_MS + 1] {
        assert_eq!(
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(ttl),
                payload: json!({}),
            })
            .validate_pre_auth()
            .unwrap_err()
            .code,
            ActionErrorCode::ValidationError
        );
    }
    assert_eq!(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
            payload: json!([1, 2]),
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
            payload: json!({"profile_id": 123}),
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
            payload: json!({"profile_id": ""}),
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );

    // Deep nested Value::Array and Value::Object exceeding MAX_ACTION_JSON_DEPTH
    let mut deep_arr = json!(1);
    for _ in 0..=(MAX_ACTION_JSON_DEPTH + 1) {
        deep_arr = Value::Array(vec![deep_arr]);
    }
    assert_eq!(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
            payload: deep_arr,
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    let mut deep_obj = json!(1);
    for _ in 0..=(MAX_ACTION_JSON_DEPTH + 1) {
        let mut m = serde_json::Map::new();
        m.insert("k".to_string(), deep_obj);
        deep_obj = Value::Object(m);
    }
    assert_eq!(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
            payload: deep_obj,
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );

    // RegisterPowerRequest ttl bounds
    for ttl in [0, MAX_LEASE_TTL_MS + 1] {
        assert_eq!(
            ActionPayload::Core(CoreCommand::RegisterPowerRequest {
                app_id: "app".to_string(),
                mode: "ac".to_string(),
                ttl_ms: Some(ttl),
            })
            .validate_pre_auth()
            .unwrap_err()
            .code,
            ActionErrorCode::ValidationError
        );
    }

    // DeleteCustomProfile, SetManualPowerMode, SetChargeProfile, UnregisterPowerRequest, SetStateMap
    assert_eq!(
        ActionPayload::Core(CoreCommand::DeleteCustomProfile {
            profile_id: "\t".to_string()
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetManualPowerMode {
            mode: "turbo".to_string()
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetChargeProfile {
            profile: "bad\x00prof".to_string()
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::UnregisterPowerRequest {
            app_id: " ".to_string()
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetStateMap {
            state_key: "power_bogus".to_string(),
            profile_id: "balanced".to_string()
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert!(ActionPayload::Core(CoreCommand::SetStateMap {
        state_key: "power_ac".to_string(),
        profile_id: "balanced".to_string()
    })
    .validate_pre_auth()
    .is_ok());
    // RC-050: empty string clears a state-map entry; whitespace-only remains rejected.
    assert!(ActionPayload::Core(CoreCommand::SetStateMap {
        state_key: "power_ac".to_string(),
        profile_id: String::new()
    })
    .validate_pre_auth()
    .is_ok());
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetStateMap {
            state_key: "power_ac".to_string(),
            profile_id: "   ".to_string()
        })
        .validate_pre_auth()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
}

#[test]
fn validate_safety_and_request_single_pass_helpers() {
    // ActionPayload::validate_safety direct paths
    assert_eq!(
        ActionPayload::Core(CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 1 })
            .validate_safety()
            .unwrap_err()
            .code,
        ActionErrorCode::SafetyRejected
    );
    assert_eq!(
        ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: "{not-json".to_string()
        })
        .validate_safety()
        .unwrap_err()
        .code,
        ActionErrorCode::ValidationError
    );
    assert!(ActionPayload::Core(CoreCommand::AddCustomProfile {
        profile_json: r#"{"fan":null}"#.to_string()
    })
    .validate_safety()
    .is_ok());
    assert!(ActionPayload::Core(CoreCommand::SaveCustomProfile {
        profile_json: r#"{"fan":{"tablePump":null,"manualPumpVoltage":null}}"#.to_string()
    })
    .validate_safety()
    .is_ok());
    assert!(ActionPayload::Core(CoreCommand::UpdateCustomProfile {
        profile_json: r#"{"fan":{"tablePump":[{"temp":40,"speed":2.5}]}}"#.to_string()
    })
    .validate_safety()
    .is_ok());
    assert!(ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: r#"{"nested":[{"tablePump":[{"temp":50,"speed":2}]}]}"#.to_string()
    })
    .validate_safety()
    .is_ok());

    // Pump table safety error cases
    for bad_profile in [
        json!({"fan": 123}),
        json!({"fan": {"tablePump": [123]}}),
        json!({"fan": {"tablePump": [{"temp": 50}]}}),
        json!({"fan": {"tablePump": [{"temp": 50, "speed": 4.5}]}}),
        json!({"fan": {"tablePump": [{"temp": 50, "speed": "fast"}]}}),
        json!({"fan": {"tablePump": "not-array"}}),
        json!({"fan": {"manualPumpVoltage": 1.5}}),
        json!({"fan": {"manualPumpVoltage": 9_000_000_000_i64}}),
        json!({"fan": {"manualPumpVoltage": "v11"}}),
    ] {
        assert_eq!(
            validate_profile_pump_safety(&bad_profile).unwrap_err().code,
            ActionErrorCode::SafetyRejected
        );
    }

    // Fan profile pump safety depth & scalar (aligned with check_json_depth: 16 ok, 17 rejected)
    assert!(validate_fan_profile_pump_safety(&json!({}), MAX_ACTION_JSON_DEPTH).is_ok());
    assert_eq!(
        validate_fan_profile_pump_safety(&json!({}), MAX_ACTION_JSON_DEPTH + 1)
            .unwrap_err()
            .code,
        ActionErrorCode::ValidationError
    );
    assert!(validate_fan_profile_pump_safety(&json!(true), 0).is_ok());

    // ActionRequest::validate_pre_auth_and_privilege & validate_pre_auth for profile & fan variants
    for cmd in [
        CoreCommand::AddCustomProfile {
            profile_json: r#"{"id":"p1"}"#.to_string(),
        },
        CoreCommand::SaveCustomProfile {
            profile_json: r#"{"id":"p2"}"#.to_string(),
        },
        CoreCommand::UpdateCustomProfile {
            profile_json: r#"{"id":"p3"}"#.to_string(),
        },
        CoreCommand::ApplyFanProfiles {
            fan_profiles_json: r#"{"tableCPU":[{"temp":50,"speed":50}]}"#.to_string(),
        },
    ] {
        let req = make_request(ActionPayload::Core(cmd));
        assert_eq!(
            req.validate_pre_auth_and_privilege().unwrap(),
            PrivilegeLevel::Control
        );
        assert!(req.validate_pre_auth().is_ok());
    }

    let priv_fan_req = make_request(ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: r#"{"useControl":false}"#.to_string(),
    }));
    assert_eq!(
        priv_fan_req.validate_pre_auth_and_privilege().unwrap(),
        PrivilegeLevel::ManageHardware
    );

    for bad_cmd in [
        CoreCommand::SaveCustomProfile {
            profile_json: "[]".to_string(),
        },
        CoreCommand::ApplyFanProfiles {
            fan_profiles_json: "[]".to_string(),
        },
    ] {
        let req = make_request(ActionPayload::Core(bad_cmd));
        assert_eq!(
            req.validate_pre_auth_and_privilege().unwrap_err().code,
            ActionErrorCode::ValidationError
        );
        assert_eq!(
            req.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::ValidationError
        );
    }
}

#[test]
fn privilege_classifiers_fail_closed_on_edge_types() {
    // Non-object root and non-object sections
    assert!(profile_value_requires_manage_hardware(&json!(null)));
    assert!(profile_value_requires_manage_hardware(&json!({"fan": 123})));
    assert!(!profile_value_requires_manage_hardware(
        &json!({"fan": null})
    ));

    // odmPowerLimits variants
    assert!(!profile_value_requires_manage_hardware(
        &json!({"odmPowerLimits": []})
    ));
    assert!(profile_value_requires_manage_hardware(
        &json!({"odmPowerLimits": [45]})
    ));
    assert!(!profile_value_requires_manage_hardware(
        &json!({"odmPowerLimits": {"tdpValues": null}})
    ));
    assert!(profile_value_requires_manage_hardware(
        &json!({"odmPowerLimits": {"tdpValues": "bad"}})
    ));
    assert!(profile_value_requires_manage_hardware(
        &json!({"odmPowerLimits": "bad"})
    ));

    // has_active_charging_value null & non-string/number
    assert!(!profile_value_requires_manage_hardware(
        &json!({"chargingProfile": null})
    ));
    assert!(profile_value_requires_manage_hardware(
        &json!({"chargingProfile": true})
    ));

    // wc_pump_table_non_empty & wc_fan_table_has_zero_speed & manual_fan_speed
    assert!(!fan_profile_value_requires_manage_hardware(
        &json!({"tablePump": null, "useControl": null, "autoControlWC": null, "manualFanSpeed": null}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"tablePump": "bad"}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"useControl": "true"}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"autoControlWC": "true"}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"manualPumpVoltage": "off"}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"manualFanSpeed": "50"}),
        0
    ));
    assert!(!fan_profile_value_requires_manage_hardware(
        &json!({"manualFanSpeed": -1.0}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"manualFanSpeed": 0.5}),
        0
    ));
    assert!(!fan_profile_value_requires_manage_hardware(
        &json!({"manualFanSpeed": 50.0}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"tableWaterCoolerFan": [{"speed": "0"}]}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"tableWaterCoolerFan": "bad"}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"tableWaterCoolerFan": [{"speed": 0.5}]}),
        0
    ));
    assert!(!fan_profile_value_requires_manage_hardware(
        &json!({"tableWaterCoolerFan": [{"speed": u64::MAX}]}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"tableCPU": "bad"}),
        0
    ));
    assert!(!fan_profile_value_requires_manage_hardware(
        &json!({}),
        MAX_ACTION_JSON_DEPTH
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({}),
        MAX_ACTION_JSON_DEPTH + 1
    ));
    assert!(fan_profile_value_requires_manage_hardware(&json!(true), 0));
    assert!(fan_profile_requires_manage_hardware("{malformed"));
}

#[test]
fn remaining_action_happy_paths_and_helpers() {
    use ucc_contracts::{
        fan_profile_requires_manage_hardware, profile_requires_manage_hardware, ActionError,
    };

    // ActionError::retryable & is_read_only_preview_exempt
    let retryable = ActionError::retryable(ActionErrorCode::QueueFull, "busy");
    assert!(retryable.retryable);
    assert_eq!(retryable.code, ActionErrorCode::QueueFull);

    let clear_temp = ActionPayload::Core(CoreCommand::ClearTempProfile);
    assert!(!clear_temp.is_read_only_preview_exempt());
    assert_eq!(clear_temp.action_id_str(), "core.profile.clear_temp");

    // Remaining action_id_str & required_privilege variants
    for (cmd, expected_id, expected_priv) in [
        (
            CoreCommand::SetManualPowerMode {
                mode: "ac".to_string(),
            },
            "core.power.set_manual_mode",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetModeButtonAction {
                action: "firmware".to_string(),
            },
            "core.settings.set_mode_button_action",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::RevertFanProfiles,
            "core.cooling.revert_fan_profiles",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetDisplayBrightness { percent: 50 },
            "core.display.set_brightness",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetWebcam { enabled: true },
            "core.display.set_webcam",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetFnLockStatus { enabled: false },
            "core.display.set_fn_lock",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 0 },
            "core.cooling.set_wc_pump_voltage",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::EnableWaterCooler { enabled: true },
            "core.cooling.enable_wc",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::ReleaseLease { lease_id: 1 },
            "core.lease.release",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::ApplyFanProfiles {
                fan_profiles_json: r#"{"tableCPU":[{"temp":50,"speed":50}]}"#.to_string(),
            },
            "core.cooling.apply_fan_profiles",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::ApplyFanProfiles {
                fan_profiles_json: r#"{"useControl":false}"#.to_string(),
            },
            "core.cooling.apply_fan_profiles",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({"tableCPU": [{"temp": 50, "speed": 50}]}),
            },
            "core.lease.acquire",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({"profile_id": "balanced"}),
            },
            "core.lease.acquire",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({"odmPowerLimits": [45]}),
            },
            "core.lease.acquire",
            PrivilegeLevel::ManageHardware,
        ),
        (
            CoreCommand::AcquireLease {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({}),
            },
            "core.lease.acquire",
            PrivilegeLevel::Control,
        ),
        (
            CoreCommand::AcquireLease {
                resource: LeaseResource::Custom("my_res".to_string()),
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({}),
            },
            "core.lease.acquire",
            PrivilegeLevel::ManageHardware,
        ),
    ] {
        let p = ActionPayload::Core(cmd);
        assert_eq!(p.action_id_str(), expected_id);
        assert_eq!(p.required_privilege(), expected_priv);
        assert!(p.validate_pre_auth().is_ok());
        assert!(p.validate_safety().is_ok());
    }

    // Valid pre-auth for SetChargeThresholds, SetMuxBootMode, SetNvidiaPowerOffset, RegisterPowerRequest
    for cmd in [
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        CoreCommand::SetMuxBootMode { mode: 1 },
        CoreCommand::SetNvidiaPowerOffset { offset_watts: 15 },
        CoreCommand::RegisterPowerRequest {
            app_id: "game".to_string(),
            mode: "ac".to_string(),
            ttl_ms: Some(5_000),
        },
    ] {
        let p = ActionPayload::Core(cmd);
        assert!(p.validate_pre_auth().is_ok());
        assert!(p.validate_safety().is_ok());
    }

    // truncate_for_error multibyte UTF-8 truncation (> 64 bytes)
    let long_utf8 = "ж".repeat(50); // 100 bytes
    let err = ActionPayload::Core(CoreCommand::SetModeButtonAction { action: long_utf8 })
        .validate_pre_auth()
        .unwrap_err();
    assert_eq!(err.code, ActionErrorCode::ValidationError);

    // manualPumpVoltage -1 and 0, nested array in fan_profile_value_requires_manage_hardware
    assert!(validate_profile_pump_safety(&json!({"fan": {"manualPumpVoltage": -1}})).is_ok());
    assert!(validate_profile_pump_safety(&json!({"fan": {"manualPumpVoltage": 0}})).is_ok());
    assert!(validate_profile_pump_safety(
        &json!({"fan": {"nested": [{"tablePump": [{"temp": 50, "speed": 2}]}]}})
    )
    .is_ok());
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"nested": [{"useControl": false}]}),
        0
    ));
    assert!(fan_profile_value_requires_manage_hardware(
        &json!({"manualFanSpeed": -2}),
        0
    ));

    // Oversized raw profile/fan JSON in required_privilege classifiers
    let oversized = format!(r#"{{"x":"{}"}}"#, "a".repeat(MAX_ACTION_REQUEST_BYTES));
    assert!(profile_requires_manage_hardware(&oversized));
    assert!(fan_profile_requires_manage_hardware(&oversized));

    // ActionRequest::parse_pre_auth happy path
    let req = make_request(ActionPayload::Core(CoreCommand::ClearTempProfile));
    let raw = serde_json::to_string(&req).unwrap();
    assert_eq!(ActionRequest::parse_pre_auth(&raw).unwrap(), req);
}

#[test]
fn r2_wire_dtos_events_and_commands_serde_roundtrip() {
    use std::collections::BTreeMap;
    use ucc_contracts::{
        ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, CapabilityAvailability,
        CapabilityConstraints, CapabilityDescriptor, CapabilityDomain, CapabilityId,
        CapabilitySnapshot, CoreCommand, DiagnosticsFreshnessDto, ExecuteActionResponseDto,
        GetActiveLeasesResponseDto, GetCapabilitiesResponseDto, GetDiagnosticsResponseDto,
        InputEdge, LeaseHandle, LeasePriority, LeaseResource, LeaseScope, LifecycleState,
        OwnershipState, SessionIdentity, SystemEvent, CONTRACT_VERSION,
    };

    let version = CONTRACT_VERSION;

    // 1. All ActionOutcome variants via ExecuteActionResponseDto
    let outcomes = vec![
        ActionOutcome::Applied {
            generation: 7,
            data: json!({"ok": true}),
        },
        ActionOutcome::Coalesced { superseded_by: 99 },
        ActionOutcome::Superseded { superseded_by: 100 },
        ActionOutcome::CancelledBeforeExecution,
        ActionOutcome::PartiallyApplied {
            details: json!({"warnings": ["w1"], "rollback_completed": true}),
        },
        ActionOutcome::OutcomeUnknown { correlation_id: 42 },
        ActionOutcome::Rejected(ActionError::retryable(
            ActionErrorCode::QueueFull,
            "ec busy",
        )),
    ];
    for (idx, outcome) in outcomes.into_iter().enumerate() {
        let dto = ExecuteActionResponseDto {
            contract_version: version,
            correlation_id: idx as u64 + 1,
            outcome,
        };
        let s = serde_json::to_string(&dto).expect("serialize ExecuteActionResponseDto");
        let decoded: ExecuteActionResponseDto =
            serde_json::from_str(&s).expect("deserialize ExecuteActionResponseDto");
        assert_eq!(decoded, dto);
    }

    // 2. GetCapabilitiesResponseDto (with CapabilityDescriptor & CapabilitySnapshot)
    let mut entries = BTreeMap::new();
    entries.insert(
        "cooling.fan_speed".to_string(),
        CapabilityDescriptor {
            id: CapabilityId::new("cooling.fan_speed"),
            version,
            domain: CapabilityDomain::Cooling,
            supported: true,
            availability: CapabilityAvailability::Available,
            constraints: CapabilityConstraints::Range {
                min: 0,
                max: 100,
                step: 1,
                unit: "%".into(),
            },
            read_only: false,
        },
    );
    entries.insert(
        "power.mode".to_string(),
        CapabilityDescriptor {
            id: CapabilityId::new("power.mode"),
            version,
            domain: CapabilityDomain::Power,
            supported: true,
            availability: CapabilityAvailability::Degraded {
                reason: "ac_only".into(),
            },
            constraints: CapabilityConstraints::Enum {
                values: vec!["balanced".into(), "performance".into()],
            },
            read_only: false,
        },
    );
    let caps = GetCapabilitiesResponseDto::from_snapshot(CapabilitySnapshot {
        contract_version: version,
        generation: 3,
        entries,
    });
    let caps_json = serde_json::to_string(&caps).expect("serialize GetCapabilitiesResponseDto");
    let caps_dec: GetCapabilitiesResponseDto =
        serde_json::from_str(&caps_json).expect("deserialize GetCapabilitiesResponseDto");
    assert_eq!(caps_dec, caps);

    // 3. GetActiveLeasesResponseDto
    let leases = GetActiveLeasesResponseDto {
        contract_version: version,
        generation: 5,
        leases: vec![LeaseHandle {
            lease_id: 11,
            acquired_seq: 2,
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            priority: LeasePriority::User,
            principal: "uid:1000".into(),
            session: Some(SessionIdentity {
                connection_id: ":1.55".into(),
                generation: 1,
                principal: "uid:1000".into(),
            }),
            acquired_at_awake_ns: 1_000,
            expires_at_awake_ns: Some(61_000),
            revoke_on_power_state_change: true,
            is_active_console: true,
            payload: json!({"profile_id": "quiet"}),
        }],
    };
    let leases_json = serde_json::to_string(&leases).expect("serialize GetActiveLeasesResponseDto");
    let leases_dec: GetActiveLeasesResponseDto =
        serde_json::from_str(&leases_json).expect("deserialize GetActiveLeasesResponseDto");
    assert_eq!(leases_dec, leases);

    // 4. GetDiagnosticsResponseDto
    let mut domain_health = BTreeMap::new();
    domain_health.insert("ec".into(), "healthy".into());
    let diag = GetDiagnosticsResponseDto {
        contract_version: version,
        lifecycle: LifecycleState::Running,
        ownership: OwnershipState::Claimed(4),
        thermal_safety: "normal".into(),
        transition_status: "converged".into(),
        arbiter_epoch: 4,
        published_revision: 9,
        domain_health,
        active_lease_count: 1,
        freshness: DiagnosticsFreshnessDto {
            last_tick_attempt_ns: Some(100),
            last_valid_temperature_ns: Some(95),
            last_successful_write_ns: Some(90),
            last_verified_readback_ns: Some(92),
            last_device_contact_ns: Some(99),
        },
        mode_reapply_pending: false,
        durability_unknown: false,
    };
    let diag_json = serde_json::to_string(&diag).expect("serialize GetDiagnosticsResponseDto");
    let diag_dec: GetDiagnosticsResponseDto =
        serde_json::from_str(&diag_json).expect("deserialize GetDiagnosticsResponseDto");
    assert_eq!(diag_dec, diag);

    // 5. All ActionOrigin variants
    let origins = vec![
        ActionOrigin::Dbus {
            sender: ":1.42".into(),
            uid: 1000,
        },
        ActionOrigin::NamedPipe {
            principal: r"DESKTOP\alice".into(),
            sid: "S-1-5-21-1".into(),
        },
        ActionOrigin::HardwareKey { code: 0x3A },
        ActionOrigin::Internal {
            component: "fan_loop".into(),
        },
    ];
    for origin in origins {
        let s = serde_json::to_string(&origin).expect("serialize ActionOrigin");
        let dec: ActionOrigin = serde_json::from_str(&s).expect("deserialize ActionOrigin");
        assert_eq!(dec, origin);
    }

    // 6. All 34 CoreCommand variants wrapped in ActionPayload::Core & ActionRequest
    let commands = vec![
        CoreCommand::SetActiveProfile {
            profile_id: "default".into(),
        },
        CoreCommand::ApplyProfile {
            profile_json: r#"{"name":"Quiet"}"#.into(),
        },
        CoreCommand::SetTempProfile {
            profile_id: "quiet".into(),
        },
        CoreCommand::ClearTempProfile,
        CoreCommand::AddCustomProfile {
            profile_json: r#"{"name":"Custom1"}"#.into(),
        },
        CoreCommand::SaveCustomProfile {
            profile_json: r#"{"name":"Custom1"}"#.into(),
        },
        CoreCommand::UpdateCustomProfile {
            profile_json: r#"{"name":"Custom1"}"#.into(),
        },
        CoreCommand::DeleteCustomProfile {
            profile_id: "custom1".into(),
        },
        CoreCommand::SetManualPowerMode {
            mode: "balanced".into(),
        },
        CoreCommand::SetStateMap {
            state_key: "ac".into(),
            profile_id: "default".into(),
        },
        CoreCommand::SetBatchStateMap {
            entries: vec![
                ("ac".into(), "default".into()),
                ("bat".into(), "quiet".into()),
            ],
        },
        CoreCommand::SetModeButtonAction {
            action: "cycle_profile".into(),
        },
        CoreCommand::ApplyFanProfiles {
            fan_profiles_json: "{}".into(),
        },
        CoreCommand::RevertFanProfiles,
        CoreCommand::SetNvidiaPowerOffset { offset_watts: 10 },
        CoreCommand::SetDisplayBrightness { percent: 65 },
        CoreCommand::SetWebcam { enabled: true },
        CoreCommand::SetFnLockStatus { enabled: false },
        CoreCommand::SetMuxBootMode { mode: 1 },
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        CoreCommand::SetChargeProfile {
            profile: "stationary".into(),
        },
        CoreCommand::SetPowerDeviceSettings {
            settings_json: "{}".into(),
        },
        CoreCommand::SetKeyboardBacklightStates {
            states_json: "{}".into(),
        },
        CoreCommand::SetLightbarSettings {
            settings_json: "{}".into(),
        },
        CoreCommand::SetWaterCoolerFanSpeed { percent: 50 },
        CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 2 },
        CoreCommand::SetWaterCoolerAutoControl { enabled: true },
        CoreCommand::EnableWaterCooler { enabled: true },
        CoreCommand::SetSensorDataCollectionStatus { enabled: true },
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(5_000),
            payload: json!({"profile_id": "quiet"}),
        },
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: None,
            payload: json!({"cpu": []}),
        },
        CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({}),
        },
        CoreCommand::AcquireLease {
            resource: LeaseResource::Custom("vendor.boost".into()),
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(2_000),
            payload: json!({"level": 1}),
        },
        CoreCommand::ReleaseLease { lease_id: 77 },
        CoreCommand::RegisterPowerRequest {
            app_id: "org.example.app".into(),
            mode: "performance".into(),
            ttl_ms: Some(10_000),
        },
        CoreCommand::UnregisterPowerRequest {
            app_id: "org.example.app".into(),
        },
        CoreCommand::ManagePluginReserved {
            plugin_id: "ext".into(),
        },
    ];
    for cmd in commands {
        let payload = ActionPayload::Core(cmd);
        let req = ActionRequest {
            id: payload.action_id(),
            schema_version: version,
            idempotency_key: Some("k-roundtrip".into()),
            expected_revision: Some(3),
            deadline_ms: Some(5_000),
            payload: payload.clone(),
            lease: None,
        };
        let sp = serde_json::to_string(&payload).expect("serialize ActionPayload");
        let dp: ActionPayload = serde_json::from_str(&sp).expect("deserialize ActionPayload");
        assert_eq!(dp, payload);
        let sr = serde_json::to_string(&req).expect("serialize ActionRequest");
        let dr: ActionRequest = serde_json::from_str(&sr).expect("deserialize ActionRequest");
        assert_eq!(dr, req);
    }

    // 6b. ActionEnvelope, LeaseRequest, InputEdge::{Tap,Press,Release}, and #[serde(other)] fallbacks
    let envelope = ucc_contracts::ActionEnvelope {
        correlation_id: 909,
        request: ActionRequest {
            id: ActionId::new("core.profile.clear_temp"),
            schema_version: version,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::ClearTempProfile),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".into(),
            uid: 1000,
        },
        auth: ucc_contracts::AuthContext {
            principal: ucc_contracts::CallerPrincipal::unix_uid(1000, Some(":1.99".into())),
            granted: PrivilegeLevel::Control,
            trust_zone: ucc_contracts::TrustZone::Zone3UserSession,
        },
        session: Some(SessionIdentity {
            connection_id: ":1.99".into(),
            generation: 2,
            principal: "uid:1000".into(),
        }),
    };
    let env_json = serde_json::to_string(&envelope).expect("serialize ActionEnvelope");
    let env_dec: ucc_contracts::ActionEnvelope =
        serde_json::from_str(&env_json).expect("deserialize ActionEnvelope");
    assert_eq!(env_dec, envelope);

    let lease_req = ucc_contracts::LeaseRequest {
        resource: LeaseResource::Custom("vendor.custom".into()),
        scope: LeaseScope::SessionBound,
        priority: LeasePriority::User,
        principal: ucc_contracts::CallerPrincipal::unix_uid(1000, Some(":1.99".into())),
        session: Some(SessionIdentity {
            connection_id: ":1.99".into(),
            generation: 2,
            principal: "uid:1000".into(),
        }),
        ttl_ms: Some(30_000),
        revoke_on_power_state_change: true,
        is_active_console: true,
        payload: json!({"mode": "boost"}),
    };
    let lr_json = serde_json::to_string(&lease_req).expect("serialize LeaseRequest");
    let lr_dec: ucc_contracts::LeaseRequest =
        serde_json::from_str(&lr_json).expect("deserialize LeaseRequest");
    assert_eq!(lr_dec, lease_req);

    for edge in [InputEdge::Tap, InputEdge::Press, InputEdge::Release] {
        let es = serde_json::to_string(&edge).expect("serialize InputEdge");
        let ed: InputEdge = serde_json::from_str(&es).expect("deserialize InputEdge");
        assert_eq!(ed, edge);
    }

    assert_eq!(
        serde_json::from_str::<ActionErrorCode>(r#""future_v2_code""#).unwrap(),
        ActionErrorCode::Unknown
    );
    assert_eq!(
        serde_json::from_str::<CapabilityDomain>(r#""future_domain""#).unwrap(),
        CapabilityDomain::Unknown
    );

    // 7. All SystemEvent variants
    let events = vec![
        SystemEvent::ProfileApplied {
            profile_id: "default".into(),
            keyboard_profile_id: "kb1".into(),
            fan_profile_id: "fan1".into(),
            generation: 12,
        },
        SystemEvent::ModeReapplyPendingChanged { pending: true },
        SystemEvent::PowerSourceChanged { state: "ac".into() },
        SystemEvent::PowerPolicyChanged { json: "{}".into() },
        SystemEvent::PowerDeviceStatusChanged { json: "{}".into() },
        SystemEvent::LightbarSettingsChanged { json: "{}".into() },
        SystemEvent::WaterCoolerStatusChanged {
            status: "connected".into(),
        },
        SystemEvent::LidStateChanged { closed: false },
        SystemEvent::CapabilitySnapshotUpdated { generation: 4 },
        SystemEvent::ResyncRequired {
            dropped: 2,
            snapshot_seq: 19,
        },
        SystemEvent::TelemetryStreamTick {
            published_revision: 9,
            measured_at_awake_ns: 123_456,
        },
        SystemEvent::HardwareKey {
            seq: 5,
            device_incarnation: 1,
            edge: InputEdge::Tap,
            code: 0x3A,
            source: "wmi".into(),
            received_at_awake_ns: 200_000,
        },
        SystemEvent::SafetyLatchChanged {
            thermal_safety: "emergency".into(),
            lifecycle: LifecycleState::Running,
            ownership: OwnershipState::Claimed(4),
            arbiter_epoch: 4,
        },
    ];
    for ev in events {
        let s = serde_json::to_string(&ev).expect("serialize SystemEvent");
        let dec: SystemEvent = serde_json::from_str(&s).expect("deserialize SystemEvent");
        assert_eq!(dec, ev);
    }
}
