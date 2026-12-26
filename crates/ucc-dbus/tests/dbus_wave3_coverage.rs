// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Wave-3 deterministic integration tests covering remaining uncovered branches in `ucc-dbus`:
//! - `backend.rs`: default trait methods (`trigger_lightbar_notification`,
//!   `set_sensor_data_collection_status`, `set_dgpu_d0_metrics`, `set_monitor_history_horizon`,
//!   `revoke_disconnected_client_fast`, `execute_action_json_with_remaining_budget` zero budget),
//!   `DefaultUccdBackend::default()`, `apply_profile()`, and `get_active_profile_json()`.
//! - `ipc.rs`: `dispatch_json_rpc_authorized` `ExecuteActionJSON` missing/oversized/malformed
//!   payloads (including UTF-8 boundary error truncation) and profile privilege escalation.
//! - `interface.rs`: `effective_required_privilege_with_base` for `ApplyProfile` &
//!   `AddCustomProfile`, `acquire_lane_permit` zero-timeout/post-acquire deadline/liveness
//!   branches, and `SessionBound` pre-acquisition disconnect & liveness timeout paths.
//! - `auth.rs`: deadline-bounded `resolve_caller_unix_uid` proxy/lookup timeouts, and
//!   `PolkitAuthorizer` drop-cancellation `Ok(())`, primary/fallback error & cancel-timeout paths.

use serde_json::json;
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::{Arc, Condvar};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;
#[cfg(unix)]
use tokio::sync::Notify;
#[cfg(unix)]
use ucc_contracts::LeaseScope;
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, LeaseSpec, PrivilegeLevel, CONTRACT_VERSION,
};
#[cfg(unix)]
use ucc_dbus::auth::{AuthAction, Authorizer, PolkitAuthorizer};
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
}

#[cfg(unix)]
impl PrivateDbusDaemon {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn signal_sync(&self, sig: &str) {
        let _ = Command::new("kill")
            .args(["-s", sig, &self.pid().to_string()])
            .status();
    }

    async fn signal(&self, sig: &str) {
        let _ = tokio::process::Command::new("kill")
            .args(["-s", sig, &self.pid().to_string()])
            .status()
            .await;
    }
}

#[cfg(unix)]
impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        self.signal_sync("CONT");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Deterministic clock returning a scripted sequence of offsets from `base`
/// (clamping to the last offset once the script is exhausted).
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

    fn call_count(&self) -> usize {
        self.total_calls.load(Ordering::SeqCst)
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

    fn set_offset(&self, offset: Duration) {
        let mut guard = self.offsets.lock().unwrap();
        guard.clear();
        guard.push(offset);
        self.index.store(0, Ordering::SeqCst);
    }

    fn set_sequence(&self, offsets: Vec<Duration>) {
        assert!(!offsets.is_empty());
        let mut guard = self.offsets.lock().unwrap();
        *guard = offsets;
        self.index.store(0, Ordering::SeqCst);
    }
}

#[cfg(unix)]
impl MonotonicClock for ScriptedClock {
    fn now(&self) -> Instant {
        let guard = self.offsets.lock().unwrap();
        let idx = self.index.fetch_add(1, Ordering::SeqCst);
        let off = guard
            .get(idx)
            .copied()
            .unwrap_or_else(|| *guard.last().unwrap());
        self.total_calls.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        self.base + off
    }
}

#[derive(Clone)]
#[cfg(unix)]
struct Gate {
    state: Arc<(Mutex<bool>, Condvar)>,
}

#[cfg(unix)]
impl Gate {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn wait(&self, timeout: Duration) {
        let (lock, cvar) = &*self.state;
        let guard = lock.lock().unwrap();
        if !*guard {
            let _ = cvar.wait_timeout_while(guard, timeout, |open| !*open);
        }
    }

    fn release(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        *guard = true;
        cvar.notify_all();
    }
}

fn make_action_json(
    cmd: CoreCommand,
    deadline_ms: Option<u64>,
    lease: Option<LeaseSpec>,
) -> String {
    let payload = ActionPayload::Core(cmd);
    let id = ActionId::new(payload.action_id_str());
    let req = ActionRequest {
        id,
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms,
        payload,
        lease,
    };
    serde_json::to_string(&req).expect("serialize ActionRequest")
}

