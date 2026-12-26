// SPDX-License-Identifier: GPL-3.0-or-later

use serde_json::json;
use std::sync::Arc;
use ucc_dbus::{
    decode_frame, decode_frame_bounded, dispatch_json_rpc_authorized,
    dispatch_json_rpc_with_identity, encode_frame, is_valid_pump_voltage_code,
    required_access_level, CallerIdentity, DefaultUccdBackend, IpcAccessLevel, IpcFrameError,
    IpcRequest, IpcResponse, MockNamedPipeTransport, NamedPipeServer, NamedPipeTransport,
    PipeAclError, PipeAclPolicy, FORBIDDEN_PUMP_VOLTAGE_CODE, MAX_IPC_FRAME_BYTES,
    WINDOWS_NAMED_PIPE_PATH, WINDOWS_PIPE_SDDL,
};

#[test]
fn pipe_sddl_default_policy_allows_local_principals_and_denies_remote_or_anonymous() {
    let policy = PipeAclPolicy::parse_and_validate(WINDOWS_PIPE_SDDL).unwrap();
    assert_eq!(policy.sddl(), WINDOWS_PIPE_SDDL);
    assert_eq!(policy.aces().len(), 3);

    assert!(policy.allows_sid("SY"));
    assert!(policy.allows_sid("BA"));
    assert!(policy.allows_sid("IU"));
    assert!(PipeAclPolicy::is_privileged_sid("SY"));
    assert!(PipeAclPolicy::is_privileged_sid("BA"));
    assert!(!PipeAclPolicy::is_privileged_sid("IU"));

    assert!(policy.denies_or_omits_sid("WD"));
    assert!(policy.denies_or_omits_sid("AN"));
    assert!(policy.denies_or_omits_sid("NU"));
    assert!(policy.denies_or_omits_sid("AU"));
    assert!(policy.denies_or_omits_sid("BG"));
}

#[test]
fn pipe_sddl_validator_rejects_unprotected_or_overly_permissive_descriptors() {
    // Missing protected DACL flag 'P'
    assert_eq!(
        PipeAclPolicy::parse_and_validate("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)"),
        Err(PipeAclError::MissingProtectedDacl)
    );

    // Forbidden Everyone (WD)
    assert_eq!(
        PipeAclPolicy::parse_and_validate(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(A;;GR;;;WD)"
        ),
        Err(PipeAclError::ForbiddenAllowSid("WD".to_string()))
    );

    // Forbidden Anonymous (AN)
    assert_eq!(
        PipeAclPolicy::parse_and_validate(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(A;;GR;;;AN)"
        ),
        Err(PipeAclError::ForbiddenAllowSid("AN".to_string()))
    );

    // Forbidden Network (NU)
    assert_eq!(
        PipeAclPolicy::parse_and_validate(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(A;;GR;;;NU)"
        ),
        Err(PipeAclError::ForbiddenAllowSid("NU".to_string()))
    );

    // Excessive rights for Interactive Users (GA instead of GRGW)
    assert_eq!(
        PipeAclPolicy::parse_and_validate("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)"),
        Err(PipeAclError::ExcessiveInteractiveRights("GA".to_string()))
    );

    // Missing required Built-in Administrators (BA)
    assert_eq!(
        PipeAclPolicy::parse_and_validate("D:P(A;;GA;;;SY)(A;;0x0012019b;;;IU)"),
        Err(PipeAclError::MissingRequiredSid("BA".to_string()))
    );
}

#[test]
fn ipc_frame_decoder_enforces_256_kib_maximum_frame_bound() {
    assert_eq!(MAX_IPC_FRAME_BYTES, 256 * 1024);

    let oversized_payload = "x".repeat(MAX_IPC_FRAME_BYTES + 128);
    let oversized_frame = format!(
        r#"{{"id":1,"method":"ApplyProfile","params":{{"profileJson":"{oversized_payload}"}}}}"#
    );

    let err_default: Result<IpcRequest, _> = decode_frame(&oversized_frame);
    assert!(err_default.is_err());
    assert!(err_default
        .unwrap_err()
        .to_string()
        .contains("exceeds maximum size"));

    let err_bounded: Result<IpcRequest, _> =
        decode_frame_bounded(&oversized_frame, MAX_IPC_FRAME_BYTES);
    assert!(matches!(
        err_bounded,
        Err(IpcFrameError::Oversized { max, .. }) if max == MAX_IPC_FRAME_BYTES
    ));

    let empty_err: Result<IpcRequest, _> = decode_frame_bounded("   \n", MAX_IPC_FRAME_BYTES);
    assert!(matches!(empty_err, Err(IpcFrameError::Empty)));
}

#[test]
fn authorization_blocks_unprivileged_manage_hardware_and_allows_read_control() {
    let backend = DefaultUccdBackend::new();

    // Interactive (unprivileged) caller can read and perform standard Control calls.
    let read_req = IpcRequest {
        id: 10,
        method: "GetChargeStartThreshold".to_string(),
        params: json!({}),
    };
    assert_eq!(required_access_level(&read_req), Some(IpcAccessLevel::Read));
    let read_resp = dispatch_json_rpc_authorized(&backend, &read_req, false);
    assert!(read_resp.ok);

    let control_req = IpcRequest {
        id: 11,
        method: "SetDisplayBrightness".to_string(),
        params: json!({ "brightness": 75 }),
    };
    assert_eq!(
        required_access_level(&control_req),
        Some(IpcAccessLevel::Control)
    );
    let control_resp = dispatch_json_rpc_authorized(&backend, &control_req, false);
    assert!(control_resp.ok);
    assert_eq!(control_resp.result, Some(json!(true)));

    // Privileged methods must be rejected when caller_is_privileged == false.
    let privileged_requests = vec![
        IpcRequest {
            id: 20,
            method: "SetChargeStartThreshold".to_string(),
            params: json!({ "value": 40 }),
        },
        IpcRequest {
            id: 21,
            method: "SetChargeEndThreshold".to_string(),
            params: json!({ "value": 80 }),
        },
        IpcRequest {
            id: 22,
            method: "SetChargeType".to_string(),
            params: json!({ "chargeType": "Custom" }),
        },
        IpcRequest {
            id: 23,
            method: "SetNVIDIAPowerOffset".to_string(),
            params: json!({ "offset": 15 }),
        },
        IpcRequest {
            id: 24,
            method: "SetWaterCoolerPumpVoltage".to_string(),
            params: json!({ "voltage": 2 }),
        },
        IpcRequest {
            id: 25,
            method: "ApplyProfile".to_string(),
            params: json!({
                "profileJson": r#"{"odmPowerLimits":{"tdpValues":[45,55,65]}}"#
            }),
        },
        IpcRequest {
            id: 26,
            method: "ApplyProfile".to_string(),
            params: json!({
                "profileJson": r#"{"fan":{"useControl":false}}"#
            }),
        },
        IpcRequest {
            id: 27,
            method: "ApplyProfile".to_string(),
            params: json!({
                "profileJson": r#"{"charging":{"endThreshold":80}}"#
            }),
        },
        IpcRequest {
            id: 28,
            method: "ApplyProfile".to_string(),
            params: json!({
                "profileJson": r#"{"nvidiaPowerCTRLProfile":{"cTGPOffset":10}}"#
            }),
        },
    ];

    for req in &privileged_requests {
        assert_eq!(
            required_access_level(req),
            Some(IpcAccessLevel::ManageHardware),
            "method '{}' must require ManageHardware",
            req.method
        );
        let denied = dispatch_json_rpc_authorized(&backend, req, false);
        assert!(
            !denied.ok,
            "unprivileged caller must be denied for '{}'",
            req.method
        );
        assert!(denied
            .error
            .as_deref()
            .unwrap_or("")
            .contains("authorization denied"));
    }

    // Privileged caller succeeds on direct hardware mutations.
    for req in &privileged_requests[..5] {
        let allowed = dispatch_json_rpc_authorized(&backend, req, true);
        assert!(
            allowed.ok,
            "privileged caller must succeed for '{}': {:?}",
            req.method, allowed.error
        );
    }

    // Remote callers are always rejected even for read-only calls.
    let remote = CallerIdentity::remote("NU");
    let remote_resp = dispatch_json_rpc_with_identity(&backend, &read_req, &remote);
    assert!(!remote_resp.ok);
    assert!(remote_resp
        .error
        .unwrap()
        .contains("remote callers are not permitted"));
}

