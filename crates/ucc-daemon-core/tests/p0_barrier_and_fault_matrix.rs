// SPDX-License-Identifier: GPL-3.0-or-later
//! Comprehensive unit, P0 barrier (< 250 ms), and FaultyTxStep / StaleRevision / Superseded /
//! ENOSPC / torn-tail test suite for `ucc-daemon-core` (`M16.CORE`, `M16.STATE`, `M16.ARBITER`,
//! `M16.TRANS`, `M16.LEASES`).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CapabilityAvailability, CapabilityConstraints,
    CapabilityDescriptor, CapabilityDomain, CapabilityId, CasOutcome, CoreCommand, LeasePriority,
    LeaseRequest, LeaseResource, LeaseScope, LeaseSpec, LifecycleState, OwnershipState,
    PrivilegeLevel, ResourceKey, ResourceValue, SessionIdentity, SystemEvent, TrustZone, TxOutcome,
    CONTRACT_VERSION,
};
use ucc_core::clock::MockDeterministicClock;
use ucc_daemon_core::{
    ActionExecutor, ArbiterError, ArbiterLimits, ArbiterPriority, CapabilityRegistry,
    CoolingController, CpuDomainController, DisplayDeviceController, DomainMask, EventBus,
    HardwareArbiter, HardwareDomain, HardwareHealth, LeaseError, LeaseManager, LeaseQuotas,
    LifecycleCoordinator, LightingController, Observation, OdmTdpHardwarePort, OdmTdpStep,
    P0SafetyHardwarePort, PersistOutcome, PowerThermalController, ProfileTxEngine,
    SafetyLatchSnapshot, StateStore, StepApplyOutcome, StepError, TelemetryPatchOutcome,
    TelemetrySampleInput, TelemetryStore, ThermalSafetyState, TxJournal, TxRequest, TxStep,
    SENSOR_WATCHDOG_TIMEOUT_NS,
};

