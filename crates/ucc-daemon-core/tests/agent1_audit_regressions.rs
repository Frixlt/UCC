// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic regression tests for Agent 1 audit fixes:
//! - `UCC-01`: shutdown retains `Fenced` + `Unknown` when any non-EC domain fails to retire
//! - `UCC-30`: `Resuming -> Suspending` lifecycle transition without intermediate `Running`
//! - `UCC-09`: durable pre-dispatch `InFlight` crash recovery + evicted historical key rejection
//! - `UCC-12`: per-resource degradation prevents premature `Converged` (both orders)
//! - `UCC-10`: `P2` anti-starvation bound under continuous `P1` flood while `P0` preempts

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeaseResource, LeaseScope, LeaseSpec,
    LifecycleState, OwnershipState, PrivilegeLevel, SessionIdentity, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{AwakeInstant, BootTimestamp, DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::lifecycle::{ResumePreconditions, ResumeSafetyCheck};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, ArbiterPriority, CapabilityRegistry,
    EventBus, HardwareArbiter, HardwareDomain, HardwareHealth, LeaseManager, LifecycleCoordinator,
    P0SafetyHardwarePort, StateSnapshot, StateStore, ThermalSafetyState, TransitionStatus,
    MAX_IDEMPOTENCY_PER_PRINCIPAL,
};

struct NoopP0Hw;
impl P0SafetyHardwarePort for NoopP0Hw {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        Ok(())
    }
    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        Ok(())
    }
}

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

// ============================================================================
// UCC-01: Shutdown retains Fenced + Unknown on unretired non-EC domain;
//         clean full drain publishes Free + Converged.
// ============================================================================
#[test]
fn ucc_01_shutdown_retains_fenced_and_unknown_until_all_domains_retire() {
    // 1. Negative path: SysfsDevice worker wedged past join budget.
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(120),
    );
    lc.mark_running(false).expect("Starting -> Running");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let arb_bg = Arc::clone(&arbiter);
    let entered_bg = Arc::clone(&entered);
    let release_bg = Arc::clone(&release);
    let th = std::thread::spawn(move || {
        let _ = arb_bg.execute_sync(
            HardwareDomain::Nvml,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_| {
                entered_bg.wait();
                release_bg.wait();
            },
        );
    });
    entered.wait();

    let report = lc.shutdown(Arc::new(NoopP0Hw));
    assert!(
        report.pwup_ok && report.mode_enable_ok && report.fans_auto_ok,
        "P0 EC triad succeeded: {report:?}"
    );
    assert!(
        !report.errors.is_empty(),
        "unretired SysfsDevice domain must be recorded in shutdown report.errors"
    );
    assert_eq!(lc.phase(), LifecycleState::Stopped);
    assert!(
        matches!(arbiter.ownership(), OwnershipState::Fenced(_)),
        "ownership must remain Fenced while SysfsDevice worker is unretired, got {:?}",
        arbiter.ownership()
    );
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Unknown,
        "transition_status must be Unknown when a domain fails to retire"
    );

    // Repeated shutdown is idempotent and preserves the exact incomplete report.
    let repeat = lc.shutdown(Arc::new(NoopP0Hw));
    assert_eq!(repeat, report);

    release.wait();
    th.join().expect("join wedged SysfsDevice thread");

    // 2. Positive path: full drain of all domains publishes OwnershipState::Free.
    let arbiter_ok = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store_ok = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc_ok = LifecycleCoordinator::new(
        Arc::clone(&arbiter_ok),
        Arc::clone(&store_ok),
        Duration::from_millis(120),
    );
    lc_ok.mark_running(false).expect("Starting -> Running");
    lc_ok.mark_reconciled().expect("reconcile to Converged");
    let report_ok = lc_ok.shutdown(Arc::new(NoopP0Hw));
    assert!(
        report_ok.all_ok(),
        "clean drain shutdown must succeed cleanly: {report_ok:?}"
    );
    assert_eq!(lc_ok.phase(), LifecycleState::Stopped);
    assert_eq!(arbiter_ok.ownership(), OwnershipState::Free);
    assert_eq!(
        store_ok.load().transition_status,
        TransitionStatus::Converged
    );
}