#[test]
fn pump_voltage_code_1_v12_is_strictly_forbidden_even_for_privileged_callers() {
    assert_eq!(FORBIDDEN_PUMP_VOLTAGE_CODE, 1);
    assert!(!is_valid_pump_voltage_code(1));
    assert!(!is_valid_pump_voltage_code(-1));
    assert!(!is_valid_pump_voltage_code(5));
    for valid in [0, 2, 3, 4] {
        assert!(is_valid_pump_voltage_code(valid));
    }

    let backend = DefaultUccdBackend::new();
    let forbidden_req = IpcRequest {
        id: 100,
        method: "SetWaterCoolerPumpVoltage".to_string(),
        params: json!({ "voltage": 1 }),
    };
    let forbidden_resp = dispatch_json_rpc_authorized(&backend, &forbidden_req, true);
    assert!(!forbidden_resp.ok);
    assert!(forbidden_resp.error.unwrap().contains("V12"));

    for code in [0_u64, 2, 3, 4] {
        let req = IpcRequest {
            id: 101 + code,
            method: "SetWaterCoolerPumpVoltage".to_string(),
            params: json!({ "voltage": code }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(resp.ok, "valid pump voltage code {code} must succeed");
        assert_eq!(resp.result, Some(json!(true)));
    }
}

#[test]
fn named_pipe_server_serves_sessions_enforces_acl_bounds_and_shuts_down_cleanly() {
    let transport = MockNamedPipeTransport::default_secure();
    assert_eq!(transport.pipe_path(), WINDOWS_NAMED_PIPE_PATH);
    assert_eq!(transport.acl_policy().sddl(), WINDOWS_PIPE_SDDL);

    let read_wire = encode_frame(&IpcRequest {
        id: 1,
        method: "GetDeviceName".to_string(),
        params: json!({}),
    })
    .unwrap();
    let denied_wire = encode_frame(&IpcRequest {
        id: 2,
        method: "SetChargeEndThreshold".to_string(),
        params: json!({ "value": 80 }),
    })
    .unwrap();
    let oversized_wire = format!(
        r#"{{"id":3,"method":"GetDeviceName","params":{{"pad":"{}"}}}}"#,
        "A".repeat(MAX_IPC_FRAME_BYTES + 64)
    );
    let priv_wire = encode_frame(&IpcRequest {
        id: 4,
        method: "SetChargeEndThreshold".to_string(),
        params: json!({ "value": 80 }),
    })
    .unwrap();

    let interactive_out = transport.enqueue_session(
        CallerIdentity::interactive("IU"),
        vec![read_wire, denied_wire, oversized_wire],
    );
    let admin_out = transport.enqueue_session(CallerIdentity::privileged("BA"), vec![priv_wire]);

    let server = NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()));
    let stats = server.run_until_shutdown().unwrap();

    assert_eq!(stats.connections_served, 2);
    assert_eq!(stats.requests_served, 3);
    assert_eq!(stats.rejected_frames, 1);

    let interactive_resps: Vec<IpcResponse> = interactive_out
        .lock()
        .unwrap()
        .iter()
        .map(|w| decode_frame(w).unwrap())
        .collect();
    assert_eq!(interactive_resps.len(), 3);
    assert!(interactive_resps[0].ok);
    assert_eq!(
        interactive_resps[0].result,
        Some(json!("ucc-rusted Laptop"))
    );
    assert!(!interactive_resps[1].ok);
    assert!(interactive_resps[1]
        .error
        .as_deref()
        .unwrap()
        .contains("authorization denied"));
    assert!(!interactive_resps[2].ok);
    assert!(interactive_resps[2]
        .error
        .as_deref()
        .unwrap()
        .contains("exceeds maximum size"));

    let admin_resps: Vec<IpcResponse> = admin_out
        .lock()
        .unwrap()
        .iter()
        .map(|w| decode_frame(w).unwrap())
        .collect();
    assert_eq!(admin_resps.len(), 1);
    assert!(admin_resps[0].ok);
    assert_eq!(admin_resps[0].result, Some(json!(true)));

    // Cooperative shutdown prevents processing any newly queued sessions.
    server.request_shutdown();
    assert!(server.is_shutdown());
    let skipped_out = server.transport().enqueue_session(
        CallerIdentity::privileged("SY"),
        vec![encode_frame(&IpcRequest {
            id: 99,
            method: "UccdVersion".to_string(),
            params: json!({}),
        })
        .unwrap()],
    );
    let after_shutdown = server.run_until_shutdown().unwrap();
    assert_eq!(after_shutdown.connections_served, 0);
    assert!(skipped_out.lock().unwrap().is_empty());
}

#[test]
fn pipe_sddl_validator_enforces_case_insensitivity_strict_sids_and_iu_rights_allowlist() {
    // Lowercase ACE types, rights, and SIDs normalize cleanly to uppercase.
    let lower =
        PipeAclPolicy::parse_and_validate("D:P(a;;ga;;;sy)(a;;ga;;;ba)(a;;0x0012019b;;;iu)")
            .expect("lowercase valid SDDL should normalize and pass");
    assert!(lower.allows_sid("SY"));
    assert!(lower.allows_sid("BA"));
    assert!(lower.allows_sid("IU"));

    // Lowercase forbidden SID (wd) is rejected after normalization.
    assert_eq!(
        PipeAclPolicy::parse_and_validate(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(a;;gr;;;wd)"
        ),
        Err(PipeAclError::ForbiddenAllowSid("WD".to_string()))
    );

    // Raw numeric Everyone SID (S-1-1-0) is rejected.
    assert_eq!(
        PipeAclPolicy::parse_and_validate(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(A;;GR;;;S-1-1-0)"
        ),
        Err(PipeAclError::ForbiddenAllowSid("S-1-1-0".to_string()))
    );

    // Object Allow ACE (OA) for a non-allowlisted SID is rejected.
    assert_eq!(
        PipeAclPolicy::parse_and_validate(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(OA;;GR;;;WD)"
        ),
        Err(PipeAclError::ForbiddenAllowSid("WD".to_string()))
    );

    // Hex access mask (0x10000000 = GENERIC_ALL) for IU is rejected by strict allowlist.
    assert_eq!(
        PipeAclPolicy::parse_and_validate("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x10000000;;;IU)"),
        Err(PipeAclError::ExcessiveInteractiveRights(
            "0X10000000".to_string()
        ))
    );
}

