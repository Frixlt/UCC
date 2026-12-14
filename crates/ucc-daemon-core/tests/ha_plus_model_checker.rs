// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave HA+ — Bounded Trace & Concurrency Regression Suite (HA+-01, updated for F-29)
//!
//! Verification scope and boundaries (`F-29` honesty contract):
//! - This suite runs bounded-depth sequential trace enumerations and targeted multi-threaded
//!   concurrency checks directly against production `ucc-daemon-core` types.
//! - Bounded trace enumeration in Rust is NOT a substitute for full TLC (`tla2tools.jar`)
//!   exhaustive state-space checking of `docs/architecture/proofs/ucc_core_arbiter_lifecycle.tla`
//!   or `loom`/`stateright` weak-memory interleaving exploration (tracked as CI gates).
//! - Model 1: Production `HardwareArbiter` bounded P0..P4 + `lifecycle_handoff` traces AND
//!   concurrent fencing / non-EC `in_flight` quiescence checks (`F-02`, `F-29`; `PhysicalConflictSet`
//!   mutual exclusion is verified in `a1_rc001_arbiter_regressions.rs`)
//! - Model 2: Production `StateStore` interleavings (Commit vs P4 with managed `ec_live` RYW)
//! - Model 3: Production `LeaseManager` interleavings (Acquire/Revoke/Renew/TTL & full priority lattice)
//! - Model 4: Production `ActionExecutor` idempotency at-most-once, conflict & FIFO eviction traces
//! - Model 5: Production `compute_tx_outcome` over all reachable 2-step `WriteState` pairs (C05)

mod common;
use common::BoundedBarrier as Barrier;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ucc_contracts::action::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, CoreCommand,
};
use ucc_contracts::capability::{
    CapabilityAvailability, CapabilityConstraints, CapabilityDescriptor, CapabilityDomain,
    CapabilityId,
};
use ucc_contracts::lease::{
    LeasePriority, LeaseRequest, LeaseResource, LeaseScope, SessionIdentity,
};
use ucc_contracts::privilege::{AuthContext, CallerPrincipal, PrivilegeLevel, TrustZone};
use ucc_contracts::version::CONTRACT_VERSION;
use ucc_contracts::OwnershipState;
use ucc_core::clock::MockDeterministicClock;
use ucc_core::execution::{
    compute_tx_outcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
};
use ucc_daemon_core::arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
};
use ucc_daemon_core::event_bus::EventBus;
use ucc_daemon_core::executor::ActionExecutor;
use ucc_daemon_core::idempotency::MAX_IDEMPOTENCY_PER_PRINCIPAL;
use ucc_daemon_core::lease::LeaseManager;
use ucc_daemon_core::ports::ActionHardwarePort;
use ucc_daemon_core::state::{
    Observation, StateSnapshot, StateStore, TelemetryPatchOutcome, ThermalSafetyState,
};
use ucc_daemon_core::CapabilityRegistry;

// ============================================================================
// Model 1: Production HardwareArbiter Ownership, Fencing, Epoch & P0 Exhaustive Traces
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum ArbOp {
    Claim,
    FenceP0,
    ExecP0,
    ExecP1,
    ExecP2,
    ExecP4,
}

