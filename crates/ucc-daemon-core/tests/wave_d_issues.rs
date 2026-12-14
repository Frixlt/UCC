// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave D regression & contract tests for GitHub issues #52, #55, #56, and #57 (core).

mod common;
use common::BoundedBarrier as Barrier;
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
    ActionExecutor, ActionHardwarePort, CapabilityRegistry, DisplayDeviceController, EventBus,
    HardwareArbiter, HardwareDomain, HardwareHealth, LeaseManager, LeaseQuotas,
    LifecycleCoordinator, P0SafetyHardwarePort, ProfileTxEngine, StateSnapshot, StateStore,
    TransitionStatus, TxJournal,
};

struct RecordingPort {
    applied_temps: Mutex<Vec<String>>,
    clear_calls: AtomicUsize,
    brightness_calls: AtomicUsize,
    domain_calls: AtomicUsize,
    fail_clear: AtomicBool,
    fail_apply_temp: AtomicBool,
    apply_temp_calls: AtomicUsize,
}

impl RecordingPort {
    fn new() -> Self {
        Self {
            applied_temps: Mutex::new(Vec::new()),
            clear_calls: AtomicUsize::new(0),
            brightness_calls: AtomicUsize::new(0),
            domain_calls: AtomicUsize::new(0),
            fail_clear: AtomicBool::new(false),
            fail_apply_temp: AtomicBool::new(false),
            apply_temp_calls: AtomicUsize::new(0),
        }
    }
}

impl ActionHardwarePort for RecordingPort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        self.brightness_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.apply_temp_calls.fetch_add(1, Ordering::SeqCst);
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
        self.domain_calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "executed": cmd.action_id_str() }))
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
    let id = ActionId::new(payload.action_id_str());
    let (origin, principal) = if trust_zone == TrustZone::Zone1Core {
        (
            ActionOrigin::Internal {
                component: "core_test".to_string(),
            },
            CallerPrincipal::internal("core_test"),
        )
    } else {
        (
            ActionOrigin::Dbus {
                sender: ":1.55".to_string(),
                uid: 1000,
            },
            CallerPrincipal::unix_uid(1000, Some(":1.55".to_string())),
        )
    };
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
        origin,
        auth: AuthContext {
            principal,
            granted: PrivilegeLevel::ManageHardware,
            trust_zone,
        },
        session,
    }
}

struct BarrierGuard(Option<Arc<Barrier>>);
impl BarrierGuard {
    fn new(b: Arc<Barrier>) -> Self {
        Self(Some(b))
    }
    fn release(&mut self) {
        if let Some(b) = self.0.take() {
            b.wait();
        }
    }
}
impl Drop for BarrierGuard {
    fn drop(&mut self) {
        if let Some(b) = self.0.take() {
            b.release_best_effort();
        }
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
    arbiter.claim_ownership().expect("claim ownership");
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
    assert!(matches!(
        rx.try_recv(),
        Ok(SystemEvent::ProfileApplied { ref profile_id, .. }) if profile_id == "turbo"
    ));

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
    let resp = exec.execute(env_for(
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
    assert!(
        matches!(resp.outcome, ActionOutcome::Applied { .. }),
        "session_boost must apply"
    );
    assert_eq!(store.load().desired.active_profile_id, "session_boost");
    let revoked_cnt = exec
        .on_session_disconnected(&sess)
        .expect("disconnect reconcile ok");
    assert_eq!(revoked_cnt, 1);
    assert_eq!(store.load().desired.active_profile_id, "balanced");

    // Case 5: Power-state change (suspend/resume / AC<->BAT) revokes power-bound TempProfile.
    let resp = exec.execute(env_for(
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
    assert!(
        matches!(resp.outcome, ActionOutcome::Applied { .. }),
        "ac_boost must apply"
    );
    assert_eq!(store.load().desired.active_profile_id, "ac_boost");
    let power_revoked = exec
        .on_power_state_changed()
        .expect("power change reconcile ok");
    assert_eq!(power_revoked, 1);
    assert_eq!(store.load().desired.active_profile_id, "balanced");

    // Case 6: Rollback failure marks TransitionStatus::PartialDegraded and returns error.
    let resp = exec.execute(env_for(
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
    assert!(
        matches!(resp.outcome, ActionOutcome::Applied { .. }),
        "temp_fail_rollback must apply"
    );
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
    // Recovery retry after hardware clears must converge back to base_profile_id even though lease is already pruned.
    port.fail_clear.store(false, Ordering::SeqCst);
    let recovered = exec
        .reconcile_expired_leases()
        .expect("retry after transient clear failure must converge");
    assert_eq!(recovered.as_deref(), Some("balanced"));
    assert_eq!(store.load().desired.active_profile_id, "balanced");
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);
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
    assert_eq!(port.domain_calls.load(Ordering::SeqCst), 0);

    let clear_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::ClearTempProfile),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(
        clear_resp.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));

    // Non-profile commands remain allowed while durability_unknown == true.
    let disp_resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(disp_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.brightness_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn round1_p0_action_hardware_port_backed_by_display_controller_does_not_deadlock() {
    struct ArbiterBackedPort {
        display: DisplayDeviceController,
        clock: Arc<MockDeterministicClock>,
    }
    impl ActionHardwarePort for ArbiterBackedPort {
        fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
            self.display
                .set_brightness(percent, self.clock.awake_now().as_nanos(), |_| Ok(()))
                .map(|_| ())
                .map_err(|e| ActionError::retryable(ActionErrorCode::HardwareUnavailable, e))
        }
    }

    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
    });
    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    arbiter.claim_ownership().expect("claim ownership");
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(ArbiterBackedPort {
        display: DisplayDeviceController::new(Arc::clone(&arbiter), Arc::clone(&store)),
        clock: Arc::clone(&clock),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::new(LeaseQuotas::default())),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::new(Default::default())),
        Arc::new(EventBus::new()),
        clock,
        false,
        port,
    );

    let resp = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 80 }),
        None,
        Some(1_000),
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.display_brightness_overlay, Some(80));
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsDevice),
        HardwareHealth::Healthy
    );
}

