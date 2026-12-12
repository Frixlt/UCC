// SPDX-License-Identifier: GPL-3.0-or-later
//! Round 1 stabilization regression tests (`F4`):
//! - P1: Unstarted (`WriteState::NotStarted`) steps must not be recorded as unresolved hardware
//!   resources in memory or on `TxJournal` replay, while preserving the fail-closed
//!   `__tx_barrier_unclosed__:{tx_id}` sentinel when an `Unknown` tx has no mutated resources.
//! - P2: `reconcile_superseded` and `StaleRev` compensation must align in-memory
//!   `unresolved_resources` with `TxJournal::classify_unresolved` (excluding unstarted steps and
//!   already-reconciled `StaleRev` steps).

use std::sync::Arc;

use ucc_contracts::{
    CasOutcome, JournalEntry, LifecycleState, OpId, ResourceKey, ResourceValue, TxOutcome,
    WriteState,
};
use ucc_daemon_core::{
    HardwareDomain, PersistOutcome, ProfileTxEngine, StateStore, StepApplyOutcome, StepError,
    TransitionStatus, TxJournal, TxRequest, TxStep,
};

enum ApplyMode {
    Ok,
    ErrApply,
    ErrTimeout,
}

enum CompMode {
    Swapped,
    Failed,
    StaleRev(u64),
}

struct MockStep {
    key: &'static str,
    domain: HardwareDomain,
    apply_mode: ApplyMode,
    comp_mode: CompMode,
    on_apply: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl MockStep {
    fn new(key: &'static str, apply_mode: ApplyMode, comp_mode: CompMode) -> Self {
        Self {
            key,
            domain: HardwareDomain::Ec,
            apply_mode,
            comp_mode,
            on_apply: None,
        }
    }

    fn ok(key: &'static str) -> Self {
        Self::new(key, ApplyMode::Ok, CompMode::Swapped)
    }
}

impl TxStep for MockStep {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new(self.key)
    }

    fn domain(&self) -> HardwareDomain {
        self.domain
    }

    fn planned_target(&self) -> ResourceValue {
        ResourceValue::U64(42)
    }

    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        Ok(ResourceValue::U64(10))
    }

    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        if let Some(hook) = &self.on_apply {
            hook();
        }
        match self.apply_mode {
            ApplyMode::Ok => Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(42),
            }),
            ApplyMode::ErrApply => Err(StepError::ApplyError("apply failed".to_string())),
            ApplyMode::ErrTimeout => Err(StepError::Timeout("apply timed out".to_string())),
        }
    }

    fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
        Ok(())
    }

    fn compensate(
        &self,
        _baseline: &ResourceValue,
        _target: &ResourceValue,
        _expected_resource_rev: u64,
    ) -> CasOutcome {
        match self.comp_mode {
            CompMode::Swapped => CasOutcome::Swapped,
            CompMode::Failed => CasOutcome::Failed("comp failed".to_string()),
            CompMode::StaleRev(actual_rev) => CasOutcome::StaleRev { actual_rev },
        }
    }

    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        Ok(())
    }
}

fn running_store() -> Arc<StateStore> {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
    });
    store
}

fn make_req(profile_id: &str, generation: u64, steps: Vec<Box<dyn TxStep>>) -> TxRequest {
    TxRequest {
        target_profile_id: profile_id.to_string(),
        generation,
        expected_resource_rev: 1,
        now_awake_ns: generation.saturating_mul(1_000_000),
        read_only_preview: false,
        software_only: false,
        steps,
    }
}

