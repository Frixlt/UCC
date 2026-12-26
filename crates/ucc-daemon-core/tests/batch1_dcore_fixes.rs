// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Batch 1 `ucc-daemon-core` fixes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionId, ActionOrigin, ActionOutcome,
    ActionPayload, ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeasePriority,
    LeaseRequest, LeaseResource, LeaseScope, OwnershipState, PrivilegeLevel, SessionIdentity,
    TrustZone,
};
use ucc_core::clock::{BootTimestamp, DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::arbiter::{ArbiterError, ArbiterLimits, HardwareArbiter, HardwareDomain};
use ucc_daemon_core::event_bus::EventBus;
use ucc_daemon_core::executor::ActionExecutor;
use ucc_daemon_core::lease::{LeaseManager, LeaseQuotas};
use ucc_daemon_core::ports::ActionHardwarePort;
use ucc_daemon_core::state::{StateSnapshot, StateStore};
use ucc_daemon_core::telemetry::CapabilityRegistry;

fn boot_ts(id: u8, ns: u64) -> BootTimestamp {
    let mut boot_id = [0u8; 16];
    boot_id[0] = id;
    BootTimestamp::new(boot_id, ns)
}

fn core_auth() -> AuthContext {
    AuthContext {
        principal: CallerPrincipal {
            quota_key: "internal:test".to_string(),
            uid: Some(0),
            pid: Some(1),
            transport_id: None,
        },
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn make_env(corr_id: u64, payload: ActionPayload) -> ActionEnvelope {
    ActionEnvelope {
        correlation_id: corr_id,
        origin: ActionOrigin::Dbus {
            sender: ":1.1".to_string(),
            uid: 0,
        },
        auth: core_auth(),
        session: None,
        request: ActionRequest {
            id: ActionId::new(payload.action_id_str()),
            schema_version: ucc_contracts::ContractVersion::default(),
            expected_revision: None,
            deadline_ms: Some(2_000),
            idempotency_key: None,
            lease: None,
            payload,
        },
    }
}

#[test]
fn restore_snapshot_does_not_resurrect_revoked_session_bound_lease() {
    let mgr = LeaseManager::new(LeaseQuotas::default());
    let sess_v1 = SessionIdentity {
        connection_id: ":1.42".to_string(),
        principal: "user:1000".to_string(),
        generation: 1,
    };
    let sess_v2 = SessionIdentity {
        connection_id: ":1.42".to_string(),
        principal: "user:1000".to_string(),
        generation: 2,
    };
    let mk_req = |sess: SessionIdentity, revoke_on_power: bool| LeaseRequest {
        principal: CallerPrincipal {
            quota_key: "user:1000".to_string(),
            uid: Some(1000),
            pid: Some(100),
            transport_id: Some("dbus:1000".to_string()),
        },
        is_active_console: true,
        session: Some(sess),
        scope: LeaseScope::SessionBound,
        resource: LeaseResource::TempProfile,
        priority: LeasePriority::User,
        ttl_ms: Some(10_000),
        revoke_on_power_state_change: revoke_on_power,
        payload: json!({ "profile_id": "silent" }),
    };

    // Case 1: SessionBound revoked concurrently before rollback.
    let (h1, prev) = mgr
        .acquire_with_deadline(
            mk_req(sess_v1.clone(), false),
            1_000,
            boot_ts(1, 1_000),
            false,
        )
        .expect("acquire v1");
    assert!(prev.is_none());

    let (_h1_b, prev_snap) = mgr
        .acquire_with_deadline(
            mk_req(sess_v1.clone(), false),
            2_000,
            boot_ts(1, 2_000),
            false,
        )
        .expect("overwrite v1");
    let prev_snap = prev_snap.expect("overwritten snapshot for v1");
    assert_eq!(prev_snap.handle().lease_id, h1.lease_id);

    let _ = mgr.revoke_session(&sess_v1);
    mgr.restore_snapshot_at_dual(prev_snap, 3_000, boot_ts(1, 3_000));
    assert!(
        mgr.active_leases_dual(3_000, boot_ts(1, 3_000))
            .1
            .into_iter()
            .all(|h| h.lease_id != h1.lease_id),
        "revoked SessionBound lease snapshot must not be resurrected"
    );

    // Case 2: revoke_on_power_state_change lease revoked by power event before rollback.
    let (h2, prev2) = mgr
        .acquire_with_deadline(
            mk_req(sess_v2.clone(), true),
            4_000,
            boot_ts(1, 4_000),
            false,
        )
        .expect("acquire v2");
    assert!(prev2.is_none());
    let (_h2_b, prev_snap2) = mgr
        .acquire_with_deadline(mk_req(sess_v2, true), 5_000, boot_ts(1, 5_000), false)
        .expect("overwrite v2");
    let prev_snap2 = prev_snap2.expect("overwritten snapshot for v2");
    assert_eq!(prev_snap2.handle().lease_id, h2.lease_id);

    let _ = mgr.revoke_power_state_bound_dual(6_000, boot_ts(1, 6_000));
    mgr.restore_snapshot_at_dual(prev_snap2, 7_000, boot_ts(1, 7_000));
    assert!(
        mgr.active_leases_dual(7_000, boot_ts(1, 7_000))
            .1
            .into_iter()
            .all(|h| h.lease_id != h2.lease_id),
        "power-revoked lease snapshot must not be resurrected"
    );
}

#[test]
fn claim_ownership_rejects_poisoned_non_ec_domain() {
    let arbiter = HardwareArbiter::new(ArbiterLimits::default());
    arbiter.mark_domain_poisoned(HardwareDomain::HidLighting);
    assert!(matches!(
        arbiter.claim_ownership_with_state(),
        Err(ArbiterError::DomainPoisoned {
            domain: "hid_lighting"
        })
    ));
    assert_ne!(arbiter.ownership(), OwnershipState::Claimed(2));
    arbiter.shutdown_workers();
}

#[test]
fn shutdown_workers_report_handles_caller_in_flight() {
    let arbiter = HardwareArbiter::new(ArbiterLimits::default());
    let _ = arbiter.claim_ownership().expect("claim");
    let bus_guard = arbiter
        .try_lock_physical_bus_for(HardwareDomain::Ec, Duration::from_millis(50))
        .expect("bus guard");
    drop(bus_guard);
    let report = arbiter.shutdown_workers_report();
    assert!(report.all_retired());
}

#[derive(Default)]
struct ApplyAndClassifyPort {
    force_unknown: AtomicBool,
    force_known: AtomicBool,
    fail_apply: AtomicBool,
}

impl ActionHardwarePort for ApplyAndClassifyPort {
    fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        Err(ActionError::retryable(
            ActionErrorCode::HardwareUnavailable,
            "simulated hardware error",
        ))
    }

    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&ucc_contracts::LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        if self.fail_apply.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "simulated apply failure",
            ));
        }
        Ok(json!({ "cmd": cmd.action_id_str() }))
    }

    fn classify_outcome_unknown(&self, _err: &ActionError) -> Option<bool> {
        if self.force_unknown.load(Ordering::Acquire) {
            return Some(true);
        }
        if self.force_known.load(Ordering::Acquire) {
            return Some(false);
        }
        None
    }
}