fn unique_temp_journal(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut p = std::env::temp_dir();
    p.push(format!(
        "ucc_daemon_core_test_{tag}_{}_{n}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

// ============================================================================
// 1. StateStore: ArcSwap Read-Your-Writes & Stale P4 Protection
// ============================================================================

#[test]
fn state_store_read_your_writes_and_stale_p4_protection() {
    let store = StateStore::default();

    // Commit a managed write-through transition (e.g., brightness = 75 at committed_gen 1).
    let (pub_rev, snap1) = store.commit_transition(|tx| {
        tx.desired.display_brightness_overlay = Some(75);
        tx.desired.revisions.display_gen = 1;
        tx.applied.committed_gen = 1;
        tx.applied.committed_at_ns = 1_000;
        tx.observed.ec_live.display_brightness =
            Observation::verified(75, 1_000, "write_through", 1);
    });
    assert_eq!(pub_rev, 1);
    assert_eq!(snap1.published_revision, 1);
    assert_eq!(snap1.desired.display_brightness_overlay, Some(75));
    assert_eq!(snap1.observed.ec_live.display_brightness.value(), Some(&75));

    // A stale P4 poll (started at 500 < committed_at_ns 1_000, sampled_committed_gen 0)
    // must NOT overwrite managed fields, while still updating pure telemetry (cpu_temp_c).
    let outcome = store.patch_observed(
        500,
        0,
        false,
        |obs| {
            obs.cpu_temp_c = Observation::verified(62.5, 1_500, "p4_poll", 0);
        },
        |obs| {
            obs.ec_live.display_brightness = Observation::verified(40, 1_500, "p4_poll", 0);
        },
    );
    assert!(matches!(
        outcome,
        TelemetryPatchOutcome::PublishedSensorsOnly { .. }
    ));
    let snap2 = store.snapshot();
    assert_eq!(snap2.observed.ec_live.display_brightness.value(), Some(&75));
    assert_eq!(snap2.observed.cpu_temp_c.value(), Some(&62.5));

    // A cancelled P4 poll must be completely discarded.
    let cancelled = store.patch_observed(
        2_000,
        1,
        true,
        |obs| {
            obs.cpu_temp_c = Observation::verified(99.0, 2_000, "p4_poll", 1);
        },
        |_| {},
    );
    assert_eq!(cancelled, TelemetryPatchOutcome::DiscardedCancelled);
    assert_eq!(store.snapshot().observed.cpu_temp_c.value(), Some(&62.5));
}

// ============================================================================
// 2. LeaseManager: SessionIdentity Anti-Resurrection, Priorities & Quotas
// ============================================================================

#[test]
fn lease_manager_session_identity_anti_resurrection_priority_and_quotas() {
    let mgr = LeaseManager::new(LeaseQuotas {
        max_total_leases: 4,
        max_leases_per_principal: 2,
        max_ttl_ms: 60_000,
    });

    let sess1 = SessionIdentity {
        connection_id: ":1.42".to_string(),
        generation: 1,
        principal: "uid:1000".to_string(),
    };
    let sess2 = SessionIdentity {
        connection_id: ":1.42".to_string(),
        generation: 2,
        principal: "uid:1000".to_string(),
    };

    // Acquire SessionBound lease under gen 1.
    let h1 = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: CallerPrincipal::unix_uid(1000, Some(":1.42".to_string())),
                session: Some(sess1.clone()),
                ttl_ms: Some(10_000),
                payload: json!({"mode": "gen1"}),
            },
            1_000,
        )
        .expect("gen 1 acquire");

    // Client reconnects with same connection_id and generation = 2.
    let h2 = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: CallerPrincipal::unix_uid(1000, Some(":1.42".to_string())),
                session: Some(sess2.clone()),
                ttl_ms: Some(10_000),
                payload: json!({"mode": "gen2"}),
            },
            2_000,
        )
        .expect("gen 2 acquire");
    assert_ne!(h1.lease_id, h2.lease_id);

    // Late revoke of old generation 1 must NOT kill generation 2's lease.
    let revoked_gen1 = mgr.revoke_session(&sess1);
    assert_eq!(revoked_gen1.len(), 1);
    assert_eq!(revoked_gen1[0].lease_id, h1.lease_id);
    let eff = mgr
        .effective_lease(&LeaseResource::TempFanCurves, 3_000)
        .expect("gen 2 still active");
    assert_eq!(eff.lease_id, h2.lease_id);

    // Higher-priority Safety lease wins effective_lease.
    let safety = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: CallerPrincipal::internal("thermal_watchdog"),
                session: None,
                ttl_ms: None,
                payload: json!({"reason": "sensor_watchdog"}),
            },
            3_500,
        )
        .expect("safety acquire");
    let winner = mgr
        .effective_lease(&LeaseResource::TempFanCurves, 4_000)
        .expect("safety winner");
    assert_eq!(winner.lease_id, safety.lease_id);

    // Per-principal quota enforcement (uid:1000 holds 1 lease; 2nd -> ok, 3rd -> err).
    mgr.acquire(
        LeaseRequest {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: CallerPrincipal::unix_uid(1000, Some(":1.42".to_string())),
            session: Some(sess2.clone()),
            ttl_ms: None,
            payload: json!({"profile": "temp"}),
        },
        4_500,
    )
    .expect("2nd lease for uid:1000");

    let quota_err = mgr.acquire(
        LeaseRequest {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: CallerPrincipal::unix_uid(1000, Some(":1.42".to_string())),
            session: Some(sess2),
            ttl_ms: None,
            payload: json!({}),
        },
        4_600,
    );
    assert!(matches!(
        quota_err,
        Err(LeaseError::PrincipalQuotaExceeded { .. })
    ));

    // TTL expiry removes expired SessionBound lease (2_000 ns + 10_000 ms = 10_000_002_000 ns).
    let expired = mgr.expire_due(10_000_005_000);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].lease_id, h2.lease_id);
}

// ============================================================================
// 3. HardwareArbiter & LifecycleCoordinator: P0 < 250 ms Barrier,
//    Suspending -> ShuttingDown, Poisoned EC, Epoch Fencing
// ============================================================================

struct RecordingP0Hardware {
    calls: Mutex<Vec<String>>,
}

impl RecordingP0Hardware {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl P0SafetyHardwarePort for RecordingP0Hardware {
    fn set_pwup(&self, enable: bool, level: u8) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("set_pwup({enable},{level})"));
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push("set_fans_auto()".to_string());
        Ok(())
    }

    fn set_mode_enable(&self, enable: bool) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("set_mode_enable({enable})"));
        Ok(())
    }
}

