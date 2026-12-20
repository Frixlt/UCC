// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for WP-A1-2 (`A1-RC-002`: `F-03`, `F-09`, `F-10`, `F-36`) and `F-05`
//! (`TxJournal` `boot_id` attribution & v1 backwards compatibility).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ucc_contracts::{
    CasOutcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
};
use ucc_daemon_core::{
    HardwareDomain, HardwareHealth, OdmTdpHardwarePort, OdmTdpStep, PersistOutcome,
    ProfileTxEngine, StateStore, StepApplyOutcome, StepError, TransitionStatus, TxJournal,
    TxRequest, TxStep,
};

struct ConfigurableStep {
    key: &'static str,
    domain: HardwareDomain,
    apply_behavior: ApplyBehavior,
    compensate_behavior: CompensateBehavior,
    writes: Arc<AtomicUsize>,
    reconciled: Arc<AtomicUsize>,
    on_apply: Option<Arc<dyn Fn() + Send + Sync>>,
    on_compensate: Option<Arc<dyn Fn() + Send + Sync>>,
    reconcile_fails: bool,
    on_reconcile: Option<Arc<dyn Fn() + Send + Sync>>,
}

enum ApplyBehavior {
    Applied,
    SkippedUnsupported,
    ApplyErr,
}

enum CompensateBehavior {
    Swapped,
    StaleRev(u64),
    Failed,
}

impl ConfigurableStep {
    fn new(
        key: &'static str,
        apply_behavior: ApplyBehavior,
        compensate_behavior: CompensateBehavior,
    ) -> Self {
        Self {
            key,
            domain: HardwareDomain::Ec,
            apply_behavior,
            compensate_behavior,
            writes: Arc::new(AtomicUsize::new(0)),
            reconciled: Arc::new(AtomicUsize::new(0)),
            on_apply: None,
            on_compensate: None,
            reconcile_fails: false,
            on_reconcile: None,
        }
    }
}

impl TxStep for ConfigurableStep {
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
        self.writes.fetch_add(1, Ordering::SeqCst);
        match self.apply_behavior {
            ApplyBehavior::Applied => Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(42),
            }),
            ApplyBehavior::SkippedUnsupported => Ok(StepApplyOutcome::SkippedUnsupported),
            ApplyBehavior::ApplyErr => Err(StepError::ApplyError("apply failed".to_string())),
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
        if let Some(hook) = &self.on_compensate {
            hook();
        }
        match self.compensate_behavior {
            CompensateBehavior::Swapped => CasOutcome::Swapped,
            CompensateBehavior::StaleRev(actual_rev) => CasOutcome::StaleRev { actual_rev },
            CompensateBehavior::Failed => CasOutcome::Failed("injected comp failure".to_string()),
        }
    }
    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        self.reconciled.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = &self.on_reconcile {
            hook();
        }
        if self.reconcile_fails {
            Err(StepError::ApplyError(
                "injected reconcile failure".to_string(),
            ))
        } else {
            Ok(())
        }
    }
}

