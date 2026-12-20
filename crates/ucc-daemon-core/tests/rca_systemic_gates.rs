// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave RCA Systemic Gates (`A1-RC-001`, `A1-RC-002`).

mod common;
use common::BoundedBarrier as Barrier;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ucc_core::execution::{JournalEntry, OpId, ResourceKey, ResourceValue, WriteState};
use ucc_daemon_core::arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
};
use ucc_daemon_core::journal::TxJournal;
use ucc_daemon_core::journal_guard::{ensure_parent_dir_durable, JournalTransactionGuard};
use ucc_daemon_core::lifecycle::{LifecycleCoordinator, P0SafetyHardwarePort};
use ucc_daemon_core::state::{StateSnapshot, StateStore};

struct ReleaseOnDrop(Option<Arc<Barrier>>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(b) = self.0.take() {
            b.release_best_effort();
        }
    }
}

fn entry(op: u64, res: &str, rev: u64, state: WriteState) -> JournalEntry {
    JournalEntry {
        op_id: OpId(op),
        resource: ResourceKey::new(res),
        expected_resource_rev: rev,
        baseline_value: ResourceValue::Text("base".into()),
        target_value: ResourceValue::Text("target".into()),
        state,
    }
}

/// A1-RC-002: Rejects resource/rev identity mutation even on a legal WriteState transition,
/// rejects unrelated-resource coverage of unresolved tx, and verifies shared JournalTransactionGuard.
#[test]
fn a1_rc_002_immutable_op_identity_and_shared_journal_guard() {
    // 1. Valid WriteState transition (Dispatched -> ConfirmedApplied) that mutates resource identity MUST fail replay.
    let tmp1 = tempfile::TempDir::new().unwrap();
    let j1 = TxJournal::new(tmp1.path().join("tx.jsonl"));
    j1.append_durable_batch(1, &[entry(1, "ec:tdp", 1, WriteState::Dispatched)])
        .unwrap();
    j1.append_durable_batch(1, &[entry(1, "ec:fan", 1, WriteState::ConfirmedApplied)])
        .unwrap();
    let err = j1
        .replay_and_recover()
        .expect_err("mutating resource identity on same (tx_id, op_id) must fail closed");
    assert!(
        err.to_string().contains("immutable op identity changed"),
        "unexpected error: {err}"
    );

    // 2. Valid WriteState transition that mutates expected_resource_rev MUST also fail replay.
    let tmp2 = tempfile::TempDir::new().unwrap();
    let j2 = TxJournal::new(tmp2.path().join("tx.jsonl"));
    j2.append_durable_batch(1, &[entry(1, "ec:tdp", 1, WriteState::Dispatched)])
        .unwrap();
    j2.append_durable_batch(1, &[entry(1, "ec:tdp", 2, WriteState::ConfirmedApplied)])
        .unwrap();
    assert!(
        j2.replay_and_recover().is_err(),
        "mutating expected_resource_rev on same (tx_id, op_id) must fail closed"
    );

    // 3. Unrelated-resource Committed tx MUST NOT cover an earlier unresolved tx,
    //    while a matching-resource Committed tx DOES cover it.
    let tmp3 = tempfile::TempDir::new().unwrap();
    let j3 = TxJournal::new(tmp3.path().join("tx.jsonl"));
    j3.append_durable_batch(1, &[entry(1, "ec:tdp", 1, WriteState::OutcomeUnknown)])
        .unwrap();
    j3.append_durable_batch(2, &[entry(1, "ec:led", 1, WriteState::ConfirmedApplied)])
        .unwrap();
    let rep_unrelated = j3.replay_and_recover().unwrap();
    assert_eq!(
        rep_unrelated.unresolved_tx_ids,
        vec![1],
        "unrelated resource commit must NOT clear unresolved tx 1"
    );
    j3.append_durable_batch(3, &[entry(1, "ec:tdp", 2, WriteState::ConfirmedApplied)])
        .unwrap();
    let rep_covered = j3.replay_and_recover().unwrap();
    assert!(
        rep_covered.unresolved_tx_ids.is_empty(),
        "matching resource commit must cover unresolved tx 1"
    );

    // 4. Shared JournalTransactionGuard: clean lifecycle + unfinished drop leaves unresolved intent.
    let tmp4 = tempfile::TempDir::new().unwrap();
    let nested = tmp4.path().join("sub").join("tx.jsonl");
    ensure_parent_dir_durable(&nested).unwrap();
    let j4 = TxJournal::new(nested.clone());
    {
        let mut g = JournalTransactionGuard::begin(
            &j4,
            10,
            vec![entry(1, "ec:tdp", 1, WriteState::NotStarted)],
        )
        .unwrap();
        g.mark_dispatched().unwrap();
        assert!(g.is_dispatched());
        // Reject mutating identity in finish()
        let bad_finish = JournalTransactionGuard::begin(
            &j4,
            11,
            vec![entry(1, "ec:fan", 1, WriteState::NotStarted)],
        )
        .unwrap();
        assert!(bad_finish
            .finish(&[entry(1, "ec:tdp", 1, WriteState::ConfirmedApplied)])
            .is_err());
        g.finish_all_with_state(WriteState::ConfirmedApplied)
            .unwrap();
    }
    // Unfinished tx 11 (failed finish + dropped) remains unresolved fail-closed on restart.
    let rep4 = j4.replay_and_recover().unwrap();
    assert_eq!(rep4.unresolved_tx_ids, vec![11]);

    // Torn tail appended after valid records is truncated cleanly without losing tx 11 unresolved state.
    {
        let mut f = OpenOptions::new().append(true).open(&nested).unwrap();
        f.write_all(b"{\"schema_version\":1,\"tx_id\":99,\"torn")
            .unwrap();
        f.sync_all().unwrap();
    }
    let rep4_torn = j4.replay_and_recover().unwrap();
    assert!(rep4_torn.truncated_torn_tail);
    assert_eq!(rep4_torn.unresolved_tx_ids, vec![11]);
}

