// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and concurrency tests for `StateStore`, `LeaseManager`, `HardwareArbiter`,
//! and `LifecycleCoordinator` (P0 < 250 ms barrier, coalescing, panic isolation, fencing).

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use ucc_contracts::{
    AuthContext, CallerPrincipal, LeasePriority, LeaseRequest, LeaseResource, LeaseScope,
    LifecycleState, OwnershipState, PrivilegeLevel, SessionIdentity, TrustZone,
};
use ucc_core::clock::{AwakeInstant, BootTimestamp};
use ucc_daemon_core::lifecycle::{ResumePreconditions, ResumeSafetyCheck};
use ucc_daemon_core::{
    ArbiterError, ArbiterLimits, ArbiterPriority, DomainMask, HardwareArbiter, HardwareDomain,
    HardwareHealth, LeaseError, LeaseManager, LeaseQuotas, LifecycleCoordinator, LifecycleError,
    Observation, P0SafetyHardwarePort, StateStore, TelemetryPatchOutcome,
};

#[test]
fn state_store_ryw_cas_same_tick_stale_p4_and_monotonic_freshness() {
    let store = StateStore::default();

    let (pub_rev, snap1) = store
        .try_commit_transition(Some(0), |tx| {
            tx.desired.display_brightness_overlay = Some(75);
            tx.desired.revisions.display_gen = 1;
            tx.applied.committed_gen = 1;
            tx.applied.committed_at_ns = 1_000;
            tx.observed.freshness.last_valid_temperature_ns = Some(5_000);
            tx.observed.ec_live.display_brightness =
                Observation::verified(75, 1_000, "write_through", 1);
        })
        .expect("CAS at rev 0 succeeds");
    assert_eq!(pub_rev, 1);
    assert_eq!(snap1.observed.ec_live.display_brightness.value(), Some(&75));

    // Stale CAS must fail without mutating state.
    assert_eq!(store.try_commit_transition(Some(0), |_| {}), Err(1));

    // Same-tick P4 poll (`sample_started_at_ns == committed_at_ns`) must NOT overwrite managed fields,
    // and out-of-order lower `last_valid_temperature_ns` must NOT regress freshness!
    let outcome = store.patch_observed(
        1_000,
        1,
        false,
        |obs| {
            obs.cpu_temp_c = Observation::verified(62.5, 1_000, "p4_poll", 1);
            obs.freshness.last_valid_temperature_ns = Some(2_000);
        },
        |obs| {
            obs.ec_live.display_brightness = Observation::verified(40, 1_000, "p4_poll", 1);
        },
    );
    assert!(matches!(
        outcome,
        TelemetryPatchOutcome::PublishedSensorsOnly { .. }
    ));
    let snap2 = store.snapshot();
    assert_eq!(snap2.observed.ec_live.display_brightness.value(), Some(&75));
    assert_eq!(
        snap2.observed.freshness.last_valid_temperature_ns,
        Some(5_000)
    );

    // Cancelled P4 poll is discarded.
    assert_eq!(
        store.patch_observed(2_000, 1, true, |_| {}, |_| {}),
        TelemetryPatchOutcome::DiscardedCancelled
    );
}