fn make_executor(
    arbiter: Arc<HardwareArbiter>,
    store: Arc<StateStore>,
    port: Arc<ApplyAndClassifyPort>,
    now_ns: u64,
) -> ActionExecutor {
    let mut boot_id = [0u8; 16];
    boot_id[0] = 1;
    let clock: Arc<dyn DeterministicClock> = Arc::new(MockDeterministicClock::new(
        boot_id,
        now_ns,
        now_ns,
        now_ns as i64,
    ));
    ActionExecutor::with_hardware_port(
        store,
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::default()),
        clock,
        false,
        port as Arc<dyn ActionHardwarePort>,
    )
}

#[test]
fn apply_profile_commits_profile_json_id_instead_of_base() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.desired.base_profile_id = "balanced".to_string();
        st.desired.active_profile_id = "balanced".to_string();
    });
    let port = Arc::new(ApplyAndClassifyPort::default());
    let exec = make_executor(arbiter.clone(), store.clone(), port, 1_000_000);

    let res = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: r#"{"id":"performance","name":"Performance"}"#.to_string(),
        }),
    ));
    assert!(matches!(res.outcome, ActionOutcome::Applied { .. }));
    let snap = store.load();
    assert_eq!(snap.desired.active_profile_id, "performance");
    assert_eq!(snap.desired.base_profile_id, "balanced");
    arbiter.shutdown_workers();
}

#[test]
fn classify_outcome_unknown_overrides_epoch_side_channel() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let port = Arc::new(ApplyAndClassifyPort::default());
    let exec = make_executor(arbiter.clone(), store, Arc::clone(&port), 2_000_000);

    // 1. force_unknown=true promotes HardwareUnavailable to OutcomeUnknown with NO epoch bump.
    port.fail_apply.store(true, Ordering::Release);
    port.force_unknown.store(true, Ordering::Release);
    let r1 = exec.execute(make_env(
        10,
        ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: r#"{"id":"silent"}"#.to_string(),
        }),
    ));
    assert!(
        matches!(r1.outcome, ActionOutcome::OutcomeUnknown { .. }),
        "expected OutcomeUnknown, got {:?}",
        r1.outcome
    );

    // 2. force_known=true keeps HardwareUnavailable as Rejected.
    port.force_unknown.store(false, Ordering::Release);
    port.force_known.store(true, Ordering::Release);
    let r2 = exec.execute(make_env(
        11,
        ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: r#"{"id":"silent"}"#.to_string(),
        }),
    ));
    assert!(
        matches!(r2.outcome, ActionOutcome::Rejected(_)),
        "expected Rejected, got {:?}",
        r2.outcome
    );

    arbiter.shutdown_workers();
}