#[test]
fn p0_shutdown_completes_under_250ms_while_non_ec_domain_is_wedged() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::default());
    let lifecycle = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(120),
    );
    lifecycle.mark_running(false).expect("Running");

    // Wedge HardwareDomain::Nvml on a barrier (simulating hung GPU driver call).
    let nvml_entered = Arc::new(Barrier::new(2));
    let nvml_release = Arc::new(Barrier::new(2));
    let arbiter_nvml = Arc::clone(&arbiter);
    let entered_clone = Arc::clone(&nvml_entered);
    let release_clone = Arc::clone(&nvml_release);

    let nvml_thread = std::thread::spawn(move || {
        let _ = arbiter_nvml.execute_sync(
            HardwareDomain::Nvml,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(5),
            move |_tok| {
                entered_clone.wait();
                release_clone.wait();
            },
        );
    });
    nvml_entered.wait();

    // Now invoke P0 shutdown on EC while NVML is wedged!
    let hw = Arc::new(RecordingP0Hardware::new());
    let started = Instant::now();
    let report = lifecycle.shutdown(Arc::clone(&hw));
    let elapsed = started.elapsed();

    assert!(report.all_ok(), "P0 triad must succeed: {report:?}");
    assert!(
        elapsed < Duration::from_millis(250),
        "P0 EC handoff exceeded 250 ms budget: {elapsed:?}"
    );
    assert_eq!(
        hw.calls(),
        vec![
            "set_pwup(false,0)".to_string(),
            "set_fans_auto()".to_string(),
            "set_mode_enable(false)".to_string(),
        ]
    );
    assert_eq!(lifecycle.phase(), LifecycleState::Stopped);
    assert!(matches!(
        arbiter.ownership(),
        OwnershipState::Revoking(_) | OwnershipState::Fenced(_) | OwnershipState::Free
    ));

    // Release NVML worker so thread joins cleanly.
    nvml_release.wait();
    nvml_thread.join().expect("nvml thread join");
}

#[test]
fn lifecycle_suspending_to_shutting_down_releases_inhibitor() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::default());
    let lifecycle = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(200),
    );
    lifecycle.mark_running(false).expect("Running");
    assert!(lifecycle.sleep_inhibitor_held());

    let hw = Arc::new(RecordingP0Hardware::new());
    let suspend_report = lifecycle
        .suspend(Arc::clone(&hw))
        .expect("suspend from Running");
    assert!(suspend_report.all_ok());
    assert_eq!(lifecycle.phase(), LifecycleState::Suspended);
    assert!(LifecycleCoordinator::is_valid_transition(
        LifecycleState::Suspending,
        LifecycleState::ShuttingDown
    ));
    assert!(!lifecycle.sleep_inhibitor_held());

    // Immediate Suspending -> ShuttingDown transition must be allowed and run P0 triad.
    let shutdown_report = lifecycle.shutdown(Arc::clone(&hw));
    assert!(shutdown_report.all_ok());
    assert_eq!(lifecycle.phase(), LifecycleState::Stopped);
    assert!(!lifecycle.sleep_inhibitor_held());
    assert_eq!(hw.calls().len(), 6);
}

#[test]
fn wedged_ec_transitions_to_poisoned_without_spawning_second_writer() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::default());
    let lifecycle = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(40),
    );
    lifecycle.mark_running(false).expect("Running");

    let ec_entered = Arc::new(Barrier::new(2));
    let ec_release = Arc::new(Barrier::new(2));
    let active_ec_writers = Arc::new(AtomicUsize::new(0));
    let max_ec_writers = Arc::new(AtomicUsize::new(0));

    let arbiter_bg = Arc::clone(&arbiter);
    let entered_c = Arc::clone(&ec_entered);
    let release_c = Arc::clone(&ec_release);
    let active_c = Arc::clone(&active_ec_writers);
    let max_c = Arc::clone(&max_ec_writers);

    let wedged = std::thread::spawn(move || {
        let _ = arbiter_bg.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(5),
            move |_tok| {
                let prev = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                max_c.fetch_max(prev, Ordering::SeqCst);
                entered_c.wait();
                release_c.wait();
                active_c.fetch_sub(1, Ordering::SeqCst);
            },
        );
    });
    ec_entered.wait();

    // P0 shutdown cannot preempt the hung EC thread; after p0_timeout it marks EC Poisoned
    // without spawning a second writer.
    let hw = Arc::new(RecordingP0Hardware::new());
    let report = lifecycle.shutdown(Arc::clone(&hw));
    assert!(report.ec_poisoned);
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Poisoned
    );
    assert_eq!(
        store.snapshot().observed.domain_health.get("ec"),
        Some(&HardwareHealth::Poisoned)
    );
    assert_eq!(max_ec_writers.load(Ordering::SeqCst), 1);

    // Subsequent EC request must be rejected with DomainPoisoned.
    let err = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P1ProfileTx,
        None,
        Duration::from_millis(100),
        |_| 42,
    );
    assert!(matches!(
        err,
        Err(ArbiterError::DomainPoisoned { domain: "ec" })
    ));

    // Unblock wedged worker and join cleanly.
    ec_release.wait();
    wedged.join().expect("wedged ec thread join");
}