#[test]
fn issue_64_suspend_from_starting_executes_p0_pwup_off_handoff() {
    struct RecordingP0 {
        pwup_off: AtomicUsize,
    }
    impl P0SafetyHardwarePort for RecordingP0 {
        fn set_pwup(&self, enable: bool, _level: u8) -> Result<(), String> {
            if !enable {
                self.pwup_off.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
        fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
            Ok(())
        }
        fn set_fans_auto(&self) -> Result<(), String> {
            Ok(())
        }
    }

    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    let coord = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(200),
    );
    assert_eq!(coord.phase(), LifecycleState::Starting);

    let hw = Arc::new(RecordingP0 {
        pwup_off: AtomicUsize::new(0),
    });
    let report = coord
        .suspend(Arc::clone(&hw))
        .expect("suspend from Starting must execute P0");
    assert!(report.all_ok());
    assert_eq!(hw.pwup_off.load(Ordering::SeqCst), 1);
    assert_eq!(coord.phase(), LifecycleState::Suspended);
}

#[test]
fn round2_p1_temp_profile_rollback_multi_scope_and_acquire_lease_upsert() {
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(RecordingPort::new());
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "balanced".to_string();
        st.desired.active_profile_id = "balanced".to_string();
    });
    let leases = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    arbiter.claim_ownership().expect("claim ownership");
    let caps = Arc::new(CapabilityRegistry::new(Default::default()));
    let bus = Arc::new(EventBus::new());
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        Arc::clone(&arbiter),
        caps,
        bus,
        clock.clone(),
        false,
        port.clone(),
    );
    exec.set_base_profile_id("balanced");

    // 1. Acquire ExplicitOrProfileBound TempProfile("quiet")
    let out1 = exec.execute(env_for(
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
    let lease1_id = match out1.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("expected Applied, got {other:?}"),
    };

    // 2. Inject hardware failure on SetTempProfile with DIFFERENT scope (SessionBound) by same principal.
    // Must release the newly created lease (no leak) and preserve lease #1 ("quiet").
    port.fail_apply_temp.store(true, Ordering::SeqCst);
    let env_sess = env_for(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "turbo".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
        }),
        None,
        Some(SessionIdentity {
            connection_id: ":1.55".to_string(),
            generation: 1,
            principal: "uid:1000".to_string(),
        }),
        TrustZone::Zone3UserSession,
    );
    let calls_before_sess = port.apply_temp_calls.load(Ordering::SeqCst);
    assert!(matches!(
        exec.execute(env_sess).outcome,
        ActionOutcome::Rejected(ref e)
            if e.code == ActionErrorCode::HardwareUnavailable
                && e.message.contains("injected apply_temp_profile failure")
    ));
    assert_eq!(
        port.apply_temp_calls.load(Ordering::SeqCst),
        calls_before_sess + 1,
        "rejection must come from hardware apply_temp_profile, not ingress validation"
    );
    let (_, active) = leases.active_leases(clock.awake_now().as_nanos());
    assert_eq!(
        active.len(),
        1,
        "failed multi-scope SetTempProfile must not leak a lease"
    );
    assert_eq!(active[0].lease_id, lease1_id);
    assert_eq!(active[0].payload["profile_id"], "quiet");

    // 3. Inject hardware failure on AcquireLease(TempProfile) upserting lease #1 ("quiet" -> "perf").
    // Must restore lease #1 ("quiet") rather than deleting it!
    let calls_before_acq = port.apply_temp_calls.load(Ordering::SeqCst);
    let out_acq = exec.execute(env_for(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: ucc_contracts::LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "profile_id": "perf" }),
        }),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    ));
    assert!(matches!(
        out_acq.outcome,
        ActionOutcome::Rejected(ref e)
            if e.code == ActionErrorCode::HardwareUnavailable
                && e.message.contains("injected apply_temp_profile failure")
    ));
    assert_eq!(
        port.apply_temp_calls.load(Ordering::SeqCst),
        calls_before_acq + 1,
        "AcquireLease rejection must come from hardware apply_temp_profile"
    );
    let (_, active_after) = leases.active_leases(clock.awake_now().as_nanos());
    assert_eq!(
        active_after.len(),
        1,
        "failed AcquireLease upsert must restore prior lease"
    );
    assert_eq!(active_after[0].lease_id, lease1_id);
    assert_eq!(active_after[0].payload["profile_id"], "quiet");
    assert_eq!(store.load().desired.active_profile_id, "quiet");
}