/// A1-RC-001: Dedicated lifecycle_handoff reserve slot succeeds even when ordinary P0 queue is
/// 100% saturated with CURRENT-epoch tasks, and claim_ownership() refuses reclaim before retire.
#[test]
fn a1_rc_001_dedicated_lifecycle_handoff_reserve_and_no_reclaim_before_retire() {
    struct SimpleP0Port {
        steps: Mutex<Vec<&'static str>>,
    }
    impl P0SafetyHardwarePort for SimpleP0Port {
        fn set_pwup(&self, _e: bool, _l: u8) -> Result<(), String> {
            self.steps.lock().unwrap().push("set_pwup");
            Ok(())
        }
        fn set_mode_enable(&self, _e: bool) -> Result<(), String> {
            self.steps.lock().unwrap().push("set_mode_enable");
            Ok(())
        }
        fn set_fans_auto(&self) -> Result<(), String> {
            self.steps.lock().unwrap().push("set_fans_auto");
            Ok(())
        }
    }

    let limits = ArbiterLimits {
        p0_limit: 2,
        ..ArbiterLimits::default()
    };
    let arbiter = Arc::new(HardwareArbiter::new(limits));
    arbiter.claim_ownership().expect("initial claim");

    // 1. Block EC worker with an in-flight physical writer and verify NO reclaim before retire.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let e_c = Arc::clone(&entered);
    let r_c = Arc::clone(&release);
    let a_hold = Arc::clone(&arbiter);
    let hold_thr = std::thread::spawn(move || {
        a_hold.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(5),
            move |_| {
                e_c.wait();
                r_c.wait();
            },
        )
    });
    entered.wait();
    let mut release_guard = ReleaseOnDrop(Some(Arc::clone(&release)));

    // Engage fence while physical EC writer is still in flight -> claim_ownership MUST fail (no reclaim before retire).
    let _fenced_ep = arbiter.engage_p0_fence(ucc_contracts::OwnershipState::Fenced(0));
    let reclaim_while_in_flight = arbiter.claim_ownership();
    assert!(
        matches!(reclaim_while_in_flight, Err(ArbiterError::Fenced { .. })),
        "claim_ownership MUST refuse reclaim while prior EC writer has not retired, got {reclaim_while_in_flight:?}"
    );

    // 2. Fill ordinary P0 queue to 100% capacity with CURRENT-epoch ordinary P0 tasks.
    let mut p0_threads = Vec::new();
    for _ in 0..2 {
        let a = Arc::clone(&arbiter);
        p0_threads.push(std::thread::spawn(move || {
            a.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P0Safety,
                None,
                Duration::from_secs(2),
                |_| (),
            )
        }));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 2 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }

    // Ordinary 3rd P0 MUST fail with QueueFull (same epoch -> cannot evict current-epoch P0).
    let overflow = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P0Safety,
        None,
        Duration::from_millis(200),
        |_| (),
    );
    assert!(matches!(
        overflow,
        Err(ArbiterError::QueueFull {
            priority: ArbiterPriority::P0Safety,
            ..
        })
    ));

    // Dedicated lifecycle_handoff MUST succeed even while ordinary P0 is 100% full with current-epoch tasks!
    let handoff_ran_first = Arc::new(AtomicBool::new(false));
    let hrf_c = Arc::clone(&handoff_ran_first);
    let a_ho = Arc::clone(&arbiter);
    let ho_thr = std::thread::spawn(move || {
        a_ho.execute_lifecycle_handoff(HardwareDomain::Ec, Duration::from_secs(2), move |_| {
            hrf_c.store(true, Ordering::SeqCst);
            42u32
        })
    });
    let deadline2 = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 3 {
        assert!(std::time::Instant::now() < deadline2);
        std::thread::yield_now();
    }

    // Release the blocking EC writer so lifecycle_handoff runs and worker retires.
    if let Some(b) = release_guard.0.take() {
        b.wait();
    }
    let _ = hold_thr.join().unwrap();
    assert_eq!(ho_thr.join().unwrap(), Ok(42));
    assert!(handoff_ran_first.load(Ordering::SeqCst));
    for t in p0_threads {
        assert!(t.join().unwrap().is_ok());
    }

    // Once prior EC writer has retired, claim_ownership succeeds cleanly and LifecycleCoordinator::shutdown works.
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc = LifecycleCoordinator::new(Arc::clone(&arbiter), store, Duration::from_millis(500));
    lc.mark_running(false).expect("claim after retire succeeds");
    let port = Arc::new(SimpleP0Port {
        steps: Mutex::new(Vec::new()),
    });
    let rep = lc.shutdown(Arc::clone(&port));
    assert!(rep.all_ok());
    assert_eq!(
        *port.steps.lock().unwrap(),
        vec!["set_pwup", "set_mode_enable", "set_fans_auto"]
    );
}