/// F-03: 2-step transaction (Applied + SkippedUnsupported) atomically elides skipped steps
/// before/with the commit barrier so restart replay never classifies it as PartiallyApplied.
#[test]
fn f03_skipped_unsupported_commits_cleanly_and_enospc_never_writes_contradictory_barrier() {
    let dir = tempfile::TempDir::new().unwrap();
    let jpath = dir.path().join("f03.jsonl");
    let store = Arc::new(StateStore::default());
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // 1. Clean commit with Applied + SkippedUnsupported -> 0 unresolved on replay, max_tx_id preserved.
    let rep = engine.execute(
        TxRequest {
            target_profile_id: "perf".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![
                Box::new(ConfigurableStep::new(
                    "ec.applied",
                    ApplyBehavior::Applied,
                    CompensateBehavior::Swapped,
                )),
                Box::new(ConfigurableStep::new(
                    "ec.skipped",
                    ApplyBehavior::SkippedUnsupported,
                    CompensateBehavior::Swapped,
                )),
            ],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep.outcome, TxOutcome::Committed);
    assert!(!rep.durability_unknown);
    let replay = journal
        .replay_and_recover()
        .expect("replay after clean skip");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "clean SkippedUnsupported tx must not remain unresolved: {:?}",
        replay.unresolved_tx_ids
    );
    assert_eq!(replay.max_tx_id, rep.tx_id);

    // 2. Fault-injection ENOSPC during finalize_persist on Applied + SkippedUnsupported:
    //    must NOT write a contradictory ConfirmedApplied barrier alongside ConfirmedNotApplied.
    let j_clone = Arc::clone(&journal);
    let rep_enospc = engine.execute(
        TxRequest {
            target_profile_id: "balanced".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![
                Box::new(ConfigurableStep::new(
                    "ec.applied",
                    ApplyBehavior::Applied,
                    CompensateBehavior::Swapped,
                )),
                Box::new(ConfigurableStep::new(
                    "ec.skipped",
                    ApplyBehavior::SkippedUnsupported,
                    CompensateBehavior::Swapped,
                )),
            ],
        },
        move || {
            j_clone.set_inject_enospc(true);
            PersistOutcome::Durable
        },
    );
    assert!(rep_enospc.durability_unknown);
    journal.set_inject_enospc(false);

    let raw = std::fs::read_to_string(&jpath).unwrap();
    let has_contradictory_barrier = raw.lines().any(|line| {
        line.contains(&format!("\"tx_id\":{}", rep_enospc.tx_id))
            && line.contains("__tx_persisted__")
            && line.contains("ConfirmedApplied")
    });
    assert!(
        !has_contradictory_barrier,
        "ENOSPC during compact_skipped must never leave a ConfirmedApplied barrier on disk"
    );

    // 3. Subsequent clean tx with all-SkippedUnsupported commits cleanly.
    let rep_all_skip = engine.execute(
        TxRequest {
            target_profile_id: "quiet".to_string(),
            generation: 3,
            expected_resource_rev: 0,
            now_awake_ns: 300,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(ConfigurableStep::new(
                "ec.only_skipped",
                ApplyBehavior::SkippedUnsupported,
                CompensateBehavior::Swapped,
            ))],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_all_skip.outcome, TxOutcome::Committed);
    let replay_final = journal.replay_and_recover().unwrap();
    assert!(!replay_final.unresolved_tx_ids.contains(&rep_all_skip.tx_id));
}

/// F-09: AppliedButDurabilityUnknown returns TxOutcome::Unknown + TransitionStatus::Unknown;
/// CasOutcome::StaleRev during compensation maps to WriteState::Superseded + reconcile_with_winner
/// WITHOUT falsely degrading HardwareHealth::Degraded.
#[test]
fn f09_applied_durability_unknown_and_stale_rev_superseded_without_degraded_health() {
    let dir = tempfile::TempDir::new().unwrap();
    let jpath = dir.path().join("f09.jsonl");
    let store = Arc::new(StateStore::default());
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // Part A: AppliedButDurabilityUnknown -> TxOutcome::Unknown + mark_unknown_outcome().
    let r_dur = engine.execute(
        TxRequest {
            target_profile_id: "p_dur".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 10,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(ConfigurableStep::new(
                "ec.dur",
                ApplyBehavior::Applied,
                CompensateBehavior::Swapped,
            ))],
        },
        || PersistOutcome::AppliedButDurabilityUnknown {
            reason: "parent dir fsync failed".to_string(),
        },
    );
    assert_eq!(r_dur.outcome, TxOutcome::Unknown);
    assert!(r_dur.durability_unknown);
    assert_eq!(
        store.snapshot().transition_status,
        TransitionStatus::Unknown
    );

    // Part B: CasOutcome::StaleRev during rollback -> Superseded + reconcile_with_winner,
    // domain health remains Healthy (NOT Degraded), and journal replay accepts the transition.
    store.commit_transition(|st| {
        st.applied.durability_unknown = false;
        st.applied.mode_reapply_pending = false;
        st.observed
            .set_domain_health_preserving_poison("ec", HardwareHealth::Healthy);
    });
    let s1 = ConfigurableStep::new(
        "ec.stale",
        ApplyBehavior::Applied,
        CompensateBehavior::StaleRev(9),
    );
    let s1_reconciled = Arc::clone(&s1.reconciled);
    let s2 = ConfigurableStep::new(
        "ec.fail",
        ApplyBehavior::ApplyErr,
        CompensateBehavior::Swapped,
    );
    let r_stale = engine.execute(
        TxRequest {
            target_profile_id: "p_stale".to_string(),
            generation: 2,
            expected_resource_rev: 1,
            now_awake_ns: 20,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s1), Box::new(s2)],
        },
        || PersistOutcome::Durable,
    );
    assert!(r_stale.superseded);
    assert_eq!(r_stale.entries[0].state, WriteState::Superseded);
    assert_eq!(s1_reconciled.load(Ordering::SeqCst), 1);
    assert_eq!(
        store.snapshot().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Healthy),
        "CasOutcome::StaleRev must NOT degrade HardwareHealth to Degraded"
    );
    // Journal replay must accept ConfirmedApplied -> CompensationPending -> Superseded.
    journal
        .replay_and_recover()
        .expect("journal replay must accept StaleRev Superseded transition");
}