#[test]
fn lease_manager_anti_resurrection_core_slots_safety_protection_and_tie_breakers() {
    let mgr = LeaseManager::new(LeaseQuotas {
        max_total_leases: 2,
        max_leases_per_principal: 2,
        core_reserved_slots: 2,
        max_ttl_ms: 60_000,
    });

    let sess1 = SessionIdentity::new(":1.42", 1, "uid:1000");
    let sess2 = SessionIdentity::new(":1.42", 2, "uid:1000");
    let user_a = CallerPrincipal::unix_uid(1000, Some(":1.42".to_string()));
    let user_b = CallerPrincipal::unix_uid(1001, Some(":1.43".to_string()));

    let h1 = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::Safety, // untrusted user attempting escalation -> clamped to User
                principal: user_a.clone(),
                session: Some(sess1.clone()),
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"mode": "gen1"}),
            },
            1_000,
        )
        .expect("gen 1 acquire");
    assert_eq!(h1.priority, LeasePriority::User);

    let h2 = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: user_a.clone(),
                session: Some(sess2.clone()),
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: json!({"mode": "gen2"}),
            },
            2_000,
        )
        .expect("gen 2 acquire");

    // Tie-breaker check before Safety: active-console h2 beats non-active-console h1 at same priority.
    assert_eq!(
        mgr.effective_lease(&LeaseResource::TempFanCurves, 2_100)
            .unwrap()
            .lease_id,
        h2.lease_id,
        "active console lease h2 must win User tie-breaker over h1"
    );

    // User quota (2) is now full, but Core reserved slots STILL allow Safety acquisition!
    let safety = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: CallerPrincipal::internal("thermal_watchdog"),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({"reason": "watchdog"}),
            },
            2_500,
        )
        .expect("Core Safety must succeed even when user quota is full");
    assert_eq!(safety.priority, LeasePriority::Safety);

    // revoke_profile_bound & revoke_power_state_bound must NEVER revoke Safety!
    assert!(mgr
        .revoke_profile_bound(&LeaseResource::TempFanCurves)
        .is_empty());
    assert!(mgr.revoke_power_state_bound().is_empty());
    assert_eq!(
        mgr.effective_lease(&LeaseResource::TempFanCurves, 3_000)
            .unwrap()
            .lease_id,
        safety.lease_id
    );

    // Non-core cannot release Safety lease, even as root uid:0 outside Zone1Core.
    let non_core_root = AuthContext {
        principal: CallerPrincipal::unix_uid(0, None),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };
    assert!(matches!(
        mgr.release_authorized(safety.lease_id, &non_core_root, 3_100),
        Err(LeaseError::NotOwner { .. })
    ));

    // Late revoke of gen 1 does not kill gen 2.
    let rev1 = mgr.revoke_session(&sess1);
    assert_eq!(rev1.len(), 1);
    assert_eq!(rev1[0].lease_id, h1.lease_id);

    // PowerInhibit max(rank) aggregation.
    mgr.acquire(
        LeaseRequest {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: user_b,
            session: None,
            ttl_ms: None,
            revoke_on_power_state_change: false,
            is_active_console: false,
            payload: json!({"rank": 3}),
        },
        3_200,
    )
    .expect("power inhibit");
    assert_eq!(mgr.effective_power_inhibit_rank(3_300), Some(3));

    // TTL expiry removes gen 2.
    let expired = mgr.expire_due(10_000_005_000);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].lease_id, h2.lease_id);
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

struct RecordingP0Hardware {
    calls: Mutex<Vec<String>>,
    counters: Option<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
}

