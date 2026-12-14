// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Wave C Round 1 P0/P1/P2 audit findings across `ucc-daemon-core`.

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload, AuthContext,
    CallerPrincipal, CasOutcome, CoreCommand, JournalEntry, LeasePriority, LeaseRequest,
    LeaseResource, LeaseScope, LifecycleState, OpId, OwnershipState, PrivilegeLevel, ResourceKey,
    ResourceValue, SessionIdentity, TrustZone, TxOutcome, WriteState, CONTRACT_VERSION,
};
use ucc_core::clock::MockDeterministicClock;
use ucc_daemon_core::arbiter::{ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain};
use ucc_daemon_core::controllers::{
    CapabilityRegistry, CoolingController, TelemetrySampleInput, TelemetryStore,
};
use ucc_daemon_core::executor::{
    ActionExecutor, ActionHardwarePort, EventBus, SafetyLatchSnapshot,
};
use ucc_daemon_core::journal::TxJournal;
use ucc_daemon_core::lease::{LeaseError, LeaseManager, LeaseQuotas};
use ucc_daemon_core::lifecycle::{LifecycleCoordinator, P0SafetyHardwarePort};
use ucc_daemon_core::state::{StateStore, TelemetryPatchOutcome, ThermalSafetyState};
use ucc_daemon_core::tx::{
    PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxRequest, TxStep,
};

struct CountingP0Hw {
    calls: AtomicUsize,
    panic_pwup: bool,
    enter_tx: Option<std::sync::mpsc::Sender<()>>,
    release_barrier: Option<Arc<Barrier>>,
}

impl P0SafetyHardwarePort for CountingP0Hw {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        if let Some(ref tx) = self.enter_tx {
            let _ = tx.send(());
        }
        if let Some(ref b) = self.release_barrier {
            b.wait();
        }
        self.calls.fetch_add(1, Ordering::AcqRel);
        if self.panic_pwup {
            panic!("simulated pwup panic");
        }
        Ok(())
    }

    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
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
fn lease_security_safety_renew_spoofed_internal_and_power_inhibit_multi() {
    let lm = LeaseManager::new(LeaseQuotas::default());

    // Spoofed internal:* with uid=None or transport_id=Some must NOT get Safety priority.
    let spoofed = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: CallerPrincipal {
                    quota_key: "internal:evil".to_string(),
                    uid: None,
                    pid: None,
                    transport_id: Some(":1.42".to_string()),
                },
                session: None,
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            100,
        )
        .expect("acquire");
    assert_eq!(spoofed.priority, LeasePriority::User);

    // Real Zone1Core Safety lease cannot be renewed by non-core uid:0.
    let safety = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: CallerPrincipal::internal("thermal"),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            100,
        )
        .expect("safety");
    assert_eq!(safety.priority, LeasePriority::Safety);

    let root_user = AuthContext {
        principal: CallerPrincipal::unix_uid(0, Some(":1.0".to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };
    assert!(matches!(
        lm.renew(safety.lease_id, &root_user, 1, 200),
        Err(LeaseError::NotOwner { .. })
    ));

    // PowerInhibit does NOT upsert-overwrite distinct leases from the same principal.
    let p = CallerPrincipal::unix_uid(1000, Some(":1.10".to_string()));
    let s = SessionIdentity::new(":1.10", 1, "uid:1000");
    let a = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: p.clone(),
                session: Some(s.clone()),
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"rank": 1}),
            },
            300,
        )
        .expect("inhibit a");
    let b = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: p,
                session: Some(s),
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"rank": 2}),
            },
            300,
        )
        .expect("inhibit b");
    assert_ne!(a.lease_id, b.lease_id);
    assert_eq!(lm.effective_power_inhibit_rank(300), Some(2));
}

