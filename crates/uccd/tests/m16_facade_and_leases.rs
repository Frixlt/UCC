// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for Wave B & C (`M16.5`, `M16.IPC`, `M16.LEASES`):
//! - `UccdFacade` delegation via `LiveUccdBackend` (`GetCapabilitiesJSON`, `ExecuteActionJSON`,
//!   `GetActiveLeasesJSON`, `GetDiagnosticsJSON`).
//! - Automatic `SessionBound` lease revocation on D-Bus `NameOwnerChanged` disconnect AND
//!   Windows Named Pipe EOF (`on_client_disconnected`).
//! - Reconnect with reused session key after disconnect succeeds (monotonic generation watermark).
//! - Multi-session isolation, cross-principal redaction, unprivileged `ManageHardware` rejection,
//!   and `ExplicitOrProfileBound` survival across disconnect.

use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use ucc_config::ConfigManager;
use ucc_contracts::{
    ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto,
    GetActiveLeasesResponseDto, GetCapabilitiesResponseDto, GetDiagnosticsResponseDto,
    LeaseResource, LeaseScope, LeaseSpec, LifecycleState, PrivilegeLevel, CONTRACT_VERSION,
};
use ucc_dbus::{
    decode_frame_bounded, encode_frame, CallerIdentity, IpcRequest, IpcResponse,
    MockNamedPipeTransport, NamedPipeServer, UccdBackend, MAX_IPC_FRAME_BYTES,
};
use ucc_hardware::{
    default_process_runner, MockClock, MockPlatformBackend, MockSysfs, PlatformCapabilities,
    PowerDeviceController, TelemetryConfig,
};
use ucc_lighting::MockLightingTransport;
use uccd::backend::{LiveUccdBackend, UccdDependencies};

fn build_backend(dir: &Path) -> Arc<LiveUccdBackend> {
    let sysfs = Arc::new(MockSysfs::new());
    let platform = Arc::new(MockPlatformBackend::new(PlatformCapabilities::default()));
    let lighting = Arc::new(MockLightingTransport::new());
    let clock = Arc::new(MockClock::new());
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "m16-facade-test".into(),
        platform,
        sysfs,
        lighting_transport: lighting,
        config_manager: ConfigManager::with_custom_path(dir.join("settings.json")),
        sys_root: dir.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: dir.to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            dir.join("sys"),
            dir.join("proc"),
            default_process_runner(),
            dir.join("bin"),
        ),
        lid_policy: Default::default(),
    })
    .with_clock(clock);
    Arc::new(backend)
}

#[test]
fn m16_facade_delegates_four_additive_methods_and_revokes_session_bound_leases_on_disconnect() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    // 1. GetCapabilitiesJSON & GetDiagnosticsJSON return valid v1.2 DTOs lock-free.
    let caps: GetCapabilitiesResponseDto =
        serde_json::from_str(&backend.get_capabilities_json()).expect("valid caps DTO");
    assert_eq!(caps.contract_version, CONTRACT_VERSION);
    assert!(!caps.snapshot.entries.is_empty());

    let diag: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).expect("valid diag DTO");
    assert_eq!(diag.contract_version, CONTRACT_VERSION);
    assert_eq!(diag.lifecycle, LifecycleState::Running);
    assert_eq!(diag.active_lease_count, 0);

    // 2. Acquire a SessionBound TempProfile lease via ExecuteActionJSON for D-Bus sender `:1.99`.
    let session_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("idem-session-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let resp_raw = backend.execute_action_json(
        &serde_json::to_string(&session_req).unwrap(),
        ":1.99",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let resp: ExecuteActionResponseDto = serde_json::from_str(&resp_raw).unwrap();
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));

    // 3. Also acquire an ExplicitOrProfileBound lease for `:1.99` (must survive disconnect).
    let explicit_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "reason": "backup" }),
        }),
        lease: None,
    };
    let resp2_raw = backend.execute_action_json(
        &serde_json::to_string(&explicit_req).unwrap(),
        ":1.99",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let resp2: ExecuteActionResponseDto = serde_json::from_str(&resp2_raw).unwrap();
    assert!(matches!(resp2.outcome, ActionOutcome::Applied { .. }));

    // 4. Acquire a SessionBound lease for a second independent session `:1.88` (UID 1001).
    let other_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({
                "secret": "peer-only",
                "fan_profiles_json": r#"{"tableCPU":[{"temp":40,"speed":30},{"temp":80,"speed":80}],"tableGPU":[{"temp":40,"speed":30},{"temp":80,"speed":80}]}"#
            }),
        }),
        lease: None,
    };
    let resp3_raw = backend.execute_action_json(
        &serde_json::to_string(&other_req).unwrap(),
        ":1.88",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    );
    let resp3: ExecuteActionResponseDto = serde_json::from_str(&resp3_raw).unwrap();
    assert!(matches!(resp3.outcome, ActionOutcome::Applied { .. }));

    // Cross-principal redaction: `:1.99` (UID 1000) must see `:1.88`'s payload redacted.
    let active_for_99: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.99", Some(1000))).unwrap();
    assert_eq!(active_for_99.leases.len(), 3);
    let peer_lease = active_for_99
        .leases
        .iter()
        .find(|l| l.resource == LeaseResource::TempFanCurves)
        .expect("peer lease visible");
    assert_eq!(peer_lease.payload, serde_json::Value::Null);
    assert_eq!(peer_lease.principal, "<redacted>");

    // 5. Simulate D-Bus NameOwnerChanged disconnect for `:1.99`.
    backend.on_dbus_client_disconnected(":1.99");

    let active_after: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.88", Some(1001))).unwrap();
    assert_eq!(
        active_after.leases.len(),
        2,
        "`:1.99` SessionBound lease revoked; ExplicitOrProfileBound and `:1.88` survive"
    );
    assert!(active_after
        .leases
        .iter()
        .any(|l| l.scope == LeaseScope::ExplicitOrProfileBound));
    assert!(active_after
        .leases
        .iter()
        .any(|l| l.resource == LeaseResource::TempFanCurves));

    // 6. R2-01 + P0-1 regression:
    // - A departed D-Bus unique name (`:1.99`) is never reused by D-Bus and must be rejected.
    // - A non-D-Bus session key (e.g. Named Pipe `pipe:reconn-99`) may reconnect after disconnect
    //   without permanent lockout (monotonic generation watermark).
    let reconnect_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("idem-session-2".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let stale_dbus_raw = backend.execute_action_json(
        &serde_json::to_string(&reconnect_req).unwrap(),
        ":1.99",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let stale_dbus_resp: ExecuteActionResponseDto = serde_json::from_str(&stale_dbus_raw).unwrap();
    assert!(
        matches!(
            stale_dbus_resp.outcome,
            ActionOutcome::Rejected(ref e)
                if e.code == ucc_contracts::ActionErrorCode::ValidationError && !e.retryable
        ),
        "disconnected D-Bus unique name `:1.99` must be rejected with ValidationError: {:?}",
        stale_dbus_resp.outcome
    );
    backend.on_client_disconnected("pipe:reconn-99");
    let reconn_raw = backend.execute_action_json(
        &serde_json::to_string(&reconnect_req).unwrap(),
        "pipe:reconn-99",
        Some(1000),
        PrivilegeLevel::Control,
        true,
    );
    let reconn_resp: ExecuteActionResponseDto = serde_json::from_str(&reconn_raw).unwrap();
    assert!(
        matches!(reconn_resp.outcome, ActionOutcome::Applied { .. }),
        "reconnecting non-D-Bus client with reused session key must not be locked out: {:?}",
        reconn_resp.outcome
    );

    // 7. Unprivileged caller requesting ManageHardware action must be rejected.
    let priv_payload =
        ActionPayload::Core(CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 2 });
    let priv_req = ActionRequest {
        id: priv_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: priv_payload,
        lease: None,
    };
    let priv_raw = backend.execute_action_json(
        &serde_json::to_string(&priv_req).unwrap(),
        ":1.99",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let priv_resp: ExecuteActionResponseDto = serde_json::from_str(&priv_raw).unwrap();
    assert!(
        matches!(
            priv_resp.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ucc_contracts::ActionErrorCode::AuthDenied
        ),
        "ManageHardware command with Control privilege must be rejected with AuthDenied: {priv_resp:?}"
    );
}

#[test]
fn m16_named_pipe_eof_auto_revokes_session_bound_lease_end_to_end() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    let acquire = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({ "profile_id": ucc_config::PROFILE_ID_HIGH_PERFORMANCE }),
        }),
        lease: None,
    };
    let transport = MockNamedPipeTransport::default_secure();
    let rx = transport.enqueue_session(
        CallerIdentity::interactive("IU:pid:7777"),
        vec![encode_frame(&IpcRequest {
            id: 1,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": serde_json::to_string(&acquire).unwrap() }),
        })
        .unwrap()],
    );

    let server = NamedPipeServer::new(transport, backend.clone());
    let stats = server.run_until_shutdown().expect("serve pipe session");
    assert_eq!(stats.connections_served, 1);
    assert_eq!(stats.requests_served, 1);

    // Decode the actual response frame to prove the lease was genuinely acquired before EOF.
    let raw_resp = rx
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("expected IPC response frame");
    let ipc_resp: IpcResponse =
        decode_frame_bounded(&raw_resp, MAX_IPC_FRAME_BYTES).expect("decode IPC response");
    assert!(ipc_resp.ok, "ExecuteActionJSON IPC response should be ok");
    let dto_str = ipc_resp
        .result
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("ExecuteActionJSON result string");
    let dto: ExecuteActionResponseDto =
        serde_json::from_str(dto_str).expect("valid ExecuteActionResponseDto");
    assert!(
        matches!(dto.outcome, ActionOutcome::Applied { .. }),
        "lease acquisition must have succeeded before EOF: {:?}",
        dto.outcome
    );

    // Once the Named Pipe session hits EOF, `on_client_disconnected("IU:pid:7777")` fires
    // automatically and revokes the SessionBound lease.
    let active: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json("IU:pid:7777", None)).unwrap();
    assert!(
        active.leases.is_empty(),
        "Named Pipe EOF must auto-revoke SessionBound leases, found: {:?}",
        active.leases
    );
}

#[test]
fn m16_facade_suspend_resume_shutdown_and_peer_temp_profile_restore() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    // Two sessions acquire SessionBound TempProfile leases; disconnecting the first must
    // preserve the second session's profile instead of clearing active_profile_id.
    let req_a = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let req_b = ActionRequest {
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
            ttl_ms: None,
        }),
    };
    let ra: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&req_a).unwrap(),
        ":1.10",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(ra.outcome, ActionOutcome::Applied { .. }));
    let rb: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&req_b).unwrap(),
        ":1.20",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(rb.outcome, ActionOutcome::Applied { .. }));

    backend.on_dbus_client_disconnected(":1.10");
    let snap = backend.facade().state_store().snapshot();
    assert_eq!(
        snap.desired.active_profile_id, "quiet",
        "peer TempProfile lease must be restored when another session disconnects"
    );

    // Defense-in-depth privilege check inside UccdFacade::execute_action_json.
    let disable_wc = ActionRequest {
        id: ActionId::new("core.cooling.enable_wc"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::EnableWaterCooler { enabled: false }),
        lease: None,
    };
    let denied: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&disable_wc).unwrap(),
        ":1.20",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(
            denied.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ucc_contracts::ActionErrorCode::AuthDenied
        ),
        "EnableWaterCooler(false) with Control must fail with AuthDenied: {denied:?}"
    );

    // Lifecycle transitions: suspend -> resume -> begin_shutdown.
    backend.on_system_suspend();
    let diag_susp: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_susp.lifecycle, LifecycleState::Suspended);

    let resume_epoch = backend.begin_sleep_epoch();
    backend.on_system_resume_epoch(resume_epoch);
    let diag_res: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_res.lifecycle, LifecycleState::Running);

    // No-op disconnect for an unknown sender must NOT bump published_revision.
    let rev_before_noop = backend.facade().state_store().snapshot().published_revision;
    backend.on_dbus_client_disconnected(":1.9999");
    assert_eq!(
        backend.facade().state_store().snapshot().published_revision,
        rev_before_noop,
        "no-op disconnect must not bump published_revision"
    );

    // begin_shutdown() rejects late M16 actions without prematurely publishing Stopped.
    backend.begin_shutdown();
    let diag_draining: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
    assert_ne!(
        diag_draining.lifecycle,
        LifecycleState::Stopped,
        "begin_shutdown() must not prematurely publish Stopped"
    );
    let late_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&req_a).unwrap(),
        ":1.20",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(late_resp.outcome, ActionOutcome::Rejected(_)));

    // Full shutdown() performs EC handoff and transitions facade to Stopped.
    backend.shutdown();
    let diag_stop: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_stop.lifecycle, LifecycleState::Stopped);
}

#[test]
fn windows_named_pipe_quota_and_explicit_lease_ownership_survive_reconnect() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    let conn1 = "IU:sid:S-1-5-21-1000:pid:4001:conn:1";
    let conn2 = "IU:sid:S-1-5-21-1000:pid:4002:conn:2";

    // Acquire an ExplicitOrProfileBound lease on conn1.
    let explicit_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("win-explicit-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    })
    .unwrap();
    let out1 =
        backend.execute_action_json(&explicit_req, conn1, None, PrivilegeLevel::Control, true);
    let dto1: ExecuteActionResponseDto = serde_json::from_str(&out1).unwrap();
    assert!(
        matches!(dto1.outcome, ActionOutcome::Applied { .. }),
        "expected Applied for explicit lease, got {dto1:?}"
    );

    // Acquire a SessionBound lease on conn1 as well.
    let session_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("win-session-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(30_000),
        }),
    })
    .unwrap();
    let out_s =
        backend.execute_action_json(&session_req, conn1, None, PrivilegeLevel::Control, true);
    let dto_s: ExecuteActionResponseDto = serde_json::from_str(&out_s).unwrap();
    assert!(
        matches!(dto_s.outcome, ActionOutcome::Applied { .. }),
        "expected Applied for session lease, got {dto_s:?}"
    );

    // Disconnecting conn1 revokes its SessionBound lease but preserves the ExplicitOrProfileBound lease.
    backend.on_client_disconnected(conn1);

    // Reconnecting on conn2 with the same SID sees the unredacted ExplicitOrProfileBound lease
    // and can release it.
    let leases_json = backend.get_active_leases_json(conn2, None);
    let leases_dto: GetActiveLeasesResponseDto = serde_json::from_str(&leases_json).unwrap();
    assert_eq!(leases_dto.leases.len(), 1);
    assert_eq!(
        leases_dto.leases[0].scope,
        LeaseScope::ExplicitOrProfileBound
    );
    assert_eq!(
        leases_dto.leases[0].principal, "IU:sid:S-1-5-21-1000",
        "reconnected same-SID pipe client must see its own ExplicitOrProfileBound lease unredacted"
    );
    let lease_id = leases_dto.leases[0].lease_id;

    let rel_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.lease.release"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }),
        lease: None,
    })
    .unwrap();
    let rel_out = backend.execute_action_json(&rel_req, conn2, None, PrivilegeLevel::Control, true);
    let rel_dto: ExecuteActionResponseDto = serde_json::from_str(&rel_out).unwrap();
    assert!(
        matches!(rel_dto.outcome, ActionOutcome::Applied { .. }),
        "reconnected Windows SID must own and release its ExplicitOrProfileBound lease: {rel_dto:?}"
    );
}

#[test]
fn issue_34_35_36_37_27_production_m16_hardware_binding_and_lifecycle() {
    use ucc_hardware::PlatformBackend as _;
    let dir = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities::default();
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    caps.device.webcam_switch = true;
    let mock = Arc::new(MockPlatformBackend::new(caps));
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "m16-hw-binding-test".into(),
            platform: mock.clone(),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(dir.path().join("settings.json")),
            sys_root: dir.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: dir.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                dir.path().join("sys"),
                dir.path().join("proc"),
                default_process_runner(),
                dir.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.activate_hardware();

    // #34: SetWebcam via ExecuteActionJSON must actually invoke platform.set_webcam().
    assert!(mock.read_webcam().unwrap());
    let webcam_off = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_webcam"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: false }),
        lease: None,
    })
    .unwrap();
    let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &webcam_off,
        ":1.50",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(resp.outcome, ActionOutcome::Applied { .. }),
        "SetWebcam on webcam-capable platform must apply: {resp:?}"
    );
    assert!(
        !mock.read_webcam().unwrap(),
        "SetWebcam via ExecuteActionJSON must mutate real platform hardware"
    );

    // #35: Previously CapabilityUnavailable CoreCommand variants must execute on production backend.
    let power_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.power.set_manual_mode"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetManualPowerMode {
            mode: "ac".to_string(),
        }),
        lease: None,
    })
    .unwrap();
    let power_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &power_req,
        ":1.50",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(power_resp.outcome, ActionOutcome::Applied { .. }),
        "SetManualPowerMode must succeed via bound production controller: {power_resp:?}"
    );

    // #27: toggle_custom_max hotkey toggles hardware Fan Boost ON then OFF without switching profile.
    let active_before = backend.get_active_profile_json();
    assert!(!mock.mock_fan_boost());
    backend.handle_mode_button_action("toggle_custom_max", None);
    assert!(
        mock.mock_fan_boost(),
        "toggle_custom_max must enable hardware Fan Boost"
    );
    assert_eq!(
        backend.get_active_profile_json(),
        active_before,
        "toggle_custom_max must not clobber active profile when Fan Boost is supported"
    );
    backend.handle_mode_button_action("toggle_custom_max", None);
    assert!(
        !mock.mock_fan_boost(),
        "second toggle_custom_max must disable Fan Boost"
    );

    // #37 + #36: Suspend executes real P0 handoff and blocks legacy mutators while suspended.
    backend.on_system_suspend();
    assert!(
        !backend.set_webcam(true),
        "legacy set_webcam must be rejected while M16 lifecycle is Suspended"
    );
    let suspended_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &webcam_off,
            ":1.50",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(
        matches!(suspended_resp.outcome, ActionOutcome::Rejected(_)),
        "ExecuteActionJSON must reject while Suspended: {suspended_resp:?}"
    );

    // #37: Shutdown runs real P0 handoff through LifecycleCoordinator.
    backend.shutdown();
    assert!(!backend.facade().allows_mutation());
}

fn make_test_backend_with_sysfs(
    dir: &std::path::Path,
    mock: Arc<ucc_hardware::MockPlatformBackend>,
    sysfs: Arc<MockSysfs>,
    clock: Arc<MockClock>,
) -> LiveUccdBackend {
    LiveUccdBackend::new(UccdDependencies {
        device_name: "m16-regression-test".into(),
        platform: mock,
        sysfs,
        lighting_transport: Arc::new(MockLightingTransport::new()),
        config_manager: ConfigManager::with_custom_path(dir.join("settings.json")),
        sys_root: dir.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: dir.to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            dir.join("sys"),
            dir.join("proc"),
            default_process_runner(),
            dir.join("bin"),
        ),
        lid_policy: Default::default(),
    })
    .with_clock(clock)
}

#[test]
fn issue_61_m16_admission_revision_idempotency_before_hardware() {
    use ucc_contracts::{ActionErrorCode, ActionOutcome};
    use ucc_hardware::{MockPlatformBackend, PlatformBackend as _};

    let tmp = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities::default();
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    caps.device.webcam_switch = true;
    let mock = Arc::new(MockPlatformBackend::new(caps));
    mock.set_webcam(true).unwrap();

    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    backend.facade().mark_running(false);

    // 1. Stale expected_revision must reject with StaleRevision AND perform 0 hardware writes.
    let stale_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_webcam"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: Some(999_999),
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: false }),
        lease: None,
    })
    .unwrap();
    let stale_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &stale_req,
        ":1.61",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(
            stale_resp.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
        ),
        "stale revision must reject with StaleRevision: {stale_resp:?}"
    );
    assert!(
        mock.read_webcam().unwrap(),
        "stale expected_revision must NOT mutate webcam hardware"
    );

    // 2. Idempotency replay performs hardware effect once; conflicting payload rejects with 0 writes.
    let idem_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_webcam"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("k-webcam-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: false }),
        lease: None,
    })
    .unwrap();
    let first: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &idem_req,
        ":1.61",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(first.outcome, ActionOutcome::Applied { .. }));
    assert!(!mock.read_webcam().unwrap());

    mock.set_webcam(true).unwrap();
    let replay: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &idem_req,
        ":1.61",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert_eq!(replay.outcome, first.outcome);
    assert!(
        mock.read_webcam().unwrap(),
        "idempotency replay must not re-mutate hardware"
    );

    let conflict_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_webcam"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("k-webcam-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: true }),
        lease: None,
    })
    .unwrap();
    let conflict: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &conflict_req,
        ":1.61",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(
        conflict.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
    ));
}

#[test]
fn issue_63_paired_charge_thresholds_rollback_on_second_write_failure() {
    use ucc_contracts::ActionOutcome;
    use ucc_hardware::{MockPlatformBackend, Sysfs as _};

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let sysfs = Arc::new(MockSysfs::new());
    let bat_dir = tmp.path().join("sys/class/power_supply/BAT0");
    let start_path = bat_dir.join("charge_control_start_threshold");
    let end_path = bat_dir.join("charge_control_end_threshold");
    sysfs.set_file(bat_dir.join("type"), "Battery\n");
    sysfs.set_file(&start_path, "40\n");
    sysfs.set_file(&end_path, "80\n");

    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::clone(&sysfs),
        Arc::new(MockClock::new()),
    );
    backend.facade().mark_running(false);

    // Inject failure on the second write (end_threshold) when moving 40/80 -> 50/75.
    sysfs.set_write_error(&end_path);
    let req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.power.set_charge_thresholds"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent: 50,
            end_percent: 75,
        }),
        lease: None,
    })
    .unwrap();
    let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &req,
        ":1.63",
        Some(1000),
        PrivilegeLevel::ManageHardware,
        false,
    ))
    .unwrap();
    assert!(
        matches!(
            resp.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ucc_contracts::ActionErrorCode::HardwareUnavailable
        ),
        "failed end write must reach hardware and reject with HardwareUnavailable (not AuthDenied): {resp:?}"
    );
    assert_eq!(
        sysfs.read(&start_path).unwrap().trim(),
        "40",
        "start threshold must be rolled back to 40 on second write failure"
    );
    assert_eq!(
        sysfs.read(&end_path).unwrap().trim(),
        "80",
        "end threshold must remain 80 on second write failure"
    );
}

#[test]
fn issue_57_live_profile_blocked_on_torn_journal() {
    use ucc_hardware::MockPlatformBackend;

    let tmp = tempfile::tempdir().unwrap();
    let journal_dir = tmp.path().join("var/lib/ucc");
    std::fs::create_dir_all(&journal_dir).unwrap();
    std::fs::write(
        journal_dir.join("tx_journal.json"),
        "{\"schema_version\":999,\"corrupt\":true}\n",
    )
    .unwrap();

    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    backend.facade().mark_running(false);

    assert!(
        backend.facade().is_profile_journal_blocked(),
        "corrupted persistent journal must set durability_unknown and block live profile writes"
    );
    let active_json = backend.get_active_profile_json();
    assert!(
        !backend.apply_profile(&active_json),
        "legacy ApplyProfile must fail closed when journal replay failed"
    );
    assert!(
        !backend.set_active_profile(ucc_config::PROFILE_ID_HIGH_PERFORMANCE),
        "SetActiveProfile must fail closed when journal replay failed"
    );
}

#[test]
fn issue_56_55_52_58_65_50_production_regressions() {
    use ucc_contracts::{ActionOutcome, GetDiagnosticsResponseDto, OwnershipState};
    use ucc_hardware::{MockPlatformBackend, PlatformBackendKind};

    let tmp = tempfile::tempdir().unwrap();
    let mut uwcc_caps = PlatformCapabilities {
        backend: PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    uwcc_caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    uwcc_caps.device.fan_control = true;
    uwcc_caps.device.tdp_control = true;
    let mock = Arc::new(MockPlatformBackend::new(uwcc_caps));
    let sysfs = Arc::new(MockSysfs::new());
    let clock = Arc::new(MockClock::new());
    clock.set_awake_now(10_000_000_000);

    // #65: DRM eDP-2 has 2560x1600 without rate; compositor exposes 240/60 + active 240 (filtering out 300 Hz).
    let drm_edp = tmp.path().join("sys/class/drm/card1-eDP-2");
    sysfs.set_file(drm_edp.join("status"), "connected\n");
    sysfs.set_file(drm_edp.join("modes"), "2560x1600\n");
    sysfs.set_file(
        tmp.path().join("run/ucc/compositor_modes.json"),
        r#"[{"name":"eDP-2","width":2560,"height":1600,"refreshRate":240.00,"availableModes":["2560x1600@240.00Hz","2560x1600@60.00Hz"]}]"#,
    );

    // #50: Stale uccd version + stale uwcc_rs srcversion fixtures.
    sysfs.set_file(
        tmp.path().join("usr/share/ucc/installed_version"),
        "9.9.9\n",
    );
    sysfs.set_file(
        tmp.path().join("sys/module/uwcc_rs/srcversion"),
        "OLD_SRC_HASH\n",
    );
    sysfs.set_file(
        tmp.path().join("run/ucc/installed_uwcc_srcversion"),
        "NEW_SRC_HASH\n",
    );

    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::clone(&sysfs),
        Arc::clone(&clock),
    );
    backend.facade().mark_running(false);

    // #65 assertion:
    let modes: serde_json::Value = serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert_eq!(modes["displayName"], "eDP-2");
    assert_eq!(modes["modeSource"], "compositor");
    assert_eq!(modes["activeMode"]["xResolution"], 2560);
    assert_eq!(modes["activeMode"]["yResolution"], 1600);
    assert_eq!(
        modes["activeMode"]["refreshRates"],
        serde_json::json!([240])
    );
    assert_eq!(
        modes["displayModes"][0]["refreshRates"],
        serde_json::json!([240, 60])
    );

    // #50 assertion:
    let health: serde_json::Value =
        serde_json::from_str(&backend.get_driver_health_json()).unwrap();
    assert_eq!(health["pendingRestart"], true);
    assert_eq!(health["pendingReboot"], true);
    assert_eq!(health["healthy"], false);
    assert_eq!(health["installedUccdVersion"], "9.9.9");
    assert_eq!(health["loadedDriverSrcversion"], "OLD_SRC_HASH");
    assert_eq!(health["installedDriverSrcversion"], "NEW_SRC_HASH");

    // #56 assertion: already-expired server-side deadline returns CancelledBeforeExecution with 0 effects.
    let env = backend
        .facade()
        .prepare_action_envelope(
            &serde_json::to_string(&ActionRequest {
                id: ActionId::new("core.display.set_webcam"),
                schema_version: CONTRACT_VERSION,
                idempotency_key: None,
                expected_revision: None,
                deadline_ms: Some(10),
                payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: false }),
                lease: None,
            })
            .unwrap(),
            ":1.56",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        )
        .unwrap();
    let journal_before_expired = mock.journal().len();
    let expired_dto = backend
        .facade()
        .execute_envelope_with_deadline(env, Some(10_000_000_000));
    assert!(matches!(
        expired_dto.outcome,
        ActionOutcome::CancelledBeforeExecution
    ));
    assert_eq!(
        mock.journal().len(),
        journal_before_expired,
        "expired deadline must not dispatch any hardware writes"
    );

    // #55 assertion: temporary profile TTL expiry restores base profile in StateStore.
    let temp_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(ucc_contracts::LeaseSpec {
            scope: ucc_contracts::LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
        }),
    })
    .unwrap();
    let temp_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &temp_req,
        ":1.55",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(temp_resp.outcome, ActionOutcome::Applied { .. }),
        "temp_resp={temp_resp:?}"
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .snapshot()
            .desired
            .active_profile_id,
        ucc_config::PROFILE_ID_QUIET
    );
    clock.set_awake_now(11_000_000_000);
    let leases_after: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.55", Some(1000))).unwrap();
    assert!(leases_after.leases.is_empty());
    // F-35: GetActiveLeasesJSON is strictly read-only on OffloadLane::Read; drive the
    // background lease reconciler explicitly in this unit test without a worker thread.
    backend.reconcile_expired_temp_profile_leases();
    assert_ne!(
        backend
            .facade()
            .state_store()
            .snapshot()
            .desired
            .active_profile_id,
        ucc_config::PROFILE_ID_QUIET,
        "expired temp profile lease must not leave temp profile selected"
    );

    // #58 assertion: field-scoped front-lightbar and lid-logo saves preserve each other's changes.
    assert!(backend.set_lightbar_settings_json(r#"{"managed":true}"#));
    assert!(backend.set_lightbar_settings_json(
        r#"{"lid_logo":{"enabled":true,"brightness":80,"color":[10,20,30]}}"#
    ));
    let lb_after: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json()).unwrap();
    assert_eq!(
        lb_after["managed"], true,
        "logo-only save must preserve managed=true"
    );
    assert_eq!(lb_after["lid_logo"]["enabled"], true);
    assert_eq!(lb_after["lid_logo"]["brightness"], 80);

    // #52 assertion: Unsupported/unavailable platform must NOT report Claimed or healthy EC.
    let unavail_caps = PlatformCapabilities {
        backend: PlatformBackendKind::Unsupported,
        ..Default::default()
    };
    let mock_unavail = Arc::new(MockPlatformBackend::new(unavail_caps));
    let unavail_backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock_unavail),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    unavail_backend.facade().mark_running(false);
    let diag: GetDiagnosticsResponseDto =
        serde_json::from_str(&unavail_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag.ownership, OwnershipState::Free);
    assert_eq!(
        diag.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_ne!(diag.transition_status, "converged");
}