/// F-10: p0_latch / cancellation checked before EVERY step in ProfileTxEngine::execute,
/// and OdmTdpStep::compensate fails closed when the port lacks an atomic CAS primitive.
#[test]
fn f10_per_step_cancellation_and_odm_tdp_atomic_cas_fail_closed() {
    let dir = tempfile::TempDir::new().unwrap();
    let jpath = dir.path().join("f10.jsonl");
    let store = Arc::new(StateStore::default());
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::clone(&journal),
    ));

    // 1. Engage p0_latch during step 1 -> step 2 and step 3 MUST NOT execute; persist_fn not called.
    let mut s1 =
        ConfigurableStep::new("ec.s1", ApplyBehavior::Applied, CompensateBehavior::Swapped);
    let eng_hook = Arc::clone(&engine);
    s1.on_apply = Some(Arc::new(move || {
        eng_hook.set_p0_latch(true);
    }));
    let s2 = ConfigurableStep::new("ec.s2", ApplyBehavior::Applied, CompensateBehavior::Swapped);
    let s2_writes = Arc::clone(&s2.writes);
    let s3 = ConfigurableStep::new("ec.s3", ApplyBehavior::Applied, CompensateBehavior::Swapped);
    let s3_writes = Arc::clone(&s3.writes);
    let persist_called = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&persist_called);

    let rep = engine.execute(
        TxRequest {
            target_profile_id: "p_cancel".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s1), Box::new(s2), Box::new(s3)],
        },
        move || {
            pc.fetch_add(1, Ordering::SeqCst);
            PersistOutcome::Durable
        },
    );
    assert_eq!(s2_writes.load(Ordering::SeqCst), 0);
    assert_eq!(s3_writes.load(Ordering::SeqCst), 0);
    assert_eq!(persist_called.load(Ordering::SeqCst), 0);
    assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);
    assert!(rep.mode_reapply_pending);

    // 2. External cancel_check stops execution before step 1 (0 hardware writes).
    let ext_cancel = Arc::new(AtomicBool::new(true));
    let ec_flag = Arc::clone(&ext_cancel);
    let engine_ext = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal))
        .with_cancel_check(Arc::new(move || ec_flag.load(Ordering::Acquire)));
    let s_blocked = ConfigurableStep::new(
        "ec.blk",
        ApplyBehavior::Applied,
        CompensateBehavior::Swapped,
    );
    let sb_writes = Arc::clone(&s_blocked.writes);
    let rep_ext = engine_ext.execute(
        TxRequest {
            target_profile_id: "p_ext".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_blocked)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(sb_writes.load(Ordering::SeqCst), 0);
    assert_eq!(rep_ext.outcome, TxOutcome::RolledBack);

    // 3. OdmTdpStep::compensate on a port WITHOUT atomic_compare_and_swap_odm_tdp fails closed
    //    with 0 userspace write_odm_mode / write_tdp calls.
    struct NonAtomicOdmPort {
        tdp: Mutex<Vec<u32>>,
        odm: Mutex<Option<u8>>,
        writes: AtomicUsize,
        rev: AtomicU64,
    }
    impl OdmTdpHardwarePort for NonAtomicOdmPort {
        fn read_tdp(&self) -> Result<Vec<u32>, String> {
            Ok(self.tdp.lock().unwrap().clone())
        }
        fn write_tdp(&self, channels: &[u32]) -> Result<(), String> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            *self.tdp.lock().unwrap() = channels.to_vec();
            Ok(())
        }
        fn read_odm_mode(&self) -> Result<Option<u8>, String> {
            Ok(*self.odm.lock().unwrap())
        }
        fn write_odm_mode(&self, mode: u8) -> Result<(), String> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            *self.odm.lock().unwrap() = Some(mode);
            Ok(())
        }
        fn current_resource_rev(&self) -> u64 {
            self.rev.load(Ordering::Acquire)
        }
        fn is_thermal_override_active(&self) -> bool {
            false
        }
    }

    let port = Arc::new(NonAtomicOdmPort {
        tdp: Mutex::new(vec![25, 30, 35]),
        odm: Mutex::new(Some(1)),
        writes: AtomicUsize::new(0),
        rev: AtomicU64::new(1),
    });
    let step = OdmTdpStep::new(Arc::clone(&port), 2, vec![45, 55, 65]);
    let base = step.capture_baseline().unwrap();
    let target = step.planned_target();
    let writes_before = port.writes.load(Ordering::SeqCst);
    let cas = step.compensate(&base, &target, 1);
    assert!(
        matches!(cas, CasOutcome::Failed(_)),
        "expected fail-closed CasOutcome::Failed without atomic CAS, got {cas:?}"
    );
    assert_eq!(
        port.writes.load(Ordering::SeqCst),
        writes_before,
        "fail-closed compensate must perform 0 userspace hardware writes"
    );
}