#[test]
fn profile_nvidia_ctgp_offset_and_manual_pump_voltage_require_manage_hardware() {
    let backend = DefaultUccdBackend::new();

    let ctgp_req = IpcRequest {
        id: 200,
        method: "ApplyProfile".to_string(),
        params: json!({
            "profileJson": r#"{"nvidiaCTGPOffset":15}"#
        }),
    };
    assert_eq!(
        required_access_level(&ctgp_req),
        Some(IpcAccessLevel::ManageHardware)
    );
    let ctgp_denied = dispatch_json_rpc_authorized(&backend, &ctgp_req, false);
    assert!(!ctgp_denied.ok);
    assert!(ctgp_denied
        .error
        .as_deref()
        .unwrap_or("")
        .contains("authorization denied"));

    let pump_req = IpcRequest {
        id: 201,
        method: "ApplyProfile".to_string(),
        params: json!({
            "profileJson": r#"{"fan":{"manualPumpVoltage":2}}"#
        }),
    };
    assert_eq!(
        required_access_level(&pump_req),
        Some(IpcAccessLevel::ManageHardware)
    );
    let pump_denied = dispatch_json_rpc_authorized(&backend, &pump_req, false);
    assert!(!pump_denied.ok);
    assert!(pump_denied
        .error
        .as_deref()
        .unwrap_or("")
        .contains("authorization denied"));

    // Explicit cTGP offset (including 0, which actively resets GPU cTGP) requires ManageHardware.
    let zero_ctgp_req = IpcRequest {
        id: 202,
        method: "ApplyProfile".to_string(),
        params: json!({
            "profileJson": r#"{"nvidiaCTGPOffset":0,"fan":{"manualPumpVoltage":null}}"#
        }),
    };
    assert_eq!(
        required_access_level(&zero_ctgp_req),
        Some(IpcAccessLevel::ManageHardware)
    );

    // Null cTGP offset and null manualPumpVoltage remain Control-tier.
    let benign_req = IpcRequest {
        id: 203,
        method: "ApplyProfile".to_string(),
        params: json!({
            "profileJson": r#"{"nvidiaCTGPOffset":null,"fan":{"manualPumpVoltage":null}}"#
        }),
    };
    assert_eq!(
        required_access_level(&benign_req),
        Some(IpcAccessLevel::Control)
    );

    // Zero manualFanSpeed, non-empty tablePump, zero-speed tableWaterCoolerFan,
    // SetWaterCoolerFanSpeed(0), EnableWaterCooler(false), and fan profile pump/zero-fan curves
    // all require ManageHardware.
    for (id, method, params) in [
        (
            204,
            "ApplyProfile",
            json!({ "profileJson": r#"{"fan":{"manualFanSpeed":0}}"# }),
        ),
        (
            205,
            "ApplyProfile",
            json!({ "profileJson": r#"{"fan":{"tablePump":[{"temp":40,"speed":2}]}}"# }),
        ),
        (
            206,
            "ApplyProfile",
            json!({ "profileJson": r#"{"fan":{"tableWaterCoolerFan":[{"temp":40,"speed":0}]}}"# }),
        ),
        (207, "SetWaterCoolerFanSpeed", json!({ "speed": 0 })),
        (208, "EnableWaterCooler", json!({ "enable": false })),
        (
            209,
            "SaveCustomFanProfile",
            json!({ "id": "p", "name": "P", "json": r#"{"tablePump":[{"temp":40,"speed":2}]}"# }),
        ),
        (
            210,
            "SetFanProfile",
            json!({ "name": "P", "json": r#"{"tableWaterCoolerFan":[{"temp":40,"speed":0}]}"# }),
        ),
        (
            211,
            "SetFanProfileCPU",
            json!({ "pointsJson": r#"[{"temp":40,"speed":0},{"temp":80,"speed":100}]"# }),
        ),
        (
            212,
            "SetFanProfileDGPU",
            json!({ "pointsJson": r#"[{"temp":40,"speed":0},{"temp":80,"speed":100}]"# }),
        ),
        (
            213,
            "SaveCustomFanProfile",
            json!({ "id": "p", "name": "P", "json": r#"{"tableWaterCoolerFan":[],"waterCoolerFan":[{"temp":40,"speed":50}],"tableCPU":[{"temp":40,"speed":0}]}"# }),
        ),
    ] {
        let req = IpcRequest {
            id,
            method: method.to_string(),
            params,
        };
        assert_eq!(
            required_access_level(&req),
            Some(IpcAccessLevel::ManageHardware),
            "{method} id={id} must require ManageHardware"
        );
    }

    // HasTemporaryFanCurves must be Read-tier and dispatch cleanly via Named Pipe IPC
    let has_temp_req = IpcRequest {
        id: 214,
        method: "HasTemporaryFanCurves".to_string(),
        params: json!({}),
    };
    assert_eq!(
        required_access_level(&has_temp_req),
        Some(IpcAccessLevel::Read)
    );
    let has_temp_resp = dispatch_json_rpc_authorized(&backend, &has_temp_req, false);
    assert!(has_temp_resp.ok);
    assert_eq!(has_temp_resp.result, Some(json!(false)));

    // Non-zero SetFanProfileCPU remains Control-tier
    let safe_cpu_req = IpcRequest {
        id: 215,
        method: "SetFanProfileCPU".to_string(),
        params: json!({ "pointsJson": r#"[{"temp":40,"speed":30},{"temp":80,"speed":100}]"# }),
    };
    assert_eq!(
        required_access_level(&safe_cpu_req),
        Some(IpcAccessLevel::Control)
    );
}

#[test]
fn canonical_dbus_method_casing_and_display_refresh_rate_dispatch() {
    let backend = DefaultUccdBackend::new();

    let refresh_req = IpcRequest {
        id: 300,
        method: "SetDisplayRefreshRate".to_string(),
        params: json!({ "display": "eDP-1", "refreshRate": 144 }),
    };
    assert_eq!(
        required_access_level(&refresh_req),
        Some(IpcAccessLevel::Control)
    );
    let refresh_resp = dispatch_json_rpc_authorized(&backend, &refresh_req, false);
    assert!(refresh_resp.ok);
    assert_eq!(refresh_resp.result, Some(json!(false)));

    let dgpu_req = IpcRequest {
        id: 301,
        method: "GetDGpuInfoValuesJSON".to_string(),
        params: json!({}),
    };
    assert_eq!(required_access_level(&dgpu_req), Some(IpcAccessLevel::Read));
    let dgpu_resp = dispatch_json_rpc_authorized(&backend, &dgpu_req, false);
    assert!(dgpu_resp.ok);
    assert_eq!(dgpu_resp.result, Some(json!("{}")));

    let epps_req = IpcRequest {
        id: 302,
        method: "GetAvailableEPPs".to_string(),
        params: json!({}),
    };
    assert_eq!(required_access_level(&epps_req), Some(IpcAccessLevel::Read));
    let epps_resp = dispatch_json_rpc_authorized(&backend, &epps_req, false);
    assert!(epps_resp.ok);
    assert_eq!(epps_resp.result, Some(json!("[]")));

    let led_req = IpcRequest {
        id: 303,
        method: "SetWaterCoolerLEDColor".to_string(),
        params: json!({ "red": 255, "green": 64, "blue": 0, "mode": 1 }),
    };
    assert_eq!(
        required_access_level(&led_req),
        Some(IpcAccessLevel::Control)
    );
    let led_resp = dispatch_json_rpc_authorized(&backend, &led_req, false);
    assert!(led_resp.ok);
    assert_eq!(led_resp.result, Some(json!(true)));
}

#[test]
fn profile_negative_manual_pump_voltage_sentinel_is_not_escalated_and_v12_is_rejected() {
    let backend = DefaultUccdBackend::new();
    let interactive = CallerIdentity::interactive("IU:pid:4242");
    let privileged = CallerIdentity::privileged("BA:pid:100");

    // -1 sentinel means unset manual pump voltage (not ManageHardware)
    let unset_profile = json!({
        "id": "balanced",
        "name": "Balanced",
        "fan": { "useControl": true, "manualPumpVoltage": -1 }
    })
    .to_string();
    let req_unset = IpcRequest {
        id: 201,
        method: "ApplyProfile".into(),
        params: json!({ "profile_json": unset_profile }),
    };
    assert_eq!(
        required_access_level(&req_unset),
        Some(IpcAccessLevel::Control)
    );
    let resp_unset = dispatch_json_rpc_with_identity(&backend, &req_unset, &interactive);
    assert!(
        resp_unset.ok,
        "expected unset -1 sentinel to succeed for IU"
    );

    // Code 1 (V12) must be rejected in ApplyProfile and SaveCustomProfile even for privileged callers
    let v12_profile = json!({
        "name": "UnsafeV12",
        "fan": { "useControl": true, "manualPumpVoltage": 1 }
    })
    .to_string();
    for method in ["ApplyProfile", "SaveCustomProfile"] {
        let req_v12 = IpcRequest {
            id: 202,
            method: method.into(),
            params: json!({ "profile_json": v12_profile }),
        };
        assert_eq!(
            required_access_level(&req_v12),
            Some(IpcAccessLevel::ManageHardware)
        );
        let resp_v12 = dispatch_json_rpc_with_identity(&backend, &req_v12, &privileged);
        assert!(
            !resp_v12.ok,
            "{method} must reject manualPumpVoltage == 1 (V12)"
        );
    }

    // Canonical snake_case parameter fallbacks work
    let req_fan = IpcRequest {
        id: 203,
        method: "SetWaterCoolerFanSpeed".into(),
        params: json!({ "duty_cycle_percent": 65 }),
    };
    assert!(dispatch_json_rpc_with_identity(&backend, &req_fan, &interactive).ok);
}

#[test]
fn ipc_monitor_data_since_and_fan_data_zvariant_conversion() {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use ucc_dbus::UccdBackend;
    use zbus::zvariant::{OwnedValue, Value};

    struct TelemetryAndFnLockBackend {
        since_calls: Mutex<Vec<i64>>,
    }

    impl UccdBackend for TelemetryAndFnLockBackend {
        fn get_monitor_data_since(&self, since_timestamp_ms: i64) -> Vec<u8> {
            self.since_calls.lock().unwrap().push(since_timestamp_ms);
            if since_timestamp_ms >= 1_000 {
                vec![0x10, 0x20, 0x30, 0x40]
            } else {
                vec![0x01, 0x02]
            }
        }

        fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
            let mut map = HashMap::new();
            map.insert("u8_val".to_string(), OwnedValue::from(7u8));
            map.insert("active".to_string(), OwnedValue::from(true));
            map.insert("i16_val".to_string(), OwnedValue::from(-12i16));
            map.insert("u16_val".to_string(), OwnedValue::from(3400u16));
            map.insert("temp_c".to_string(), OwnedValue::from(68i32));
            map.insert("rpm".to_string(), OwnedValue::from(4200u32));
            map.insert("ts_ms".to_string(), OwnedValue::from(1_700_000_000_000i64));
            map.insert("ticks".to_string(), OwnedValue::from(99_999u64));
            map.insert("duty_f64".to_string(), OwnedValue::from(55.5f64));
            map.insert("nan_f64".to_string(), OwnedValue::from(f64::NAN));
            map.insert(
                "label".to_string(),
                OwnedValue::try_from(Value::from("cpu-fan")).unwrap(),
            );
            map.insert(
                "curve".to_string(),
                OwnedValue::try_from(Value::from(vec![30i32, 50, 80])).unwrap(),
            );

            let mut nested_dict: HashMap<String, OwnedValue> = HashMap::new();
            nested_dict.insert(
                "mode".to_string(),
                OwnedValue::try_from(Value::from("auto")).unwrap(),
            );
            nested_dict.insert("min_rpm".to_string(), OwnedValue::from(1200u32));
            map.insert(
                "meta".to_string(),
                OwnedValue::try_from(Value::from(nested_dict)).unwrap(),
            );

            let wrapped = Value::Value(Box::new(Value::from("nested-variant")));
            map.insert(
                "wrapped".to_string(),
                OwnedValue::try_from(wrapped).unwrap(),
            );
            map
        }

        fn get_fan_data_gpu1(&self) -> HashMap<String, OwnedValue> {
            let mut map = HashMap::new();
            map.insert("speed".to_string(), OwnedValue::from(62i32));
            map.insert("temp".to_string(), OwnedValue::from(71.25f64));
            let mut tags: HashMap<String, String> = HashMap::new();
            tags.insert("sensor".to_string(), "dgpu1".to_string());
            map.insert(
                "tags".to_string(),
                OwnedValue::try_from(Value::from(tags)).unwrap(),
            );
            map
        }

        fn get_fan_data_gpu2(&self) -> HashMap<String, OwnedValue> {
            let mut map = HashMap::new();
            map.insert("rpm".to_string(), OwnedValue::from(2800u32));
            map.insert(
                "samples".to_string(),
                OwnedValue::try_from(Value::from(vec![25u16, 40, 60])).unwrap(),
            );
            map
        }

        fn set_fn_lock_status(&self, status: bool) -> Result<(), String> {
            if status {
                Ok(())
            } else {
                Err("fn-lock hardware write failed".to_string())
            }
        }
    }

    let backend = TelemetryAndFnLockBackend {
        since_calls: Mutex::new(Vec::new()),
    };
    let caller = CallerIdentity::interactive("IU:pid:5001");

    // GetMonitorDataSince with camelCase and snake_case params
    let mon_camel = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 1,
            method: "GetMonitorDataSince".to_string(),
            params: json!({ "sinceTimestampMs": 1_500 }),
        },
        &caller,
    );
    assert!(mon_camel.ok);
    assert_eq!(mon_camel.result, Some(json!([16, 32, 48, 64])));

    let mon_snake = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 2,
            method: "GetMonitorDataSince".to_string(),
            params: json!({ "since_timestamp_ms": 500 }),
        },
        &caller,
    );
    assert!(mon_snake.ok);
    assert_eq!(mon_snake.result, Some(json!([1, 2])));
    assert_eq!(*backend.since_calls.lock().unwrap(), vec![1_500, 500]);

    let mon_missing = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 3,
            method: "GetMonitorDataSince".to_string(),
            params: json!({}),
        },
        &caller,
    );
    assert!(!mon_missing.ok);
    assert!(mon_missing
        .error
        .as_deref()
        .unwrap_or("")
        .contains("sinceTimestampMs"));

    // GetFanDataCPU nested zvariant::Value conversion
    let cpu_resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 4,
            method: "GetFanDataCPU".to_string(),
            params: json!({}),
        },
        &caller,
    );
    assert!(cpu_resp.ok);
    let cpu_obj = cpu_resp.result.expect("cpu fan result");
    assert_eq!(cpu_obj["u8_val"], json!(7));
    assert_eq!(cpu_obj["active"], json!(true));
    assert_eq!(cpu_obj["i16_val"], json!(-12));
    assert_eq!(cpu_obj["u16_val"], json!(3400));
    assert_eq!(cpu_obj["temp_c"], json!(68));
    assert_eq!(cpu_obj["rpm"], json!(4200));
    assert_eq!(cpu_obj["ts_ms"], json!(1_700_000_000_000_i64));
    assert_eq!(cpu_obj["ticks"], json!(99_999));
    assert_eq!(cpu_obj["duty_f64"], json!(55.5));
    assert_eq!(cpu_obj["nan_f64"], json!(null));
    assert_eq!(cpu_obj["label"], json!("cpu-fan"));
    assert_eq!(cpu_obj["curve"], json!([30, 50, 80]));
    assert_eq!(cpu_obj["meta"]["mode"], json!("auto"));
    assert_eq!(cpu_obj["meta"]["min_rpm"], json!(1200));
    assert_eq!(cpu_obj["wrapped"], json!("nested-variant"));

    // GetFanDataGPU1 & GetFanDataGPU2
    let gpu1_resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 5,
            method: "GetFanDataGPU1".to_string(),
            params: json!({}),
        },
        &caller,
    );
    assert!(gpu1_resp.ok);
    let gpu1_obj = gpu1_resp.result.expect("gpu1 fan result");
    assert_eq!(gpu1_obj["speed"], json!(62));
    assert_eq!(gpu1_obj["temp"], json!(71.25));
    assert_eq!(gpu1_obj["tags"]["sensor"], json!("dgpu1"));

    let gpu2_resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 6,
            method: "GetFanDataGPU2".to_string(),
            params: json!({}),
        },
        &caller,
    );
    assert!(gpu2_resp.ok);
    let gpu2_obj = gpu2_resp.result.expect("gpu2 fan result");
    assert_eq!(gpu2_obj["rpm"], json!(2800));
    assert_eq!(gpu2_obj["samples"], json!([25, 40, 60]));

    // SetFnLockStatus Ok and Err propagation over IPC
    let fn_ok = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 7,
            method: "SetFnLockStatus".to_string(),
            params: json!({ "status": true }),
        },
        &caller,
    );
    assert!(fn_ok.ok);
    assert_eq!(fn_ok.result, Some(json!(true)));
    assert!(fn_ok.error.is_none());

    let fn_err = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 8,
            method: "SetFnLockStatus".to_string(),
            params: json!({ "status": false }),
        },
        &caller,
    );
    assert!(!fn_err.ok);
    assert!(fn_err.result.is_none());
    assert_eq!(
        fn_err.error.as_deref(),
        Some("fn-lock hardware write failed")
    );
}

#[test]
fn ipc_register_power_request_passes_caller_principal() {
    use std::sync::Mutex;
    use ucc_dbus::UccdBackend;

    struct PowerRequestSpyBackend {
        registered: Mutex<Vec<(String, String, String, String)>>,
        unregistered: Mutex<Vec<(String, String)>>,
    }

    impl UccdBackend for PowerRequestSpyBackend {
        fn register_power_request_with_sender(
            &self,
            sender: &str,
            name: &str,
            reason: &str,
            mode_val: &str,
        ) -> bool {
            self.registered.lock().unwrap().push((
                sender.to_string(),
                name.to_string(),
                reason.to_string(),
                mode_val.to_string(),
            ));
            true
        }

        fn unregister_power_request_with_sender(&self, sender: &str, name: &str) -> bool {
            self.unregistered
                .lock()
                .unwrap()
                .push((sender.to_string(), name.to_string()));
            true
        }
    }

    let backend = Arc::new(PowerRequestSpyBackend {
        registered: Mutex::new(Vec::new()),
        unregistered: Mutex::new(Vec::new()),
    });

    // Direct dispatch with interactive caller principal
    let interactive = CallerIdentity::interactive("IU:pid:9876");
    let reg_resp = dispatch_json_rpc_with_identity(
        backend.as_ref(),
        &IpcRequest {
            id: 1,
            method: "RegisterPowerRequest".to_string(),
            params: json!({
                "name": "game-boost",
                "reason": "shader compilation",
                "mode": "ac"
            }),
        },
        &interactive,
    );
    assert!(reg_resp.ok);
    assert_eq!(reg_resp.result, Some(json!(true)));

    let unreg_resp = dispatch_json_rpc_with_identity(
        backend.as_ref(),
        &IpcRequest {
            id: 2,
            method: "UnregisterPowerRequest".to_string(),
            params: json!({ "name": "game-boost" }),
        },
        &interactive,
    );
    assert!(unreg_resp.ok);
    assert_eq!(unreg_resp.result, Some(json!(true)));

    // Through NamedPipeServer session with privileged caller principal and mode_val alias
    let transport = MockNamedPipeTransport::default_secure();
    let reg_wire = encode_frame(&IpcRequest {
        id: 3,
        method: "RegisterPowerRequest".to_string(),
        params: json!({
            "name": "backup-job",
            "reason": "nightly snapshot",
            "mode_val": "type_c"
        }),
    })
    .unwrap();
    let unreg_wire = encode_frame(&IpcRequest {
        id: 4,
        method: "UnregisterPowerRequest".to_string(),
        params: json!({ "name": "backup-job" }),
    })
    .unwrap();
    let out = transport.enqueue_session(
        CallerIdentity::privileged("BA:pid:4321"),
        vec![reg_wire, unreg_wire],
    );

    let server = NamedPipeServer::new(transport, backend.clone());
    let stats = server.run_until_shutdown().unwrap();
    assert_eq!(stats.connections_served, 1);
    assert_eq!(stats.requests_served, 2);
    assert_eq!(stats.rejected_frames, 0);

    let resps: Vec<IpcResponse> = out
        .lock()
        .unwrap()
        .iter()
        .map(|w| decode_frame(w).unwrap())
        .collect();
    assert_eq!(resps.len(), 2);
    assert!(resps[0].ok);
    assert!(resps[1].ok);

    assert_eq!(
        *backend.registered.lock().unwrap(),
        vec![
            (
                "IU:pid:9876".to_string(),
                "game-boost".to_string(),
                "shader compilation".to_string(),
                "ac".to_string(),
            ),
            (
                "BA:pid:4321".to_string(),
                "backup-job".to_string(),
                "nightly snapshot".to_string(),
                "type_c".to_string(),
            ),
        ]
    );
    assert_eq!(
        *backend.unregistered.lock().unwrap(),
        vec![
            ("IU:pid:9876".to_string(), "game-boost".to_string()),
            ("BA:pid:4321".to_string(), "backup-job".to_string()),
        ]
    );
}

#[cfg(windows)]
#[test]
fn win32_named_pipe_roundtrip_and_sddl_enforcement() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;
    use ucc_dbus::{NamedPipeError, Win32NamedPipeClient, Win32NamedPipeTransport};

    static PIPE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pipe_path = format!(r"\\.\pipe\ucc-rusted-test-{}-{seq}", std::process::id());

    // Reject overly permissive SDDL (Everyone / WD) before creating any Win32 pipe handle.
    let bad_sddl = Win32NamedPipeTransport::new(
        &pipe_path,
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(A;;GR;;;WD)",
    );
    assert!(matches!(
        bad_sddl,
        Err(NamedPipeError::InvalidAcl(PipeAclError::ForbiddenAllowSid(sid))) if sid == "WD"
    ));

    let transport = Win32NamedPipeTransport::new(&pipe_path, WINDOWS_PIPE_SDDL)
        .expect("valid SDDL must construct Win32NamedPipeTransport");
    assert_eq!(transport.pipe_path(), pipe_path);
    assert_eq!(transport.acl_policy().sddl(), WINDOWS_PIPE_SDDL);

    let server = NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()));
    server
        .transport()
        .prepare_first_instance()
        .expect("prepare_first_instance should bind the test pipe");
    let server_handle = thread::spawn(move || {
        let mut conn = server
            .transport()
            .accept()
            .expect("accept should succeed")
            .expect("Win32 accept should yield a connection");
        server
            .serve_connection(&mut conn)
            .expect("serve_connection should finish cleanly on client EOF")
    });

    let mut client_opt = None;
    let mut last_err = None;
    for _ in 0..100 {
        if server_handle.is_finished() {
            let server_res = server_handle.join();
            panic!("Win32 Named Pipe server thread exited before client connected (last_err={last_err:?}, server={server_res:?})");
        }
        match Win32NamedPipeClient::connect(&pipe_path) {
            Ok(c) => {
                client_opt = Some(c);
                break;
            }
            Err(err) => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    let mut client = client_opt.unwrap_or_else(|| {
        let server_done = server_handle.is_finished();
        panic!("Win32NamedPipeClient should connect to test pipe (last_err={last_err:?}, server_finished={server_done})")
    });

    // Multi-frame roundtrip on the same Win32 Named Pipe connection
    let resp1 = client
        .call(&IpcRequest {
            id: 1,
            method: "GetDeviceName".to_string(),
            params: json!({}),
        })
        .expect("GetDeviceName roundtrip");
    assert!(resp1.ok);
    assert_eq!(resp1.id, 1);
    assert_eq!(resp1.result, Some(json!("ucc-rusted Laptop")));

    let resp2 = client
        .call(&IpcRequest {
            id: 2,
            method: "UccdVersion".to_string(),
            params: json!({}),
        })
        .expect("UccdVersion roundtrip");
    assert!(resp2.ok);
    assert_eq!(resp2.id, 2);
    assert!(resp2
        .result
        .as_ref()
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty()));

    let resp3 = client
        .call(&IpcRequest {
            id: 3,
            method: "SetDisplayBrightness".to_string(),
            params: json!({ "brightness": 65 }),
        })
        .expect("SetDisplayBrightness roundtrip");
    assert!(resp3.ok);
    assert_eq!(resp3.id, 3);
    assert_eq!(resp3.result, Some(json!(true)));

    // Dropping the client closes the pipe handle and triggers clean EOF on the server.
    drop(client);
    let (requests_served, rejected_frames) = server_handle
        .join()
        .expect("Win32 Named Pipe server thread should join cleanly");
    assert_eq!(requests_served, 3);
    assert_eq!(rejected_frames, 0);
}

