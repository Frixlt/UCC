// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic regression tests for Round 1 stabilization wave (Fixer F3):
//! - Finding 1 (P1): `DEGRADED_TEMP_PROFILE` clearing on converged profile I/O paths and
//!   detection in `needs_temp_profile_reconcile` / `reconcile_temp_profile_and_fan_io`.
//! - Finding 2 (P1): `DEGRADED_TEMP_FAN_CURVES` detection + `force_io` in
//!   `reconcile_temp_fan_curves_only` and clearing on converged fan I/O paths.
//! - Finding 3 (P2): `IdempotencyCache::abort_in_flight` propagates sidecar persistence errors
//!   and `IdemGuard::drop` marks `durability_unknown = true` in `StateStore`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeaseResource, LeaseScope, LeaseSpec,
    LifecycleState, OwnershipState, PrivilegeLevel, SessionIdentity, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, HardwareDomain, HardwareHealth, LeaseManager, StateSnapshot, StateStore,
    ThermalSafetyState, TransitionStatus,
};

const VALID_FAN_CURVE: &str = r#"[{"name":"c1","tableCPU":[{"temp":40,"speed":30},{"temp":80,"speed":90}],"tableGPU":[{"temp":40,"speed":30},{"temp":80,"speed":90}]}]"#;

fn running_store() -> Arc<StateStore> {
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.observed.ownership = OwnershipState::Claimed(1);
        st.observed.thermal_safety = ThermalSafetyState::Normal;
        *st.transition_status = TransitionStatus::Converged;
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
        for d in HardwareDomain::ALL {
            st.observed
                .domain_health
                .insert(d.as_str().into(), HardwareHealth::Healthy);
        }
    });
    store
}

fn admin_auth() -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::unix_uid(0, Some(":1.42".to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn make_env(
    correlation_id: u64,
    payload: ActionPayload,
    idempotency_key: Option<&str>,
) -> ActionEnvelope {
    ActionEnvelope {
        correlation_id,
        request: ActionRequest {
            id: payload.action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: idempotency_key.map(str::to_string),
            expected_revision: None,
            deadline_ms: None,
            payload,
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.42".to_string(),
            uid: 0,
        },
        auth: admin_auth(),
        session: Some(SessionIdentity {
            connection_id: ":1.42".to_string(),
            generation: 1,
            principal: "uid:0".to_string(),
        }),
    }
}

struct ControllablePort {
    fail_clear_temp: AtomicBool,
    fail_apply_temp: AtomicBool,
    fail_fan_revert: AtomicBool,
    fan_revert_calls: AtomicUsize,
}

impl ControllablePort {
    fn new() -> Self {
        Self {
            fail_clear_temp: AtomicBool::new(false),
            fail_apply_temp: AtomicBool::new(false),
            fail_fan_revert: AtomicBool::new(false),
            fan_revert_calls: AtomicUsize::new(0),
        }
    }
}

impl ActionHardwarePort for ControllablePort {
    fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        if self.fail_apply_temp.load(Ordering::SeqCst) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected apply_temp_profile failure",
            ));
        }
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        if self.fail_clear_temp.load(Ordering::SeqCst) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected clear_temp_profile failure",
            ));
        }
        Ok(())
    }

    fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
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
        if matches!(cmd, CoreCommand::RevertFanProfiles) {
            self.fan_revert_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_fan_revert.load(Ordering::SeqCst) {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "injected fan revert failure",
                ));
            }
        }
        Ok(json!({ "ok": true }))
    }
}

fn setup_executor() -> (
    Arc<StateStore>,
    Arc<MockDeterministicClock>,
    Arc<HardwareArbiter>,
    Arc<ControllablePort>,
    ActionExecutor,
) {
    let clock = Arc::new(MockDeterministicClock::new(
        [0x33; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let port = Arc::new(ControllablePort::new());
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );
    (store, clock, arbiter, port, exec)
}

fn degrade_temp_profile(
    exec: &ActionExecutor,
    store: &StateStore,
    clock: &MockDeterministicClock,
    port: &ControllablePort,
    corr: u64,
    temp_profile: &str,
) {
    let acq = exec.execute(make_env(
        corr,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(100),
            payload: json!({ "profile_id": temp_profile }),
        }),
        None,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));

    port.fail_clear_temp.store(true, Ordering::SeqCst);
    clock.advance_awake(Duration::from_millis(200));
    clock.advance_boot(Duration::from_millis(200));
    assert!(exec.reconcile_expired_leases().is_err());
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );
}

fn degrade_temp_fan(
    exec: &ActionExecutor,
    store: &StateStore,
    clock: &MockDeterministicClock,
    port: &ControllablePort,
    corr: u64,
) {
    let acq = exec.execute(make_env(
        corr,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(100),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE }),
        }),
        None,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));

    port.fail_fan_revert.store(true, Ordering::SeqCst);
    clock.advance_awake(Duration::from_millis(200));
    clock.advance_boot(Duration::from_millis(200));
    assert!(exec.reconcile_temp_fan_curves_only().is_err());
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );
}

