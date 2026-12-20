// SPDX-License-Identifier: GPL-3.0-or-later
//! Loom concurrency model (and `std::thread` offline stress model) for `HardwareArbiter`
//! single-`AtomicU64` `(OwnershipState, p0_latch, epoch)` fencing (`A1-RC-001`, `F-02`, `W4-05`).
//!
//! Imports the real production `pack_ownership_epoch`, `unpack_ownership_epoch`, and `EPOCH_MASK`
//! helpers from `ucc_daemon_core::arbiter` and mirrors the real `HardwareArbiter` lock/atomic
//! protocol (`ownership_tx: Mutex<()>` + `load(SeqCst)`/`store(SeqCst)`, cross-thread
//! `p0_pending`, and the `F-02` `in_flight` quiescence boundary).
//!
//! Note on `loom` dependency (`W4-05`):
//! `loom` is an optional external dependency intended for online / CI verification runs with
//! `--cfg loom` (it is intentionally omitted from the offline workspace `Cargo.toml`/`Cargo.lock`
//! so `--locked --offline` builds stay hermetic). In an online/CI environment with `loom`
//! enabled:
//! ```bash
//! RUSTFLAGS="--cfg loom" cargo test -p ucc-daemon-core --test loom_arbiter_fencing
//! ```
//! In offline workspace mode (`#[cfg(not(loom))]`), the exact same concurrent interleaving
//! assertions run as a repeated `std::thread` stress model against `std::sync` primitives.

#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(loom)]
use loom::sync::{Arc, Condvar, Mutex};
#[cfg(loom)]
use loom::thread;

#[cfg(not(loom))]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(loom))]
use std::sync::{Arc, Condvar, Mutex};
#[cfg(not(loom))]
use std::thread;

use ucc_contracts::OwnershipState;
use ucc_daemon_core::arbiter::{pack_ownership_epoch, unpack_ownership_epoch, EPOCH_MASK};

/// Mirrors `HardwareArbiter::engage_p0_fence`: serializes transitions under `ownership_tx`,
/// loads and stores `ownership_epoch` with `Ordering::SeqCst`, and fails closed at `EPOCH_MASK`.
fn engage_p0_fence(ownership_tx: &Mutex<()>, word: &AtomicU64, target_revoking: bool) -> u64 {
    let _tx = ownership_tx.lock().unwrap_or_else(|e| e.into_inner());
    let (_ownership, _latch, epoch) = unpack_ownership_epoch(word.load(Ordering::SeqCst));
    if epoch >= EPOCH_MASK {
        word.store(
            pack_ownership_epoch(OwnershipState::Fenced(EPOCH_MASK), true, EPOCH_MASK),
            Ordering::SeqCst,
        );
        return EPOCH_MASK;
    }
    let next_epoch = epoch + 1;
    let next_own = if target_revoking {
        OwnershipState::Revoking(next_epoch)
    } else {
        OwnershipState::Fenced(next_epoch)
    };
    word.store(
        pack_ownership_epoch(next_own, true, next_epoch),
        Ordering::SeqCst,
    );
    next_epoch
}

/// Checks whether a normal P1..P4 task carrying `expected_epoch` may execute under the
/// real `HardwareArbiter` fencing protocol: `OwnershipState::Claimed(_)`, `!p0_latch`,
/// `epoch == expected_epoch`, and `p0_pending == 0`.
fn non_p0_admitted(word: &AtomicU64, p0_pending: &AtomicUsize, expected_epoch: u64) -> bool {
    let (ownership, p0_latch, epoch) = unpack_ownership_epoch(word.load(Ordering::Acquire));
    matches!(ownership, OwnershipState::Claimed(_))
        && !p0_latch
        && epoch == expected_epoch
        && p0_pending.load(Ordering::Acquire) == 0
}