#[test]
fn r1_p1_timeout_excludes_unstarted_steps_in_memory_and_across_restart() {
    // Part A: In-memory recovery after Phase 3 Timeout leaves step_b NotStarted.
    let dir_mem = tempfile::TempDir::new().expect("tempdir");
    let jpath_mem = dir_mem.path().join("timeout_mem.jsonl");
    let store_mem = running_store();
    let journal_mem = Arc::new(TxJournal::new(&jpath_mem));
    let engine_mem = ProfileTxEngine::new(Arc::clone(&store_mem), Arc::clone(&journal_mem));

    let rep_timeout = engine_mem.execute(
        make_req(
            "p_timeout",
            1,
            vec![
                Box::new(MockStep::new(
                    "ec.step_a",
                    ApplyMode::ErrTimeout,
                    CompMode::Swapped,
                )),
                Box::new(MockStep::ok("ec.step_b")),
            ],
        ),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_timeout.outcome, TxOutcome::Unknown);
    assert_eq!(rep_timeout.entries[0].state, WriteState::OutcomeUnknown);
    assert_eq!(rep_timeout.entries[1].state, WriteState::NotStarted);
    assert!(rep_timeout.mode_reapply_pending);

    // Durable commit covering ONLY ec.step_a (never touching unstarted ec.step_b) must clear flags.
    let rep_recover = engine_mem.execute(
        make_req("p_recover", 2, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_recover.outcome, TxOutcome::Committed);
    assert!(
        !rep_recover.mode_reapply_pending,
        "unstarted ec.step_b must not block clearing mode_reapply_pending in memory"
    );
    assert!(!rep_recover.durability_unknown);
    assert_eq!(
        store_mem.load().transition_status,
        TransitionStatus::Converged
    );

    // Part B: Journal replay across restart must also exclude unstarted ec.step_b.
    let dir_restart = tempfile::TempDir::new().expect("tempdir");
    let jpath_restart = dir_restart.path().join("timeout_restart.jsonl");
    {
        let store1 = running_store();
        let journal1 = Arc::new(TxJournal::new(&jpath_restart));
        let engine1 = ProfileTxEngine::new(store1, journal1);
        let rep1 = engine1.execute(
            make_req(
                "p_timeout",
                1,
                vec![
                    Box::new(MockStep::new(
                        "ec.step_a",
                        ApplyMode::ErrTimeout,
                        CompMode::Swapped,
                    )),
                    Box::new(MockStep::ok("ec.step_b")),
                ],
            ),
            || PersistOutcome::Durable,
        );
        assert_eq!(rep1.outcome, TxOutcome::Unknown);
    }

    let store2 = running_store();
    let journal2 = Arc::new(TxJournal::new(&jpath_restart));
    let engine2 = ProfileTxEngine::new(Arc::clone(&store2), Arc::clone(&journal2));
    assert!(store2.load().applied.durability_unknown);
    assert!(store2.load().applied.mode_reapply_pending);

    let rep2 = engine2.execute(
        make_req("p_recover", 2, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);
    assert!(
        !rep2.mode_reapply_pending,
        "restarted engine must clear mode_reapply_pending once ec.step_a is covered"
    );
    assert!(!rep2.durability_unknown);
    assert_eq!(store2.load().transition_status, TransitionStatus::Converged);

    let replay = journal2.replay_and_recover().expect("replay after recover");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "tx 1 must be fully resolved on journal replay once ec.step_a is covered, got {:?}",
        replay.unresolved_tx_ids
    );
}

#[test]
fn r1_p1_failed_compensation_excludes_unstarted_steps_in_memory_and_across_restart() {
    // Part A: In-memory recovery after step_a fails compensation, step_b fails apply, step_c NotStarted.
    let dir_mem = tempfile::TempDir::new().expect("tempdir");
    let jpath_mem = dir_mem.path().join("comp_fail_mem.jsonl");
    let store_mem = running_store();
    let journal_mem = Arc::new(TxJournal::new(&jpath_mem));
    let engine_mem = ProfileTxEngine::new(Arc::clone(&store_mem), Arc::clone(&journal_mem));

    let rep_fail = engine_mem.execute(
        make_req(
            "p_comp_fail",
            1,
            vec![
                Box::new(MockStep::new("ec.step_a", ApplyMode::Ok, CompMode::Failed)),
                Box::new(MockStep::new(
                    "ec.step_b",
                    ApplyMode::ErrApply,
                    CompMode::Swapped,
                )),
                Box::new(MockStep::ok("ec.step_c")),
            ],
        ),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_fail.outcome, TxOutcome::PartiallyApplied);
    assert_eq!(rep_fail.entries[0].state, WriteState::CompensationFailed);
    assert_eq!(rep_fail.entries[1].state, WriteState::ConfirmedNotApplied);
    assert_eq!(rep_fail.entries[2].state, WriteState::NotStarted);
    assert!(rep_fail.mode_reapply_pending);

    let rep_recover = engine_mem.execute(
        make_req("p_recover", 2, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_recover.outcome, TxOutcome::Committed);
    assert!(
        !rep_recover.mode_reapply_pending,
        "unstarted ec.step_c must not block clearing mode_reapply_pending after compensation failure"
    );

    // Part B: Restart replay must match in-memory tracking.
    let dir_restart = tempfile::TempDir::new().expect("tempdir");
    let jpath_restart = dir_restart.path().join("comp_fail_restart.jsonl");
    {
        let store1 = running_store();
        let journal1 = Arc::new(TxJournal::new(&jpath_restart));
        let engine1 = ProfileTxEngine::new(store1, journal1);
        let rep1 = engine1.execute(
            make_req(
                "p_comp_fail",
                1,
                vec![
                    Box::new(MockStep::new("ec.step_a", ApplyMode::Ok, CompMode::Failed)),
                    Box::new(MockStep::new(
                        "ec.step_b",
                        ApplyMode::ErrApply,
                        CompMode::Swapped,
                    )),
                    Box::new(MockStep::ok("ec.step_c")),
                ],
            ),
            || PersistOutcome::Durable,
        );
        assert_eq!(rep1.outcome, TxOutcome::PartiallyApplied);
    }

    let store2 = running_store();
    let journal2 = Arc::new(TxJournal::new(&jpath_restart));
    let engine2 = ProfileTxEngine::new(Arc::clone(&store2), Arc::clone(&journal2));
    assert!(store2.load().applied.durability_unknown);
    assert!(store2.load().applied.mode_reapply_pending);

    let rep2 = engine2.execute(
        make_req("p_recover", 2, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);
    assert!(!rep2.mode_reapply_pending);
    assert!(!rep2.durability_unknown);

    let replay = journal2.replay_and_recover().expect("replay after recover");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "tx 1 must be resolved on journal replay once ec.step_a is covered, got {:?}",
        replay.unresolved_tx_ids
    );
}

#[test]
fn r1_p1_all_not_started_journal_preserves_fail_closed_barrier_sentinel() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let jpath = dir.path().join("all_not_started.jsonl");
    let seed = TxJournal::new(&jpath);
    seed.append_durable_batch(
        1,
        &[
            JournalEntry {
                op_id: OpId(1),
                resource: ResourceKey::new("ec.step_a"),
                expected_resource_rev: 0,
                baseline_value: ResourceValue::U64(10),
                target_value: ResourceValue::U64(42),
                state: WriteState::NotStarted,
            },
            JournalEntry {
                op_id: OpId(2),
                resource: ResourceKey::new("ec.step_b"),
                expected_resource_rev: 0,
                baseline_value: ResourceValue::U64(10),
                target_value: ResourceValue::U64(42),
                state: WriteState::NotStarted,
            },
            JournalEntry {
                op_id: OpId(u64::MAX),
                resource: ResourceKey::new("__tx_persisted__"),
                expected_resource_rev: 0,
                baseline_value: ResourceValue::Bool(false),
                target_value: ResourceValue::Bool(false),
                state: WriteState::NotStarted,
            },
        ],
    )
    .expect("seed all-NotStarted journal");

    let initial_replay = seed.replay_and_recover().expect("initial replay");
    assert_eq!(initial_replay.unresolved_tx_ids, vec![1]);

    let store = running_store();
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));
    assert!(store.load().applied.durability_unknown);
    assert!(store.load().applied.mode_reapply_pending);

    // Even covering both ec.step_a and ec.step_b must keep the fail-closed barrier sentinel active.
    let rep = engine.execute(
        make_req(
            "p_cover_all",
            2,
            vec![
                Box::new(MockStep::ok("ec.step_a")),
                Box::new(MockStep::ok("ec.step_b")),
            ],
        ),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep.outcome, TxOutcome::Committed);
    assert!(
        rep.mode_reapply_pending,
        "all-NotStarted Unknown tx must preserve __tx_barrier_unclosed__ sentinel fail-closed"
    );
    assert!(rep.durability_unknown);

    let after_replay = journal.replay_and_recover().expect("after replay");
    assert_eq!(
        after_replay.unresolved_tx_ids,
        vec![1],
        "all-NotStarted Unknown tx must stay unresolved on journal replay fail-closed"
    );
}

