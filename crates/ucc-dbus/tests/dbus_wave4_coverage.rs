// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Wave-4 deterministic integration tests covering remaining uncovered branches in `ucc-dbus`:
//! - `ipc.rs`: `dispatch_json_rpc_with_identity` `ExecuteActionJSON` missing/oversized/malformed
//!   payloads (including multi-byte UTF-8 error truncation at 256 bytes) and valid dispatch
//!   (both privileged and unprivileged callers, plus `ManagePluginReserved` rejection).
//! - `interface.rs`: direct D-Bus RPCs (`SetDisplayRefreshRate`, `SetTempProfile`,
//!   `AddCustomProfile`, `UpdateCustomProfile`, `SaveCustomKeyboardProfile`,
//!   `SaveCustomFanProfile` invalid/ManageHardware/Control branches,
//!   `SetSensorDataCollectionStatus`, `SetMonitorHistoryHorizon`, `RegisterPowerRequest` hitting
//!   `sender_is_alive`), `ExecuteActionJSON` `AddCustomProfile`/`SaveCustomProfile`/`UpdateCustomProfile`
//!   privilege escalation & fail-closed malformed profile JSON, queued non-deadline liveness check
//!   timeout (`acquire_lane_permit` + `invalidate_dbus_proxy`), and `GetActiveLeasesJSON` UID
//!   resolution failure.
//! - `auth.rs`: `invalidate_dbus_proxy`, `resolve_caller_unix_uid` proxy-connect error/timeout and
//!   cached-proxy `GetConnectionUnixUser` timeout/error paths.
//! - `named_pipe.rs`: unidentified pre-read keyed connections within per-client quota.

use serde_json::json;
use std::collections::VecDeque;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, PrivilegeLevel, CONTRACT_VERSION,
};
#[cfg(unix)]
use ucc_dbus::auth::{AuthAction, Authorizer, PolkitAuthorizer, TrackingAuthorizer};
use ucc_dbus::named_pipe::{
    NamedPipeConnection, NamedPipeError, NamedPipeServer, NamedPipeTransport, PipeAclPolicy,
    WINDOWS_PIPE_SDDL,
};
use ucc_dbus::{
    dispatch_json_rpc_authorized, dispatch_json_rpc_with_identity, CallerIdentity,
    DefaultUccdBackend, IpcRequest, UccdBackend, MAX_JSON_PAYLOAD_BYTES,
};
#[cfg(unix)]
use ucc_dbus::{MonotonicClock, UccdInterface, UccdProxy, DBUS_PATH};

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
struct PrivateDbusDaemon {
    child: Child,
    address: String,
}

#[cfg(unix)]
impl PrivateDbusDaemon {
    async fn spawn() -> Self {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run D-Bus integration tests");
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
                    .expect("read dbus-daemon address");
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

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn signal_sync(&self, sig: &str) {
        let _ = Command::new("kill")
            .args(["-s", sig, &self.pid().to_string()])
            .stderr(Stdio::null())
            .status();
    }

    async fn signal(&self, sig: &str) {
        let _ = tokio::process::Command::new("kill")
            .args(["-s", sig, &self.pid().to_string()])
            .stderr(Stdio::null())
            .status()
            .await;
    }

    fn kill_and_wait(&mut self) {
        self.signal_sync("CONT");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    async fn kill_and_wait_async(&mut self) {
        self.signal("CONT").await;
        let _ = self.child.kill();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if tokio::time::Instant::now() >= deadline => break,
                Ok(None) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }
}

#[cfg(unix)]
impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Clone)]
struct BlockingGate {
    state: Arc<(Mutex<bool>, Condvar)>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl BlockingGate {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn open(&self) {
        let mut guard = self.state.0.lock().unwrap();
        *guard = true;
        self.state.1.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let guard = self.state.0.lock().unwrap();
        let (guard, _) = self
            .state
            .1
            .wait_timeout_while(guard, timeout, |open| !*open)
            .unwrap();
        *guard
    }
}

#[cfg(unix)]
struct ScriptedClock {
    base: Instant,
    offsets: Mutex<Vec<Duration>>,
    index: AtomicUsize,
    total_calls: AtomicUsize,
    notify: tokio::sync::Notify,
}

#[cfg(unix)]
impl ScriptedClock {
    fn new(offsets: Vec<Duration>) -> Self {
        assert!(!offsets.is_empty(), "ScriptedClock requires >= 1 offset");
        Self {
            base: Instant::now(),
            offsets: Mutex::new(offsets),
            index: AtomicUsize::new(0),
            total_calls: AtomicUsize::new(0),
            notify: tokio::sync::Notify::new(),
        }
    }

