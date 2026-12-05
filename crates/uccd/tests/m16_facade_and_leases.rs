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
            payload: json!({ "secret": "peer-only" }),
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

    // 6. P0-1 regression: reconnecting with the SAME sender `:1.99` must succeed (no permanent lockout).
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
    let reconn_raw = backend.execute_action_json(
        &serde_json::to_string(&reconnect_req).unwrap(),
        ":1.99",
        Some(1000),
        PrivilegeLevel::Control,
        false,
    );
    let reconn_resp: ExecuteActionResponseDto = serde_json::from_str(&reconn_raw).unwrap();
    assert!(
        matches!(reconn_resp.outcome, ActionOutcome::Applied { .. }),
        "reconnecting client with reused session key must not be locked out: {:?}",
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
        matches!(priv_resp.outcome, ActionOutcome::Rejected(_)),
        "ManageHardware command with Control privilege must be rejected"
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
            payload: json!({ "profile_id": "gaming" }),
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
        id: ActionId::new("core.cooler.enable"),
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
    assert!(matches!(denied.outcome, ActionOutcome::Rejected(_)));

    // Lifecycle transitions: suspend -> resume -> begin_shutdown.
    backend.on_system_suspend();
    let diag_susp: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).unwrap();
    assert_eq!(diag_susp.lifecycle, LifecycleState::Suspended);

    backend.on_system_resume();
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