#[test]
fn arbiter_epoch_fencing_cancels_lower_priority_work() {
    let arbiter = HardwareArbiter::new(ArbiterLimits::default());
    let e0 = arbiter.claim_ownership();
    assert!(e0 >= 1);

    // Engage P0 fence -> bumps epoch and sets ownership Fenced.
    let e1 = arbiter.engage_p0_fence(OwnershipState::Fenced(e0 + 1));
    assert!(e1 > e0);

    // Non-P0 work must be rejected when P0 fence is engaged.
    let rejected = arbiter.execute_sync(
        HardwareDomain::SysfsCpu,
        ArbiterPriority::P1ProfileTx,
        None,
        Duration::from_millis(100),
        |_| (),
    );
    assert!(rejected.is_err());

    // Verify DomainMask bit operations.
    let mask = DomainMask::EC.union(DomainMask::NVML);
    assert!(mask.contains(HardwareDomain::Ec));
    assert!(mask.contains(HardwareDomain::Nvml));
    assert!(!mask.contains(HardwareDomain::BleCooler));
}

// ============================================================================
// 4. ProfileTxEngine: OdmTdpStep, FaultyTxStep Matrix, StaleRevision,
//    Superseded, ENOSPC, Torn-Tail Journal Recovery
// ============================================================================

struct MockOdmTdpPort {
    tdp: Mutex<Vec<u32>>,
    odm: Mutex<Option<u8>>,
    ops: Mutex<Vec<String>>,
    rev: AtomicU64,
    thermal_override: AtomicBool,
}

impl MockOdmTdpPort {
    fn new(tdp: Vec<u32>, odm: Option<u8>) -> Self {
        Self {
            tdp: Mutex::new(tdp),
            odm: Mutex::new(odm),
            ops: Mutex::new(Vec::new()),
            rev: AtomicU64::new(1),
            thermal_override: AtomicBool::new(false),
        }
    }
}

impl OdmTdpHardwarePort for MockOdmTdpPort {
    fn read_tdp(&self) -> Result<Vec<u32>, String> {
        Ok(self.tdp.lock().unwrap().clone())
    }
    fn write_tdp(&self, channels: &[u32]) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(format!("write_tdp({channels:?})"));
        *self.tdp.lock().unwrap() = channels.to_vec();
        Ok(())
    }
    fn read_odm_mode(&self) -> Result<Option<u8>, String> {
        Ok(*self.odm.lock().unwrap())
    }
    fn write_odm_mode(&self, mode: u8) -> Result<(), String> {
        self.ops.lock().unwrap().push(format!("write_odm({mode})"));
        // Simulate EC resetting TDP to defaults when ODM mode changes!
        *self.tdp.lock().unwrap() = vec![15, 15, 15];
        *self.odm.lock().unwrap() = Some(mode);
        Ok(())
    }
    fn current_resource_rev(&self) -> u64 {
        self.rev.load(Ordering::Acquire)
    }
    fn is_thermal_override_active(&self) -> bool {
        self.thermal_override.load(Ordering::Acquire)
    }
}

#[test]
fn odm_tdp_step_double_writes_and_rolls_back_on_stale_revision() {
    let port = Arc::new(MockOdmTdpPort::new(vec![25, 30, 35], Some(1)));
    let store = Arc::new(StateStore::default());
    let journal_path = unique_temp_journal("odm_tdp");
    let journal = Arc::new(TxJournal::new(&journal_path));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // Commit path: TDP -> ODM -> TDP double-write restores target TDP after ODM reset.
    let step = OdmTdpStep::new(Arc::clone(&port), 2, vec![45, 55, 65]);
    let report = engine.execute(
        TxRequest {
            target_profile_id: "perf".to_string(),
            generation: 1,
            expected_resource_rev: 1,
            now_awake_ns: 10_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(report.outcome, TxOutcome::Committed);
    assert_eq!(port.read_tdp().unwrap(), vec![45, 55, 65]);
    assert_eq!(
        *port.ops.lock().unwrap(),
        vec![
            "write_tdp([45, 55, 65])".to_string(),
            "write_odm(2)".to_string(),
            "write_tdp([45, 55, 65])".to_string(),
        ]
    );

    // StaleRevision during persist must roll back TDP & ODM to baseline [45,55,65] / mode 2.
    let step2 = OdmTdpStep::new(Arc::clone(&port), 0, vec![10, 12, 15]);
    let stale_report = engine.execute(
        TxRequest {
            target_profile_id: "quiet".to_string(),
            generation: 2,
            expected_resource_rev: 1,
            now_awake_ns: 20_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step2)],
        },
        || PersistOutcome::StaleRevision {
            expected: 1,
            actual: 2,
        },
    );
    assert_eq!(stale_report.outcome, TxOutcome::RolledBack);
    assert_eq!(port.read_tdp().unwrap(), vec![45, 55, 65]);
    assert_eq!(port.read_odm_mode().unwrap(), Some(2));
    let _ = std::fs::remove_file(&journal_path);
}

