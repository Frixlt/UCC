// SPDX-License-Identifier: GPL-3.0-or-later
//! Kani bounded model-checking proof harnesses for `ucc-daemon-core` invariants.
//!
//! Run with:
//! ```bash
//! cargo kani -p ucc-daemon-core
//! ```

use ucc_contracts::OwnershipState;
use ucc_core::execution::WriteState;

use crate::arbiter::{
    pack_ownership_epoch_for_proof, unpack_ownership_epoch_for_proof, PhysicalConflictSet,
    EPOCH_MASK_FOR_PROOF,
};
use crate::arbiter_queue::HardwareDomain;

/// Proves lossless round-trip bit-packing of `(OwnershipState, p0_latch, epoch)` in the
/// single `AtomicU64` used by `HardwareArbiter::FenceState` (`A1-RC-001`, `F-02`).
#[kani::proof]
fn verify_arbiter_ownership_pack_unpack_roundtrip() {
    let tag: u8 = kani::any();
    kani::assume(tag < 4);
    let p0_latch: bool = kani::any();
    let epoch: u64 = kani::any();
    kani::assume(epoch <= EPOCH_MASK_FOR_PROOF);

    let ownership = match tag {
        0 => OwnershipState::Free,
        1 => OwnershipState::Claimed(epoch),
        2 => OwnershipState::Revoking(epoch),
        _ => OwnershipState::Fenced(epoch),
    };

    let packed = pack_ownership_epoch_for_proof(ownership, p0_latch, epoch);
    let (out_ownership, out_latch, out_epoch) = unpack_ownership_epoch_for_proof(packed);

    assert_eq!(out_ownership, ownership);
    assert_eq!(out_latch, p0_latch);
    assert_eq!(out_epoch, epoch);
}

/// Proves that `PhysicalConflictSet` bus serialization is reflexive, symmetric, serializes
/// the shared EC/ACPI group `{Ec, HidLighting, SysfsDevice}`, and keeps independent buses
/// `{SysfsCpu, Nvml, BleCooler}` disjoint (`F-06`).
#[kani::proof]
fn verify_physical_conflict_set_symmetry_and_bus_partition() {
    let a_idx: usize = kani::any();
    let b_idx: usize = kani::any();
    kani::assume(a_idx < HardwareDomain::ALL.len());
    kani::assume(b_idx < HardwareDomain::ALL.len());
    let a = HardwareDomain::ALL[a_idx];
    let b = HardwareDomain::ALL[b_idx];

    assert!(PhysicalConflictSet::conflicts_with(a, a));
    assert_eq!(
        PhysicalConflictSet::conflicts_with(a, b),
        PhysicalConflictSet::conflicts_with(b, a)
    );

    assert!(PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::HidLighting
    ));
    assert!(PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::SysfsDevice
    ));
    assert!(!PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::SysfsCpu
    ));
    assert!(!PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::Nvml
    ));
    assert!(!PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::BleCooler
    ));
}

/// Proves that `WriteState::CompensationConflict` is terminal and never transitions back
/// to an active retry state (`BUG-14`).
#[kani::proof]
fn verify_compensation_conflict_is_terminal() {
    let idx: usize = kani::any();
    kani::assume(idx < WriteState::ALL.len());
    let target = WriteState::ALL[idx];
    assert!(WriteState::CompensationConflict.is_terminal());
    assert!(!WriteState::CompensationConflict.can_transition_to(target));
}