#[test]
fn round2_p1_arbiter_p2_queue_timeout_does_not_poison_state_store() {
    use ucc_daemon_core::{ArbiterPriority, PowerThermalController};
    use Barrier;

    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    arbiter.claim_ownership().expect("claim ownership");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let e_c = Arc::clone(&entered);
    let r_c = Arc::clone(&release);
    let arb_c = Arc::clone(&arbiter);
    let p1_holder = std::thread::spawn(move || {
        let _ = arb_c.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(3),
            move |_| {
                e_c.wait();
                r_c.wait();
            },
        );
    });
    entered.wait();
    let mut release_guard = BarrierGuard::new(Arc::clone(&release));

    let ptc = PowerThermalController::with_timeout(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(30),
    );
    let err = ptc
        .set_charge_thresholds(40, 80, 1_000_000_000, |_, _| Ok(()))
        .expect_err("P2 queued behind active P1 > timeout must time out");
    assert!(err.contains("timed out"), "unexpected error: {err}");

    // Arbiter did NOT poison EC (task timed out while TASK_PENDING), so StateStore must be Degraded, NOT Poisoned.
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Healthy
    );
    assert_eq!(
        store.load().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Degraded)
    );

    release_guard.release();
    p1_holder.join().expect("p1 join");
}

#[test]
fn round2_p1_journal_fail_closed_eof_corruption_and_schema_prefix() {
    let tmp = tempfile::TempDir::new().expect("tempdir");

    // 1. Newline-terminated corrupt JSON at EOF must fail closed (InvalidData)
    let p1 = tmp.path().join("corrupt_eof_nl.jsonl");
    std::fs::write(&p1, "{\"schema_version\":1,\"tx_id\":1,BROKEN}\n").unwrap();
    let j1 = TxJournal::new(&p1);
    let err1 = j1.replay_and_recover().expect_err("must fail closed");
    assert_eq!(err1.kind(), std::io::ErrorKind::InvalidData);

    // 2. Unterminated future/invalid schema_version prefixes must fail closed (InvalidData)
    for (name, payload) in [
        ("undelimited_v2", b"{\"schema_version\":2".as_slice()),
        ("float_v", b"{\"schema_version\":1.5,\"tx_id\":1".as_slice()),
        ("null_v", b"{\"schema_version\":null,\"tx_id\":1".as_slice()),
        (
            "torn_utf8_v2",
            b"{\"schema_version\":2,\"k\":\"caf\xc3".as_slice(),
        ),
    ] {
        let p = tmp.path().join(format!("{name}.jsonl"));
        std::fs::write(&p, payload).unwrap();
        let j = TxJournal::new(&p);
        let err = j
            .replay_and_recover()
            .expect_err(&format!("case {name} must fail closed"));
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidData,
            "case {name} expected InvalidData, got {err:?}"
        );
    }
}