#[test]
fn issue_64_startup_suspend_and_emergency_handoff_disable_pwup_without_duplicates() {
    use ucc_hardware::{MockPlatformBackend, PlatformWrite};

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    // Still in Starting phase (before activate_hardware / mark_running).
    backend.set_cooler_connected_state(true);
    mock.clear_journal();

    backend.on_system_suspend();
    let pwup_offs = mock
        .journal()
        .iter()
        .filter(|w| {
            matches!(
                w,
                PlatformWrite::SetPwup {
                    enable: false,
                    level: 0
                }
            )
        })
        .count();
    assert_eq!(
        pwup_offs, 1,
        "startup-phase suspend must execute PWUP off exactly once"
    );

    // Emergency handoff in Starting phase must also execute P0 handoff once without blocking.
    mock.clear_journal();
    backend.emergency_ec_handoff();
    let emerg_pwup_offs = mock
        .journal()
        .iter()
        .filter(|w| {
            matches!(
                w,
                PlatformWrite::SetPwup {
                    enable: false,
                    level: 0
                }
            )
        })
        .count();
    assert_eq!(
        emerg_pwup_offs, 1,
        "emergency_ec_handoff during Starting must execute PWUP off once"
    );
}

#[test]
fn issue_65_same_edid_different_live_gpu_modes_and_issue_58_reverse_merge() {
    use ucc_hardware::{MockPlatformBackend, PlatformBackendKind};

    let tmp = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities {
        backend: PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let mock = Arc::new(MockPlatformBackend::new(caps));
    let sysfs = Arc::new(MockSysfs::new());

    // Build a real 256-byte binary EDID (128-byte base + 128-byte DisplayID 1.3 extension)
    // encoding 2560x1600 at 300 Hz, 240 Hz, and 60 Hz.
    let mut edid = vec![0u8; 256];
    edid[126] = 1; // 1 extension block
    let blk = &mut edid[128..256];
    blk[0] = 0x70; // DisplayID extension tag
    blk[1] = 0x12; // version 1.2/1.3
    blk[2] = 63; // payload length: 3-byte header + 3 * 20-byte Type I DTDs
    blk[5] = 0x03; // Type I Detailed Timing (10 kHz units)
    blk[7] = 60; // 3 * 20 bytes
    let encode_dtd = |dst: &mut [u8], hz: u32| {
        // h_total = 2560 + 80 = 2640, v_total = 1600 + 50 = 1650 -> total = 4_356_000 px
        let pclk_10khz = (4_356_000u64 * u64::from(hz) / 10_000) as u32;
        let pclk_raw = pclk_10khz - 1;
        dst[0] = (pclk_raw & 0xff) as u8;
        dst[1] = ((pclk_raw >> 8) & 0xff) as u8;
        dst[2] = ((pclk_raw >> 16) & 0xff) as u8;
        dst[4..6].copy_from_slice(&(2560u16 - 1).to_le_bytes());
        dst[6..8].copy_from_slice(&(80u16 - 1).to_le_bytes());
        dst[12..14].copy_from_slice(&(1600u16 - 1).to_le_bytes());
        dst[14..16].copy_from_slice(&(50u16 - 1).to_le_bytes());
    };
    encode_dtd(&mut blk[8..28], 300);
    encode_dtd(&mut blk[28..48], 240);
    encode_dtd(&mut blk[48..68], 60);

    // Competing disabled connector `card0-eDP-1` must NOT shadow enabled `card1-eDP-2`.
    let drm_disabled = tmp.path().join("sys/class/drm/card0-eDP-1");
    sysfs.set_file(drm_disabled.join("status"), "connected\n");
    sysfs.set_file(drm_disabled.join("enabled"), "disabled\n");
    sysfs.set_file(drm_disabled.join("modes"), "1920x1080\n");

    let drm_edp = tmp.path().join("sys/class/drm/card1-eDP-2");
    std::fs::create_dir_all(&drm_edp).unwrap();
    std::fs::write(drm_edp.join("edid"), &edid).unwrap();
    sysfs.set_file(drm_edp.join("status"), "connected\n");
    sysfs.set_file(drm_edp.join("enabled"), "enabled\n");
    sysfs.set_file(drm_edp.join("modes"), "2560x1600\n");

    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::clone(&sysfs),
        Arc::new(MockClock::new()),
    );
    backend.facade().mark_running(false);

    // 1. MSHybrid: same EDID (with 300/240/60) on disk, live compositor exposes 240/60 (filtering out 300 Hz).
    let comp_path = tmp.path().join("run/ucc/compositor_modes.json");
    sysfs.set_file(
        &comp_path,
        r#"[{"name":"eDP-2","width":2560,"height":1600,"refreshRate":240.00,"availableModes":["2560x1600@240.00Hz","2560x1600@60.00Hz"]}]"#,
    );
    let mshybrid: serde_json::Value =
        serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert_eq!(mshybrid["modeSource"], "compositor");
    assert_eq!(mshybrid["displayModes"][0]["xResolution"], 2560);
    assert_eq!(
        mshybrid["displayModes"][0]["refreshRates"],
        serde_json::json!([240, 60])
    );
    assert_eq!(
        mshybrid["activeMode"]["refreshRates"],
        serde_json::json!([240])
    );

    // 2. dGPU-only: same EDID on disk, live compositor exposes 300/240/60 with 300 Hz active.
    sysfs.set_file(
        &comp_path,
        r#"[{"name":"eDP-2","width":2560,"height":1600,"refreshRate":300.00,"availableModes":["2560x1600@300.00Hz","2560x1600@240.00Hz","2560x1600@60.00Hz"]}]"#,
    );
    let dgpu: serde_json::Value = serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert_eq!(dgpu["modeSource"], "compositor");
    assert_eq!(
        dgpu["displayModes"][0]["refreshRates"],
        serde_json::json!([300, 240, 60])
    );
    assert_eq!(dgpu["activeMode"]["refreshRates"], serde_json::json!([300]));

    // 3. EDID fallback: when compositor_modes.json is absent/empty, real binary EDID supplies 300/240/60.
    sysfs.set_file(&comp_path, "[]");
    let edid_fb: serde_json::Value =
        serde_json::from_str(&backend.get_display_modes_json()).unwrap();
    assert_eq!(edid_fb["modeSource"], "edid_fallback");
    assert_eq!(
        edid_fb["displayModes"][0]["refreshRates"],
        serde_json::json!([300, 240, 60])
    );

    // #58 reverse direction: logo-only save followed by front-only save preserves lid_logo + color + settings.json,
    // and invalid payloads are rejected without clobbering saved state.
    assert!(backend.set_lightbar_settings_json(
        r#"{"lid_logo":{"enabled":true,"brightness":75,"color":[1,2,3]}}"#
    ));
    assert!(backend.set_lightbar_settings_json(r#"{"managed":true,"silent_mode":true}"#));
    assert!(!backend.set_lightbar_settings_json("not-valid-json"));
    assert!(!backend.set_lightbar_settings_json("[]"));
    let lb: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json()).unwrap();
    assert_eq!(lb["managed"], true);
    assert_eq!(lb["silent_mode"], true);
    assert_eq!(lb["lid_logo"]["enabled"], true);
    assert_eq!(lb["lid_logo"]["brightness"], 75);
    assert_eq!(lb["lid_logo"]["color"], serde_json::json!([1, 2, 3]));
    let persisted: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(persisted["lightbar"]["managed"], true);
    assert_eq!(persisted["lightbar"]["silent_mode"], true);
    assert_eq!(persisted["lightbar"]["lid_logo"]["enabled"], true);
    assert_eq!(persisted["lightbar"]["lid_logo"]["brightness"], 75);
    assert_eq!(
        persisted["lightbar"]["lid_logo"]["color"],
        serde_json::json!([1, 2, 3])
    );
}

#[test]
fn issue_64_p0_triad_running_dedup_and_handoff_idempotency() {
    use ucc_hardware::PlatformWrite;

    let tmp = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    caps.device.fan_control = true;
    caps.device.water_cooler_supported = true;
    let mock = Arc::new(MockPlatformBackend::new(caps.clone()));
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );

    // Running deduplication: repeated mark_running(false) does NOT bump published_revision.
    backend.facade().mark_running(false);
    let rev_after_first = backend.facade().state_store().snapshot().published_revision;
    backend.facade().mark_running(false);
    assert_eq!(
        backend.facade().state_store().snapshot().published_revision,
        rev_after_first,
        "duplicate mark_running(false) must be deduplicated without bumping revision"
    );
    assert!(backend.facade().allows_mutation());

    // P0-1: PrepareForSleep + Resume round-trip succeeds and restores Running.
    backend.on_system_suspend();
    assert!(!backend.facade().allows_mutation());
    backend.on_system_resume();
    assert!(backend.facade().allows_mutation());

    // P0-2: emergency_ec_handoff writes full P0 triad once; second call performs 0 hardware writes.
    let before_handoff = mock.journal().len();
    backend.emergency_ec_handoff();
    let after_first_handoff = mock.journal();
    let handoff_writes = &after_first_handoff[before_handoff..];
    assert!(
        handoff_writes
            .iter()
            .any(|w| matches!(w, PlatformWrite::SetModeEnable(false))),
        "emergency_ec_handoff must write SetModeEnable(false): {handoff_writes:?}"
    );
    assert!(
        handoff_writes
            .iter()
            .any(|w| matches!(w, PlatformWrite::SetFansAuto)),
        "emergency_ec_handoff must write SetFansAuto: {handoff_writes:?}"
    );
    assert!(
        handoff_writes
            .iter()
            .any(|w| matches!(w, PlatformWrite::SetPwup { enable: false, .. })),
        "emergency_ec_handoff must write SetPwup(false): {handoff_writes:?}"
    );
    let len_after_first = after_first_handoff.len();
    backend.emergency_ec_handoff();
    assert_eq!(
        mock.journal().len(),
        len_after_first,
        "second emergency_ec_handoff must be an idempotent no-op"
    );

    // P0-3: shutdown() on a fresh Running backend executes P0 triad and fences mutations.
    let tmp2 = tempfile::tempdir().unwrap();
    let mock2 = Arc::new(MockPlatformBackend::new(caps));
    let backend2 = make_test_backend_with_sysfs(
        tmp2.path(),
        Arc::clone(&mock2),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    backend2.facade().mark_running(false);
    assert!(backend2.facade().allows_mutation());
    let before_sd = mock2.journal().len();
    backend2.shutdown();
    assert!(!backend2.facade().allows_mutation());
    let sd_writes = &mock2.journal()[before_sd..];
    assert!(sd_writes
        .iter()
        .any(|w| matches!(w, PlatformWrite::SetModeEnable(false))));
    assert!(sd_writes
        .iter()
        .any(|w| matches!(w, PlatformWrite::SetFansAuto)));
    assert!(sd_writes
        .iter()
        .any(|w| matches!(w, PlatformWrite::SetPwup { enable: false, .. })));
}

#[test]
fn issue_57_systemd_unit_grants_var_lib_ucc_and_journal_writes() {
    use ucc_hardware::{MockPlatformBackend, PlatformCapabilities};

    // 1. Verify uccd/uccd.service allows persistent /var/lib/ucc writes under ProtectSystem=strict.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let unit_path = manifest_dir.join("../../uccd/uccd.service");
    let unit = std::fs::read_to_string(&unit_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", unit_path.display()));
    let mut in_service = false;
    let service_lines: Vec<&str> = unit
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with(';'))
        .filter(|l| {
            if l.starts_with('[') && l.ends_with(']') {
                in_service = *l == "[Service]";
                false
            } else {
                in_service
            }
        })
        .collect();
    assert!(
        service_lines.contains(&"ProtectSystem=strict"),
        "uccd.service [Service] should keep ProtectSystem=strict hardening"
    );
    assert!(
        service_lines.contains(&"StateDirectory=ucc"),
        "uccd.service [Service] must declare StateDirectory=ucc for /var/lib/ucc (#57)"
    );
    assert!(
        service_lines.contains(&"StateDirectoryMode=0700"),
        "uccd.service [Service] must protect /var/lib/ucc with mode 0700 (#57)"
    );
    assert!(
        service_lines.iter().any(|l| {
            l.strip_prefix("ReadWritePaths=")
                .is_some_and(|rhs| rhs.split_whitespace().any(|tok| tok == "/var/lib/ucc"))
        }),
        "uccd.service [Service] ReadWritePaths must include exact token /var/lib/ucc (#57)"
    );
    let nix_path = manifest_dir.join("../../nix/nixos-module.nix");
    let nix = std::fs::read_to_string(&nix_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", nix_path.display()));
    let uccd_nix_block = nix
        .split_once("systemd.services.uccd =")
        .expect("nix/nixos-module.nix must define systemd.services.uccd =")
        .1
        .split_once("systemd.services.uccd-sleep")
        .expect("nix/nixos-module.nix must define systemd.services.uccd-sleep after uccd")
        .0;
    let nix_lines: Vec<&str> = uccd_nix_block
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .collect();
    assert!(
        nix_lines.contains(&r#"ProtectSystem = "strict";"#),
        "nix/nixos-module.nix uccd service must keep ProtectSystem = strict (#57)"
    );
    assert!(
        nix_lines.contains(&r#"StateDirectory = "ucc";"#),
        "nix/nixos-module.nix uccd service must declare StateDirectory = ucc (#57)"
    );
    assert!(
        nix_lines.contains(&r#"StateDirectoryMode = "0700";"#),
        "nix/nixos-module.nix uccd service must declare StateDirectoryMode = 0700 (#57)"
    );
    let rw_idx = nix_lines
        .iter()
        .position(|l| l.starts_with("ReadWritePaths = ["))
        .expect("nix/nixos-module.nix uccd service must define ReadWritePaths");
    let rw_end = nix_lines[rw_idx..]
        .iter()
        .position(|l| l.contains("];"))
        .expect("nix/nixos-module.nix ReadWritePaths must terminate with ];");
    assert!(
        nix_lines[rw_idx..=rw_idx + rw_end].contains(&r#""/var/lib/ucc""#),
        "nix/nixos-module.nix uccd ReadWritePaths must include /var/lib/ucc (#57)"
    );

    // 2. Verify live profile apply writes a clean durable record to var/lib/ucc/tx_journal.json.
    let tmp = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let mock = Arc::new(MockPlatformBackend::new(caps));
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    backend.facade().mark_running(false);
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_QUIET));

    let journal_path = tmp.path().join("var/lib/ucc/tx_journal.json");
    assert!(
        journal_path.exists(),
        "live profile apply must create persistent var/lib/ucc/tx_journal.json"
    );
    let replay = ucc_daemon_core::TxJournal::new(journal_path.clone())
        .replay_and_recover()
        .expect("durable journal must replay cleanly");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "committed profile transaction must leave zero unresolved journal tx_ids"
    );
    assert!(replay.max_tx_id >= 1);

    // 3. Verify clean-startup compaction truncates a >= MAX_JOURNAL_BYTES/2 clean journal to 0 bytes
    //    while preserving unresolved journals untouched.
    let compact_tmp = tempfile::tempdir().unwrap();
    let big_journal_path = compact_tmp.path().join("var/lib/ucc/tx_journal.json");
    std::fs::create_dir_all(big_journal_path.parent().unwrap()).unwrap();
    // Build a single checksum-valid committed 2-record transaction >= MAX_JOURNAL_BYTES/2
    // (avoids ~8,400 redundant JSON parses per replay in debug test builds while exercising the
    // exact same streaming read, checksum, and size-threshold compaction paths).
    let pad = "x".repeat(ucc_daemon_core::MAX_JOURNAL_BYTES / 8 + 512);
    let big_not_started = ucc_contracts::JournalEntry {
        op_id: ucc_contracts::OpId(1),
        resource: ucc_contracts::ResourceKey::new("profile:office".to_string()),
        expected_resource_rev: 1,
        baseline_value: ucc_contracts::ResourceValue::Text(pad.clone()),
        target_value: ucc_contracts::ResourceValue::Text(pad.clone()),
        state: ucc_contracts::WriteState::NotStarted,
    };
    let mut big_committed = big_not_started.clone();
    big_committed.state = ucc_contracts::WriteState::ConfirmedApplied;
    ucc_daemon_core::TxJournal::new(big_journal_path.clone())
        .append_durable_batch(1, &[big_not_started, big_committed])
        .expect("seeding >= MAX_JOURNAL_BYTES/2 clean journal must succeed");
    let big_buf = std::fs::read(&big_journal_path).unwrap();
    assert!(
        std::fs::metadata(&big_journal_path).unwrap().len() as usize
            >= ucc_daemon_core::MAX_JOURNAL_BYTES / 2
    );
    let _compacted_backend = make_test_backend_with_sysfs(
        compact_tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    assert_eq!(
        std::fs::metadata(&big_journal_path).unwrap().len(),
        0,
        "clean startup must compact >= MAX_JOURNAL_BYTES/2 journal with zero unresolved tx_ids"
    );

    // 4. Unresolved >= MAX_JOURNAL_BYTES/2 journal must NOT be compacted on startup and must block mutations.
    let torn_tmp = tempfile::tempdir().unwrap();
    let torn_journal_path = torn_tmp.path().join("var/lib/ucc/tx_journal.json");
    std::fs::create_dir_all(torn_journal_path.parent().unwrap()).unwrap();
    std::fs::write(&torn_journal_path, &big_buf).unwrap();
    let torn_journal = ucc_daemon_core::TxJournal::new(torn_journal_path.clone());
    // Append a checksum-valid unmatched NotStarted record so replay returns Ok with unresolved_tx_ids == [999999].
    let unresolved_entry = ucc_contracts::JournalEntry {
        op_id: ucc_contracts::OpId(1),
        resource: ucc_contracts::ResourceKey::new(format!(
            "profile:{}",
            ucc_config::PROFILE_ID_OFFICE
        )),
        expected_resource_rev: 1,
        baseline_value: ucc_contracts::ResourceValue::Text(
            ucc_config::PROFILE_ID_QUIET.to_string(),
        ),
        target_value: ucc_contracts::ResourceValue::Text(ucc_config::PROFILE_ID_OFFICE.to_string()),
        state: ucc_contracts::WriteState::NotStarted,
    };
    torn_journal
        .append_durable(999999, &unresolved_entry)
        .expect("appending checksum-valid unmatched NotStarted entry must succeed");
    let torn_replay = torn_journal
        .replay_and_recover()
        .expect("torn journal with valid checksums must replay as Ok(report), not checksum Err");
    assert_eq!(
        torn_replay.unresolved_tx_ids,
        vec![999999],
        "replay must report tx_id 999999 as unresolved"
    );
    let torn_len_before = std::fs::metadata(&torn_journal_path).unwrap().len();
    let torn_backend = make_test_backend_with_sysfs(
        torn_tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    assert_eq!(
        std::fs::metadata(&torn_journal_path).unwrap().len(),
        torn_len_before,
        "startup must NOT compact a journal containing unresolved transactions"
    );
    assert!(
        torn_backend.facade().is_profile_journal_blocked(),
        "unresolved >= MAX_JOURNAL_BYTES/2 journal must keep profile mutations blocked"
    );

    // 5. Runtime compaction in DurableProfileJournalGuard::finish compacts a >= MAX_JOURNAL_BYTES/2
    //    clean journal after a live set_active_profile commit.
    std::fs::write(&big_journal_path, &big_buf).unwrap();
    _compacted_backend.facade().mark_running(false);
    assert!(_compacted_backend.set_active_profile(ucc_config::PROFILE_ID_OFFICE));
    assert_eq!(
        std::fs::metadata(&big_journal_path).unwrap().len(),
        0,
        "runtime DurableProfileJournalGuard::finish must compact clean journal >= MAX_JOURNAL_BYTES/2"
    );
}

#[test]
fn issue_35_m16_set_mux_boot_mode_routes_all_three_modes() {
    use std::sync::Mutex;
    use ucc_contracts::{ActionErrorCode, ActionOutcome};
    use ucc_hardware::{
        MockPlatformBackend, MuxBootMode, PlatformBackend, PlatformCapabilities, PlatformError,
    };

    struct MuxRecordingPlatform {
        inner: MockPlatformBackend,
        mux_writes: Mutex<Vec<MuxBootMode>>,
        fail_mux: std::sync::atomic::AtomicBool,
    }
    impl PlatformBackend for MuxRecordingPlatform {
        fn kind(&self) -> ucc_hardware::PlatformBackendKind {
            self.inner.kind()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(idx)
        }
        fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(idx)
        }
        fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(idx, watts)
        }
        fn set_perf_profile(&self, profile: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn set_mux_boot_mode(&self, mode: MuxBootMode) -> Result<(), PlatformError> {
            if self.fail_mux.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(PlatformError::Io {
                    context: "mux",
                    source: std::io::Error::other("injected mux write fault"),
                });
            }
            self.mux_writes.lock().unwrap().push(mode);
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let platform = Arc::new(MuxRecordingPlatform {
        inner: MockPlatformBackend::new(caps),
        mux_writes: Mutex::new(Vec::new()),
        fail_mux: std::sync::atomic::AtomicBool::new(false),
    });
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "TestMuxDevice".to_string(),
        platform: Arc::clone(&platform) as Arc<dyn PlatformBackend>,
        sysfs: Arc::new(MockSysfs::new()),
        lighting_transport: Arc::new(MockLightingTransport::new()),
        config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.path().join("sys"),
            tmp.path().join("proc"),
            default_process_runner(),
            tmp.path().join("bin"),
        ),
        lid_policy: Default::default(),
    })
    .with_clock(Arc::new(MockClock::new()));
    backend.facade().mark_running(false);

    // Control privilege must be denied with AuthDenied.
    let deny_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_mux_boot_mode"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetMuxBootMode { mode: 0 }),
        lease: None,
    })
    .unwrap();
    let deny_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &deny_req,
        ":1.35",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(
        deny_resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::AuthDenied
    ));
    assert!(
        platform.mux_writes.lock().unwrap().is_empty(),
        "AuthDenied SetMuxBootMode must perform zero hardware writes"
    );

    // Out-of-range mode must be rejected with ValidationError and zero hardware writes.
    let bad_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_mux_boot_mode"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetMuxBootMode { mode: 3 }),
        lease: None,
    })
    .unwrap();
    let bad_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &bad_req,
        ":1.35",
        Some(1000),
        PrivilegeLevel::ManageHardware,
        false,
    ))
    .unwrap();
    assert!(matches!(
        bad_resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ValidationError
    ));
    assert!(
        platform.mux_writes.lock().unwrap().is_empty(),
        "invalid SetMuxBootMode must perform zero hardware writes"
    );

    // All three supported modes (0 -> mshybrid, 1 -> dgpu_only, 2 -> igpu_only) must route to platform.
    for (mode, expected_str, expected_hw) in [
        (0u8, "mshybrid", MuxBootMode::MsHybrid),
        (1u8, "dgpu_only", MuxBootMode::DgpuOnly),
        (2u8, "igpu_only", MuxBootMode::IgpuOnly),
    ] {
        let req = serde_json::to_string(&ActionRequest {
            id: ActionId::new("core.display.set_mux_boot_mode"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetMuxBootMode { mode }),
            lease: None,
        })
        .unwrap();
        let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
            &req,
            ":1.35",
            Some(1000),
            PrivilegeLevel::ManageHardware,
            false,
        ))
        .unwrap();
        match resp.outcome {
            ActionOutcome::Applied { data, .. } => {
                assert_eq!(data["mode"], expected_str);
            }
            other => panic!("SetMuxBootMode({mode}) must apply cleanly, got {other:?}"),
        }
        assert_eq!(
            platform.mux_writes.lock().unwrap().last().copied(),
            Some(expected_hw),
            "SetMuxBootMode({mode}) must dispatch {expected_hw:?} to PlatformBackend"
        );
    }
    assert_eq!(
        platform.mux_writes.lock().unwrap().len(),
        3,
        "positive loop must perform exactly 3 hardware MUX writes"
    );

    // Hardware write failure must map cleanly to ActionErrorCode::HardwareUnavailable.
    platform
        .fail_mux
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let fail_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_mux_boot_mode"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetMuxBootMode { mode: 0 }),
        lease: None,
    })
    .unwrap();
    let fail_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &fail_req,
        ":1.35",
        Some(1000),
        PrivilegeLevel::ManageHardware,
        false,
    ))
    .unwrap();
    assert!(
        matches!(
            fail_resp.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ),
        "platform MUX write error must return HardwareUnavailable, got {fail_resp:?}"
    );
}

