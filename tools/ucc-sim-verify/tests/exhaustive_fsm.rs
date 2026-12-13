// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! Exhaustive BFS FSM Model Checker tests (`ProfileTx + Lifecycle + Ownership + Deadman`).
//!
//! Verifies:
//! 1. `>= 4,000` reachable states and max BFS depth `>= 10`.
//! 2. Zero safety invariant violations on the clean reference model across all 7 invariants.
//! 3. 100% coverage of all 19 declared `FsmAction` transitions.
//! 4. Witness reachability for both successful and emergency/recovery outcomes.
//! 5. Mutant-kill suite proving EVERY one of the 7 safety invariants kills `>= 1` FSM mutant.

use std::collections::BTreeSet;

use ucc_sim_verify::fsm_model::{explore_exhaustive, FsmAction, FsmMutant, SafetyInvariant};

#[test]
fn exhaustive_fsm_clean_model_meets_state_depth_coverage_and_witnesses() {
    let report = explore_exhaustive(FsmMutant::None, false);
    println!(
        "FSM BFS metrics: reachable_states={}, total_transitions={}, max_depth={}, covered_actions={}/{}",
        report.reachable_states,
        report.total_transitions,
        report.max_depth,
        report.covered_actions.len(),
        FsmAction::ALL.len()
    );

    assert!(
        report.violations.is_empty(),
        "clean FSM model must have 0 invariant violations, found: {:?}",
        report.violations.first()
    );
    assert!(
        report.reachable_states >= 4_000,
        "expected >= 4,000 reachable states, got {}",
        report.reachable_states
    );
    assert!(
        report.max_depth >= 10,
        "expected BFS depth >= 10, got {}",
        report.max_depth
    );
    assert_eq!(
        report.covered_actions.len(),
        FsmAction::ALL.len(),
        "expected 100% transition coverage ({}/{}), missing: {:?}",
        report.covered_actions.len(),
        FsmAction::ALL.len(),
        FsmAction::ALL
            .iter()
            .filter(|a| !report.covered_actions.contains(a))
            .collect::<Vec<_>>()
    );
    assert!(
        (report.transition_coverage_ratio() - 1.0).abs() < f64::EPSILON,
        "transition coverage ratio must be 1.0"
    );
    assert!(
        report.witnesses.all_reached(),
        "all nominal and emergency witnesses must be reachable: {:?}",
        report.witnesses
    );
    assert_eq!(
        report.covered_write_states_mask.count_ones(),
        11,
        "expected all 11 canonical WriteState variants to be reachable in BFS, mask=0b{:011b}",
        report.covered_write_states_mask
    );
}

#[test]
fn exhaustive_fsm_mutant_kill_suite_every_invariant_kills_at_least_one_mutant() {
    let mut killing_invariants: BTreeSet<SafetyInvariant> = BTreeSet::new();

    for mutant in FsmMutant::ALL_FAULTY {
        let report = explore_exhaustive(mutant, true);
        assert!(
            !report.violations.is_empty(),
            "mutant {mutant:?} survived model checking without violating any invariant!"
        );
        for v in &report.violations {
            assert!(
                !v.trace.is_empty(),
                "counterexample trace for {mutant:?} must be non-empty"
            );
            killing_invariants.insert(v.invariant);
        }
    }

    assert_eq!(
        killing_invariants.len(),
        SafetyInvariant::ALL.len(),
        "every single safety invariant must kill >= 1 mutant! Missing: {:?}",
        SafetyInvariant::ALL
            .iter()
            .filter(|inv| !killing_invariants.contains(inv))
            .collect::<Vec<_>>()
    );
}
