// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave D regression & contract tests for GitHub issues #52, #55, #56, and #57 (core).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionId, ActionOrigin, ActionOutcome,
    ActionPayload, ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeaseScope, LeaseSpec,
    LifecycleState, OwnershipState, PrivilegeLevel, SessionIdentity, SystemEvent, TrustZone,
    CONTRACT_VERSION,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, CapabilityRegistry, EventBus, HardwareArbiter,
    HardwareDomain, HardwareHealth, LeaseManager, LeaseQuotas, ProfileTxEngine, StateSnapshot,
    StateStore, TransitionStatus, TxJournal,
};

struct RecordingPort {
    applied_temps: Mutex<Vec<String>>,
    clear_calls: AtomicUsize,
    brightness_calls: AtomicUsize,
    fail_clear: AtomicBool,
    fail_apply_temp: AtomicBool,
}

impl RecordingPort {
    fn new() -> Self {
        Self {
            applied_temps: Mutex::new(Vec::new()),
            clear_calls: AtomicUsize::new(0),
            brightness_calls: AtomicUsize::new(0),
            fail_clear: AtomicBool::new(false),
            fail_apply_temp: AtomicBool::new(false),
        }
    }
}

impl ActionHardwarePort for RecordingPort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        self.brightness_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        if self.fail_apply_temp.load(Ordering::SeqCst) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected apply_temp_profile failure",
            ));
        }
        self.applied_temps
            .lock()
            .unwrap()
            .push(profile_id.to_string());
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        self.clear_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_clear.load(Ordering::SeqCst) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected clear_temp_profile rollback failure",
            ));
        }
        Ok(())
    }

    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        Ok(json!({ "executed": ActionPayload::Core(cmd.clone()).action_id_str() }))
    }
}

fn setup_executor(
    port: Arc<RecordingPort>,
    clock: Arc<MockDeterministicClock>,
) -> (
    Arc<StateStore>,
    Arc<EventBus>,
    Arc<HardwareArbiter>,
    ActionExecutor,
) {
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "balanced".to_string();
        st.desired.active_profile_id = "balanced".to_string();
    });
    let leases = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    let caps = Arc::new(CapabilityRegistry::new(Default::default()));
    let bus = Arc::new(EventBus::new());
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        leases,
        Arc::clone(&arbiter),
        caps,
        Arc::clone(&bus),
        clock,
        false,
        port,
    );
    (store, bus, arbiter, exec)
}

fn env_for(
    payload: ActionPayload,
    lease: Option<LeaseSpec>,
    deadline_ms: Option<u64>,
    session: Option<SessionIdentity>,
    trust_zone: TrustZone,
) -> ActionEnvelope {
    let uid = if trust_zone == TrustZone::Zone1Core {
        0
    } else {
        1000
    };
    let sender = if trust_zone == TrustZone::Zone1Core {
        ":1.1"
    } else {
        ":1.55"
    };
    let id = ActionId::new(payload.action_id_str());
    ActionEnvelope {
        correlation_id: 42,
        request: ActionRequest {
            id,
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms,
            payload,
            lease,
        },
        origin: ActionOrigin::Dbus {
            sender: sender.to_string(),
            uid,
        },
        auth: AuthContext {
            principal: CallerPrincipal::unix_uid(uid, Some(sender.to_string())),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone,
        },
        session,
    }
}

