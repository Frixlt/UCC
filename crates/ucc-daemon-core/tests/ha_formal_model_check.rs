// SPDX-License-Identifier: GPL-3.0-or-later
//! HA-01: Deterministic Model & Property Checks against Production `ucc-daemon-core`
//! & `ucc-core` State Machines.
//!
//! Covers HA-01 properties `P1–P7` and `P11–P12` directly against production implementations
//! (no mocked shadow state machines):
//! - Exhaustive / bounded-grid checks: `P5` (`WriteState` 11×11 DAG & journal transition
//!   soundness), `P6` (`StateStore` RYW & stale-P4 grid), `P7` (`LeaseManager` priority lattice,
//!   anti-resurrection & expired-renew matrix).
//! - Scenario & concurrency checks: `P1–P2` (EC fencing, epoch monotonicity & P0 preemption),
//!   `P3–P4` (lifecycle M16 transition order), `P11–P12` (bounded P0 lane).
//!
//! Boundary: Rust property and bounded-grid tests here complement—and do not replace—full TLC
//! (`tla2tools.jar`) exhaustive state-space verification or `loom`/`stateright` weak-memory
//! interleaving exploration.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use ucc_contracts::{
    AuthContext, CallerPrincipal, JournalEntry, LeasePriority, LeaseRequest, LeaseResource,
    LeaseScope, LifecycleState, OpId, OwnershipState, PrivilegeLevel, ResourceKey, ResourceValue,
    SessionIdentity, TrustZone, WriteState,
};
use ucc_daemon_core::arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
};
use ucc_daemon_core::journal::TxJournal;
use ucc_daemon_core::lease::{LeaseError, LeaseManager, LeaseQuotas};
use ucc_daemon_core::lifecycle::{LifecycleCoordinator, P0SafetyHardwarePort};
use ucc_daemon_core::state::{
    StateSnapshot, StateStore, TelemetryPatchOutcome, ThermalSafetyState,
};

fn principal(key: &str, uid: Option<u32>, transport: Option<&str>) -> CallerPrincipal {
    CallerPrincipal {
        quota_key: key.to_string(),
        uid,
        pid: Some(1234),
        transport_id: transport.map(str::to_string),
    }
}

fn auth(zone: TrustZone, priv_lvl: PrivilegeLevel, p: CallerPrincipal) -> AuthContext {
    AuthContext {
        trust_zone: zone,
        granted: priv_lvl,
        principal: p,
    }
}

/// Property P1 & P2: Single-writer EC fencing, epoch monotonicity, and P0 priority preemption
/// over queued P1/P2 tasks (also kills HA-05 M01 & M03).
#[test]
fn ha01_p1_p2_fencing_epoch_monotonicity_and_p0_preemption() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let epoch0 = arbiter.claim_ownership().expect("claim ownership");
    assert!(epoch0 >= 1);

    // Hold the Ec worker on a barrier, enqueue P1 then P0, verify P0 runs strictly before P1.
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let s1 = Arc::clone(&started);
    let r1 = Arc::clone(&release);
    let arb_blocker = Arc::clone(&arbiter);
    let blocker = std::thread::spawn(move || {
        arb_blocker.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |tok| {
                assert!(!tok.is_cancelled());
                s1.wait();
                r1.wait();
                Ok::<_, ()>(())
            },
        )
    });
    started.wait();

    // Enqueue P1 first, then P0 while worker is busy.
    let arb_p1 = Arc::clone(&arbiter);
    let log_p1 = Arc::clone(&log);
    let t_p1 = std::thread::spawn(move || {
        arb_p1.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(2),
            move |_| {
                log_p1.lock().unwrap().push("P1");
                Ok::<_, ()>(())
            },
        )
    });

    // Deterministically wait until P1 is observed inside the Ec queue (bounded deadline).
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P1ProfileTx) < 1 {
        assert!(
            std::time::Instant::now() < wait_deadline,
            "timed out waiting for P1 to enqueue"
        );
        std::thread::yield_now();
    }

    let arb_p0 = Arc::clone(&arbiter);
    let log_p0 = Arc::clone(&log);
    let t_p0 = std::thread::spawn(move || {
        arb_p0.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_secs(2),
            move |_| {
                log_p0.lock().unwrap().push("P0");
                Ok::<_, ()>(())
            },
        )
    });

    // Deterministically wait until P0 is observed inside the Ec queue before releasing blocker.
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 1 {
        assert!(
            std::time::Instant::now() < wait_deadline,
            "timed out waiting for P0 to enqueue"
        );
        std::thread::yield_now();
    }
    release.wait();

    assert!(blocker.join().unwrap().is_ok());
    assert!(t_p0.join().unwrap().is_ok());
    let _ = t_p1.join().unwrap();

    let order = log.lock().unwrap().clone();
    assert_eq!(
        order,
        vec!["P0", "P1"],
        "P0 MUST dequeue and execute before queued P1 without prematurely cancelling P1; got {order:?}"
    );

    // Property P1 (also kills HA-05 M03): FencingToken captured on epoch E MUST report
    // is_cancelled() == true after engage_p0_fence() + claim_ownership() (epoch E+2, p0_latch cleared).
    let captured_tok = Arc::new(Mutex::new(None));
    let cap_clone = Arc::clone(&captured_tok);
    let s2 = Arc::new(Barrier::new(2));
    let r2 = Arc::new(Barrier::new(2));
    let s2c = Arc::clone(&s2);
    let r2c = Arc::clone(&r2);
    let arb_tok = Arc::clone(&arbiter);
    let tok_thread = std::thread::spawn(move || {
        arb_tok.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |tok| {
                *cap_clone.lock().unwrap() = Some(tok.clone());
                s2c.wait();
                r2c.wait();
                tok.is_cancelled()
            },
        )
    });
    s2.wait();
    let e_fence = arbiter.engage_p0_fence(OwnershipState::Fenced(99));
    assert!(e_fence > epoch0);
    // F-02 invariant: claim_ownership MUST refuse while any domain (including SysfsCpu) has an in-flight task.
    assert!(
        arbiter.claim_ownership().is_err(),
        "claim_ownership must fail while SysfsCpu task is still in-flight"
    );
    let tok_observed = captured_tok.lock().unwrap().clone().unwrap();
    assert!(
        tok_observed.is_cancelled(),
        "FencingToken must report cancelled immediately after engage_p0_fence"
    );
    r2.wait();
    assert!(tok_thread.join().unwrap().unwrap());
    let e_reclaim = arbiter
        .claim_ownership()
        .expect("reclaim ownership after all domains quiesce");
    assert!(e_reclaim > e_fence);
    // Even after re-claiming (OwnershipState::Claimed and p0_latch == false),
    // the old token's issued_epoch is stale and MUST remain cancelled.
    assert!(
        tok_observed.is_cancelled(),
        "stale FencingToken must remain cancelled after engage_p0_fence + claim_ownership"
    );
}