#[derive(Clone, Copy)]
enum FaultMode {
    Ok,
    BaselineErr,
    ApplyErr,
    ReadbackMismatch,
    Timeout,
    RollbackErr,
    ThermalOverrideConflict,
}

struct FaultyTxStep {
    key: &'static str,
    mode: FaultMode,
    writes: Arc<AtomicUsize>,
    compensated: Arc<AtomicUsize>,
    reconciled: Arc<AtomicUsize>,
    on_apply_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl FaultyTxStep {
    fn new(key: &'static str, mode: FaultMode) -> Self {
        Self {
            key,
            mode,
            writes: Arc::new(AtomicUsize::new(0)),
            compensated: Arc::new(AtomicUsize::new(0)),
            reconciled: Arc::new(AtomicUsize::new(0)),
            on_apply_hook: None,
        }
    }
}

impl TxStep for FaultyTxStep {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new(self.key)
    }
    fn domain(&self) -> HardwareDomain {
        HardwareDomain::Ec
    }
    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        if matches!(self.mode, FaultMode::BaselineErr) {
            return Err(StepError::BaselineError("ec unreadable".to_string()));
        }
        Ok(ResourceValue::I64(10))
    }
    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        if let Some(hook) = &self.on_apply_hook {
            hook();
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            FaultMode::ApplyErr => Err(StepError::ApplyError("io error".to_string())),
            FaultMode::Timeout => Err(StepError::Timeout("ec timeout".to_string())),
            _ => Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::I64(20),
            }),
        }
    }
    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError> {
        if matches!(self.mode, FaultMode::ReadbackMismatch) {
            return Err(StepError::ReadbackMismatch {
                expected: expected.clone(),
                observed: ResourceValue::I64(99),
            });
        }
        Ok(())
    }
    fn compensate(
        &self,
        _baseline: &ResourceValue,
        _target: &ResourceValue,
        _expected_resource_rev: u64,
    ) -> CasOutcome {
        match self.mode {
            FaultMode::RollbackErr => CasOutcome::Failed("rollback io error".to_string()),
            FaultMode::ThermalOverrideConflict => CasOutcome::Conflict {
                observed: ResourceValue::I64(100),
            },
            _ => {
                self.compensated.fetch_add(1, Ordering::SeqCst);
                CasOutcome::Swapped
            }
        }
    }
    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        self.reconciled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn faulty_tx_step_matrix_and_superseded_and_durability_outcomes() {
    let store = Arc::new(StateStore::default());
    let journal_path = unique_temp_journal("fault_matrix");
    let journal = Arc::new(TxJournal::new(&journal_path));
    let engine = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::clone(&journal),
    ));

    // 1. BaselineErr -> RolledBack with 0 hardware writes.
    let s_base = FaultyTxStep::new("ec.base", FaultMode::BaselineErr);
    let w_base = Arc::clone(&s_base.writes);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p1".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_base)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::RolledBack);
    assert_eq!(w_base.load(Ordering::SeqCst), 0);

    // 2. ApplyErr on step 2 -> step 1 compensated -> RolledBack.
    let s1 = FaultyTxStep::new("ec.s1", FaultMode::Ok);
    let s1_comp = Arc::clone(&s1.compensated);
    let s2 = FaultyTxStep::new("ec.s2", FaultMode::ApplyErr);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p2".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s1), Box::new(s2)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::RolledBack);
    assert_eq!(s1_comp.load(Ordering::SeqCst), 1);

    // 3. ReadbackMismatch -> RolledBack.
    let s_rb = FaultyTxStep::new("ec.rb", FaultMode::ReadbackMismatch);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p3".to_string(),
            generation: 3,
            expected_resource_rev: 0,
            now_awake_ns: 3,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_rb)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::RolledBack);

    // 4. Timeout (OutcomeUnknown) -> compensated cleanly to RolledBack when CAS swap succeeds.
    let s_to = FaultyTxStep::new("ec.to", FaultMode::Timeout);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p4".to_string(),
            generation: 4,
            expected_resource_rev: 0,
            now_awake_ns: 4,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_to)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(
        r.outcome,
        TxOutcome::RolledBack | TxOutcome::Unknown
    ));

    // 5. RollbackErr -> PartiallyApplied + mode_reapply_pending = true.
    let s_rb_err = FaultyTxStep::new("ec.rberr", FaultMode::RollbackErr);
    let s_fail = FaultyTxStep::new("ec.fail", FaultMode::ApplyErr);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p5".to_string(),
            generation: 5,
            expected_resource_rev: 0,
            now_awake_ns: 5,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_rb_err), Box::new(s_fail)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::PartiallyApplied);
    assert!(r.mode_reapply_pending);

    // 6. EC thermal override conflict during compensation -> NOT overwritten, PartiallyApplied.
    let s_ov = FaultyTxStep::new("ec.fan", FaultMode::ThermalOverrideConflict);
    let s_ov_comp = Arc::clone(&s_ov.compensated);
    let s_fail2 = FaultyTxStep::new("ec.fail2", FaultMode::ApplyErr);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p6".to_string(),
            generation: 6,
            expected_resource_rev: 0,
            now_awake_ns: 6,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_ov), Box::new(s_fail2)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::PartiallyApplied);
    assert_eq!(s_ov_comp.load(Ordering::SeqCst), 0);

    // 7. Superseded mid-transaction -> calls reconcile_with_winner, NOT blind rollback.
    let mut s_sup = FaultyTxStep::new("ec.sup", FaultMode::Ok);
    let s_sup_comp = Arc::clone(&s_sup.compensated);
    let s_sup_rec = Arc::clone(&s_sup.reconciled);
    let eng_clone = Arc::clone(&engine);
    s_sup.on_apply_hook = Some(Arc::new(move || {
        eng_clone.advance_profile_gen(99);
    }));
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p7".to_string(),
            generation: 7,
            expected_resource_rev: 0,
            now_awake_ns: 7,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_sup)],
        },
        || PersistOutcome::Durable,
    );
    assert!(r.superseded);
    assert_eq!(s_sup_rec.load(Ordering::SeqCst), 1);
    assert_eq!(s_sup_comp.load(Ordering::SeqCst), 0);

    // 8. AppliedButDurabilityUnknown -> Committed with durability_unknown = true, no rollback.
    let s_dur = FaultyTxStep::new("ec.dur", FaultMode::Ok);
    let s_dur_comp = Arc::clone(&s_dur.compensated);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p8".to_string(),
            generation: 100,
            expected_resource_rev: 0,
            now_awake_ns: 8,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_dur)],
        },
        || PersistOutcome::AppliedButDurabilityUnknown {
            reason: "dir fsync EIO".to_string(),
        },
    );
    assert_eq!(r.outcome, TxOutcome::Committed);
    assert!(r.durability_unknown);
    assert_eq!(s_dur_comp.load(Ordering::SeqCst), 0);

    // 9. RecoveryRequired -> Unknown without blind rollback.
    let s_rec = FaultyTxStep::new("ec.rec", FaultMode::Ok);
    let s_rec_comp = Arc::clone(&s_rec.compensated);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p9".to_string(),
            generation: 101,
            expected_resource_rev: 0,
            now_awake_ns: 9,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_rec)],
        },
        || PersistOutcome::RecoveryRequired {
            reason: "post-verify mismatch".to_string(),
        },
    );
    assert_eq!(r.outcome, TxOutcome::Unknown);
    assert_eq!(s_rec_comp.load(Ordering::SeqCst), 0);

    let _ = std::fs::remove_file(&journal_path);
}