#[test]
fn issue_52_diagnostics_ec_ownership_matches_driver_and_deadman_health() {
    use ucc_contracts::OwnershipState;
    use ucc_hardware::{MockPlatformBackend, PlatformBackend, PlatformCapabilities};

    // 1. Unsupported platform: ownership=Free, domain_health.ec="unavailable", transition_status!="converged".
    let tmp_unsup = tempfile::tempdir().unwrap();
    let unsup_caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Unsupported,
        ..Default::default()
    };
    let unsup_backend = make_test_backend_with_sysfs(
        tmp_unsup.path(),
        Arc::new(MockPlatformBackend::new(unsup_caps)),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    // Use mark_running(false) to prove get_diagnostics_json itself rewrites converged -> unknown.
    unsup_backend.facade().mark_running(false);
    let diag_unsup: GetDiagnosticsResponseDto =
        serde_json::from_str(&unsup_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_unsup.ownership, OwnershipState::Free);
    assert_eq!(
        diag_unsup.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_ne!(diag_unsup.transition_status, "converged");

    // 2a. Uwcc with missing uwcc_info (None) must fail closed (agreeing with GetDriverHealthJSON).
    let tmp_none = tempfile::tempdir().unwrap();
    let mut uwcc_caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    uwcc_caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let none_backend = make_test_backend_with_sysfs(
        tmp_none.path(),
        Arc::new(MockPlatformBackend::new(uwcc_caps.clone())),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    none_backend.facade().mark_running(false);
    let diag_none: GetDiagnosticsResponseDto =
        serde_json::from_str(&none_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_none.ownership, OwnershipState::Free);
    assert_eq!(
        diag_none.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_ne!(diag_none.transition_status, "converged");

    // 2b. Uwcc with legacy/unverified uwcc_info (no UWCC_FLAG_HAS_DEADMAN_TOKEN): ownership=Free, ec="unavailable".
    let tmp_leg = tempfile::tempdir().unwrap();
    let legacy_info = ucc_hardware::uwcc::UwccInfo {
        api_version: ucc_hardware::uwcc::UWCC_API_VERSION,
        flags: ucc_hardware::uwcc::UWCC_FLAG_HAS_EC | ucc_hardware::uwcc::UWCC_FLAG_HAS_DEADMAN,
        ..Default::default()
    };
    let legacy_backend = make_test_backend_with_sysfs(
        tmp_leg.path(),
        Arc::new(MockPlatformBackend::new(uwcc_caps.clone())),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    )
    .with_uwcc_info(legacy_info);
    legacy_backend.facade().mark_running(false);
    let diag_leg: GetDiagnosticsResponseDto =
        serde_json::from_str(&legacy_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_leg.ownership, OwnershipState::Free);
    assert_eq!(
        diag_leg.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_ne!(diag_leg.transition_status, "converged");

    // 2c. WindowsWmi preview must fail closed on EC ownership (agreeing with GetDriverHealthJSON).
    let tmp_win = tempfile::tempdir().unwrap();
    let mut win_caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::WindowsWmi,
        ..Default::default()
    };
    win_caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let win_backend = make_test_backend_with_sysfs(
        tmp_win.path(),
        Arc::new(MockPlatformBackend::new(win_caps)),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    win_backend.facade().mark_running(false);
    let diag_win: GetDiagnosticsResponseDto =
        serde_json::from_str(&win_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_win.ownership, OwnershipState::Free);
    assert_eq!(
        diag_win.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_ne!(diag_win.transition_status, "converged");

    // 3. Uwcc with verified C03 EC + dead-man token:
    //    - BEFORE lease is claimed (readable EC in auto-fan mode): reports Free + ec="healthy" with 0 HW writes.
    //    - AFTER dead-man lease is claimed: reports Claimed + ec="healthy" with 0 HW writes.
    //    - AFTER driver/device becomes unavailable: reports Free + ec="unavailable" + transition_status!="converged".
    //    - AFTER on_system_suspend resets the lease: reports Free + ec="unavailable".
    let tmp_ok = tempfile::tempdir().unwrap();
    let verified_info = ucc_hardware::uwcc::UwccInfo {
        api_version: ucc_hardware::uwcc::UWCC_API_VERSION,
        flags: ucc_hardware::uwcc::UWCC_FLAG_HAS_EC
            | ucc_hardware::uwcc::UWCC_FLAG_HAS_DEADMAN_TOKEN,
        ..Default::default()
    };
    let ok_mock = Arc::new(MockPlatformBackend::new(uwcc_caps));
    ok_mock.set_fan_temp(0, 48);
    let ok_backend = make_test_backend_with_sysfs(
        tmp_ok.path(),
        Arc::clone(&ok_mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    )
    .with_uwcc_info(verified_info);
    // Readable EC without a protected dead-man lease (auto-fan mode): ownership is Free while
    // domain_health["ec"] reflects readable EC availability ("healthy"), and GetDiagnosticsJSON
    // performs zero hardware writes.
    ok_backend.activate_hardware();
    assert_eq!(ok_mock.read_fan_temp(0).ok(), Some(48));
    let writes_before_diag = ok_mock.journal().len();
    let diag_unclaimed: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert_eq!(
        ok_mock.journal().len(),
        writes_before_diag,
        "GetDiagnosticsJSON must remain strictly read-only"
    );
    assert_eq!(
        diag_unclaimed.ownership,
        OwnershipState::Free,
        "C03 driver without a claimed kernel dead-man lease must report Free, got {:?}",
        diag_unclaimed.ownership
    );
    assert_eq!(
        diag_unclaimed.domain_health.get("ec").map(String::as_str),
        Some("healthy"),
        "readable C03 EC in auto-fan mode without a dead-man lease must report ec=healthy"
    );

    // Once the kernel dead-man lease is claimed, diagnostics report Claimed + healthy (still read-only).
    ok_mock.set_mock_deadman_lease_claimed(true);
    let writes_before_claimed_diag = ok_mock.journal().len();
    let diag_ok: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert_eq!(
        ok_mock.journal().len(),
        writes_before_claimed_diag,
        "GetDiagnosticsJSON must remain strictly read-only"
    );
    assert!(
        matches!(diag_ok.ownership, OwnershipState::Claimed(_)),
        "verified live Uwcc EC with claimed lease must report Claimed ownership, got {:?}",
        diag_ok.ownership
    );
    assert_eq!(
        diag_ok.domain_health.get("ec").map(String::as_str),
        Some("healthy")
    );

    // If the underlying driver/device becomes unavailable, ownership drops to Free and ec="unavailable".
    ok_mock.set_available(false);
    let diag_dev_unavail: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_dev_unavail.ownership, OwnershipState::Free);
    assert_eq!(
        diag_dev_unavail.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_ne!(diag_dev_unavail.transition_status, "converged");
    ok_mock.set_available(true);

    // Suspend resets the dead-man lease and drops Claimed / healthy.
    ok_backend.on_system_suspend();
    assert!(
        !ok_mock.is_deadman_lease_claimed(),
        "on_system_suspend must call reset_deadman_lease()"
    );
    let diag_after_susp: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert!(
        !matches!(diag_after_susp.ownership, OwnershipState::Claimed(_)),
        "resetting dead-man lease on suspend must drop Claimed ownership, got {:?}",
        diag_after_susp.ownership
    );
    assert_eq!(
        diag_after_susp.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );

    // Resume with readable EC before lease re-claim reports Free + ec="healthy" until claimed.
    ok_backend.on_system_resume();
    let diag_resumed_unclaimed: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_resumed_unclaimed.ownership, OwnershipState::Free);
    assert_eq!(
        diag_resumed_unclaimed
            .domain_health
            .get("ec")
            .map(String::as_str),
        Some("healthy")
    );
    ok_mock.set_mock_deadman_lease_claimed(true);
    let diag_resumed: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert!(matches!(diag_resumed.ownership, OwnershipState::Claimed(_)));
    assert_eq!(
        diag_resumed.domain_health.get("ec").map(String::as_str),
        Some("healthy")
    );
    ok_backend.shutdown();
    assert!(
        !ok_mock.is_deadman_lease_claimed(),
        "shutdown() must call reset_deadman_lease()"
    );
    let diag_stopped: GetDiagnosticsResponseDto =
        serde_json::from_str(&ok_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_stopped.ownership, OwnershipState::Free);
    assert_eq!(
        diag_stopped.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );

    // 4. TuxedoIo reports Free (healthy when driver available, unavailable when absent) before
    //    activate_hardware(), and Claimed + healthy after activate_hardware().
    let tmp_tux = tempfile::tempdir().unwrap();
    let mut tux_caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::TuxedoIo,
        ..Default::default()
    };
    tux_caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let tux_mock = Arc::new(MockPlatformBackend::new(tux_caps));
    let tux_backend = make_test_backend_with_sysfs(
        tmp_tux.path(),
        Arc::clone(&tux_mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    tux_backend.facade().mark_running(false);
    let diag_tux_pre: GetDiagnosticsResponseDto =
        serde_json::from_str(&tux_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_tux_pre.ownership, OwnershipState::Free);
    assert_eq!(
        diag_tux_pre.domain_health.get("ec").map(String::as_str),
        Some("healthy")
    );
    tux_mock.set_available(false);
    let diag_tux_unavail: GetDiagnosticsResponseDto =
        serde_json::from_str(&tux_backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_tux_unavail.ownership, OwnershipState::Free);
    assert_eq!(
        diag_tux_unavail.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    tux_mock.set_available(true);
    tux_backend.activate_hardware();
    let diag_tux_post: GetDiagnosticsResponseDto =
        serde_json::from_str(&tux_backend.get_diagnostics_json()).unwrap();
    assert!(matches!(
        diag_tux_post.ownership,
        OwnershipState::Claimed(_)
    ));
    assert_eq!(
        diag_tux_post.domain_health.get("ec").map(String::as_str),
        Some("healthy")
    );
}

#[test]
fn issue_55_temp_profile_rollback_overlap_and_power_change_revocation() {
    use ucc_contracts::{ActionOutcome, LeaseScope, LeaseSpec};
    use ucc_hardware::MockPlatformBackend;

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let clock = Arc::new(MockClock::new());
    // Seed MockSysfs power_supply AC=1 so reconcile_power_state tracks a real AC -> Battery switch.
    let ac_dir = tmp.path().join("sys/class/power_supply/AC0");
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(ac_dir.join("type"), "Mains\n");
    sysfs.set_file(ac_dir.join("online"), "1\n");
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::clone(&sysfs),
        Arc::clone(&clock),
    );
    backend.facade().mark_running(false);
    backend.reconcile_power_state(true);
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_OFFICE));

    // Acquire Lease 1 (quiet, priority 5, explicit, revoke_on_power_state_change=true).
    let req1 = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
        }),
    })
    .unwrap();
    let resp1: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &req1,
        ":1.55a",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(resp1.outcome, ActionOutcome::Applied { .. }));

    // Acquire overlapping Lease 2 (high_performance, higher priority 10, session-bound).
    let req2 = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
        }),
    })
    .unwrap();
    let resp2: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &req2,
        ":1.55b",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(resp2.outcome, ActionOutcome::Applied { .. }));

    // Find Lease 2's ID and release it; overlapping Lease 1 (quiet) must become effective!
    let leases_dto: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.55b", Some(1001))).unwrap();
    let lease2_id = leases_dto
        .leases
        .iter()
        .find(|l| l.scope == LeaseScope::SessionBound)
        .expect("session-bound lease 2 must exist")
        .lease_id;
    let rel_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.lease.release"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::ReleaseLease {
            lease_id: lease2_id,
        }),
        lease: None,
    })
    .unwrap();
    let rel_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &rel_req,
        ":1.55b",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(rel_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        backend
            .facade()
            .state_store()
            .snapshot()
            .desired
            .active_profile_id,
        ucc_config::PROFILE_ID_QUIET,
        "releasing higher-priority lease must restore next eligible overlapping lease (quiet)"
    );

    // Real power-state change (AC -> Battery via reconcile_power_state) must revoke Lease 1
    // (revoke_on_power_state_change=true) and restore the battery base profile BEFORE any
    // get_active_leases_json() call.
    sysfs.set_file(ac_dir.join("online"), "0\n");
    backend.reconcile_power_state(false);
    assert!(
        backend
            .facade()
            .active_temp_profile_lease_target()
            .is_none(),
        "real AC->Battery reconcile_power_state must revoke power-state-bound TempProfile lease"
    );
    assert_ne!(
        backend
            .facade()
            .state_store()
            .snapshot()
            .desired
            .active_profile_id,
        ucc_config::PROFILE_ID_QUIET,
        "power-state change must roll back expired/revoked quiet temp profile"
    );
    let leases_after_power: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.55a", Some(1000))).unwrap();
    assert!(leases_after_power.leases.is_empty());

    // Resume-time lease expiry: acquire a short-TTL TempProfile lease (quiet, distinct from base),
    // suspend, advance clock past TTL, and verify on_system_resume() revokes it and restores base.
    let short_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(1_000),
        }),
    })
    .unwrap();
    let short_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &short_req,
        ":1.55c",
        Some(1002),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(short_resp.outcome, ActionOutcome::Applied { .. }));
    let mut susp_rx = backend.facade().event_bus().subscribe_state();
    backend.on_system_suspend();
    // Two-phase suspend must NOT emit premature ProfileApplied before resume hardware rollback.
    let mut saw_susp_applied = false;
    while let Ok(ev) = susp_rx.try_recv() {
        if matches!(ev, ucc_contracts::SystemEvent::ProfileApplied { .. }) {
            saw_susp_applied = true;
        }
    }
    assert!(
        !saw_susp_applied,
        "on_system_suspend must not emit premature SystemEvent::ProfileApplied"
    );
    clock.advance(std::time::Duration::from_secs(5));
    let hw_writes_before_resume = mock.journal().len();
    let resume_epoch = backend.begin_sleep_epoch();
    backend.on_system_resume_epoch(resume_epoch);
    assert!(
        mock.journal().len() > hw_writes_before_resume,
        "on_system_resume_epoch must actually dispatch hardware profile restoration writes"
    );
    // Assert StateStore and active_temp_profile_lease_target BEFORE calling get_active_leases_json
    // (which itself triggers reconcile_expired_temp_profile_leases).
    assert!(
        backend
            .facade()
            .active_temp_profile_lease_target()
            .is_none(),
        "on_system_resume must expire and revoke due TempProfile leases before mark_running"
    );
    let snap_after_resume = backend.facade().state_store().snapshot();
    assert_ne!(
        snap_after_resume.desired.active_profile_id,
        ucc_config::PROFILE_ID_QUIET,
        "on_system_resume must restore base profile after temp-profile lease expiry"
    );
    assert!(
        !snap_after_resume.applied.mode_reapply_pending,
        "on_system_resume rollback must succeed cleanly without leaving mode_reapply_pending"
    );
    let leases_after_resume: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.55c", Some(1002))).unwrap();
    assert!(leases_after_resume.leases.is_empty());

    // Failed rollback must NOT emit ProfileApplied, must leave temp profile active in StateStore
    // with mode_reapply_pending=true, and MUST retry and succeed once the hardware fault clears.
    let retry_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: ucc_config::PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
        }),
    })
    .unwrap();
    let retry_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &retry_req,
        ":1.55d",
        Some(1003),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(retry_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        backend
            .facade()
            .state_store()
            .snapshot()
            .desired
            .active_profile_id,
        ucc_config::PROFILE_ID_QUIET
    );

    let mut state_rx = backend.facade().event_bus().subscribe_state();
    clock.advance(std::time::Duration::from_secs(5));
    mock.set_fail_writes(true);
    backend.reconcile_expired_temp_profile_leases();

    // No ProfileApplied event may be emitted when hardware rollback failed.
    let mut saw_profile_applied = false;
    while let Ok(ev) = state_rx.try_recv() {
        if matches!(ev, ucc_contracts::SystemEvent::ProfileApplied { .. }) {
            saw_profile_applied = true;
        }
    }
    assert!(
        !saw_profile_applied,
        "failed rollback must NOT emit SystemEvent::ProfileApplied"
    );
    let snap_failed = backend.facade().state_store().snapshot();
    assert_eq!(
        snap_failed.desired.active_profile_id,
        ucc_config::PROFILE_ID_QUIET,
        "temp profile must remain active in StateStore when hardware rollback fails"
    );
    assert!(
        snap_failed.applied.mode_reapply_pending,
        "failed rollback must set mode_reapply_pending"
    );

    // Clear hardware fault and trigger next reconciliation tick -> rollback must retry & succeed!
    mock.set_fail_writes(false);
    backend.reconcile_expired_temp_profile_leases();
    let mut saw_retry_applied = false;
    while let Ok(ev) = state_rx.try_recv() {
        if matches!(ev, ucc_contracts::SystemEvent::ProfileApplied { .. }) {
            saw_retry_applied = true;
        }
    }
    assert!(
        saw_retry_applied,
        "successful retry after fault clearance must emit SystemEvent::ProfileApplied"
    );
    let snap_recovered = backend.facade().state_store().snapshot();
    assert_ne!(
        snap_recovered.desired.active_profile_id,
        ucc_config::PROFILE_ID_QUIET,
        "retry after fault clearance must restore base profile"
    );
    assert!(
        !snap_recovered.applied.mode_reapply_pending,
        "successful rollback retry must clear mode_reapply_pending"
    );
}

#[test]
fn issue_56_unified_ingress_deadline_propagates_to_execution() {
    use std::time::Duration;
    use ucc_contracts::ActionOutcome;
    use ucc_hardware::{MockPlatformBackend, PlatformCapabilities};

    let tmp = tempfile::tempdir().unwrap();
    let mut caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    caps.device.webcam_switch = true;
    let mock = Arc::new(MockPlatformBackend::new(caps));
    let clock = Arc::new(MockClock::new());
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::clone(&clock),
    );
    backend.facade().mark_running(false);

    // Request carries a generous 5000 ms deadline_ms in JSON, but ingress remaining_budget is 0ms
    // (simulating full budget exhaustion during auth/offload queueing). Backend must cancel before
    // execution with 0 hardware writes instead of re-anchoring a fresh 5000 ms window.
    let req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_webcam"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: Some(5_000),
        payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: false }),
        lease: None,
    })
    .unwrap();
    let before = mock.journal().len();
    let resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_remaining_budget(
            &req,
            ":1.56",
            Some(1000),
            PrivilegeLevel::Control,
            false,
            Some(Duration::ZERO),
        ))
        .unwrap();
    assert!(
        matches!(resp.outcome, ActionOutcome::CancelledBeforeExecution),
        "exhausted ingress remaining_budget must cancel before execution, got {resp:?}"
    );
    assert_eq!(
        mock.journal().len(),
        before,
        "cancelled action must perform zero hardware writes"
    );

    // Non-zero remaining_budget allows execution normally.
    let ok_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_remaining_budget(
            &req,
            ":1.56",
            Some(1000),
            PrivilegeLevel::Control,
            false,
            Some(Duration::from_millis(250)),
        ))
        .unwrap();
    assert!(
        matches!(ok_resp.outcome, ActionOutcome::Applied { .. }),
        "non-expired remaining_budget must apply normally, got {ok_resp:?}"
    );

    // 10 ms ingress deadline anchored at t0; when monotonic clock advances to t0 + 11 ms
    // before backend execution, the backend must NOT re-anchor remaining_budget to a fresh
    // window and must NOT mutate webcam hardware.
    let short_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.display.set_webcam"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: Some(10),
        payload: ActionPayload::Core(CoreCommand::SetWebcam { enabled: true }),
        lease: None,
    })
    .unwrap();
    let ingress_t0 = ucc_hardware::Clock::now(clock.as_ref());
    let abs_deadline = ingress_t0 + Duration::from_millis(10);
    // Advance clock to 11 ms past ingress (past the 10 ms deadline).
    clock.advance(Duration::from_millis(11));
    let writes_before_11ms = mock.journal().len();
    let late_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json_with_deadline(
            &short_req,
            ":1.56-ipc",
            Some(1000),
            PrivilegeLevel::Control,
            true,
            Some(abs_deadline),
            Some(Duration::from_millis(2)),
        ))
        .unwrap();
    assert!(
        matches!(
            late_resp.outcome,
            ActionOutcome::CancelledBeforeExecution
                | ActionOutcome::Rejected(ucc_contracts::ActionError {
                    code: ucc_contracts::ActionErrorCode::DeadlineExceeded,
                    ..
                })
        ),
        "10 ms deadline expired at 11 ms must not execute, got {late_resp:?}"
    );
    assert_eq!(
        mock.journal().len(),
        writes_before_11ms,
        "expired 10 ms command at 11 ms must perform zero webcam hardware writes"
    );

    // End-to-end IPC dispatch path: anchor 10 ms deadline via ucc_dbus::ipc::dispatch_json_rpc_with_identity_and_clock
    // with a shared MonotonicClock that advances to 11 ms between ingress and backend execution,
    // verifying neither transport nor backend re-anchors the window and webcam stays untouched.
    // Advance 5 ms at ipc.rs remaining_budget check (so ipc.rs DOES forward deadline + 5 ms to
    // backend.execute_action_json_with_deadline), then advance another 6 ms (11 ms total) so
    // backend rejects at its entry/pre-hardware gate without re-anchoring and with 0 webcam writes.
    struct TwoStepIpcClock {
        inner: Arc<MockClock>,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl ucc_dbus::MonotonicClock for TwoStepIpcClock {
        fn now(&self) -> std::time::Instant {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 1 {
                // First call was ingress_now (t0); second call in ipc.rs leaves 5 ms remaining,
                // then immediately advance +6 ms (to t0 + 11 ms) before backend reads self.clock.now().
                self.inner.advance(Duration::from_millis(5));
                let t5 = ucc_hardware::Clock::now(self.inner.as_ref());
                self.inner.advance(Duration::from_millis(6));
                return t5;
            }
            ucc_hardware::Clock::now(self.inner.as_ref())
        }
    }
    let ipc_clock = TwoStepIpcClock {
        inner: Arc::clone(&clock),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let ipc_req = ucc_dbus::ipc::IpcRequest {
        id: 56,
        method: "ExecuteActionJSON".to_string(),
        params: serde_json::json!({ "request_json": short_req }),
    };
    let caller = ucc_dbus::ipc::CallerIdentity::privileged("S-1-5-21-56");
    let writes_before_ipc = mock.journal().len();
    let ipc_resp = ucc_dbus::ipc::dispatch_json_rpc_with_identity_and_clock(
        &backend,
        &ipc_req,
        &caller,
        &ipc_clock,
        ucc_dbus::MonotonicClock::now(&ipc_clock),
    );
    let ipc_json = ipc_resp
        .result
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("IPC response must contain ExecuteActionResponseDto JSON");
    let ipc_dto: ExecuteActionResponseDto = serde_json::from_str(ipc_json).unwrap();
    assert!(
        matches!(
            ipc_dto.outcome,
            ActionOutcome::CancelledBeforeExecution
                | ActionOutcome::Rejected(ucc_contracts::ActionError {
                    code: ucc_contracts::ActionErrorCode::DeadlineExceeded,
                    ..
                })
        ),
        "IPC->backend 10 ms deadline expired at 11 ms must cancel before hardware, got {ipc_dto:?}"
    );
    assert_eq!(
        mock.journal().len(),
        writes_before_ipc,
        "IPC-expired 10 ms command must perform zero webcam hardware writes"
    );

    // Positive IPC dispatch with non-expired 10 ms budget applies cleanly.
    struct StaticIpcClock(Arc<MockClock>);
    impl ucc_dbus::MonotonicClock for StaticIpcClock {
        fn now(&self) -> std::time::Instant {
            ucc_hardware::Clock::now(self.0.as_ref())
        }
    }
    let ok_ipc_clock = StaticIpcClock(Arc::clone(&clock));
    let ok_ipc_resp = ucc_dbus::ipc::dispatch_json_rpc_with_identity_and_clock(
        &backend,
        &ipc_req,
        &caller,
        &ok_ipc_clock,
        ucc_dbus::MonotonicClock::now(&ok_ipc_clock),
    );
    let ok_ipc_dto: ExecuteActionResponseDto = serde_json::from_str(
        ok_ipc_resp
            .result
            .as_ref()
            .and_then(|v| v.as_str())
            .unwrap(),
    )
    .unwrap();
    assert!(
        matches!(ok_ipc_dto.outcome, ActionOutcome::Applied { .. }),
        "non-expired IPC ExecuteActionJSON must apply cleanly, got {ok_ipc_dto:?}"
    );
}

#[test]
fn issue_57_terminal_journal_failure_after_hw_write_suppresses_commit_and_blocks_mutations() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use ucc_hardware::Sysfs;
    use uccd::backend::DbusSignalEvent;

    struct HookedSysfs {
        inner: Arc<MockSysfs>,
        journal: Mutex<Option<Arc<ucc_daemon_core::TxJournal>>>,
        arm_enospc_on_brightness_write: AtomicBool,
    }

    impl Sysfs for HookedSysfs {
        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            self.inner.read(path)
        }

        fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
            self.inner.write(path, content)?;
            if path.file_name().and_then(|n| n.to_str()) == Some("brightness")
                && self
                    .arm_enospc_on_brightness_write
                    .swap(false, Ordering::AcqRel)
            {
                if let Some(ref journal) = *self.journal.lock().unwrap_or_else(|e| e.into_inner()) {
                    journal.set_inject_enospc(true);
                }
            }
            Ok(())
        }

        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }

        fn read_dir(&self, path: &Path) -> Result<Vec<std::path::PathBuf>, std::io::Error> {
            self.inner.read_dir(path)
        }
    }

    let make_case_backend = |dir: &Path| {
        let mock_sysfs = Arc::new(MockSysfs::new());
        let bl_dir = dir.join("sys/class/backlight/intel_backlight");
        mock_sysfs.set_file(bl_dir.join("brightness"), "50");
        mock_sysfs.set_file(bl_dir.join("max_brightness"), "100");
        mock_sysfs.set_file(bl_dir.join("type"), "raw");

        let hooked = Arc::new(HookedSysfs {
            inner: Arc::clone(&mock_sysfs),
            journal: Mutex::new(None),
            arm_enospc_on_brightness_write: AtomicBool::new(false),
        });

        let cfg = ConfigManager::with_custom_path(dir.join("settings.json"));

        let backend = Arc::new(
            LiveUccdBackend::new(UccdDependencies {
                device_name: "issue-57-terminal-fail".into(),
                platform: Arc::new(MockPlatformBackend::uniwill_default()),
                sysfs: hooked.clone(),
                lighting_transport: Arc::new(MockLightingTransport::new()),
                config_manager: cfg,
                sys_root: dir.to_path_buf(),
                telemetry_config: TelemetryConfig {
                    sys_root: dir.to_path_buf(),
                    ..Default::default()
                },
                power_devices: PowerDeviceController::new(
                    dir.join("sys"),
                    dir.join("proc"),
                    default_process_runner(),
                    dir.join("bin"),
                ),
                lid_policy: Default::default(),
            })
            .with_clock(Arc::new(MockClock::new())),
        );
        *hooked.journal.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Arc::clone(backend.tx_journal()));
        backend.facade().mark_running(false);

        let mut custom = ucc_config::default_office_profile();
        custom.id = "issue57-brightness-60".to_string();
        custom.name = "Issue 57 Brightness 60".to_string();
        custom.display.use_brightness = true;
        custom.display.brightness = 60;
        assert!(backend.save_custom_profile(&serde_json::to_string(&custom).unwrap()));

        (backend, mock_sysfs, hooked, bl_dir)
    };

    // 1. Legacy D-Bus route (SetActiveProfile): inject ENOSPC strictly AFTER intent durability and
    //    hardware brightness write (50 -> 60), BEFORE terminal journal persistence.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, mock_sysfs, hooked, bl_dir) = make_case_backend(tmp.path());
        let mut sig_rx = backend.subscribe_signals();
        while sig_rx.try_recv().is_ok() {}

        hooked
            .arm_enospc_on_brightness_write
            .store(true, Ordering::Release);
        assert!(
            !backend.set_active_profile("issue57-brightness-60"),
            "SetActiveProfile must return false when terminal journal persistence fails"
        );
        assert_eq!(
            mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
            "60",
            "hardware brightness write must have occurred before terminal journal failure"
        );
        let mut profile_changed_count = 0usize;
        while let Ok(ev) = sig_rx.try_recv() {
            if matches!(ev, DbusSignalEvent::ProfileChanged { .. }) {
                profile_changed_count += 1;
            }
        }
        assert_eq!(
            profile_changed_count, 0,
            "ProfileChanged must NOT be emitted when terminal journal write fails"
        );
        let replay = backend.tx_journal().replay_and_recover().unwrap();
        assert_eq!(
            replay.unresolved_tx_ids.len(),
            1,
            "unresolved intent must remain in persisted TxJournal"
        );
        assert!(backend.facade().is_profile_journal_blocked());
        assert!(
            backend
                .facade()
                .state_store()
                .load()
                .applied
                .durability_unknown
        );

        // Even after storage recovers, latched durability_unknown blocks subsequent mutations.
        backend.tx_journal().set_inject_enospc(false);
        assert!(
            !backend.set_active_profile(ucc_config::PROFILE_ID_HIGH_PERFORMANCE),
            "latched durability_unknown fence must block subsequent SetActiveProfile calls"
        );
    }

    // 2. Typed ExecuteActionJSON route (CoreCommand::SetActiveProfile): must return
    //    ActionOutcome::OutcomeUnknown, suppress ProfileChanged, and fence further mutations.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, mock_sysfs, hooked, bl_dir) = make_case_backend(tmp.path());
        let mut sig_rx = backend.subscribe_signals();
        while sig_rx.try_recv().is_ok() {}

        hooked
            .arm_enospc_on_brightness_write
            .store(true, Ordering::Release);
        let req = serde_json::to_string(&ActionRequest {
            id: ActionId::new("core.profile.set_active"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "issue57-brightness-60".to_string(),
            }),
            lease: None,
        })
        .unwrap();
        let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
            &req,
            ":1.57",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
        assert!(
            matches!(resp.outcome, ActionOutcome::OutcomeUnknown { .. }),
            "typed SetActiveProfile must return C05 OutcomeUnknown on terminal journal failure, got {resp:?}"
        );
        assert_eq!(
            mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
            "60"
        );
        let mut profile_changed_count = 0usize;
        while let Ok(ev) = sig_rx.try_recv() {
            if matches!(ev, DbusSignalEvent::ProfileChanged { .. }) {
                profile_changed_count += 1;
            }
        }
        assert_eq!(
            profile_changed_count, 0,
            "typed SetActiveProfile must NOT emit ProfileChanged when terminal journal write fails"
        );
        assert!(backend.facade().is_profile_journal_blocked());

        backend.tx_journal().set_inject_enospc(false);
        let req2 = serde_json::to_string(&ActionRequest {
            id: ActionId::new("core.profile.set_active"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
            }),
            lease: None,
        })
        .unwrap();
        let resp2: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
            &req2,
            ":1.57",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
        assert!(
            matches!(resp2.outcome, ActionOutcome::Rejected(_)),
            "latched durability_unknown must reject subsequent typed SetActiveProfile, got {resp2:?}"
        );
    }
}