/// F-36: TxJournal rejects symlinks and non-regular files (e.g. FIFO) with O_NOFOLLOW | O_NONBLOCK
/// + fstat, and ensure_parent_dir_durable propagates directory errors.
#[cfg(unix)]
#[test]
fn f36_tx_journal_rejects_symlink_and_fifo_and_propagates_parent_dir_error() {
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use ucc_daemon_core::ensure_parent_dir_durable;

    let dir = tempfile::TempDir::new().unwrap();
    let victim = dir.path().join("victim.txt");
    std::fs::write(&victim, "DO_NOT_TOUCH").unwrap();
    let link_path = dir.path().join("journal_link.jsonl");
    symlink(&victim, &link_path).unwrap();

    let j_link = TxJournal::new(&link_path);
    let entry = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey::new("ec.tdp"),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(25),
        target_value: ResourceValue::U64(45),
        state: WriteState::NotStarted,
    };
    assert!(
        j_link.append_durable(1, &entry).is_err(),
        "append_durable must reject symlink"
    );
    assert!(
        j_link.replay_and_recover().is_err(),
        "replay_and_recover must reject symlink"
    );
    assert!(j_link.compact(&[]).is_err(), "compact must reject symlink");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "DO_NOT_TOUCH");

    // FIFO test (must fail non-blockingly via O_NONBLOCK + fstat, never hang).
    let fifo_path = dir.path().join("journal.fifo");
    let status = Command::new("mkfifo").arg(&fifo_path).status().unwrap();
    assert!(status.success(), "mkfifo failed");
    let j_fifo = TxJournal::new(&fifo_path);
    assert!(
        j_fifo.replay_and_recover().is_err(),
        "replay_and_recover must reject FIFO non-blockingly"
    );

    // ensure_parent_dir_durable must propagate errors (parent is a regular file, not a dir).
    let invalid_child = victim.join("child.jsonl");
    assert!(
        ensure_parent_dir_durable(&invalid_child).is_err(),
        "ensure_parent_dir_durable must propagate error when parent is not a directory"
    );
    // R4-3: relative path without explicit parent must fsync "." without error.
    assert!(
        ensure_parent_dir_durable(std::path::Path::new("relative_journal.jsonl")).is_ok(),
        "ensure_parent_dir_durable must handle relative path without parent"
    );
}