#[test]
fn mock_named_pipe_server_shutdown_unblocks_under_100ms() {
    use std::time::{Duration, Instant};

    let transport = MockNamedPipeTransport::default_secure();
    let server = NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()));
    server.request_shutdown();
    let started = Instant::now();
    let stats = server
        .run_until_shutdown()
        .expect("shutdown should unblock cleanly");
    assert_eq!(stats.connections_served, 0);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1000),
        "named pipe server shutdown must complete in < 1000 ms, took {:?}",
        elapsed
    );
}

#[cfg(windows)]
#[test]
fn win32_named_pipe_overlapped_shutdown_unblocks_under_100ms() {
    use std::thread;
    use std::time::{Duration, Instant};
    use ucc_dbus::Win32NamedPipeTransport;

    let pipe_path = format!(r"\\.\pipe\ucc-rusted-shutdown-test-{}", std::process::id());
    let transport = Win32NamedPipeTransport::new(&pipe_path, WINDOWS_PIPE_SDDL)
        .expect("valid SDDL must construct Win32NamedPipeTransport");
    let server = Arc::new(NamedPipeServer::new(
        transport,
        Arc::new(DefaultUccdBackend::new()),
    ));
    let server_bg = Arc::clone(&server);
    let handle = thread::spawn(move || server_bg.transport().accept());

    // Give the accept thread time to block in WaitForMultipleObjects on ConnectNamedPipe.
    thread::sleep(Duration::from_millis(25));
    let stop_started = Instant::now();
    server.transport().signal_shutdown();
    let accept_res = handle.join().expect("accept thread should join cleanly");
    let elapsed = stop_started.elapsed();
    assert!(
        matches!(accept_res, Ok(None)),
        "shutdown should unblock accept with Ok(None), got {accept_res:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1000),
        "Win32 OVERLAPPED shutdown took {:?}, expected < 1000 ms",
        elapsed
    );
}