#[test]
fn round3_idempotency_in_flight_deadline_exceeded_under_mock_clock() {
    use Barrier;

    struct BlockingPort {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }
    impl ActionHardwarePort for BlockingPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.entered.wait();
            self.release.wait();
            Ok(())
        }
    }

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let clock = Arc::new(MockDeterministicClock::new(
        [2u8; 16], 1_000_000, 1_000_000, 0,
    ));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
    });
    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    arbiter.claim_ownership().expect("claim ownership");
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        store,
        Arc::new(LeaseManager::new(LeaseQuotas::default())),
        arbiter,
        Arc::new(CapabilityRegistry::new(Default::default())),
        Arc::new(EventBus::new()),
        clock,
        false,
        Arc::new(BlockingPort {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }),
    ));

    let mut env1 = env_for(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 60 }),
        None,
        None,
        None,
        TrustZone::Zone3UserSession,
    );
    env1.request.idempotency_key = Some("idem-inflight-1".to_string());
    let mut env2 = env1.clone();
    env2.request.deadline_ms = Some(30);

    let exec_t = Arc::clone(&exec);
    let t1 = std::thread::spawn(move || exec_t.execute(env1));
    entered.wait();
    let mut release_guard = BarrierGuard::new(Arc::clone(&release));

    // Even with a frozen MockDeterministicClock, wall wait_timeout must break out with DeadlineExceeded.
    let res2 = exec.execute(env2);
    match res2.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::DeadlineExceeded);
        }
        other => panic!("expected DeadlineExceeded, got {other:?}"),
    }

    release_guard.release();
    assert!(matches!(
        t1.join().unwrap().outcome,
        ActionOutcome::Applied { .. }
    ));
}

#[test]
fn round3_arbiter_eviction_and_shutdown_drop_outside_lock_survives_panicking_drop() {
    use ucc_daemon_core::ArbiterPriority;
    use Barrier;

    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("intentional drop panic");
        }
    }

    let arbiter = Arc::new(HardwareArbiter::new(Default::default()));
    arbiter.claim_ownership().expect("claim ownership");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let e_c = Arc::clone(&entered);
    let r_c = Arc::clone(&release);
    let arb_c = Arc::clone(&arbiter);
    let blocker = std::thread::spawn(move || {
        let _ = arb_c.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(2),
            move |_| {
                e_c.wait();
                r_c.wait();
            },
        );
    });
    entered.wait();
    let mut release_guard = BarrierGuard::new(Arc::clone(&release));

    // Enqueue a P2 task whose captured guard panics on Drop when coalesced.
    let arb_t1 = Arc::clone(&arbiter);
    let t1 = std::thread::spawn(move || {
        let guard = PanicOnDrop;
        arb_t1.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            Some("k".to_string()),
            Duration::from_secs(2),
            move |_| {
                let _g = guard;
                1u32
            },
        )
    });
    let q_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_count(HardwareDomain::SysfsDevice) == 0 {
        assert!(
            std::time::Instant::now() < q_deadline,
            "t1 failed to enqueue on SysfsDevice"
        );
        std::thread::yield_now();
    }

    // Second P2 with same coalesce key evicts t1; PanicOnDrop must be caught outside exec.queue lock.
    let arb_t2 = Arc::clone(&arbiter);
    let t2 = std::thread::spawn(move || {
        arb_t2.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            Some("k".to_string()),
            Duration::from_secs(2),
            move |_| 2u32,
        )
    });

    // Join t1 BEFORE releasing blocker so we deterministically verify coalescing eviction (not worker execution).
    let t1_res = t1.join().expect("t1 join");
    assert!(
        matches!(
            t1_res,
            Err(ucc_daemon_core::ArbiterError::Coalesced {
                domain: "sysfs_device"
            })
        ),
        "expected Coalesced eviction, got {t1_res:?}"
    );
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsDevice),
        HardwareHealth::Healthy
    );

    release_guard.release();
    assert_eq!(t2.join().unwrap().unwrap(), 2);
    blocker.join().unwrap();

    // Also verify shutdown_workers drops a queued PanicOnDrop task outside locks without panicking or hanging.
    let entered2 = Arc::new(Barrier::new(2));
    let release2 = Arc::new(Barrier::new(2));
    let e2 = Arc::clone(&entered2);
    let r2 = Arc::clone(&release2);
    let arb_b2 = Arc::clone(&arbiter);
    let blocker2 = std::thread::spawn(move || {
        let _ = arb_b2.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(2),
            move |_| {
                e2.wait();
                r2.wait();
            },
        );
    });
    entered2.wait();
    let mut release2_guard = BarrierGuard::new(Arc::clone(&release2));
    let arb_t3 = Arc::clone(&arbiter);
    let t3 = std::thread::spawn(move || {
        let guard = PanicOnDrop;
        arb_t3.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_| {
                let _g = guard;
                3u32
            },
        )
    });
    let q_deadline2 = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_count(HardwareDomain::SysfsDevice) == 0 {
        assert!(
            std::time::Instant::now() < q_deadline2,
            "t3 failed to enqueue before shutdown"
        );
        std::thread::yield_now();
    }
    arbiter.shutdown_workers();
    let t3_res = t3.join().expect("t3 join");
    assert!(
        matches!(
            t3_res,
            Err(ucc_daemon_core::ArbiterError::WorkerStopped {
                domain: "sysfs_device"
            })
        ),
        "expected WorkerStopped, got {t3_res:?}"
    );
    release2_guard.release();
    blocker2.join().unwrap();
}

