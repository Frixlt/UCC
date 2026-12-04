// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for Wave B (`M16.5`, `M16.IPC`, `M16.LEASES`):
//! - `UccdFacade` delegation via `LiveUccdBackend` (`GetCapabilitiesJSON`, `ExecuteActionJSON`,
//!   `GetActiveLeasesJSON`, `GetDiagnosticsJSON`).
//! - Automatic `SessionBound` lease revocation on D-Bus `NameOwnerChanged` disconnect AND
//!   Windows Named Pipe EOF (`on_client_disconnected`).
//! - `ExplicitOrProfileBound` leases survive session disconnect.

use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use ucc_config::ConfigManager;
use ucc_contracts::{
    ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand, ExecuteActionResponseDto,
    GetActiveLeasesResponseDto, GetCapabilitiesResponseDto, GetDiagnosticsResponseDto,
    LeaseResource, LeaseScope, LeaseSpec, CONTRACT_VERSION,
};
use ucc_dbus::{
    encode_frame, CallerIdentity, IpcRequest, MockNamedPipeTransport, NamedPipeServer, UccdBackend,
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

    let diag: GetDiagnosticsResponseDto =
        serde_json::from_str(&backend.get_diagnostics_json()).expect("valid diag DTO");
    assert_eq!(diag.contract_version, CONTRACT_VERSION);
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
        false,
    );
    let resp2: ExecuteActionResponseDto = serde_json::from_str(&resp2_raw).unwrap();
    assert!(matches!(resp2.outcome, ActionOutcome::Applied { .. }));

    let active_before: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json()).unwrap();
    assert_eq!(active_before.leases.len(), 2);

    // 4. Simulate D-Bus NameOwnerChanged disconnect for `:1.99`.
    backend.on_dbus_client_disconnected(":1.99");

    let active_after: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json()).unwrap();
    assert_eq!(
        active_after.leases.len(),
        1,
        "SessionBound lease must be revoked on disconnect while ExplicitOrProfileBound survives"
    );
    assert_eq!(
        active_after.leases[0].scope,
        LeaseScope::ExplicitOrProfileBound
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
    let _rx = transport.enqueue_session(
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

    // Once the Named Pipe session hits EOF, `on_client_disconnected("IU:pid:7777")` fires
    // automatically and revokes the SessionBound lease.
    let active: GetActiveLeasesResponseDto =
        serde_json::from_str(&backend.get_active_leases_json()).unwrap();
    assert!(
        active.leases.is_empty(),
        "Named Pipe EOF must auto-revoke SessionBound leases, found: {:?}",
        active.leases
    );
}