#[test]
fn issue_67_legacy_set_active_profile_syncs_facade_without_duplicate_reapply() {
    use ucc_hardware::PlatformWrite;
    use uccd::backend::DbusSignalEvent;

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let sysfs = Arc::new(MockSysfs::new());
    let ac_dir = tmp.path().join("sys/class/power_supply/AC0");
    sysfs.set_file(ac_dir.join("type"), "Mains\n");
    sysfs.set_file(ac_dir.join("online"), "1\n");
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::clone(&sysfs),
        Arc::new(MockClock::new()),
    );
    backend.facade().mark_running(false);
    backend.reconcile_power_state(true);

    let mut sig_rx = backend.subscribe_signals();
    while sig_rx.try_recv().is_ok() {}
    mock.clear_journal();

    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_OFFICE));

    let snap = backend.facade().state_store().load();
    assert_eq!(
        snap.desired.active_profile_id,
        ucc_config::PROFILE_ID_OFFICE
    );
    assert_eq!(snap.desired.base_profile_id, ucc_config::PROFILE_ID_OFFICE);
    assert!(!snap.applied.mode_reapply_pending);

    mock.clear_journal();
    backend.reconcile_expired_temp_profile_leases();
    backend.reconcile_power_state(false);
    let _ = backend.poll_telemetry_once();

    let post_reconcile_profile_writes: Vec<PlatformWrite> = mock
        .journal()
        .into_iter()
        .filter(|w| {
            matches!(
                w,
                PlatformWrite::SetTdp { .. }
                    | PlatformWrite::SetPerfProfile(_)
                    | PlatformWrite::SetTccOffset(_)
                    | PlatformWrite::SetModeEnable(_)
                    | PlatformWrite::SetMode(_)
            )
        })
        .collect();
    assert!(
        post_reconcile_profile_writes.is_empty(),
        "reconcile after SetActiveProfile must not re-apply profile to hardware: {post_reconcile_profile_writes:?}"
    );

    let mut profile_changed_ids = Vec::new();
    while let Ok(ev) = sig_rx.try_recv() {
        if let DbusSignalEvent::ProfileChanged { profile_id, .. } = ev {
            profile_changed_ids.push(profile_id);
        }
    }
    assert_eq!(
        profile_changed_ids,
        vec![ucc_config::PROFILE_ID_OFFICE.to_string()],
        "one SetActiveProfile call must emit exactly one ProfileChanged signal even after lease/power reconcile"
    );
}

#[test]
fn issue_57_terminal_journal_failure_preserves_committed_profile_and_disk_mapping_across_restart() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use ucc_hardware::Sysfs;
    use uccd::backend::DbusSignalEvent;

    struct HookedSysfs {
        inner: Arc<MockSysfs>,
        journal: Mutex<Option<Arc<ucc_daemon_core::TxJournal>>>,
        arm_enospc_on_brightness_write: AtomicBool,
    }

    impl Sysfs for HookedSysfs {
        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            self.inner.read(path)
        }

        fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
            self.inner.write(path, content)?;
            if path.file_name().and_then(|n| n.to_str()) == Some("brightness")
                && self
                    .arm_enospc_on_brightness_write
                    .swap(false, Ordering::AcqRel)
            {
                if let Some(ref journal) = *self.journal.lock().unwrap_or_else(|e| e.into_inner()) {
                    journal.set_inject_enospc(true);
                }
            }
            Ok(())
        }

        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }

        fn read_dir(&self, path: &Path) -> Result<Vec<std::path::PathBuf>, std::io::Error> {
            self.inner.read_dir(path)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mock_sysfs = Arc::new(MockSysfs::new());
    let ac_dir = tmp.path().join("sys/class/power_supply/AC0");
    mock_sysfs.set_file(ac_dir.join("type"), "Mains\n");
    mock_sysfs.set_file(ac_dir.join("online"), "1\n");
    let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
    mock_sysfs.set_file(bl_dir.join("brightness"), "50");
    mock_sysfs.set_file(bl_dir.join("max_brightness"), "100");
    mock_sysfs.set_file(bl_dir.join("type"), "raw");

    let hooked = Arc::new(HookedSysfs {
        inner: Arc::clone(&mock_sysfs),
        journal: Mutex::new(None),
        arm_enospc_on_brightness_write: AtomicBool::new(false),
    });
    let platform = Arc::new(MockPlatformBackend::uniwill_default());

    let build_backend = |hooked_sysfs: Arc<HookedSysfs>, plat: Arc<MockPlatformBackend>| {
        let backend = Arc::new(
            LiveUccdBackend::new(UccdDependencies {
                device_name: "issue-57-restart-semantics".into(),
                platform: plat,
                sysfs: hooked_sysfs.clone(),
                lighting_transport: Arc::new(MockLightingTransport::new()),
                config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
                sys_root: tmp.path().to_path_buf(),
                telemetry_config: TelemetryConfig {
                    sys_root: tmp.path().to_path_buf(),
                    ..Default::default()
                },
                power_devices: PowerDeviceController::new(
                    tmp.path().join("sys"),
                    tmp.path().join("proc"),
                    default_process_runner(),
                    tmp.path().join("bin"),
                ),
                lid_policy: Default::default(),
            })
            .with_clock(Arc::new(MockClock::new())),
        );
        *hooked_sysfs
            .journal
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(backend.tx_journal()));
        backend
    };

    let backend = build_backend(Arc::clone(&hooked), Arc::clone(&platform));
    backend.facade().mark_running(false);
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_QUIET));

    let mut office_60 = ucc_config::default_office_profile();
    office_60.id = "issue57-office-60".to_string();
    office_60.name = "Issue 57 Office 60".to_string();
    office_60.display.use_brightness = true;
    office_60.display.brightness = 60;
    assert!(backend.save_custom_profile(&serde_json::to_string(&office_60).unwrap()));

    let mut sig_rx = backend.subscribe_signals();
    while sig_rx.try_recv().is_ok() {}

    hooked
        .arm_enospc_on_brightness_write
        .store(true, Ordering::Release);
    assert!(
        !backend.set_active_profile("issue57-office-60"),
        "SetActiveProfile must return false on terminal journal failure"
    );

    // Observed hardware write occurred, while compatibility, disk mapping, and M16 state
    // remain on Quiet [Built-in].
    assert_eq!(
        mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "60"
    );

    let active_json: serde_json::Value =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active_json["id"], ucc_config::PROFILE_ID_QUIET);

    let disk_settings = ConfigManager::load_from_path(&tmp.path().join("settings.json")).unwrap();
    assert_eq!(
        disk_settings.state_map.get("power_ac").map(String::as_str),
        Some(ucc_config::PROFILE_ID_QUIET)
    );

    let snap = backend.facade().state_store().load();
    assert_eq!(snap.desired.active_profile_id, ucc_config::PROFILE_ID_QUIET);
    assert_eq!(snap.desired.base_profile_id, ucc_config::PROFILE_ID_QUIET);
    assert_eq!(
        snap.applied.committed_profile_id.as_deref(),
        Some(ucc_config::PROFILE_ID_QUIET)
    );
    assert!(snap.applied.durability_unknown);
    assert_eq!(
        snap.transition_status,
        ucc_daemon_core::TransitionStatus::Unknown
    );

    let diag: serde_json::Value =
        serde_json::from_str(&backend.facade().get_diagnostics_json()).unwrap();
    assert_eq!(diag["durability_unknown"], true);

    let mut profile_changed_count = 0usize;
    while let Ok(ev) = sig_rx.try_recv() {
        if matches!(ev, DbusSignalEvent::ProfileChanged { .. }) {
            profile_changed_count += 1;
        }
    }
    assert_eq!(profile_changed_count, 0);

    let replay = backend.tx_journal().replay_and_recover().unwrap();
    assert_eq!(replay.unresolved_tx_ids.len(), 1);
    drop(backend);

    // Simulated daemon restart with persisted settings.json + unresolved TxJournal.
    let restarted = build_backend(Arc::clone(&hooked), Arc::clone(&platform));
    restarted.activate_hardware();

    assert!(restarted.facade().is_profile_journal_blocked());
    let restarted_snap = restarted.facade().state_store().load();
    assert!(restarted_snap.applied.mode_reapply_pending);
    assert_eq!(
        restarted_snap.transition_status,
        ucc_daemon_core::TransitionStatus::Unknown
    );

    let restarted_active: serde_json::Value =
        serde_json::from_str(&restarted.get_active_profile_json()).unwrap();
    assert_eq!(
        restarted_active["id"], "unapplied",
        "restarted daemon must surface unapplied hardware baseline rather than failed Office target"
    );
    assert_eq!(
        mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "60"
    );

    let restarted_diag: serde_json::Value =
        serde_json::from_str(&restarted.facade().get_diagnostics_json()).unwrap();
    assert_eq!(restarted_diag["transition_status"], "unknown");

    let restarted_disk = ConfigManager::load_from_path(&tmp.path().join("settings.json")).unwrap();
    assert_eq!(
        restarted_disk.state_map.get("power_ac").map(String::as_str),
        Some(ucc_config::PROFILE_ID_QUIET)
    );
    assert!(!restarted.set_active_profile(ucc_config::PROFILE_ID_HIGH_PERFORMANCE));

    let typed_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_active"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
        }),
        lease: None,
    })
    .unwrap();
    let typed_resp: ExecuteActionResponseDto =
        serde_json::from_str(&restarted.execute_action_json(
            &typed_req,
            ":1.57",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(
        !matches!(typed_resp.outcome, ActionOutcome::Applied { .. }),
        "restarted daemon with unresolved TxJournal must fail closed on typed SetActiveProfile, got {typed_resp:?}"
    );
    let restarted_disk_after =
        ConfigManager::load_from_path(&tmp.path().join("settings.json")).unwrap();
    assert_eq!(
        restarted_disk_after
            .state_map
            .get("power_ac")
            .map(String::as_str),
        Some(ucc_config::PROFILE_ID_QUIET)
    );
}

#[test]
fn issue_73_failed_set_fans_auto_reports_partial_pending_and_retries_until_confirmed() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use ucc_contracts::{ActionOutcome, PrivilegeLevel};
    use ucc_daemon_core::TransitionStatus;
    use ucc_hardware::{PlatformBackend, PlatformCapabilities, PlatformError};

    struct FaultyAutoFanPlatform {
        inner: Arc<MockPlatformBackend>,
        fail_set_fans_auto: AtomicBool,
        successful_set_fans_auto: AtomicUsize,
    }

    impl PlatformBackend for FaultyAutoFanPlatform {
        fn kind(&self) -> ucc_hardware::PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, PlatformError> {
            self.inner.read_fan_rpm(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            if self.fail_set_fans_auto.load(Ordering::SeqCst) {
                return Err(PlatformError::Io {
                    context: "injected set_fans_auto failure",
                    source: std::io::Error::other("injected set_fans_auto failure"),
                });
            }
            self.inner.set_fans_auto()?;
            self.successful_set_fans_auto.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn read_perf_profile(&self) -> Result<i32, PlatformError> {
            self.inner.read_perf_profile()
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn read_pmsc_mode(&self) -> Result<&'static str, PlatformError> {
            self.inner.read_pmsc_mode()
        }
        fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
            self.inner.read_tcc_offset()
        }
        fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
            self.inner.set_tcc_offset(offset_c)
        }
        fn read_webcam(&self) -> Result<bool, PlatformError> {
            self.inner.read_webcam()
        }
        fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
            self.inner.set_webcam(enabled)
        }
        fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.set_pwup(enable, level)
        }
        fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
            self.inner.heartbeat_deadman()
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    mock.set_fan_temp(0, 62);
    let faulty_platform = Arc::new(FaultyAutoFanPlatform {
        inner: Arc::clone(&mock),
        fail_set_fans_auto: AtomicBool::new(false),
        successful_set_fans_auto: AtomicUsize::new(0),
    });
    let sysfs = Arc::new(MockSysfs::new());
    let ac_dir = tmp.path().join("sys/class/power_supply/AC0");
    sysfs.set_file(ac_dir.join("type"), "Mains\n");
    sysfs.set_file(ac_dir.join("online"), "1\n");

    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "issue-73-auto-fan-fail".into(),
            platform: faulty_platform.clone(),
            sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.facade().mark_running(false);

    // 1. Start on manually controlled fan profile and drive at least one fan tick.
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_HIGH_PERFORMANCE));
    let _ = backend.tick_fans_once();

    // 2. Create a profile with firmware-auto fans (`fan.use_control = false`).
    let mut auto_prof = ucc_config::default_office_profile();
    auto_prof.id = "issue73-auto-fans".to_string();
    auto_prof.name = "Issue 73 Auto Fans".to_string();
    auto_prof.fan.use_control = false;
    assert!(backend.save_custom_profile(&serde_json::to_string(&auto_prof).unwrap()));

    faulty_platform
        .successful_set_fans_auto
        .store(0, Ordering::SeqCst);
    faulty_platform
        .fail_set_fans_auto
        .store(true, Ordering::SeqCst);

    let req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_active"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "issue73-auto-fans".to_string(),
        }),
        lease: None,
    })
    .unwrap();
    let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &req,
        ":1.73",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();

    assert!(
        matches!(resp.outcome, ActionOutcome::PartiallyApplied { .. }),
        "failed set_fans_auto handoff must return PartiallyApplied instead of Applied, got {resp:?}"
    );
    assert_eq!(
        faulty_platform
            .successful_set_fans_auto
            .load(Ordering::SeqCst),
        0,
        "no successful SetFansAuto must be recorded while firmware handoff fails"
    );
    let snap_pending = backend.facade().state_store().load();
    assert!(snap_pending.applied.mode_reapply_pending);
    assert_eq!(
        snap_pending.transition_status,
        TransitionStatus::PartialDegraded
    );

    // 3. Clear the write fault and retry via safety lifecycle reconciliation -> confirms auto handoff and converges.
    faulty_platform
        .fail_set_fans_auto
        .store(false, Ordering::SeqCst);
    backend.reconcile_expired_temp_profile_leases();

    assert!(
        faulty_platform
            .successful_set_fans_auto
            .load(Ordering::SeqCst)
            >= 1,
        "retry reconciliation must confirm SetFansAuto on hardware"
    );
    let snap_converged = backend.facade().state_store().load();
    assert!(!snap_converged.applied.mode_reapply_pending);
    assert_eq!(
        snap_converged.transition_status,
        TransitionStatus::Converged
    );
}

#[test]
fn issue_70_delayed_profile_publication_cannot_overwrite_newer_committed_profile() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Condvar, Mutex};
    use ucc_hardware::{PlatformBackend, PlatformCapabilities, PlatformError};
    use uccd::backend::DbusSignalEvent;

    struct BarrierPlatform {
        inner: Arc<MockPlatformBackend>,
        arm_heartbeat_pause: AtomicBool,
        state: Mutex<(bool, bool)>, // (entered, release)
        cv: Condvar,
    }

    impl BarrierPlatform {
        fn wait_until_paused(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !g.0 {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(
                    !rem.is_zero(),
                    "BarrierPlatform::wait_until_paused timed out"
                );
                let (next_g, _) = self
                    .cv
                    .wait_timeout(g, rem)
                    .unwrap_or_else(|e| e.into_inner());
                g = next_g;
            }
        }

        fn release(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.1 = true;
            self.cv.notify_all();
        }
    }

    impl PlatformBackend for BarrierPlatform {
        fn kind(&self) -> ucc_hardware::PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn read_fan_rpm(&self, fan_idx: usize) -> Result<u32, PlatformError> {
            let res = self.inner.read_fan_rpm(fan_idx);
            if self.arm_heartbeat_pause.swap(false, Ordering::AcqRel) {
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                g.0 = true;
                self.cv.notify_all();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !g.1 {
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    assert!(
                        !rem.is_zero(),
                        "BarrierPlatform::read_fan_rpm release timed out"
                    );
                    let (next_g, _) = self
                        .cv
                        .wait_timeout(g, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    g = next_g;
                }
            }
            res
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn read_perf_profile(&self) -> Result<i32, PlatformError> {
            self.inner.read_perf_profile()
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn read_pmsc_mode(&self) -> Result<&'static str, PlatformError> {
            self.inner.read_pmsc_mode()
        }
        fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
            self.inner.read_tcc_offset()
        }
        fn set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError> {
            self.inner.set_tcc_offset(offset_c)
        }
        fn read_webcam(&self) -> Result<bool, PlatformError> {
            self.inner.read_webcam()
        }
        fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
            self.inner.set_webcam(enabled)
        }
        fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.set_pwup(enable, level)
        }
        fn is_deadman_lease_claimed(&self) -> bool {
            self.inner.is_deadman_lease_claimed()
        }
        fn deadman_owner_generation(&self) -> Option<u64> {
            self.inner.deadman_owner_generation()
        }
        fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
            self.inner.heartbeat_deadman()
        }
        fn heartbeat_deadman_with_proof(
            &self,
            proof: ucc_hardware::ThermalCycleProof,
        ) -> Result<(), PlatformError> {
            self.inner.heartbeat_deadman_with_proof(proof)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    mock.set_mock_deadman_lease_claimed(true);
    let platform = Arc::new(BarrierPlatform {
        inner: Arc::clone(&mock),
        arm_heartbeat_pause: AtomicBool::new(false),
        state: Mutex::new((false, false)),
        cv: Condvar::new(),
    });
    let sysfs = Arc::new(MockSysfs::new());
    let ac_dir = tmp.path().join("sys/class/power_supply/AC0");
    sysfs.set_file(ac_dir.join("type"), "Mains\n");
    sysfs.set_file(ac_dir.join("online"), "1\n");

    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "issue-70-race".into(),
            platform: platform.clone(),
            sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.facade().mark_running(false);
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_QUIET));

    let mut sig_rx = backend.subscribe_signals();
    while sig_rx.try_recv().is_ok() {}

    // Caller 1 applies Office and pauses inside post-commit `tick_fans_once()`.
    platform.arm_heartbeat_pause.store(true, Ordering::Release);
    let backend_c1 = Arc::clone(&backend);
    let t1 =
        std::thread::spawn(move || backend_c1.set_active_profile(ucc_config::PROFILE_ID_OFFICE));
    platform.wait_until_paused();

    // Caller 2 applies High Performance cleanly while Caller 1 is still in flight.
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_HIGH_PERFORMANCE));

    platform.release();
    assert!(t1.join().expect("caller 1 thread"));

    let active_json: serde_json::Value =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(active_json["id"], ucc_config::PROFILE_ID_HIGH_PERFORMANCE);

    let disk = ConfigManager::load_from_path(&tmp.path().join("settings.json")).unwrap();
    assert_eq!(
        disk.state_map.get("power_ac").map(String::as_str),
        Some(ucc_config::PROFILE_ID_HIGH_PERFORMANCE)
    );

    let snap = backend.facade().state_store().load();
    assert_eq!(
        snap.desired.active_profile_id,
        ucc_config::PROFILE_ID_HIGH_PERFORMANCE
    );
    assert_eq!(
        snap.desired.base_profile_id,
        ucc_config::PROFILE_ID_HIGH_PERFORMANCE
    );
    assert_eq!(
        snap.applied.committed_profile_id.as_deref(),
        Some(ucc_config::PROFILE_ID_HIGH_PERFORMANCE)
    );

    let mut changed_order = Vec::new();
    while let Ok(ev) = sig_rx.try_recv() {
        if let DbusSignalEvent::ProfileChanged { profile_id, .. } = ev {
            changed_order.push(profile_id);
        }
    }
    assert_eq!(
        changed_order,
        vec![
            ucc_config::PROFILE_ID_OFFICE.to_string(),
            ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
        ],
        "ProfileChanged must arrive in exact hardware commit order"
    );

    // Direct epoch guard check: a delayed stale publication cannot overwrite High Performance.
    let newer_epoch = AtomicU64::new(5);
    assert!(
        !backend.facade().sync_committed_base_profile_at_epoch(
            ucc_config::PROFILE_ID_OFFICE,
            false,
            false,
            Some((&newer_epoch, 4)),
        ),
        "stale epoch must reject delayed facade publication"
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .load()
            .desired
            .active_profile_id,
        ucc_config::PROFILE_ID_HIGH_PERFORMANCE
    );
}

#[test]
fn issue_75_notification_rpc_triggers_independent_lid_logo_animation() {
    use std::sync::Mutex;
    use ucc_lighting::{
        KeyboardCapabilities, LightbarCapabilities, LightingError, LightingTransport, RgbColor,
    };

    #[derive(Default)]
    struct RecordingLightingTransport {
        front_colors: Mutex<Vec<RgbColor>>,
        front_brightness: Mutex<Vec<u32>>,
        lid_logo_writes: Mutex<Vec<(bool, RgbColor, u8)>>,
    }

    impl RecordingLightingTransport {
        fn clear(&self) {
            self.front_colors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.front_brightness
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.lid_logo_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    impl LightingTransport for RecordingLightingTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            Ok(None)
        }
        fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
            Ok(())
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Ok(Vec::new())
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            Ok(Some(LightbarCapabilities {
                zones: 5,
                max_brightness: 255,
            }))
        }
        fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            self.front_brightness
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(brightness);
            Ok(())
        }
        fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
            self.front_colors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(rgb);
            Ok(())
        }
        fn has_lid_logo(&self) -> Result<bool, LightingError> {
            Ok(true)
        }
        fn write_lid_logo(
            &self,
            enabled: bool,
            rgb: RgbColor,
            brightness: u8,
        ) -> Result<(), LightingError> {
            self.lid_logo_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((enabled, rgb, brightness));
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let transport = Arc::new(RecordingLightingTransport::default());
    let sysfs = Arc::new(MockSysfs::new());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "issue-75-lid-logo-notify".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs,
            lighting_transport: transport.clone(),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.facade().mark_running(false);

    // 1. Logo-only notification: front bar unmanaged/disabled, lid_logo enabled with notify_enabled=true.
    assert!(backend.set_lightbar_settings_json(
        r#"{
            "managed": false,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": false, "brightness_val": 255, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] },
                "type_c": { "enabled": false, "brightness_val": 255, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] },
                "bat": { "enabled": false, "brightness_val": 255, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [10, 20, 30],
                "notify_enabled": true,
                "silent_mode": false
            }
        }"#
    ));
    transport.clear();
    assert!(
        backend.trigger_lightbar_animation(false),
        "notification RPC must trigger independent lid-logo animation even when front lightbar is disabled"
    );
    assert!(
        transport
            .front_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "logo-only notification must not write front lightbar colors"
    );
    assert_eq!(
        transport
            .lid_logo_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        1,
        "logo-only notification must record one lid-logo frame write"
    );

    // 2. Front-only notification: front managed + enabled, lid_logo notify_enabled=false.
    assert!(backend.set_lightbar_settings_json(
        r#"{
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 255, 0] },
                "type_c": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 255, 0] },
                "bat": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 255, 0] }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [10, 20, 30],
                "notify_enabled": false,
                "silent_mode": false
            }
        }"#
    ));
    transport.clear();
    assert!(backend.trigger_lightbar_animation(false));
    assert!(!transport
        .front_colors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty());
    assert!(
        transport
            .lid_logo_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "front-only notification must not animate lid logo when notify_enabled=false"
    );

    // 3. Both enabled -> writes both front and lid-logo frames.
    assert!(backend.set_lightbar_settings_json(
        r#"{
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 255, 0] },
                "type_c": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 255, 0] },
                "bat": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 255, 0] }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [10, 20, 30],
                "notify_enabled": true,
                "silent_mode": false
            }
        }"#
    ));
    transport.clear();
    assert!(backend.trigger_lightbar_animation(false));
    assert!(!transport
        .front_colors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty());
    assert_eq!(
        transport
            .lid_logo_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        1
    );

    // 4. Explicit manual preview (force=true) with silent_mode=true still previews front lightbar.
    assert!(backend.set_lightbar_settings_json(
        r#"{
            "managed": true,
            "silent_mode": true,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 0, 255] },
                "type_c": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 0, 255] },
                "bat": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [0, 0, 255] }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [10, 20, 30],
                "notify_enabled": true,
                "silent_mode": false
            }
        }"#
    ));
    transport.clear();
    assert!(backend.trigger_lightbar_animation(true));
    assert!(
        !transport
            .front_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "explicit manual preview (force=true) must still preview front lightbar even in silent_mode"
    );

    // 5. Lid-closed suppression blocks logo notification when lid is closed.
    let _ = backend.on_lid_state_changed(true);
    transport.clear();
    assert!(!backend.trigger_lightbar_animation(false));
    assert!(transport
        .lid_logo_writes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty());
}

#[test]
fn issue76_post_gate_settings_failure_keeps_journal_unresolved_across_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let settings_path = tmp.path().join("settings.json");
    let journal_path = tmp.path().join("var/lib/ucc/tx_journal.json");

    let make_backend = || {
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "issue-76-journal-restart".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(settings_path.clone()),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new()));
        backend.facade().mark_running(false);
        backend
    };

    // 1. Persist Quiet as the committed profile.
    {
        let backend = make_backend();
        assert!(
            backend.set_active_profile("quiet"),
            "initial commit of quiet must succeed"
        );
        assert!(!backend.facade().is_profile_journal_blocked());

        // 2. Replace `settings.json.bak` with a directory so backup rotation fails AFTER
        // the durable `Dispatched` journal gate inside `save_with_gate`.
        let bak_path = tmp.path().join("settings.json.bak");
        let _ = std::fs::remove_file(&bak_path);
        std::fs::create_dir(&bak_path).expect("create blocking bak dir");

        assert!(
            !backend.set_active_profile("office"),
            "office commit must fail when post-gate settings replacement fails"
        );
        assert!(
            backend.facade().is_profile_journal_blocked(),
            "in-memory durability block must be latched after post-gate settings failure"
        );

        std::fs::remove_dir(&bak_path).expect("remove blocking bak dir");
    }

    // 3. Replay the journal: must contain an unresolved tx (OutcomeUnknown / Dispatched), NOT
    // ConfirmedApplied with 0 unresolved transactions (#76).
    let replay = ucc_daemon_core::TxJournal::new(&journal_path)
        .replay_and_recover()
        .expect("replay journal");
    assert!(
        !replay.unresolved_tx_ids.is_empty(),
        "#76: journal must keep unresolved tx after post-gate settings publication failure"
    );

    // 4. Reinitialize backend on the same files: durability block must remain active and reject
    // new profile mutations until recovery resolves it.
    let restarted = make_backend();
    assert!(
        restarted.facade().is_profile_journal_blocked(),
        "#76: restarted daemon must keep admission closed on unresolved post-gate journal record"
    );
    assert!(
        !restarted.set_active_profile("high_performance"),
        "#76: restarted daemon must reject new profile mutations while journal is unresolved"
    );
}