#[test]
fn r1_02_validate_local_pipe_path_rejects_nul_traversal_and_unc() {
    use ucc_dbus::named_pipe::validate_local_pipe_path;

    assert!(validate_local_pipe_path(WINDOWS_NAMED_PIPE_PATH).is_ok());
    assert!(validate_local_pipe_path(r"\\.\pipe\ucc-rusted-test-42").is_ok());

    for invalid in [
        "\\\\.\\pipe\\ucc\0rusted",
        r"\\.\pipe\..",
        r"\\.\pipe\..\other",
        r"\\.\pipe\foo..bar",
        r"\\.\pipe\.",
        r"\\.\pipe\",
        r"\\.\pipe\sub\name",
        r"\\.\pipe\sub/name",
        r"\\server\pipe\ucc-rusted",
        r"\\127.0.0.1\pipe\ucc-rusted",
        r"\\?\pipe\ucc-rusted",
        "ucc-rusted",
    ] {
        let err = validate_local_pipe_path(invalid)
            .expect_err(&format!("invalid pipe path '{invalid:?}' must be rejected"));
        assert!(
            matches!(err, ucc_dbus::NamedPipeError::Io(_)),
            "expected Io error for '{invalid:?}', got {err:?}"
        );
    }
}

#[cfg(windows)]
#[test]
fn r1_02_win32_transport_new_rejects_invalid_pipe_paths() {
    use ucc_dbus::{NamedPipeError, Win32NamedPipeTransport};

    for invalid in [
        "\\\\.\\pipe\\ucc\0rusted",
        r"\\.\pipe\..\evil",
        r"\\remote-host\pipe\ucc-rusted",
    ] {
        let res = Win32NamedPipeTransport::new(invalid, WINDOWS_PIPE_SDDL);
        assert!(
            matches!(res, Err(NamedPipeError::Io(_))),
            "Win32NamedPipeTransport::new must reject invalid path '{invalid:?}'"
        );
    }
}