#[test]
fn lifecycle_shutdown_from_starting_skips_ec_and_panic_in_pwup_runs_rest() {
    // 1. Shutdown from Starting (Free) does not touch EC.
    let arb1 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let ss1 = Arc::new(StateStore::default());
    let lc1 = LifecycleCoordinator::new(arb1, ss1, Duration::from_millis(100));
    let hw1 = Arc::new(CountingP0Hw {
        calls: AtomicUsize::new(0),
        panic_pwup: false,
        enter_tx: None,
        release_barrier: None,
    });
    let rep1 = lc1.shutdown(Arc::clone(&hw1));
    assert!(rep1.all_ok());
    assert_eq!(hw1.calls.load(Ordering::Acquire), 0);

    // 2. Panic inside set_pwup still runs set_mode_enable and set_fans_auto.
    let arb2 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let ss2 = Arc::new(StateStore::default());
    let lc2 = LifecycleCoordinator::new(arb2, ss2, Duration::from_millis(100));
    lc2.mark_running(false).expect("running");
    let hw2 = Arc::new(CountingP0Hw {
        calls: AtomicUsize::new(0),
        panic_pwup: true,
        enter_tx: None,
        release_barrier: None,
    });
    let rep2 = lc2.shutdown(Arc::clone(&hw2));
    assert!(!rep2.pwup_ok);
    assert!(rep2.mode_enable_ok);
    assert!(rep2.fans_auto_ok);
    assert_eq!(hw2.calls.load(Ordering::Acquire), 3);

    // 3. Concurrent suspend() + shutdown() executes P0 triad once (3 calls, not 6).
    let arb3 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let ss3 = Arc::new(StateStore::default());
    let lc3 = Arc::new(LifecycleCoordinator::new(
        Arc::clone(&arb3),
        ss3,
        Duration::from_millis(250),
    ));
    lc3.mark_running(false).expect("running");
    // Warm up the Ec worker before entering the 250 ms P0 window so cold-worker
    // scheduling cannot time out set_pwup in TASK_PENDING under 2 vCPU / CI load.
    arb3.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_secs(2),
        |_| Ok::<_, ()>(()),
    )
    .expect("warmup Ec")
    .expect("warmup ok");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let release = Arc::new(Barrier::new(2));
    let (start_shut_tx, start_shut_rx) = std::sync::mpsc::channel::<()>();
    let hw3 = Arc::new(CountingP0Hw {
        calls: AtomicUsize::new(0),
        panic_pwup: false,
        enter_tx: Some(entered_tx),
        release_barrier: Some(Arc::clone(&release)),
    });
    // Pre-spawn t_shut before suspend() enters the 250 ms P0 window so OS thread
    // creation latency cannot trigger a spurious P0 timeout under 2 vCPU load.
    let lc3_s = Arc::clone(&lc3);
    let hw3_s = Arc::clone(&hw3);
    let t_shut = std::thread::spawn(move || {
        if start_shut_rx.recv().is_err() {
            return None;
        }
        Some(lc3_s.shutdown(hw3_s))
    });
    let lc3_t = Arc::clone(&lc3);
    let hw3_t = Arc::clone(&hw3);
    let t_susp = std::thread::spawn(move || lc3_t.suspend(hw3_t));
    // Guarantee suspend() is mid-triad inside set_pwup before shutdown() enters!
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("suspend entered set_pwup");
    let mut release_guard = BarrierGuard::new(Arc::clone(&release));
    start_shut_tx.send(()).expect("signal t_shut");
    // Wait until shutdown() transitions phase to ShuttingDown (bounded 2s), then release suspend's triad.
    let shut_deadline = Instant::now() + Duration::from_secs(2);
    while !matches!(
        lc3.phase(),
        LifecycleState::ShuttingDown | LifecycleState::Stopped
    ) {
        assert!(
            Instant::now() < shut_deadline,
            "shutdown() failed to enter ShuttingDown/Stopped within 2s"
        );
        std::thread::yield_now();
    }
    release_guard.release();
    let susp_rep = t_susp.join().expect("suspend join").expect("suspend ok");
    let shut_rep = t_shut.join().expect("shutdown join").expect("shutdown ran");
    assert!(susp_rep.all_ok());
    assert!(shut_rep.all_ok());
    assert_eq!(hw3.calls.load(Ordering::Acquire), 3);
    assert_eq!(lc3.phase(), LifecycleState::Stopped);
}