// ============================================================================
// UCC-30: Suspend preempts Resuming directly without intermediate Running.
// ============================================================================
#[test]
fn ucc_30_suspend_preempts_resuming_directly_without_intermediate_running() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(100),
    );
    lc.mark_running(false).expect("Starting -> Running");

    let boot_id = [0x30; 16];
    lc.record_suspend_clock(
        AwakeInstant::from_nanos(1_000_000_000),
        BootTimestamp::new(boot_id, 1_000_000_000),
    );
    let rep1 = lc
        .suspend(Arc::new(NoopP0Hw))
        .expect("Running -> Suspended");
    assert!(rep1.all_ok());
    assert_eq!(lc.phase(), LifecycleState::Suspended);
    let epoch_after_s1 = arbiter.ownership_and_epoch().1;

    // Begin resume (now in Resuming, NOT Running).
    lc.begin_resume().expect("Suspended -> Resuming");
    assert_eq!(lc.phase(), LifecycleState::Resuming);

    // Preempt Resuming directly with a new Suspend (no intermediate Running claim!).
    lc.record_suspend_clock(
        AwakeInstant::from_nanos(2_000_000_000),
        BootTimestamp::new(boot_id, 2_000_000_000),
    );
    let rep2 = lc
        .suspend(Arc::new(NoopP0Hw))
        .expect("UCC-30: Resuming -> Suspending -> Suspended must succeed directly");
    assert!(rep2.all_ok());
    assert_eq!(lc.phase(), LifecycleState::Suspended);
    assert_eq!(store.load().observed.lifecycle, LifecycleState::Suspended);
    assert!(
        arbiter.ownership_and_epoch().1 > epoch_after_s1,
        "suspend from Resuming must advance ownership epoch"
    );

    // Second resume now transitions cleanly Suspended -> Resuming -> Running.
    lc.begin_resume().expect("second Suspended -> Resuming");
    lc.mark_running_from_resume(
        false,
        ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            awake_now: AwakeInstant::from_nanos(3_000_000_000),
            boot_now: BootTimestamp::new(boot_id, 3_000_000_000),
        },
    )
    .expect("Resuming -> Running after second resume");
    assert_eq!(lc.phase(), LifecycleState::Running);
    assert!(matches!(arbiter.ownership(), OwnershipState::Claimed(_)));
}