#[test]
fn round3_lease_restore_snapshot_does_not_resurrect_revoked_session() {
    let lm = LeaseManager::new(LeaseQuotas::default());
    let sess = SessionIdentity {
        connection_id: ":1.99".to_string(),
        generation: 1,
        principal: "uid:1000".to_string(),
    };
    let req1 = ucc_contracts::LeaseRequest {
        resource: ucc_contracts::LeaseResource::TempProfile,
        scope: LeaseScope::SessionBound,
        priority: ucc_contracts::LeasePriority::User,
        principal: CallerPrincipal::unix_uid(1000, Some(":1.99".to_string())),
        session: Some(sess.clone()),
        ttl_ms: None,
        revoke_on_power_state_change: true,
        is_active_console: false,
        payload: json!({ "profile_id": "quiet" }),
    };
    let (h1, prev1) = lm.acquire_with_previous(req1.clone(), 1_000).unwrap();
    assert!(prev1.is_none());

    let mut req2 = req1;
    req2.payload = json!({ "profile_id": "turbo" });
    let (h2, prev2) = lm.acquire_with_previous(req2, 2_000).unwrap();
    assert_eq!(h1.lease_id, h2.lease_id);
    let snap = prev2.expect("upsert must return previous snapshot");
    assert_eq!(snap.handle().payload["profile_id"], "quiet");

    // Session disconnects while hardware apply is in flight.
    let revoked = lm.revoke_session(&sess);
    assert_eq!(revoked.len(), 1);

    // Late rollback must NOT resurrect the revoked session's lease!
    lm.restore_snapshot(snap);
    assert_eq!(lm.active_count(3_000), 0);
}