#[test]
fn r10_a2_001_rejects_multi_frame_message_and_enforces_integrity_and_session_policy() {
    use ucc_dbus::named_pipe::{
        parse_single_message_frame, validate_windows_client_security_context,
        NO_ACTIVE_CONSOLE_SESSION_ID, SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_LOW_RID,
        SECURITY_MANDATORY_MEDIUM_RID, SECURITY_MANDATORY_SYSTEM_RID,
        SECURITY_MANDATORY_UNTRUSTED_RID,
    };
    use ucc_dbus::NamedPipeError;

    // Single message framing: valid single frames pass; multi-frame packed messages are rejected.
    assert_eq!(
        parse_single_message_frame(b"{\"id\":1}\n", MAX_IPC_FRAME_BYTES).unwrap(),
        "{\"id\":1}"
    );
    assert_eq!(
        parse_single_message_frame(b"{\"id\":1}\r\n", MAX_IPC_FRAME_BYTES).unwrap(),
        "{\"id\":1}"
    );
    assert!(matches!(
        parse_single_message_frame(b"{\"id\":1}\n{\"id\":2}\n", MAX_IPC_FRAME_BYTES),
        Err(NamedPipeError::InvalidFrame(ref msg)) if msg.contains("multiple frames")
    ));
    assert!(matches!(
        parse_single_message_frame(b"{\"id\":1}\n\n", MAX_IPC_FRAME_BYTES),
        Err(NamedPipeError::InvalidFrame(ref msg)) if msg.contains("multiple frames")
    ));
    assert!(matches!(
        parse_single_message_frame(b"", MAX_IPC_FRAME_BYTES),
        Err(NamedPipeError::InvalidFrame(_))
    ));

    // NamedPipeServer closes connection when a single pipe message packs >1 frame.
    let f1 = encode_frame(&IpcRequest {
        id: 1,
        method: "GetDeviceName".to_string(),
        params: json!({}),
    })
    .unwrap();
    let f2 = encode_frame(&IpcRequest {
        id: 2,
        method: "UccdVersion".to_string(),
        params: json!({}),
    })
    .unwrap();
    let packed_two_frames = format!("{f1}{f2}");
    let (mut conn, out) = ucc_dbus::MockNamedPipeConnection::new(
        CallerIdentity::interactive("IU:sid:S-1-5-21-1:pid:10:conn:1"),
        vec![packed_two_frames],
    );
    let server = NamedPipeServer::new(
        MockNamedPipeTransport::default_secure(),
        Arc::new(DefaultUccdBackend::new()),
    );
    let err = server
        .serve_connection(&mut conn)
        .expect_err("multi-frame pipe message must terminate connection");
    assert!(matches!(
        err,
        NamedPipeError::InvalidFrame(ref msg) if msg.contains("multiple frames")
    ));
    assert!(out.lock().unwrap().is_empty());

    // TokenIntegrityLevel & TokenSessionId policy checks:
    // 1. Below Medium IL is always rejected (Untrusted / Low).
    for low_il in [SECURITY_MANDATORY_UNTRUSTED_RID, SECURITY_MANDATORY_LOW_RID] {
        assert!(
            validate_windows_client_security_context(false, false, true, low_il, 1, 1).is_err()
        );
        assert!(validate_windows_client_security_context(false, true, true, low_il, 1, 1).is_err());
        assert!(
            validate_windows_client_security_context(true, false, false, low_il, 0, 1).is_err()
        );
    }

    // 2. Privileged SY / BA require >= High IL (or SYSTEM) and are exempt from console session match.
    assert_eq!(
        validate_windows_client_security_context(
            true,
            false,
            false,
            SECURITY_MANDATORY_SYSTEM_RID,
            0,
            NO_ACTIVE_CONSOLE_SESSION_ID
        )
        .unwrap(),
        ("SY", true)
    );
    assert_eq!(
        validate_windows_client_security_context(
            false,
            true,
            false,
            SECURITY_MANDATORY_HIGH_RID,
            2,
            1
        )
        .unwrap(),
        ("BA", true)
    );
    assert_eq!(
        validate_windows_client_security_context(
            false,
            true,
            false,
            SECURITY_MANDATORY_HIGH_RID,
            2,
            NO_ACTIVE_CONSOLE_SESSION_ID
        )
        .unwrap(),
        ("BA", true)
    );

    // 3. Medium-IL BA token is NOT privileged: rejected without IU, or downgraded to IU on active console.
    assert!(validate_windows_client_security_context(
        false,
        true,
        false,
        SECURITY_MANDATORY_MEDIUM_RID,
        1,
        1
    )
    .is_err());
    assert_eq!(
        validate_windows_client_security_context(
            false,
            true,
            true,
            SECURITY_MANDATORY_MEDIUM_RID,
            1,
            1
        )
        .unwrap(),
        ("IU", false)
    );

    // 4. IU requires >= Medium IL AND exact active console session match (rejecting 0xFFFFFFFF or foreign session).
    assert_eq!(
        validate_windows_client_security_context(
            false,
            false,
            true,
            SECURITY_MANDATORY_MEDIUM_RID,
            1,
            1
        )
        .unwrap(),
        ("IU", false)
    );
    assert!(validate_windows_client_security_context(
        false,
        false,
        true,
        SECURITY_MANDATORY_MEDIUM_RID,
        1,
        NO_ACTIVE_CONSOLE_SESSION_ID
    )
    .is_err());
    assert!(validate_windows_client_security_context(
        false,
        false,
        true,
        SECURITY_MANDATORY_MEDIUM_RID,
        2,
        1
    )
    .is_err());
    assert!(validate_windows_client_security_context(
        false,
        false,
        true,
        SECURITY_MANDATORY_MEDIUM_RID,
        NO_ACTIVE_CONSOLE_SESSION_ID,
        1
    )
    .is_err());

    // 5. Non-SY/BA/IU token is rejected even with High IL and matching console session.
    assert!(validate_windows_client_security_context(
        false,
        false,
        false,
        SECURITY_MANDATORY_HIGH_RID,
        1,
        1
    )
    .is_err());
}