#[test]
fn r1_p2_reconcile_superseded_excludes_unstarted_steps_in_memory_and_across_restart() {
    // Part A: In-memory superseded mid-Phase 3 after step_a applied, before step_b started.
    let dir_mem = tempfile::TempDir::new().expect("tempdir");
    let jpath_mem = dir_mem.path().join("superseded_mem.jsonl");
    let store_mem = running_store();
    let journal_mem = Arc::new(TxJournal::new(&jpath_mem));
    let engine_mem = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store_mem),
        Arc::clone(&journal_mem),
    ));

    let mut step_a = MockStep::ok("ec.step_a");
    let eng_hook = Arc::clone(&engine_mem);
    step_a.on_apply = Some(Arc::new(move || {
        eng_hook.advance_profile_gen(2);
    }));

    let rep_sup = engine_mem.execute(
        make_req(
            "p_sup",
            1,
            vec![Box::new(step_a), Box::new(MockStep::ok("ec.step_b"))],
        ),
        || PersistOutcome::Durable,
    );
    assert!(rep_sup.superseded);
    assert_eq!(rep_sup.outcome, TxOutcome::PartiallyApplied);
    assert_eq!(rep_sup.entries[0].state, WriteState::Superseded);
    assert_eq!(rep_sup.entries[1].state, WriteState::Superseded);
    assert!(rep_sup.mode_reapply_pending);

    // Durable commit at generation 2 covering ONLY ec.step_a must clear mode_reapply_pending.
    let rep_recover = engine_mem.execute(
        make_req("p_winner", 2, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_recover.outcome, TxOutcome::Committed);
    assert!(
        !rep_recover.mode_reapply_pending,
        "unstarted ec.step_b in reconcile_superseded must not block clearing mode_reapply_pending"
    );
    assert_eq!(
        store_mem.load().transition_status,
        TransitionStatus::Converged
    );

    // Part B: Restart replay must match in-memory tracking.
    let dir_restart = tempfile::TempDir::new().expect("tempdir");
    let jpath_restart = dir_restart.path().join("superseded_restart.jsonl");
    {
        let store1 = running_store();
        let journal1 = Arc::new(TxJournal::new(&jpath_restart));
        let engine1 = Arc::new(ProfileTxEngine::new(store1, journal1));
        let mut s_a = MockStep::ok("ec.step_a");
        let hook1 = Arc::clone(&engine1);
        s_a.on_apply = Some(Arc::new(move || {
            hook1.advance_profile_gen(2);
        }));
        let rep1 = engine1.execute(
            make_req(
                "p_sup",
                1,
                vec![Box::new(s_a), Box::new(MockStep::ok("ec.step_b"))],
            ),
            || PersistOutcome::Durable,
        );
        assert!(rep1.superseded);
    }

    let store2 = running_store();
    let journal2 = Arc::new(TxJournal::new(&jpath_restart));
    let engine2 = ProfileTxEngine::new(Arc::clone(&store2), Arc::clone(&journal2));
    assert!(store2.load().applied.durability_unknown);
    assert!(store2.load().applied.mode_reapply_pending);

    let rep2 = engine2.execute(
        make_req("p_winner", 2, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);
    assert!(!rep2.mode_reapply_pending);
    assert!(!rep2.durability_unknown);
    assert_eq!(store2.load().transition_status, TransitionStatus::Converged);

    let replay = journal2.replay_and_recover().expect("replay after recover");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "superseded tx 1 must be resolved once ec.step_a is covered, got {:?}",
        replay.unresolved_tx_ids
    );
}