#[cfg(unix)]
async fn wait_until_name_unowned(conn: &zbus::Connection, unique_name: &str) {
    let dbus = zbus::fdo::DBusProxy::new(conn).await.expect("DBusProxy");
    let bus_name = zbus::names::BusName::try_from(unique_name).expect("valid bus name");
    for _ in 0..100 {
        if matches!(dbus.name_has_owner(bus_name.clone()).await, Ok(false)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("unique name {unique_name} still owned after 1s");
}

// ===========================================================================
// 1. backend.rs coverage
// ===========================================================================

struct MinimalRecorderBackend {
    lightbar_anim_calls: AtomicUsize,
    disconnected_senders: Mutex<Vec<String>>,
    execute_action_calls: AtomicUsize,
}

impl MinimalRecorderBackend {
    fn new() -> Self {
        Self {
            lightbar_anim_calls: AtomicUsize::new(0),
            disconnected_senders: Mutex::new(Vec::new()),
            execute_action_calls: AtomicUsize::new(0),
        }
    }
}

impl UccdBackend for MinimalRecorderBackend {
    fn trigger_lightbar_animation(&self, _force: bool) -> bool {
        self.lightbar_anim_calls.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn on_client_disconnected(&self, sender: &str) {
        self.disconnected_senders
            .lock()
            .unwrap()
            .push(sender.to_string());
    }

    fn execute_action_json(
        &self,
        _request_json: &str,
        _caller: &str,
        _uid: Option<u32>,
        _granted: PrivilegeLevel,
        _is_named_pipe: bool,
    ) -> String {
        self.execute_action_calls.fetch_add(1, Ordering::SeqCst);
        let dto = ExecuteActionResponseDto {
            contract_version: CONTRACT_VERSION,
            correlation_id: 7,
            outcome: ActionOutcome::Applied {
                generation: 1,
                data: serde_json::Value::Null,
            },
        };
        serde_json::to_string(&dto).unwrap()
    }
}

#[test]
fn backend_default_trait_methods_and_default_uccd_backend() {
    let minimal = MinimalRecorderBackend::new();

    // trigger_lightbar_notification: DND suppresses animation, non-DND delegates.
    assert!(!minimal.trigger_lightbar_notification(true));
    assert_eq!(minimal.lightbar_anim_calls.load(Ordering::SeqCst), 0);
    assert!(minimal.trigger_lightbar_notification(false));
    assert_eq!(minimal.lightbar_anim_calls.load(Ordering::SeqCst), 1);

    // Default telemetry / sensor / monitor-horizon setters return Ok(()).
    assert!(minimal.set_sensor_data_collection_status(true).is_ok());
    assert!(minimal.set_dgpu_d0_metrics(true).is_ok());
    assert!(minimal.set_monitor_history_horizon(120).is_ok());

    // revoke_disconnected_client_fast delegates to on_client_disconnected.
    minimal.revoke_disconnected_client_fast(":1.999");
    assert_eq!(
        *minimal.disconnected_senders.lock().unwrap(),
        vec![":1.999".to_string()]
    );

    // execute_action_json_with_remaining_budget: zero budget cancels without invoking execute_action_json.
    let zero_resp = minimal.execute_action_json_with_remaining_budget(
        "{}",
        ":1.1",
        Some(1000),
        PrivilegeLevel::Control,
        false,
        Some(Duration::ZERO),
    );
    let zero_dto: ExecuteActionResponseDto = serde_json::from_str(&zero_resp).unwrap();
    assert!(matches!(
        zero_dto.outcome,
        ActionOutcome::CancelledBeforeExecution
    ));
    assert_eq!(minimal.execute_action_calls.load(Ordering::SeqCst), 0);

    // Non-zero budget delegates to execute_action_json.
    let ok_resp = minimal.execute_action_json_with_remaining_budget(
        "{}",
        ":1.1",
        Some(1000),
        PrivilegeLevel::Control,
        false,
        Some(Duration::from_secs(5)),
    );
    let ok_dto: ExecuteActionResponseDto = serde_json::from_str(&ok_resp).unwrap();
    assert!(matches!(
        ok_dto.outcome,
        ActionOutcome::Applied { generation: 1, .. }
    ));
    assert_eq!(minimal.execute_action_calls.load(Ordering::SeqCst), 1);

    // DefaultUccdBackend::default() and get_active_profile_json() default + updated value.
    let default_backend = DefaultUccdBackend::default();
    let initial_profile = default_backend.get_active_profile_json();
    assert!(initial_profile.contains("High Performance"));

    let valid_profile = serde_json::to_string(&ucc_core::profile::UccProfile::new(
        "office-custom",
        "Office Custom",
    ))
    .unwrap();
    assert!(default_backend.apply_profile(&valid_profile));
    assert_eq!(default_backend.get_active_profile_json(), valid_profile);
}

// ===========================================================================
// 2. ipc.rs & interface.rs profile privilege escalation coverage
// ===========================================================================

#[test]
fn ipc_authorized_execute_action_validation_truncation_and_profile_escalation() {
    let backend = MinimalRecorderBackend::new();

    // Missing requestJson parameter via dispatch_json_rpc_authorized.
    let missing_req = IpcRequest {
        id: 1,
        method: "ExecuteActionJSON".to_string(),
        params: json!({}),
    };
    let missing_resp = dispatch_json_rpc_authorized(&backend, &missing_req, true);
    assert!(
        missing_resp.ok,
        "ExecuteActionJSON returns DTO string on rejection"
    );
    let missing_dto: ExecuteActionResponseDto =
        serde_json::from_str(missing_resp.result.as_ref().unwrap().as_str().unwrap()).unwrap();
    match missing_dto.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::ValidationError);
            assert!(err.message.contains("missing string param 'requestJson'"));
        }
        other => panic!("expected Rejected outcome, got {other:?}"),
    }

    // Oversized requestJson parameter (> MAX_JSON_PAYLOAD_BYTES).
    let oversized = "x".repeat(MAX_JSON_PAYLOAD_BYTES + 16);
    let oversized_req = IpcRequest {
        id: 2,
        method: "ExecuteActionJSON".to_string(),
        params: json!({ "requestJson": oversized }),
    };
    let oversized_resp = dispatch_json_rpc_authorized(&backend, &oversized_req, true);
    assert!(
        oversized_resp.ok,
        "ExecuteActionJSON returns DTO string on rejection"
    );
    let oversized_dto: ExecuteActionResponseDto =
        serde_json::from_str(oversized_resp.result.as_ref().unwrap().as_str().unwrap()).unwrap();
    match oversized_dto.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::ValidationError);
            assert!(err.message.contains("exceeds payload limit"));
        }
        other => panic!("expected Rejected outcome, got {other:?}"),
    }

    // Malformed requestJson whose parse error exceeds 256 bytes and crosses a UTF-8 char boundary.
    let long_utf8_id = "é".repeat(200);
    let bad_action = json!({
        "id": long_utf8_id,
        "schemaVersion": CONTRACT_VERSION,
        "payload": { "kind": "unknown_variant_xyz" }
    })
    .to_string();
    let malformed_req = IpcRequest {
        id: 3,
        method: "ExecuteActionJSON".to_string(),
        params: json!({ "requestJson": bad_action }),
    };
    let malformed_resp = dispatch_json_rpc_authorized(&backend, &malformed_req, true);
    let dto_str = malformed_resp
        .result
        .as_ref()
        .and_then(|v| v.as_str())
        .expect("ExecuteActionJSON returns DTO string on rejection");
    let dto: ExecuteActionResponseDto = serde_json::from_str(dto_str).unwrap();
    match dto.outcome {
        ActionOutcome::Rejected(err) => {
            assert!(
                err.message.len() <= 256,
                "error message must be truncated to <= 256 bytes, got {}",
                err.message.len()
            );
        }
        other => panic!("expected Rejected outcome, got {other:?}"),
    }

    // Valid ApplyProfile & AddCustomProfile via dispatch_json_rpc_authorized.
    let safe_profile = json!({
        "id": "p-safe",
        "name": "Safe Profile",
        "description": "Display only"
    })
    .to_string();
    let apply_safe = make_action_json(
        CoreCommand::ApplyProfile {
            profile_json: safe_profile,
        },
        None,
        None,
    );
    let apply_resp = dispatch_json_rpc_authorized(
        &backend,
        &IpcRequest {
            id: 4,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": apply_safe }),
        },
        false,
    );
    assert!(apply_resp.error.is_none());

    // Privilege escalation via dispatch_json_rpc_with_identity for ApplyProfile & AddCustomProfile:
    // - non-privileged profile JSON is allowed for Control caller
    // - privileged hardware profile JSON (e.g., odmPowerLimits) requires ManageHardware
    // - invalid profile JSON fails closed to ManageHardware
    let control_caller = CallerIdentity::interactive("S-1-5-21-1000");
    let admin_caller = CallerIdentity::privileged("S-1-5-18");

    let apply_safe_resp = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 5,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": apply_safe }),
        },
        &control_caller,
    );
    assert!(
        apply_safe_resp.error.is_none(),
        "Control caller should be allowed non-privileged ApplyProfile: {apply_safe_resp:?}"
    );

    let priv_profile = json!({
        "id": "p-priv",
        "name": "Privileged Profile",
        "odmPowerLimits": { "tdpValues": [45, 65, 80] }
    })
    .to_string();
    for cmd in [
        CoreCommand::ApplyProfile {
            profile_json: priv_profile.clone(),
        },
        CoreCommand::AddCustomProfile {
            profile_json: priv_profile,
        },
        CoreCommand::ApplyProfile {
            profile_json: "{not valid json".to_string(),
        },
        CoreCommand::AddCustomProfile {
            profile_json: "{not valid json".to_string(),
        },
    ] {
        let req_json = make_action_json(cmd, None, None);
        let denied = dispatch_json_rpc_with_identity(
            &backend,
            &IpcRequest {
                id: 6,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": req_json }),
            },
            &control_caller,
        );
        assert!(
            denied.ok,
            "ExecuteActionJSON returns DTO string on denial: {denied:?}"
        );
        let denied_dto: ExecuteActionResponseDto =
            serde_json::from_str(denied.result.as_ref().unwrap().as_str().unwrap()).unwrap();
        match denied_dto.outcome {
            ActionOutcome::Rejected(err) => {
                assert!(
                    (err.code == ActionErrorCode::AuthDenied
                        && err.message.contains("ManageHardware"))
                        || err.code == ActionErrorCode::ValidationError,
                    "Control caller must be denied privileged/malformed profile action: {err:?}"
                );
            }
            other => panic!("expected Rejected outcome, got {other:?}"),
        }

        let allowed = dispatch_json_rpc_with_identity(
            &backend,
            &IpcRequest {
                id: 7,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": req_json }),
            },
            &admin_caller,
        );
        assert!(
            allowed.error.is_none(),
            "ManageHardware caller should pass pre-auth: {allowed:?}"
        );
    }
}