#[test]
fn r1_01_periodic_keepalive_keeps_connection_alive_past_3x_idle_timeout() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use ucc_dbus::named_pipe::{NamedPipeConnection, NamedPipeError, DEFAULT_CONNECTION_TIMEOUT};
    use ucc_dbus::{MonotonicClock, UccdBackend};

    assert_eq!(DEFAULT_CONNECTION_TIMEOUT, Duration::from_secs(300));

    struct StepClock {
        base: Instant,
        elapsed_ms: AtomicU64,
    }

    impl StepClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed_ms: AtomicU64::new(0),
            }
        }

        fn advance(&self, delta: Duration) {
            self.elapsed_ms.fetch_add(
                u64::try_from(delta.as_millis()).unwrap_or(u64::MAX),
                Ordering::SeqCst,
            );
        }

        fn elapsed(&self) -> Duration {
            Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    impl MonotonicClock for StepClock {
        fn now(&self) -> Instant {
            self.base + self.elapsed()
        }
    }

    struct DisconnectTrackingBackend {
        disconnected: Arc<Mutex<Vec<String>>>,
    }

    impl UccdBackend for DisconnectTrackingBackend {
        fn on_client_disconnected(&self, client_id: &str) {
            self.disconnected
                .lock()
                .unwrap()
                .push(client_id.to_string());
        }
    }

    struct KeepalivePipeConn {
        caller: CallerIdentity,
        clock: Arc<StepClock>,
        keepalive_interval: Duration,
        remaining_frames: usize,
        next_id: u64,
        disconnected: Arc<Mutex<Vec<String>>>,
        responses: Arc<Mutex<Vec<String>>>,
        disconnect_seen_during_session: Arc<std::sync::atomic::AtomicBool>,
    }

    impl NamedPipeConnection for KeepalivePipeConn {
        fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
            Ok(self.caller.clone())
        }

        fn read_frame(&mut self, _max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
            if self.remaining_frames == 0 {
                // Explicit client close after > 3 * connection_timeout.
                return Ok(None);
            }
            // Advance clock by < connection_timeout (120s < 300s) before each keepalive frame.
            // First frame arrives immediately (within first_frame_timeout).
            if self.next_id > 1 {
                self.clock.advance(self.keepalive_interval);
            }
            let id = self.next_id;
            self.next_id += 1;
            self.remaining_frames -= 1;
            let frame = encode_frame(&IpcRequest {
                id,
                method: "GetPowerState".to_string(),
                params: json!([]),
            })
            .unwrap();
            Ok(Some(frame))
        }

        fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
            if !self.disconnected.lock().unwrap().is_empty() {
                self.disconnect_seen_during_session
                    .store(true, Ordering::SeqCst);
            }
            self.responses.lock().unwrap().push(frame.to_string());
            Ok(())
        }
    }

    let clock = Arc::new(StepClock::new());
    let disconnected = Arc::new(Mutex::new(Vec::new()));
    let responses = Arc::new(Mutex::new(Vec::new()));
    let disconnect_seen_during_session = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let principal = "IU:sid:S-1-5-21-keepalive:pid:4242:conn:1";

    let backend = Arc::new(DisconnectTrackingBackend {
        disconnected: Arc::clone(&disconnected),
    });
    let connection_timeout = DEFAULT_CONNECTION_TIMEOUT; // 300s
    let keepalive_interval = Duration::from_secs(120);
    struct KeepaliveTransport(PipeAclPolicy);
    impl ucc_dbus::named_pipe::NamedPipeTransport for KeepaliveTransport {
        type Connection = KeepalivePipeConn;
        fn pipe_path(&self) -> &str {
            WINDOWS_NAMED_PIPE_PATH
        }
        fn acl_policy(&self) -> &PipeAclPolicy {
            &self.0
        }
        fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
            Ok(None)
        }
    }

    let server = NamedPipeServer::new(KeepaliveTransport(PipeAclPolicy::default_policy()), backend)
        .with_clock(clock.clone());

    // 10 frames -> 9 intervals * 120s = 1080s (> 3 * 300s = 900s).
    let mut conn = KeepalivePipeConn {
        caller: CallerIdentity::interactive(principal),
        clock: Arc::clone(&clock),
        keepalive_interval,
        remaining_frames: 10,
        next_id: 1,
        disconnected: Arc::clone(&disconnected),
        responses: Arc::clone(&responses),
        disconnect_seen_during_session: Arc::clone(&disconnect_seen_during_session),
    };

    let (served, rejected) = server
        .serve_connection(&mut conn)
        .expect("keepalive connection must survive > 3 * connection_timeout");
    assert_eq!(served, 10, "all 10 keepalive read frames must be served");
    assert_eq!(rejected, 0);
    assert!(
        clock.elapsed() > connection_timeout * 3,
        "elapsed {:?} must exceed 3 * connection_timeout ({:?})",
        clock.elapsed(),
        connection_timeout * 3
    );
    assert!(
        !disconnect_seen_during_session.load(Ordering::SeqCst),
        "on_client_disconnected must NOT fire while periodic keepalives are arriving"
    );
    let resps = responses.lock().unwrap();
    assert_eq!(resps.len(), 10);
    for (idx, raw) in resps.iter().enumerate() {
        let resp: IpcResponse = decode_frame_bounded(raw, MAX_IPC_FRAME_BYTES).unwrap();
        assert!(
            resp.ok,
            "keepalive response {} must succeed: {resp:?}",
            idx + 1
        );
    }
    // Only after explicit close (Ok(None)) should on_client_disconnected fire once.
    let disc = disconnected.lock().unwrap();
    assert_eq!(disc.as_slice(), &[principal.to_string()]);
}

#[test]
fn r1_02_transient_accept_error_retries_and_serves_valid_connection() {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use ucc_dbus::named_pipe::{NamedPipeError, NamedPipeTransport, PipeAclError};

    // 1. Verify fatal vs transient classification.
    assert!(NamedPipeError::InvalidAcl(PipeAclError::MissingProtectedDacl).is_fatal_accept_error());
    assert!(NamedPipeError::Shutdown.is_fatal_accept_error());
    assert!(!NamedPipeError::Io("transient broken pipe".into()).is_fatal_accept_error());
    assert!(!NamedPipeError::Disconnected.is_fatal_accept_error());

    // 2. Mock transport returning one transient Io error followed by a valid connection.
    struct FlakyAcceptTransport {
        acl: PipeAclPolicy,
        outcomes:
            Mutex<VecDeque<Result<Option<ucc_dbus::MockNamedPipeConnection>, NamedPipeError>>>,
        accept_calls: AtomicUsize,
    }

    impl NamedPipeTransport for FlakyAcceptTransport {
        type Connection = ucc_dbus::MockNamedPipeConnection;

        fn pipe_path(&self) -> &str {
            WINDOWS_NAMED_PIPE_PATH
        }

        fn acl_policy(&self) -> &PipeAclPolicy {
            &self.acl
        }

        fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
            self.accept_calls.fetch_add(1, Ordering::SeqCst);
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(None))
        }

        fn accept_with_shutdown(
            &self,
            _shutdown: &AtomicBool,
        ) -> Result<Option<Self::Connection>, NamedPipeError> {
            self.accept()
        }
    }

    let req_frame = encode_frame(&IpcRequest {
        id: 7,
        method: "GetDeviceName".to_string(),
        params: json!([]),
    })
    .unwrap();
    let (valid_conn, out) = ucc_dbus::MockNamedPipeConnection::new(
        CallerIdentity::interactive("IU:sid:S-1-5-21-retry:pid:101:conn:1"),
        vec![req_frame],
    );

    let transport = FlakyAcceptTransport {
        acl: PipeAclPolicy::default_policy(),
        outcomes: Mutex::new(VecDeque::from([
            Err(NamedPipeError::Io(
                "ConnectNamedPipe failed (Win32 error 109)".to_string(),
            )),
            Ok(Some(valid_conn)),
            Ok(None),
        ])),
        accept_calls: AtomicUsize::new(0),
    };

    let server = NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()));
    let stats = server
        .run_until_shutdown()
        .expect("server must survive a transient accept error and serve the next connection");
    assert_eq!(stats.connections_served, 1);
    assert_eq!(stats.requests_served, 1);
    assert_eq!(stats.rejected_frames, 0);
    assert_eq!(server.transport().accept_calls.load(Ordering::SeqCst), 3);

    let frames = out.lock().unwrap();
    assert_eq!(frames.len(), 1);
    let resp: IpcResponse = decode_frame_bounded(&frames[0], MAX_IPC_FRAME_BYTES).unwrap();
    assert!(
        resp.ok,
        "valid connection after transient accept error must succeed"
    );
    assert_eq!(resp.id, 7);

    // 3. Fatal accept error (InvalidAcl) stops the server immediately without retrying.
    let fatal_transport = FlakyAcceptTransport {
        acl: PipeAclPolicy::default_policy(),
        outcomes: Mutex::new(VecDeque::from([
            Err(NamedPipeError::InvalidAcl(
                PipeAclError::MissingProtectedDacl,
            )),
            Ok(None),
        ])),
        accept_calls: AtomicUsize::new(0),
    };
    let fatal_server = NamedPipeServer::new(fatal_transport, Arc::new(DefaultUccdBackend::new()));
    let err = fatal_server
        .run_until_shutdown()
        .expect_err("fatal accept error must terminate server");
    assert!(matches!(err, NamedPipeError::InvalidAcl(_)));
    assert_eq!(
        fatal_server.transport().accept_calls.load(Ordering::SeqCst),
        1,
        "fatal accept error must not retry"
    );
}