#[test]
fn arbiter_shutdown_shared_200ms_budget_with_multiple_wedged_workers() {
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arb.claim_ownership().expect("claim");
    // F-06: Ec, HidLighting, and SysfsDevice share PhysicalBus::EcAcpi and serialize
    // mutually; wedge all 4 mutually-independent physical buses concurrently.
    let independent_domains = [
        HardwareDomain::Ec,
        HardwareDomain::SysfsCpu,
        HardwareDomain::Nvml,
        HardwareDomain::BleCooler,
    ];
    let count = independent_domains.len();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    struct CondvarReleaseGuard(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl CondvarReleaseGuard {
        fn release(&self) {
            let (lock, cvar) = &*self.0;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cvar.notify_all();
        }
    }
    impl Drop for CondvarReleaseGuard {
        fn drop(&mut self) {
            self.release();
        }
    }
    let release_guard = CondvarReleaseGuard(Arc::clone(&release));
    let mut handles = Vec::new();
    for dom in independent_domains {
        let a = Arc::clone(&arb);
        let e_tx = entered_tx.clone();
        let r = Arc::clone(&release);
        handles.push(std::thread::spawn(move || {
            let _ = a.execute_sync(
                dom,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    let _ = e_tx.send(());
                    let (lock, cvar) = &*r;
                    let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*released {
                        released = cvar.wait(released).unwrap_or_else(|e| e.into_inner());
                    }
                },
            );
        }));
    }
    drop(entered_tx);
    for idx in 0..count {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("timed out waiting for wedged domain worker {idx}/{count}"));
    }
    let t0 = Instant::now();
    arb.shutdown_workers();
    // Shared 200ms budget across all 4 independent physical buses (sequential would be 4 * 200ms = 800ms).
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(700),
        "shutdown took {elapsed:?}, expected shared 200ms budget across 4 independent buses (< 700ms)"
    );
    release_guard.release();
    for h in handles {
        h.join().expect("join wedged caller");
    }
}

#[test]
fn journal_eof_without_newline_truncated_and_tx_engine_fail_closed() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let dir = tmp.path();

    // 1. EOF valid JSON without trailing \n must be truncated so next append doesn't corrupt line.
    let jpath = dir.join("no_nl.jsonl");
    let j = TxJournal::new(&jpath);
    let e1 = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey::new("ec.tdp"),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(25),
        target_value: ResourceValue::U64(45),
        state: WriteState::ConfirmedApplied,
    };
    j.append_durable(1, &e1).expect("append 1");
    let raw = std::fs::read_to_string(&jpath).expect("read");
    std::fs::write(&jpath, raw.trim_end_matches('\n')).expect("strip nl");
    let rep = j.replay_and_recover().expect("recover");
    assert!(rep.truncated_torn_tail);
    j.append_durable(2, &e1).expect("append 2");
    let rep2 = j.replay_and_recover().expect("recover 2");
    assert!(!rep2.truncated_torn_tail);
    assert_eq!(rep2.max_tx_id, 2);

    // 2. ProfileTxEngine::new fails closed on future schema_version.
    let bad_path = dir.join("future.jsonl");
    std::fs::write(&bad_path, "{\"schema_version\":999,\"tx_id\":1}\n").expect("write");
    let ss = Arc::new(StateStore::default());
    let engine = ProfileTxEngine::new(Arc::clone(&ss), Arc::new(TxJournal::new(&bad_path)));
    let res = engine.execute(
        TxRequest {
            target_profile_id: "p1".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: Vec::new(),
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(res.outcome, TxOutcome::Unknown);
    assert!(res.mode_reapply_pending);

    // 3. StepError::Timeout in verify_readback returns Unknown without auto-compensation.
    struct TimeoutReadbackStep {
        compensated: Arc<AtomicUsize>,
    }
    impl TxStep for TimeoutReadbackStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("ec.test")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(1))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(2),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Err(StepError::Timeout("readback timed out".to_string()))
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            self.compensated.fetch_add(1, Ordering::AcqRel);
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }
    let ok_path = dir.join("ok.jsonl");
    let ss_ok = Arc::new(StateStore::default());
    let eng_ok = ProfileTxEngine::new(Arc::clone(&ss_ok), Arc::new(TxJournal::new(&ok_path)));
    let comp_cnt = Arc::new(AtomicUsize::new(0));
    let rep_rb = eng_ok.execute(
        TxRequest {
            target_profile_id: "p2".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(TimeoutReadbackStep {
                compensated: Arc::clone(&comp_cnt),
            })],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_rb.outcome, TxOutcome::Unknown);
    assert_eq!(comp_cnt.load(Ordering::Acquire), 0);

    // 4. Empty steps + NotApplied returns RolledBack (not Committed).
    let rep_empty = eng_ok.execute(
        TxRequest {
            target_profile_id: "p3".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 300,
            read_only_preview: false,
            software_only: false,
            steps: Vec::new(),
        },
        || PersistOutcome::NotApplied {
            reason: "disk".to_string(),
        },
    );
    assert_eq!(rep_empty.outcome, TxOutcome::RolledBack);
}