/// W1-20 (R3-03): `JournalTransactionGuard::finish` and `finish_all_with_state` must reject
/// non-terminal states (`WriteState::NotStarted | WriteState::Dispatched`) with
/// `io::ErrorKind::InvalidInput` before writing to the journal.
#[test]
fn w1_20_journal_transaction_guard_finish_rejects_non_terminal_states() {
    let tmp = tempfile::TempDir::new().unwrap();
    let jpath = tmp.path().join("w1_20.jsonl");
    let journal = TxJournal::new(&jpath);

    let g1 = JournalTransactionGuard::begin(
        &journal,
        101,
        vec![entry(1, "ec:tdp", 1, WriteState::NotStarted)],
    )
    .unwrap();
    let len_after_begin_1 = std::fs::metadata(&jpath).unwrap().len();
    let err_ns = g1
        .finish(&[entry(1, "ec:tdp", 1, WriteState::NotStarted)])
        .expect_err("finish(NotStarted) must be rejected");
    assert_eq!(err_ns.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        std::fs::metadata(&jpath).unwrap().len(),
        len_after_begin_1,
        "rejected finish(NotStarted) must not append to journal"
    );

    let mut g2 = JournalTransactionGuard::begin(
        &journal,
        102,
        vec![entry(1, "ec:fan", 1, WriteState::NotStarted)],
    )
    .unwrap();
    g2.mark_dispatched().unwrap();
    let len_after_dispatched_2 = std::fs::metadata(&jpath).unwrap().len();
    let err_disp = g2
        .finish_all_with_state(WriteState::Dispatched)
        .expect_err("finish_all_with_state(Dispatched) must be rejected");
    assert_eq!(err_disp.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        std::fs::metadata(&jpath).unwrap().len(),
        len_after_dispatched_2,
        "rejected finish_all_with_state(Dispatched) must not append to journal"
    );

    let rep = journal.replay_and_recover().unwrap();
    assert_eq!(rep.unresolved_tx_ids, vec![101, 102]);
}

/// Zone 4 P3 regression: zero direct `Instant::now(` or `SystemTime::now(` in production
/// `crates/ucc-daemon-core/src/*.rs` (before `#[cfg(test)]`), and deterministic timeout in
/// `HardwareArbiter::wait_quiescent_until_with_clock`.
#[test]
fn clock_hygiene_zero_wall_clock_calls_and_deterministic_quiescence() {
    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(&src_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let prod = text.split("#[cfg(test)]").next().unwrap_or(&text);
        assert!(
            !prod.contains("Instant::now("),
            "production file {} must not call Instant::now()",
            path.display()
        );
        assert!(
            !prod.contains("SystemTime::now("),
            "production file {} must not call SystemTime::now()",
            path.display()
        );
    }

    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim ownership");
    let clock = ucc_core::clock::MockDeterministicClock::default();
    let entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let entered_c = Arc::clone(&entered);
    let release_c = Arc::clone(&release);
    let arbiter_bg = Arc::clone(&arbiter);
    let bg = std::thread::spawn(move || {
        arbiter_bg.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(5),
            move |_tok| {
                {
                    let mut e = entered_c.0.lock().unwrap();
                    *e = true;
                    entered_c.1.notify_all();
                }
                let mut r = release_c.0.lock().unwrap();
                while !*r {
                    r = release_c.1.wait(r).unwrap();
                }
            },
        )
    });
    {
        let mut e = entered.0.lock().unwrap();
        while !*e {
            e = entered.1.wait(e).unwrap();
        }
    }

    let mut ticks = 0u32;
    let quiescent =
        arbiter.wait_quiescent_until_with_clock(Duration::from_secs(60), &clock, || {
            ticks += 1;
            if ticks >= 2 {
                clock.advance_awake(Duration::from_secs(60));
            }
            false
        });
    assert!(
        !quiescent,
        "wait_quiescent_until_with_clock must return false immediately once MockDeterministicClock reaches deadline"
    );

    {
        let mut r = release.0.lock().unwrap();
        *r = true;
        release.1.notify_all();
    }
    let _ = bg.join().unwrap();
    assert!(arbiter.wait_quiescent_until_with_clock(Duration::from_secs(5), &clock, || false));
}