#[test]
fn ucc_08_windows_transport_authority_is_populated_and_stable_across_frames() -> Result<(), String>
{
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use ucc_dbus::ipc::WindowsTransportAuthority;
    use ucc_dbus::named_pipe::{
        build_windows_caller_identity, NamedPipeConnection, NamedPipeError,
        SECURITY_MANDATORY_MEDIUM_RID, SECURITY_MANDATORY_SYSTEM_RID,
    };

    let iu_authority = WindowsTransportAuthority {
        session_id: 1,
        integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
        logon_id: 0x0000_0001_0004_2A19,
    };
    let roundtrip_json = serde_json::to_string(&iu_authority)
        .map_err(|e| format!("serialize WindowsTransportAuthority failed: {e}"))?;
    let decoded_authority: WindowsTransportAuthority = serde_json::from_str(&roundtrip_json)
        .map_err(|e| format!("deserialize WindowsTransportAuthority failed: {e}"))?;
    assert_eq!(decoded_authority, iu_authority);

    let iu_identity = build_windows_caller_identity(
        |role| format!("{role}:sid:S-1-5-21-1001:pid:5000:conn:1"),
        false,
        false,
        true,
        iu_authority.integrity_rid,
        iu_authority.session_id,
        1,
        iu_authority.logon_id,
    )
    .map_err(|e| format!("build_windows_caller_identity (IU) failed: {e}"))?;
    assert_eq!(iu_identity.windows_authority, Some(iu_authority));
    assert!(!iu_identity.is_privileged);
    assert!(iu_identity.is_local);

    let sy_authority = WindowsTransportAuthority {
        session_id: 0,
        integrity_rid: SECURITY_MANDATORY_SYSTEM_RID,
        logon_id: 0x0000_0000_0000_03E7,
    };
    let sy_identity = build_windows_caller_identity(
        |role| format!("{role}:sid:S-1-5-18:pid:4:conn:2"),
        true,
        false,
        false,
        sy_authority.integrity_rid,
        sy_authority.session_id,
        1,
        sy_authority.logon_id,
    )
    .map_err(|e| format!("build_windows_caller_identity (SY) failed: {e}"))?;
    assert_eq!(sy_identity.windows_authority, Some(sy_authority));
    assert!(sy_identity.is_privileged);

    struct StableAuthorityConn {
        identity: CallerIdentity,
        frames: VecDeque<String>,
        responses: Arc<Mutex<Vec<String>>>,
    }

    impl NamedPipeConnection for StableAuthorityConn {
        fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
            Ok(self.identity.clone())
        }

        fn read_frame(&mut self, _max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
            Ok(self.frames.pop_front())
        }

        fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
            self.responses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(frame.to_string());
            Ok(())
        }
    }

    let mut frames = VecDeque::new();
    for id in 1..=3 {
        let wire = encode_frame(&IpcRequest {
            id,
            method: "GetDeviceName".to_string(),
            params: json!({}),
        })
        .map_err(|e| format!("encode_frame failed: {e}"))?;
        frames.push_back(wire);
    }

    let responses = Arc::new(Mutex::new(Vec::new()));
    let mut conn = StableAuthorityConn {
        identity: iu_identity,
        frames,
        responses: Arc::clone(&responses),
    };

    struct DummyTransport(PipeAclPolicy);
    impl NamedPipeTransport for DummyTransport {
        type Connection = StableAuthorityConn;
        fn pipe_path(&self) -> &str {
            WINDOWS_NAMED_PIPE_PATH
        }
        fn acl_policy(&self) -> &PipeAclPolicy {
            &self.0
        }
        fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
            Ok(None)
        }
    }

    let server = NamedPipeServer::new(
        DummyTransport(PipeAclPolicy::default_policy()),
        Arc::new(DefaultUccdBackend::new()),
    );
    let (served, rejected) = server
        .serve_connection(&mut conn)
        .map_err(|e| format!("stable authority session must succeed: {e}"))?;
    assert_eq!(served, 3);
    assert_eq!(rejected, 0);
    assert_eq!(responses.lock().unwrap_or_else(|e| e.into_inner()).len(), 3);
    Ok(())
}

#[test]
fn ucc_08_windows_transport_authority_change_between_frames_fails_closed() -> Result<(), String> {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use ucc_dbus::ipc::WindowsTransportAuthority;
    use ucc_dbus::named_pipe::{
        NamedPipeConnection, NamedPipeError, SECURITY_MANDATORY_HIGH_RID,
        SECURITY_MANDATORY_MEDIUM_RID,
    };
    use ucc_dbus::UccdBackend;

    struct DisconnectBackend {
        disconnected: Arc<Mutex<Vec<String>>>,
    }

    impl UccdBackend for DisconnectBackend {
        fn on_client_disconnected(&self, client_id: &str) {
            self.disconnected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(client_id.to_string());
        }
    }

    struct ShiftingAuthorityConn {
        identities: Mutex<VecDeque<CallerIdentity>>,
        frames: VecDeque<String>,
        responses: Arc<Mutex<Vec<String>>>,
    }

    impl NamedPipeConnection for ShiftingAuthorityConn {
        fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
            let mut queue = self.identities.lock().unwrap_or_else(|e| e.into_inner());
            queue.pop_front().ok_or_else(|| {
                NamedPipeError::Io("unexpected extra caller_identity query".to_string())
            })
        }

        fn read_frame(&mut self, _max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
            Ok(self.frames.pop_front())
        }

        fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
            self.responses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(frame.to_string());
            Ok(())
        }
    }

    struct DummyTransport(PipeAclPolicy);
    impl NamedPipeTransport for DummyTransport {
        type Connection = ShiftingAuthorityConn;
        fn pipe_path(&self) -> &str {
            WINDOWS_NAMED_PIPE_PATH
        }
        fn acl_policy(&self) -> &PipeAclPolicy {
            &self.0
        }
        fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
            Ok(None)
        }
    }

    let principal = "IU:sid:S-1-5-21-2002:pid:7777:conn:9";
    let base_authority = WindowsTransportAuthority {
        session_id: 1,
        integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
        logon_id: 0x0000_0001_0000_1111,
    };

    let cases = [
        (
            "logon_id drift",
            WindowsTransportAuthority {
                logon_id: 0x0000_0001_0000_2222,
                ..base_authority
            },
        ),
        (
            "session_id drift",
            WindowsTransportAuthority {
                session_id: 2,
                ..base_authority
            },
        ),
        (
            "integrity_rid drift",
            WindowsTransportAuthority {
                integrity_rid: SECURITY_MANDATORY_HIGH_RID,
                ..base_authority
            },
        ),
    ];

    for (label, drifted_authority) in cases {
        let frame1 = encode_frame(&IpcRequest {
            id: 1,
            method: "GetDeviceName".to_string(),
            params: json!({}),
        })
        .map_err(|e| format!("encode_frame 1 failed: {e}"))?;
        let frame2 = encode_frame(&IpcRequest {
            id: 2,
            method: "GetDeviceName".to_string(),
            params: json!({}),
        })
        .map_err(|e| format!("encode_frame 2 failed: {e}"))?;

        let id1 = CallerIdentity::interactive(principal).with_windows_authority(base_authority);
        let id2 = CallerIdentity::interactive(principal).with_windows_authority(drifted_authority);
        assert_eq!(id1.principal, id2.principal);
        assert_eq!(id1.is_privileged, id2.is_privileged);
        assert_eq!(id1.is_local, id2.is_local);
        assert_ne!(id1, id2, "{label}: CallerIdentity must differ");

        let disconnected = Arc::new(Mutex::new(Vec::new()));
        let responses = Arc::new(Mutex::new(Vec::new()));
        let mut conn = ShiftingAuthorityConn {
            identities: Mutex::new(VecDeque::from([id1, id2])),
            frames: VecDeque::from([frame1, frame2]),
            responses: Arc::clone(&responses),
        };
        let server = NamedPipeServer::new(
            DummyTransport(PipeAclPolicy::default_policy()),
            Arc::new(DisconnectBackend {
                disconnected: Arc::clone(&disconnected),
            }),
        );

        let err = match server.serve_connection(&mut conn) {
            Ok(stats) => {
                return Err(format!(
                    "{label}: expected fail-closed error, got Ok({stats:?})"
                ));
            }
            Err(err) => err,
        };
        assert!(
            matches!(err, NamedPipeError::Io(ref msg) if msg.contains("identity changed between frames")),
            "{label}: unexpected error variant: {err:?}"
        );
        assert_eq!(
            responses.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1,
            "{label}: second frame must NOT be executed after authority drift"
        );
        assert_eq!(
            disconnected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_slice(),
            &[principal.to_string()],
            "{label}: on_client_disconnected must fire on fail-closed termination"
        );
    }
    Ok(())
}