/// Property P5: Exhaustive 11-state `WriteState` DAG model check:
/// - Acyclicity (no state can reach itself in >= 1 edges)
/// - Terminal states have out-degree 0
/// - `allows_rolled_back_outcome()` matches exact C05 specification
/// - `TxJournal::replay_and_recover` rejects every illegal backwards/cross-branch transition
#[test]
fn ha01_p5_write_state_dag_exhaustive_and_journal_transition_soundness() {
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

    let mut reach = [[false; 11]; 11];
    for i in 0..11 {
        let mut out_deg = 0usize;
        for j in 0..11 {
            if ALL[i].can_transition_to(ALL[j]) {
                reach[i][j] = true;
                out_deg += 1;
            }
        }
        assert_eq!(
            ALL[i].is_terminal(),
            out_deg == 0,
            "is_terminal mismatch for {:?}",
            ALL[i]
        );
    }
    for k in 0..11 {
        for i in 0..11 {
            for j in 0..11 {
                if reach[i][k] && reach[k][j] {
                    reach[i][j] = true;
                }
            }
        }
    }
    for i in 0..11 {
        assert!(!reach[i][i], "cycle detected in WriteState at {:?}", ALL[i]);
    }
    for j in 1..11 {
        assert!(
            reach[0][j],
            "state {:?} is unreachable from NotStarted",
            ALL[j]
        );
    }
    for st in ALL {
        let expected_rb = matches!(
            st,
            WriteState::NotStarted
                | WriteState::ConfirmedNotApplied
                | WriteState::Compensated
                | WriteState::Superseded
        );
        assert_eq!(st.allows_rolled_back_outcome(), expected_rb);
    }

    // Verify TxJournal exhaustively rejects EVERY illegal backwards/cross-branch transition (i != j && !reach[i][j]).
    let dir = std::env::temp_dir().join(format!(
        "ucc_ha01_dag_journal_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mk = |state: WriteState| JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey::new("ec:tdp"),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::Text("35".to_string()),
        target_value: ResourceValue::Text("45".to_string()),
        state,
    };
    let mut checked_illegal = 0usize;
    for i in 0..11 {
        for j in 0..11 {
            if i == j || reach[i][j] {
                continue;
            }
            let jpath = dir.join(format!("tx_{i}_{j}.jsonl"));
            let journal = TxJournal::new(jpath);
            journal
                .append_durable_batch(1, &[mk(ALL[i]), mk(ALL[j])])
                .unwrap();
            let err = journal.replay_and_recover().expect_err(&format!(
                "illegal WriteState transition {:?} -> {:?} must fail closed",
                ALL[i], ALL[j]
            ));
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            checked_illegal += 1;
        }
    }
    assert!(checked_illegal > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Property P6: Exhaustive `StateStore` stale-P4 / RYW monotonicity check across all
/// relative orderings of `(committed_gen, committed_at_ns, sample_started_at_ns, sampled_gen)`.
#[test]
fn ha01_p6_state_store_ryw_and_stale_p4_exhaustive() {
    for prev_committed_gen in [0u64, 1, 2] {
        for prev_committed_at_ns in [0u64, 1_000] {
            for sample_started_at_ns in [0u64, 500, 1_000, 2_000] {
                for sampled_gen in [0u64, 1, 2] {
                    let store = StateStore::new(StateSnapshot::default());
                    if prev_committed_gen > 0 || prev_committed_at_ns > 0 {
                        store.commit_transition(|st| {
                            st.applied.committed_gen = prev_committed_gen;
                            st.applied.committed_at_ns = prev_committed_at_ns;
                            st.observed.ec_live.display_brightness =
                                ucc_daemon_core::state::Observation::verified(
                                    75,
                                    prev_committed_at_ns,
                                    "commit",
                                    prev_committed_gen,
                                );
                        });
                    }
                    let expected_stale = ((prev_committed_gen > 0 || prev_committed_at_ns > 0)
                        && sample_started_at_ns <= prev_committed_at_ns)
                        || sampled_gen < prev_committed_gen;

                    let outcome = store.patch_observed(
                        sample_started_at_ns,
                        sampled_gen,
                        false,
                        |obs| {
                            obs.thermal_safety = ThermalSafetyState::Warning;
                        },
                        |obs| {
                            obs.ec_live.display_brightness =
                                ucc_daemon_core::state::Observation::verified(
                                    40,
                                    sample_started_at_ns,
                                    "p4",
                                    sampled_gen,
                                );
                        },
                    );
                    let snap = store.load();
                    if expected_stale {
                        assert!(
                            matches!(outcome, TelemetryPatchOutcome::PublishedSensorsOnly { .. }),
                            "stale P4 must publish sensors only: prev_gen={prev_committed_gen} prev_at={prev_committed_at_ns} start={sample_started_at_ns} samp_gen={sampled_gen}, got {outcome:?}"
                        );
                        assert_eq!(
                            snap.observed.ec_live.display_brightness.value(),
                            Some(&75),
                            "stale P4 must not overwrite managed ec_live fields"
                        );
                    } else {
                        assert!(
                            matches!(outcome, TelemetryPatchOutcome::PublishedFull { .. }),
                            "fresh P4 must publish full: prev_gen={prev_committed_gen} prev_at={prev_committed_at_ns} start={sample_started_at_ns} samp_gen={sampled_gen}"
                        );
                        assert_eq!(
                            snap.observed.ec_live.display_brightness.value(),
                            Some(&40),
                            "fresh P4 must update managed ec_live fields"
                        );
                    }
                }
            }
        }
    }
}

/// Property P7: Exhaustive `LeaseManager` priority lattice, anti-resurrection, and
/// expired-lease `renew()` rejection (also kills HA-05 M20).
#[test]
fn ha01_p7_lease_priority_lattice_anti_resurrection_and_expired_renew() {
    let lm = LeaseManager::new(LeaseQuotas::default());
    let user_p = principal("uid:1000", Some(1000), Some(":1.10"));
    let auto_p = principal("ext:auto", Some(1000), Some(":1.11"));
    let core_p = principal("internal:safety", Some(0), None);
    let sess = SessionIdentity {
        connection_id: ":1.10".into(),
        generation: 42,
        principal: user_p.quota_key.clone(),
    };

    let priorities = [
        LeasePriority::Plugin,
        LeasePriority::Auto,
        LeasePriority::User,
        LeasePriority::HardwareKey,
        LeasePriority::Safety,
    ];
    for w in priorities.windows(2) {
        assert!(w[0] < w[1]);
    }

    let _l_auto = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Auto,
                principal: auto_p,
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "auto"}),
            },
            1_000_000_000,
        )
        .unwrap();
    let l_user = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: user_p.clone(),
                session: Some(sess.clone()),
                ttl_ms: Some(100),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "user"}),
            },
            1_000_000_000,
        )
        .unwrap();
    assert_eq!(
        lm.effective_lease(&LeaseResource::TempProfile, 1_000_000_000)
            .unwrap()
            .lease_id,
        l_user.lease_id
    );

    // HA-05 M20 killer: attempting to renew l_user at exact expiry (t = 1_100_000_000) MUST fail NotFound.
    let user_auth = auth(
        TrustZone::Zone3UserSession,
        PrivilegeLevel::Control,
        user_p.clone(),
    );
    let renew_err = lm
        .renew(l_user.lease_id, &user_auth, 500, 1_100_000_000)
        .expect_err("renewing an expired lease must fail with NotFound");
    assert!(matches!(renew_err, LeaseError::NotFound { .. }));

    // Anti-resurrection: after revoking session, re-acquiring on same session MUST fail.
    let _ = lm.revoke_session(&sess);
    let res_err = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: user_p,
                session: Some(sess),
                ttl_ms: Some(500),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "zombie"}),
            },
            1_200_000_001,
        )
        .expect_err("revoked session must never resurrect a lease");
    assert!(matches!(res_err, LeaseError::SessionRevoked { .. }));

    // Safety lease overrides Auto.
    let l_safety = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core_p,
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "safety"}),
            },
            1_300_000_000,
        )
        .unwrap();
    assert_eq!(
        lm.effective_lease(&LeaseResource::TempProfile, 1_300_000_000)
            .unwrap()
            .lease_id,
        l_safety.lease_id
    );
}