#[test]
fn ha_plus_01_model1_arbiter_fencing_p0_preemption_deadlock_lost_wakeup_bfs() {
    // Exhaustive depth-4 sequences (6^4 = 1,296 traces) directly exercising production
    // HardwareArbiter ownership transitions, epoch monotonicity, P0 execution under fence,
    // and strict rejection of non-P0 (P1/P2/P4) whenever ownership != Claimed.
    const OPS: [ArbOp; 6] = [
        ArbOp::Claim,
        ArbOp::FenceP0,
        ArbOp::ExecP0,
        ArbOp::ExecP1,
        ArbOp::ExecP2,
        ArbOp::ExecP4,
    ];

    let arbiter = HardwareArbiter::new(ArbiterLimits::default());
    let mut executions = 0usize;

    for &o0 in &OPS {
        for &o1 in &OPS {
            for &o2 in &OPS {
                for &o3 in &OPS {
                    // Start each trace from a clean claimed state.
                    let mut last_epoch = arbiter.claim_ownership().expect("claim");
                    let mut claimed = true;

                    for op in [o0, o1, o2, o3] {
                        match op {
                            ArbOp::Claim => {
                                let ep = arbiter.claim_ownership().expect("claim");
                                assert!(
                                    ep >= last_epoch,
                                    "epoch must be monotonic: {ep} < {last_epoch}"
                                );
                                assert_eq!(arbiter.ownership(), OwnershipState::Claimed(ep));
                                last_epoch = ep;
                                claimed = true;
                            }
                            ArbOp::FenceP0 => {
                                let ep = arbiter.engage_p0_fence(OwnershipState::Fenced(0));
                                assert!(
                                    ep > last_epoch,
                                    "engage_p0_fence must strictly increment epoch"
                                );
                                assert_eq!(arbiter.ownership(), OwnershipState::Fenced(ep));
                                last_epoch = ep;
                                claimed = false;
                            }
                            ArbOp::ExecP0 => {
                                let ran = Arc::new(AtomicUsize::new(0));
                                let ran_c = Arc::clone(&ran);
                                let res = arbiter.execute_sync(
                                    HardwareDomain::Ec,
                                    ArbiterPriority::P0Safety,
                                    None,
                                    Duration::from_secs(2),
                                    move |tok| {
                                        assert!(!tok.is_cancelled());
                                        ran_c.fetch_add(1, Ordering::SeqCst);
                                    },
                                );
                                assert!(res.is_ok(), "P0 must execute even while fenced: {res:?}");
                                assert_eq!(ran.load(Ordering::SeqCst), 1);
                            }
                            ArbOp::ExecP1 | ArbOp::ExecP2 | ArbOp::ExecP4 => {
                                let pri = match op {
                                    ArbOp::ExecP1 => ArbiterPriority::P1ProfileTx,
                                    ArbOp::ExecP2 => ArbiterPriority::P2Interactive,
                                    ArbOp::ExecP4 => ArbiterPriority::P4Telemetry,
                                    _ => unreachable!(),
                                };
                                let ran = Arc::new(AtomicUsize::new(0));
                                let ran_c = Arc::clone(&ran);
                                let res = arbiter.execute_sync(
                                    HardwareDomain::Ec,
                                    pri,
                                    None,
                                    Duration::from_secs(2),
                                    move |tok| {
                                        assert!(!tok.is_cancelled());
                                        ran_c.fetch_add(1, Ordering::SeqCst);
                                    },
                                );
                                if claimed {
                                    assert!(
                                        res.is_ok(),
                                        "non-P0 must succeed when Claimed: {res:?}"
                                    );
                                    assert_eq!(ran.load(Ordering::SeqCst), 1);
                                } else {
                                    assert!(
                                        matches!(
                                            res,
                                            Err(ArbiterError::Fenced { .. })
                                                | Err(ArbiterError::CancelledBeforeStart)
                                        ),
                                        "non-P0 must be rejected when fenced: {res:?}"
                                    );
                                    assert_eq!(
                                        ran.load(Ordering::SeqCst),
                                        0,
                                        "fenced non-P0 closure must never execute"
                                    );
                                }
                            }
                        }
                    }
                    executions += 1;
                }
            }
        }
    }

    assert_eq!(executions, 1_296);

    // F-29 / F-02 / F-06 concurrent interleaving model check (supplements bounded sequential
    // traces above; still bounded and not a full TLC/Loom weak-memory proof):
    // 1. Verify P3Periodic and lifecycle_handoff under Claimed and Fenced states.
    arbiter
        .claim_ownership()
        .expect("reclaim before p3/handoff");
    let p3_ok = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P3Periodic,
        None,
        Duration::from_secs(2),
        |tok| !tok.is_cancelled(),
    );
    assert_eq!(p3_ok, Ok(true));
    let f_ep = arbiter.engage_p0_fence(OwnershipState::Fenced(0));
    assert!(arbiter.p0_latch_active());
    let handoff_ok =
        arbiter.execute_lifecycle_handoff(HardwareDomain::Ec, Duration::from_secs(2), |tok| {
            tok.issued_epoch()
        });
    assert_eq!(handoff_ok, Ok(f_ep));
    let p3_fenced = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P3Periodic,
        None,
        Duration::from_secs(2),
        |_| (),
    );
    assert!(matches!(
        p3_fenced,
        Err(ArbiterError::Fenced { .. }) | Err(ArbiterError::CancelledBeforeStart)
    ));

    // 2. Verify concurrent non-EC in_flight blocks claim_ownership() (F-02).
    //    (`PhysicalConflictSet` mutual exclusion is covered in `a1_rc001_arbiter_regressions.rs`.)
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arb.claim_ownership().expect("claim");
    let b_in = Arc::new(Barrier::new(2));
    let b_out = Arc::new(Barrier::new(2));
    let b_in_c = Arc::clone(&b_in);
    let b_out_c = Arc::clone(&b_out);
    let arb_c = Arc::clone(&arb);
    let bg = std::thread::spawn(move || {
        arb_c.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_| {
                b_in_c.wait();
                b_out_c.wait();
            },
        )
    });
    b_in.wait();
    let _ = arb.engage_p0_fence(OwnershipState::Fenced(0));
    assert!(matches!(
        arb.claim_ownership(),
        Err(ArbiterError::Fenced {
            domain: "sysfs_cpu",
            ..
        })
    ));
    b_out.wait();
    bg.join().expect("join").expect("sysfs_cpu ok");
    arb.claim_ownership()
        .expect("claim succeeds after quiescence");

    println!("MODEL1_ARBITER|bounded_seq_traces={executions}|depth=4|concurrent_checks=passed|violations=0");
}