#[test]
fn issue77_partial_lid_logo_update_preserves_omitted_fields_and_concurrent_policy() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let transport = Arc::new(MockLightingTransport::new());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "issue-77-lid-logo-merge".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: transport,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.facade().mark_running(false);

    // Seed an enabled blue lid logo with notifications, respect_dnd=false, and AC power profile.
    assert!(backend.set_lightbar_settings_json(
        r#"{
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [10, 20, 30] },
                "type_c": { "enabled": false, "brightness_val": 100, "mode": "Pulse (stays on)", "color_mode": [10, 20, 30] },
                "bat": { "enabled": false, "brightness_val": 100, "mode": "Pulse (stays on)", "color_mode": [10, 20, 30] }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [0, 0, 255],
                "notify_enabled": true,
                "respect_dnd": false,
                "power_settings": {
                    "ac": { "enabled": true, "brightness": 180, "color": [0, 0, 255] }
                }
            }
        }"#
    ));

    // Partial brightness-only update must preserve enabled, color, notify_enabled, respect_dnd,
    // lid_logo.power_settings, and front lightbar settings (#77).
    assert!(backend.set_lightbar_settings_json(r#"{"lid_logo":{"brightness":42}}"#));
    let readback: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json()).expect("valid json");
    let logo = readback.get("lid_logo").expect("lid_logo present");
    assert_eq!(logo["brightness"], 42);
    assert_eq!(logo["enabled"], true);
    assert_eq!(logo["color"], serde_json::json!([0, 0, 255]));
    assert_eq!(logo["notify_enabled"], true);
    assert_eq!(logo["respect_dnd"], false);
    assert_eq!(logo["power_settings"]["ac"]["enabled"], true);
    assert_eq!(readback["managed"], true);

    // Concurrent policy update followed by GUI-style control-only update preserves policy fields.
    assert!(backend
        .set_lightbar_settings_json(r#"{"lid_logo":{"notify_enabled":false,"respect_dnd":true}}"#));
    assert!(backend.set_lightbar_settings_json(
        r#"{"lid_logo":{"enabled":true,"brightness":99,"color":[12,34,56]}}"#
    ));
    let after: serde_json::Value =
        serde_json::from_str(&backend.get_lightbar_settings_json()).expect("valid json");
    let logo_after = after.get("lid_logo").expect("lid_logo present");
    assert_eq!(logo_after["brightness"], 99);
    assert_eq!(logo_after["color"], serde_json::json!([12, 34, 56]));
    assert_eq!(logo_after["notify_enabled"], false);
    assert_eq!(logo_after["respect_dnd"], true);
}

#[test]
fn issue78_dnd_notification_flashes_only_opted_out_lid_logo_when_both_zones_enabled() {
    use ucc_lighting::{LightbarCapabilities, LightingError, LightingTransport, RgbColor};

    #[derive(Default)]
    struct ZoneRecordingTransport {
        front_colors: std::sync::Mutex<Vec<RgbColor>>,
        lid_logo_writes: std::sync::Mutex<Vec<(bool, RgbColor, u8)>>,
    }

    impl ZoneRecordingTransport {
        fn clear(&self) {
            self.front_colors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.lid_logo_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    impl LightingTransport for ZoneRecordingTransport {
        fn detect_keyboard(
            &self,
        ) -> Result<Option<ucc_lighting::KeyboardCapabilities>, LightingError> {
            Ok(None)
        }
        fn set_keyboard_buffer_input(&self, _buffered: bool) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_zones(&self, _zones: &[RgbColor]) -> Result<(), LightingError> {
            Ok(())
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Ok(Vec::new())
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            Ok(Some(LightbarCapabilities {
                max_brightness: 255,
                zones: 1,
            }))
        }
        fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
            self.front_colors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(rgb);
            Ok(())
        }
        fn has_lid_logo(&self) -> Result<bool, LightingError> {
            Ok(true)
        }
        fn write_lid_logo(
            &self,
            enabled: bool,
            rgb: RgbColor,
            brightness: u8,
        ) -> Result<(), LightingError> {
            self.lid_logo_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((enabled, rgb, brightness));
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let transport = Arc::new(ZoneRecordingTransport::default());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "issue-78-dnd-zones".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: transport.clone(),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.facade().mark_running(false);

    // Both front lightbar AND lid_logo enabled on AC, with lid_logo.respect_dnd = false.
    assert!(backend.set_lightbar_settings_json(
        r#"{
            "managed": true,
            "silent_mode": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] },
                "type_c": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] },
                "bat": { "enabled": true, "brightness_val": 200, "mode": "Pulse (stays on)", "color_mode": [255, 0, 0] }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [10, 20, 30],
                "notify_enabled": true,
                "silent_mode": false,
                "respect_dnd": false
            }
        }"#
    ));

    // Under DND (dnd_active=true): front lightbar stays suppressed, ONLY lid_logo flashes (#78).
    transport.clear();
    assert!(backend.trigger_lightbar_notification(true));
    assert!(
        transport
            .front_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "#78: front lightbar must stay suppressed during DND"
    );
    assert!(
        !transport
            .lid_logo_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "#78: lid_logo with respect_dnd=false must flash during DND even when front lightbar is enabled"
    );

    // With respect_dnd=true under DND: both zones are suppressed.
    assert!(backend.set_lightbar_settings_json(r#"{"lid_logo":{"respect_dnd":true}}"#));
    transport.clear();
    assert!(!backend.trigger_lightbar_notification(true));
    assert!(transport
        .front_colors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty());
    assert!(transport
        .lid_logo_writes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty());

    // Manual preview (force=true) is unaffected after DND notifications.
    transport.clear();
    assert!(backend.trigger_lightbar_animation(true));
    assert!(!transport
        .front_colors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty());
}

#[test]
fn ha09_2_thermal_watchdog_three_second_escalation_and_recovery() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use ucc_daemon_core::ThermalSafetyState;

    let tmp = tempfile::tempdir().expect("tempdir");
    let clock = Arc::new(MockClock::new());
    clock.set_boot_id([0xA1; 16]);
    let platform = Arc::new(MockPlatformBackend::new(PlatformCapabilities::default()));
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&platform),
        Arc::new(MockSysfs::new()),
        Arc::clone(&clock),
    );
    backend.facade().mark_running(false);

    // Seed an initial valid thermal sample at t = 0 ns.
    backend
        .facade()
        .record_thermal_sample(Some(55.0), Some(50.0));
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::Normal
    );
    assert!(!backend.facade().is_manual_thermal_override_blocked());

    let escalations = AtomicUsize::new(0);

    // At t = 2_999_999_999 ns (1 ns before 3s deadline): watchdog must remain Normal.
    clock.advance(Duration::from_nanos(2_999_999_999));
    let state_before_3s = backend.facade().evaluate_sensor_watchdog_with(|| {
        escalations.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(state_before_3s, ThermalSafetyState::Normal);
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::Normal
    );
    assert_eq!(escalations.load(Ordering::SeqCst), 0);
    assert!(!backend.facade().is_manual_thermal_override_blocked());

    // At t = 3_000_000_000 ns (inclusive 3s boundary): watchdog escalates to SensorInvalid,
    // invokes failsafe callback once, and blocks manual thermal overrides.
    clock.advance(Duration::from_nanos(1));
    let state_at_3s = backend.facade().evaluate_sensor_watchdog_with(|| {
        escalations.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(state_at_3s, ThermalSafetyState::SensorInvalid);
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::SensorInvalid
    );
    assert_eq!(escalations.load(Ordering::SeqCst), 1);
    assert!(backend.facade().is_manual_thermal_override_blocked());

    let manual_curve_json = r#"[{"temp":40,"speed":30},{"temp":85,"speed":90}]"#;
    let apply_curves_json = r#"{"cpu":[{"temp":40,"speed":30},{"temp":85,"speed":90}],"gpu":[{"temp":40,"speed":30},{"temp":85,"speed":90}]}"#;

    // Manual cooling and CPU/GPU fan overrides must be blocked while SensorInvalid is active,
    // including disabling water cooler auto control, whereas restoring auto control remains permitted.
    assert!(
        !backend.set_water_cooler_fan_speed(50),
        "manual water cooler fan speed must be blocked during SensorInvalid"
    );
    assert!(
        !backend.set_water_cooler_pump_voltage(2),
        "manual water cooler pump level must be blocked during SensorInvalid"
    );
    assert!(
        !backend.set_water_cooler_auto_control(false),
        "disabling water cooler auto control must be rejected during SensorInvalid"
    );
    assert!(
        !backend.set_fan_profile_cpu(manual_curve_json),
        "manual CPU fan override must be blocked during SensorInvalid"
    );
    assert!(
        !backend.set_fan_profile_dgpu(manual_curve_json),
        "manual GPU fan override must be blocked during SensorInvalid"
    );
    assert!(
        !backend.apply_fan_profiles(apply_curves_json),
        "manual apply_fan_profiles must be blocked during SensorInvalid"
    );
    assert!(
        backend.set_water_cooler_auto_control(true),
        "restoring water cooler auto control must NOT be blocked during SensorInvalid"
    );

    // Repeated watchdog evaluation while already SensorInvalid must not re-fire escalation callback.
    let state_repeat = backend.facade().evaluate_sensor_watchdog_with(|| {
        escalations.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(state_repeat, ThermalSafetyState::SensorInvalid);
    assert_eq!(escalations.load(Ordering::SeqCst), 1);

    // Fresh valid sample >= 80 °C must NOT exit SensorInvalid.
    clock.advance(Duration::from_millis(100));
    backend
        .facade()
        .record_thermal_sample(Some(82.0), Some(75.0));
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::SensorInvalid
    );
    assert!(backend.facade().is_manual_thermal_override_blocked());

    // Fresh valid sample < 80 °C recovers to ThermalSafetyState::Normal and unblocks manual overrides.
    clock.advance(Duration::from_millis(100));
    backend
        .facade()
        .record_thermal_sample(Some(68.0), Some(62.0));
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::Normal
    );
    assert!(!backend.facade().is_manual_thermal_override_blocked());
    // Feed a normal cooling tick + auto-control sync after recovery so CoolerController clears failsafe overheat_override.
    let _ = backend.tick_fans_once();
    assert!(backend.set_water_cooler_auto_control(true));
    assert!(
        backend.set_water_cooler_fan_speed(50),
        "manual water cooler fan speed must be unblocked after recovery to Normal"
    );
    assert!(
        backend.set_fan_profile_cpu(manual_curve_json),
        "manual CPU fan override must succeed in Normal thermal safety state"
    );
    assert!(
        backend.set_fan_profile_dgpu(manual_curve_json),
        "manual GPU fan override must succeed in Normal thermal safety state"
    );

    // ThermalSafetyState::Emergency must likewise block manual cooling/fan overrides and
    // set_water_cooler_auto_control(false), while still permitting restoring auto control.
    backend.facade().state_store().commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Emergency;
    });
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::Emergency
    );
    assert!(backend.facade().is_manual_thermal_override_blocked());
    let state_emergency = backend.facade().evaluate_sensor_watchdog_with(|| {
        escalations.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(state_emergency, ThermalSafetyState::Emergency);
    assert_eq!(
        escalations.load(Ordering::SeqCst),
        1,
        "watchdog evaluation in Emergency must not downgrade or re-fire SensorInvalid callback"
    );
    assert!(
        !backend.set_water_cooler_fan_speed(50),
        "manual water cooler fan speed must be blocked during Emergency"
    );
    assert!(
        !backend.set_water_cooler_pump_voltage(2),
        "manual water cooler pump level must be blocked during Emergency"
    );
    assert!(
        !backend.set_water_cooler_auto_control(false),
        "disabling water cooler auto control must be rejected during Emergency"
    );
    assert!(
        !backend.set_fan_profile_cpu(manual_curve_json),
        "manual CPU fan override must be blocked during Emergency"
    );
    assert!(
        !backend.set_fan_profile_dgpu(manual_curve_json),
        "manual GPU fan override must be blocked during Emergency"
    );
    assert!(
        !backend.apply_fan_profiles(apply_curves_json),
        "manual apply_fan_profiles must be blocked during Emergency"
    );
    assert!(
        backend.set_water_cooler_auto_control(true),
        "restoring water cooler auto control must NOT be blocked during Emergency"
    );
}

#[test]
fn a1_rc_004_deadman_lease_renews_only_after_confirmed_fresh_successful_cycle() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use ucc_daemon_core::ThermalSafetyState;
    use ucc_hardware::{PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError};

    struct DeadmanSpyPlatform {
        inner: Arc<MockPlatformBackend>,
        unproved_heartbeats: AtomicUsize,
        proved_heartbeats: AtomicUsize,
        fail_fan_writes: AtomicBool,
    }

    impl PlatformBackend for DeadmanSpyPlatform {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            if self.fail_fan_writes.load(Ordering::SeqCst) {
                return Err(PlatformError::Io {
                    context: "injected unknown/timed-out fan write outcome",
                    source: std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "injected unknown/timed-out fan write outcome",
                    ),
                });
            }
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn is_deadman_lease_claimed(&self) -> bool {
            self.inner.is_deadman_lease_claimed()
        }
        fn deadman_owner_generation(&self) -> Option<u64> {
            self.inner.deadman_owner_generation()
        }
        fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
            self.unproved_heartbeats.fetch_add(1, Ordering::SeqCst);
            self.inner.heartbeat_deadman()
        }
        fn heartbeat_deadman_with_proof(
            &self,
            proof: ucc_hardware::ThermalCycleProof,
        ) -> Result<(), PlatformError> {
            self.proved_heartbeats.fetch_add(1, Ordering::SeqCst);
            self.inner.heartbeat_deadman_with_proof(proof)
        }
        fn reset_deadman_lease(&self) {
            self.inner.reset_deadman_lease();
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(MockClock::new());
    clock.set_boot_id([0xA1; 16]);
    let inner = Arc::new(MockPlatformBackend::uniwill_default());
    inner.set_mock_deadman_lease_claimed(true);
    inner.set_fan_temp(0, 55);
    inner.set_fan_temp(1, 50);

    let spy = Arc::new(DeadmanSpyPlatform {
        inner: Arc::clone(&inner),
        unproved_heartbeats: AtomicUsize::new(0),
        proved_heartbeats: AtomicUsize::new(0),
        fail_fan_writes: AtomicBool::new(false),
    });

    let cfg = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "a1-rc-004-deadman".into(),
        platform: spy.clone(),
        sysfs: Arc::new(MockSysfs::new()),
        lighting_transport: Arc::new(MockLightingTransport::new()),
        config_manager: cfg,
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.path().join("sys"),
            tmp.path().join("proc"),
            default_process_runner(),
            tmp.path().join("bin"),
        ),
        lid_policy: Default::default(),
    })
    .with_clock(clock.clone());
    backend.facade().mark_running(false);

    // 1. Confirmed fresh successful cooling cycle MUST renew the deadman lease via ThermalCycleProof.
    let snap_ok = backend.tick_fans_once();
    assert!(!snap_ok.fallback_auto);
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        1,
        "confirmed fresh successful cooling cycle must renew deadman lease with ThermalCycleProof"
    );
    assert_eq!(inner.mock_heartbeat_count(), 1);
    assert_eq!(
        spy.unproved_heartbeats.load(Ordering::SeqCst),
        0,
        "uccd must never call raw unproved heartbeat_deadman()"
    );

    // 2. Sensor read error MUST NOT renew the deadman lease (even before 3s watchdog trips).
    inner.set_fan_temp_error(0);
    clock.advance(Duration::from_millis(500));
    let _ = backend.tick_fans_once();
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        1,
        "sensor read error must NOT renew deadman lease"
    );

    // 3. Stale sensor data (>3s without valid reading -> SensorInvalid) MUST NOT renew lease.
    clock.advance(Duration::from_millis(3_100));
    let _ = backend.tick_fans_once();
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::SensorInvalid
    );
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        1,
        "stale sensor telemetry (SensorInvalid) must NOT renew deadman lease"
    );

    // Recover sensor (<80 C): first tick clears SensorInvalid while manual override is still blocked,
    // so renewal stays held until the subsequent confirmed manual cooling cycle.
    inner.set_fan_temp(0, 58);
    clock.advance(Duration::from_millis(200));
    let _ = backend.tick_fans_once();
    assert_eq!(
        backend.facade().thermal_safety_state(),
        ThermalSafetyState::Normal
    );
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        1,
        "sensor-recovery tick while manual override was still blocked must not renew prematurely"
    );
    clock.advance(Duration::from_millis(200));
    let snap_recovered = backend.tick_fans_once();
    assert!(!snap_recovered.fallback_auto);
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        2,
        "confirmed cycle after sensor recovery must resume deadman lease renewal"
    );
    assert_eq!(inner.mock_heartbeat_count(), 2);

    // 4. Unknown / failed fan write outcome MUST NOT renew the deadman lease (even on 1st failure).
    spy.fail_fan_writes.store(true, Ordering::SeqCst);
    clock.advance(Duration::from_millis(200));
    let snap_write_err = backend.tick_fans_once();
    assert!(
        snap_write_err.speeds_percent.iter().all(Option::is_none),
        "failed fan write must report None confirmed speed"
    );
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        2,
        "unknown/failed fan write outcome must NOT renew deadman lease"
    );

    // Second consecutive write failure triggers write failsafe auto -> still MUST NOT renew.
    clock.advance(Duration::from_millis(200));
    let _ = backend.tick_fans_once();
    assert_eq!(
        spy.proved_heartbeats.load(Ordering::SeqCst),
        2,
        "write-failsafe fallback cycle must NOT renew deadman lease"
    );
    assert_eq!(
        spy.unproved_heartbeats.load(Ordering::SeqCst),
        0,
        "uccd must never call raw unproved heartbeat_deadman()"
    );
}

#[test]
fn mode_b_live_entrypoint_session_drop_profile_recovery_and_final_journal_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use ucc_hardware::Sysfs;
    use uccd::DbusSignalEvent;

    struct EnospcOnBrightnessSysfs {
        inner: Arc<MockSysfs>,
        journal: Mutex<Option<Arc<ucc_daemon_core::TxJournal>>>,
        arm_enospc: AtomicBool,
    }

    impl Sysfs for EnospcOnBrightnessSysfs {
        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            self.inner.read(path)
        }
        fn write(&self, path: &Path, content: &str) -> Result<(), std::io::Error> {
            self.inner.write(path, content)?;
            if path.file_name().and_then(|n| n.to_str()) == Some("brightness")
                && self.arm_enospc.swap(false, Ordering::AcqRel)
            {
                if let Some(ref j) = *self.journal.lock().unwrap_or_else(|e| e.into_inner()) {
                    j.set_inject_enospc(true);
                }
            }
            Ok(())
        }
        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }
        fn read_dir(&self, path: &Path) -> Result<Vec<std::path::PathBuf>, std::io::Error> {
            self.inner.read_dir(path)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mock_sysfs = Arc::new(MockSysfs::new());
    let bl_dir = tmp.path().join("sys/class/backlight/intel_backlight");
    mock_sysfs.set_file(bl_dir.join("brightness"), "50");
    mock_sysfs.set_file(bl_dir.join("max_brightness"), "100");
    mock_sysfs.set_file(bl_dir.join("type"), "raw");
    mock_sysfs.set_file(tmp.path().join("sys/class/power_supply/AC0/type"), "Mains");
    mock_sysfs.set_file(tmp.path().join("sys/class/power_supply/AC0/online"), "1");

    let hooked_sysfs = Arc::new(EnospcOnBrightnessSysfs {
        inner: Arc::clone(&mock_sysfs),
        journal: Mutex::new(None),
        arm_enospc: AtomicBool::new(false),
    });

    let cfg = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "mode-b-live-journal".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: hooked_sysfs.clone(),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: cfg,
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    *hooked_sysfs
        .journal
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(backend.tx_journal()));
    backend.facade().mark_running(false);

    // Register two custom profiles with distinct brightness values so hardware writes are observable.
    let mut base_p = ucc_config::default_office_profile();
    base_p.id = "modeb-base".to_string();
    base_p.name = "Mode B Base".to_string();
    base_p.display.use_brightness = true;
    base_p.display.brightness = 45;
    assert!(backend.save_custom_profile(&serde_json::to_string(&base_p).unwrap()));
    assert!(backend.set_active_profile("modeb-base"));
    assert_eq!(
        mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "45"
    );

    let mut temp_p = ucc_config::default_high_performance_profile();
    temp_p.id = "modeb-temp".to_string();
    temp_p.name = "Mode B Temp".to_string();
    temp_p.display.use_brightness = true;
    temp_p.display.brightness = 80;
    assert!(backend.save_custom_profile(&serde_json::to_string(&temp_p).unwrap()));

    // 1. Live session acquires temporary profile lease via ExecuteActionJSON, then disconnects abruptly.
    let lease_payload =
        ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::SetTempProfile {
            profile_id: "modeb-temp".to_string(),
        });
    let lease_req = serde_json::to_string(&ucc_contracts::ActionRequest {
        id: lease_payload.action_id(),
        schema_version: ucc_contracts::CONTRACT_VERSION,
        idempotency_key: Some("modeb-session-temp-lease-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: lease_payload,
        lease: Some(ucc_contracts::LeaseSpec {
            scope: ucc_contracts::LeaseScope::SessionBound,
            ttl_ms: Some(30_000),
        }),
    })
    .unwrap();
    let lease_resp_str = backend.execute_action_json(
        &lease_req,
        ":1.modeb-client",
        None,
        ucc_contracts::PrivilegeLevel::ManageHardware,
        true,
    );
    let lease_resp: ucc_contracts::ExecuteActionResponseDto =
        serde_json::from_str(&lease_resp_str).expect("valid ExecuteActionResponseDto");
    assert!(
        matches!(lease_resp.outcome, ucc_contracts::ActionOutcome::Applied { .. }),
        "session client must acquire temporary profile lease through live entrypoint: {lease_resp:?}"
    );
    assert_eq!(
        mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "80"
    );

    backend.on_client_disconnected(":1.modeb-client");

    // 2. Profile recovery after session drop restores base profile and keeps TxJournal clean & DAG-valid.
    let active_after_drop: ucc_core::UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(
        active_after_drop.id, "modeb-base",
        "abrupt session disconnect must recover base profile"
    );
    assert_eq!(
        mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "45",
        "hardware brightness must be restored to base profile after session disconnect"
    );
    let clean_replay = backend.tx_journal().replay_and_recover().unwrap();
    assert!(
        clean_replay.unresolved_tx_ids.is_empty(),
        "live profile apply + session-drop recovery must leave zero unresolved journal txs"
    );
    // Verify every per-(tx_id, op_id) transition written to tx_journal.json strictly follows WriteState DAG.
    let mut prev_state_by_tx: std::collections::BTreeMap<(u64, u64), ucc_contracts::WriteState> =
        std::collections::BTreeMap::new();
    for (tx_id, entry) in &clean_replay.valid_entries {
        if let Some(&prev) = prev_state_by_tx.get(&(*tx_id, entry.op_id.0)) {
            assert!(
                prev == entry.state || prev.can_transition_to(entry.state),
                "live journal violated WriteState 1-hop DAG: tx={tx_id} {prev:?} -> {:?}",
                entry.state
            );
        }
        prev_state_by_tx.insert((*tx_id, entry.op_id.0), entry.state);
    }

    // 3. Final journal write failure (ENOSPC after hardware brightness write):
    //    must return false, suppress ProfileChanged, preserve active_profile, latch durability_unknown,
    //    and leave an unresolved record on TxJournal::replay_and_recover().
    let mut sig_rx = backend.subscribe_signals();
    while sig_rx.try_recv().is_ok() {}
    let settings_before = backend.get_settings_json();

    hooked_sysfs.arm_enospc.store(true, Ordering::Release);
    assert!(
        !backend.set_active_profile("modeb-temp"),
        "final journal write failure must fail closed (return false)"
    );
    assert_eq!(
        mock_sysfs.read(&bl_dir.join("brightness")).unwrap().trim(),
        "80",
        "hardware brightness write occurred before final journal write failure"
    );
    let active_after_fail: ucc_core::UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).unwrap();
    assert_eq!(
        active_after_fail.id, "modeb-base",
        "active_profile must not advance when final journal persistence fails"
    );
    assert_eq!(
        backend.get_settings_json(),
        settings_before,
        "in-memory settings must not commit when final journal persistence fails"
    );
    let mut emitted_profile_changed = 0usize;
    while let Ok(ev) = sig_rx.try_recv() {
        if matches!(ev, DbusSignalEvent::ProfileChanged { .. }) {
            emitted_profile_changed += 1;
        }
    }
    assert_eq!(
        emitted_profile_changed, 0,
        "ProfileChanged must not be emitted on final journal write failure"
    );
    assert!(backend.facade().is_profile_journal_blocked());
    let unresolved_replay = backend.tx_journal().replay_and_recover().unwrap();
    assert_eq!(
        unresolved_replay.unresolved_tx_ids.len(),
        1,
        "final journal write failure must leave 1 unresolved tx for restart recovery"
    );
    backend.tx_journal().set_inject_enospc(false);
    assert!(
        !backend.set_active_profile("modeb-base"),
        "latched durability_unknown must block subsequent mutations until recovery"
    );
}

#[test]
fn r4_w5_1_base_profile_commit_emits_profile_applied_event() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    // Establish a known base profile first, then drain any initial state events.
    assert!(
        backend.set_active_profile(ucc_config::PROFILE_ID_OFFICE),
        "initial set_active_profile(office) must succeed"
    );

    let mut state_rx = backend.facade().event_bus().subscribe_state();
    while state_rx.try_recv().is_ok() {}

    // Switching to a distinct base profile must commit StateStore and emit exactly one
    // SystemEvent::ProfileApplied with the new profile_id on EventBus.
    assert!(
        backend.set_active_profile(ucc_config::PROFILE_ID_QUIET),
        "set_active_profile(quiet) must succeed"
    );

    let mut applied_profiles = Vec::new();
    while let Ok(ev) = state_rx.try_recv() {
        if let ucc_contracts::SystemEvent::ProfileApplied { profile_id, .. } = ev {
            applied_profiles.push(profile_id);
        }
    }
    assert_eq!(
        applied_profiles,
        vec![ucc_config::PROFILE_ID_QUIET.to_string()],
        "base profile commit via set_active_profile must emit exactly one SystemEvent::ProfileApplied"
    );

    let snap = backend.facade().state_store().snapshot();
    assert_eq!(snap.desired.base_profile_id, ucc_config::PROFILE_ID_QUIET);
    assert_eq!(snap.desired.active_profile_id, ucc_config::PROFILE_ID_QUIET);
    assert_eq!(
        snap.applied.committed_profile_id.as_deref(),
        Some(ucc_config::PROFILE_ID_QUIET)
    );
}

