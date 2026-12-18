// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform- and transport-independent M16 wire contracts (`ADR-12`, M16 §2.4).
//!
//! Contains versioned `ActionPayload`, `CoreCommand`, `CapabilitySnapshot`, `LeaseRequest`,
//! `LeaseHandle`, `SessionIdentity`, `PrivilegeLevel`, `required_privilege`, the 4 additive
//! M16 D-Bus DTOs, and re-exports the canonical 11-state `WriteState` / `TxOutcome` from
//! `ucc-core::execution`.

#![forbid(unsafe_code)]

pub mod action;
pub mod capability;
pub mod dto;
pub mod lease;
pub mod privilege;
pub mod version;

pub use action::{
    check_json_depth, fan_profile_requires_manage_hardware,
    fan_profile_value_requires_manage_hardware, is_valid_pump_voltage_code,
    profile_requires_manage_hardware, profile_value_requires_manage_hardware,
    validate_and_classify_power_device_settings_json, validate_fan_profile_pump_safety,
    validate_profile_pump_safety, validate_pump_voltage_code, ActionEnvelope, ActionError,
    ActionErrorCode, ActionId, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    CoreCommand, FORBIDDEN_PUMP_VOLTAGE_CODE, MAX_ACTION_DEADLINE_MS, MAX_ACTION_JSON_DEPTH,
    MAX_ACTION_REQUEST_BYTES, MAX_BATCH_STATE_MAP_ENTRIES, MAX_IDEMPOTENCY_KEY_LEN,
    MAX_IDENTIFIER_LEN, MAX_SAFE_PUMP_TABLE_SPEED,
};
pub use capability::{
    CapabilityAvailability, CapabilityConstraints, CapabilityDescriptor, CapabilityDomain,
    CapabilityId, CapabilitySnapshot,
};
pub use dto::{
    DiagnosticsFreshnessDto, ExecuteActionResponseDto, GetActiveLeasesResponseDto,
    GetCapabilitiesResponseDto, GetDiagnosticsResponseDto, InputEdge, SystemEvent,
};
pub use lease::{
    LeaseHandle, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, LeaseSpec,
    SessionIdentity, MAX_LEASE_TTL_MS,
};
pub use privilege::{AuthContext, CallerPrincipal, PrivilegeLevel, TrustZone};
pub use version::{ContractVersion, CONTRACT_VERSION};