#[test]
fn tx_journal_enospc_fails_closed_before_hardware_write_and_recovers_torn_tail() {
    let store = Arc::new(StateStore::default());
    let journal_path = unique_temp_journal("enospc_torn");
    let journal = Arc::new(TxJournal::new(&journal_path));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // Inject ENOSPC -> must fail closed BEFORE any hardware write!
    journal.set_inject_enospc(true);
    let step = FaultyTxStep::new("ec.enospc", FaultMode::Ok);
    let writes = Arc::clone(&step.writes);
    let report = engine.execute(
        TxRequest {
            target_profile_id: "p_enospc".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(report.outcome, TxOutcome::RolledBack);
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // Disable ENOSPC, run a clean tx, then append a torn tail line to the journal file.
    journal.set_inject_enospc(false);
    let step_ok = FaultyTxStep::new("ec.ok", FaultMode::Ok);
    let ok_rep = engine.execute(
        TxRequest {
            target_profile_id: "p_ok".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step_ok)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(ok_rep.outcome, TxOutcome::Committed);

    {
        let mut f = OpenOptions::new().append(true).open(&journal_path).unwrap();
        f.write_all(b"{\"schema_version\":1,\"tx_id\":99,\"corrupt_torn_tail")
            .unwrap();
        f.sync_data().unwrap();
    }

    let replay = journal.replay_and_recover().expect("torn tail recovery");
    assert!(replay.truncated_torn_tail);
    assert!(!replay.valid_entries.is_empty());
    assert!(replay.unresolved_tx_ids.is_empty());

    // Second replay must be clean (torn tail already truncated).
    let replay2 = journal.replay_and_recover().expect("clean replay");
    assert!(!replay2.truncated_torn_tail);
    let _ = std::fs::remove_file(&journal_path);
}

// ============================================================================
// 5. 6 Domain Controllers, CapabilityRegistry, EventBus & ActionExecutor
// ============================================================================

#[test]
fn six_controllers_and_sensor_watchdog_and_v12_ban() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership();
    let store = Arc::new(StateStore::default());

    // 1. TelemetryStore: 3s sensor watchdog -> SensorInvalid.
    let telemetry = TelemetryStore::new(Arc::clone(&store));
    telemetry.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 1_000_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(55.0),
        gpu_temp_c: Some(48.0),
        cpu_power_draw_w: Some(25.0),
        gpu_power_draw_w: Some(15.0),
        fan_rpms: vec![2200, 2100],
        pl1_w: Some(45),
    });
    assert_eq!(
        telemetry.evaluate_sensor_watchdog(2_000_000_000),
        ThermalSafetyState::Normal
    );
    assert_eq!(
        telemetry.evaluate_sensor_watchdog(1_000_000_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 1),
        ThermalSafetyState::SensorInvalid
    );

    // 2. LightingController: 64-profile quota + EC/HID split.
    let lighting = LightingController::new(Arc::clone(&arbiter), Arc::clone(&store));
    for i in 0..LightingController::MAX_CUSTOM_PROFILES {
        lighting
            .save_custom_profile(format!("p{i}"), "{}".to_string())
            .expect("within 64 quota");
    }
    assert!(lighting
        .save_custom_profile("p64".to_string(), "{}".to_string())
        .is_err());
    let (ec_ran, hid_ran) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (ec_c, hid_c) = (Arc::clone(&ec_ran), Arc::clone(&hid_ran));
    lighting
        .apply_lightbar(
            5_000_000_000,
            move || {
                ec_c.store(true, Ordering::SeqCst);
            },
            move || {
                hid_c.store(true, Ordering::SeqCst);
            },
        )
        .expect("lightbar split");
    assert!(ec_ran.load(Ordering::SeqCst) && hid_ran.load(Ordering::SeqCst));

    // 3. CpuDomainController
    let cpu = CpuDomainController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let cpu_rev = cpu
        .apply_cpu_policy(5_000_000_000, || Ok(()))
        .expect("cpu policy");
    assert!(cpu_rev >= 1);
    assert_eq!(store.snapshot().desired.revisions.cpu_overlay_rev, 1);

    // 4. DisplayDeviceController (write-through)
    let display = DisplayDeviceController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let disp_rev = display
        .set_brightness(80, 5_100_000_000, |_| ())
        .expect("brightness");
    assert!(disp_rev >= 1);
    assert_eq!(store.snapshot().desired.revisions.display_gen, 1);
    assert_eq!(
        store.snapshot().observed.ec_live.display_brightness.value(),
        Some(&80)
    );

    // 5. CoolingController (V12 code 1 forbidden)
    let cooling = CoolingController::new(Arc::clone(&arbiter), Arc::clone(&store));
    assert!(cooling
        .set_water_cooler_pump_voltage(1, 5_150_000_000, |_| ())
        .is_err());
    assert!(cooling
        .set_water_cooler_pump_voltage(2, 5_150_000_000, |_| ())
        .is_ok());

    // 6. PowerThermalController (charge threshold validation)
    let power = PowerThermalController::new(Arc::clone(&arbiter), Arc::clone(&store));
    assert!(power
        .set_charge_thresholds(80, 70, 5_200_000_000, |_, _| ())
        .is_err());
    assert!(power
        .set_charge_thresholds(40, 80, 5_200_000_000, |_, _| ())
        .is_ok());
}