// ============================================================================
// Model 2: Production StateStore Interleavings (Commit vs P4 Telemetry RYW)
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum StoreOp {
    CommitAt(u64),
    PatchP4 { start_ns: u64, sampled_gen: u64 },
}

#[test]
fn ha_plus_01_model2_state_store_ryw_monotonicity_exhaustive_traces() {
    // Exhaustive depth-4 operation sequences (6^4 = 1,296 executions) against real StateStore.
    const OPS: [StoreOp; 6] = [
        StoreOp::CommitAt(100),
        StoreOp::CommitAt(200),
        StoreOp::PatchP4 {
            start_ns: 50,
            sampled_gen: 0,
        },
        StoreOp::PatchP4 {
            start_ns: 100,
            sampled_gen: 1,
        },
        StoreOp::PatchP4 {
            start_ns: 150,
            sampled_gen: 0,
        },
        StoreOp::PatchP4 {
            start_ns: 250,
            sampled_gen: 2,
        },
    ];

    let mut executions = 0usize;
    for &o0 in &OPS {
        for &o1 in &OPS {
            for &o2 in &OPS {
                for &o3 in &OPS {
                    let store = StateStore::new(StateSnapshot::default());
                    let mut prev_rev = store.load().published_revision;
                    let mut prev_cgen = 0u64;
                    let mut prev_cat = 0u64;
                    let mut prev_tick_ns: Option<u64> = None;
                    let mut expected_brightness: Option<u8> = None;

                    for op in [o0, o1, o2, o3] {
                        match op {
                            StoreOp::CommitAt(ts) => {
                                let target_br = if ts == 100 { 75u8 } else { 85u8 };
                                let (rev, snap) = store.commit_transition(|st| {
                                    st.applied.committed_gen =
                                        st.applied.committed_gen.saturating_add(1);
                                    st.applied.committed_at_ns = st.applied.committed_at_ns.max(ts);
                                    st.observed.ec_live.display_brightness = Observation::verified(
                                        target_br,
                                        st.applied.committed_at_ns,
                                        "commit",
                                        st.applied.committed_gen,
                                    );
                                });
                                assert!(
                                    rev > prev_rev,
                                    "commit must strictly advance published_revision"
                                );
                                assert!(snap.applied.committed_gen > prev_cgen);
                                assert!(snap.applied.committed_at_ns >= prev_cat);
                                assert_eq!(
                                    snap.observed.ec_live.display_brightness.value(),
                                    Some(&target_br)
                                );
                                prev_rev = rev;
                                prev_cgen = snap.applied.committed_gen;
                                prev_cat = snap.applied.committed_at_ns;
                                expected_brightness = Some(target_br);
                            }
                            StoreOp::PatchP4 {
                                start_ns,
                                sampled_gen,
                            } => {
                                let out_of_order_tick =
                                    prev_tick_ns.is_some_and(|last| start_ns < last);
                                let stale_against_commit = ((prev_cgen > 0 || prev_cat > 0)
                                    && start_ns <= prev_cat)
                                    || sampled_gen < prev_cgen;
                                let out = store.patch_observed(
                                    start_ns,
                                    sampled_gen,
                                    false,
                                    |obs| {
                                        obs.thermal_safety = ThermalSafetyState::Warning;
                                    },
                                    |obs| {
                                        obs.ec_live.display_brightness =
                                            Observation::verified(40, start_ns, "p4", sampled_gen);
                                    },
                                );
                                let snap = store.load();
                                assert!(snap.published_revision >= prev_rev);
                                assert_eq!(snap.applied.committed_gen, prev_cgen);
                                assert_eq!(snap.applied.committed_at_ns, prev_cat);
                                if out_of_order_tick {
                                    assert!(
                                        matches!(out, TelemetryPatchOutcome::DiscardedCancelled),
                                        "out-of-order P4 tick must be DiscardedCancelled, got {out:?}"
                                    );
                                    assert_eq!(
                                        snap.observed.ec_live.display_brightness.value().copied(),
                                        expected_brightness
                                    );
                                } else if stale_against_commit {
                                    assert!(
                                        matches!(
                                            out,
                                            TelemetryPatchOutcome::PublishedSensorsOnly { .. }
                                        ),
                                        "stale P4 must publish sensors only, got {out:?}"
                                    );
                                    assert_eq!(
                                        snap.observed.ec_live.display_brightness.value().copied(),
                                        expected_brightness,
                                        "stale P4 must NOT overwrite managed ec_live fields"
                                    );
                                } else {
                                    assert!(
                                        matches!(out, TelemetryPatchOutcome::PublishedFull { .. }),
                                        "fresh P4 must publish full, got {out:?}"
                                    );
                                    expected_brightness = Some(40);
                                    assert_eq!(
                                        snap.observed.ec_live.display_brightness.value().copied(),
                                        Some(40)
                                    );
                                }
                                if !out_of_order_tick {
                                    prev_tick_ns =
                                        Some(prev_tick_ns.map_or(start_ns, |p| p.max(start_ns)));
                                }
                                prev_rev = snap.published_revision;
                            }
                        }
                    }
                    executions += 1;
                }
            }
        }
    }
    assert_eq!(executions, 1_296);
    println!("MODEL2_STATESTORE|executions={executions}|depth=4|violations=0");
}