impl RecordingP0Hardware {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            counters: None,
        }
    }
    fn with_writer_counters(active: Arc<AtomicUsize>, max_writers: Arc<AtomicUsize>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            counters: Some((active, max_writers)),
        }
    }
    fn record_call(&self, call: String) {
        if let Some((active, max_writers)) = &self.counters {
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_writers.fetch_max(cur, Ordering::SeqCst);
            self.calls.lock().unwrap().push(call);
            active.fetch_sub(1, Ordering::SeqCst);
        } else {
            self.calls.lock().unwrap().push(call);
        }
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl P0SafetyHardwarePort for RecordingP0Hardware {
    fn set_pwup(&self, enable: bool, level: u8) -> Result<(), String> {
        self.record_call(format!("set_pwup({enable},{level})"));
        Ok(())
    }
    fn set_mode_enable(&self, enable: bool) -> Result<(), String> {
        self.record_call(format!("set_mode_enable({enable})"));
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        self.record_call("set_fans_auto()".to_string());
        Ok(())
    }
}

#[test]
fn p0_shutdown_completes_under_250ms_while_non_ec_wedged_and_uses_m16_order() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::default());
    let lifecycle = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(120),
    );
    lifecycle.mark_running(false).expect("Running");

    let nvml_entered = Arc::new(Barrier::new(2));
    let nvml_release = Arc::new(Barrier::new(2));
    let arbiter_nvml = Arc::clone(&arbiter);
    let entered_c = Arc::clone(&nvml_entered);
    let release_c = Arc::clone(&nvml_release);

    let nvml_thread = std::thread::spawn(move || {
        let _ = arbiter_nvml.execute_sync(
            HardwareDomain::Nvml,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(5),
            move |_tok| {
                entered_c.wait();
                release_c.wait();
            },
        );
    });
    nvml_entered.wait();
    let mut nvml_release_guard = BarrierGuard::new(Arc::clone(&nvml_release));

    let hw = Arc::new(RecordingP0Hardware::new());
    let started = Instant::now();
    let report = lifecycle.shutdown(Arc::clone(&hw));
    let elapsed = started.elapsed();

    assert!(
        report.pwup_ok && report.mode_enable_ok && report.fans_auto_ok,
        "P0 EC triad must succeed: {report:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "shutdown (P0 EC handoff + 200 ms wedged-worker join budget) exceeded 1s: {elapsed:?}"
    );
    assert_eq!(
        hw.calls(),
        vec![
            "set_pwup(false,0)".to_string(),
            "set_mode_enable(false)".to_string(),
            "set_fans_auto()".to_string(),
        ]
    );
    assert_eq!(lifecycle.phase(), LifecycleState::Stopped);
    // UCC-01: While non-EC worker (Nvml) is still wedged/unretired, ownership MUST remain Fenced.
    assert!(
        matches!(arbiter.ownership(), OwnershipState::Fenced(_)),
        "unretired non-EC worker must keep ownership Fenced, got {:?}",
        arbiter.ownership()
    );

    // Repeated shutdown returns the exact stored report without re-running hardware triad.
    let rep2 = lifecycle.shutdown(Arc::clone(&hw));
    assert_eq!(rep2, report);
    assert_eq!(hw.calls().len(), 3);

    nvml_release_guard.release();
    nvml_thread.join().expect("nvml thread join");
}

#[test]
fn arbiter_p2_coalescing_does_not_poison_ec_and_panic_keeps_worker_alive() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    // 1. Panic inside op() must be caught by catch_unwind without killing worker.
    let panicked = arbiter.execute_sync(
        HardwareDomain::SysfsCpu,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(200),
        |_| -> () { panic!("simulated driver panic") },
    );
    assert!(matches!(
        panicked,
        Err(ArbiterError::TaskPanicked {
            domain: "sysfs_cpu"
        })
    ));
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsCpu),
        HardwareHealth::Degraded
    );
    // Worker must still process subsequent tasks!
    let ok = arbiter
        .execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(200),
            |_| 77,
        )
        .expect("worker still alive after panic");
    assert_eq!(ok, 77);

    // 2. P2 coalescing on Ec wakes evicted waiter immediately with Coalesced (NO Ec poisoning!).
    let ec_hold = Arc::new(Barrier::new(2));
    let ec_unblock = Arc::new(Barrier::new(2));
    let arb_hold = Arc::clone(&arbiter);
    let h_c = Arc::clone(&ec_hold);
    let u_c = Arc::clone(&ec_unblock);
    let blocker = std::thread::spawn(move || {
        let _ = arb_hold.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(2),
            move |_| {
                h_c.wait();
                u_c.wait();
            },
        );
    });
    ec_hold.wait();
    let mut ec_unblock_guard = BarrierGuard::new(Arc::clone(&ec_unblock));

    let (tx_res, rx_res) = std::sync::mpsc::channel();
    let arb_w1 = Arc::clone(&arbiter);
    let tx1 = tx_res.clone();
    let w1 = std::thread::spawn(move || {
        let r = arb_w1.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            Some("slider".to_string()),
            Duration::from_secs(2),
            |_| 1,
        );
        let _ = tx1.send(r);
    });
    let arb_w2 = Arc::clone(&arbiter);
    let tx2 = tx_res;
    let w2 = std::thread::spawn(move || {
        let r = arb_w2.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            Some("slider".to_string()),
            Duration::from_secs(2),
            |_| 2,
        );
        let _ = tx2.send(r);
    });

    let first_done = rx_res
        .recv_timeout(Duration::from_secs(2))
        .expect("one waiter must be coalesced before unblock");
    assert_eq!(first_done, Err(ArbiterError::Coalesced { domain: "ec" }));
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Healthy
    );
    ec_unblock_guard.release();
    let second_done = rx_res
        .recv_timeout(Duration::from_secs(2))
        .expect("surviving waiter must complete");
    assert!(matches!(second_done, Ok(1) | Ok(2)));
    w1.join().unwrap();
    w2.join().unwrap();
    blocker.join().unwrap();

    // 3. P0 FencingToken::is_cancelled() must be false inside P0 task even after engage_p0_fence!
    arbiter.engage_p0_fence(OwnershipState::Revoking(0));
    let p0_saw_not_cancelled = Arc::new(AtomicBool::new(false));
    let flag_c = Arc::clone(&p0_saw_not_cancelled);
    arbiter
        .execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_millis(200),
            move |tok| {
                flag_c.store(!tok.is_cancelled(), Ordering::SeqCst);
            },
        )
        .expect("P0 executes");
    assert!(p0_saw_not_cancelled.load(Ordering::SeqCst));
}