struct RecordingP0Port {
    steps: Mutex<Vec<&'static str>>,
}

impl P0SafetyHardwarePort for RecordingP0Port {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        self.steps.lock().unwrap().push("set_pwup");
        Ok(())
    }
    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        self.steps.lock().unwrap().push("set_mode_enable");
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        self.steps.lock().unwrap().push("set_fans_auto");
        Ok(())
    }
}

/// Property P3, P4, P11 & P12: Lifecycle & Ownership transitions, M16 shutdown order,
/// and bounded P0 queue (`ArbiterLimits::p0_limit`).
#[test]
fn ha01_p3_p4_p11_p12_lifecycle_m16_order_and_bounded_p0_lane() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let port = Arc::new(RecordingP0Port {
        steps: Mutex::new(Vec::new()),
    });
    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(200),
    );
    lc.mark_running(false).expect("mark running");
    assert_eq!(store.load().observed.lifecycle, LifecycleState::Running);
    assert!(matches!(arbiter.ownership(), OwnershipState::Claimed(_)));

    let report = lc.shutdown(Arc::clone(&port));
    assert!(report.fans_auto_ok);
    assert_eq!(store.load().observed.lifecycle, LifecycleState::Stopped);
    assert_eq!(
        *port.steps.lock().unwrap(),
        vec!["set_pwup", "set_mode_enable", "set_fans_auto"]
    );

    // Property P12: Bounded P0 lane rejects overflow with QueueFull rather than OOMing.
    let lim = ArbiterLimits {
        p0_limit: 2,
        ..ArbiterLimits::default()
    };
    let bounded_arb = Arc::new(HardwareArbiter::new(lim));
    bounded_arb.claim_ownership().expect("claim");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let e_c = Arc::clone(&entered);
    let r_c = Arc::clone(&release);
    let arb_hold = Arc::clone(&bounded_arb);
    let hold_thr = std::thread::spawn(move || {
        arb_hold.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_secs(2),
            move |_| {
                e_c.wait();
                r_c.wait();
                Ok::<_, ()>(())
            },
        )
    });
    entered.wait();

    let queued_count = Arc::new(AtomicUsize::new(0));
    let mut waiters = Vec::new();
    for _ in 0..2 {
        let a = Arc::clone(&bounded_arb);
        let qc = Arc::clone(&queued_count);
        waiters.push(std::thread::spawn(move || {
            qc.fetch_add(1, Ordering::Release);
            a.execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P0Safety,
                None,
                Duration::from_secs(2),
                |_| Ok::<_, ()>(()),
            )
        }));
    }
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while queued_count.load(Ordering::Acquire) < 2
        || bounded_arb.queued_len(HardwareDomain::SysfsDevice, ArbiterPriority::P0Safety) < 2
    {
        assert!(
            std::time::Instant::now() < wait_deadline,
            "timed out waiting for 2 P0 tasks to enqueue"
        );
        std::thread::yield_now();
    }

    let overflow = bounded_arb.execute_sync(
        HardwareDomain::SysfsDevice,
        ArbiterPriority::P0Safety,
        None,
        Duration::from_millis(200),
        |_| Ok::<_, ()>(()),
    );
    assert!(
        matches!(
            overflow,
            Err(ArbiterError::QueueFull {
                priority: ArbiterPriority::P0Safety,
                ..
            })
        ),
        "expected bounded P0 QueueFull, got {overflow:?}"
    );

    release.wait();
    assert!(hold_thr.join().unwrap().is_ok());
    for w in waiters {
        assert!(w.join().unwrap().is_ok());
    }

    let domains: BTreeSet<u8> = HardwareDomain::ALL.iter().map(|d| *d as u8).collect();
    assert_eq!(domains.len(), 6);
}