// ============================================================================
// Model 3: Production LeaseManager Interleavings (Acquire/Revoke/Renew/Tick)
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum LeaseOp {
    AcquireUser,
    AcquireAuto,
    AcquireSafety,
    RevokeSession,
    RenewUser,
    AdvancePastTtl,
}

#[test]
fn ha_plus_01_model3_lease_manager_anti_resurrection_and_priority_exhaustive_traces() {
    // Exhaustive depth-4 sequences (6^4 = 1,296 executions) against production LeaseManager.
    const OPS: [LeaseOp; 6] = [
        LeaseOp::AcquireUser,
        LeaseOp::AcquireAuto,
        LeaseOp::AcquireSafety,
        LeaseOp::RevokeSession,
        LeaseOp::RenewUser,
        LeaseOp::AdvancePastTtl,
    ];

    let user_p = CallerPrincipal {
        quota_key: "uid:1000".into(),
        uid: Some(1000),
        pid: Some(100),
        transport_id: Some(":1.1".into()),
    };
    let core_p = CallerPrincipal::internal("safety");
    let user_auth = AuthContext {
        principal: user_p.clone(),
        trust_zone: TrustZone::Zone3UserSession,
        granted: PrivilegeLevel::Control,
    };
    let sess = SessionIdentity {
        connection_id: ":1.1".into(),
        generation: 1,
        principal: "uid:1000".into(),
    };

    let mut executions = 0usize;
    for &o0 in &OPS {
        for &o1 in &OPS {
            for &o2 in &OPS {
                for &o3 in &OPS {
                    let lm = LeaseManager::default();
                    let mut now = 1_000_000_000u64;
                    let mut session_revoked = false;
                    let mut safety_active = false;
                    let mut user_expires_at: Option<u64> = None;
                    let mut auto_expires_at: Option<u64> = None;
                    let mut last_user_lease: Option<u64> = None;

                    for op in [o0, o1, o2, o3] {
                        match op {
                            LeaseOp::AcquireUser => {
                                let res = lm.acquire(
                                    LeaseRequest {
                                        resource: LeaseResource::TempProfile,
                                        scope: LeaseScope::SessionBound,
                                        priority: LeasePriority::User,
                                        principal: user_p.clone(),
                                        session: Some(sess.clone()),
                                        ttl_ms: Some(100),
                                        revoke_on_power_state_change: true,
                                        is_active_console: true,
                                        payload: serde_json::json!({"profile_id": "u"}),
                                    },
                                    now,
                                );
                                if session_revoked {
                                    assert!(
                                        res.is_err(),
                                        "revoked session MUST NOT resurrect lease"
                                    );
                                } else {
                                    let h = res.expect("active session acquire must succeed");
                                    last_user_lease = Some(h.lease_id);
                                    user_expires_at = Some(now + 100 * 1_000_000);
                                }
                            }
                            LeaseOp::AcquireAuto => {
                                let h = lm
                                    .acquire(
                                        LeaseRequest {
                                            resource: LeaseResource::TempProfile,
                                            scope: LeaseScope::ExplicitOrProfileBound,
                                            priority: LeasePriority::Auto,
                                            principal: user_p.clone(),
                                            session: None,
                                            ttl_ms: Some(100),
                                            revoke_on_power_state_change: false,
                                            is_active_console: false,
                                            payload: serde_json::json!({"profile_id": "a"}),
                                        },
                                        now,
                                    )
                                    .unwrap();
                                auto_expires_at = Some(h.expires_at_awake_ns.unwrap());
                            }
                            LeaseOp::AcquireSafety => {
                                let _ = lm
                                    .acquire(
                                        LeaseRequest {
                                            resource: LeaseResource::TempProfile,
                                            scope: LeaseScope::ExplicitOrProfileBound,
                                            priority: LeasePriority::Safety,
                                            principal: core_p.clone(),
                                            session: None,
                                            ttl_ms: None,
                                            revoke_on_power_state_change: false,
                                            is_active_console: false,
                                            payload: serde_json::json!({"profile_id": "s"}),
                                        },
                                        now,
                                    )
                                    .unwrap();
                                safety_active = true;
                            }
                            LeaseOp::RevokeSession => {
                                let _ = lm.revoke_session(&sess);
                                session_revoked = true;
                                user_expires_at = None;
                            }
                            LeaseOp::RenewUser => {
                                if let Some(lid) = last_user_lease {
                                    let user_alive = !session_revoked
                                        && user_expires_at.is_some_and(|e| now < e);
                                    let r = lm.renew(lid, &user_auth, 100, now);
                                    if user_alive {
                                        let h = r.expect("active user lease renew must succeed");
                                        user_expires_at = Some(h.expires_at_awake_ns.unwrap());
                                    } else {
                                        assert!(
                                            r.is_err(),
                                            "revoked or expired user lease renew must fail"
                                        );
                                    }
                                }
                            }
                            LeaseOp::AdvancePastTtl => {
                                now += 200_000_000; // +200ms > 100ms TTL
                            }
                        }

                        // Full priority lattice invariant at every intermediate state:
                        // Safety > active User > active Auto > None.
                        let expected_pri = if safety_active {
                            Some(LeasePriority::Safety)
                        } else if !session_revoked && user_expires_at.is_some_and(|e| now < e) {
                            Some(LeasePriority::User)
                        } else if auto_expires_at.is_some_and(|e| now < e) {
                            Some(LeasePriority::Auto)
                        } else {
                            None
                        };
                        let actual_pri = lm
                            .effective_lease(&LeaseResource::TempProfile, now)
                            .map(|h| h.priority);
                        assert_eq!(actual_pri, expected_pri);
                    }
                    executions += 1;
                }
            }
        }
    }
    assert_eq!(executions, 1_296);
    println!("MODEL3_LEASE|executions={executions}|depth=4|violations=0");
}