// ============================================================================
// UCC-09: Durable pre-dispatch InFlight recovery + evicted key rejection.
// ============================================================================
#[test]
fn ucc_09_durable_pre_dispatch_in_flight_recovery_and_evicted_key_rejection() {
    struct CountingPort {
        calls: AtomicUsize,
        sidecar_path: std::path::PathBuf,
        captured_in_flight: Mutex<Option<Vec<u8>>>,
    }
    impl ActionHardwarePort for CountingPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            // Capture the sidecar bytes on disk WHILE dispatch is in progress:
            // this simulates a crash snapshot between durable reservation and commit_completed.
            let mut slot = self.captured_in_flight.lock().unwrap();
            if slot.is_none() {
                *slot = std::fs::read(&self.sidecar_path).ok();
            }
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let sidecar = tmp.path().join("ucc09_idem.json");
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x09; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(CountingPort {
        calls: AtomicUsize::new(0),
        sidecar_path: sidecar.clone(),
        captured_in_flight: Mutex::new(None),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar)
    .expect("attach sidecar");

    // 1. Execute k-crash: capture sidecar during dispatch before commit_completed.
    let res = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 45 }),
        Some("k-crash"),
    ));
    assert!(matches!(res.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.calls.load(Ordering::SeqCst), 1);

    let crash_snapshot = port
        .captured_in_flight
        .lock()
        .unwrap()
        .clone()
        .expect("UCC-09: sidecar must already exist on disk during dispatch");
    let crash_sidecar = tmp.path().join("ucc09_crashed.json");
    std::fs::write(&crash_sidecar, &crash_snapshot).expect("write crash snapshot");

    // Restart a fresh ActionExecutor from the crash snapshot: k-crash MUST recover as pinned OutcomeUnknown
    // and replaying k-crash MUST NOT dispatch a second hardware mutation!
    let restart_port = Arc::new(CountingPort {
        calls: AtomicUsize::new(0),
        sidecar_path: crash_sidecar.clone(),
        captured_in_flight: Mutex::new(None),
    });
    let restarted = ActionExecutor::with_hardware_port(
        running_store(),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&restart_port) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&crash_sidecar)
    .expect("recover crashed sidecar");
    assert_eq!(
        restarted.unresolved_idempotency_count(),
        1,
        "in-flight record on disk must recover as pinned unresolved entry"
    );
    let replay_after_crash = restarted.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 45 }),
        Some("k-crash"),
    ));
    assert!(
        matches!(
            replay_after_crash.outcome,
            ActionOutcome::OutcomeUnknown { .. }
        ),
        "replaying crashed in-flight key must return OutcomeUnknown, got {:?}",
        replay_after_crash.outcome
    );
    assert_eq!(
        restart_port.calls.load(Ordering::SeqCst),
        0,
        "replaying crashed in-flight key must NEVER re-dispatch hardware mutation"
    );

    // 2. Evict "k-crash" past MAX_IDEMPOTENCY_PER_PRINCIPAL in `exec`, reload sidecar, and verify
    //    replaying the evicted historical key is rejected with IdempotencyConflict (0 new dispatches).
    for i in 0..=MAX_IDEMPOTENCY_PER_PRINCIPAL {
        let r = exec.execute(make_env(
            100 + i as u64,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            Some(&format!("k-fill-{i}")),
        ));
        assert!(matches!(r.outcome, ActionOutcome::Applied { .. }));
    }
    let calls_before_evicted_replay = port.calls.load(Ordering::SeqCst);
    let evicted_replay = exec.execute(make_env(
        999,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 45 }),
        Some("k-crash"),
    ));
    assert!(
        matches!(
            evicted_replay.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
        ),
        "evicted historical key must be rejected with IdempotencyConflict, got {:?}",
        evicted_replay.outcome
    );
    assert_eq!(
        port.calls.load(Ordering::SeqCst),
        calls_before_evicted_replay,
        "evicted historical key must NEVER trigger a new hardware dispatch"
    );

    // Evicted tombstones also survive restart via sidecar.
    let restart_port2 = Arc::new(CountingPort {
        calls: AtomicUsize::new(0),
        sidecar_path: sidecar.clone(),
        captured_in_flight: Mutex::new(None),
    });
    let restarted2 = ActionExecutor::with_hardware_port(
        running_store(),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&restart_port2) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar)
    .expect("reload sidecar with evicted tombstones");
    let evicted_after_restart = restarted2.execute(make_env(
        1000,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 45 }),
        Some("k-crash"),
    ));
    assert!(
        matches!(
            evicted_after_restart.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
        ),
        "evicted historical key must stay rejected after restart, got {:?}",
        evicted_after_restart.outcome
    );
    assert_eq!(restart_port2.calls.load(Ordering::SeqCst), 0);

    arbiter.shutdown_workers();
}