    async fn wait_calls(&self, target: usize) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.total_calls.load(Ordering::SeqCst) >= target {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for ScriptedClock::now calls");
    }
}

#[cfg(unix)]
impl MonotonicClock for ScriptedClock {
    fn now(&self) -> Instant {
        let guard = self.offsets.lock().unwrap();
        let idx = self.index.fetch_add(1, Ordering::SeqCst);
        let offset = guard
            .get(idx)
            .copied()
            .unwrap_or_else(|| *guard.last().unwrap());
        self.total_calls.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        self.base + offset
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
struct Wave4Backend {
    calls: Mutex<Vec<String>>,
    last_granted_privilege: Mutex<Option<PrivilegeLevel>>,
    misc_blocker: Option<(Arc<AtomicUsize>, usize, BlockingGate, BlockingGate)>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl Wave4Backend {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            last_granted_privilege: Mutex::new(None),
            misc_blocker: None,
        }
    }

    fn with_misc_blocker(target: usize, entered: BlockingGate, release: BlockingGate) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            last_granted_privilege: Mutex::new(None),
            misc_blocker: Some((Arc::new(AtomicUsize::new(0)), target, entered, release)),
        }
    }

    fn record(&self, label: &str) {
        self.calls.lock().unwrap().push(label.to_string());
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl UccdBackend for Wave4Backend {
    fn set_display_refresh_rate(&self, display: &str, refresh_rate: i32) -> bool {
        self.record(&format!(
            "set_display_refresh_rate:{display}:{refresh_rate}"
        ));
        true
    }

    fn set_temp_profile(&self, profile_name: &str) -> bool {
        self.record(&format!("set_temp_profile:{profile_name}"));
        true
    }

    fn add_custom_profile(&self, _profile_json: &str) -> bool {
        self.record("add_custom_profile");
        true
    }

    fn update_custom_profile(&self, _profile_json: &str) -> bool {
        self.record("update_custom_profile");
        true
    }

    fn save_custom_keyboard_profile(&self, id: &str, name: &str, _json: &str) -> bool {
        self.record(&format!("save_custom_keyboard_profile:{id}:{name}"));
        true
    }

    fn save_custom_fan_profile(&self, id: &str, name: &str, _json: &str) -> bool {
        self.record(&format!("save_custom_fan_profile:{id}:{name}"));
        true
    }

    fn set_sensor_data_collection_status(&self, status: bool) -> Result<(), String> {
        if !status {
            if let Some((count, target, entered, release)) = &self.misc_blocker {
                if count.fetch_add(1, Ordering::SeqCst) + 1 >= *target {
                    entered.open();
                }
                let _ = release.wait(Duration::from_secs(5));
            }
        }
        self.record(&format!("set_sensor_data_collection_status:{status}"));
        Ok(())
    }

    fn set_monitor_history_horizon(&self, seconds: i32) -> Result<(), String> {
        self.record(&format!("set_monitor_history_horizon:{seconds}"));
        Ok(())
    }

    fn register_power_request_with_sender(
        &self,
        sender: &str,
        name: &str,
        reason: &str,
        mode: &str,
    ) -> bool {
        self.record(&format!(
            "register_power_request:{sender}:{name}:{reason}:{mode}"
        ));
        true
    }

    fn get_active_leases_json(&self, viewer: &str, _viewer_uid: Option<u32>) -> String {
        self.record(&format!("get_active_leases_json:{viewer}"));
        "[]".to_string()
    }

    fn execute_action_json(
        &self,
        _request_json: &str,
        _caller_principal: &str,
        _caller_uid: Option<u32>,
        granted_privilege: PrivilegeLevel,
        _is_named_pipe: bool,
    ) -> String {
        *self.last_granted_privilege.lock().unwrap() = Some(granted_privilege);
        self.record(&format!("execute_action_json:{granted_privilege:?}"));
        let dto = ExecuteActionResponseDto {
            contract_version: CONTRACT_VERSION,
            correlation_id: 42,
            outcome: ActionOutcome::Applied {
                generation: 1,
                data: json!({"applied": true}),
            },
        };
        serde_json::to_string(&dto).unwrap()
    }
}

/// Authorizer that optionally SIGSTOPs a private dbus-daemon on a triggered call
/// right before returning `true`, enabling deterministic testing of post-auth
/// D-Bus daemon timeouts (liveness & UID lookup).
#[cfg(unix)]
struct StopDaemonOnAuthAuthorizer {
    daemon_pid: u32,
    arm: Arc<AtomicBool>,
}

#[cfg(unix)]
impl Authorizer for StopDaemonOnAuthAuthorizer {
    fn check_auth<'a>(
        &'a self,
        _conn: &'a zbus::Connection,
        _sender: Option<&'a str>,
        _action: AuthAction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            if self.arm.swap(false, Ordering::SeqCst) {
                let _ = tokio::process::Command::new("kill")
                    .args(["-s", "STOP", &self.daemon_pid.to_string()])
                    .status()
                    .await;
            }
            true
        })
    }
}