#[cfg(unix)]
mod unix_dbus_tests {
    use super::*;

    // ===========================================================================
    // 3. interface.rs offload lane & liveness coverage
    // ===========================================================================

    struct GatedDisplayBackend {
        remaining_to_block: Mutex<usize>,
        blocked_count: AtomicUsize,
        entered: Arc<Notify>,
        gate: Mutex<Option<Gate>>,
        executed_senders: Mutex<Vec<String>>,
    }

    impl GatedDisplayBackend {
        fn new() -> Self {
            Self {
                remaining_to_block: Mutex::new(0),
                blocked_count: AtomicUsize::new(0),
                entered: Arc::new(Notify::new()),
                gate: Mutex::new(None),
                executed_senders: Mutex::new(Vec::new()),
            }
        }

        fn arm_n(&self, n: usize) -> Gate {
            let g = Gate::new();
            *self.gate.lock().unwrap() = Some(g.clone());
            self.blocked_count.store(0, Ordering::SeqCst);
            *self.remaining_to_block.lock().unwrap() = n;
            g
        }

        async fn wait_until_blocked(&self, n: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let notified = self.entered.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.blocked_count.load(Ordering::SeqCst) >= n {
                        break;
                    }
                    notified.await;
                }
            })
            .await
            .expect("GatedDisplayBackend::wait_until_blocked timed out");
        }
    }

    impl UccdBackend for GatedDisplayBackend {
        fn execute_action_json(
            &self,
            _request_json: &str,
            caller: &str,
            _uid: Option<u32>,
            _granted: PrivilegeLevel,
            _is_named_pipe: bool,
        ) -> String {
            self.executed_senders
                .lock()
                .unwrap()
                .push(caller.to_string());
            let should_block = {
                let mut rem = self.remaining_to_block.lock().unwrap();
                if *rem > 0 {
                    *rem -= 1;
                    true
                } else {
                    false
                }
            };
            if should_block {
                self.blocked_count.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_waiters();
                if let Some(g) = self.gate.lock().unwrap().clone() {
                    g.wait(Duration::from_secs(5));
                }
            }
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: 1,
                outcome: ActionOutcome::Applied {
                    generation: 1,
                    data: serde_json::Value::Null,
                },
            };
            serde_json::to_string(&dto).unwrap()
        }
    }

    struct CountingAuthorizer {
        calls: Arc<AtomicUsize>,
        notify: Arc<Notify>,
    }

    impl CountingAuthorizer {
        fn new() -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                notify: Arc::new(Notify::new()),
            }
        }

        async fn wait_calls(&self, target: usize) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let notified = self.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.calls.load(Ordering::SeqCst) >= target {
                        break;
                    }
                    notified.await;
                }
            })
            .await
            .expect("CountingAuthorizer must reach target call count");
        }
    }

    impl Authorizer for CountingAuthorizer {
        fn check_auth<'a>(
            &'a self,
            _conn: &'a zbus::Connection,
            _sender: Option<&'a str>,
            _action: AuthAction,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.notify.notify_waiters();
            Box::pin(async { true })
        }
    }

    #[tokio::test]
    async fn dbus_offload_lane_zero_timeout_post_acquire_deadline_and_alive_liveness() {
        let bus = PrivateDbusDaemon::spawn().await;
        let backend = Arc::new(GatedDisplayBackend::new());
        let clock = Arc::new(ScriptedClock::new(vec![Duration::ZERO]));
        let auth = Arc::new(CountingAuthorizer::new());
        let iface = UccdInterface::new_with_backend_authorizer(
            Arc::clone(&backend),
            Arc::clone(&auth) as Arc<dyn Authorizer>,
        )
        .with_clock(Arc::clone(&clock) as Arc<dyn MonotonicClock>);

        let svc_name = "org.test.uccd.wave3.lanes";
        let server_conn = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name(svc_name)
            .unwrap()
            .serve_at(DBUS_PATH, iface)
            .unwrap()
            .build()
            .await
            .expect("server connection");

        let client_conn = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .expect("client connection");
        let proxy = UccdProxy::builder(&client_conn)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .expect("UccdProxy");

        let display_req_no_dl = make_action_json(
            CoreCommand::SetDisplayBrightness { percent: 50 },
            None,
            None,
        );
        let display_req_1s = make_action_json(
            CoreCommand::SetDisplayBrightness { percent: 60 },
            Some(1_000),
            None,
        );

        // Warm UID cache for client_conn so subsequent calls skip GetConnectionUnixUser.
        let warm = proxy
            .execute_action_json(&display_req_no_dl)
            .await
            .expect("warm call");
        let warm_dto: ExecuteActionResponseDto = serde_json::from_str(&warm).unwrap();
        assert!(matches!(warm_dto.outcome, ActionOutcome::Applied { .. }));

        const DISPLAY_PERMITS: usize = 4;

        // --- Subcase A: acquire_lane_permit sees timeout.is_zero() (interface.rs:216) ---
        {
            let gate = backend.arm_n(DISPLAY_PERMITS);
            let mut blockers = Vec::with_capacity(DISPLAY_PERMITS);
            for _ in 0..DISPLAY_PERMITS {
                let p = proxy.clone();
                let r = display_req_no_dl.clone();
                blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            backend.wait_until_blocked(DISPLAY_PERMITS).await;

            // Call 5 clock reads:
            // 1: ingress_now = 0ms -> dl = 1000ms
            // 2: auth deadline check = 0ms
            // 3: post-auth deadline check = 0ms
            // 4: cached_unix_user = 0ms
            // 5: post-UID deadline check = 0ms
            // 6: acquire_lane_permit initial check (now >= dl) = 999ms (< 1000ms)
            // 7: acquire_lane_permit wait_start = 1000ms -> timeout = 0ms!
            // 8+: 1000ms (triggers CancelledBeforeExecution)
            clock.set_sequence(vec![
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                Duration::from_millis(999),
                Duration::from_millis(1_000),
                Duration::from_millis(1_000),
            ]);

            let resp = proxy
                .execute_action_json(&display_req_1s)
                .await
                .expect("zero-timeout call");
            let dto: ExecuteActionResponseDto = serde_json::from_str(&resp).unwrap();
            assert!(
                matches!(dto.outcome, ActionOutcome::CancelledBeforeExecution),
                "expected CancelledBeforeExecution on zero timeout, got {dto:?}"
            );

            gate.release();
            for h in blockers {
                let _ = h.await.unwrap().expect("blocker finished");
            }
        }

        // --- Subcase B: acquire_lane_permit sees now >= dl AFTER acquiring permit (interface.rs:232-233) ---
        {
            clock.set_offset(Duration::ZERO);
            let gate = backend.arm_n(DISPLAY_PERMITS);
            let mut blockers = Vec::with_capacity(DISPLAY_PERMITS);
            for _ in 0..DISPLAY_PERMITS {
                let p = proxy.clone();
                let r = display_req_no_dl.clone();
                blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            backend.wait_until_blocked(DISPLAY_PERMITS).await;

            let target_calls = auth.calls.load(Ordering::SeqCst) + 1;
            let target_clock_calls = clock.call_count() + 2;
            let proxy_c2 = proxy.clone();
            let req_c2 = display_req_1s.clone();
            let h2 = tokio::spawn(async move { proxy_c2.execute_action_json(&req_c2).await });

            // Deterministically wait for h2 to pass auth, fail try_acquire_owned, and sample
            // wait_start (2nd ScriptedClock::now() call) before mutating clock/releasing gate.
            auth.wait_calls(target_calls).await;
            clock.wait_calls(target_clock_calls).await;
            // Advance clock past dl=1000ms before releasing the blockers.
            clock.set_offset(Duration::from_millis(1_500));
            gate.release();

            for h in blockers {
                let _ = h.await.unwrap().expect("blocker finished");
            }
            let resp = h2.await.unwrap().expect("c2 finished");
            let dto: ExecuteActionResponseDto = serde_json::from_str(&resp).unwrap();
            assert!(
                matches!(dto.outcome, ActionOutcome::CancelledBeforeExecution),
                "expected CancelledBeforeExecution on post-acquire deadline, got {dto:?}"
            );
        }

        // --- Subcase C: waited > 25ms, caller is still Alive (interface.rs:239, 254-255) ---
        {
            clock.set_offset(Duration::ZERO);
            let gate = backend.arm_n(DISPLAY_PERMITS);
            let mut blockers = Vec::with_capacity(DISPLAY_PERMITS);
            for _ in 0..DISPLAY_PERMITS {
                let p = proxy.clone();
                let r = display_req_no_dl.clone();
                blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            backend.wait_until_blocked(DISPLAY_PERMITS).await;

            let target_calls = auth.calls.load(Ordering::SeqCst) + 1;
            let target_clock_calls = clock.call_count() + 2;
            let proxy_c2 = proxy.clone();
            let req_c2 = display_req_1s.clone();
            let h2 = tokio::spawn(async move { proxy_c2.execute_action_json(&req_c2).await });

            auth.wait_calls(target_calls).await;
            clock.wait_calls(target_clock_calls).await;
            // Advance clock by 50ms (> 25ms liveness threshold, < 1000ms deadline).
            clock.set_offset(Duration::from_millis(50));
            gate.release();

            for h in blockers {
                let _ = h.await.unwrap().expect("blocker finished");
            }
            let resp = h2.await.unwrap().expect("c2 finished");
            let dto: ExecuteActionResponseDto = serde_json::from_str(&resp).unwrap();
            assert!(
                matches!(dto.outcome, ActionOutcome::Applied { .. }),
                "expected Applied when caller is alive after >25ms wait, got {dto:?}"
            );
        }

        // --- Subcase D: waited > 25ms, liveness check times out (interface.rs:241, 361-364) ---
        {
            clock.set_offset(Duration::ZERO);
            let gate = backend.arm_n(DISPLAY_PERMITS);
            let mut blockers = Vec::with_capacity(DISPLAY_PERMITS);
            for _ in 0..DISPLAY_PERMITS {
                let p = proxy.clone();
                let r = display_req_no_dl.clone();
                blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            backend.wait_until_blocked(DISPLAY_PERMITS).await;

            let target_calls = auth.calls.load(Ordering::SeqCst) + 1;
            let target_clock_calls = clock.call_count() + 2;
            let proxy_c2 = proxy.clone();
            let req_c2 = display_req_1s.clone();
            let h2 = tokio::spawn(async move { proxy_c2.execute_action_json(&req_c2).await });

            auth.wait_calls(target_calls).await;
            clock.wait_calls(target_clock_calls).await;
            // Set clock to 10ms before dl=1000ms so alive_timeout = 10ms, and pause private dbus-daemon
            // until after h2 wakes from acquire_owned (3rd clock call) and the 10ms timeout expires.
            let post_acquire_clock_calls = clock.call_count() + 1;
            clock.set_sequence(vec![
                Duration::from_millis(990),
                Duration::from_millis(1_500),
            ]);
            bus.signal("STOP").await;
            gate.release();
            clock.wait_calls(post_acquire_clock_calls).await;
            tokio::time::sleep(Duration::from_millis(120)).await;
            bus.signal("CONT").await;

            for h in blockers {
                let _ = h.await.unwrap().expect("blocker finished");
            }
            let resp = h2.await.unwrap().expect("c2 finished");
            let dto: ExecuteActionResponseDto = serde_json::from_str(&resp).unwrap();
            assert!(
                matches!(dto.outcome, ActionOutcome::CancelledBeforeExecution),
                "expected CancelledBeforeExecution on liveness timeout, got {dto:?}"
            );
        }

        // --- Subcase E: waited > 25ms, caller disconnected AND clock passes deadline (interface.rs:245-247) ---
        {
            clock.set_offset(Duration::ZERO);
            let client2 = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .build()
                .await
                .expect("client2 connection");
            let client2_unique = client2.unique_name().unwrap().as_str().to_string();
            let proxy2 = UccdProxy::builder(&client2)
                .destination(svc_name)
                .unwrap()
                .path(DBUS_PATH)
                .unwrap()
                .build()
                .await
                .expect("proxy2");
            // Warm UID cache for client2.
            let _ = proxy2
                .execute_action_json(&display_req_no_dl)
                .await
                .expect("warm client2");
            backend.executed_senders.lock().unwrap().clear();

            let gate = backend.arm_n(DISPLAY_PERMITS);
            let mut blockers = Vec::with_capacity(DISPLAY_PERMITS);
            for _ in 0..DISPLAY_PERMITS {
                let p = proxy.clone();
                let r = display_req_no_dl.clone();
                blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            backend.wait_until_blocked(DISPLAY_PERMITS).await;

            let target_calls = auth.calls.load(Ordering::SeqCst) + 1;
            let target_clock_calls = clock.call_count() + 2;
            let req_c2 = display_req_1s.clone();
            let h2 = tokio::spawn(async move { proxy2.execute_action_json(&req_c2).await });
            auth.wait_calls(target_calls).await;
            clock.wait_calls(target_clock_calls).await;

            // Disconnect client2 while h2 is queued on the Display offload lane.
            let _ = client2.close().await;
            wait_until_name_unowned(&server_conn, &client2_unique).await;

            // After permit acquisition:
            // 1st now() at line 230 = 50ms (> 25ms, < 1000ms) -> runs sender_is_alive_with_timeout -> Disconnected
            // 2nd now() at line 244 = 1500ms (>= 1000ms) -> hits lines 245-247!
            clock.set_sequence(vec![
                Duration::from_millis(50),
                Duration::from_millis(1_500),
            ]);
            gate.release();

            for h in blockers {
                let _ = h.await.unwrap().expect("blocker finished");
            }
            let _ = h2.await;
            // Full 4-permit Display-lane saturation barrier proves h2 has exited the Display lane.
            let barrier_gate = backend.arm_n(DISPLAY_PERMITS);
            let mut barriers = Vec::with_capacity(DISPLAY_PERMITS);
            for _ in 0..DISPLAY_PERMITS {
                let p = proxy.clone();
                let r = display_req_no_dl.clone();
                barriers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            backend.wait_until_blocked(DISPLAY_PERMITS).await;
            barrier_gate.release();
            for h in barriers {
                let _ = h.await.unwrap().expect("Subcase E barrier RPC");
            }
            let executed = backend.executed_senders.lock().unwrap();
            assert_eq!(
                executed.len(),
                DISPLAY_PERMITS * 2,
                "Subcase E: only the {DISPLAY_PERMITS} active blockers + {DISPLAY_PERMITS} barrier RPCs should execute in backend, got {executed:?}"
            );
            assert!(
                !executed.iter().any(|s| s == &client2_unique),
                "Subcase E: disconnected client2 ({client2_unique}) must NOT execute in backend after deadline expiry"
            );
        }

        drop(server_conn);
    }

    struct GatedAuthorizer {
        arm_pause: AtomicBool,
        entered: Arc<Notify>,
        resume: Arc<Notify>,
    }

    impl GatedAuthorizer {
        fn new() -> Self {
            Self {
                arm_pause: AtomicBool::new(false),
                entered: Arc::new(Notify::new()),
                resume: Arc::new(Notify::new()),
            }
        }

        fn arm(&self) {
            self.arm_pause.store(true, Ordering::SeqCst);
        }
    }

    impl Authorizer for GatedAuthorizer {
        fn check_auth<'a>(
            &'a self,
            _conn: &'a zbus::Connection,
            _sender: Option<&'a str>,
            _action: AuthAction,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            Box::pin(async move {
                if self.arm_pause.swap(false, Ordering::SeqCst) {
                    self.entered.notify_waiters();
                    self.resume.notified().await;
                }
                true
            })
        }
    }

    #[tokio::test]
    async fn dbus_session_bound_liveness_disconnected_and_timeout_paths() {
        let bus = PrivateDbusDaemon::spawn().await;
        let backend = Arc::new(MinimalRecorderBackend::new());
        let auth = Arc::new(GatedAuthorizer::new());
        let clock = Arc::new(ScriptedClock::new(vec![Duration::ZERO]));

        let iface = UccdInterface::new_with_backend_authorizer(
            Arc::clone(&backend),
            Arc::clone(&auth) as Arc<dyn Authorizer>,
        )
        .with_clock(Arc::clone(&clock) as Arc<dyn MonotonicClock>);

        let svc_name = "org.test.uccd.wave3.session";
        let server_conn = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name(svc_name)
            .unwrap()
            .serve_at(DBUS_PATH, iface)
            .unwrap()
            .build()
            .await
            .expect("server connection");

        let session_lease = Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(30_000),
        });
        let session_req_1s = make_action_json(
            CoreCommand::SetDisplayBrightness { percent: 40 },
            Some(1_000),
            session_lease.clone(),
        );
        let session_req_no_dl = make_action_json(
            CoreCommand::SetDisplayBrightness { percent: 40 },
            None,
            session_lease,
        );

        // --- Subcase A: caller disconnects before SessionBound lease acquisition (interface.rs:4171-4174) ---
        {
            let client_disc = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .build()
                .await
                .expect("client_disc");
            let unique = client_disc.unique_name().unwrap().as_str().to_string();
            let proxy = UccdProxy::builder(&client_disc)
                .destination(svc_name)
                .unwrap()
                .path(DBUS_PATH)
                .unwrap()
                .build()
                .await
                .expect("proxy");
            // Warm UID cache for client_disc.
            let warm_req = make_action_json(
                CoreCommand::SetDisplayBrightness { percent: 35 },
                None,
                None,
            );
            let _ = proxy.execute_action_json(&warm_req).await.expect("warm");
            backend.execute_action_calls.store(0, Ordering::SeqCst);

            // Arm GatedAuthorizer so we can disconnect client_disc before liveness check.
            auth.arm();
            let entered = auth.entered.notified();
            tokio::pin!(entered);
            entered.as_mut().enable();
            let req_clone = session_req_no_dl.clone();
            let handle = tokio::spawn(async move { proxy.execute_action_json(&req_clone).await });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .expect("authorizer should be entered in Subcase A");

            let _ = client_disc.close().await;
            wait_until_name_unowned(&server_conn, &unique).await;
            auth.resume.notify_waiters();
            let _ = handle.await;
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(
                backend.execute_action_calls.load(Ordering::SeqCst),
                0,
                "disconnected SessionBound caller must not execute backend action"
            );
            assert!(
                !backend.disconnected_senders.lock().unwrap().is_empty(),
                "disconnected_senders should record pre-lease disconnect to fail closed against stale leases"
            );
        }

        // Connect persistent client for timeout subcases.
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .expect("client");
        let proxy = UccdProxy::builder(&client)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .expect("proxy");
        let warm_req = make_action_json(
            CoreCommand::SetDisplayBrightness { percent: 35 },
            None,
            None,
        );
        let _ = proxy.execute_action_json(&warm_req).await.expect("warm");

        // --- Subcase B: SessionBound liveness timeout AND deadline expired (interface.rs:4177-4185) ---
        {
            clock.set_sequence(vec![
                Duration::ZERO,               // ingress_now -> dl = 1000ms
                Duration::ZERO,               // auth deadline check
                Duration::ZERO,               // post-auth deadline check
                Duration::ZERO,               // cached_unix_user
                Duration::from_millis(990),   // liveness_timeout (line 4154) = 10ms -> TimedOut
                Duration::from_millis(1_500), // post-timeout deadline check (line 4177) >= dl -> CancelledBeforeExecution
            ]);
            auth.arm();
            let entered = auth.entered.notified();
            tokio::pin!(entered);
            entered.as_mut().enable();
            let p = proxy.clone();
            let r = session_req_1s.clone();
            let mut h = tokio::spawn(async move { p.execute_action_json(&r).await });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .expect("authorizer should be entered in Subcase B");
            bus.signal("STOP").await;
            auth.resume.notify_waiters();
            let resp_expired = match tokio::time::timeout(Duration::from_millis(300), &mut h).await
            {
                Ok(res) => {
                    bus.signal("CONT").await;
                    res.unwrap().expect("session liveness expired")
                }
                Err(_) => {
                    bus.signal("CONT").await;
                    tokio::time::timeout(Duration::from_secs(5), h)
                        .await
                        .expect("session liveness expired rpc should finish after SIGCONT")
                        .unwrap()
                        .expect("session liveness expired")
                }
            };
            let dto_expired: ExecuteActionResponseDto =
                serde_json::from_str(&resp_expired).unwrap();
            assert!(
                matches!(dto_expired.outcome, ActionOutcome::CancelledBeforeExecution),
                "expected CancelledBeforeExecution, got {dto_expired:?}"
            );
        }

        // --- Subcase C: SessionBound liveness timeout BEFORE deadline (interface.rs:4186-4189) ---
        {
            clock.set_sequence(vec![
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                Duration::from_millis(990),
                Duration::from_millis(990),
            ]);
            auth.arm();
            let entered = auth.entered.notified();
            tokio::pin!(entered);
            entered.as_mut().enable();
            let p = proxy.clone();
            let r = session_req_1s.clone();
            let mut h = tokio::spawn(async move { p.execute_action_json(&r).await });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .expect("authorizer should be entered in Subcase C");
            bus.signal("STOP").await;
            auth.resume.notify_waiters();
            let resp_queue = match tokio::time::timeout(Duration::from_millis(300), &mut h).await {
                Ok(res) => {
                    bus.signal("CONT").await;
                    res.unwrap().expect("session liveness queue full")
                }
                Err(_) => {
                    bus.signal("CONT").await;
                    tokio::time::timeout(Duration::from_secs(5), h)
                        .await
                        .expect("session liveness queue full rpc should finish after SIGCONT")
                        .unwrap()
                        .expect("session liveness queue full")
                }
            };
            let dto_queue: ExecuteActionResponseDto = serde_json::from_str(&resp_queue).unwrap();
            match dto_queue.outcome {
                ActionOutcome::Rejected(err) => {
                    assert_eq!(err.code, ActionErrorCode::QueueFull);
                    assert!(err.retryable);
                }
                other => panic!("expected retryable QueueFull rejection, got {other:?}"),
            }
        }

        drop(server_conn);
    }

    // ===========================================================================
    // 4. auth.rs: UID lookup timeouts & Polkit cancel/fallback paths
    // ===========================================================================

    #[tokio::test]
    async fn auth_resolve_caller_unix_uid_lookup_timeout() {
        let bus = PrivateDbusDaemon::spawn().await;
        let backend = Arc::new(MinimalRecorderBackend::new());
        let auth = Arc::new(GatedAuthorizer::new());
        let req_1s = make_action_json(
            CoreCommand::SetDisplayBrightness { percent: 50 },
            Some(1_000),
            None,
        );

        // get_connection_unix_user times out (auth.rs:308-315) when private dbus-daemon is paused
        // while lookup_timeout = 10ms.
        let clock = Arc::new(ScriptedClock::new(vec![
            Duration::ZERO,             // ingress_now -> dl = 1000ms
            Duration::ZERO,             // auth deadline check
            Duration::ZERO,             // post-auth deadline check
            Duration::ZERO,             // permit_timeout
            Duration::ZERO,             // proxy_timeout (succeeds locally)
            Duration::from_millis(990), // lookup_timeout = 10ms -> times out while bus is stopped!
            Duration::from_millis(990), // interface post-UID check (< dl -> AuthDenied)
        ]));
        let iface = UccdInterface::new_with_backend_authorizer(
            Arc::clone(&backend),
            Arc::clone(&auth) as Arc<dyn Authorizer>,
        )
        .with_clock(Arc::clone(&clock) as Arc<dyn MonotonicClock>);
        let svc_name = "org.test.uccd.wave3.uidlookup";
        let _server = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name(svc_name)
            .unwrap()
            .serve_at(DBUS_PATH, iface)
            .unwrap()
            .build()
            .await
            .expect("server");
        let client = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .expect("client");
        let proxy = UccdProxy::builder(&client)
            .destination(svc_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .expect("proxy");

        auth.arm();
        let entered = auth.entered.notified();
        tokio::pin!(entered);
        entered.as_mut().enable();
        let p = proxy.clone();
        let r = req_1s.clone();
        let mut h = tokio::spawn(async move { p.execute_action_json(&r).await });
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("authorizer should be entered in uid lookup timeout test");
        bus.signal("STOP").await;
        auth.resume.notify_waiters();
        let resp = match tokio::time::timeout(Duration::from_millis(300), &mut h).await {
            Ok(res) => {
                bus.signal("CONT").await;
                res.unwrap().expect("rpc ok")
            }
            Err(_) => {
                bus.signal("CONT").await;
                tokio::time::timeout(Duration::from_secs(5), h)
                    .await
                    .expect("uid lookup timeout rpc should finish after SIGCONT")
                    .unwrap()
                    .expect("rpc ok")
            }
        };
        let dto: ExecuteActionResponseDto = serde_json::from_str(&resp).unwrap();
        assert!(
            matches!(
                dto.outcome,
                ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::AuthDenied
            ),
            "expected AuthDenied when lookup_timeout expires, got {dto:?}"
        );
    }

    #[derive(Clone, Copy)]
    enum PolkitMode {
        SleepAndCancelOk,
        PrimaryNonLegacyError,
        PrimaryTimeoutAndCancelTimeout,
        FallbackAllow,
        FallbackError,
        FallbackTimeoutAndCancelError,
        FallbackTimeoutAndCancelTimeout,
    }

    struct MockPolkitState {
        mode: Mutex<PolkitMode>,
        check_entered: Arc<Notify>,
        cancel_called: Arc<Notify>,
        cancelled_ids: Mutex<Vec<String>>,
    }

    #[derive(zbus::DBusError, Debug)]
    #[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
    enum MockPolkitError {
        #[zbus(error)]
        ZBus(zbus::Error),
        NotFound(String),
        Failed(String),
    }

    struct MockPolkitAuthority {
        state: Arc<MockPolkitState>,
    }

    #[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl MockPolkitAuthority {
        #[zbus(name = "CheckAuthorization")]
        async fn check_authorization(
            &self,
            _subject: (String, HashMap<String, zbus::zvariant::OwnedValue>),
            action_id: String,
            _details: HashMap<String, String>,
            _flags: u32,
            _cancellation_id: String,
        ) -> Result<(bool, bool, HashMap<String, String>), MockPolkitError> {
            let mode = *self.state.mode.lock().unwrap();
            let is_legacy = action_id.starts_with("de.uniwill.");
            self.state.check_entered.notify_waiters();

            match mode {
                PolkitMode::SleepAndCancelOk | PolkitMode::PrimaryTimeoutAndCancelTimeout => {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok((false, false, HashMap::new()))
                }
                PolkitMode::PrimaryNonLegacyError => Err(MockPolkitError::Failed(
                    "policy evaluation failed".to_string(),
                )),
                PolkitMode::FallbackAllow => {
                    if !is_legacy {
                        Err(MockPolkitError::NotFound(format!(
                            "Action {action_id} is not registered"
                        )))
                    } else {
                        Ok((true, false, HashMap::new()))
                    }
                }
                PolkitMode::FallbackError => {
                    if !is_legacy {
                        Err(MockPolkitError::NotFound(format!(
                            "Action {action_id} is not registered"
                        )))
                    } else {
                        Err(MockPolkitError::Failed("legacy check failed".to_string()))
                    }
                }
                PolkitMode::FallbackTimeoutAndCancelError
                | PolkitMode::FallbackTimeoutAndCancelTimeout => {
                    if !is_legacy {
                        Err(MockPolkitError::NotFound(format!(
                            "Action {action_id} is not registered"
                        )))
                    } else {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        Ok((false, false, HashMap::new()))
                    }
                }
            }
        }

        #[zbus(name = "CancelCheckAuthorization")]
        async fn cancel_check_authorization(
            &self,
            cancellation_id: String,
        ) -> zbus::fdo::Result<()> {
            let mode = *self.state.mode.lock().unwrap();
            self.state
                .cancelled_ids
                .lock()
                .unwrap()
                .push(cancellation_id);
            self.state.cancel_called.notify_waiters();
            match mode {
                PolkitMode::SleepAndCancelOk => Ok(()),
                PolkitMode::FallbackTimeoutAndCancelError => Err(zbus::fdo::Error::Failed(
                    "cancellation id already completed".to_string(),
                )),
                PolkitMode::PrimaryTimeoutAndCancelTimeout
                | PolkitMode::FallbackTimeoutAndCancelTimeout => {
                    tokio::time::sleep(Duration::from_millis(2_200)).await;
                    Ok(())
                }
                _ => Ok(()),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_polkit_cancel_on_drop_and_primary_fallback_paths() {
        let bus = PrivateDbusDaemon::spawn().await;
        let state = Arc::new(MockPolkitState {
            mode: Mutex::new(PolkitMode::SleepAndCancelOk),
            check_entered: Arc::new(Notify::new()),
            cancel_called: Arc::new(Notify::new()),
            cancelled_ids: Mutex::new(Vec::new()),
        });

        let _polkit_server = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/PolicyKit1/Authority",
                MockPolkitAuthority {
                    state: Arc::clone(&state),
                },
            )
            .unwrap()
            .build()
            .await
            .expect("mock polkit server");

        let client_conn = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .expect("polkit client conn");
        let sender = client_conn.unique_name().unwrap().as_str().to_string();
        let authorizer = PolkitAuthorizer::new();

        // 1. Drop in-flight CheckAuthorization -> PolkitCancelGuard calls CancelCheckAuthorization -> Ok(Ok(())) (auth.rs:897)
        {
            *state.mode.lock().unwrap() = PolkitMode::SleepAndCancelOk;
            let entered = state.check_entered.notified();
            tokio::pin!(entered);
            entered.as_mut().enable();
            let cancelled = state.cancel_called.notified();
            tokio::pin!(cancelled);
            cancelled.as_mut().enable();
            let conn_clone = client_conn.clone();
            let sender_clone = sender.clone();
            let task = tokio::spawn(async move {
                let a = PolkitAuthorizer::new();
                a.check_auth(&conn_clone, Some(&sender_clone), AuthAction::Control)
                    .await
            });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .expect("CheckAuthorization should be entered");
            task.abort();
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(2), cancelled)
                .await
                .expect("CancelCheckAuthorization should be called on drop");
            // Allow spawned drop-cancel task to observe Ok(Ok(())).
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert!(
                !state.cancelled_ids.lock().unwrap().is_empty(),
                "expected recorded cancellation_id"
            );
        }

        // 2. Primary non-legacy error returns false without fallback (auth.rs:937-946).
        {
            *state.mode.lock().unwrap() = PolkitMode::PrimaryNonLegacyError;
            let ok = authorizer
                .check_auth(&client_conn, Some(&sender), AuthAction::Read)
                .await;
            assert!(!ok);
        }

        // 3. Fallback allow returns true (auth.rs:991-993).
        {
            *state.mode.lock().unwrap() = PolkitMode::FallbackAllow;
            let ok = authorizer
                .check_auth(&client_conn, Some(&sender), AuthAction::Read)
                .await;
            assert!(ok);
        }

        // 4. Fallback error returns false (auth.rs:995-1005).
        {
            *state.mode.lock().unwrap() = PolkitMode::FallbackError;
            let ok = authorizer
                .check_auth(&client_conn, Some(&sender), AuthAction::Read)
                .await;
            assert!(!ok);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_polkit_primary_and_fallback_cancel_error_and_timeout() {
        let bus = PrivateDbusDaemon::spawn().await;
        let state = Arc::new(MockPolkitState {
            mode: Mutex::new(PolkitMode::PrimaryTimeoutAndCancelTimeout),
            check_entered: Arc::new(Notify::new()),
            cancel_called: Arc::new(Notify::new()),
            cancelled_ids: Mutex::new(Vec::new()),
        });

        let _polkit_server = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/PolicyKit1/Authority",
                MockPolkitAuthority {
                    state: Arc::clone(&state),
                },
            )
            .unwrap()
            .build()
            .await
            .expect("mock polkit server");

        let client_conn = zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .expect("polkit client conn");
        let sender = client_conn.unique_name().unwrap().as_str().to_string();
        let authorizer = PolkitAuthorizer::new();

        // 1. Primary Read timeout (5s) + CancelCheckAuthorization timeout (>2s) -> invalidates proxy (auth.rs:965-967).
        {
            *state.mode.lock().unwrap() = PolkitMode::PrimaryTimeoutAndCancelTimeout;
            let ok = authorizer
                .check_auth(&client_conn, Some(&sender), AuthAction::Read)
                .await;
            assert!(!ok);
        }

        // 2. Fallback Read timeout (5s) + CancelCheckAuthorization returns MethodError (auth.rs:1022).
        {
            *state.mode.lock().unwrap() = PolkitMode::FallbackTimeoutAndCancelError;
            let ok = authorizer
                .check_auth(&client_conn, Some(&sender), AuthAction::Read)
                .await;
            assert!(!ok);
        }

        // 3. Fallback Read timeout (5s) + CancelCheckAuthorization timeout (>2s) -> invalidates proxy (auth.rs:1023-1025).
        {
            *state.mode.lock().unwrap() = PolkitMode::FallbackTimeoutAndCancelTimeout;
            let ok = authorizer
                .check_auth(&client_conn, Some(&sender), AuthAction::Read)
                .await;
            assert!(!ok);
        }
    }
}