#[test]
fn r1_p2_stale_rev_reconciled_step_not_unresolved_when_other_step_fails_compensation() {
    // Part A: In-memory: step_b gets StaleRev + reconcile_with_winner Ok (journaled Compensated),
    // while step_a fails compensation (CompensationFailed).
    let dir_mem = tempfile::TempDir::new().expect("tempdir");
    let jpath_mem = dir_mem.path().join("stale_plus_fail_mem.jsonl");
    let store_mem = running_store();
    let journal_mem = Arc::new(TxJournal::new(&jpath_mem));
    let engine_mem = ProfileTxEngine::new(Arc::clone(&store_mem), Arc::clone(&journal_mem));

    let rep_fail = engine_mem.execute(
        make_req(
            "p_stale_fail",
            1,
            vec![
                Box::new(MockStep::new("ec.step_a", ApplyMode::Ok, CompMode::Failed)),
                Box::new(MockStep::new(
                    "ec.step_b",
                    ApplyMode::Ok,
                    CompMode::StaleRev(5),
                )),
            ],
        ),
        || PersistOutcome::NotApplied {
            reason: "persist rejected".to_string(),
        },
    );
    assert!(rep_fail.superseded);
    assert_eq!(rep_fail.outcome, TxOutcome::PartiallyApplied);
    assert_eq!(rep_fail.entries[0].state, WriteState::CompensationFailed);
    assert_eq!(rep_fail.entries[1].state, WriteState::Superseded);
    assert!(rep_fail.mode_reapply_pending);

    // Durable commit covering ONLY ec.step_a must clear mode_reapply_pending (ec.step_b was already
    // reconciled with the winner and journaled as WriteState::Compensated).
    let rep_recover = engine_mem.execute(
        make_req("p_recover", 5, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_recover.outcome, TxOutcome::Committed);
    assert!(
        !rep_recover.mode_reapply_pending,
        "already-reconciled StaleRev ec.step_b must not remain in unresolved_resources"
    );

    // Part B: Restart replay must agree with in-memory tracking.
    let dir_restart = tempfile::TempDir::new().expect("tempdir");
    let jpath_restart = dir_restart.path().join("stale_plus_fail_restart.jsonl");
    {
        let store1 = running_store();
        let journal1 = Arc::new(TxJournal::new(&jpath_restart));
        let engine1 = ProfileTxEngine::new(store1, journal1);
        let rep1 = engine1.execute(
            make_req(
                "p_stale_fail",
                1,
                vec![
                    Box::new(MockStep::new("ec.step_a", ApplyMode::Ok, CompMode::Failed)),
                    Box::new(MockStep::new(
                        "ec.step_b",
                        ApplyMode::Ok,
                        CompMode::StaleRev(5),
                    )),
                ],
            ),
            || PersistOutcome::NotApplied {
                reason: "persist rejected".to_string(),
            },
        );
        assert_eq!(rep1.outcome, TxOutcome::PartiallyApplied);
    }

    let store2 = running_store();
    let journal2 = Arc::new(TxJournal::new(&jpath_restart));
    let engine2 = ProfileTxEngine::new(Arc::clone(&store2), Arc::clone(&journal2));
    assert!(store2.load().applied.durability_unknown);
    assert!(store2.load().applied.mode_reapply_pending);

    let rep2 = engine2.execute(
        make_req("p_recover", 5, vec![Box::new(MockStep::ok("ec.step_a"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);
    assert!(!rep2.mode_reapply_pending);
    assert!(!rep2.durability_unknown);

    let replay = journal2.replay_and_recover().expect("replay after recover");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "tx 1 must be resolved on journal replay once ec.step_a is covered, got {:?}",
        replay.unresolved_tx_ids
    );
}

#[test]
fn r1_p2_all_stale_rev_reconciled_does_not_insert_permanent_barrier_sentinel() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let jpath = dir.path().join("all_stale_rev.jsonl");
    let store = running_store();
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    let rep_stale = engine.execute(
        make_req(
            "p_all_stale",
            1,
            vec![
                Box::new(MockStep::new(
                    "ec.step_a",
                    ApplyMode::Ok,
                    CompMode::StaleRev(5),
                )),
                Box::new(MockStep::new(
                    "ec.step_b",
                    ApplyMode::Ok,
                    CompMode::StaleRev(5),
                )),
            ],
        ),
        || PersistOutcome::NotApplied {
            reason: "persist rejected".to_string(),
        },
    );
    assert!(rep_stale.superseded);
    assert_eq!(rep_stale.entries[0].state, WriteState::Superseded);
    assert_eq!(rep_stale.entries[1].state, WriteState::Superseded);

    let replay = journal.replay_and_recover().expect("replay all stale rev");
    assert!(replay.unresolved_tx_ids.is_empty());

    // Subsequent durable commit on an unrelated resource must clear mode_reapply_pending and
    // converge (proving no unremovable __tx_barrier_unclosed__ sentinel was inserted).
    let rep_next = engine.execute(
        make_req("p_next", 5, vec![Box::new(MockStep::ok("ec.step_c"))]),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_next.outcome, TxOutcome::Committed);
    assert!(!rep_next.mode_reapply_pending);
    assert!(!rep_next.durability_unknown);
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);
}

#[test]
fn r3_f1_reconcile_cancelled_with_outcome_unknown_preserves_unknown_outcome_and_epoch() {
    struct ReadbackMismatchCancelStep {
        key: &'static str,
        engine_slot: Arc<std::sync::Mutex<Option<Arc<ProfileTxEngine>>>>,
    }
    impl TxStep for ReadbackMismatchCancelStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.key)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(42)
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(10))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            // Trigger p0_latch right as ReadbackMismatch hands off to run_compensation,
            // so reconcile_cancelled observes an uncompensated WriteState::OutcomeUnknown entry.
            if let Some(eng) = self.engine_slot.lock().unwrap().as_ref() {
                eng.set_p0_latch(true);
            }
            Err(StepError::ReadbackMismatch {
                expected: ResourceValue::U64(42),
                observed: ResourceValue::U64(10),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            panic!("reconcile_cancelled must halt before dispatching compensation");
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _baseline: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let dir = tempfile::TempDir::new().expect("tempdir");
    let jpath = dir.path().join("r3_f1_cancel_unknown.jsonl");
    let store = running_store();
    let epoch_before = store.load().unknown_outcome_epoch;
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::clone(&journal),
    ));
    let engine_slot = Arc::new(std::sync::Mutex::new(Some(Arc::clone(&engine))));

    let rep = engine.execute(
        make_req(
            "p_r3_f1",
            1,
            vec![Box::new(ReadbackMismatchCancelStep {
                key: "ec.r3_f1_step",
                engine_slot: Arc::clone(&engine_slot),
            })],
        ),
        || PersistOutcome::Durable,
    );

    assert_eq!(rep.entries[0].state, WriteState::OutcomeUnknown);
    assert_eq!(
        rep.outcome,
        TxOutcome::Unknown,
        "uncompensated OutcomeUnknown cancelled by p0_latch must resolve to TxOutcome::Unknown"
    );
    assert_eq!(
        ucc_core::execution::compute_tx_outcome(&rep.entries),
        TxOutcome::Unknown
    );
    let snap = store.load();
    assert_eq!(
        snap.transition_status,
        TransitionStatus::Unknown,
        "StateStore must transition to Unknown (not PartialDegraded) on cancelled OutcomeUnknown"
    );
    assert!(
        snap.unknown_outcome_epoch > epoch_before,
        "unknown_outcome_epoch must advance on cancelled OutcomeUnknown"
    );
}