fn run_p0_vs_p2_fencing_scenario(target_revoking: bool) {
    let ownership_tx = Arc::new(Mutex::new(()));
    let word = Arc::new(AtomicU64::new(pack_ownership_epoch(
        OwnershipState::Claimed(1),
        false,
        1,
    )));
    let p0_pending = Arc::new(AtomicUsize::new(0));
    let tx1 = Arc::clone(&ownership_tx);
    let w1 = Arc::clone(&word);
    let w2 = Arc::clone(&word);
    let p2_pending = Arc::clone(&p0_pending);

    let p0 = thread::spawn(move || engage_p0_fence(&tx1, &w1, target_revoking));
    let p2 = thread::spawn(move || {
        let admitted_before = non_p0_admitted(&w2, &p2_pending, 1);
        let (own_after, latch_after, epoch_after) =
            unpack_ownership_epoch(w2.load(Ordering::SeqCst));
        (admitted_before, own_after, latch_after, epoch_after)
    });

    let fenced_epoch = p0.join().expect("p0 thread");
    let (admitted_before, own_after, latch_after, epoch_after) = p2.join().expect("p2 thread");

    let expected_own = if target_revoking {
        OwnershipState::Revoking(2)
    } else {
        OwnershipState::Fenced(2)
    };

    assert_eq!(fenced_epoch, 2);
    // Final state must ALWAYS be Fenced/Revoking with p0_latch=true and epoch=2 (never split-brain).
    let (final_own, final_latch, final_epoch) = unpack_ownership_epoch(word.load(Ordering::SeqCst));
    assert_eq!(final_own, expected_own);
    assert!(final_latch);
    assert_eq!(final_epoch, 2);

    // Causal monotonicity + no split-brain between P2's initial admission check and follow-up load:
    if !admitted_before {
        assert_eq!(
            epoch_after, 2,
            "once P2 observes fenced state, subsequent load must not regress to epoch 1"
        );
        assert_eq!(own_after, expected_own);
        assert!(latch_after);
    }
    if epoch_after == 1 {
        assert!(
            admitted_before,
            "follow-up load observed epoch 1, so earlier P2 admission must have succeeded"
        );
        assert_eq!(own_after, OwnershipState::Claimed(1));
        assert!(!latch_after);
    } else {
        assert_eq!(epoch_after, 2);
        assert_eq!(own_after, expected_own);
        assert!(latch_after);
    }

    assert!(!non_p0_admitted(&word, &p0_pending, 1));
}

fn run_concurrent_p0_fences_monotonic_epoch_scenario() {
    let ownership_tx = Arc::new(Mutex::new(()));
    let word = Arc::new(AtomicU64::new(pack_ownership_epoch(
        OwnershipState::Free,
        false,
        1,
    )));
    let tx1 = Arc::clone(&ownership_tx);
    let tx2 = Arc::clone(&ownership_tx);
    let w1 = Arc::clone(&word);
    let w2 = Arc::clone(&word);

    let t1 = thread::spawn(move || engage_p0_fence(&tx1, &w1, false));
    let t2 = thread::spawn(move || engage_p0_fence(&tx2, &w2, false));

    let e1 = t1.join().expect("t1");
    let e2 = t2.join().expect("t2");

    assert_ne!(e1, e2, "concurrent P0 fences must issue distinct epochs");
    assert_eq!(e1.min(e2), 2);
    assert_eq!(e1.max(e2), 3);
    let (own, latch, epoch) = unpack_ownership_epoch(word.load(Ordering::SeqCst));
    assert_eq!(own, OwnershipState::Fenced(3));
    assert!(latch);
    assert_eq!(epoch, 3);
}