#[test]
fn r1_f1_degraded_temp_profile_clears_via_set_active_profile_apply_profile_and_temp_acquire() {
    let (store, clock, arbiter, port, exec) = setup_executor();

    // 1. Recovery via SetActiveProfile -> set_base_profile_id_locked(hw_applied = true)
    // Re-arm fail_clear_temp immediately after execute() so reconcile_expired_leases() would fail
    // if SetActiveProfile had NOT already cleared DEGRADED_TEMP_PROFILE itself.
    degrade_temp_profile(&exec, &store, &clock, &port, 1, "gaming");
    port.fail_clear_temp.store(false, Ordering::SeqCst);
    let sw = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        }),
        None,
    ));
    assert!(matches!(sw.outcome, ActionOutcome::Applied { .. }));
    port.fail_clear_temp.store(true, Ordering::SeqCst);
    exec.reconcile_expired_leases()
        .expect("DEGRADED_TEMP_PROFILE must already be cleared before reconcile");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "DEGRADED_TEMP_PROFILE must not remain wedged after SetActiveProfile converges"
    );

    // 2. Recovery via ApplyProfile -> dispatch_apply_profile
    degrade_temp_profile(&exec, &store, &clock, &port, 3, "gaming");
    port.fail_clear_temp.store(false, Ordering::SeqCst);
    let apply = exec.execute(make_env(
        4,
        ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: r#"{"id":"performance","name":"Performance"}"#.to_string(),
        }),
        None,
    ));
    assert!(matches!(apply.outcome, ActionOutcome::Applied { .. }));
    port.fail_clear_temp.store(true, Ordering::SeqCst);
    exec.reconcile_expired_leases()
        .expect("DEGRADED_TEMP_PROFILE must already be cleared before reconcile");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "DEGRADED_TEMP_PROFILE must not remain wedged after ApplyProfile converges"
    );

    // 3. Recovery via AcquireLease(TempProfile) -> finish_temp_profile_acquire
    degrade_temp_profile(&exec, &store, &clock, &port, 5, "gaming");
    port.fail_clear_temp.store(false, Ordering::SeqCst);
    let acq = exec.execute(make_env(
        6,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
            payload: json!({ "profile_id": "silent" }),
        }),
        None,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    port.fail_clear_temp.store(true, Ordering::SeqCst);
    exec.reconcile_expired_leases()
        .expect("DEGRADED_TEMP_PROFILE must already be cleared before reconcile");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "DEGRADED_TEMP_PROFILE must not remain wedged after finish_temp_profile_acquire converges"
    );
    port.fail_clear_temp.store(false, Ordering::SeqCst);

    // Expire "silent" cleanly before next subcase.
    clock.advance_awake(Duration::from_millis(600));
    clock.advance_boot(Duration::from_millis(600));
    exec.reconcile_expired_leases().expect("clean expiry");
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    // 4. Recovery via needs_temp_profile_reconcile / reconcile_temp_profile_and_fan_io when
    //    base_profile_id is updated without hardware I/O to match active_profile_id.
    degrade_temp_profile(&exec, &store, &clock, &port, 7, "gaming");
    exec.set_base_profile_id("gaming");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded,
        "non-I/O set_base_profile_id must not clear PartialDegraded by itself"
    );
    port.fail_clear_temp.store(false, Ordering::SeqCst);
    exec.reconcile_expired_leases()
        .expect("reconcile clears DEGRADED_TEMP_PROFILE even when active == target");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "DEGRADED_TEMP_PROFILE must be checked in needs_temp_profile_reconcile and cleared on reconcile"
    );

    arbiter.shutdown_workers();
}