/// F-05: TxJournal records optional boot_id, detects tampering via checksum, distinguishes
/// current-boot vs prior-boot unresolved transactions, and remains backwards-compatible with v1.
#[test]
fn f05_tx_journal_boot_id_distinguishes_prior_boot_and_preserves_v1_compat() {
    let dir = tempfile::TempDir::new().unwrap();
    let jpath = dir.path().join("boot_id.jsonl");
    let boot_a: [u8; 16] = [0xAA; 16];
    let boot_b: [u8; 16] = [0xBB; 16];

    let entry = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey::new("ec.tdp"),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(25),
        target_value: ResourceValue::U64(45),
        state: WriteState::Dispatched,
    };

    // 1. Boot A writes an unfinished tx.
    let j_a = TxJournal::new_with_boot_id(&jpath, boot_a);
    j_a.append_durable(1, &entry).expect("append in boot A");

    // 2. Same-boot restart (Boot A) -> unresolved_current_boot_tx_ids = [1], prior = [].
    let rep_same = TxJournal::new_with_boot_id(&jpath, boot_a)
        .replay_and_recover()
        .expect("replay boot A");
    assert_eq!(rep_same.unresolved_tx_ids, vec![1]);
    assert_eq!(rep_same.unresolved_current_boot_tx_ids, vec![1]);
    assert!(rep_same.unresolved_prior_boot_tx_ids.is_empty());
    assert_eq!(rep_same.tx_boot_ids.get(&1), Some(&boot_a));

    // 3. Cross-boot restart (Boot B) -> unresolved_prior_boot_tx_ids = [1], current = [].
    let rep_next = TxJournal::new_with_boot_id(&jpath, boot_b)
        .replay_and_recover()
        .expect("replay boot B");
    assert_eq!(rep_next.unresolved_tx_ids, vec![1]);
    assert_eq!(rep_next.unresolved_prior_boot_tx_ids, vec![1]);
    assert!(rep_next.unresolved_current_boot_tx_ids.is_empty());
    assert_eq!(rep_next.tx_boot_ids.get(&1), Some(&boot_a));

    // 4. Tampering with boot_id hex fails checksum fail-closed.
    let raw = std::fs::read_to_string(&jpath).unwrap();
    let tampered = raw.replace(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    assert_ne!(raw, tampered);
    let tampered_path = dir.path().join("tampered_boot_id.jsonl");
    std::fs::write(&tampered_path, tampered).unwrap();
    assert!(
        TxJournal::new_with_boot_id(&tampered_path, boot_b)
            .replay_and_recover()
            .is_err(),
        "tampering with boot_id must fail checksum verification"
    );

    // 5. Legacy v1 record (no boot_id field) replays cleanly under both legacy and boot_id journals.
    let v1_path = dir.path().join("legacy_v1.jsonl");
    let j_v1 = TxJournal::new(&v1_path);
    j_v1.append_durable(7, &entry).expect("append legacy v1");
    let v1_raw = std::fs::read_to_string(&v1_path).unwrap();
    assert!(!v1_raw.contains("boot_id"), "v1 journal must omit boot_id");
    let rep_v1_in_boot_b = TxJournal::new_with_boot_id(&v1_path, boot_b)
        .replay_and_recover()
        .expect("replay v1 under boot B");
    assert_eq!(rep_v1_in_boot_b.unresolved_tx_ids, vec![7]);
    assert_eq!(rep_v1_in_boot_b.unresolved_prior_boot_tx_ids, vec![7]);
    assert!(rep_v1_in_boot_b.tx_boot_ids.is_empty());
}