fn build_action_request_json(_id: &str, payload: ActionPayload) -> String {
    let req = ActionRequest {
        schema_version: CONTRACT_VERSION,
        id: ActionId::new(payload.action_id_str()),
        payload,
        lease: None,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
    };
    serde_json::to_string(&req).unwrap()
}

// ---------------------------------------------------------------------------
// 1. IPC `dispatch_json_rpc_with_identity` & `ExecuteActionJSON` coverage
// ---------------------------------------------------------------------------

#[test]
fn ipc_execute_action_with_identity_validation_truncation_and_privilege_paths() {
    let backend = Wave4Backend::new();
    let unpriv = CallerIdentity::interactive("uid:1000");
    let priv_caller = CallerIdentity::privileged("uid:0");

    // 1. Missing `requestJson` / `request_json` param (privileged caller reaches inner dispatch) -> line 1335
    let resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 1,
            method: "ExecuteActionJSON".to_string(),
            params: json!({}),
        },
        &priv_caller,
    );
    assert!(
        resp.ok,
        "ExecuteActionJSON returns structured DTO on rejection"
    );
    let dto: ExecuteActionResponseDto =
        serde_json::from_str(resp.result.as_ref().unwrap().as_str().unwrap()).unwrap();
    match dto.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::ValidationError);
            assert!(
                err.message.contains("missing string param 'requestJson'"),
                "unexpected error: {}",
                err.message
            );
        }
        other => panic!("expected Rejected outcome, got {other:?}"),
    }

    // 2. Oversized `requestJson` -> structured DTO rejection
    let huge = "x".repeat(MAX_JSON_PAYLOAD_BYTES + 64);
    let resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 2,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": huge }),
        },
        &priv_caller,
    );
    assert!(
        resp.ok,
        "ExecuteActionJSON returns structured DTO on rejection"
    );
    let dto: ExecuteActionResponseDto =
        serde_json::from_str(resp.result.as_ref().unwrap().as_str().unwrap()).unwrap();
    match dto.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::ValidationError);
            assert!(
                err.message.contains("exceeds payload limit"),
                "unexpected error: {}",
                err.message
            );
        }
        other => panic!("expected Rejected outcome, got {other:?}"),
    }

    // 3. Malformed `requestJson` with >256-byte error message crossing a multi-byte UTF-8 char
    //    boundary -> lines 1343-1366 (including UTF-8 boundary truncation loop)
    let long_utf8_field = "é".repeat(200);
    let malformed = format!(
        r#"{{"schema_version":"1.2","id":"display.brightness.set","payload":{{"kind":"core","command":"set_display_brightness","percent":50,"{long_utf8_field}":1}}}}"#
    );
    let resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 3,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "request_json": malformed }),
        },
        &priv_caller,
    );
    assert!(resp.ok, "parse rejection returns structured DTO");
    let dto: ExecuteActionResponseDto =
        serde_json::from_str(resp.result.as_ref().unwrap().as_str().unwrap()).unwrap();
    match dto.outcome {
        ActionOutcome::Rejected(err) => {
            assert!(
                err.message.len() <= 256,
                "expected error message <= 256 bytes, got {}",
                err.message.len()
            );
            assert!(std::str::from_utf8(err.message.as_bytes()).is_ok());
        }
        other => panic!("expected Rejected outcome, got {other:?}"),
    }

    // 4. Valid `ExecuteActionJSON` via `dispatch_json_rpc_with_identity` for unprivileged
    //    and privileged callers -> lines 1370-1374, 1393-1399
    let valid_req = build_action_request_json(
        "display.brightness.set",
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 75 }),
    );
    let resp_unpriv = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 4,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": valid_req }),
        },
        &unpriv,
    );
    assert!(resp_unpriv.ok);
    assert_eq!(
        *backend.last_granted_privilege.lock().unwrap(),
        Some(PrivilegeLevel::Control)
    );

    let resp_priv = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 5,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": valid_req }),
        },
        &priv_caller,
    );
    assert!(resp_priv.ok);
    assert_eq!(
        *backend.last_granted_privilege.lock().unwrap(),
        Some(PrivilegeLevel::ManageHardware)
    );

    // 5. `ManagePluginReserved` rejected with `UnsupportedInVersion` on both
    //    `dispatch_json_rpc_with_identity` and `dispatch_json_rpc_authorized`
    let plugin_req = build_action_request_json(
        "plugin.manage",
        ActionPayload::Core(CoreCommand::ManagePluginReserved {
            plugin_id: "demo-plugin".to_string(),
        }),
    );
    for resp in [
        dispatch_json_rpc_with_identity(
            &backend,
            &IpcRequest {
                id: 6,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": plugin_req }),
            },
            &priv_caller,
        ),
        dispatch_json_rpc_authorized(
            &backend,
            &IpcRequest {
                id: 7,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": plugin_req }),
            },
            true,
        ),
    ] {
        assert!(resp.ok);
        let dto: ExecuteActionResponseDto =
            serde_json::from_str(resp.result.as_ref().unwrap().as_str().unwrap()).unwrap();
        match dto.outcome {
            ActionOutcome::Rejected(err) => {
                assert_eq!(err.code, ActionErrorCode::UnsupportedInVersion);
            }
            other => panic!("expected UnsupportedInVersion rejection, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Direct D-Bus methods & `ExecuteActionJSON` profile privilege escalation
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn dbus_direct_methods_and_execute_action_profile_escalation_matrix() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(Wave4Backend::new());
    let auth = Arc::new(TrackingAuthorizer::new(true));
    let iface = UccdInterface::new_with_backend_authorizer(backend.clone(), auth.clone());

    let svc_name = "com.uniwill.uccd.Wave4Direct";
    let _server = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .name(svc_name)
        .unwrap()
        .serve_at(DBUS_PATH, iface)
        .unwrap()
        .build()
        .await
        .unwrap();

    let client = zbus::connection::Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = UccdProxy::builder(&client)
        .destination(svc_name)
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Direct D-Bus methods covering previously uncovered offload_or_checked / offload_fdo_result paths
    assert!(proxy.set_display_refresh_rate("eDP-1", 120).await.unwrap());
    assert!(proxy.set_temp_profile("gaming").await.unwrap());
    assert!(proxy
        .add_custom_profile(r#"{"id":"c1","name":"Custom 1"}"#)
        .await
        .unwrap());
    assert!(proxy
        .update_custom_profile(r#"{"id":"c1","name":"Custom 1 Updated"}"#)
        .await
        .unwrap());
    assert!(proxy
        .save_custom_keyboard_profile("kb1", "KB 1", r#"{"mode":"static"}"#)
        .await
        .unwrap());

    // SaveCustomFanProfile: (a) invalid fan profile triggers Control pre-check before JSON parse rejection
    let before = auth.recorded_actions().len();
    assert!(!proxy
        .save_custom_fan_profile("f_bad", "Bad Fan", "{not-json",)
        .await
        .unwrap());
    let new_actions: Vec<AuthAction> = auth
        .recorded_actions()
        .into_iter()
        .skip(before)
        .map(|(_, a)| a)
        .collect();
    assert_eq!(new_actions, vec![AuthAction::Control]);

    // SaveCustomFanProfile: (b) ManageHardware-requiring pump table checks Control then escalates
    let before = auth.recorded_actions().len();
    let hw_fan_json = r#"{"tableCPU":[{"temp":40,"speed":30}],"tableGPU":[{"temp":40,"speed":30}],"tablePump":[{"temp":40,"speed":0}]}"#;
    assert!(proxy
        .save_custom_fan_profile("f_hw", "HW Fan", hw_fan_json)
        .await
        .unwrap());
    let new_actions: Vec<AuthAction> = auth
        .recorded_actions()
        .into_iter()
        .skip(before)
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        new_actions,
        vec![AuthAction::Control, AuthAction::ManageHardware]
    );

    // SaveCustomFanProfile: (c) Control-only standard fan profile
    let before = auth.recorded_actions().len();
    let ctrl_fan_json =
        r#"{"tableCPU":[{"temp":40,"speed":30}],"tableGPU":[{"temp":40,"speed":30}]}"#;
    assert!(proxy
        .save_custom_fan_profile("f_ctrl", "Ctrl Fan", ctrl_fan_json)
        .await
        .unwrap());
    let new_actions: Vec<AuthAction> = auth
        .recorded_actions()
        .into_iter()
        .skip(before)
        .map(|(_, a)| a)
        .collect();
    assert_eq!(new_actions, vec![AuthAction::Control]);

    // SetSensorDataCollectionStatus & SetMonitorHistoryHorizon (valid range)
    proxy.set_sensor_data_collection_status(true).await.unwrap();
    proxy.set_monitor_history_horizon(300).await.unwrap();

    // RegisterPowerRequest -> exercises `sender_is_alive` (interface.rs:317)
    assert!(proxy
        .register_power_request("wave4-app", "compile", "ac")
        .await
        .unwrap());

    // ExecuteActionJSON: AddCustomProfile with charging fields -> escalates to ManageHardware
    let before = auth.recorded_actions().len();
    let add_hw_req = build_action_request_json(
        "profile.add_custom",
        ActionPayload::Core(CoreCommand::AddCustomProfile {
            profile_json: r#"{"id":"c_hw","name":"HW","chargeStartThreshold":60}"#.to_string(),
        }),
    );
    let raw = proxy.execute_action_json(&add_hw_req).await.unwrap();
    let dto: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
    assert!(matches!(dto.outcome, ActionOutcome::Applied { .. }));
    let new_actions: Vec<AuthAction> = auth
        .recorded_actions()
        .into_iter()
        .skip(before)
        .map(|(_, a)| a)
        .collect();
    assert_eq!(
        new_actions,
        vec![AuthAction::Read, AuthAction::ManageHardware]
    );

    // ExecuteActionJSON: SaveCustomProfile with malformed profile_json -> rejected pre-auth
    let save_bad_req = build_action_request_json(
        "core.profile.save_custom",
        ActionPayload::Core(CoreCommand::SaveCustomProfile {
            profile_json: "{not-json".to_string(),
        }),
    );
    let raw = proxy.execute_action_json(&save_bad_req).await.unwrap();
    let dto: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
    assert!(matches!(dto.outcome, ActionOutcome::Rejected(_)));

    // ExecuteActionJSON: UpdateCustomProfile with non-privileged profile_json -> Control
    let before = auth.recorded_actions().len();
    let update_ctrl_req = build_action_request_json(
        "profile.update_custom",
        ActionPayload::Core(CoreCommand::UpdateCustomProfile {
            profile_json: r#"{"id":"c1","name":"Safe"}"#.to_string(),
        }),
    );
    let raw = proxy.execute_action_json(&update_ctrl_req).await.unwrap();
    let dto: ExecuteActionResponseDto = serde_json::from_str(&raw).unwrap();
    assert!(matches!(dto.outcome, ActionOutcome::Applied { .. }));
    let new_actions: Vec<AuthAction> = auth
        .recorded_actions()
        .into_iter()
        .skip(before)
        .map(|(_, a)| a)
        .collect();
    assert_eq!(new_actions, vec![AuthAction::Read, AuthAction::Control]);

    // Verify all backend calls landed
    let calls = backend.take_calls();
    assert!(calls
        .iter()
        .any(|c| c == "set_display_refresh_rate:eDP-1:120"));
    assert!(calls.iter().any(|c| c == "set_temp_profile:gaming"));
    assert!(calls.iter().any(|c| c == "add_custom_profile"));
    assert!(calls.iter().any(|c| c == "update_custom_profile"));
    assert!(calls
        .iter()
        .any(|c| c == "save_custom_keyboard_profile:kb1:KB 1"));
    assert!(calls
        .iter()
        .any(|c| c == "save_custom_fan_profile:f_hw:HW Fan"));
    assert!(calls
        .iter()
        .any(|c| c == "save_custom_fan_profile:f_ctrl:Ctrl Fan"));
    assert!(calls
        .iter()
        .any(|c| c == "set_sensor_data_collection_status:true"));
    assert!(calls.iter().any(|c| c == "set_monitor_history_horizon:300"));
    assert!(calls
        .iter()
        .any(|c| c.starts_with("register_power_request:") && c.ends_with(":wave4-app:compile:ac")));
}

// ---------------------------------------------------------------------------
// 3. Queued non-deadline liveness timeout, `GetActiveLeasesJSON` UID resolution
//    timeouts, and closed-transport `PolkitAuthorizer` UID proxy error
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn dbus_liveness_timeout_active_leases_uid_timeout_and_closed_transport_auth() {
    // Subtest A: Contend `OffloadLane::Misc` with a blocking `SetSensorDataCollectionStatus(false)`,
    // queue a second `SetSensorDataCollectionStatus(true)` while scripted clock reports >25ms elapsed,
    // SIGSTOP the private dbus-daemon just before releasing the first call -> the queued call wakes
    // up, runs `sender_is_alive_with_timeout(..., 4s)` which times out, invalidates the D-Bus proxy,
    // and returns `busy (liveness check timed out)`.
    {
        let daemon = PrivateDbusDaemon::spawn().await;
        let entered = BlockingGate::new();
        let release = BlockingGate::new();
        let backend = Arc::new(Wave4Backend::with_misc_blocker(
            8,
            entered.clone(),
            release.clone(),
        ));
        struct SignalingAuthorizer {
            inner: TrackingAuthorizer,
            calls: AtomicUsize,
            threshold: usize,
            reached: BlockingGate,
        }
        impl Authorizer for SignalingAuthorizer {
            fn check_auth<'a>(
                &'a self,
                conn: &'a zbus::Connection,
                sender: Option<&'a str>,
                action: AuthAction,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
            {
                if self.calls.fetch_add(1, Ordering::SeqCst) + 1 >= self.threshold {
                    self.reached.open();
                }
                self.inner.check_auth(conn, sender, action)
            }
        }
        let ninth_arrived = BlockingGate::new();
        let auth = Arc::new(SignalingAuthorizer {
            inner: TrackingAuthorizer::new(true),
            calls: AtomicUsize::new(0),
            threshold: 9,
            reached: ninth_arrived.clone(),
        });
        let clock = Arc::new(ScriptedClock::new(vec![
            Duration::from_millis(0),
            Duration::from_millis(50),
        ]));
        let iface = UccdInterface::new_with_backend_authorizer(backend, auth)
            .with_clock(Arc::clone(&clock) as Arc<dyn ucc_dbus::clock::MonotonicClock>);

        let svc_name = "com.uniwill.uccd.Wave4LivenessTimeout";
        let _server = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .name(svc_name)
            .unwrap()
            .serve_at(DBUS_PATH, iface)
            .unwrap()
            .build()
            .await
            .unwrap();

        let client1 = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy1 = UccdProxy::builder(&client1)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        let client2 = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy2 = UccdProxy::builder(&client2)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        // Fill all 8 permits on OffloadLane::Misc so the 9th call enters the queued path.
        let mut holders = Vec::new();
        for _ in 0..8 {
            let p = proxy1.clone();
            holders.push(tokio::spawn(async move {
                p.set_sensor_data_collection_status(false).await
            }));
        }
        assert!(
            tokio::task::spawn_blocking(move || entered.wait(Duration::from_secs(3)))
                .await
                .unwrap(),
            "holders should occupy all 8 Misc lane permits"
        );

        // Second call queues on the Misc lane semaphore; wait deterministically until it
        // reaches the interface's auth gate and yield so it parks on the semaphore acquire.
        let queued =
            tokio::spawn(async move { proxy2.set_sensor_data_collection_status(true).await });
        assert!(
            tokio::task::spawn_blocking(move || ninth_arrived.wait(Duration::from_secs(3)))
                .await
                .unwrap(),
            "9th call should reach UccdInterface before freezing dbus-daemon"
        );
        // Wait for the 9th call to fail try_acquire_owned() and sample wait_start via clock.now().
        clock.wait_calls(1).await;

        // SIGSTOP the daemon, then release the first call so the second call wakes up and
        // attempts the 4s `sender_is_alive_with_timeout` check against the frozen daemon.
        // `dbus-daemon` must be resumed after the 4s timeout expires so it can forward the
        // D-Bus error reply back to `proxy2`; use a 6s delay (2s margin over 4s).
        daemon.signal("STOP").await;
        release.open();

        let pid = daemon.pid();
        let resume_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(6000)).await;
            let _ = tokio::process::Command::new("kill")
                .args(["-s", "CONT", &pid.to_string()])
                .status()
                .await;
        });

        let err = queued
            .await
            .unwrap()
            .expect_err("expected liveness check timeout error");
        let _ = resume_task.await;
        for h in holders {
            let _ = h.await;
        }
        assert!(
            err.to_string().contains("liveness check timed out"),
            "expected 'liveness check timed out' in error, got: {err}"
        );
    }

    // Subtest B: `GetActiveLeasesJSON` on a fresh daemon (uncached D-Bus proxy) ->
    // SIGSTOP during auth causes `get_or_create_dbus_proxy` timeout (2s), hits
    // `auth.rs` lines 271-274, 278 and `interface.rs` lines 4299-4302.
    // Then resume, warm the cached D-Bus proxy with client1, and invoke from client2
    // while SIGSTOP'd -> cached proxy hits `get_connection_unix_user` timeout (2s),
    // hitting `auth.rs` line 309 (`invalidate_dbus_proxy`).
    {
        let daemon = PrivateDbusDaemon::spawn().await;
        let arm = Arc::new(AtomicBool::new(true));
        let auth = Arc::new(StopDaemonOnAuthAuthorizer {
            daemon_pid: daemon.pid(),
            arm: arm.clone(),
        });
        let iface = UccdInterface::new_with_backend_authorizer(Arc::new(Wave4Backend::new()), auth);

        let svc_name = "com.uniwill.uccd.Wave4LeasesUid";
        let _server = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .name(svc_name)
            .unwrap()
            .serve_at(DBUS_PATH, iface)
            .unwrap()
            .build()
            .await
            .unwrap();

        let client1 = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy1 = UccdProxy::builder(&client1)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        let pid = daemon.pid();
        let resume1 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(4500)).await;
            let _ = tokio::process::Command::new("kill")
                .args(["-s", "CONT", &pid.to_string()])
                .status()
                .await;
        });

        let err1 = proxy1
            .get_active_leases_json()
            .await
            .expect_err("expected UID lookup timeout on uncached proxy");
        let _ = resume1.await;
        assert!(
            err1.to_string()
                .contains("Failed to resolve D-Bus caller Unix UID"),
            "unexpected error1: {err1}"
        );

        // Warm the D-Bus proxy cache on a live daemon with client1.
        let leases = proxy1.get_active_leases_json().await.unwrap();
        assert_eq!(leases, "[]");

        // Distinct client2: sender UID is NOT cached, while server's D-Bus proxy IS cached.
        let client2 = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy2 = UccdProxy::builder(&client2)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        arm.store(true, Ordering::SeqCst);
        let resume2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(4500)).await;
            let _ = tokio::process::Command::new("kill")
                .args(["-s", "CONT", &pid.to_string()])
                .status()
                .await;
        });

        let err2 = proxy2
            .get_active_leases_json()
            .await
            .expect_err("expected UID lookup timeout on cached proxy");
        let _ = resume2.await;
        assert!(
            err2.to_string()
                .contains("Failed to resolve D-Bus caller Unix UID"),
            "unexpected error2: {err2}"
        );
    }

    // Subtest C: Closed-transport `PolkitAuthorizer::check_auth` -> hits non-MethodError
    // error path in `resolve_caller_unix_uid` (`auth.rs:301-302` / `266-268`).
    {
        let mut daemon = PrivateDbusDaemon::spawn().await;
        let conn = zbus::connection::Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let sender = conn.unique_name().unwrap().as_str().to_string();

        daemon.kill_and_wait_async().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let allowed = PolkitAuthorizer
            .check_auth(&conn, Some(&sender), AuthAction::Read)
            .await;
        assert!(
            !allowed,
            "closed D-Bus transport must deny authorization fail-closed"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. `named_pipe.rs` unidentified pre-read keyed connection within quota
// ---------------------------------------------------------------------------

struct KeyedUnidentifiedConn {
    frames: VecDeque<String>,
    pre_read_key: Option<String>,
    caller_after_first: CallerIdentity,
    written: Arc<Mutex<Vec<String>>>,
}

impl NamedPipeConnection for KeyedUnidentifiedConn {
    fn read_frame(&mut self, _max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
        Ok(self.frames.pop_front())
    }

    fn write_frame(&mut self, payload: &str) -> Result<(), NamedPipeError> {
        self.written.lock().unwrap().push(payload.to_string());
        Ok(())
    }

    fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
        Ok(self.caller_after_first.clone())
    }

    fn pre_read_caller_identity(&self) -> Option<CallerIdentity> {
        None
    }

    fn pre_read_client_key(&self) -> Option<String> {
        self.pre_read_key.clone()
    }
}

struct PushableTransport {
    policy: PipeAclPolicy,
    queue: Arc<(Mutex<VecDeque<KeyedUnidentifiedConn>>, Condvar)>,
    closed: Arc<AtomicBool>,
}

impl PushableTransport {
    fn new() -> Self {
        Self {
            policy: PipeAclPolicy::parse_and_validate(WINDOWS_PIPE_SDDL).unwrap(),
            queue: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn push(&self, conn: KeyedUnidentifiedConn) {
        let mut q = self.queue.0.lock().unwrap();
        q.push_back(conn);
        self.queue.1.notify_one();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.queue.1.notify_all();
    }
}

impl Clone for PushableTransport {
    fn clone(&self) -> Self {
        Self {
            policy: self.policy.clone(),
            queue: Arc::clone(&self.queue),
            closed: Arc::clone(&self.closed),
        }
    }
}

impl NamedPipeTransport for PushableTransport {
    type Connection = KeyedUnidentifiedConn;

    fn pipe_path(&self) -> &str {
        r"\\.\pipe\ucc-wave4-test"
    }

    fn acl_policy(&self) -> &PipeAclPolicy {
        &self.policy
    }

    fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
        let mut q = self.queue.0.lock().unwrap();
        Ok(q.pop_front())
    }

    fn accept_with_shutdown(
        &self,
        shutdown: &AtomicBool,
    ) -> Result<Option<Self::Connection>, NamedPipeError> {
        let mut q = self.queue.0.lock().unwrap();
        loop {
            if let Some(conn) = q.pop_front() {
                return Ok(Some(conn));
            }
            if shutdown.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                return Ok(None);
            }
            let (guard, _) = self
                .queue
                .1
                .wait_timeout(q, Duration::from_millis(25))
                .unwrap();
            q = guard;
        }
    }
}

#[test]
fn named_pipe_unidentified_keyed_connection_within_quota_succeeds() {
    let transport = PushableTransport::new();
    let written = Arc::new(Mutex::new(Vec::new()));

    let ping_req = serde_json::to_string(&IpcRequest {
        id: 1,
        method: "GetActiveProfileJSON".to_string(),
        params: json!({}),
    })
    .unwrap();

    transport.push(KeyedUnidentifiedConn {
        frames: VecDeque::from([ping_req]),
        pre_read_key: Some("pid:4242".to_string()),
        caller_after_first: CallerIdentity::interactive("IU:sid:S-1-5-21-1001:pid:4242"),
        written: written.clone(),
    });

    let server = Arc::new(
        NamedPipeServer::new(transport.clone(), Arc::new(DefaultUccdBackend::new()))
            .with_worker_limits(4, Duration::from_millis(500), Duration::from_secs(5))
            .with_connection_quotas(1, 2, Duration::from_secs(2)),
    );
    let shutdown = server.shutdown_handle();
    let server_clone = server.clone();
    let serve_thread = std::thread::spawn(move || server_clone.run_until_shutdown());

    let deadline = Instant::now() + Duration::from_secs(3);
    while written.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    shutdown.store(true, Ordering::SeqCst);
    transport.close();

    let stats = serve_thread.join().unwrap().unwrap();
    assert_eq!(stats.connections_served, 1);

    let frames = written.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert!(
        frames[0].contains("\"ok\":true"),
        "expected ok response, got: {}",
        frames[0]
    );
}