#[test]
fn r4_w6_1_sync_committed_base_profile_with_emission_reports_emitted_flag() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();
    let facade = backend.facade();

    // Establish a known base/active profile and drain initial state events.
    facade.sync_committed_base_profile(ucc_config::PROFILE_ID_OFFICE, false, false);
    let mut state_rx = facade.event_bus().subscribe_state();
    while state_rx.try_recv().is_ok() {}

    let commit_epoch = AtomicU64::new(1);

    // 1. Changing active_profile_id with a matching epoch returns (true, true) and emits ProfileApplied.
    let (not_stale, emitted) = facade.sync_committed_base_profile_at_epoch_with_emission(
        ucc_config::PROFILE_ID_QUIET,
        false,
        false,
        Some((&commit_epoch, 1)),
    );
    assert_eq!((not_stale, emitted), (true, true));
    let mut applied = Vec::new();
    while let Ok(ev) = state_rx.try_recv() {
        if let ucc_contracts::SystemEvent::ProfileApplied { profile_id, .. } = ev {
            applied.push(profile_id);
        }
    }
    assert_eq!(
        applied,
        vec![ucc_config::PROFILE_ID_QUIET.to_string()],
        "changing active_profile_id must emit exactly one ProfileApplied"
    );

    // 2. When active_profile_id already matches (e.g. after execute_profile_tx), returns (true, false)
    //    and emits no duplicate ProfileApplied.
    let pre_tx_snap = facade.state_store().load();
    let tx_report = facade.execute_profile_tx(
        ucc_daemon_core::TxRequest {
            target_profile_id: ucc_config::PROFILE_ID_HIGH_PERFORMANCE.to_string(),
            generation: pre_tx_snap
                .desired
                .revisions
                .profile_gen
                .max(pre_tx_snap.applied.committed_profile_gen)
                .saturating_add(1),
            expected_resource_rev: pre_tx_snap.published_revision,
            now_awake_ns: facade.clock().awake_now().as_nanos(),
            read_only_preview: false,
            software_only: true,
            steps: Vec::new(),
        },
        || ucc_daemon_core::PersistOutcome::Durable,
    );
    assert_eq!(tx_report.outcome, ucc_contracts::TxOutcome::Committed);
    while state_rx.try_recv().is_ok() {}

    let (not_stale_same, emitted_same) = facade.sync_committed_base_profile_at_epoch_with_emission(
        ucc_config::PROFILE_ID_HIGH_PERFORMANCE,
        false,
        false,
        Some((&commit_epoch, 1)),
    );
    assert_eq!((not_stale_same, emitted_same), (true, false));
    let mut dup_applied = 0usize;
    while let Ok(ev) = state_rx.try_recv() {
        if matches!(ev, ucc_contracts::SystemEvent::ProfileApplied { .. }) {
            dup_applied += 1;
        }
    }
    assert_eq!(
        dup_applied, 0,
        "matching active_profile_id after execute_profile_tx must not emit duplicate ProfileApplied"
    );

    // 3. Stale commit_epoch_guard returns (false, false) without mutating StateStore or emitting.
    commit_epoch.store(2, Ordering::SeqCst);
    let (not_stale_old, emitted_old) = facade.sync_committed_base_profile_at_epoch_with_emission(
        ucc_config::PROFILE_ID_OFFICE,
        false,
        false,
        Some((&commit_epoch, 1)),
    );
    assert_eq!((not_stale_old, emitted_old), (false, false));
    assert_eq!(
        facade.state_store().snapshot().desired.active_profile_id,
        ucc_config::PROFILE_ID_HIGH_PERFORMANCE,
        "stale commit_epoch_guard must not overwrite active_profile_id"
    );
    let mut stale_applied = 0usize;
    while let Ok(ev) = state_rx.try_recv() {
        if matches!(ev, ucc_contracts::SystemEvent::ProfileApplied { .. }) {
            stale_applied += 1;
        }
    }
    assert_eq!(
        stale_applied, 0,
        "stale commit_epoch_guard must not emit ProfileApplied"
    );
}

#[test]
fn temp_fan_curves_lease_reconciles_on_ttl_expiry_disconnect_and_power_change() {
    use ucc_contracts::{ActionOutcome, LeaseResource, LeaseScope};
    use ucc_hardware::MockPlatformBackend;

    let tmp = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let clock = Arc::new(MockClock::new());
    clock.set_awake_now(10_000_000_000);
    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::clone(&clock),
    );
    backend.facade().mark_running(false);

    let fan_payload = serde_json::json!({
        "fan_profiles_json": r#"{"tableCPU":[{"temp":40,"speed":25},{"temp":80,"speed":90}],"tableGPU":[{"temp":40,"speed":25},{"temp":80,"speed":90}]}"#
    });

    // 1. TTL expiry reconciles TempFanCurves back to reverted state.
    let ttl_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(5_000),
            payload: fan_payload.clone(),
        }),
        lease: None,
    })
    .unwrap();
    let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &ttl_req,
        ":1.fan-ttl",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(resp.outcome, ActionOutcome::Applied { .. }),
        "TempFanCurves TTL lease must apply: {resp:?}"
    );
    assert!(!backend.facade().needs_temp_fan_curves_reconcile());

    clock.set_awake_now(20_000_000_000);
    assert!(
        backend.facade().needs_temp_fan_curves_reconcile(),
        "expired TempFanCurves lease must require reconciliation"
    );
    backend.reconcile_expired_temp_profile_leases();
    assert!(
        !backend.facade().needs_temp_fan_curves_reconcile(),
        "reconcile_expired_temp_profile_leases must revert expired TempFanCurves lease"
    );

    // 2. SessionBound disconnect revokes and reconciles TempFanCurves.
    let sess_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: fan_payload.clone(),
        }),
        lease: None,
    })
    .unwrap();
    let sess_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &sess_req,
        ":1.fan-sess",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(sess_resp.outcome, ActionOutcome::Applied { .. }));
    backend.on_dbus_client_disconnected(":1.fan-sess");
    assert!(
        !backend.facade().needs_temp_fan_curves_reconcile(),
        "disconnecting session owner must revoke and revert TempFanCurves lease"
    );

    // 3. Power-state change revokes and reconciles revoke_on_power_state_change TempFanCurves.
    let pwr_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: fan_payload,
        }),
        lease: None,
    })
    .unwrap();
    let pwr_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &pwr_req,
        ":1.fan-pwr",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(pwr_resp.outcome, ActionOutcome::Applied { .. }));
    backend.reconcile_temp_profile_leases_on_power_change();
    assert!(
        !backend.facade().needs_temp_fan_curves_reconcile(),
        "power-state change must revoke and revert TempFanCurves lease"
    );
}

#[test]
fn temp_fan_curves_reconcile_respects_suspend_and_delete_profile_avoids_arbiter_deadlock() {
    use ucc_contracts::{ActionOutcome, LeaseResource, LeaseScope};
    use ucc_hardware::MockPlatformBackend;

    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(MockClock::new());
    clock.set_awake_now(10_000_000_000);
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    let backend = Arc::new(make_test_backend_with_sysfs(
        dir.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::clone(&clock),
    ));
    backend.facade().mark_running(false);

    let fan_payload = serde_json::json!({
        "fan_profiles_json": r#"{"tableCPU":[{"temp":40,"speed":25},{"temp":80,"speed":90}],"tableGPU":[{"temp":40,"speed":25},{"temp":80,"speed":90}]}"#
    });
    let make_fan_lease_req = |scope: LeaseScope, ttl_ms: Option<u64>| {
        serde_json::to_string(&ActionRequest {
            id: ActionId::new("core.lease.acquire"),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope,
                ttl_ms,
                payload: fan_payload.clone(),
            }),
            lease: None,
        })
        .unwrap()
    };

    // 1) Suspend while an active (non-expired) TempFanCurves lease with
    // `revoke_on_power_state_change = false` is held: on_system_suspend() clears
    // applied_temp_fan_lease while effective_lease remains Some(...), so
    // `needs_temp_fan_curves_reconcile()` stays genuinely true during suspend.
    // `reconcile_temp_fan_curves_leases()` must bail out cleanly without degrading StateStore.
    let _safety_fan_lease = backend
        .facade()
        .lease_manager()
        .acquire_with_deadline(
            ucc_contracts::LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: ucc_contracts::LeasePriority::Safety,
                principal: ucc_contracts::CallerPrincipal::unix_uid(
                    1000,
                    Some(":1.fan-w2".to_string()),
                ),
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: fan_payload.clone(),
            },
            10_000_000_000,
            ucc_core::clock::BootTimestamp::new([0; 16], 0),
            false,
        )
        .expect("acquire non-power-bound TempFanCurves lease");
    backend.reconcile_temp_fan_curves_leases();
    assert!(!backend.facade().needs_temp_fan_curves_reconcile());

    backend.on_system_suspend();
    assert!(
        backend.facade().needs_temp_fan_curves_reconcile(),
        "active TempFanCurves lease must still need reconciliation after suspend clears applied state"
    );
    backend.reconcile_temp_fan_curves_leases();
    assert_ne!(
        backend.facade().state_store().snapshot().transition_status,
        ucc_daemon_core::TransitionStatus::PartialDegraded,
        "suspended reconcile_temp_fan_curves_leases must not mark StateStore PartialDegraded"
    );
    assert!(
        backend.facade().needs_temp_fan_curves_reconcile(),
        "suspended reconcile_temp_fan_curves_leases must bail out without mutating lease state"
    );

    // Expire the lease, resume, and verify reconciliation clears it cleanly.
    clock.set_awake_now(20_000_000_000);
    let epoch = backend.begin_sleep_epoch();
    backend.on_system_resume_epoch(epoch);
    backend.reconcile_temp_fan_curves_leases();
    let leases_dto: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.fan-w2", Some(1000))).unwrap();
    assert!(leases_dto.leases.is_empty());
    assert!(!backend.facade().needs_temp_fan_curves_reconcile());

    // 2) Both persistent base-profile switches (set_active_profile) and non-base profile
    // switches (set_temp_profile) must revoke ExplicitOrProfileBound TempFanCurves leases
    // so they cannot resurrect on subsequent telemetry polls.
    let resp2: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &make_fan_lease_req(LeaseScope::ExplicitOrProfileBound, None),
        ":1.fan-w2",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(resp2.outcome, ActionOutcome::Applied { .. }));
    assert!(backend.set_active_profile(ucc_config::PROFILE_ID_QUIET));
    let leases_after_switch: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.fan-w2", Some(1000))).unwrap();
    assert!(
        leases_after_switch
            .leases
            .iter()
            .all(|l| l.resource != LeaseResource::TempFanCurves),
        "set_active_profile must revoke ExplicitOrProfileBound TempFanCurves leases"
    );

    let resp2b: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &make_fan_lease_req(LeaseScope::ExplicitOrProfileBound, None),
        ":1.fan-w2",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(resp2b.outcome, ActionOutcome::Applied { .. }));
    assert!(backend.set_temp_profile(ucc_config::PROFILE_ID_HIGH_PERFORMANCE));
    let leases_after_temp: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.fan-w2", Some(1000))).unwrap();
    assert!(
        leases_after_temp
            .leases
            .iter()
            .all(|l| l.resource != LeaseResource::TempFanCurves),
        "set_temp_profile must revoke ExplicitOrProfileBound TempFanCurves leases"
    );
    assert!(backend.set_temp_profile(""));

    // 3) CAS CoreCommand::DeleteCustomProfile must NOT 3-way deadlock when:
    //    - an active TempProfile lease targets the deleted custom profile (so
    //      revoke_temp_profile_leases_for_profile returns > 0 and sets reconcile_leases = true), AND
    //    - an active SessionBound TempFanCurves lease survives the fallback profile switch (so
    //      clear_applied_temp_fan_lease() leaves needs_temp_fan_curves_reconcile() == true and
    //      forces reconcile_temp_fan_curves_only() -> enter_non_cas_in_flight() to execute).
    let custom_id = "cas-del-deadlock-prof";
    let custom_profile = serde_json::json!({
        "id": custom_id,
        "name": "CAS Delete Deadlock Test",
        "description": "temp custom profile",
        "display": { "brightness": 50, "useBrightness": false, "refreshRate": -1, "useRefRate": false, "xResolution": -1, "yResolution": -1, "useResolution": false },
        "cpu": { "onlineCores": 0, "useMaxPerfGov": false, "scalingMinFrequency": -1, "scalingMaxFrequency": -1, "governor": "powersave", "energyPerformancePreference": "balance_performance", "noTurbo": false },
        "webcam": { "status": true, "useStatus": false },
        "fan": { "useControl": true, "fanProfile": "Balanced", "offsetFanspeed": 0, "sameSpeed": false, "autoControlWC": false },
        "odmProfile": { "name": "" },
        "odmPowerLimits": { "tdpValues": [] },
        "nvidiaPowerCTRLProfile": { "cTGPOffset": 0 }
    });
    assert!(
        backend.save_custom_profile(&custom_profile.to_string()),
        "custom profile must save"
    );
    let temp_profile_lease_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: serde_json::json!({ "profile_id": custom_id }),
        }),
        lease: None,
    })
    .unwrap();
    let tp_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &temp_profile_lease_req,
        ":1.fan-w2",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(tp_resp.outcome, ActionOutcome::Applied { .. }),
        "TempProfile lease acquisition must succeed, got {:?}",
        tp_resp.outcome
    );

    // Acquire an SessionBound TempFanCurves lease that survives profile switch so
    // needs_temp_fan_curves_reconcile() remains true after delete_custom_profile_impl().
    let resp3: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &make_fan_lease_req(LeaseScope::SessionBound, None),
        ":1.fan-w2",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(resp3.outcome, ActionOutcome::Applied { .. }));

    let expected_rev = backend.facade().state_store().snapshot().published_revision;
    let cas_delete_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.delete_custom"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: Some(expected_rev),
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::DeleteCustomProfile {
            profile_id: custom_id.to_string(),
        }),
        lease: None,
    })
    .unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let backend_clone = Arc::clone(&backend);
    let handle = std::thread::spawn(move || {
        let out = backend_clone.execute_action_json(
            &cas_delete_req,
            ":1.fan-w2",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        );
        let _ = tx.send(out);
    });
    let cas_raw = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("CAS DeleteCustomProfile must not deadlock on TempFanCurves lease reconciliation");
    handle.join().unwrap();
    let cas_resp: ExecuteActionResponseDto = serde_json::from_str(&cas_raw).unwrap();
    assert!(
        matches!(cas_resp.outcome, ActionOutcome::Applied { .. }),
        "CAS DeleteCustomProfile should succeed without deadlock, got {:?}",
        cas_resp.outcome
    );
    let leases_after_delete: ucc_contracts::GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.fan-w2", Some(1000))).unwrap();
    assert!(
        leases_after_delete
            .leases
            .iter()
            .all(|l| l.resource != LeaseResource::TempProfile),
        "CAS DeleteCustomProfile must revoke TempProfile lease targeting deleted custom profile"
    );
    assert!(
        leases_after_delete
            .leases
            .iter()
            .any(|l| l.resource == LeaseResource::TempFanCurves),
        "SessionBound TempFanCurves lease must survive DeleteCustomProfile"
    );
    assert!(
        !backend.facade().needs_temp_fan_curves_reconcile(),
        "deferred post-CAS lease reconciliation must re-apply SessionBound TempFanCurves lease"
    );
}

#[test]
fn r10_a2_002_legacy_fan_methods_blocked_by_temp_fan_curves_lease_and_unblocked_after_release() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    let lease_curves = r#"{"tableCPU":[{"temp":40,"speed":30},{"temp":80,"speed":85}],"tableGPU":[{"temp":40,"speed":35},{"temp":80,"speed":90}]}"#;
    let acquire_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": lease_curves }),
        }),
        lease: None,
    };
    let acq_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&acquire_req).unwrap(),
        ":1.r10-fan",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    let lease_id = match acq_resp.outcome {
        ActionOutcome::Applied { ref data, .. } => data["lease_id"]
            .as_u64()
            .expect("AcquireLease must return lease_id"),
        other => panic!("expected Applied for TempFanCurves lease, got {other:?}"),
    };
    assert!(backend.has_temporary_fan_curves());

    // While TempFanCurves lease is active, all 4 legacy D-Bus fan methods must be rejected.
    let cpu_pts = r#"[{"temp":45,"speed":40},{"temp":85,"speed":95}]"#;
    let gpu_pts = r#"[{"temp":45,"speed":45},{"temp":85,"speed":95}]"#;
    let apply_json = r#"{"tableCPU":[{"temp":45,"speed":40},{"temp":85,"speed":95}]}"#;
    assert!(
        !backend.set_fan_profile_cpu(cpu_pts),
        "SetFanProfileCPU must be rejected while TempFanCurves lease is active"
    );
    assert!(
        !backend.set_fan_profile_dgpu(gpu_pts),
        "SetFanProfileDGPU must be rejected while TempFanCurves lease is active"
    );
    assert!(
        !backend.apply_fan_profiles(apply_json),
        "ApplyFanProfiles must be rejected while TempFanCurves lease is active"
    );
    assert!(
        !backend.revert_fan_profiles(),
        "RevertFanProfiles must be rejected while TempFanCurves lease is active"
    );
    assert!(
        backend.has_temporary_fan_curves(),
        "TempFanCurves lease hardware state must remain intact after rejected legacy calls"
    );

    // Release the TempFanCurves lease.
    let release_req = ActionRequest {
        id: ActionId::new("core.lease.release"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::ReleaseLease { lease_id }),
        lease: None,
    };
    let rel_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&release_req).unwrap(),
        ":1.r10-fan",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(matches!(rel_resp.outcome, ActionOutcome::Applied { .. }));
    assert!(!backend.has_temporary_fan_curves());

    // After ReleaseLease, all 4 legacy D-Bus fan methods must succeed again.
    assert!(
        backend.set_fan_profile_cpu(cpu_pts),
        "SetFanProfileCPU must succeed after TempFanCurves lease is released"
    );
    assert!(backend.has_temporary_fan_curves());
    assert!(
        backend.set_fan_profile_dgpu(gpu_pts),
        "SetFanProfileDGPU must succeed after TempFanCurves lease is released"
    );
    assert!(
        backend.apply_fan_profiles(apply_json),
        "ApplyFanProfiles must succeed after TempFanCurves lease is released"
    );
    assert!(
        backend.revert_fan_profiles(),
        "RevertFanProfiles must succeed after TempFanCurves lease is released"
    );
    assert!(!backend.has_temporary_fan_curves());
}

#[test]
fn r2_01_execute_action_json_rejects_already_disconnected_dbus_sender() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    let dead_sender = ":1.r201-dead";
    backend.on_dbus_client_disconnected(dead_sender);

    // Late ExecuteActionJSON acquiring a SessionBound lease from an already-disconnected `:1.x`
    // must be rejected immediately with non-retryable ValidationError before ActionExecutor runs.
    let session_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("r2-01-dead-sender".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({ "profile_id": "performance" }),
        }),
        lease: None,
    };
    let resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&session_req).unwrap(),
        dead_sender,
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        matches!(
            resp.outcome,
            ActionOutcome::Rejected(ref e)
                if e.code == ucc_contracts::ActionErrorCode::ValidationError && !e.retryable
        ),
        "expected non-retryable ValidationError for already-disconnected D-Bus sender, got {:?}",
        resp.outcome
    );

    let active: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.observer", Some(1000))).unwrap();
    assert!(
        active.leases.is_empty(),
        "rejected disconnected sender must not create any active lease"
    );
}

#[test]
fn r10_a2_003_concurrent_charge_thresholds_preserve_start_less_than_end_invariant() {
    use ucc_hardware::Sysfs as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let sysfs = Arc::new(MockSysfs::new());
    let bat = tmp.path().join("sys/class/power_supply/BAT0");
    let start_path = bat.join("charge_control_start_threshold");
    let end_path = bat.join("charge_control_end_threshold");
    sysfs.set_file(bat.join("type"), "Battery\n");
    sysfs.set_file(&start_path, "40\n");
    sysfs.set_file(&end_path, "80\n");

    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let lighting = Arc::new(MockLightingTransport::new());
    let clock = Arc::new(MockClock::new());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "r10-a2-003-test".into(),
            platform,
            sysfs: Arc::clone(&sysfs) as Arc<dyn ucc_hardware::Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(clock),
    );
    backend.activate_hardware();

    // Race SetChargeStartThreshold(70) against SetChargeEndThreshold(60) across multiple rounds.
    // Both are individually valid against the initial (40, 80) state, so without serialization and
    // under-lock peer re-read they could both succeed and leave start=70 >= end=60 in sysfs.
    for _round in 0..20 {
        sysfs.set_file(&start_path, "40\n");
        sysfs.set_file(&end_path, "80\n");
        assert!(backend.set_charge_start_threshold(40));
        assert!(backend.set_charge_end_threshold(80));

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b1 = Arc::clone(&backend);
        let bar1 = Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            bar1.wait();
            b1.set_charge_start_threshold(70)
        });
        let b2 = Arc::clone(&backend);
        let bar2 = Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            bar2.wait();
            b2.set_charge_end_threshold(60)
        });

        let ok_start = t1.join().expect("start thread");
        let ok_end = t2.join().expect("end thread");
        assert!(
            !(ok_start && ok_end),
            "concurrent SetChargeStartThreshold(70) and SetChargeEndThreshold(60) must not both succeed"
        );
        let final_start: i32 = sysfs
            .read(&start_path)
            .expect("read start")
            .trim()
            .parse()
            .expect("parse start");
        let final_end: i32 = sysfs
            .read(&end_path)
            .expect("read end")
            .trim()
            .parse()
            .expect("parse end");
        assert!(
            final_start < final_end,
            "sysfs invariant start < end violated: start={final_start}, end={final_end}"
        );
    }
}

#[test]
fn ucc_24_post_activation_arbiter_free_fenced_and_p0_latch_block_writes_fail_closed() {
    use ucc_contracts::OwnershipState;
    use ucc_hardware::{DeviceVendor, PlatformBackend as _, PlatformWrite};

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut caps = PlatformCapabilities::default();
    caps.device.vendor = DeviceVendor::Uniwill;
    caps.device.webcam_switch = true;
    caps.device.fan_control = true;
    caps.device.number_of_fans = 2;
    let mock = Arc::new(MockPlatformBackend::new(caps));
    mock.set_webcam(true).expect("seed webcam");
    mock.set_fan_temp(0, 65);
    mock.set_fan_temp(1, 60);

    let backend = make_test_backend_with_sysfs(
        tmp.path(),
        Arc::clone(&mock),
        Arc::new(MockSysfs::new()),
        Arc::new(MockClock::new()),
    );
    backend.activate_hardware();

    let initial_epoch = backend
        .facade()
        .allows_claimed_runtime_mutation()
        .expect("activated Running backend must have a claimed runtime epoch");
    assert!(backend.facade().allows_mutation());

    // Enable manual fan control so tick_fans_once emits PlatformWrite::SetFanSpeed when admitted.
    let mut prof = ucc_config::default_office_profile();
    prof.id = "ucc24_fan_ctrl".to_string();
    prof.name = "UCC24 Fan Ctrl".to_string();
    prof.fan.use_control = true;
    prof.fan.table_cpu = vec![
        ucc_core::FanPoint::new(40, 35),
        ucc_core::FanPoint::new(80, 90),
    ];
    prof.fan.table_gpu = vec![
        ucc_core::FanPoint::new(40, 35),
        ucc_core::FanPoint::new(80, 90),
    ];
    assert!(backend
        .add_custom_profile(&serde_json::to_string(&prof).expect("serialize custom profile")));
    assert!(backend.set_active_profile("ucc24_fan_ctrl"));

    // Baseline while Claimed: run_arbited_write (via set_webcam) and tick_fans_once execute.
    assert!(backend.set_webcam(false));
    assert!(!mock.read_webcam().expect("read webcam"));
    let journal_before_baseline_fan = mock.journal().len();
    let _ = backend.tick_fans_once();
    assert!(
        mock.journal()[journal_before_baseline_fan..]
            .iter()
            .any(|w| matches!(w, PlatformWrite::SetFanSpeed { .. })),
        "baseline tick_fans_once must write fan speed while Claimed"
    );

    // 1. After activate_hardware(), releasing arbiter to Free must fail-closed (no Free bypass).
    let _ = backend
        .facade()
        .arbiter()
        .release_ownership(OwnershipState::Free);
    assert!(backend.facade().allows_claimed_runtime_mutation().is_none());
    let writes_before_free = mock.journal().len();
    assert!(
        !backend.set_webcam(true),
        "run_arbited_write must fail closed when arbiter is Free after activation"
    );
    let _ = backend.tick_fans_once();
    assert_eq!(
        mock.journal().len(),
        writes_before_free,
        "Free arbiter after activation must invoke 0 actuator writes in run_arbited_write and tick_fans_once"
    );

    // 2. Re-claiming advances epoch; engaging P0 fence sets Fenced + p0_latch_active and blocks writes.
    let reclaimed_epoch = backend
        .facade()
        .arbiter()
        .claim_ownership()
        .expect("re-claim ownership");
    assert!(reclaimed_epoch > initial_epoch);
    assert_eq!(
        backend.facade().allows_claimed_runtime_mutation(),
        Some(reclaimed_epoch)
    );
    let _ = backend
        .facade()
        .arbiter()
        .engage_p0_fence(OwnershipState::Fenced(0));
    assert!(backend.facade().arbiter().p0_latch_active());
    assert!(!backend.facade().allows_mutation());
    assert!(backend.facade().allows_claimed_runtime_mutation().is_none());

    let writes_before_fence = mock.journal().len();
    assert!(
        !backend.set_webcam(true),
        "run_arbited_write must fail closed when arbiter is Fenced with P0 latch active"
    );
    let _ = backend.tick_fans_once();
    assert_eq!(
        mock.journal().len(),
        writes_before_fence,
        "Fenced/P0-latched arbiter must invoke 0 actuator writes"
    );
}