#[test]
fn issue_80_historical_compensation_failed_superseded_by_later_committed_tx_and_unrecovered_sets_durability_unknown(
) {
    use ucc_contracts::{JournalEntry, OpId, ResourceKey, ResourceValue, WriteState};
    let dir = tempfile::tempdir().unwrap();
    let jpath = dir.path().join("tx_journal.json");
    let journal = Arc::new(TxJournal::new(&jpath));

    // Scenario A: tx_id=2 ends in CompensationFailed, followed by clean tx_id=3 ConfirmedApplied.
    let mut e2 = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey("profile.tdp".into()),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::I64(45),
        target_value: ResourceValue::I64(210),
        state: WriteState::Dispatched,
    };
    journal.append_durable(2, &e2).unwrap();
    e2.state = WriteState::CompensationFailed;
    journal.append_durable(2, &e2).unwrap();

    let e3 = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey("profile.tdp".into()),
        expected_resource_rev: 2,
        baseline_value: ResourceValue::I64(45),
        target_value: ResourceValue::I64(65),
        state: WriteState::ConfirmedApplied,
    };
    journal.append_durable(3, &e3).unwrap();

    let replay_a = journal.replay_and_recover().unwrap();
    assert!(
        replay_a.unresolved_tx_ids.is_empty(),
        "historical CompensationFailed superseded by later ConfirmedApplied must not lock out restarts: {:?}",
        replay_a.unresolved_tx_ids
    );
    let store_a = Arc::new(StateStore::new(StateSnapshot::default()));
    let _engine_a = ProfileTxEngine::new(Arc::clone(&store_a), Arc::clone(&journal));
    assert!(!store_a.load().applied.durability_unknown);
    assert!(!store_a.load().applied.mode_reapply_pending);

    // Scenario B: a subsequent unrecovered CompensationFailed (tx_id=4) with no later Committed tx
    // MUST stay unresolved and surface durability_unknown=true + TransitionStatus::Unknown.
    let mut e4 = e2;
    e4.state = WriteState::CompensationFailed;
    journal.append_durable(4, &e4).unwrap();

    let replay_b = journal.replay_and_recover().unwrap();
    assert_eq!(replay_b.unresolved_tx_ids, vec![4]);
    let store_b = Arc::new(StateStore::new(StateSnapshot::default()));
    let _engine_b = ProfileTxEngine::new(Arc::clone(&store_b), Arc::clone(&journal));
    let snap_b = store_b.load();
    assert!(snap_b.applied.durability_unknown);
    assert!(snap_b.applied.mode_reapply_pending);
    assert_eq!(snap_b.transition_status, TransitionStatus::Unknown);
}

#[test]
fn handoff_lease_manager_revoke_matching_atomic_and_preserves_safety() {
    let lm = LeaseManager::new(LeaseQuotas::default());
    let root_ext = AuthContext {
        principal: CallerPrincipal::unix_uid(0, None),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone2Extension,
    };
    let core = AuthContext {
        principal: CallerPrincipal::unix_uid(0, None),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone1Core,
    };

    let _ = lm
        .acquire(
            ucc_contracts::LeaseRequest {
                resource: ucc_contracts::LeaseResource::TempProfile,
                priority: ucc_contracts::LeasePriority::User,
                scope: LeaseScope::ExplicitOrProfileBound,
                principal: CallerPrincipal::unix_uid(1000, Some(":1.42".into())),
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({ "profile_id": "custom-1" }),
            },
            1_000,
        )
        .unwrap();
    let _ = lm
        .acquire(
            ucc_contracts::LeaseRequest {
                resource: ucc_contracts::LeaseResource::TempProfile,
                priority: ucc_contracts::LeasePriority::Safety,
                scope: LeaseScope::ExplicitOrProfileBound,
                principal: CallerPrincipal::internal("thermal"),
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "custom-1" }),
            },
            1_000,
        )
        .unwrap();

    // Zone2Extension root admin revokes User matching lease but MUST NOT touch Safety lease.
    let revoked_ext = lm.revoke_matching(&root_ext, 2_000, |h| {
        h.resource == ucc_contracts::LeaseResource::TempProfile
            && h.payload.get("profile_id").and_then(|v| v.as_str()) == Some("custom-1")
    });
    assert_eq!(revoked_ext, 1);
    let (_, remaining) = lm.active_leases(2_000);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].priority, ucc_contracts::LeasePriority::Safety);

    // Zone1Core can revoke Safety lease.
    let revoked_core = lm.revoke_matching(&core, 2_000, |h| {
        h.resource == ucc_contracts::LeaseResource::TempProfile
    });
    assert_eq!(revoked_core, 1);
    assert!(lm.active_leases(2_000).1.is_empty());
}

#[test]
fn round4_unknown_outcome_epoch_advances_when_already_unknown() {
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    // Default transition_status is already Unknown.
    assert_eq!(store.load().transition_status, TransitionStatus::Unknown);
    let epoch0 = store.load().unknown_outcome_epoch;

    store.commit_transition(|st| {
        st.mark_unknown_outcome();
    });
    let epoch1 = store.load().unknown_outcome_epoch;
    assert_eq!(epoch1, epoch0 + 1);

    // Repeating mark_unknown_outcome while already Unknown must still advance the epoch.
    store.commit_transition(|st| {
        st.mark_unknown_outcome();
    });
    assert_eq!(store.load().unknown_outcome_epoch, epoch1 + 1);

    // A normal transition that does not touch transition_status must NOT advance the epoch.
    store.commit_transition(|st| {
        st.desired.base_profile_id = "quiet".to_string();
    });
    assert_eq!(store.load().unknown_outcome_epoch, epoch1 + 1);
}