// ============================================================================
// R4-F1: reconcile_cancelled after StaleRev compensation must NOT insert an
// unremovable __tx_barrier_unclosed__ sentinel or write OutcomeUnknown barrier.
// ============================================================================
#[test]
fn r4_f1_reconcile_cancelled_with_superseded_does_not_wedge_barrier_sentinel_or_restart_recovery() {
    struct StaleRevThenCancelStep {
        key: &'static str,
        engine_slot: Arc<std::sync::Mutex<Option<Arc<ProfileTxEngine>>>>,
    }
    impl TxStep for StaleRevThenCancelStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.key)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(2)
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(1))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(2),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            if let Some(eng) = self.engine_slot.lock().unwrap().as_ref() {
                eng.set_p0_latch(true);
            }
            CasOutcome::StaleRev { actual_rev: 11 }
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _baseline: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let dir = tempfile::TempDir::new().expect("tempdir");
    let jpath = dir.path().join("r4_f1_cancel_superseded.jsonl");
    let store = running_store();
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::clone(&journal),
    ));
    let engine_slot = Arc::new(std::sync::Mutex::new(Some(Arc::clone(&engine))));

    struct SkippedStep {
        key: &'static str,
    }
    impl TxStep for SkippedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.key)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(0)
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::SkippedUnsupported)
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _baseline: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    // Step 0 is SkippedUnsupported (ConfirmedNotApplied); Step 1 applies and compensates with
    // StaleRev (setting p0_latch); Step 2 fails apply (ConfirmedNotApplied).
    // Reverse compensation visits idx=2 (skip), idx=1 (StaleRev -> sets p0_latch), then idx=0
    // where is_cancelled() triggers reconcile_cancelled with
    // [ConfirmedNotApplied, Superseded, ConfirmedNotApplied].
    let rep = engine.execute(
        make_req(
            "p_r4_f1",
            1,
            vec![
                Box::new(SkippedStep {
                    key: "ec.r4_f1_step0_skipped",
                }),
                Box::new(StaleRevThenCancelStep {
                    key: "ec.r4_f1_step1_stale",
                    engine_slot: Arc::clone(&engine_slot),
                }),
                Box::new(MockStep::new(
                    "ec.r4_f1_step2_fail",
                    ApplyMode::ErrApply,
                    CompMode::Swapped,
                )),
            ],
        ),
        || PersistOutcome::Durable,
    );

    assert!(
        rep.detail.contains("cancelled mid-transaction"),
        "expected reconcile_cancelled path, got detail={:?}",
        rep.detail
    );
    assert_eq!(rep.entries[0].state, WriteState::ConfirmedNotApplied);
    assert_eq!(rep.entries[1].state, WriteState::Superseded);
    assert_eq!(rep.entries[2].state, WriteState::ConfirmedNotApplied);
    assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);

    // Simulate restart journal replay: must NOT classify as unresolved or Unknown.
    let replay = journal.replay_and_recover().expect("replay");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "Superseded barrier must not produce unresolved tx on restart: {replay:?}"
    );
    assert!(
        replay.unresolved_prior_boot_tx_ids.is_empty()
            && replay.unresolved_current_boot_tx_ids.is_empty(),
        "restart recovery must not leave unresolved boot tx ids: {replay:?}"
    );

    // Clear p0_latch and run a subsequent durable commit on an unrelated resource:
    // proves no unremovable __tx_barrier_unclosed__ sentinel was inserted in memory.
    engine.set_p0_latch(false);
    let rep_next = engine.execute(
        make_req(
            "p_r4_f1_next",
            2,
            vec![Box::new(MockStep::ok("ec.r4_f1_step2"))],
        ),
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_next.outcome, TxOutcome::Committed);
    assert!(!rep_next.mode_reapply_pending);
    assert!(!rep_next.durability_unknown);
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);
}
