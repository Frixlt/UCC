// SPDX-License-Identifier: GPL-3.0-or-later
//! Loom concurrency model (and standard-atomic regression smoke) for `HardwareArbiter`
//! single-`AtomicU64` `(OwnershipState, p0_latch, epoch)` fencing (`A1-RC-001`, `F-02`).
//!
//! Under Loom (in an isolated verification environment with `loom` enabled):
//! ```bash
//! RUSTFLAGS="--cfg loom" cargo test -p ucc-daemon-core --test loom_arbiter_fencing
//! ```
//! Under standard `cargo test`, the exact same concurrent interleaving assertions run
//! against `std::sync::atomic::AtomicU64` + `std::thread::spawn` with zero `loom`
//! dependency in the production `Cargo.lock`.

#[cfg(loom)]
use loom::sync::atomic::{AtomicU64, Ordering};
#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::thread;

#[cfg(not(loom))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::thread;

const OWNERSHIP_TAG_SHIFT: u32 = 62;
const P0_LATCH_BIT: u64 = 1u64 << 61;
const EPOCH_MASK: u64 = P0_LATCH_BIT - 1;

const TAG_FREE: u64 = 0;
const TAG_CLAIMED: u64 = 1;
const TAG_FENCED: u64 = 3;

#[inline]
const fn pack(tag: u64, p0_latch: bool, epoch: u64) -> u64 {
    let latch_bit = if p0_latch { P0_LATCH_BIT } else { 0 };
    (tag << OWNERSHIP_TAG_SHIFT) | latch_bit | (epoch & EPOCH_MASK)
}

#[inline]
const fn unpack(packed: u64) -> (u64, bool, u64) {
    (
        packed >> OWNERSHIP_TAG_SHIFT,
        (packed & P0_LATCH_BIT) != 0,
        packed & EPOCH_MASK,
    )
}

/// Atomically engages P0 fencing (`p0_latch = true`, `tag = FENCED`, `epoch += 1`),
/// matching `HardwareArbiter::engage_p0_fence`.
fn engage_p0_fence(word: &AtomicU64) -> u64 {
    let mut cur = word.load(Ordering::Acquire);
    loop {
        let (_tag, _latch, epoch) = unpack(cur);
        let next_epoch = epoch + 1;
        let next = pack(TAG_FENCED, true, next_epoch);
        match word.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return next_epoch,
            Err(actual) => cur = actual,
        }
    }
}

/// Checks whether a normal P2 task carrying `expected_epoch` may execute under the
/// atomic fencing word (must be `TAG_CLAIMED`, `!p0_latch`, and `epoch == expected_epoch`).
fn p2_admitted(word: &AtomicU64, expected_epoch: u64) -> bool {
    let (tag, latch, epoch) = unpack(word.load(Ordering::Acquire));
    tag == TAG_CLAIMED && !latch && epoch == expected_epoch
}

fn run_p0_vs_p2_fencing_scenario() {
    let word = Arc::new(AtomicU64::new(pack(TAG_CLAIMED, false, 1)));
    let w1 = Arc::clone(&word);
    let w2 = Arc::clone(&word);

    let p0 = thread::spawn(move || engage_p0_fence(&w1));
    let p2 = thread::spawn(move || {
        let admitted_before = p2_admitted(&w2, 1);
        let (tag_after, latch_after, epoch_after) = unpack(w2.load(Ordering::Acquire));
        (admitted_before, tag_after, latch_after, epoch_after)
    });

    let fenced_epoch = p0.join().expect("p0 thread");
    let (admitted_before, tag_after, latch_after, epoch_after) = p2.join().expect("p2 thread");

    assert_eq!(fenced_epoch, 2);
    // Final state must ALWAYS be Fenced with p0_latch=true and epoch=2 (never split-brain).
    let (final_tag, final_latch, final_epoch) = unpack(word.load(Ordering::Acquire));
    assert_eq!(final_tag, TAG_FENCED);
    assert!(final_latch);
    assert_eq!(final_epoch, 2);

    // If P2 observed the post-fence epoch, it must never observe split-brain (latch=false with FENCED).
    if epoch_after >= 2 {
        assert_eq!(tag_after, TAG_FENCED);
        assert!(latch_after);
    }
    // After P0 completes, stale epoch=1 is unconditionally rejected.
    assert!(!p2_admitted(&word, 1));
    let _ = admitted_before;
}

fn run_concurrent_p0_fences_monotonic_epoch_scenario() {
    let word = Arc::new(AtomicU64::new(pack(TAG_FREE, false, 0)));
    let w1 = Arc::clone(&word);
    let w2 = Arc::clone(&word);

    let t1 = thread::spawn(move || engage_p0_fence(&w1));
    let t2 = thread::spawn(move || engage_p0_fence(&w2));

    let e1 = t1.join().expect("t1");
    let e2 = t2.join().expect("t2");

    assert_ne!(e1, e2, "concurrent P0 fences must issue distinct epochs");
    assert_eq!(e1.min(e2), 1);
    assert_eq!(e1.max(e2), 2);
    let (tag, latch, epoch) = unpack(word.load(Ordering::Acquire));
    assert_eq!(tag, TAG_FENCED);
    assert!(latch);
    assert_eq!(epoch, 2);
}

#[test]
fn loom_p0_vs_p2_fencing_no_split_brain() {
    #[cfg(loom)]
    loom::model(run_p0_vs_p2_fencing_scenario);

    #[cfg(not(loom))]
    for _ in 0..64 {
        run_p0_vs_p2_fencing_scenario();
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