/// Models cross-thread `p0_pending` (`enqueue` thread increments under `ownership_tx` + `queue`,
/// `worker` thread pops, sets `in_flight = true`, executes, and decrements `p0_pending`) racing
/// against a concurrent P2 admission check (`W4-05`).
fn run_cross_thread_p0_pending_and_fence_vs_p2_scenario(target_revoking: bool) {
    let ownership_tx = Arc::new(Mutex::new(()));
    let queue_len = Arc::new((Mutex::new(0usize), Condvar::new()));
    let word = Arc::new(AtomicU64::new(pack_ownership_epoch(
        OwnershipState::Claimed(1),
        false,
        1,
    )));
    let p0_pending = Arc::new(AtomicUsize::new(0));
    let in_flight = Arc::new(AtomicBool::new(false));

    let tx_enq = Arc::clone(&ownership_tx);
    let q_enq = Arc::clone(&queue_len);
    let w_enq = Arc::clone(&word);
    let pend_enq = Arc::clone(&p0_pending);

    let q_wrk = Arc::clone(&queue_len);
    let pend_wrk = Arc::clone(&p0_pending);
    let if_wrk = Arc::clone(&in_flight);

    let w_p2 = Arc::clone(&word);
    let pend_p2 = Arc::clone(&p0_pending);

    // Enqueue thread: mirrors P0 enqueue (ownership_tx -> queue -> p0_pending.fetch_add) + fence.
    let enqueue_thread = thread::spawn(move || {
        {
            let _tx = tx_enq.lock().unwrap_or_else(|e| e.into_inner());
            let (lock, cvar) = &*q_enq;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            *q += 1;
            pend_enq.fetch_add(1, Ordering::AcqRel);
            cvar.notify_one();
        }
        engage_p0_fence(&tx_enq, &w_enq, target_revoking)
    });

    // Worker thread: mirrors worker_loop wait -> pop -> in_flight=true -> run -> p0_pending.fetch_sub -> in_flight=false (W20-08).
    let worker_thread = thread::spawn(move || {
        {
            let (lock, cvar) = &*q_wrk;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            while *q == 0 {
                q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            *q -= 1;
            if_wrk.store(true, Ordering::SeqCst);
        }
        pend_wrk.fetch_sub(1, Ordering::AcqRel);
        if_wrk.store(false, Ordering::SeqCst);
    });

    // Concurrent P2 admission observer.
    let p2_thread = thread::spawn(move || {
        let (_own_before, _latch_before, epoch_before) =
            unpack_ownership_epoch(w_p2.load(Ordering::Acquire));
        let pending_before = pend_p2.load(Ordering::Acquire);
        let admitted = non_p0_admitted(&w_p2, &pend_p2, 1);
        let pending_after = pend_p2.load(Ordering::Acquire);
        let (own_after, latch_after, epoch_after) =
            unpack_ownership_epoch(w_p2.load(Ordering::Acquire));
        (
            epoch_before,
            pending_before,
            admitted,
            pending_after,
            own_after,
            latch_after,
            epoch_after,
        )
    });

    let fenced_epoch = enqueue_thread.join().expect("enqueue thread");
    worker_thread.join().expect("worker thread");
    let (
        epoch_before,
        pending_before,
        admitted,
        pending_after,
        own_after,
        latch_after,
        epoch_after,
    ) = p2_thread.join().expect("p2 thread");

    let expected_own = if target_revoking {
        OwnershipState::Revoking(2)
    } else {
        OwnershipState::Fenced(2)
    };

    assert_eq!(fenced_epoch, 2);
    assert_eq!(p0_pending.load(Ordering::Acquire), 0);
    assert!(!in_flight.load(Ordering::SeqCst));
    let (final_own, final_latch, final_epoch) =
        unpack_ownership_epoch(word.load(Ordering::Acquire));
    assert_eq!(final_own, expected_own);
    assert!(final_latch);
    assert_eq!(final_epoch, 2);

    if epoch_before != 1 {
        assert!(
            !admitted,
            "P2 must never be admitted after observing fenced epoch=2"
        );
        assert_eq!(epoch_after, 2);
        assert_eq!(own_after, expected_own);
        assert!(latch_after);
    }
    if epoch_after == 1 {
        assert_eq!(epoch_before, 1);
        assert_eq!(own_after, OwnershipState::Claimed(1));
        assert!(!latch_after);
        if pending_before > 0 && pending_after > 0 {
            assert!(
                !admitted,
                "P2 must not be admitted while cross-thread p0_pending > 0 and fence is not yet visible"
            );
        }
    } else {
        assert_eq!(epoch_after, 2);
        assert_eq!(own_after, expected_own);
        assert!(latch_after);
    }

    assert!(!non_p0_admitted(&word, &p0_pending, 1));
    assert!(!non_p0_admitted(&word, &p0_pending, 2));
}

/// Models the `F-02` quiescence boundary between `worker_loop` and `claim_ownership`:
/// the worker publishes `in_flight.store(true, Ordering::SeqCst)` BEFORE releasing the queue
/// lock, while `claim_ownership` scans `q_len > 0 || in_flight.load(Ordering::SeqCst)` under
/// `ownership_tx` + `queue` lock before advancing `ownership_epoch` to `Claimed(epoch + 1)`.
///
/// Invariant: there is ZERO quiescent gap between pop and `in_flight = false`, so the worker
/// can NEVER observe `Claimed(2)` during its in-flight execution window.
fn run_f02_in_flight_quiescence_vs_claim_ownership_scenario() {
    let ownership_tx = Arc::new(Mutex::new(()));
    // One pending task from epoch 1 is queued while ownership is Fenced(1).
    let queue_len = Arc::new(Mutex::new(1usize));
    let in_flight = Arc::new(AtomicBool::new(false));
    let word = Arc::new(AtomicU64::new(pack_ownership_epoch(
        OwnershipState::Fenced(1),
        true,
        1,
    )));

    let q_wrk = Arc::clone(&queue_len);
    let if_wrk = Arc::clone(&in_flight);
    let w_wrk = Arc::clone(&word);

    let tx_claim = Arc::clone(&ownership_tx);
    let q_claim = Arc::clone(&queue_len);
    let if_claim = Arc::clone(&in_flight);
    let w_claim = Arc::clone(&word);

    let worker = thread::spawn(move || {
        {
            let mut q = q_wrk.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(*q, 1);
            *q -= 1;
            // F-02 critical publication BEFORE releasing queue lock.
            if_wrk.store(true, Ordering::SeqCst);
        }
        // Execution window while `in_flight == true`: claim_ownership must not advance epoch.
        let (own_during_exec, _, epoch_during_exec) =
            unpack_ownership_epoch(w_wrk.load(Ordering::SeqCst));
        if_wrk.store(false, Ordering::SeqCst);
        (own_during_exec, epoch_during_exec)
    });

    let claimer = thread::spawn(move || {
        let _tx = tx_claim.lock().unwrap_or_else(|e| e.into_inner());
        let busy = {
            let q = q_claim.lock().unwrap_or_else(|e| e.into_inner());
            *q > 0 || if_claim.load(Ordering::SeqCst)
        };
        if busy {
            None
        } else {
            let (_, _, cur_epoch) = unpack_ownership_epoch(w_claim.load(Ordering::SeqCst));
            let next = cur_epoch + 1;
            w_claim.store(
                pack_ownership_epoch(OwnershipState::Claimed(next), false, next),
                Ordering::SeqCst,
            );
            Some(next)
        }
    });

    let (own_during_exec, epoch_during_exec) = worker.join().expect("worker");
    let claimed = claimer.join().expect("claimer");

    assert_eq!(
        own_during_exec,
        OwnershipState::Fenced(1),
        "F-02 violation: claim_ownership overlapped with in-flight worker execution"
    );
    assert_eq!(epoch_during_exec, 1);

    let (final_own, final_latch, final_epoch) = unpack_ownership_epoch(word.load(Ordering::SeqCst));
    match claimed {
        Some(2) => {
            assert_eq!(final_own, OwnershipState::Claimed(2));
            assert!(!final_latch);
            assert_eq!(final_epoch, 2);
        }
        None => {
            assert_eq!(final_own, OwnershipState::Fenced(1));
            assert!(final_latch);
            assert_eq!(final_epoch, 1);
        }
        other => panic!("unexpected claim_ownership outcome: {other:?}"),
    }
}

#[test]
fn loom_p0_vs_p2_fencing_no_split_brain() {
    #[cfg(loom)]
    loom::model(|| run_p0_vs_p2_fencing_scenario(false));

    #[cfg(not(loom))]
    for _ in 0..64 {
        run_p0_vs_p2_fencing_scenario(false);
    }
}

#[test]
fn loom_p0_revoking_vs_p2_fencing_no_split_brain() {
    #[cfg(loom)]
    loom::model(|| run_p0_vs_p2_fencing_scenario(true));

    #[cfg(not(loom))]
    for _ in 0..64 {
        run_p0_vs_p2_fencing_scenario(true);
    }
}

#[test]
fn loom_concurrent_p0_fences_strictly_monotonic_epochs() {
    #[cfg(loom)]
    loom::model(run_concurrent_p0_fences_monotonic_epoch_scenario);

    #[cfg(not(loom))]
    for _ in 0..64 {
        run_concurrent_p0_fences_monotonic_epoch_scenario();
    }
}

#[test]
fn loom_p0_pending_and_fence_vs_p2_no_false_admission() {
    #[cfg(loom)]
    {
        loom::model(|| run_cross_thread_p0_pending_and_fence_vs_p2_scenario(false));
        loom::model(|| run_cross_thread_p0_pending_and_fence_vs_p2_scenario(true));
    }

    #[cfg(not(loom))]
    for _ in 0..64 {
        run_cross_thread_p0_pending_and_fence_vs_p2_scenario(false);
        run_cross_thread_p0_pending_and_fence_vs_p2_scenario(true);
    }
}

#[test]
fn loom_f02_in_flight_quiescence_vs_claim_ownership() {
    #[cfg(loom)]
    loom::model(run_f02_in_flight_quiescence_vs_claim_ownership_scenario);

    #[cfg(not(loom))]
    for _ in 0..128 {
        run_f02_in_flight_quiescence_vs_claim_ownership_scenario();
    }
}

/// UCC-22: Machine-readable execution mode classifier so CI logs and promotion gates
/// unambiguously distinguish exhaustive Loom weak-memory exploration (`BOUNDED_LOOM`)
/// from the offline `std::thread` stress fallback (`STD_THREAD_STRESS_FALLBACK`).
const CONCURRENCY_MODEL_MODE: &str = if cfg!(loom) {
    "BOUNDED_LOOM"
} else {
    "STD_THREAD_STRESS_FALLBACK"
};

#[test]
fn ucc22_concurrency_model_mode_is_explicitly_classified() {
    #[cfg(loom)]
    assert_eq!(CONCURRENCY_MODEL_MODE, "BOUNDED_LOOM");
    #[cfg(not(loom))]
    assert_eq!(CONCURRENCY_MODEL_MODE, "STD_THREAD_STRESS_FALLBACK");
}
