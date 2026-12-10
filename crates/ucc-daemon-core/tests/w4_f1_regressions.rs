// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave 4 (F1) regression tests for W4-03 (`TempFanCurves` hardware tracking across silent prune
//! and transient reconcile errors) and W4-13 (`EPOCH_MASK` bit-packing boundary).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeaseResource, LeaseScope, LeaseSpec,
    LifecycleState, OwnershipState, PrivilegeLevel, SessionIdentity, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::arbiter::{pack_ownership_epoch, unpack_ownership_epoch, EPOCH_MASK};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, LeaseManager, StateStore,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum FanOp {
    Apply(String),
    Revert,
}

struct RecordingFanPort {
    ops: Mutex<Vec<FanOp>>,
    fail_next_revert: AtomicBool,
}

impl RecordingFanPort {
    fn new() -> Self {
        Self {
            ops: Mutex::new(Vec::new()),
            fail_next_revert: AtomicBool::new(false),
        }
    }

    fn take_ops(&self) -> Vec<FanOp> {
        std::mem::take(&mut *self.ops.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl ActionHardwarePort for RecordingFanPort {
    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        match cmd {
            CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                self.ops
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(FanOp::Apply(fan_profiles_json.clone()));
                Ok(json!({ "ok": true }))
            }
            CoreCommand::RevertFanProfiles => {
                if self.fail_next_revert.swap(false, Ordering::SeqCst) {
                    return Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "transient EC fan revert failure",
                    ));
                }
                self.ops
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(FanOp::Revert);
                Ok(json!({ "ok": true }))
            }
            _ => Ok(json!({ "ok": true })),
        }
    }
}

fn make_executor() -> (
    ActionExecutor,
    Arc<MockDeterministicClock>,
    Arc<RecordingFanPort>,
    Arc<HardwareArbiter>,
) {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
    });
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim ownership");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x42; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(RecordingFanPort::new());
    let exec = ActionExecutor::with_hardware_port(
        store,
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );
    (exec, clock, port, arbiter)
}

fn make_fan_lease_env(
    correlation_id: u64,
    trust_zone: TrustZone,
    uid: u32,
    scope: LeaseScope,
    ttl_ms: Option<u64>,
    session: Option<SessionIdentity>,
    curve_json: &str,
) -> ActionEnvelope {
    let payload = ActionPayload::Core(CoreCommand::AcquireLease {
        resource: LeaseResource::TempFanCurves,
        scope,
        ttl_ms,
        payload: json!({ "fan_profiles_json": curve_json }),
    });
    ActionEnvelope {
        correlation_id,
        origin: ActionOrigin::Dbus {
            sender: format!(":1.{uid}"),
            uid,
        },
        auth: AuthContext {
            principal: CallerPrincipal::unix_uid(uid, Some(format!(":1.{uid}"))),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone,
        },
        session,
        request: ActionRequest {
            schema_version: CONTRACT_VERSION,
            id: payload.action_id(),
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            lease: None,
            payload,
        },
    }
}

#[test]
fn w4_03_silent_prune_before_reconcile_still_reverts_temp_fan_curves() {
    let (exec, clock, port, arbiter) = make_executor();

    let resp = exec.execute(make_fan_lease_env(
        1,
        TrustZone::Zone3UserSession,
        1000,
        LeaseScope::ExplicitOrProfileBound,
        Some(5_000),
        None,
        r#"[{"name":"boost"}]"#,
    ));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Apply(r#"[{"name":"boost"}]"#.to_string())]
    );

    // Advance clock past TTL (5s -> 10s).
    clock.advance_awake(Duration::from_secs(10));
    clock.advance_boot(Duration::from_secs(10));

    // Trigger silent pruning via read-only GetActiveLeasesJSON BEFORE reconcile_expired_leases().
    let active = exec.get_active_leases_dto();
    assert!(
        active.leases.is_empty(),
        "expired TempFanCurves lease is silently pruned during active_leases_dual"
    );

    // reconcile_expired_leases() sees empty expire_due_dual(), yet MUST still revert hardware!
    exec.reconcile_expired_leases()
        .expect("reconcile after silent prune must succeed");
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Revert],
        "W4-03: hardware must revert TempFanCurves even after silent prune"
    );

    // Subsequent reconcile_expired_leases() must NOT issue a duplicate RevertFanProfiles.
    exec.reconcile_expired_leases()
        .expect("second reconcile must be a no-op");
    assert!(
        port.take_ops().is_empty(),
        "hardware is already reverted; no redundant RevertFanProfiles"
    );

    arbiter.shutdown_workers();
}