#[test]
fn ucc_27_degraded_dbus_watcher_rejects_and_revokes_session_bound_leases() {
    use std::sync::atomic::Ordering;
    use ucc_contracts::ActionErrorCode;
    use uccd::backend::DbusWatcherState;

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    // Healthy watcher admits D-Bus SessionBound leases and power requests.
    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
    assert!(backend.is_dbus_session_lease_admitted());

    let dbus_session_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("ucc27-dbus-session-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let r_dbus: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&dbus_session_req).expect("serialize dbus session req"),
        ":1.270",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .expect("parse dbus session resp");
    assert!(matches!(r_dbus.outcome, ActionOutcome::Applied { .. }));

    let dbus_explicit_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "reason": "ucc27-explicit-before-degrade" }),
        }),
        lease: None,
    };
    let r_exp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&dbus_explicit_req).expect("serialize explicit req"),
        ":1.270",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .expect("parse explicit resp");
    assert!(matches!(r_exp.outcome, ActionOutcome::Applied { .. }));

    let pipe_session_req = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({
                "fan_profiles_json": r#"{"tableCPU":[{"temp":40,"speed":30},{"temp":80,"speed":80}],"tableGPU":[{"temp":40,"speed":30},{"temp":80,"speed":80}]}"#
            }),
        }),
        lease: None,
    };
    let r_pipe: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&pipe_session_req).expect("serialize pipe session req"),
        "IU:pid:2700",
        None,
        PrivilegeLevel::Control,
        true,
    ))
    .expect("parse pipe session resp");
    assert!(matches!(r_pipe.outcome, ActionOutcome::Applied { .. }));

    assert!(backend.register_power_request_with_sender(":1.271", "ucc27-app", "render", "ac"));

    let owners = backend.active_dbus_session_owners();
    assert!(owners.contains(&":1.270".to_string()));
    assert!(owners.contains(&":1.271".to_string()));
    assert!(
        !owners.iter().any(|o| o.starts_with("IU:")),
        "Named Pipe sessions must not be listed as D-Bus owners: {owners:?}"
    );

    // Transition watcher to Degraded: reject new D-Bus SessionBound leases fail-closed,
    // while keeping ExplicitOrProfileBound and Named Pipe SessionBound working.
    backend.set_dbus_watcher_state(DbusWatcherState::Degraded);
    assert!(!backend.is_dbus_session_lease_admitted());

    let denied_dbus_req = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("ucc27-dbus-session-denied".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let r_denied: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&denied_dbus_req).expect("serialize denied dbus req"),
        ":1.272",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .expect("parse denied dbus resp");
    assert!(
        matches!(
            r_denied.outcome,
            ActionOutcome::Rejected(ref e)
                if e.code == ActionErrorCode::HardwareUnavailable && e.retryable
        ),
        "Degraded watcher must reject new D-Bus SessionBound lease with retryable HardwareUnavailable: {r_denied:?}"
    );
    assert!(
        !backend.set_temp_profile("quiet"),
        "legacy SetTempProfile must reject while D-Bus watcher is Degraded"
    );
    assert!(
        !backend.register_power_request_with_sender(":1.272", "ucc27-denied", "reason", "ac"),
        "legacy D-Bus RegisterPowerRequest must reject while D-Bus watcher is Degraded"
    );

    // Explicit D-Bus lease and Named Pipe SessionBound lease must still succeed while Degraded.
    let explicit_while_degraded = ActionRequest {
        id: ActionId::new("core.lease.acquire"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
            payload: json!({ "reason": "ucc27-explicit-while-degraded" }),
        }),
        lease: None,
    };
    let r_exp2: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&explicit_while_degraded).expect("serialize explicit2 req"),
        ":1.272",
        Some(1001),
        PrivilegeLevel::Control,
        false,
    ))
    .expect("parse explicit2 resp");
    assert!(
        matches!(r_exp2.outcome, ActionOutcome::Applied { .. }),
        "ExplicitOrProfileBound lease must still be admitted while D-Bus watcher is Degraded: {r_exp2:?}"
    );

    let pipe_while_degraded = ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("ucc27-pipe-while-degraded".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    };
    let r_pipe2: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &serde_json::to_string(&pipe_while_degraded).expect("serialize pipe2 req"),
        "IU:pid:2701",
        None,
        PrivilegeLevel::Control,
        true,
    ))
    .expect("parse pipe2 resp");
    assert!(
        matches!(r_pipe2.outcome, ActionOutcome::Applied { .. }),
        "Named Pipe SessionBound lease must still be admitted while D-Bus watcher is Degraded: {r_pipe2:?}"
    );

    // Fail-closed revocation must immediately revoke all D-Bus SessionBound leases & power requests
    // and trigger disconnect reconcile, while preserving Explicit and Named Pipe leases.
    let disc_handle = backend.disconnect_reconcile_handle();
    disc_handle.0.store(false, Ordering::SeqCst);
    assert!(
        backend.revoke_all_dbus_session_leases_fail_closed(),
        "fail-closed revocation must report revoked D-Bus session state"
    );
    assert!(
        disc_handle.0.load(Ordering::SeqCst),
        "fail-closed revocation must trigger disconnect reconcile"
    );
    assert!(
        backend.active_dbus_session_owners().is_empty(),
        "all D-Bus SessionBound leases and D-Bus power requests must be revoked"
    );
    assert!(
        !backend.revoke_all_dbus_session_leases_fail_closed(),
        "subsequent fail-closed revocation must be an idempotent no-op"
    );

    let active_after: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json("root", Some(0)))
            .expect("parse active leases after fail-closed revoke");
    assert!(
        active_after.leases.iter().all(|l| {
            l.scope != LeaseScope::SessionBound
                || l.session
                    .as_ref()
                    .is_some_and(|s| !s.connection_id.starts_with(':'))
        }),
        "no D-Bus SessionBound lease may survive fail-closed revocation: {:?}",
        active_after.leases
    );
    assert!(
        active_after
            .leases
            .iter()
            .any(|l| l.scope == LeaseScope::ExplicitOrProfileBound),
        "ExplicitOrProfileBound leases must survive D-Bus fail-closed revocation"
    );
    assert!(
        active_after.leases.iter().any(|l| {
            l.scope == LeaseScope::SessionBound
                && l.session
                    .as_ref()
                    .is_some_and(|s| s.connection_id == "IU:pid:2700")
        }),
        "Named Pipe SessionBound leases must survive D-Bus fail-closed revocation"
    );
}

#[test]
fn r5_allows_resume_reconcile_blocks_p0_latch_and_post_activation_free() {
    use ucc_contracts::OwnershipState;
    use uccd::backend::MutationGatePolicy;

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();
    assert!(backend.was_hardware_activated());

    let facade = backend.facade();
    assert!(facade.allows_resume_reconcile());
    assert!(facade.allows_claimed_resume_reconcile().is_some());
    assert!(facade.allows_runtime_mutation(true));
    assert!(facade.allows_runtime_resume_reconcile(true));
    assert!(backend
        .check_mutation_gate(MutationGatePolicy::PreLock)
        .is_ok());

    // Post-activation Free ownership must fail closed for runtime mutations and resume reconcile.
    let (own_free, _) = facade.arbiter().release_ownership(OwnershipState::Free);
    assert_eq!(own_free, OwnershipState::Free);
    assert!(facade.allows_claimed_runtime_mutation().is_none());
    assert!(facade.allows_claimed_resume_reconcile().is_none());
    assert!(!facade.allows_runtime_mutation(true));
    assert!(!facade.allows_runtime_resume_reconcile(true));
    assert!(backend
        .check_mutation_gate(MutationGatePolicy::PreLock)
        .is_err());
    assert!(backend
        .check_mutation_gate(MutationGatePolicy::UnderHwLock)
        .is_err());

    // Active P0 safety latch must block allows_resume_reconcile() even if ownership is Free.
    let _ = facade.arbiter().engage_p0_fence(OwnershipState::Fenced(0));
    let _ = facade.arbiter().release_ownership(OwnershipState::Free);
    assert!(facade.arbiter().p0_latch_active());
    assert!(!facade.allows_resume_reconcile());
    assert!(facade.allows_claimed_resume_reconcile().is_none());
    assert!(!facade.allows_runtime_resume_reconcile(false));
    assert!(!facade.allows_runtime_resume_reconcile(true));
}

#[test]
fn r6_try_mark_running_rejects_resuming_to_running_transition() {
    use ucc_daemon_core::lifecycle::ResumeSafetyCheck;

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    backend.on_system_suspend();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Suspended
    );
    assert!(
        !backend.facade().try_mark_running(false),
        "try_mark_running(false) must reject Suspended -> Running"
    );
    assert!(
        !backend.facade().try_mark_running(true),
        "try_mark_running(true) must reject Suspended -> Running"
    );
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Suspended
    );

    backend.facade().mark_resuming();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Resuming
    );

    assert!(
        !backend.facade().try_mark_running(false),
        "try_mark_running(false) must reject Resuming -> Running"
    );
    assert!(
        !backend.facade().try_mark_running(true),
        "try_mark_running(true) must reject Resuming -> Running"
    );
    backend.mark_startup_degraded(true);
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Resuming,
        "mark_startup_degraded must not transition Resuming -> Running"
    );

    assert!(
        backend
            .facade()
            .try_mark_running_from_resume(false, ResumeSafetyCheck::AutoVerified, true,),
        "try_mark_running_from_resume must remain the sole Resuming -> Running path"
    );
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Running
    );

    backend.shutdown();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Stopped
    );
    assert!(
        !backend.facade().try_mark_running(false),
        "try_mark_running(false) must reject Stopped -> Running"
    );
    assert!(
        !backend.facade().try_mark_running(true),
        "try_mark_running(true) must reject Stopped -> Running"
    );
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Stopped
    );
}

#[test]
fn r7_dbus_watcher_epoch_aba_protection_and_power_request_degraded_gate() {
    use uccd::backend::DbusWatcherState;

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = build_backend(tmp.path());
    backend.activate_hardware();

    // Same-state Unattached -> Unattached must NOT advance epoch.
    let (st_u0, ep_u0) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st_u0, DbusWatcherState::Unattached);
    backend.set_dbus_watcher_state(DbusWatcherState::Unattached);
    let (st_u1, ep_u1) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st_u1, DbusWatcherState::Unattached);
    assert_eq!(
        ep_u1, ep_u0,
        "Unattached -> Unattached must not advance epoch"
    );

    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
    let (st1_init, ep1_init) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st1_init, DbusWatcherState::Healthy);
    assert!(ep1_init > ep_u1);

    // Same-state Healthy -> Healthy MUST advance epoch.
    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
    let (st1, ep1) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st1, DbusWatcherState::Healthy);
    assert!(ep1 > ep1_init, "Healthy -> Healthy must advance epoch");
    assert_eq!(
        backend.is_dbus_session_lease_admitted_with_epoch(),
        Some(ep1)
    );

    // Transition Healthy -> Degraded: epoch advances and admission fails closed.
    backend.set_dbus_watcher_state(DbusWatcherState::Degraded);
    let (st_deg_init, ep_deg_init) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st_deg_init, DbusWatcherState::Degraded);
    assert!(ep_deg_init > ep1);

    // Same-state Degraded -> Degraded MUST advance epoch.
    backend.set_dbus_watcher_state(DbusWatcherState::Degraded);
    let (st_deg, ep_deg) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st_deg, DbusWatcherState::Degraded);
    assert!(
        ep_deg > ep_deg_init,
        "Degraded -> Degraded must advance epoch"
    );
    assert_eq!(backend.is_dbus_session_lease_admitted_with_epoch(), None);

    // While Degraded, D-Bus power request registration must fail closed while local succeeds.
    assert!(
        !backend.register_power_request_with_sender(":1.701", "aba-app", "render", "ac"),
        "D-Bus power request must be rejected while watcher is Degraded"
    );
    assert!(
        !backend
            .active_dbus_session_owners()
            .contains(&":1.701".to_string()),
        "rejected D-Bus sender must not appear in active_dbus_session_owners"
    );
    assert!(
        backend.register_power_request_with_sender("local", "local-app", "render", "ac"),
        "non-D-Bus local power request must remain admitted while watcher is Degraded"
    );

    // Transition Degraded -> Healthy (ABA): epoch strictly advances beyond ep1 so in-flight
    // post-commit checks detect the intervening Degraded window.
    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
    let (st2, ep2) = backend.facade().dbus_watcher_state_and_epoch();
    assert_eq!(st2, DbusWatcherState::Healthy);
    assert!(ep2 > ep_deg);
    assert_ne!(ep1, ep2);
    assert_eq!(
        backend.is_dbus_session_lease_admitted_with_epoch(),
        Some(ep2)
    );

    // Re-registering once Healthy succeeds, and subsequent Degraded + fail-closed revoke clears it.
    assert!(backend.register_power_request_with_sender(":1.701", "aba-app", "render", "ac"));
    assert!(backend
        .active_dbus_session_owners()
        .contains(&":1.701".to_string()));
    backend.set_dbus_watcher_state(DbusWatcherState::Degraded);
    assert!(backend.revoke_all_dbus_session_leases_fail_closed());
    assert!(
        !backend
            .active_dbus_session_owners()
            .contains(&":1.701".to_string()),
        "D-Bus power request must be revoked fail-closed on Degraded"
    );
    assert!(
        !backend.register_power_request_with_sender(":1.701", "aba-app", "render", "ac"),
        "D-Bus power request must stay rejected after Degraded revocation"
    );
}

#[test]
fn ucc30_resuming_to_suspending_direct_transition_and_ucc14_lazy_nvml_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use ucc_contracts::LifecycleState;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let platform = Arc::new(MockPlatformBackend::uniwill_default());
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "ucc30-ucc14-test".into(),
            platform: platform.clone(),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: cfg,
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.activate_hardware();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Running
    );

    // UCC-30: Running -> Suspended -> Resuming -> Suspending -> Suspended directly via LifecycleCoordinator.
    backend.on_system_suspend();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Suspended
    );
    backend.facade().mark_resuming();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Resuming
    );
    backend.on_system_suspend();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Suspended,
        "UCC-30: Resuming -> Suspending -> Suspended must succeed directly without FSM workaround"
    );

    // UCC-14: While GPU is in D3cold (`GpuSuspended`), lazy NVML init remains retryable;
    // once `NoGpuFound` is observed, lazy NVML init stops retrying permanently.
    backend.on_system_resume();
    backend.reset_nvml_unavailable_for_test();
    let calls = AtomicUsize::new(0);
    assert!(!backend.try_lazy_init_nvml_with(|| {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(ucc_hardware::NvmlError::GpuSuspended)
    }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!backend.try_lazy_init_nvml_with(|| {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(ucc_hardware::NvmlError::NoGpuFound)
    }));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "GpuSuspended must not permanently disable lazy NVML retry"
    );
    assert!(!backend.try_lazy_init_nvml_with(|| {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(ucc_hardware::NvmlError::GpuSuspended)
    }));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "NoGpuFound must permanently disable further lazy NVML retries"
    );
}

#[test]
fn r9_ucc02_warning_policy_blocks_deadman_renewal_and_normal_allows() {
    use std::time::Duration;
    use ucc_daemon_core::ThermalSafetyState;
    use ucc_hardware::PlatformBackend;

    for fan_control_enabled in [true, false] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = cfg.load().expect("load default settings");
        settings.fan_control_enabled = Some(fan_control_enabled);
        cfg.save(&settings).expect("save settings");

        let clock = Arc::new(MockClock::new());
        clock.set_boot_id([0x91; 16]);
        let platform = Arc::new(MockPlatformBackend::uniwill_default());
        platform.set_mock_deadman_lease_claimed(true);
        platform.set_fan_temp(0, 55);
        platform.set_fan_temp(1, 50);
        platform.set_fan_speed(0, 40);
        platform.set_fan_speed(1, 40);

        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "r9-ucc02-warning-deadman".into(),
            platform: platform.clone(),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: cfg,
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::clone(&clock) as Arc<dyn ucc_hardware::Clock>);
        backend.facade().mark_running(false);

        assert_eq!(platform.deadman_last_proof_cycle_seq(), 0);
        assert_eq!(platform.mock_heartbeat_count(), 0);

        // 1. ThermalSafetyState::Warning must block deadman lease renewal on both active and passive paths.
        let _ = backend.facade().state_store().commit_transition(|st| {
            st.observed.thermal_safety = ThermalSafetyState::Warning;
        });
        assert_eq!(
            backend.facade().thermal_safety_state(),
            ThermalSafetyState::Warning
        );
        clock.advance(Duration::from_millis(200));
        let _ = backend.tick_fans_once();
        assert_eq!(
            platform.deadman_last_proof_cycle_seq(),
            0,
            "Warning must NOT advance deadman proof cycle seq (fan_control_enabled={fan_control_enabled})"
        );
        assert_eq!(
            platform.mock_heartbeat_count(),
            0,
            "Warning must NOT renew deadman lease (fan_control_enabled={fan_control_enabled})"
        );

        // 2. ThermalSafetyState::Normal with fresh sensors and valid fan speed readback allows renewal.
        let _ = backend.facade().state_store().commit_transition(|st| {
            st.observed.thermal_safety = ThermalSafetyState::Normal;
        });
        assert_eq!(
            backend.facade().thermal_safety_state(),
            ThermalSafetyState::Normal
        );
        clock.advance(Duration::from_millis(200));
        let snap_normal = backend.tick_fans_once();
        assert!(
            !snap_normal.fallback_auto,
            "Normal cycle should not fall back to auto (fan_control_enabled={fan_control_enabled})"
        );
        let seq_after_normal = platform.deadman_last_proof_cycle_seq();
        assert!(
            seq_after_normal > 0,
            "Normal with fresh sensors and valid fan readback must advance deadman proof cycle seq (fan_control_enabled={fan_control_enabled})"
        );
        assert_eq!(
            platform.mock_heartbeat_count(),
            1,
            "Normal cycle must renew deadman lease once (fan_control_enabled={fan_control_enabled})"
        );

        // 3. Re-entering ThermalSafetyState::Warning freezes the proof cycle seq again.
        let _ = backend.facade().state_store().commit_transition(|st| {
            st.observed.thermal_safety = ThermalSafetyState::Warning;
        });
        clock.advance(Duration::from_millis(200));
        let _ = backend.tick_fans_once();
        assert_eq!(
            platform.deadman_last_proof_cycle_seq(),
            seq_after_normal,
            "Re-entering Warning must keep deadman proof cycle seq frozen (fan_control_enabled={fan_control_enabled})"
        );
        assert_eq!(
            platform.mock_heartbeat_count(),
            1,
            "Re-entering Warning must NOT emit another deadman heartbeat (fan_control_enabled={fan_control_enabled})"
        );

        // 4. Multi-channel sensor failure (fan 0 valid, fan 1 invalid/0°C) in Normal state
        //    must block deadman lease renewal on both active and passive paths.
        let _ = backend.facade().state_store().commit_transition(|st| {
            st.observed.thermal_safety = ThermalSafetyState::Normal;
        });
        platform.set_fan_temp(0, 55);
        platform.set_fan_temp(1, 0);
        clock.advance(Duration::from_millis(200));
        let _ = backend.tick_fans_once();
        assert_eq!(
            platform.deadman_last_proof_cycle_seq(),
            seq_after_normal,
            "Fan 1 invalid/0°C must block deadman proof cycle seq (fan_control_enabled={fan_control_enabled})"
        );
        assert_eq!(
            platform.mock_heartbeat_count(),
            1,
            "Fan 1 invalid/0°C must NOT renew deadman lease (fan_control_enabled={fan_control_enabled})"
        );
        platform.set_fan_temp(1, 50);
    }

    // 5. Passive path (`fan_control_enabled == false`) missing `speeds_percent[1]` must block
    //    deadman lease renewal, and restoring fan 1 speed readback must allow renewal.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
        let mut settings = cfg.load().expect("load default settings");
        settings.fan_control_enabled = Some(false);
        cfg.save(&settings).expect("save settings");

        let clock = Arc::new(MockClock::new());
        clock.set_boot_id([0x92; 16]);
        let caps = MockPlatformBackend::uniwill_default().capabilities();
        let platform = Arc::new(MockPlatformBackend::new(caps));
        platform.set_mock_deadman_lease_claimed(true);
        platform.set_fan_temp(0, 55);
        platform.set_fan_temp(1, 50);
        platform.set_fan_speed(0, 40);
        // Intentionally omit `platform.set_fan_speed(1, ...)` so `speeds_percent[1]` is `None`.

        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "r9-ucc02-passive-missing-speed1".into(),
            platform: platform.clone(),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: cfg,
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::clone(&clock) as Arc<dyn ucc_hardware::Clock>);
        backend.facade().mark_running(false);

        clock.advance(Duration::from_millis(200));
        let snap_missing = backend.tick_fans_once();
        assert_eq!(
            snap_missing.speeds_percent.first().copied().flatten(),
            Some(40)
        );
        assert!(
            snap_missing
                .speeds_percent
                .get(1)
                .copied()
                .flatten()
                .is_none(),
            "fan 1 speed readback should be missing before set_fan_speed(1, ..)"
        );
        assert_eq!(
            platform.deadman_last_proof_cycle_seq(),
            0,
            "passive path missing speeds_percent[1] must NOT advance deadman proof cycle seq"
        );
        assert_eq!(
            platform.mock_heartbeat_count(),
            0,
            "passive path missing speeds_percent[1] must NOT renew deadman lease"
        );

        platform.set_fan_speed(1, 40);
        clock.advance(Duration::from_millis(200));
        let _ = backend.tick_fans_once();
        assert!(
            platform.deadman_last_proof_cycle_seq() > 0,
            "passive path with restored speeds_percent[1] must advance deadman proof cycle seq"
        );
        assert_eq!(
            platform.mock_heartbeat_count(),
            1,
            "passive path with restored speeds_percent[1] must renew deadman lease once"
        );
    }
}

#[test]
fn r9_r5_p1_activate_hardware_does_not_clear_active_suspend_fence() {
    use ucc_contracts::OwnershipState;

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = ConfigManager::with_custom_path(tmp.path().join("settings.json"));
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "r9-r5-p1-activation-fence".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: cfg,
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );

    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Starting
    );

    // Engage the P0 suspend fence while startup activation is still in `Starting`.
    backend.mark_suspending_immediate();
    assert!(
        matches!(
            backend.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Revoking(_)
        ),
        "mark_suspending_immediate must engage P0 Revoking fence"
    );
    assert!(backend.facade().arbiter().p0_latch_active());
    assert!(!backend.facade().allows_mutation());

    // Calling mark_startup_degraded(true) while suspending must NOT call try_mark_running or clear the P0 fence.
    backend.mark_startup_degraded(true);
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Starting,
        "mark_startup_degraded(true) during active suspend must not transition Starting -> Running"
    );
    assert!(
        matches!(
            backend.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Revoking(_)
        ),
        "mark_startup_degraded(true) during active suspend must preserve P0 Revoking fence"
    );
    assert!(backend.facade().arbiter().p0_latch_active());
    assert!(!backend.facade().allows_mutation());

    // Calling mark_startup_degraded_if_pending() while suspending must also preserve the P0 fence.
    let _ = backend.mark_startup_degraded_if_pending();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Starting,
        "mark_startup_degraded_if_pending() during active suspend must not transition Starting -> Running"
    );
    assert!(
        matches!(
            backend.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Revoking(_)
        ),
        "mark_startup_degraded_if_pending() during active suspend must preserve P0 Revoking fence"
    );
    assert!(backend.facade().arbiter().p0_latch_active());

    // Calling activate_hardware() while suspending must abort and preserve the P0 Revoking fence.
    backend.activate_hardware();
    assert_eq!(
        backend.facade().state_store().load().observed.lifecycle,
        LifecycleState::Starting,
        "activate_hardware() during active suspend must not transition Starting -> Running"
    );
    assert!(
        matches!(
            backend.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Revoking(_)
        ),
        "activate_hardware() during active suspend must preserve P0 Revoking fence"
    );
    assert!(backend.facade().arbiter().p0_latch_active());
    assert!(!backend.facade().allows_mutation());

    // Part 2: `thermal_watchdog_fenced` engaged during `Starting` must likewise be preserved by
    // `mark_startup_degraded`, `mark_startup_degraded_if_pending`, and `activate_hardware`.
    {
        use std::time::Duration;
        let tmp_wd = tempfile::tempdir().expect("tempdir");
        let cfg_wd = ConfigManager::with_custom_path(tmp_wd.path().join("settings.json"));
        let clock_wd = Arc::new(MockClock::new());
        let platform_wd = Arc::new(MockPlatformBackend::uniwill_default());
        platform_wd.set_fan_temp_error(0);
        platform_wd.set_fan_temp_error(1);
        let backend_wd = Arc::new(
            LiveUccdBackend::new(UccdDependencies {
                device_name: "r9-r5-p1-thermal-watchdog-fence".into(),
                platform: platform_wd,
                sysfs: Arc::new(MockSysfs::new()),
                lighting_transport: Arc::new(MockLightingTransport::new()),
                config_manager: cfg_wd,
                sys_root: tmp_wd.path().to_path_buf(),
                telemetry_config: TelemetryConfig {
                    sys_root: tmp_wd.path().to_path_buf(),
                    ..Default::default()
                },
                power_devices: PowerDeviceController::new(
                    tmp_wd.path().join("sys"),
                    tmp_wd.path().join("proc"),
                    default_process_runner(),
                    tmp_wd.path().join("bin"),
                ),
                lid_policy: Default::default(),
            })
            .with_clock(Arc::clone(&clock_wd) as Arc<dyn ucc_hardware::Clock>),
        );
        assert_eq!(
            backend_wd.facade().state_store().load().observed.lifecycle,
            LifecycleState::Starting
        );
        // Seed a valid thermal sample, advance past the 3s watchdog boundary, and tick with sensor errors
        // so `tick_fans_once()` sets `thermal_watchdog_fenced = true` and engages `Fenced(0)`.
        backend_wd
            .facade()
            .record_thermal_sample(Some(50.0), Some(50.0));
        clock_wd.advance(Duration::from_secs(4));
        let _ = backend_wd.tick_fans_once();
        assert!(
            matches!(
                backend_wd.facade().arbiter().ownership_and_epoch().0,
                OwnershipState::Fenced(_)
            ),
            "thermal watchdog escalation must engage P0 Fenced during Starting, got {:?}",
            backend_wd.facade().arbiter().ownership_and_epoch().0
        );
        assert!(backend_wd.facade().arbiter().p0_latch_active());

        backend_wd.mark_startup_degraded(true);
        assert_eq!(
            backend_wd.facade().state_store().load().observed.lifecycle,
            LifecycleState::Starting,
            "mark_startup_degraded(true) under thermal_watchdog_fenced must stay Starting"
        );
        assert!(matches!(
            backend_wd.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Fenced(_)
        ));
        assert!(backend_wd.facade().arbiter().p0_latch_active());

        let _ = backend_wd.mark_startup_degraded_if_pending();
        assert_eq!(
            backend_wd.facade().state_store().load().observed.lifecycle,
            LifecycleState::Starting,
            "mark_startup_degraded_if_pending() under thermal_watchdog_fenced must stay Starting"
        );
        assert!(matches!(
            backend_wd.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Fenced(_)
        ));
        assert!(backend_wd.facade().arbiter().p0_latch_active());

        backend_wd.activate_hardware();
        assert_eq!(
            backend_wd.facade().state_store().load().observed.lifecycle,
            LifecycleState::Starting,
            "activate_hardware() under thermal_watchdog_fenced must not transition Starting -> Running"
        );
        assert!(
            matches!(
                backend_wd.facade().arbiter().ownership_and_epoch().0,
                OwnershipState::Fenced(_)
            ),
            "activate_hardware() under thermal_watchdog_fenced must preserve P0 Fenced"
        );
        assert!(backend_wd.facade().arbiter().p0_latch_active());
    }

    // Part 3: Vendor-unsupported path in `activate_hardware()` must also respect active suspend
    // fence under `fence_transition_lock`.
    {
        let tmp_unsup = tempfile::tempdir().expect("tempdir");
        let backend_unsup = build_backend(tmp_unsup.path());
        assert_eq!(
            backend_unsup
                .facade()
                .state_store()
                .load()
                .observed
                .lifecycle,
            LifecycleState::Starting
        );
        backend_unsup.mark_suspending_immediate();
        assert!(matches!(
            backend_unsup.facade().arbiter().ownership_and_epoch().0,
            OwnershipState::Revoking(_)
        ));
        assert!(backend_unsup.facade().arbiter().p0_latch_active());

        backend_unsup.activate_hardware();
        assert_eq!(
            backend_unsup.facade().state_store().load().observed.lifecycle,
            LifecycleState::Starting,
            "vendor-unsupported activate_hardware() during suspend must not transition Starting -> Running"
        );
        assert!(
            matches!(
                backend_unsup.facade().arbiter().ownership_and_epoch().0,
                OwnershipState::Revoking(_)
            ),
            "vendor-unsupported activate_hardware() during suspend must preserve P0 Revoking fence"
        );
        assert!(backend_unsup.facade().arbiter().p0_latch_active());
        assert!(!backend_unsup.facade().allows_mutation());
    }
}