#[test]
fn issue_52_diagnostics_separates_worker_readiness_from_hardware_ownership_and_availability() {
    let port = Arc::new(RecordingPort::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16], 1_000_000, 1_000_000, 0,
    ));
    let (_store, _bus, arbiter, exec) = setup_executor(port, clock);

    // 1. Fresh daemon without verified EC lease / unavailable driver: must NOT claim EC healthy/claimed.
    let diag_initial = exec.get_diagnostics_dto();
    assert_eq!(diag_initial.lifecycle, LifecycleState::Running);
    assert_eq!(diag_initial.ownership, OwnershipState::Free);
    assert_eq!(
        diag_initial.domain_health.get("ec").map(String::as_str),
        Some("unknown")
    );

    // 2. Explicit missing device / unsupported platform / read-only preview state.
    exec.set_read_only_preview(true);
    exec.set_hardware_diagnostics(
        OwnershipState::Free,
        [
            (HardwareDomain::Ec, HardwareHealth::Unavailable),
            (HardwareDomain::SysfsCpu, HardwareHealth::Unavailable),
        ],
    );
    let diag_preview = exec.get_diagnostics_dto();
    assert_eq!(diag_preview.ownership, OwnershipState::Free);
    assert_eq!(
        diag_preview.domain_health.get("ec").map(String::as_str),
        Some("unavailable")
    );
    assert_eq!(
        diag_preview
            .domain_health
            .get("sysfs_cpu")
            .map(String::as_str),
        Some("unavailable")
    );

    // 3. Verified live EC lease publishes Claimed + Healthy.
    let _ = arbiter.claim_ownership();
    exec.set_read_only_preview(false);
    exec.set_hardware_diagnostics(
        OwnershipState::Claimed(1),
        [(HardwareDomain::Ec, HardwareHealth::Healthy)],
    );
    let diag_live = exec.get_diagnostics_dto();
    assert!(matches!(diag_live.ownership, OwnershipState::Claimed(_)));
    assert_eq!(
        diag_live.domain_health.get("ec").map(String::as_str),
        Some("healthy")
    );

    // 4. Arbiter safety fence overrides observed Claimed ownership.
    let _ = arbiter.engage_p0_fence(OwnershipState::Fenced(2));
    let diag_fenced = exec.get_diagnostics_dto();
    assert!(matches!(diag_fenced.ownership, OwnershipState::Fenced(_)));
}

#[test]
fn issue_55_temp_profile_restores_base_or_next_lease_on_all_end_conditions() {
    let port = Arc::new(RecordingPort::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let (store, bus, _arbiter, exec) = setup_executor(Arc::clone(&port), Arc::clone(&clock));
    let mut rx = bus.subscribe_state();

    // Case 1: ClearTempProfile restores base_profile_id and emits ProfileApplied.
    let resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "turbo".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10_000),
        }),
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "turbo");
    let _ = rx.try_recv();

    let clear_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::ClearTempProfile),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(clear_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "balanced");
    assert_eq!(port.clear_calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        rx.try_recv(),
        Ok(SystemEvent::ProfileApplied { ref profile_id, .. }) if profile_id == "balanced"
    ));

    // Case 2: Overlapping leases + ReleaseLease restores next eligible lease, then base.
    let low_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "quiet".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
        }),
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    let low_id = match low_resp.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("expected Applied, got {other:?}"),
    };
    let high_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "performance".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
        }),
        None,
        None,
        TrustZone::Zone1Core,
    ));
    let high_id = match high_resp.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("expected Applied, got {other:?}"),
    };
    assert_eq!(store.load().desired.active_profile_id, "performance");

    // Releasing the higher-priority lease restores "quiet" (next eligible lease).
    let rel_high = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: high_id }),
        None,
        None,
        None,
        TrustZone::Zone1Core,
    ));
    assert!(matches!(rel_high.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "quiet");

    // Releasing the remaining lease restores "balanced" (base profile).
    let rel_low = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: low_id }),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(rel_low.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "balanced");

    // Case 3: TTL expiration restores base without requiring another lease request.
    let ttl_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(5_000),
        }),
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(ttl_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "gaming");

    clock.advance_awake(Duration::from_nanos(5_000_000_001));
    let restored = exec.reconcile_expired_leases().expect("reconcile ok");
    assert_eq!(restored.as_deref(), Some("balanced"));
    assert_eq!(store.load().desired.active_profile_id, "balanced");
    assert_eq!(exec.get_active_leases_dto().leases.len(), 0);

    // Case 4: Session disconnect revokes SessionBound TempProfile and restores base.
    let sess = SessionIdentity::new(":1.77", 1, "uid:1000");
    let _ = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "session_boost".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
        }),
        None,
        Some(sess.clone()),
        TrustZone::Zone3UserSession,
    ));
    assert_eq!(store.load().desired.active_profile_id, "session_boost");
    let revoked_cnt = exec
        .on_session_disconnected(&sess)
        .expect("disconnect reconcile ok");
    assert_eq!(revoked_cnt, 1);
    assert_eq!(store.load().desired.active_profile_id, "balanced");

    // Case 5: Power-state change (suspend/resume / AC<->BAT) revokes power-bound TempProfile.
    let _ = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "ac_boost".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: None,
        }),
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert_eq!(store.load().desired.active_profile_id, "ac_boost");
    let power_revoked = exec
        .on_power_state_changed()
        .expect("power change reconcile ok");
    assert_eq!(power_revoked, 1);
    assert_eq!(store.load().desired.active_profile_id, "balanced");

    // Case 6: Rollback failure marks TransitionStatus::PartialDegraded and returns error.
    let _ = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "temp_fail_rollback".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
        }),
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    port.fail_clear.store(true, Ordering::SeqCst);
    clock.advance_awake(Duration::from_nanos(2_000_000_000));
    let err = exec
        .reconcile_expired_leases()
        .expect_err("rollback failure must be reported");
    assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );
}