#[test]
fn telemetry_arm_watchdog_after_resume_stale_p4_and_executor_redaction_and_gates() {
    let ss = Arc::new(StateStore::default());
    let ts = TelemetryStore::new(Arc::clone(&ss));

    // Publish valid sample at t=1s, then simulate resume arm_watchdog at t=10s -> at t=12s NOT expired!
    let _ = ts.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 1_000_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(50.0),
        ..TelemetrySampleInput::default()
    });
    ts.arm_watchdog(10_000_000_000);
    assert_eq!(
        ts.evaluate_sensor_watchdog(12_000_000_000),
        ThermalSafetyState::Normal
    );
    // At t=14s (> 3s after arm at 10s), watchdog trips.
    assert_eq!(
        ts.evaluate_sensor_watchdog(14_000_000_000),
        ThermalSafetyState::SensorInvalid
    );
    // Out-of-order stale sample (t=500ms < last_tick_attempt=1s) is discarded and cannot clear SensorInvalid.
    let stale_out = ts.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 500_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(45.0),
        ..TelemetrySampleInput::default()
    });
    assert_eq!(stale_out, TelemetryPatchOutcome::DiscardedCancelled);
    assert_eq!(
        ss.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // EventBus::publish_safety works with 0 subscribers and enforces monotonic arbiter_epoch.
    let eb = Arc::new(EventBus::new());
    eb.publish_safety(SafetyLatchSnapshot {
        thermal_safety: ThermalSafetyState::Emergency,
        lifecycle: LifecycleState::Running,
        arbiter_epoch: 5,
    });
    eb.publish_safety(SafetyLatchSnapshot {
        thermal_safety: ThermalSafetyState::Normal,
        lifecycle: LifecycleState::Running,
        arbiter_epoch: 3, // stale epoch ignored
    });
    let rx = eb.subscribe_safety();
    assert_eq!(rx.borrow().arbiter_epoch, 5);
    assert_eq!(rx.borrow().thermal_safety, ThermalSafetyState::Emergency);

    // Executor: redaction + Step 5 Fenced gate + ClearTempProfile expected_revision.
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let lm = Arc::new(LeaseManager::default());
    let caps = Arc::new(CapabilityRegistry::default());
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        1_000,
        1_000,
        1_700_000_000_000_000_000,
    ));

    struct TestOkHardwarePort;
    impl ActionHardwarePort for TestOkHardwarePort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ucc_contracts::ActionError> {
            Ok(())
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ucc_contracts::ActionError> {
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ucc_contracts::ActionError> {
            Ok(())
        }
    }
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&ss),
        Arc::clone(&lm),
        Arc::clone(&arb),
        caps,
        eb,
        clock,
        false,
        Arc::new(TestOkHardwarePort),
    );

    let alice = CallerPrincipal::unix_uid(1000, Some(":1.1".to_string()));
    let bob = CallerPrincipal::unix_uid(1001, Some(":1.2".to_string()));
    lm.acquire(
        LeaseRequest {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: alice.clone(),
            session: None,
            ttl_ms: Some(10_000),
            revoke_on_power_state_change: true,
            is_active_console: false,
            payload: json!({"secret": "alice_profile"}),
        },
        1_000,
    )
    .expect("acquire alice lease");
    let bob_view = exec.get_active_leases_dto_for(&bob, TrustZone::Zone3UserSession);
    assert_eq!(bob_view.leases.len(), 1);
    assert_eq!(bob_view.leases[0].principal, "<redacted>");
    assert_eq!(bob_view.leases[0].payload, serde_json::Value::Null);

    // ClearTempProfile with stale expected_revision must reject without revoking.
    let stale_clear = exec.execute(ActionEnvelope {
        correlation_id: 1,
        request: ucc_contracts::ActionRequest {
            id: ActionPayload::Core(CoreCommand::ClearTempProfile).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: Some(999_999),
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::ClearTempProfile),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.1".to_string(),
            uid: 1000,
        },
        auth: AuthContext {
            principal: alice.clone(),
            granted: PrivilegeLevel::Control,
            trust_zone: TrustZone::Zone3UserSession,
        },
        session: None,
    });
    assert!(matches!(
        stale_clear.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
    ));
    assert_eq!(lm.active_count(1_000), 1);

    // Step 5 rejects when OwnershipState::Fenced.
    arb.engage_p0_fence(OwnershipState::Fenced(0));
    let fenced_res = exec.execute(ActionEnvelope {
        correlation_id: 2,
        request: ucc_contracts::ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.1".to_string(),
            uid: 1000,
        },
        auth: AuthContext {
            principal: alice,
            granted: PrivilegeLevel::Control,
            trust_zone: TrustZone::Zone3UserSession,
        },
        session: None,
    });
    assert!(matches!(
        fenced_res.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));

    // CoolingController inner re-check: hold BleCooler worker while Normal, enqueue pump write,
    // trip SensorInvalid before worker runs it, release worker -> Err and 0 hw_write calls!
    let ss_cool = Arc::new(StateStore::default());
    let arb_cool = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arb_cool.claim_ownership().expect("claim");
    let ble_entered = Arc::new(Barrier::new(2));
    let ble_release = Arc::new(Barrier::new(2));
    let arb_hold = Arc::clone(&arb_cool);
    let e_c = Arc::clone(&ble_entered);
    let r_c = Arc::clone(&ble_release);
    let ble_blocker = std::thread::spawn(move || {
        let _ = arb_hold.execute_sync(
            HardwareDomain::BleCooler,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(2),
            move |_| {
                e_c.wait();
                r_c.wait();
            },
        );
    });
    ble_entered.wait();
    let mut ble_release_guard = BarrierGuard::new(Arc::clone(&ble_release));
    let cool = Arc::new(CoolingController::new(
        Arc::clone(&arb_cool),
        Arc::clone(&ss_cool),
    ));
    let hw_writes = Arc::new(AtomicUsize::new(0));
    let hw_c = Arc::clone(&hw_writes);
    let cool_t = Arc::clone(&cool);
    let pump_entered = Arc::new(Barrier::new(2));
    let pump_entered_c = Arc::clone(&pump_entered);
    let pump_thread = std::thread::spawn(move || {
        pump_entered_c.wait();
        cool_t.set_water_cooler_pump_voltage(0, 15_000_000_000, move |_| {
            hw_c.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    });
    // Synchronize start and deterministically wait until pump_thread passes the outer fast check
    // and enqueues on BleCooler while ble_blocker holds the worker.
    pump_entered.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arb_cool.queued_count(HardwareDomain::BleCooler) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "pump_thread failed to enqueue on BleCooler"
        );
        std::thread::yield_now();
    }
    ss_cool.commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::SensorInvalid;
    });
    ble_release_guard.release();
    let err = pump_thread
        .join()
        .expect("pump join")
        .expect_err("inner Safety Plane check must reject pump write");
    assert!(
        err.contains("blocked by Safety Plane"),
        "expected Safety Plane rejection, got: {err}"
    );
    assert_eq!(hw_writes.load(Ordering::Acquire), 0);
    ble_blocker.join().expect("ble blocker join");
}