// ============================================================================
// UCC-12: Per-resource degradation prevents premature Converged in both orders.
// ============================================================================
#[test]
fn ucc_12_per_resource_degradation_prevents_premature_converged_both_orders() {
    const VALID_FAN_CURVE: &str = r#"{"name":"c1","tableCPU":[{"temp":40,"speed":30},{"temp":80,"speed":90}],"tableGPU":[{"temp":40,"speed":30},{"temp":80,"speed":90}]}"#;

    struct DualResourcePort {
        fail_fan_revert: AtomicBool,
        fail_profile_apply: AtomicBool,
    }
    impl ActionHardwarePort for DualResourcePort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            if self.fail_profile_apply.load(Ordering::SeqCst) {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "simulated profile apply failure",
                ));
            }
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            if self.fail_profile_apply.load(Ordering::SeqCst) {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "simulated base profile restore failure",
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
        ) -> Result<serde_json::Value, ActionError> {
            match cmd {
                CoreCommand::RevertFanProfiles if self.fail_fan_revert.load(Ordering::SeqCst) => {
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "simulated fan revert failure",
                    ))
                }
                CoreCommand::SetActiveProfile { .. }
                    if self.fail_profile_apply.load(Ordering::SeqCst) =>
                {
                    Err(ActionError::retryable(
                        ActionErrorCode::HardwareUnavailable,
                        "simulated profile apply failure",
                    ))
                }
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    let clock = Arc::new(MockDeterministicClock::new(
        [0x12; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let port = Arc::new(DualResourcePort {
        fail_fan_revert: AtomicBool::new(false),
        fail_profile_apply: AtomicBool::new(false),
    });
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

    // Order 1: TempFanCurves revert fails -> PartialDegraded; TempProfile succeeds -> stays PartialDegraded;
    //          then TempFanCurves reconciles -> transitions to Converged.
    let acq_fan = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(100),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE }),
        }),
        None,
    ));
    assert!(matches!(acq_fan.outcome, ActionOutcome::Applied { .. }));

    // Expire fan lease and fail revert.
    port.fail_fan_revert.store(true, Ordering::SeqCst);
    clock.advance_awake(Duration::from_millis(200));
    clock.advance_boot(Duration::from_millis(200));
    let _ = exec.reconcile_temp_fan_curves_only();
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );

    // TempProfile acquire & reconcile succeeds, but TempFanCurves is still degraded -> MUST remain PartialDegraded!
    let acq_prof = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(100),
            payload: json!({ "profile_id": "gaming" }),
        }),
        None,
    ));
    assert!(
        matches!(acq_prof.outcome, ActionOutcome::Applied { .. }),
        "acq_prof={:?}",
        acq_prof.outcome
    );
    let _ = exec.reconcile_expired_leases();
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded,
        "UCC-12 Order 1: TempProfile success must NOT clear PartialDegraded while TempFanCurves is degraded"
    );

    // Now TempFanCurves revert succeeds via reconcile_expired_leases -> aggregate transitions to Converged!
    port.fail_fan_revert.store(false, Ordering::SeqCst);
    exec.reconcile_expired_leases()
        .expect("full lease reconcile succeeds");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "UCC-12 Order 1: Converged must return once BOTH resources are reconciled"
    );

    // Order 2 (reverse): TempProfile revert fails -> PartialDegraded; TempFanCurves succeeds -> stays PartialDegraded;
    //                    then TempProfile reconciles -> transitions to Converged.
    port.fail_profile_apply.store(true, Ordering::SeqCst);
    clock.advance_awake(Duration::from_millis(200));
    clock.advance_boot(Duration::from_millis(200));
    let _ = exec.reconcile_expired_leases();
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );

    let acq_fan2 = exec.execute(make_env(
        3,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE }),
        }),
        None,
    ));
    assert!(matches!(acq_fan2.outcome, ActionOutcome::Applied { .. }));
    exec.reconcile_temp_fan_curves_only()
        .expect("UCC-12 Order 2: fan curves reconcile succeeds");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded,
        "UCC-12 Order 2: TempFanCurves success must NOT clear PartialDegraded while TempProfile is degraded"
    );

    port.fail_profile_apply.store(false, Ordering::SeqCst);
    exec.reconcile_expired_leases()
        .expect("profile reconcile succeeds");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Converged,
        "UCC-12 Order 2: Converged must return once BOTH resources are reconciled"
    );

    arbiter.shutdown_workers();
}