/// R4-1: Single-step and all-StaleRev transactions must write a `WriteState::Superseded`
/// phase-4 barrier and leave 0 unresolved_tx_ids after `replay_and_recover`.
#[test]
fn r4_1_single_step_and_all_stale_rev_writes_superseded_barrier_with_zero_unresolved() {
    let dir = tempfile::TempDir::new().unwrap();
    let jpath = dir.path().join("r4_1.jsonl");
    let store = Arc::new(StateStore::default());
    let journal = Arc::new(TxJournal::new(&jpath));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // 1. Single-step StaleRev transaction.
    let s1 = ConfigurableStep::new(
        "ec.single_stale",
        ApplyBehavior::Applied,
        CompensateBehavior::StaleRev(7),
    );
    let s1_reconciled = Arc::clone(&s1.reconciled);
    let rep_single = engine.execute(
        TxRequest {
            target_profile_id: "p_single_stale".to_string(),
            generation: 1,
            expected_resource_rev: 1,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s1)],
        },
        || PersistOutcome::StaleRevision {
            expected: 1,
            actual: 7,
        },
    );
    assert!(rep_single.superseded);
    assert_eq!(rep_single.entries[0].state, WriteState::Superseded);
    assert_eq!(s1_reconciled.load(Ordering::SeqCst), 1);

    // 2. Multi-step all-StaleRev transaction.
    let m1 = ConfigurableStep::new(
        "ec.multi_stale_1",
        ApplyBehavior::Applied,
        CompensateBehavior::StaleRev(8),
    );
    let m2 = ConfigurableStep::new(
        "ec.multi_stale_2",
        ApplyBehavior::Applied,
        CompensateBehavior::StaleRev(8),
    );
    let rep_multi = engine.execute(
        TxRequest {
            target_profile_id: "p_multi_stale".to_string(),
            generation: 2,
            expected_resource_rev: 1,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(m1), Box::new(m2)],
        },
        || PersistOutcome::NotApplied {
            reason: "persist rejected".to_string(),
        },
    );
    assert!(rep_multi.superseded);
    assert!(rep_multi
        .entries
        .iter()
        .all(|e| e.state == WriteState::Superseded));

    let raw = std::fs::read_to_string(&jpath).unwrap();
    for tx_id in [rep_single.tx_id, rep_multi.tx_id] {
        let tx_tag = format!("\"tx_id\":{tx_id}");
        assert!(
            raw.lines().any(|line| {
                line.contains(&tx_tag)
                    && line.contains("__tx_persisted__")
                    && line.contains("Superseded")
            }),
            "tx {tx_id} must persist a Superseded phase-4 barrier"
        );
        assert!(
            !raw.lines().any(|line| {
                line.contains(&tx_tag)
                    && line.contains("__tx_persisted__")
                    && line.contains("CompensationFailed")
            }),
            "tx {tx_id} must NOT persist a CompensationFailed barrier"
        );
    }

    let replay = journal
        .replay_and_recover()
        .expect("replay after StaleRev transactions");
    assert!(
        replay.unresolved_tx_ids.is_empty(),
        "StaleRev transactions must leave 0 unresolved_tx_ids, got {:?}",
        replay.unresolved_tx_ids
    );
}

/// R4-2: `p0_latch` cancellation during compensation after `CompensationFailed` must never
/// return `RolledBack` and must preserve degraded domain health; cancellation after `StaleRev`
/// with `reconcile_with_winner` error must force `TxOutcome::Unknown` + `TransitionStatus::Unknown`
/// + `HardwareHealth::Unknown`.
#[test]
fn r4_2_p0_latch_cancel_after_comp_failed_and_stale_rev_reconcile_error() {
    // Part A: p0_latch engaged during CompensationFailed step.
    let dir_a = tempfile::TempDir::new().unwrap();
    let jpath_a = dir_a.path().join("r4_2_a.jsonl");
    let store_a = Arc::new(StateStore::default());
    store_a.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
        st.observed
            .set_domain_health_preserving_poison("ec", HardwareHealth::Healthy);
    });
    let journal_a = Arc::new(TxJournal::new(&jpath_a));
    let engine_a = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store_a),
        Arc::clone(&journal_a),
    ));

    let s1 = ConfigurableStep::new(
        "ec.skipped",
        ApplyBehavior::SkippedUnsupported,
        CompensateBehavior::Swapped,
    );
    let mut s2 = ConfigurableStep::new(
        "ec.comp_fail",
        ApplyBehavior::Applied,
        CompensateBehavior::Failed,
    );
    let eng_a_hook = Arc::clone(&engine_a);
    s2.on_compensate = Some(Arc::new(move || {
        eng_a_hook.set_p0_latch(true);
    }));

    let rep_a = engine_a.execute(
        TxRequest {
            target_profile_id: "p_comp_fail_cancel".to_string(),
            generation: 1,
            expected_resource_rev: 1,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s1), Box::new(s2)],
        },
        || PersistOutcome::NotApplied {
            reason: "persist failed".to_string(),
        },
    );
    assert_ne!(
        rep_a.outcome,
        TxOutcome::RolledBack,
        "p0_latch cancel after CompensationFailed must never return RolledBack"
    );
    assert_eq!(rep_a.outcome, TxOutcome::PartiallyApplied);
    assert!(rep_a.mode_reapply_pending);
    assert_eq!(
        store_a.snapshot().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Degraded),
        "degraded domain health must be preserved on p0_latch cancel"
    );
    assert_eq!(
        store_a.snapshot().transition_status,
        TransitionStatus::PartialDegraded
    );

    // Part B: p0_latch engaged during StaleRev reconcile_with_winner error.
    let dir_b = tempfile::TempDir::new().unwrap();
    let jpath_b = dir_b.path().join("r4_2_b.jsonl");
    let store_b = Arc::new(StateStore::default());
    store_b.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
        st.observed
            .set_domain_health_preserving_poison("ec", HardwareHealth::Healthy);
    });
    let journal_b = Arc::new(TxJournal::new(&jpath_b));
    let engine_b = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store_b),
        Arc::clone(&journal_b),
    ));

    let b1 = ConfigurableStep::new(
        "ec.skipped",
        ApplyBehavior::SkippedUnsupported,
        CompensateBehavior::Swapped,
    );
    let mut b2 = ConfigurableStep::new(
        "ec.stale_reconcile_err",
        ApplyBehavior::Applied,
        CompensateBehavior::StaleRev(9),
    );
    b2.reconcile_fails = true;
    let eng_b_hook = Arc::clone(&engine_b);
    b2.on_reconcile = Some(Arc::new(move || {
        eng_b_hook.set_p0_latch(true);
    }));

    let rep_b = engine_b.execute(
        TxRequest {
            target_profile_id: "p_stale_err_cancel".to_string(),
            generation: 1,
            expected_resource_rev: 1,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(b1), Box::new(b2)],
        },
        || PersistOutcome::NotApplied {
            reason: "persist failed".to_string(),
        },
    );
    assert_eq!(
        rep_b.outcome,
        TxOutcome::Unknown,
        "p0_latch cancel after StaleRev reconcile_with_winner error must force Unknown"
    );
    assert!(rep_b.mode_reapply_pending);
    assert_eq!(
        store_b.snapshot().transition_status,
        TransitionStatus::Unknown
    );
    assert_eq!(
        store_b.snapshot().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Unknown),
        "unknown domain health must be applied on p0_latch cancel"
    );
}