#[test]
fn action_executor_ingress_idempotency_read_only_and_four_m16_dtos() {
    let store = Arc::new(StateStore::default());
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership();
    let caps = Arc::new(CapabilityRegistry::default());
    caps.upsert(CapabilityDescriptor {
        id: CapabilityId::new("display.brightness"),
        version: CONTRACT_VERSION,
        domain: CapabilityDomain::Display,
        supported: true,
        availability: CapabilityAvailability::Available,
        constraints: CapabilityConstraints::Range {
            min: 0,
            max: 100,
            step: 1,
            unit: "%".to_string(),
        },
        read_only: false,
    });
    let events = Arc::new(EventBus::new());
    let mut state_rx = events.subscribe_state();
    let safety_rx = events.subscribe_safety();
    let clock = Arc::new(MockDeterministicClock::new(
        [0x11; 16],
        10_000_000_000,
        10_000_000_000,
        1_700_000_000_000_000_000,
    ));

    let executor = ActionExecutor::new(
        Arc::clone(&store),
        Arc::clone(&leases),
        Arc::clone(&arbiter),
        Arc::clone(&caps),
        Arc::clone(&events),
        clock,
        false,
    );

    let session = SessionIdentity {
        connection_id: ":1.99".to_string(),
        generation: 1,
        principal: "uid:1000".to_string(),
    };
    let auth = AuthContext {
        principal: CallerPrincipal::unix_uid(1000, Some(":1.99".to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };

    // 1. Valid action with idempotency_key + SessionBound lease -> Applied, then exact replay returns same receipt.
    let env = ActionEnvelope {
        correlation_id: 1,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "gaming".to_string(),
            })
            .action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("idem-1".to_string()),
            expected_revision: Some(0),
            deadline_ms: Some(1_000),
            payload: ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "gaming".to_string(),
            }),
            lease: Some(LeaseSpec {
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
            }),
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    };

    let resp1 = executor.execute(env.clone());
    assert!(matches!(resp1.outcome, ActionOutcome::Applied { .. }));

    // Replay with identical payload -> cached Applied without re-applying.
    let resp_replay = executor.execute(env);
    assert_eq!(resp_replay.outcome, resp1.outcome);

    // Same idempotency key with DIFFERENT payload -> IdempotencyConflict.
    let conflict = executor.execute(ActionEnvelope {
        correlation_id: 2,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 65 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("idem-1".to_string()),
            expected_revision: None,
            deadline_ms: Some(1_000),
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 90 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    });
    assert!(matches!(
        conflict.outcome,
        ActionOutcome::Rejected(ref error) if error.code == ActionErrorCode::IdempotencyConflict
    ));

    // ManagePlugins must be rejected as UnsupportedInVersion.
    let plugins = executor.execute(ActionEnvelope {
        correlation_id: 3,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::ManagePluginReserved {
                plugin_id: "foo".to_string(),
            })
            .action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::ManagePluginReserved {
                plugin_id: "foo".to_string(),
            }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    });
    assert!(matches!(
        plugins.outcome,
        ActionOutcome::Rejected(ref error) if error.code == ActionErrorCode::UnsupportedInVersion
    ));

    // ReadOnlyPreview blocks mutations.
    executor.set_read_only_preview(true);
    let ro = executor.execute(ActionEnvelope {
        correlation_id: 4,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 65 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth,
        session: Some(session),
    });
    assert!(matches!(
        ro.outcome,
        ActionOutcome::Rejected(ref error) if error.code == ActionErrorCode::ReadOnlyPreview
    ));

    // Verify all 4 additive M16 DTOs serialize cleanly.
    let caps_json = serde_json::to_string(&executor.get_capabilities_dto()).expect("caps json");
    let leases_json =
        serde_json::to_string(&executor.get_active_leases_dto()).expect("leases json");
    let diag_json = serde_json::to_string(&executor.get_diagnostics_dto()).expect("diag json");
    assert!(caps_json.contains("display.brightness"));
    assert!(leases_json.contains(":1.99"));
    assert!(diag_json.contains("published_revision"));

    // EventBus emitted ProfileApplied from SetTempProfile & delivers safety latch snapshots.
    assert!(matches!(
        state_rx.try_recv(),
        Ok(SystemEvent::ProfileApplied { ref profile_id, .. }) if profile_id == "gaming"
    ));
    events.publish_safety(SafetyLatchSnapshot {
        thermal_safety: ThermalSafetyState::Emergency,
        lifecycle: LifecycleState::Running,
        arbiter_epoch: 1,
    });
    assert_eq!(
        safety_rx.borrow().thermal_safety,
        ThermalSafetyState::Emergency
    );
}