// ============================================================================
// Model 4: Production ActionExecutor Idempotency At-Most-Once & FIFO Eviction Traces
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum IdemOp {
    ApplyKeyA,
    ConflictKeyA,
    ToggleReadOnly,
    FillEvictQuota,
}

#[test]
fn ha_plus_01_model4_idempotency_concurrency_at_most_once_bfs() {
    // Exhaustive depth-4 sequences (4^4 = 256 traces) directly against production ActionExecutor,
    // verifying at-most-once execution for key "kA", IdempotencyConflict on payload mismatch,
    // ReadOnlyPreview rejection even for cached replays, and FIFO eviction after quota overflow.
    const OPS: [IdemOp; 4] = [
        IdemOp::ApplyKeyA,
        IdemOp::ConflictKeyA,
        IdemOp::ToggleReadOnly,
        IdemOp::FillEvictQuota,
    ];

    let caller = CallerPrincipal {
        quota_key: "uid:1000".into(),
        uid: Some(1000),
        pid: Some(42),
        transport_id: Some(":1.42".into()),
    };
    let auth = AuthContext {
        principal: caller.clone(),
        trust_zone: TrustZone::Zone3UserSession,
        granted: PrivilegeLevel::Control,
    };

    let make_env = |key: String, percent: u8, corr: u64| ActionEnvelope {
        correlation_id: corr,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some(key),
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.42".into(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: None,
    };

    let mut executions = 0usize;
    for &o0 in &OPS {
        for &o1 in &OPS {
            for &o2 in &OPS {
                for &o3 in &OPS {
                    let store = Arc::new(StateStore::new(StateSnapshot::default()));
                    let leases = Arc::new(LeaseManager::default());
                    let bus = Arc::new(EventBus::new());
                    let clock = Arc::new(MockDeterministicClock::new(
                        [1u8; 16],
                        1_000_000_000,
                        1_000_000_000,
                        1_000_000_000,
                    ));
                    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
                    arbiter.claim_ownership().expect("claim");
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
                    struct CountingPort(AtomicUsize);
                    impl ActionHardwarePort for CountingPort {
                        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
                            self.0.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        }
                    }
                    let port = Arc::new(CountingPort(AtomicUsize::new(0)));
                    let exec = ActionExecutor::with_hardware_port(
                        Arc::clone(&store),
                        leases,
                        arbiter,
                        caps,
                        bus,
                        clock,
                        false,
                        port.clone(),
                    );

                    let mut read_only = false;
                    let mut ka_cached_percent: Option<u8> = None;
                    let mut ka_evicted = false;
                    let mut corr = 1u64;
                    let mut fill_batch = 0usize;
                    let mut expected_hw_calls = 0usize;

                    for op in [o0, o1, o2, o3] {
                        match op {
                            IdemOp::ApplyKeyA => {
                                let rev_before = store.load().published_revision;
                                let out = exec.execute(make_env("kA".into(), 50, corr));
                                corr += 1;
                                if read_only {
                                    assert!(matches!(
                                        out.outcome,
                                        ActionOutcome::Rejected(ref e)
                                            if e.code == ActionErrorCode::ReadOnlyPreview
                                    ));
                                    assert_eq!(store.load().published_revision, rev_before);
                                } else if ka_cached_percent == Some(50) {
                                    // Cached replay MUST NOT mutate StateStore or invoke hardware again (at-most-once).
                                    assert!(
                                        matches!(out.outcome, ActionOutcome::Applied { .. }),
                                        "got {:?}",
                                        out.outcome
                                    );
                                    assert_eq!(store.load().published_revision, rev_before);
                                } else if ka_cached_percent.is_some() || ka_evicted {
                                    assert!(matches!(
                                        out.outcome,
                                        ActionOutcome::Rejected(ref e)
                                            if e.code == ActionErrorCode::IdempotencyConflict
                                    ));
                                    assert_eq!(store.load().published_revision, rev_before);
                                } else {
                                    assert!(
                                        matches!(out.outcome, ActionOutcome::Applied { .. }),
                                        "got {:?}",
                                        out.outcome
                                    );
                                    assert!(store.load().published_revision > rev_before);
                                    ka_cached_percent = Some(50);
                                    expected_hw_calls += 1;
                                }
                            }
                            IdemOp::ConflictKeyA => {
                                let rev_before = store.load().published_revision;
                                let out = exec.execute(make_env("kA".into(), 70, corr));
                                corr += 1;
                                if read_only {
                                    assert!(matches!(
                                        out.outcome,
                                        ActionOutcome::Rejected(ref e)
                                            if e.code == ActionErrorCode::ReadOnlyPreview
                                    ));
                                } else if ka_cached_percent == Some(70) {
                                    assert!(
                                        matches!(out.outcome, ActionOutcome::Applied { .. }),
                                        "got {:?}",
                                        out.outcome
                                    );
                                    assert_eq!(store.load().published_revision, rev_before);
                                } else if ka_cached_percent.is_some() || ka_evicted {
                                    assert!(matches!(
                                        out.outcome,
                                        ActionOutcome::Rejected(ref e)
                                            if e.code == ActionErrorCode::IdempotencyConflict
                                    ));
                                    assert_eq!(store.load().published_revision, rev_before);
                                } else {
                                    assert!(
                                        matches!(out.outcome, ActionOutcome::Applied { .. }),
                                        "got {:?}",
                                        out.outcome
                                    );
                                    ka_cached_percent = Some(70);
                                    expected_hw_calls += 1;
                                }
                            }
                            IdemOp::ToggleReadOnly => {
                                read_only = !read_only;
                                exec.set_read_only_preview(read_only);
                            }
                            IdemOp::FillEvictQuota => {
                                if !read_only {
                                    fill_batch += 1;
                                    for i in 0..MAX_IDEMPOTENCY_PER_PRINCIPAL {
                                        let key = format!("ev-{fill_batch}-{i}");
                                        let out = exec.execute(make_env(key, 60, corr));
                                        corr += 1;
                                        assert!(matches!(
                                            out.outcome,
                                            ActionOutcome::Applied { .. }
                                        ));
                                        expected_hw_calls += 1;
                                    }
                                    if ka_cached_percent.is_some() {
                                        ka_evicted = true;
                                    }
                                    ka_cached_percent = None;
                                }
                            }
                        }
                        assert_eq!(
                            port.0.load(Ordering::SeqCst),
                            expected_hw_calls,
                            "CountingPort mismatch after op {op:?} in trace [{o0:?}, {o1:?}, {o2:?}, {o3:?}]"
                        );
                    }
                    executions += 1;
                }
            }
        }
    }
    assert_eq!(executions, 256);
    println!("MODEL4_IDEMPOTENCY|executions={executions}|depth=4|violations=0");
}