#[test]
fn issue_56_expired_action_deadline_causes_zero_side_effects() {
    let port = Arc::new(RecordingPort::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let (store, _bus, _arbiter, exec) = setup_executor(Arc::clone(&port), Arc::clone(&clock));

    let admitted_at_ns = clock.awake_now().as_nanos();
    let req = env_for(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 77 }),
        None,
        Some(500),
        None,
        TrustZone::Zone3UserSession,
    );

    // Simulate blocked offload lane: 600ms elapses before dispatch reaches ActionExecutor.
    clock.advance_awake(Duration::from_nanos(600_000_000));
    let rev_before = store.load().published_revision;
    let resp = exec.execute_with_deadline(req, admitted_at_ns);
    assert!(matches!(
        resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::DeadlineExceeded
    ));
    assert_eq!(port.brightness_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.load().published_revision, rev_before);
    assert_eq!(store.load().desired.display_brightness_overlay, None);

    // Within-budget action succeeds normally.
    let fresh_admitted = clock.awake_now().as_nanos();
    clock.advance_awake(Duration::from_nanos(100_000_000));
    let ok_req = env_for(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 65 }),
        None,
        Some(500),
        None,
        TrustZone::Zone3UserSession,
    );
    let ok_resp = exec.execute_with_deadline(ok_req, fresh_admitted);
    assert!(matches!(ok_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.brightness_calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.load().desired.display_brightness_overlay, Some(65));
}

#[test]
fn issue_57_durability_unknown_journal_blocks_live_profile_mutations() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let journal_path = tmp.path().join("tx_journal.json");
    std::fs::write(&journal_path, "{\"schema_version\":999,\"tx_id\":1}\n")
        .expect("write incompatible journal");

    let port = Arc::new(RecordingPort::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16], 1_000_000, 1_000_000, 0,
    ));
    let (store, _bus, _arbiter, exec) = setup_executor(Arc::clone(&port), clock);

    let journal = Arc::new(TxJournal::new(journal_path));
    let _tx_engine = ProfileTxEngine::new(Arc::clone(&store), journal);
    assert!(store.load().applied.durability_unknown);

    // Live profile mutation must fail closed until journal recovery succeeds.
    let resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        }),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(
        resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));

    let temp_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "turbo".to_string(),
        }),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(
        temp_resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert!(port.applied_temps.lock().unwrap().is_empty());
}