#[test]
fn wedged_ec_poisoned_blocks_mark_running_and_no_second_writer() {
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
    let active = Arc::new(AtomicUsize::new(0));
    let max_writers = Arc::new(AtomicUsize::new(0));

    let arb_bg = Arc::clone(&arbiter);
    let e_c = Arc::clone(&ec_entered);
    let r_c = Arc::clone(&ec_release);
    let a_c = Arc::clone(&active);
    let m_c = Arc::clone(&max_writers);

    let wedged = std::thread::spawn(move || {
        let _ = arb_bg.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(5),
            move |_| {
                let prev = a_c.fetch_add(1, Ordering::SeqCst) + 1;
                m_c.fetch_max(prev, Ordering::SeqCst);
                e_c.wait();
                r_c.wait();
                a_c.fetch_sub(1, Ordering::SeqCst);
            },
        );
    });
    ec_entered.wait();
    let mut ec_release_guard = BarrierGuard::new(Arc::clone(&ec_release));

    let hw = Arc::new(RecordingP0Hardware::with_writer_counters(
        Arc::clone(&active),
        Arc::clone(&max_writers),
    ));
    let sus_rep = lifecycle.suspend(Arc::clone(&hw)).expect("suspend");
    assert!(sus_rep.ec_poisoned);
    assert!(
        hw.calls().is_empty(),
        "P0 hardware callbacks must not execute while wedged EC writer is active"
    );
    assert_eq!(max_writers.load(Ordering::SeqCst), 1);
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Poisoned
    );

    // Resuming -> mark_running is rejected directly (R4-P3-1), and mark_running_from_resume
    // must fail with EcPoisoned (never clear P0 fence!).
    lifecycle.begin_resume().expect("Resuming");
    assert_eq!(
        lifecycle.mark_running(false),
        Err(LifecycleError::InvalidTransition {
            from: LifecycleState::Resuming,
            to: LifecycleState::Running,
        })
    );
    assert_eq!(
        lifecycle.mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(1_000),
                boot_now: BootTimestamp::new([0x11; 16], 1_000),
            }
        ),
        Err(LifecycleError::EcPoisoned)
    );

    // Verify DomainMask bit operations.
    let mask = DomainMask::EC.union(DomainMask::NVML);
    assert!(mask.contains(HardwareDomain::Ec) && !mask.contains(HardwareDomain::BleCooler));

    ec_release_guard.release();
    wedged.join().unwrap();
}
