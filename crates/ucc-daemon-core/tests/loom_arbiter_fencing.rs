// SPDX-License-Identifier: GPL-3.0-or-later
//! Loom concurrency model (and standard-atomic regression smoke) for `HardwareArbiter`
//! single-`AtomicU64` `(OwnershipState, p0_latch, epoch)` fencing (`A1-RC-001`, `F-02`).
//!
//! Imports the real production `pack_ownership_epoch` / `unpack_ownership_epoch` bit-packing
//! helpers from `ucc_daemon_core::arbiter` so the concurrency model can never drift from
//! production fencing semantics.
//!
//! Under Loom (in an isolated verification environment with `loom` enabled):
//! ```bash
//! RUSTFLAGS="--cfg loom" cargo test -p ucc-daemon-core --test loom_arbiter_fencing
//! ```
//! Under standard `cargo test`, the exact same concurrent interleaving assertions run
//! against `std::sync::atomic::AtomicU64` + `std::thread::spawn` with zero `loom`
//! dependency in the production `Cargo.lock`.

#[cfg(loom)]
use loom::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::thread;

#[cfg(not(loom))]
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::thread;

use ucc_contracts::OwnershipState;
use ucc_daemon_core::arbiter::{pack_ownership_epoch, unpack_ownership_epoch};

/// Atomically engages P0 fencing (`p0_latch = true`, `target_ownership` in `Revoking | Fenced`,
/// `epoch += 1`), matching `HardwareArbiter::engage_p0_fence` bit-packing semantics.
fn engage_p0_fence(word: &AtomicU64, target_revoking: bool) -> u64 {
    let mut cur = word.load(Ordering::Acquire);
    loop {
        let (_ownership, _latch, epoch) = unpack_ownership_epoch(cur);
        let next_epoch = epoch + 1;
        let next_own = if target_revoking {
            OwnershipState::Revoking(next_epoch)
        } else {
            OwnershipState::Fenced(next_epoch)
        };
        let next = pack_ownership_epoch(next_own, true, next_epoch);
        match word.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Acquire) {
            Ok(_) => return next_epoch,
            Err(actual) => cur = actual,
        }
    }
}

/// Checks whether a normal P1..P4 task carrying `expected_epoch` may execute under the
/// real `HardwareArbiter` fencing protocol: `OwnershipState::Claimed(_)`, `!p0_latch`,
/// `epoch == expected_epoch`, and `p0_pending == 0`.
fn non_p0_admitted(word: &AtomicU64, p0_pending: &AtomicUsize, expected_epoch: u64) -> bool {
    let (ownership, p0_latch, epoch) = unpack_ownership_epoch(word.load(Ordering::SeqCst));
    matches!(ownership, OwnershipState::Claimed(_))
        && !p0_latch
        && epoch == expected_epoch
        && p0_pending.load(Ordering::Acquire) == 0
}

fn run_p0_vs_p2_fencing_scenario(target_revoking: bool) {
    let word = Arc::new(AtomicU64::new(pack_ownership_epoch(
        OwnershipState::Claimed(1),
        false,
        1,
    )));
    let p0_pending = Arc::new(AtomicUsize::new(0));
    let w1 = Arc::clone(&word);
    let w2 = Arc::clone(&word);
    let p2_pending = Arc::clone(&p0_pending);

    let p0 = thread::spawn(move || engage_p0_fence(&w1, target_revoking));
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
    // 1. If the initial check rejected P2, P0 fence was already visible, so the follow-up load
    //    must also observe the fenced epoch=2 state and never regress to epoch 1.
    if !admitted_before {
        assert_eq!(
            epoch_after, 2,
            "once P2 observes fenced state, subsequent load must not regress to epoch 1"
        );
        assert_eq!(own_after, expected_own);
        assert!(latch_after);
    }
    // 2. Conversely, if the follow-up load still saw epoch 1, the earlier admission check must
    //    have admitted P2 under Claimed(1) with p0_latch=false.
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

    // After P0 completes, stale epoch=1 is unconditionally rejected.
    assert!(!non_p0_admitted(&word, &p0_pending, 1));
}

fn run_concurrent_p0_fences_monotonic_epoch_scenario() {
    let word = Arc::new(AtomicU64::new(pack_ownership_epoch(
        OwnershipState::Free,
        false,
        1,
    )));
    let w1 = Arc::clone(&word);
    let w2 = Arc::clone(&word);

    let t1 = thread::spawn(move || engage_p0_fence(&w1, false));
    let t2 = thread::spawn(move || engage_p0_fence(&w2, false));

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