#[test]
fn w4_03_transient_revert_error_retries_on_next_reconcile() {
    let (exec, clock, port, arbiter) = make_executor();

    let resp = exec.execute(make_fan_lease_env(
        2,
        TrustZone::Zone3UserSession,
        1000,
        LeaseScope::ExplicitOrProfileBound,
        Some(5_000),
        None,
        r#"[{"name":"quiet"}]"#,
    ));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Apply(r#"[{"name":"quiet"}]"#.to_string())]
    );

    // Expire lease and inject a single transient RevertFanProfiles error.
    clock.advance_awake(Duration::from_secs(6));
    clock.advance_boot(Duration::from_secs(6));
    port.fail_next_revert.store(true, Ordering::SeqCst);

    let err = exec
        .reconcile_expired_leases()
        .expect_err("first reconcile must propagate transient revert failure");
    assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
    assert!(port.take_ops().is_empty());

    // Next reconcile sees expire_due_dual() == [] (already expired), yet applied_temp_fan_lease
    // was NOT cleared on failure, so it MUST retry RevertFanProfiles and succeed!
    exec.reconcile_expired_leases()
        .expect("retry reconcile must succeed");
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Revert],
        "W4-03: transient RevertFanProfiles failure must be retried on next reconcile"
    );

    // Once reverted, a further reconcile is a no-op.
    exec.reconcile_expired_leases()
        .expect("third reconcile must be a no-op");
    assert!(port.take_ops().is_empty());

    arbiter.shutdown_workers();
}

#[test]
fn w4_03_silent_prune_reconciles_on_power_state_and_session_disconnect() {
    let (exec, clock, port, arbiter) = make_executor();

    // Case 1: silent prune followed by on_power_state_changed().
    let r1 = exec.execute(make_fan_lease_env(
        3,
        TrustZone::Zone3UserSession,
        1000,
        LeaseScope::ExplicitOrProfileBound,
        Some(2_000),
        None,
        r#"[{"name":"ac"}]"#,
    ));
    assert!(matches!(r1.outcome, ActionOutcome::Applied { .. }));
    let _ = port.take_ops();

    clock.advance_awake(Duration::from_secs(3));
    clock.advance_boot(Duration::from_secs(3));
    assert!(exec.get_active_leases_dto().leases.is_empty());

    let revoked = exec
        .on_power_state_changed()
        .expect("on_power_state_changed must reconcile");
    assert_eq!(revoked, 0);
    assert_eq!(port.take_ops(), vec![FanOp::Revert]);

    // Case 2: silent prune followed by on_session_disconnected() for an unrelated session.
    let r2 = exec.execute(make_fan_lease_env(
        4,
        TrustZone::Zone3UserSession,
        1000,
        LeaseScope::ExplicitOrProfileBound,
        Some(2_000),
        None,
        r#"[{"name":"sess"}]"#,
    ));
    assert!(matches!(r2.outcome, ActionOutcome::Applied { .. }));
    let _ = port.take_ops();

    clock.advance_awake(Duration::from_secs(3));
    clock.advance_boot(Duration::from_secs(3));
    assert!(exec.get_active_leases_dto().leases.is_empty());

    let other_session = SessionIdentity {
        connection_id: ":1.999".to_string(),
        generation: 1,
        principal: "unix:uid=1001".to_string(),
    };
    let disc = exec
        .on_session_disconnected(&other_session)
        .expect("on_session_disconnected must reconcile");
    assert_eq!(disc, 0);
    assert_eq!(port.take_ops(), vec![FanOp::Revert]);

    arbiter.shutdown_workers();
}

#[test]
fn w4_03_silent_prune_of_higher_priority_lease_reapplies_fallback_curve() {
    let (exec, clock, port, arbiter) = make_executor();

    // Lower-priority user lease (longer TTL).
    let r_low = exec.execute(make_fan_lease_env(
        5,
        TrustZone::Zone3UserSession,
        1000,
        LeaseScope::ExplicitOrProfileBound,
        Some(30_000),
        None,
        r#"[{"name":"user_curve"}]"#,
    ));
    assert!(matches!(r_low.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Apply(r#"[{"name":"user_curve"}]"#.to_string())]
    );

    // Higher-priority safety lease (shorter TTL).
    let r_high = exec.execute(make_fan_lease_env(
        6,
        TrustZone::Zone1Core,
        0,
        LeaseScope::ExplicitOrProfileBound,
        Some(5_000),
        None,
        r#"[{"name":"safety_curve"}]"#,
    ));
    assert!(matches!(r_high.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Apply(r#"[{"name":"safety_curve"}]"#.to_string())]
    );

    // Expire safety lease and silently prune via read.
    clock.advance_awake(Duration::from_secs(6));
    clock.advance_boot(Duration::from_secs(6));
    assert_eq!(exec.get_active_leases_dto().leases.len(), 1);

    // reconcile_expired_leases() detects applied_temp_fan_lease != current_effective_temp_fan_key
    // and reapplies the fallback user_curve!
    exec.reconcile_expired_leases()
        .expect("reconcile fallback curve");
    assert_eq!(
        port.take_ops(),
        vec![FanOp::Apply(r#"[{"name":"user_curve"}]"#.to_string())]
    );

    arbiter.shutdown_workers();
}

#[test]
fn w4_13_epoch_mask_packing_roundtrip_without_wrap() {
    let packed = pack_ownership_epoch(OwnershipState::Fenced(EPOCH_MASK), true, EPOCH_MASK);
    let (own, latch, epoch) = unpack_ownership_epoch(packed);
    assert_eq!(own, OwnershipState::Fenced(EPOCH_MASK));
    assert!(latch);
    assert_eq!(epoch, EPOCH_MASK);
}