// ============================================================================
// UCC-10: P2 anti-starvation under continuous P1 flood while P0 preempts.
// ============================================================================
#[test]
fn ucc_10_p2_does_not_starve_under_continuous_p1_flood_while_p0_preempts() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    let gate_entered = Arc::new(Barrier::new(2));
    let gate_release = Arc::new(Barrier::new(2));
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    // Hold EC worker briefly so we can enqueue a deterministic batch of P1s + 1 P2 + 1 P0.
    let arb_hold = Arc::clone(&arbiter);
    let ge = Arc::clone(&gate_entered);
    let gr = Arc::clone(&gate_release);
    let holder = std::thread::spawn(move || {
        arb_hold
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    ge.wait();
                    gr.wait();
                },
            )
            .expect("holder");
    });
    gate_entered.wait();

    // Enqueue 8 P1 tasks and 1 P2 task while EC worker is busy.
    let mut handles = Vec::new();
    for _ in 0..8 {
        let arb = Arc::clone(&arbiter);
        let ord = Arc::clone(&order);
        handles.push(std::thread::spawn(move || {
            arb.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P1ProfileTx,
                None,
                Duration::from_secs(2),
                move |_| {
                    ord.lock().unwrap().push("P1");
                },
            )
            .expect("P1");
        }));
    }
    let arb_p2 = Arc::clone(&arbiter);
    let ord_p2 = Arc::clone(&order);
    handles.push(std::thread::spawn(move || {
        arb_p2
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    ord_p2.lock().unwrap().push("P2");
                },
            )
            .expect("P2");
    }));

    // Wait deterministically until all 8 P1s and the P2 are queued before enqueuing P0.
    let poll_start = std::time::Instant::now();
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx) < 8
        || arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P2Interactive) < 1
    {
        assert!(
            poll_start.elapsed() < Duration::from_secs(5),
            "timed out waiting for 8 P1 and 1 P2 tasks to enqueue"
        );
        std::thread::yield_now();
    }

    // Also enqueue a P0 task: P0 must strictly preempt both P1 and P2.
    let arb_p0 = Arc::clone(&arbiter);
    let ord_p0 = Arc::clone(&order);
    handles.push(std::thread::spawn(move || {
        arb_p0
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P0Safety,
                None,
                Duration::from_secs(2),
                move |_| {
                    ord_p0.lock().unwrap().push("P0");
                },
            )
            .expect("P0");
    }));
    let p0_poll_start = std::time::Instant::now();
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 1 {
        assert!(
            p0_poll_start.elapsed() < Duration::from_secs(5),
            "timed out waiting for P0 task to enqueue"
        );
        std::thread::yield_now();
    }

    gate_release.wait();
    holder.join().expect("holder join");
    for h in handles {
        h.join().expect("task join");
    }

    let seq = order.lock().unwrap().clone();
    assert_eq!(seq.len(), 10, "all 10 tasks must complete: {seq:?}");
    assert_eq!(
        seq[0], "P0",
        "P0Safety must strictly preempt P1 and P2: {seq:?}"
    );
    let p2_idx = seq
        .iter()
        .position(|&tag| tag == "P2")
        .expect("P2 must execute");
    // After P0 at index 0, at most P1_BEFORE_P2_BUDGET (4) P1 tasks may run before P2.
    let p1s_before_p2 = seq[..p2_idx].iter().filter(|&&t| t == "P1").count();
    assert!(
        p1s_before_p2 <= 4,
        "UCC-10: P2 starved behind {p1s_before_p2} P1 tasks (budget = 4); seq={seq:?}"
    );

    arbiter.shutdown_workers();
}