// Canonical single-source-of-truth re-exports from `ucc-core`.
pub use ucc_core::execution::{
    compute_tx_outcome, AuthToken, CancelOutcome, CasOutcome, CommandPort, DispatchReject,
    EffectCommand, HealthState, JournalEntry, LifecycleState, OffloadLane, OpId, OpReceipt,
    OwnershipState, ResourceKey, ResourceValue, ThermalState, TxOutcome, WriteOrigin, WriteState,
};
pub use ucc_core::VALID_MODE_BUTTON_ACTIONS;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn write_state_has_all_11_states_and_strict_transitions() {
        assert_eq!(WriteState::ALL.len(), 11);
        assert!(WriteState::NotStarted.can_transition_to(WriteState::Dispatched));
        assert!(!WriteState::OutcomeUnknown.allows_rolled_back_outcome());
        assert!(!WriteState::CompensationConflict.allows_rolled_back_outcome());
    }

    #[test]
    fn required_privilege_matches_all_eight_privileged_profile_checks() {
        let benign = r#"{"name":"Quiet","fan":{"useControl":true}}"#;
        assert_eq!(
            ActionPayload::Core(CoreCommand::ApplyProfile {
                profile_json: benign.to_string(),
            })
            .required_privilege(),
            PrivilegeLevel::Control
        );

        let privileged_cases = [
            r#"{"odmPowerLimits":{"tdpValues":[45,60,80]}}"#,
            r#"{"fan":{"useControl":false}}"#,
            r#"{"chargingProfile":"stationary"}"#,
            r#"{"charging":{"endThreshold":80}}"#,
            r#"{"nvidiaPowerCTRLProfile":{"cTGPOffset":15}}"#,
            r#"{"fan":{"manualPumpVoltage":2}}"#,
            r#"{"nvidiaDynamicBoostW":15}"#,
            r#"{"cpu":{"maxTempC":90}}"#,
            r#"not-valid-json"#,
        ];

        for json_str in privileged_cases {
            let payload = ActionPayload::Core(CoreCommand::ApplyProfile {
                profile_json: json_str.to_string(),
            });
            assert_eq!(
                payload.required_privilege(),
                PrivilegeLevel::ManageHardware,
                "expected ManageHardware for {json_str}"
            );
        }
    }

    #[test]
    fn pre_auth_rejects_mismatched_id_bad_schema_and_manage_plugins() {
        let bad_id = ActionRequest {
            id: ActionId::new("core.profile.clear_temp"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: Some(1_000),
            payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "default".to_string(),
            }),
            lease: None,
        };
        assert_eq!(
            bad_id.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::ValidationError
        );

        let future_minor = ActionRequest {
            id: ActionId::new("core.profile.clear_temp"),
            schema_version: ContractVersion::new(1, 9, 0),
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::ClearTempProfile),
            lease: None,
        };
        assert_eq!(
            future_minor.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::UnsupportedSchemaVersion
        );

        let plugin_req = ActionRequest {
            id: ActionId::new("plugin.manage"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::ManagePluginReserved {
                plugin_id: "ext".to_string(),
            }),
            lease: None,
        };
        assert_eq!(
            plugin_req.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::UnsupportedInVersion
        );
    }

    #[test]
    fn response_dtos_roundtrip_and_allow_unknown_forward_fields() {
        let diag = GetDiagnosticsResponseDto {
            contract_version: CONTRACT_VERSION,
            lifecycle: LifecycleState::Running,
            ownership: OwnershipState::Claimed(1),
            thermal_safety: "normal".to_string(),
            transition_status: "converged".to_string(),
            arbiter_epoch: 3,
            published_revision: 5,
            domain_health: std::collections::BTreeMap::new(),
            active_lease_count: 1,
            freshness: DiagnosticsFreshnessDto::default(),
            mode_reapply_pending: false,
            durability_unknown: false,
        };
        let mut val = serde_json::to_value(&diag).expect("serialize diag");
        val.as_object_mut()
            .expect("object")
            .insert("future_v1_2_field".to_string(), json!("ignored"));
        let decoded: GetDiagnosticsResponseDto =
            serde_json::from_value(val).expect("forward-compatible deserialize");
        assert_eq!(decoded, diag);
    }

    #[test]
    fn pump_voltage_v12_is_forbidden() {
        assert!(validate_pump_voltage_code(FORBIDDEN_PUMP_VOLTAGE_CODE).is_err());
        for valid in [0, 2, 3, 4] {
            assert!(validate_pump_voltage_code(valid).is_ok());
        }
        assert!(validate_pump_voltage_code(5).is_err());
    }

    #[test]
    fn contracts_hardening_v12_aliases_depth_deny_unknown_and_custom_constraints() {
        // P0-1: fan profile aliases & nested objects require ManageHardware
        assert!(fan_profile_requires_manage_hardware(
            r#"{"pump":[{"temp":40,"speed":3}]}"#
        ));
        assert!(fan_profile_requires_manage_hardware(
            r#"{"custom":{"tableWaterCoolerFan":[{"temp":40,"speed":0}]}}"#
        ));
        // P2-1: charging -1 sentinel & float speed 50.0 do NOT falsely escalate
        assert!(!profile_requires_manage_hardware(
            r#"{"chargeStartThreshold":-1,"fan":{"tableWaterCoolerFan":[{"temp":50,"speed":50.0}]}}"#
        ));

        // P0-2: V12 forbidden in profile_json & fan_profiles_json
        let bad_profile = ActionRequest {
            id: ActionId::new("core.profile.apply"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::ApplyProfile {
                profile_json: r#"{"fan":{"tablePump":[{"temp":50,"speed":4}]}}"#.to_string(),
            }),
            lease: None,
        };
        assert_eq!(
            bad_profile.validate_pre_auth().unwrap_err().code,
            ActionErrorCode::SafetyRejected
        );

        // P0-3: AcquireLease TempFanCurves with pump table requires ManageHardware
        let lease_cmd = ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
            payload: serde_json::json!({"pump":[{"temp":40,"speed":3}]}),
        });
        assert_eq!(
            lease_cmd.required_privilege(),
            PrivilegeLevel::ManageHardware
        );

        // P1-1: deny_unknown_fields on CoreCommand / ActionPayload
        let unknown_field = r#"{
            "id":"core.profile.set_active",
            "schema_version":{"major":1,"minor":1,"patch":0},
            "payload":{"kind":"core","command":"set_active_profile","profile_id":"quiet","evil":1}
        }"#;
        assert!(ActionRequest::parse_pre_auth(unknown_field).is_err());

        // P1-2: depth > 16 rejected pre-auth
        let deep = format!("{}{}", "[".repeat(20), "]".repeat(20));
        assert!(check_json_depth(&deep, MAX_ACTION_JSON_DEPTH).is_err());

        // P0-Capability: Custom constraints with array & object containing "type" roundtrips
        let c_arr = CapabilityConstraints::Custom {
            value: serde_json::json!(["balanced", "turbo"]),
        };
        let c_obj = CapabilityConstraints::Custom {
            value: serde_json::json!({"type": "curve", "points": 8}),
        };
        let j1 = serde_json::to_string(&c_arr).unwrap();
        let j2 = serde_json::to_string(&c_obj).unwrap();
        assert_eq!(
            serde_json::from_str::<CapabilityConstraints>(&j1).unwrap(),
            c_arr
        );
        assert_eq!(
            serde_json::from_str::<CapabilityConstraints>(&j2).unwrap(),
            c_obj
        );

        // P0-LeasePriority & redaction (including Windows Named Pipe SY/BA principals)
        assert_eq!(LeasePriority::Plugin.weight(), 20);
        assert_eq!(LeasePriority::HardwareKey.weight(), 80);
        assert_eq!(LeasePriority::Safety.weight(), 255);
        let owner = CallerPrincipal::unix_uid(1000, Some(":1.10".into()));
        let other = CallerPrincipal::unix_uid(1001, Some(":1.11".into()));
        let win_admin = CallerPrincipal {
            quota_key: "BA:sid:S-1-5-21-3623811015-3361044348-30300820-1001".into(),
            uid: None,
            pid: Some(42),
            transport_id: Some(
                "BA:sid:S-1-5-21-3623811015-3361044348-30300820-1001:pid:42:conn:1".into(),
            ),
        };
        let win_admin_bare = CallerPrincipal {
            quota_key: "BA".into(),
            uid: None,
            pid: Some(43),
            transport_id: None,
        };
        let win_system_bare = CallerPrincipal {
            quota_key: "SY".into(),
            uid: None,
            pid: Some(4),
            transport_id: None,
        };
        let win_user = CallerPrincipal {
            quota_key: "IU:sid:S-1-5-21-3623811015-3361044348-30300820-1001".into(),
            uid: None,
            pid: Some(44),
            transport_id: None,
        };
        assert!(win_admin.is_privileged_admin());
        assert!(win_admin_bare.is_privileged_admin());
        assert!(win_system_bare.is_privileged_admin());
        assert!(!win_user.is_privileged_admin());
        let handle = LeaseHandle {
            lease_id: 7,
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: owner.quota_key.clone(),
            session: Some(SessionIdentity::new(":1.10", 1, owner.quota_key.clone())),
            acquired_seq: 1,
            acquired_at_awake_ns: 0,
            expires_at_awake_ns: Some(9_999),
            revoke_on_power_state_change: true,
            is_active_console: false,
            payload: serde_json::json!({"profile_id": "custom"}),
        };
        let owner_view = handle.redacted_for(&owner);
        assert_eq!(owner_view.payload["profile_id"], "custom");
        assert_eq!(owner_view.principal, owner.quota_key);
        assert_eq!(
            owner_view
                .session
                .as_ref()
                .map(|s| s.connection_id.as_str()),
            Some(":1.10")
        );
        let admin_view = handle.redacted_for(&win_admin);
        assert_eq!(admin_view.payload["profile_id"], "custom");
        assert_eq!(admin_view.principal, owner.quota_key);
        assert_eq!(
            admin_view.session.as_ref().map(|s| s.principal.as_str()),
            Some(owner.quota_key.as_str())
        );
        let other_view = handle.redacted_for(&other);
        assert!(other_view.payload.is_null());
        assert_eq!(other_view.principal, "<redacted>");
        assert_eq!(
            other_view
                .session
                .as_ref()
                .map(|s| s.connection_id.as_str()),
            Some("<redacted>")
        );
        assert_eq!(
            other_view.session.as_ref().map(|s| s.principal.as_str()),
            Some("<redacted>")
        );
        let mut in_place = handle.clone();
        in_place.redact_in_place(&other);
        assert_eq!(in_place, other_view);
    }

    #[test]
    fn wave_c_round1_contract_hardening_regressions() {
        // fan.autoControlWC: false requires ManageHardware
        assert!(profile_requires_manage_hardware(
            r#"{"fan":{"autoControlWC":false}}"#
        ));
        assert!(!profile_requires_manage_hardware(
            r#"{"fan":{"autoControlWC":true}}"#
        ));

        // Dual waterCoolerFan + tableWaterCoolerFan both checked independently + 0.4 rounding
        assert!(fan_profile_requires_manage_hardware(
            r#"{"tableWaterCoolerFan":null,"waterCoolerFan":[{"temp":40,"speed":0}]}"#
        ));
        assert!(fan_profile_requires_manage_hardware(
            r#"{"tableWaterCoolerFan":[{"temp":40,"speed":50}],"waterCoolerFan":[{"temp":40,"speed":0.4}]}"#
        ));
        // Scalar arrays nested inside benign metadata fields at depth > 0 are allowed
        assert!(!fan_profile_requires_manage_hardware(
            r#"{"tags":["silent","night"],"tableWaterCoolerFan":[{"temp":40,"speed":40}]}"#
        ));
        // Top-level scalar array (depth == 0) still fails closed
        assert!(fan_profile_requires_manage_hardware(r#"[1, 2, 3]"#));

        // Identifier validation on SetTempProfile / SetManualPowerMode / SetStateMap / SetBatchStateMap
        let bad_temp = ActionRequest {
            id: ActionId::new("core.profile.set_temp"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: String::new(),
            }),
            lease: None,
        };
        assert!(bad_temp.validate_pre_auth().is_err());

        let bad_batch = ActionRequest {
            id: ActionId::new("core.profile.set_batch_state_map"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetBatchStateMap {
                entries: vec![(String::new(), "balanced".to_string())],
            }),
            lease: None,
        };
        let batch_err = bad_batch.validate_pre_auth().unwrap_err();
        assert!(batch_err.message.contains("SetBatchStateMap"));

        // Key-precedence bypass regression: empty tableWaterCoolerFan + non-zero waterCoolerFan + zero tableCPU
        assert!(fan_profile_requires_manage_hardware(
            r#"{"tableWaterCoolerFan":[],"waterCoolerFan":[{"temp":40,"speed":50}],"tableCPU":[{"temp":40,"speed":0}]}"#
        ));
    }

    #[test]
    fn wave1_r3_profile_cpu_object_and_fan_curve_recursion() {
        // Normal UccProfile with root "cpu": {"maxTempC": null} classifies as Control (not ManageHardware)
        assert!(!profile_requires_manage_hardware(
            r#"{"cpu":{"maxTempC":null}}"#
        ));
        assert!(!profile_requires_manage_hardware(
            r#"{"name":"balanced","cpu":{"maxTempC":null},"fan":{"useControl":true}}"#
        ));

        // Top-level privileged keys still escalate to ManageHardware
        assert!(profile_requires_manage_hardware(
            r#"{"cpu":{"maxTempC":null},"manualPumpVoltage":1}"#
        ));
        assert!(profile_requires_manage_hardware(
            r#"{"cpu":{"maxTempC":null},"tablePump":[{"temp":40,"speed":50}]}"#
        ));
        assert!(profile_requires_manage_hardware(
            r#"{"cpu":{"maxTempC":null},"useControl":false}"#
        ));

        // Nested privileged keys inside fan-curve arrays escalate to ManageHardware
        assert!(fan_profile_requires_manage_hardware(
            r#"{"tableCPU":[{"temp":50,"speed":20,"useControl":false}]}"#
        ));
        assert!(fan_profile_requires_manage_hardware(
            r#"{"tableGPU":[{"temp":50,"speed":20,"manualPumpVoltage":1}]}"#
        ));
        assert!(fan_profile_requires_manage_hardware(
            r#"{"tableWaterCoolerFan":[{"temp":50,"speed":20,"autoControlWC":false}]}"#
        ));
        assert!(fan_profile_requires_manage_hardware(
            r#"{"cpu":[{"temp":50,"speed":20,"useControl":false}]}"#
        ));
    }

    #[test]
    fn pre_auth_and_privilege_boundaries_and_safety_checks() {
        let mk = |payload: ActionPayload,
                  idem: Option<&str>,
                  deadline: Option<u64>,
                  lease: Option<LeaseSpec>| {
            serde_json::to_string(&ActionRequest {
                id: payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: idem.map(str::to_owned),
                expected_revision: None,
                deadline_ms: deadline,
                payload,
                lease,
            })
            .unwrap()
        };

        // 1. Control path via parse_pre_auth_and_privilege
        let control_json = mk(
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "balanced".into(),
            }),
            Some("idem-key-1"),
            Some(5000),
            None,
        );
        let (req, priv_level) = ActionRequest::parse_pre_auth_and_privilege(&control_json)
            .expect("valid control request");
        assert_eq!(priv_level, PrivilegeLevel::Control);
        assert_eq!(
            req.validate_pre_auth_and_privilege().unwrap(),
            PrivilegeLevel::Control
        );

        // 2. ManageHardware escalation path
        let mh_json = mk(
            ActionPayload::Core(CoreCommand::ApplyProfile {
                profile_json: r#"{"id":"p","name":"P","fan":{"autoControlWC":false}}"#.into(),
            }),
            None,
            None,
            None,
        );
        let (_, mh_priv) =
            ActionRequest::parse_pre_auth_and_privilege(&mh_json).expect("valid ManageHardware");
        assert_eq!(mh_priv, PrivilegeLevel::ManageHardware);

        // 3. SafetyRejected for V12 in ApplyProfile and AcquireLease(TempProfile)
        let v12_apply = mk(
            ActionPayload::Core(CoreCommand::ApplyProfile {
                profile_json:
                    r#"{"id":"p","name":"P","fan":{"tablePump":[{"temp":50,"speed":4}]}}"#.into(),
            }),
            None,
            None,
            None,
        );
        assert_eq!(
            ActionRequest::parse_pre_auth_and_privilege(&v12_apply)
                .unwrap_err()
                .code,
            ActionErrorCode::SafetyRejected
        );

        let v12_lease = mk(
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: Some(10_000),
                payload: serde_json::json!({"profile_id": "p", "fan": {"manualPumpVoltage": "V12"}}),
            }),
            None,
            None,
            None,
        );
        assert_eq!(
            ActionRequest::parse_pre_auth_and_privilege(&v12_lease)
                .unwrap_err()
                .code,
            ActionErrorCode::SafetyRejected
        );

        // 4. Pre-auth boundaries: idempotency_key, deadline_ms, ttl_ms, MAX_ACTION_REQUEST_BYTES
        let bad_idem = mk(
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "p".into(),
            }),
            Some("has space"),
            None,
            None,
        );
        assert_eq!(
            ActionRequest::parse_pre_auth_and_privilege(&bad_idem)
                .unwrap_err()
                .code,
            ActionErrorCode::ValidationError
        );

        let bad_deadline = mk(
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "p".into(),
            }),
            None,
            Some(0),
            None,
        );
        assert_eq!(
            ActionRequest::parse_pre_auth_and_privilege(&bad_deadline)
                .unwrap_err()
                .code,
            ActionErrorCode::ValidationError
        );

        let bad_ttl = mk(
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "p".into(),
            }),
            None,
            None,
            Some(LeaseSpec {
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(0),
            }),
        );
        assert_eq!(
            ActionRequest::parse_pre_auth_and_privilege(&bad_ttl)
                .unwrap_err()
                .code,
            ActionErrorCode::ValidationError
        );

        let oversized = " ".repeat(MAX_ACTION_REQUEST_BYTES + 1);
        assert_eq!(
            ActionRequest::parse_pre_auth_and_privilege(&oversized)
                .unwrap_err()
                .code,
            ActionErrorCode::ValidationError
        );

        // 5. Command-specific boundaries
        for bad_cmd in [
            CoreCommand::SetChargeThresholds {
                start_percent: 80,
                end_percent: 80,
            },
            CoreCommand::SetNvidiaPowerOffset { offset_watts: 999 },
            CoreCommand::SetMuxBootMode { mode: 99 },
            CoreCommand::RegisterPowerRequest {
                app_id: "app1".into(),
                mode: "invalid".into(),
                ttl_ms: Some(1000),
            },
        ] {
            let body = mk(ActionPayload::Core(bad_cmd), None, None, None);
            assert_eq!(
                ActionRequest::parse_pre_auth_and_privilege(&body)
                    .unwrap_err()
                    .code,
                ActionErrorCode::ValidationError
            );
        }
    }
}