/// W1-07 (RC-P04): Idempotency sidecar reader rejects Unix FIFOs non-blockingly with
/// `InvalidInput` (never hangs) and rejects oversized files (`MAX_SIDECAR_BYTES + 1`) with
/// `InvalidData`.
#[cfg(unix)]
#[test]
fn w1_07_idempotency_sidecar_rejects_fifo_and_oversized_file() {
    use std::fs::File;
    use std::io::ErrorKind;
    use std::process::Command;
    use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
    use ucc_daemon_core::{
        ActionExecutor, ArbiterLimits, CapabilityRegistry, EventBus, HardwareArbiter, LeaseManager,
    };

    const MAX_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;

    let make_executor = || {
        let store = Arc::new(StateStore::default());
        let leases = Arc::new(LeaseManager::default());
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let caps = Arc::new(CapabilityRegistry::default());
        let events = Arc::new(EventBus::new());
        let clock = Arc::new(MockDeterministicClock::new([0x55; 16], 1_000, 1_000, 0));
        ActionExecutor::new(
            store,
            leases,
            arbiter,
            caps,
            events,
            clock as Arc<dyn DeterministicClock>,
            false,
        )
    };

    let dir = tempfile::TempDir::new().unwrap();

    // 1. FIFO must fail immediately with ErrorKind::InvalidInput (O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC + fstat).
    let fifo_path = dir.path().join("idempotency_sidecar.fifo");
    let status = Command::new("mkfifo").arg(&fifo_path).status().unwrap();
    assert!(status.success(), "mkfifo failed");
    let fifo_err = match make_executor().with_idempotency_store(&fifo_path) {
        Ok(_) => panic!("FIFO idempotency sidecar must be rejected"),
        Err(err) => err,
    };
    assert_eq!(
        fifo_err.kind(),
        ErrorKind::InvalidInput,
        "expected InvalidInput for FIFO sidecar, got: {fifo_err}"
    );

    // 2. Oversized regular file (MAX_SIDECAR_BYTES + 1) must fail with ErrorKind::InvalidData.
    let oversized_path = dir.path().join("idempotency_oversized.json");
    let f = File::create(&oversized_path).unwrap();
    f.set_len(MAX_SIDECAR_BYTES + 1).unwrap();
    drop(f);
    let size_err = match make_executor().with_idempotency_store(&oversized_path) {
        Ok(_) => panic!("oversized idempotency sidecar must be rejected"),
        Err(err) => err,
    };
    assert_eq!(
        size_err.kind(),
        ErrorKind::InvalidData,
        "expected InvalidData for oversized sidecar, got: {size_err}"
    );
}