// ============================================================================
// Model 5: Production compute_tx_outcome over All Reachable 2-Step WriteState Pairs
// ============================================================================

#[test]
fn ha_plus_01_model5_two_step_tx_write_state_bfs() {
    // Exhaustive BFS over a 2-step transaction (op0, op1) moving along legal WriteState edges,
    // invoking production `compute_tx_outcome` on every reachable pair to verify C05 soundness.
    const ALL: [WriteState; 11] = [
        WriteState::NotStarted,
        WriteState::Dispatched,
        WriteState::ConfirmedApplied,
        WriteState::ConfirmedNotApplied,
        WriteState::OutcomeUnknown,
        WriteState::CompensationPending,
        WriteState::Compensated,
        WriteState::CompensationUnknown,
        WriteState::CompensationFailed,
        WriteState::CompensationConflict,
        WriteState::Superseded,
    ];

    let make_entry = |op_id: u64, state: WriteState| JournalEntry {
        op_id: OpId(op_id),
        resource: ResourceKey::new(format!("ec:r{op_id}")),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::Text("0".into()),
        target_value: ResourceValue::Text("1".into()),
        state,
    };

    let mut visited: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
    visited.insert((0, 0));
    queue.push_back((0, 0));

    let mut transitions = 0usize;
    while let Some((i0, i1)) = queue.pop_front() {
        let (s0, s1) = (ALL[i0], ALL[i1]);
        let entries = [make_entry(1, s0), make_entry(2, s1)];
        let outcome = compute_tx_outcome(&entries);

        // INVARIANT (C05): `TxOutcome::RolledBack` is returned ONLY when every entry allows
        // RolledBack (never on Dispatched, ConfirmedApplied, OutcomeUnknown, CompensationPending,
        // CompensationUnknown, CompensationFailed, or CompensationConflict).
        let both_allow_rb = s0.allows_rolled_back_outcome() && s1.allows_rolled_back_outcome();
        let all_committed =
            s0 == WriteState::ConfirmedApplied && s1 == WriteState::ConfirmedApplied;
        let has_compensated = s0 == WriteState::Compensated || s1 == WriteState::Compensated;
        let has_confirmed_not_applied =
            s0 == WriteState::ConfirmedNotApplied || s1 == WriteState::ConfirmedNotApplied;
        let has_superseded = s0 == WriteState::Superseded || s1 == WriteState::Superseded;
        if all_committed {
            assert_eq!(outcome, TxOutcome::Committed);
        } else if both_allow_rb {
            let expected = if has_superseded && !has_compensated {
                TxOutcome::PartiallyApplied
            } else if !has_compensated && !has_confirmed_not_applied {
                TxOutcome::Unknown
            } else {
                TxOutcome::RolledBack
            };
            assert_eq!(
                outcome, expected,
                "unexpected outcome for ({s0:?}, {s1:?}): got {outcome:?}, expected {expected:?}"
            );
        } else {
            let has_unknown_state = matches!(
                s0,
                WriteState::Dispatched
                    | WriteState::OutcomeUnknown
                    | WriteState::CompensationPending
                    | WriteState::CompensationUnknown
            ) || matches!(
                s1,
                WriteState::Dispatched
                    | WriteState::OutcomeUnknown
                    | WriteState::CompensationPending
                    | WriteState::CompensationUnknown
            );
            let expected = if has_unknown_state {
                TxOutcome::Unknown
            } else {
                TxOutcome::PartiallyApplied
            };
            assert_ne!(
                outcome,
                TxOutcome::RolledBack,
                "C05 violation: forbidden RolledBack for ({s0:?}, {s1:?})"
            );
            assert_ne!(
                outcome,
                TxOutcome::Committed,
                "C05 violation: forbidden Committed for ({s0:?}, {s1:?})"
            );
            assert_eq!(
                outcome, expected,
                "unexpected outcome for ({s0:?}, {s1:?}): got {outcome:?}, expected {expected:?}"
            );
        }

        for (j0, &n0) in ALL.iter().enumerate() {
            if s0.can_transition_to(n0) {
                transitions += 1;
                if visited.insert((j0, i1)) {
                    queue.push_back((j0, i1));
                }
            }
        }
        for (j1, &n1) in ALL.iter().enumerate() {
            if s1.can_transition_to(n1) {
                transitions += 1;
                if visited.insert((i0, j1)) {
                    queue.push_back((i0, j1));
                }
            }
        }
    }
    assert_eq!(visited.len(), 121); // All 11x11 pairs reachable from (NotStarted, NotStarted)
    println!(
        "MODEL5_TX_WRITESTATE|visited_states={}|transitions={}|violations=0",
        visited.len(),
        transitions
    );
}