#[test]
fn r10_r6_p1_concurrent_watcher_change_during_m16_session_bound_action() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use ucc_config::{PROFILE_ID_HIGH_PERFORMANCE, PROFILE_ID_OFFICE, PROFILE_ID_QUIET};
    use ucc_contracts::ActionErrorCode;
    use ucc_hardware::{PlatformBackend, PlatformBackendKind, PlatformCapabilities, PlatformError};
    use uccd::backend::DbusWatcherState;

    type OneShotHook = Box<dyn FnOnce() + Send>;

    struct WatcherHookPlatform {
        inner: Arc<MockPlatformBackend>,
        on_hw_write: Mutex<Option<OneShotHook>>,
        hook_fired: AtomicBool,
    }

    impl WatcherHookPlatform {
        fn new(inner: Arc<MockPlatformBackend>) -> Self {
            Self {
                inner,
                on_hw_write: Mutex::new(None),
                hook_fired: AtomicBool::new(false),
            }
        }

        fn fire_once(&self) {
            let hook = self
                .on_hw_write
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(f) = hook {
                self.hook_fired.store(true, Ordering::SeqCst);
                f();
            }
        }
    }

    impl PlatformBackend for WatcherHookPlatform {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn set_fan_speed_percent(&self, fan_idx: usize, percent: u8) -> Result<(), PlatformError> {
            self.fire_once();
            self.inner.set_fan_speed_percent(fan_idx, percent)
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.inner.set_fans_auto()
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.fire_once();
            self.inner.set_tdp(index, watts)
        }
        fn read_perf_profile(&self) -> Result<i32, PlatformError> {
            self.inner.read_perf_profile()
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.fire_once();
            self.inner.set_perf_profile(profile_code)
        }
        fn read_webcam(&self) -> Result<bool, PlatformError> {
            self.inner.read_webcam()
        }
        fn set_webcam(&self, enabled: bool) -> Result<(), PlatformError> {
            self.fire_once();
            self.inner.set_webcam(enabled)
        }
        fn read_tcc_offset(&self) -> Result<u8, PlatformError> {
            self.inner.read_tcc_offset()
        }
        fn set_tcc_offset(&self, offset: u8) -> Result<(), PlatformError> {
            self.fire_once();
            self.inner.set_tcc_offset(offset)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.fire_once();
            self.inner.set_mode(mode)
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let inner = Arc::new(MockPlatformBackend::uniwill_default());
    let platform = Arc::new(WatcherHookPlatform::new(Arc::clone(&inner)));
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "r10-r6-p1-watcher-aba".into(),
            platform: platform.clone(),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.activate_hardware();
    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);

    let base_profile_id = backend
        .facade()
        .state_store()
        .load()
        .desired
        .active_profile_id
        .clone();
    let target_a = if base_profile_id == PROFILE_ID_OFFICE {
        PROFILE_ID_HIGH_PERFORMANCE
    } else {
        PROFILE_ID_OFFICE
    };
    assert_ne!(base_profile_id, target_a);
    assert_ne!(base_profile_id, PROFILE_ID_QUIET);

    // Subcase A: Healthy -> Degraded -> Healthy ABA mid-flight during SessionBound SetTempProfile.
    let aba_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("r10-aba-idem-1".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: target_a.to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    })
    .unwrap();
    {
        let backend_hook = Arc::clone(&backend);
        *platform.on_hw_write.lock().unwrap() = Some(Box::new(move || {
            backend_hook.set_dbus_watcher_state(DbusWatcherState::Degraded);
            backend_hook.set_dbus_watcher_state(DbusWatcherState::Healthy);
        }));
    }
    let aba_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &aba_req,
        ":1.610",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        platform.hook_fired.load(Ordering::SeqCst),
        "watcher ABA hook must fire mid-flight during hardware apply"
    );
    assert!(
        matches!(
            aba_resp.outcome,
            ActionOutcome::Rejected(ref e)
                if e.code == ActionErrorCode::HardwareUnavailable && e.retryable
        ),
        "mid-flight watcher ABA must reject with HardwareUnavailable, got: {aba_resp:?}"
    );
    let leases_after_aba: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json(":1.610", Some(1000))).unwrap();
    assert!(
        leases_after_aba.leases.is_empty(),
        "mid-flight watcher ABA must leave no active lease: {:?}",
        leases_after_aba.leases
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .load()
            .desired
            .active_profile_id,
        base_profile_id,
        "temp profile must be reconciled back to base profile after mid-flight watcher ABA"
    );

    // Retry with the EXACT SAME idempotency_key after recovery must succeed cleanly
    // (proving ActionExecutor did NOT cache Applied under the caller's idempotency_key).
    let retry_aba_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &aba_req,
            ":1.610",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(
        matches!(retry_aba_resp.outcome, ActionOutcome::Applied { .. }),
        "retry with same idempotency_key after ABA recovery must succeed: {retry_aba_resp:?}"
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .load()
            .desired
            .active_profile_id,
        target_a
    );
    backend.on_dbus_client_disconnected(":1.610");
    assert_eq!(
        backend
            .facade()
            .state_store()
            .load()
            .desired
            .active_profile_id,
        base_profile_id
    );

    // Subcase B: Healthy -> Degraded mid-flight during SessionBound SetTempProfile, then recovery.
    platform.hook_fired.store(false, Ordering::SeqCst);
    let deg_req = serde_json::to_string(&ActionRequest {
        id: ActionId::new("core.profile.set_temp"),
        schema_version: CONTRACT_VERSION,
        idempotency_key: Some("r10-deg-idem-2".to_string()),
        expected_revision: None,
        deadline_ms: None,
        payload: ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: PROFILE_ID_QUIET.to_string(),
        }),
        lease: Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
    })
    .unwrap();
    {
        let backend_hook = Arc::clone(&backend);
        *platform.on_hw_write.lock().unwrap() = Some(Box::new(move || {
            backend_hook.set_dbus_watcher_state(DbusWatcherState::Degraded);
        }));
    }
    let deg_resp: ExecuteActionResponseDto = serde_json::from_str(&backend.execute_action_json(
        &deg_req,
        ":1.611",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    ))
    .unwrap();
    assert!(
        platform.hook_fired.load(Ordering::SeqCst),
        "watcher Degraded hook must fire mid-flight during hardware apply"
    );
    assert!(
        matches!(
            deg_resp.outcome,
            ActionOutcome::Rejected(ref e)
                if e.code == ActionErrorCode::HardwareUnavailable && e.retryable
        ),
        "mid-flight watcher Degraded must reject with HardwareUnavailable, got: {deg_resp:?}"
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .load()
            .desired
            .active_profile_id,
        base_profile_id,
        "temp profile must be reconciled back to base profile after mid-flight Degraded"
    );

    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
    let retry_deg_resp: ExecuteActionResponseDto =
        serde_json::from_str(&backend.execute_action_json(
            &deg_req,
            ":1.611",
            Some(1000),
            PrivilegeLevel::Control,
            false,
        ))
        .unwrap();
    assert!(
        matches!(retry_deg_resp.outcome, ActionOutcome::Applied { .. }),
        "retry with same idempotency_key after Degraded -> Healthy recovery must succeed: {retry_deg_resp:?}"
    );
    assert_eq!(
        backend
            .facade()
            .state_store()
            .load()
            .desired
            .active_profile_id,
        PROFILE_ID_QUIET
    );
}

#[test]
fn r10_r6_p2_concurrent_power_request_disconnect_and_watcher_aba() {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    use ucc_daemon_core::{ArbiterPriority, HardwareDomain};
    use uccd::backend::DbusWatcherState;

    struct Gate {
        state: Mutex<(bool, bool)>,
        cvar: Condvar,
    }
    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cvar: Condvar::new(),
            })
        }
        fn arrive_and_wait(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = true;
            self.cvar.notify_all();
            while !g.1 {
                let (guard, timeout) = self
                    .cvar
                    .wait_timeout(g, Duration::from_secs(10))
                    .unwrap_or_else(|e| e.into_inner());
                g = guard;
                assert!(!timeout.timed_out(), "Gate::arrive_and_wait timed out");
            }
        }
        fn wait_until_entered(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while !g.0 {
                let (guard, timeout) = self
                    .cvar
                    .wait_timeout(g, Duration::from_secs(10))
                    .unwrap_or_else(|e| e.into_inner());
                g = guard;
                assert!(!timeout.timed_out(), "Gate::wait_until_entered timed out");
            }
        }
        fn release(&self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.1 = true;
            self.cvar.notify_all();
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let backend = Arc::new(
        LiveUccdBackend::new(UccdDependencies {
            device_name: "r10-r6-p2-power-req".into(),
            platform: Arc::new(MockPlatformBackend::uniwill_default()),
            sysfs: Arc::new(MockSysfs::new()),
            lighting_transport: Arc::new(MockLightingTransport::new()),
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: Default::default(),
        })
        .with_clock(Arc::new(MockClock::new())),
    );
    backend.activate_hardware();
    backend.set_dbus_watcher_state(DbusWatcherState::Healthy);

    // Subcase A: Mid-flight `on_dbus_client_disconnected` during `register_power_request_with_sender`.
    {
        let gate = Gate::new();
        let arbiter_h = Arc::clone(backend.facade().arbiter());
        let gate_h = Arc::clone(&gate);
        let holder = std::thread::spawn(move || {
            assert!(
                arbiter_h
                    .execute_sync(
                        HardwareDomain::Ec,
                        ArbiterPriority::P2Interactive,
                        None,
                        Duration::from_secs(5),
                        move |_token| {
                            gate_h.arrive_and_wait();
                        },
                    )
                    .is_ok(),
                "holder must acquire EC arbiter"
            );
        });
        gate.wait_until_entered();

        let backend_c = Arc::clone(&backend);
        let caller = std::thread::spawn(move || {
            backend_c.register_power_request_with_sender(":1.901", "disc-app", "render", "ac")
        });

        let mut queued = false;
        for _ in 0..500 {
            if backend.facade().arbiter().queued_count(HardwareDomain::Ec) >= 1 {
                queued = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !queued {
            gate.release();
            let _ = holder.join();
            let _ = caller.join();
            panic!(
                "register_power_request_with_sender must enqueue on EC arbiter after pinning in-flight tracker"
            );
        }

        backend.on_dbus_client_disconnected(":1.901");
        gate.release();
        holder.join().unwrap();
        assert!(
            !caller.join().unwrap(),
            "mid-flight disconnect must reject register_power_request_with_sender"
        );
        let policy: serde_json::Value =
            serde_json::from_str(&backend.get_power_policy_json()).unwrap();
        assert!(
            policy["registered_apps"].as_array().unwrap().is_empty(),
            "mid-flight disconnect must leave no orphaned power request: {policy}"
        );
        assert!(!backend
            .active_dbus_session_owners()
            .contains(&":1.901".to_string()));
    }

    // Subcase B: Mid-flight `Healthy -> Degraded -> Healthy` ABA during `register_power_request_with_sender`.
    {
        let gate = Gate::new();
        let arbiter_h = Arc::clone(backend.facade().arbiter());
        let gate_h = Arc::clone(&gate);
        let holder = std::thread::spawn(move || {
            assert!(
                arbiter_h
                    .execute_sync(
                        HardwareDomain::Ec,
                        ArbiterPriority::P2Interactive,
                        None,
                        Duration::from_secs(5),
                        move |_token| {
                            gate_h.arrive_and_wait();
                        },
                    )
                    .is_ok(),
                "holder must acquire EC arbiter"
            );
        });
        gate.wait_until_entered();

        let backend_c = Arc::clone(&backend);
        let caller = std::thread::spawn(move || {
            backend_c.register_power_request_with_sender(":1.902", "aba-app", "render", "ac")
        });

        let mut queued = false;
        for _ in 0..500 {
            if backend.facade().arbiter().queued_count(HardwareDomain::Ec) >= 1 {
                queued = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !queued {
            gate.release();
            let _ = holder.join();
            let _ = caller.join();
            panic!(
                "register_power_request_with_sender must enqueue on EC arbiter after pinning watcher epoch"
            );
        }

        backend.set_dbus_watcher_state(DbusWatcherState::Degraded);
        backend.set_dbus_watcher_state(DbusWatcherState::Healthy);
        gate.release();
        holder.join().unwrap();
        assert!(
            !caller.join().unwrap(),
            "mid-flight watcher ABA must reject register_power_request_with_sender"
        );
        let policy: serde_json::Value =
            serde_json::from_str(&backend.get_power_policy_json()).unwrap();
        assert!(
            policy["registered_apps"].as_array().unwrap().is_empty(),
            "mid-flight watcher ABA must leave no orphaned power request: {policy}"
        );
        assert!(!backend
            .active_dbus_session_owners()
            .contains(&":1.902".to_string()));

        // Fresh registration after ABA recovery succeeds and cleans up on disconnect.
        assert!(backend.register_power_request_with_sender(":1.902", "aba-app", "render", "ac"));
        backend.on_dbus_client_disconnected(":1.902");
        let policy_clean: serde_json::Value =
            serde_json::from_str(&backend.get_power_policy_json()).unwrap();
        assert!(policy_clean["registered_apps"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    // Subcase C: Concurrent mid-flight `on_client_disconnected` for Named Pipe `pipe:...`
    // while `register_power_request_with_sender` is blocked inside `run_arbited_write`,
    // plus post-disconnect fresh registration and cleanup.
    {
        let gate = Gate::new();
        let arbiter_h = Arc::clone(backend.facade().arbiter());
        let gate_h = Arc::clone(&gate);
        let holder = std::thread::spawn(move || {
            assert!(
                arbiter_h
                    .execute_sync(
                        HardwareDomain::Ec,
                        ArbiterPriority::P2Interactive,
                        None,
                        Duration::from_secs(5),
                        move |_token| {
                            gate_h.arrive_and_wait();
                        },
                    )
                    .is_ok(),
                "holder must acquire EC arbiter"
            );
        });
        gate.wait_until_entered();

        let backend_c = Arc::clone(&backend);
        let caller = std::thread::spawn(move || {
            backend_c.register_power_request_with_sender("pipe:r10-903", "pipe-app", "render", "ac")
        });

        let mut queued = false;
        for _ in 0..500 {
            if backend.facade().arbiter().queued_count(HardwareDomain::Ec) >= 1 {
                queued = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if !queued {
            gate.release();
            let _ = holder.join();
            let _ = caller.join();
            panic!(
                "register_power_request_with_sender(pipe:r10-903) must enqueue on EC arbiter after pinning in-flight tracker"
            );
        }

        backend.on_client_disconnected("pipe:r10-903");
        gate.release();
        holder.join().unwrap();
        assert!(
            !caller.join().unwrap(),
            "mid-flight Named Pipe disconnect must signal in_flight_tracker and reject register_power_request_with_sender"
        );
        let policy_midflight: serde_json::Value =
            serde_json::from_str(&backend.get_power_policy_json()).unwrap();
        assert!(
            policy_midflight["registered_apps"]
                .as_array()
                .unwrap()
                .is_empty(),
            "mid-flight Named Pipe disconnect must leave zero registered apps: {policy_midflight}"
        );

        // Fresh Named Pipe registration after mid-flight disconnect succeeds and cleans up cleanly.
        assert!(backend.register_power_request_with_sender(
            "pipe:r10-903",
            "pipe-app",
            "render",
            "ac"
        ));
        let policy_before: serde_json::Value =
            serde_json::from_str(&backend.get_power_policy_json()).unwrap();
        assert_eq!(
            policy_before["registered_apps"].as_array().unwrap().len(),
            1
        );
        backend.on_client_disconnected("pipe:r10-903");
        let policy_after: serde_json::Value =
            serde_json::from_str(&backend.get_power_policy_json()).unwrap();
        assert!(
            policy_after["registered_apps"]
                .as_array()
                .unwrap()
                .is_empty(),
            "Named Pipe disconnect must remove power request without leaving orphans: {policy_after}"
        );
    }
}

#[test]
fn r10_p2_shutdown_and_emergency_handoff_without_fan_control_respects_ran_p0_port() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use ucc_hardware::{
        DeviceCapabilities, DeviceVendor, PlatformBackend, PlatformBackendKind,
        PlatformCapabilities, PlatformError, PlatformWrite,
    };

    struct NoFanControlPlatform {
        inner: Arc<MockPlatformBackend>,
        fans_auto_calls: AtomicUsize,
        fail_mode_enable: AtomicBool,
    }

    impl PlatformBackend for NoFanControlPlatform {
        fn kind(&self) -> PlatformBackendKind {
            self.inner.kind()
        }
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.inner.capabilities()
        }
        fn read_fan_temp(&self, fan_idx: usize) -> Result<i32, PlatformError> {
            self.inner.read_fan_temp(fan_idx)
        }
        fn read_fan_speed_percent(&self, fan_idx: usize) -> Result<u8, PlatformError> {
            self.inner.read_fan_speed_percent(fan_idx)
        }
        fn set_fan_speed_percent(
            &self,
            _fan_idx: usize,
            _percent: u8,
        ) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported("fan control unsupported"))
        }
        fn set_fans_auto(&self) -> Result<(), PlatformError> {
            self.fans_auto_calls.fetch_add(1, Ordering::SeqCst);
            Err(PlatformError::Unsupported("fan control unsupported"))
        }
        fn read_tdp(&self, index: usize) -> Result<i32, PlatformError> {
            self.inner.read_tdp(index)
        }
        fn read_tdp_limits(&self, index: usize) -> Result<(i32, i32), PlatformError> {
            self.inner.read_tdp_limits(index)
        }
        fn set_tdp(&self, index: usize, watts: i32) -> Result<(), PlatformError> {
            self.inner.set_tdp(index, watts)
        }
        fn set_perf_profile(&self, profile_code: i32) -> Result<(), PlatformError> {
            self.inner.set_perf_profile(profile_code)
        }
        fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
            if self.fail_mode_enable.load(Ordering::SeqCst) {
                return Err(PlatformError::Io {
                    context: "injected set_mode_enable failure",
                    source: std::io::Error::other("injected set_mode_enable failure"),
                });
            }
            self.inner.set_mode_enable(enable)
        }
        fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
            self.inner.set_mode(mode)
        }
        fn set_pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.set_pwup(enable, level)
        }
    }

    let build_no_fan_backend = |dir: &Path, name: &str| {
        let caps = PlatformCapabilities {
            backend: PlatformBackendKind::Mock,
            device: DeviceCapabilities {
                vendor: DeviceVendor::Uniwill,
                number_of_fans: 0,
                fan_control: false,
                tdp_control: true,
                ..DeviceCapabilities::default()
            },
            tdp_channels: 1,
            perf_profiles_available: 3,
        };
        let inner = Arc::new(MockPlatformBackend::new(caps));
        inner.set_tdp_limits(0, (15, 65));
        inner.set_tdp_value(0, 35);
        let platform = Arc::new(NoFanControlPlatform {
            inner: Arc::clone(&inner),
            fans_auto_calls: AtomicUsize::new(0),
            fail_mode_enable: AtomicBool::new(false),
        });
        let backend = Arc::new(
            LiveUccdBackend::new(UccdDependencies {
                device_name: name.into(),
                platform: platform.clone(),
                sysfs: Arc::new(MockSysfs::new()),
                lighting_transport: Arc::new(MockLightingTransport::new()),
                config_manager: ConfigManager::with_custom_path(dir.join("settings.json")),
                sys_root: dir.to_path_buf(),
                telemetry_config: TelemetryConfig {
                    sys_root: dir.to_path_buf(),
                    ..Default::default()
                },
                power_devices: PowerDeviceController::new(
                    dir.join("sys"),
                    dir.join("proc"),
                    default_process_runner(),
                    dir.join("bin"),
                ),
                lid_policy: Default::default(),
            })
            .with_clock(Arc::new(MockClock::new())),
        );
        backend.activate_hardware();
        (backend, inner, platform)
    };

    // 1. `shutdown_checked()` with `capabilities.device.fan_control == false`:
    //    `PlatformP0SafetyPort` runs `set_pwup` + `set_mode_enable(false)` (setting `ran_p0_port = true`)
    //    while `set_fans_auto()` returns `Unsupported` (`ran_fans_auto = false`).
    //    `ran_p0_port` prevents a duplicate `run_direct_p0_triad_guarded()` fallback.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (backend, inner, platform) = build_no_fan_backend(tmp.path(), "r10-no-fan-shutdown");
        inner.clear_journal();
        platform.fans_auto_calls.store(0, Ordering::SeqCst);

        assert!(backend.shutdown_checked().is_ok());
        assert_eq!(
            backend.facade().state_store().load().observed.lifecycle,
            LifecycleState::Stopped
        );
        let journal = inner.journal();
        let mode_disable_count = journal
            .iter()
            .filter(|w| matches!(w, PlatformWrite::SetModeEnable(false)))
            .count();
        assert_eq!(
            mode_disable_count, 1,
            "shutdown_checked() with fan_control==false must execute P0 mode_enable(false) exactly once via ran_p0_port (no duplicate direct triad): {journal:?}"
        );
        assert_eq!(
            platform.fans_auto_calls.load(Ordering::SeqCst),
            1,
            "shutdown_checked() must not re-run direct P0 triad when ran_p0_port already succeeded"
        );
    }

    // 2. `emergency_ec_handoff_checked()` with `capabilities.device.fan_control == false`:
    //    likewise honors `ran_p0_port` and avoids running a duplicate direct P0 triad.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (backend, inner, platform) = build_no_fan_backend(tmp.path(), "r10-no-fan-emergency");
        inner.clear_journal();
        platform.fans_auto_calls.store(0, Ordering::SeqCst);

        assert!(backend.emergency_ec_handoff_checked().is_ok());
        assert_eq!(
            backend.facade().state_store().load().observed.lifecycle,
            LifecycleState::Stopped
        );
        let journal = inner.journal();
        let mode_disable_count = journal
            .iter()
            .filter(|w| matches!(w, PlatformWrite::SetModeEnable(false)))
            .count();
        assert_eq!(
            mode_disable_count, 1,
            "emergency_ec_handoff_checked() with fan_control==false must execute P0 mode_enable(false) exactly once via ran_p0_port (no duplicate direct triad): {journal:?}"
        );
        assert_eq!(
            platform.fans_auto_calls.load(Ordering::SeqCst),
            1,
            "emergency_ec_handoff_checked() must not re-run direct P0 triad when ran_p0_port already succeeded"
        );
    }

    // 3. `UccdFacade::suspend_with_platform()` with `capabilities.device.fan_control == false`:
    //    - Clean suspend (`set_fans_auto` returns `Unsupported`, `set_pwup` & `set_mode_enable`
    //      succeed) -> `ran_p0_triad == true`.
    //    - Failing suspend (`set_mode_enable` returns an I/O error) -> `ran_p0_triad == false`
    //      (verifying the `R4-P2` fix).
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (backend, inner, platform) = build_no_fan_backend(tmp.path(), "r10-no-fan-suspend-ok");
        inner.clear_journal();
        platform.fans_auto_calls.store(0, Ordering::SeqCst);

        let (res, ran_p0_triad) = backend
            .facade()
            .suspend_with_platform(platform.clone(), false);
        let report = res.expect("clean !has_fan_control suspend_with_platform must succeed");
        assert!(
            report.all_ok(),
            "clean !has_fan_control suspend must report all_ok: {report:?}"
        );
        assert!(
            ran_p0_triad,
            "clean !has_fan_control suspend must return ran_p0_triad == true"
        );
        assert_eq!(
            platform.fans_auto_calls.load(Ordering::SeqCst),
            1,
            "clean !has_fan_control suspend must invoke set_fans_auto once"
        );
    }
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (backend, inner, platform) =
            build_no_fan_backend(tmp.path(), "r10-no-fan-suspend-fail");
        inner.clear_journal();
        platform.fans_auto_calls.store(0, Ordering::SeqCst);
        platform.fail_mode_enable.store(true, Ordering::SeqCst);

        let (res, ran_p0_triad) = backend
            .facade()
            .suspend_with_platform(platform.clone(), false);
        let report = res.expect(
            "failing !has_fan_control suspend_with_platform must return degraded P0TriadReport",
        );
        assert!(
            !report.mode_enable_ok && !report.all_ok(),
            "failing !has_fan_control suspend must report mode_enable failure: {report:?}"
        );
        assert!(
            !ran_p0_triad,
            "failing !has_fan_control suspend must return ran_p0_triad == false (R4-P2)"
        );
    }
}

#[test]
fn driver_health_reads_installed_version_with_production_sysfs_policy() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let marker_dir = tmp.path().join("usr/share/ucc");
    std::fs::create_dir_all(&marker_dir).expect("mkdir usr/share/ucc");
    let marker = marker_dir.join("installed_version");
    std::fs::write(&marker, "9.9.9\n").expect("write installed_version");

    let mut caps = PlatformCapabilities {
        backend: ucc_hardware::PlatformBackendKind::Uwcc,
        ..Default::default()
    };
    caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
    let mock = Arc::new(ucc_hardware::MockPlatformBackend::new(caps));
    let clock = Arc::new(MockClock::new());
    clock.set_awake_now(10_000_000_000);

    // Production RealSysfs rejects paths outside /sys and /proc; GetDriverHealthJSON must still
    // read usr/share/ucc/installed_version safely via O_NOFOLLOW regular-file open.
    let backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "p1-1-real-sysfs-health".into(),
        platform: mock,
        sysfs: Arc::new(ucc_hardware::RealSysfs),
        lighting_transport: Arc::new(MockLightingTransport::new()),
        config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
        sys_root: tmp.path().to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.path().to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.path().join("sys"),
            tmp.path().join("proc"),
            default_process_runner(),
            tmp.path().join("bin"),
        ),
        lid_policy: Default::default(),
    })
    .with_clock(clock);
    backend.facade().mark_running(false);

    let health: serde_json::Value =
        serde_json::from_str(&backend.get_driver_health_json()).expect("valid health json");
    assert_eq!(health["installedUccdVersion"], "9.9.9");
    assert_eq!(health["pendingRestart"], true);
    assert_eq!(health["healthy"], false);

    // Symlink at installed_version must be rejected even under production RealSysfs.
    #[cfg(unix)]
    {
        let target = tmp.path().join("real_ver");
        std::fs::write(&target, "8.8.8\n").expect("write target");
        std::fs::remove_file(&marker).expect("remove regular marker");
        std::os::unix::fs::symlink(&target, &marker).expect("symlink marker");

        let health_sym: serde_json::Value =
            serde_json::from_str(&backend.get_driver_health_json()).expect("valid health json");
        assert_eq!(health_sym["installedUccdVersion"], "unknown");
        assert_eq!(health_sym["pendingRestart"], false);
    }
}

#[test]
fn custom_only_settings_can_activate_builtin_profile() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let settings_path = tmp.path().join("settings.json");
    let custom = ucc_config::UccProfile::new("frixit-ac", "Frixit AC");

    let mut settings = ucc_config::UccSettings {
        profiles: std::collections::HashMap::new(),
        state_map: std::collections::HashMap::new(),
        ..Default::default()
    };
    settings.profiles.insert(custom.id.clone(), custom);
    settings
        .state_map
        .insert("power_ac".to_string(), "frixit-ac".to_string());
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&settings).expect("serialize settings"),
    )
    .expect("write settings.json");

    let mock = Arc::new(ucc_hardware::MockPlatformBackend::new(
        PlatformCapabilities::default(),
    ));
    let sysfs = Arc::new(MockSysfs::new());
    let clock = Arc::new(MockClock::new());
    clock.set_awake_now(10_000_000_000);

    let backend = make_test_backend_with_sysfs(tmp.path(), mock, sysfs, clock);
    backend.facade().mark_running(false);

    assert!(
        backend.set_active_profile("Office [Built-in]"),
        "SetActiveProfile must accept built-in profile even when settings.json has only custom profiles"
    );
    let active: ucc_config::UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).expect("parse active profile");
    assert_eq!(active.id, ucc_config::PROFILE_ID_OFFICE);

    assert!(
        backend.set_temp_profile("Quiet [Built-in]"),
        "SetTempProfile must accept built-in profile even when settings.json has only custom profiles"
    );
    let temp_active: ucc_config::UccProfile =
        serde_json::from_str(&backend.get_active_profile_json()).expect("parse temp profile");
    assert_eq!(temp_active.id, ucc_config::PROFILE_ID_QUIET);

    assert!(
        backend.set_state_map("power_bat", "Max Energy Save [Built-in]"),
        "SetStateMap must accept built-in profile when settings.json has only custom profiles"
    );
}