#[test]
fn r1_f2_degraded_temp_fan_curves_recovers_via_reconcile_only_and_converged_fan_paths() {
    let (store, clock, arbiter, port, exec) = setup_executor();

    // 1. After fan revert fails and a TempProfile switch clears applied_temp_fan_key to None,
    //    reconcile_temp_fan_curves_only() must still detect DEGRADED_TEMP_FAN_CURVES and force I/O.
    degrade_temp_fan(&exec, &store, &clock, &port, 10);
    let acq_prof = exec.execute(make_env(
        11,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
            payload: json!({ "profile_id": "gaming" }),
        }),
        None,
    ));
    assert!(matches!(acq_prof.outcome, ActionOutcome::Applied { .. }));
    assert!(
        exec.needs_temp_fan_curves_reconcile(),
        "needs_temp_fan_curves_reconcile must stay true while DEGRADED_TEMP_FAN_CURVES is set"
    );

    let calls_before_fail = port.fan_revert_calls.load(Ordering::SeqCst);
    assert!(
        exec.reconcile_temp_fan_curves_only().is_err(),
        "reconcile_temp_fan_curves_only must force RevertFanProfiles while degraded"
    );
    assert!(
        port.fan_revert_calls.load(Ordering::SeqCst) > calls_before_fail,
        "reconcile_temp_fan_curves_only must issue forced fan I/O when DEGRADED_TEMP_FAN_CURVES is set"
    );
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );

    port.fail_fan_revert.store(false, Ordering::SeqCst);
    let calls_before_heal = port.fan_revert_calls.load(Ordering::SeqCst);
    exec.reconcile_temp_fan_curves_only()
        .expect("forced fan reconcile heals DEGRADED_TEMP_FAN_CURVES");
    assert!(
        port.fan_revert_calls.load(Ordering::SeqCst) > calls_before_heal,
        "healing reconcile_temp_fan_curves_only must perform forced RevertFanProfiles I/O"
    );
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "reconcile_temp_fan_curves_only must converge once DEGRADED_TEMP_FAN_CURVES clears"
    );

    // Expire gaming profile cleanly before next subcase.
    clock.advance_awake(Duration::from_millis(600));
    clock.advance_boot(Duration::from_millis(600));
    exec.reconcile_expired_leases().expect("clean expiry");

    // 2. Converged fast path in post_io_reconcile_temp_fan_locked clears DEGRADED_TEMP_FAN_CURVES.
    degrade_temp_fan(&exec, &store, &clock, &port, 12);
    port.fail_fan_revert.store(false, Ordering::SeqCst);
    let acq_fan2 = exec.execute(make_env(
        13,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE }),
        }),
        None,
    ));
    assert!(matches!(acq_fan2.outcome, ActionOutcome::Applied { .. }));
    assert!(
        !exec.needs_temp_fan_curves_reconcile(),
        "post_io_reconcile_temp_fan_locked fast path must clear DEGRADED_TEMP_FAN_CURVES"
    );
    exec.reconcile_temp_fan_curves_only()
        .expect("reconcile_temp_fan_curves_only converges after post_io fast path");
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    // Expire fan lease cleanly before next subcase.
    clock.advance_awake(Duration::from_millis(600));
    clock.advance_boot(Duration::from_millis(600));
    exec.reconcile_temp_fan_curves_only()
        .expect("clean fan expiry");

    // 3. Direct RevertFanProfiles (dispatch_fan_profiles_command) clears DEGRADED_TEMP_FAN_CURVES.
    degrade_temp_fan(&exec, &store, &clock, &port, 14);
    port.fail_fan_revert.store(false, Ordering::SeqCst);
    let direct_revert = exec.execute(make_env(
        15,
        ActionPayload::Core(CoreCommand::RevertFanProfiles),
        None,
    ));
    assert!(matches!(
        direct_revert.outcome,
        ActionOutcome::Applied { .. }
    ));
    assert!(
        !exec.needs_temp_fan_curves_reconcile(),
        "dispatch_fan_profiles_command success must clear DEGRADED_TEMP_FAN_CURVES"
    );
    exec.reconcile_temp_fan_curves_only()
        .expect("reconcile_temp_fan_curves_only converges after direct RevertFanProfiles");
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    arbiter.shutdown_workers();
}

#[test]
fn r1_f3_abort_in_flight_sidecar_persist_failure_marks_durability_unknown() {
    struct SabotageSidecarOnRejectPort {
        sidecar_path: PathBuf,
    }

    impl ActionHardwarePort for SabotageSidecarOnRejectPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            // Replace the sidecar file with a directory so `std::fs::rename(tmp, sidecar_path)`
            // deterministically fails with EISDIR (even under root) during `IdemGuard::drop`.
            let _ = std::fs::remove_file(&self.sidecar_path);
            std::fs::create_dir(&self.sidecar_path)
                .expect("replace sidecar file with directory to force rename failure");
            Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "injected deterministic rejection to trigger IdemGuard::drop abort_in_flight",
            ))
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let sidecar_path = tmp.path().join("idempotency_abort_fail.json");

    let clock = Arc::new(MockDeterministicClock::new(
        [0x44; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let port = Arc::new(SabotageSidecarOnRejectPort {
        sidecar_path: sidecar_path.clone(),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        port as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(sidecar_path.clone())
    .expect("attach idempotency sidecar");

    assert!(!store.load().applied.durability_unknown);

    let resp = exec.execute(make_env(
        100,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 55 }),
        Some("idem-abort-persist-err"),
    ));
    assert!(
        matches!(resp.outcome, ActionOutcome::Rejected(_)),
        "expected deterministic Rejected outcome, got {:?}",
        resp.outcome
    );

    let snap = store.load();
    assert!(
        snap.applied.durability_unknown,
        "sidecar persist failure in abort_in_flight must set durability_unknown = true"
    );
    assert_eq!(
        snap.transition_status,
        TransitionStatus::Unknown,
        "sidecar persist failure in abort_in_flight must latch TransitionStatus::Unknown"
    );
    assert!(
        exec.get_diagnostics_dto().durability_unknown,
        "diagnostics DTO must report durability_unknown = true"
    );

    // Subsequent profile mutations must now be blocked until recovery completes.
    let blocked = exec.execute(make_env(
        101,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        }),
        None,
    ));
    assert!(
        matches!(
            blocked.outcome,
            ActionOutcome::Rejected(ref err) if err.code == ActionErrorCode::HardwareUnavailable
        ),
        "profile mutations must be blocked while durability_unknown is true, got {:?}",
        blocked.outcome
    );

    let _ = std::fs::remove_dir(&sidecar_path);
    arbiter.shutdown_workers();
}