// ============================================================================
// R2-F3: Sidecar commit_completed persistence failure notifies stream with
//        the post-transition published_revision (not stale Applied generation).
// ============================================================================
#[test]
fn r2_f3_idempotency_persist_failure_notifies_stream_with_unknown_revision() {
    struct BreakSidecarOnDispatchPort {
        sidecar_dir: std::path::PathBuf,
    }
    impl ActionHardwarePort for BreakSidecarOnDispatchPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            // Remove the sidecar parent directory while dispatch is in flight so
            // commit_completed() fails atomic sidecar rename after reserve_in_flight succeeded.
            let _ = std::fs::remove_dir_all(&self.sidecar_dir);
            std::fs::write(&self.sidecar_dir, b"blocker-file")
                .expect("replace sidecar dir with file");
            Ok(())
        }
    }

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let sidecar_dir = tmp_dir.path().join("sidecar");
    std::fs::create_dir_all(&sidecar_dir).expect("create sidecar dir");
    let sidecar_path = sidecar_dir.join("idempotency.json");

    let clock = Arc::new(MockDeterministicClock::new(
        [0xF3; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let event_bus = Arc::new(EventBus::new());
    let stream_rx = event_bus.subscribe_stream();
    let port = Arc::new(BreakSidecarOnDispatchPort {
        sidecar_dir: sidecar_dir.clone(),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::clone(&event_bus),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        port as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar_path)
    .expect("attach idempotency sidecar");

    let initial_rev = store.load().published_revision;
    let res = exec.execute(make_env(
        101,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 55 }),
        Some("idem-r2-f3-persist-fail"),
    ));
    match res.outcome {
        ActionOutcome::OutcomeUnknown { correlation_id } => assert_eq!(correlation_id, 101),
        other => panic!("expected OutcomeUnknown outcome, got {other:?}"),
    }
    let snap = store.load();
    assert!(
        snap.applied.durability_unknown,
        "sidecar commit_completed failure must set durability_unknown"
    );
    assert_eq!(snap.transition_status, TransitionStatus::Unknown);
    assert!(
        snap.published_revision > initial_rev,
        "commit_transition must advance published_revision past initial revision {initial_rev}, got {}",
        snap.published_revision
    );
    assert_eq!(
        *stream_rx.borrow(),
        snap.published_revision,
        "EventBus stream must be notified with post-transition published_revision"
    );

    arbiter.shutdown_workers();
    drop(tmp_dir);
}

// ============================================================================
// R4-F2 & R4-F3: set_hardware_diagnostics and unchanged-active set_base_profile_id
// must notify EventBus stream with the new published_revision.
// ============================================================================
#[test]
fn r4_f2_f3_hardware_diagnostics_and_unchanged_base_profile_notify_event_stream() {
    let clock = Arc::new(MockDeterministicClock::new(
        [0x42; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let bus = Arc::new(EventBus::new());
    let exec = ActionExecutor::new(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::clone(&bus),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
    );

    let sub = bus.subscribe_stream();
    let rev0 = store.load().published_revision;
    assert_eq!(*sub.borrow(), 0);

    // R4-F2: set_hardware_diagnostics advances published_revision and must wake stream subscribers.
    exec.set_hardware_diagnostics(
        ucc_contracts::OwnershipState::Claimed(1),
        [(
            ucc_daemon_core::HardwareDomain::Ec,
            ucc_daemon_core::HardwareHealth::Healthy,
        )],
    );
    let rev1 = store.load().published_revision;
    assert!(
        rev1 > rev0,
        "set_hardware_diagnostics must advance revision"
    );
    assert_eq!(
        *sub.borrow(),
        rev1,
        "EventBus stream must be notified with rev1 after set_hardware_diagnostics"
    );

    // R4-F3: set_base_profile_id when active_profile_id does not change (e.g. same id)
    // still advances published_revision and must wake stream subscribers.
    let current_base = store.load().desired.base_profile_id.clone();
    exec.set_base_profile_id(current_base);
    let rev2 = store.load().published_revision;
    assert!(rev2 > rev1, "set_base_profile_id must advance revision");
    assert_eq!(
        *sub.borrow(),
        rev2,
        "EventBus stream must be notified with rev2 after unchanged-active set_base_profile_id"
    );

    arbiter.shutdown_workers();
}

// ============================================================================
// RC-006: ApplyFanProfiles / RevertFanProfiles commit StateStore transition
//         (advancing published_revision, cooling_gen, committed_gen & stream)
// ============================================================================
#[test]
fn rc006_apply_and_revert_fan_profiles_commit_revision_and_enforce_cas() {
    struct OkFanProfilesPort;
    impl ActionHardwarePort for OkFanProfilesPort {
        fn execute_domain_command(
            &self,
            _cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            Ok(serde_json::json!({"applied": true}))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let event_bus = Arc::new(EventBus::new());
    let sub = event_bus.subscribe_stream();
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::clone(&event_bus),
        Arc::new(MockDeterministicClock::new([0x66; 16], 1_000, 1_000, 0)),
        false,
        Arc::new(OkFanProfilesPort),
    );

    let rev0 = store.load().published_revision;
    let cool0 = store.load().desired.revisions.cooling_gen;
    let mut env1 = make_env(
        601,
        ActionPayload::Core(CoreCommand::ApplyFanProfiles {
            fan_profiles_json: "{}".to_string(),
        }),
        None,
    );
    env1.request.expected_revision = Some(rev0);
    let resp1 = exec.execute(env1);
    let rev1 = match resp1.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(
        rev1 > rev0,
        "ApplyFanProfiles must advance published_revision"
    );
    assert_eq!(store.load().desired.revisions.cooling_gen, cool0 + 1);
    assert_eq!(
        *sub.borrow(),
        rev1,
        "EventBus stream must be notified with rev1"
    );

    // Reusing stale rev0 on RevertFanProfiles must now fail with StaleRevision.
    let mut env_stale = make_env(
        602,
        ActionPayload::Core(CoreCommand::RevertFanProfiles),
        None,
    );
    env_stale.request.expected_revision = Some(rev0);
    let stale = exec.execute(env_stale);
    assert!(
        matches!(
            stale.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
        ),
        "stale CAS after ApplyFanProfiles must fail with StaleRevision, got {:?}",
        stale.outcome
    );

    // Current rev1 succeeds on RevertFanProfiles and advances revision again.
    let mut env2 = make_env(
        603,
        ActionPayload::Core(CoreCommand::RevertFanProfiles),
        None,
    );
    env2.request.expected_revision = Some(rev1);
    let resp2 = exec.execute(env2);
    let rev2 = match resp2.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(
        rev2 > rev1,
        "RevertFanProfiles must advance published_revision"
    );
    assert_eq!(store.load().desired.revisions.cooling_gen, cool0 + 2);
    assert_eq!(*sub.borrow(), rev2);

    arbiter.shutdown_workers();
}

// ============================================================================
// RC-007: Pending CAS blocks new non-CAS admission so CAS cannot be starved
// ============================================================================
#[test]
fn rc007_pending_cas_blocks_new_non_cas_admission() {
    use Barrier;

    struct BlockingBrightnessPort {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        first_blocked: std::sync::atomic::AtomicBool,
    }
    impl ActionHardwarePort for BlockingBrightnessPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            if !self
                .first_blocked
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                self.entered.wait();
                self.release.wait();
            }
            Ok(())
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let port = Arc::new(BlockingBrightnessPort {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        first_blocked: std::sync::atomic::AtomicBool::new(false),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::new(MockDeterministicClock::new([0x67; 16], 1_000, 1_000, 0)),
        false,
        port,
    ));

    let rev0 = store.load().published_revision;
    let e1 = Arc::clone(&exec);
    let t1 = std::thread::spawn(move || {
        e1.execute(make_env(
            701,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 30 }),
            None,
        ))
    });
    entered.wait();

    // Enqueue a CAS waiter while t1 is active.
    let e_cas = Arc::clone(&exec);
    let t_cas = std::thread::spawn(move || {
        let mut env = make_env(
            702,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 40 }),
            None,
        );
        env.request.expected_revision = Some(rev0);
        e_cas.execute(env)
    });
    let wait_cas = std::time::Instant::now();
    while exec.dispatch_waiter_count() < 1 {
        assert!(wait_cas.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }

    // A newly arriving non-CAS must now queue on dispatch_cv instead of bypassing pending CAS.
    let e_non_cas = Arc::clone(&exec);
    let t_non_cas = std::thread::spawn(move || {
        e_non_cas.execute(make_env(
            703,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            None,
        ))
    });
    let wait_non_cas = std::time::Instant::now();
    while exec.dispatch_waiter_count() < 2 {
        assert!(
            wait_non_cas.elapsed() < Duration::from_secs(5),
            "new non-CAS must wait behind pending CAS instead of starving it"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        exec.active_non_cas_count(),
        1,
        "new non-CAS must not enter while CAS is pending"
    );

    release.wait();
    let r1 = t1.join().unwrap();
    assert!(matches!(r1.outcome, ActionOutcome::Applied { .. }));
    let r_cas = t_cas.join().unwrap();
    assert!(
        matches!(
            r_cas.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
        ),
        "CAS waiter must see StaleRevision after t1 advanced revision, got {:?}",
        r_cas.outcome
    );
    let r_non_cas = t_non_cas.join().unwrap();
    assert!(matches!(r_non_cas.outcome, ActionOutcome::Applied { .. }));

    arbiter.shutdown_workers();
}

// ============================================================================
// RC-011 / RC-016: ApplyProfile & pass-through CoreCommands unconditionally
// commit StateStore revision (even across concurrent StateStore updates), and
// mismatched CAS (both stale < current and future > current) fails fast
// without waiting on in-flight non-CAS commands.
// ============================================================================
#[test]
fn rc011_apply_profile_and_passthrough_commit_revision_and_fast_fail_stale_cas() {
    struct BarrierAndConcurrentCommitPort {
        store: Arc<StateStore>,
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        gate_next_charge: Arc<AtomicBool>,
        bump_concurrent_rev: Arc<AtomicBool>,
    }
    impl ActionHardwarePort for BarrierAndConcurrentCommitPort {
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            if matches!(cmd, CoreCommand::SetChargeThresholds { .. }) {
                if self.bump_concurrent_rev.swap(false, Ordering::AcqRel) {
                    // Simulate a concurrent StateStore commit (e.g., P4 telemetry or diagnostics)
                    // while pass-through hardware I/O is in flight.
                    self.store.commit_transition(|st| {
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                    });
                }
                if self.gate_next_charge.swap(false, Ordering::AcqRel) {
                    self.entered.wait();
                    self.release.wait();
                }
            }
            Ok(serde_json::json!({"ok": true}))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let gate_next_charge = Arc::new(AtomicBool::new(false));
    let bump_concurrent_rev = Arc::new(AtomicBool::new(true));
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::new(MockDeterministicClock::new([0x68; 16], 1_000, 1_000, 0)),
        false,
        Arc::new(BarrierAndConcurrentCommitPort {
            store: Arc::clone(&store),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            gate_next_charge: Arc::clone(&gate_next_charge),
            bump_concurrent_rev: Arc::clone(&bump_concurrent_rev),
        }),
    ));

    let rev0 = store.load().published_revision;
    let resp_apply = exec.execute(make_env(
        801,
        ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: r#"{"name":"Quiet"}"#.into(),
        }),
        None,
    ));
    let rev1 = match resp_apply.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied for ApplyProfile, got {other:?}"),
    };
    assert!(rev1 > rev0, "ApplyProfile must advance published_revision");

    // Pass-through command must still commit charging_gen and advance published_revision
    // even when a concurrent StateStore commit happened during hardware I/O.
    let resp_pass = exec.execute(make_env(
        802,
        ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        }),
        None,
    ));
    let rev2 = match resp_pass.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied for SetChargeThresholds, got {other:?}"),
    };
    assert!(
        rev2 > rev1 + 1,
        "pass-through CoreCommand must commit its own transition even after concurrent commit (rev1={rev1}, rev2={rev2})"
    );
    assert_eq!(store.load().desired.revisions.charging_gen, 1);

    // Hold a non-CAS command in flight at the barrier and verify BOTH stale (< current)
    // and future (> current) CAS requests fast-fail with StaleRevision BEFORE barrier release.
    gate_next_charge.store(true, Ordering::Release);
    let exec_bg = Arc::clone(&exec);
    let in_flight_handle = std::thread::spawn(move || {
        exec_bg.execute(make_env(
            803,
            ActionPayload::Core(CoreCommand::SetChargeThresholds {
                start_percent: 45,
                end_percent: 85,
            }),
            None,
        ))
    });
    entered.wait();

    let mut env_stale = make_env(
        804,
        ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent: 50,
            end_percent: 90,
        }),
        None,
    );
    env_stale.request.expected_revision = Some(rev0);
    let stale = exec.execute(env_stale);
    assert!(matches!(
        stale.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
    ));

    let mut env_future = make_env(
        805,
        ActionPayload::Core(CoreCommand::SetChargeThresholds {
            start_percent: 55,
            end_percent: 95,
        }),
        None,
    );
    env_future.request.expected_revision = Some(rev2 + 1);
    let future = exec.execute(env_future);
    assert!(matches!(
        future.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
    ));

    release.wait();
    let bg_resp = in_flight_handle.join().expect("join in-flight non-CAS");
    assert!(matches!(bg_resp.outcome, ActionOutcome::Applied { .. }));

    arbiter.shutdown_workers();
}
