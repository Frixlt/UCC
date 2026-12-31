// SPDX-License-Identifier: GPL-3.0-or-later
//! Saga `ProfileTxEngine`, `OdmTdpStep`, `FaultyTxStep` matrix, `StaleRevision`, `Superseded`,
//! and durable `TxJournal` (ENOSPC, safe `set_len` torn-tail, schema downgrade fail-closed, compaction).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome};
use ucc_daemon_core::{
    HardwareDomain, OdmTdpHardwarePort, OdmTdpStep, PersistOutcome, ProfileTxEngine, StateStore,
    StepApplyOutcome, StepError, TransitionStatus, TxJournal, TxRequest, TxStep,
};

fn unique_temp_journal(tag: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().expect("create temp journal dir");
    let p = dir.path().join(format!("{tag}.jsonl"));
    (dir, p)
}

struct MockOdmTdpPort {
    tdp: Mutex<Vec<u32>>,
    odm: Mutex<Option<u8>>,
    ops: Mutex<Vec<String>>,
    rev: AtomicU64,
    thermal_override: AtomicBool,
}

impl MockOdmTdpPort {
    fn new(tdp: Vec<u32>, odm: Option<u8>) -> Self {
        Self {
            tdp: Mutex::new(tdp),
            odm: Mutex::new(odm),
            ops: Mutex::new(Vec::new()),
            rev: AtomicU64::new(1),
            thermal_override: AtomicBool::new(false),
        }
    }
}

impl OdmTdpHardwarePort for MockOdmTdpPort {
    fn read_tdp(&self) -> Result<Vec<u32>, String> {
        Ok(self.tdp.lock().unwrap().clone())
    }
    fn write_tdp(&self, channels: &[u32]) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(format!("write_tdp({channels:?})"));
        *self.tdp.lock().unwrap() = channels.to_vec();
        Ok(())
    }
    fn read_odm_mode(&self) -> Result<Option<u8>, String> {
        Ok(*self.odm.lock().unwrap())
    }
    fn write_odm_mode(&self, mode: u8) -> Result<(), String> {
        self.ops.lock().unwrap().push(format!("write_odm({mode})"));
        // Simulate EC resetting TDP when ODM mode changes.
        *self.tdp.lock().unwrap() = vec![15, 15, 15];
        *self.odm.lock().unwrap() = Some(mode);
        Ok(())
    }
    fn current_resource_rev(&self) -> u64 {
        self.rev.load(Ordering::Acquire)
    }
    fn is_thermal_override_active(&self) -> bool {
        self.thermal_override.load(Ordering::Acquire)
    }
    fn atomic_compare_and_swap_odm_tdp(
        &self,
        expected_odm: Option<u8>,
        expected_tdp: &[u32],
        baseline_odm: Option<u8>,
        baseline_tdp: &[u32],
        expected_resource_rev: u64,
    ) -> Option<CasOutcome> {
        let mut tdp = self.tdp.lock().unwrap();
        let mut odm = self.odm.lock().unwrap();
        let actual_rev = self.rev.load(Ordering::Acquire);
        if actual_rev != expected_resource_rev {
            return Some(CasOutcome::StaleRev { actual_rev });
        }
        if self.thermal_override.load(Ordering::Acquire) {
            return Some(CasOutcome::Conflict {
                observed: ResourceValue::Bool(false),
            });
        }
        let at_base = *tdp == baseline_tdp && baseline_odm.is_none_or(|m| *odm == Some(m));
        if at_base {
            return Some(CasOutcome::AlreadyBaseline);
        }
        let odm_conflict =
            matches!((*odm, expected_odm), (Some(l), Some(t)) if l != t && Some(l) != baseline_odm);
        if (*tdp != baseline_tdp && *tdp != expected_tdp) || odm_conflict {
            return Some(CasOutcome::Conflict {
                observed: ResourceValue::Bool(false),
            });
        }
        if let Some(mode) = baseline_odm {
            *odm = Some(mode);
        }
        *tdp = baseline_tdp.to_vec();
        Some(CasOutcome::Swapped)
    }
}

#[test]
fn odm_tdp_step_double_writes_and_rolls_back_both_odm_and_tdp_on_stale_revision() {
    let port = Arc::new(MockOdmTdpPort::new(vec![25, 30, 35], Some(1)));
    let store = Arc::new(StateStore::default());
    let (_dir, journal_path) = unique_temp_journal("odm_tdp");
    let journal = Arc::new(TxJournal::new(&journal_path));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    let step = OdmTdpStep::new(Arc::clone(&port), 2, vec![45, 55, 65]);
    let report = engine.execute(
        TxRequest {
            target_profile_id: "perf".to_string(),
            generation: 1,
            expected_resource_rev: 1,
            now_awake_ns: 10_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(report.outcome, TxOutcome::Committed);
    assert_eq!(port.read_tdp().unwrap(), vec![45, 55, 65]);
    assert_eq!(
        *port.ops.lock().unwrap(),
        vec![
            "write_tdp([45, 55, 65])".to_string(),
            "write_odm(2)".to_string(),
            "write_tdp([45, 55, 65])".to_string(),
        ]
    );

    // ODM-only change (same TDP) rolled back on StaleRevision must restore ODM = 2 (not skip!).
    let step_odm_only = OdmTdpStep::new(Arc::clone(&port), 0, vec![45, 55, 65]);
    let stale_rep = engine.execute(
        TxRequest {
            target_profile_id: "quiet".to_string(),
            generation: 2,
            expected_resource_rev: 1,
            now_awake_ns: 20_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step_odm_only)],
        },
        || PersistOutcome::StaleRevision {
            expected: 1,
            actual: 2,
        },
    );
    assert_eq!(stale_rep.outcome, TxOutcome::RolledBack);
    assert_eq!(port.read_tdp().unwrap(), vec![45, 55, 65]);
    assert_eq!(port.read_odm_mode().unwrap(), Some(2));
}

#[derive(Clone, Copy)]
enum FaultMode {
    Ok,
    BaselineErr,
    ApplyErr,
    ReadbackMismatch,
    Timeout,
    RollbackErr,
    ThermalOverrideConflict,
}

struct FaultyTxStep {
    key: &'static str,
    mode: FaultMode,
    writes: Arc<AtomicUsize>,
    compensated: Arc<AtomicUsize>,
    compensate_attempts: Arc<AtomicUsize>,
    reconciled: Arc<AtomicUsize>,
    on_apply_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl FaultyTxStep {
    fn new(key: &'static str, mode: FaultMode) -> Self {
        Self {
            key,
            mode,
            writes: Arc::new(AtomicUsize::new(0)),
            compensated: Arc::new(AtomicUsize::new(0)),
            compensate_attempts: Arc::new(AtomicUsize::new(0)),
            reconciled: Arc::new(AtomicUsize::new(0)),
            on_apply_hook: None,
        }
    }
}

impl TxStep for FaultyTxStep {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new(self.key)
    }
    fn domain(&self) -> HardwareDomain {
        HardwareDomain::Ec
    }
    fn planned_target(&self) -> ResourceValue {
        ResourceValue::I64(20)
    }
    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        if matches!(self.mode, FaultMode::BaselineErr) {
            return Err(StepError::BaselineError("ec unreadable".to_string()));
        }
        Ok(ResourceValue::I64(10))
    }
    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        if let Some(hook) = &self.on_apply_hook {
            hook();
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            FaultMode::ApplyErr => Err(StepError::ApplyError("io error".to_string())),
            FaultMode::Timeout => Err(StepError::Timeout("ec timeout".to_string())),
            _ => Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::I64(20),
            }),
        }
    }
    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError> {
        if matches!(self.mode, FaultMode::ReadbackMismatch) {
            return Err(StepError::ReadbackMismatch {
                expected: expected.clone(),
                observed: ResourceValue::I64(99),
            });
        }
        Ok(())
    }
    fn compensate(
        &self,
        _baseline: &ResourceValue,
        _target: &ResourceValue,
        _expected_resource_rev: u64,
    ) -> CasOutcome {
        self.compensate_attempts.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            FaultMode::RollbackErr => CasOutcome::Failed("rollback io error".to_string()),
            FaultMode::ThermalOverrideConflict => CasOutcome::Conflict {
                observed: ResourceValue::I64(100),
            },
            _ => {
                self.compensated.fetch_add(1, Ordering::SeqCst);
                CasOutcome::Swapped
            }
        }
    }
    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        self.reconciled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn faulty_tx_step_matrix_timeout_no_blind_rollback_and_superseded() {
    let store = Arc::new(StateStore::default());
    let (_dir, journal_path) = unique_temp_journal("fault_matrix");
    let journal = Arc::new(TxJournal::new(&journal_path));
    let engine = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::clone(&journal),
    ));

    // 1. BaselineErr -> RolledBack, 0 writes.
    let s_base = FaultyTxStep::new("ec.base", FaultMode::BaselineErr);
    let w_base = Arc::clone(&s_base.writes);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p1".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_base)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::RolledBack);
    assert_eq!(w_base.load(Ordering::SeqCst), 0);

    // 2. ApplyErr on step 2 -> step 1 compensated.
    let s1 = FaultyTxStep::new("ec.s1", FaultMode::Ok);
    let s1_comp = Arc::clone(&s1.compensated);
    let s2 = FaultyTxStep::new("ec.s2", FaultMode::ApplyErr);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p2".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s1), Box::new(s2)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::RolledBack);
    assert_eq!(s1_comp.load(Ordering::SeqCst), 1);

    // 3. ReadbackMismatch -> TxOutcome::Unknown WITHOUT auto-compensation (`C04`, P1-16).
    let s_rb = FaultyTxStep::new("ec.rb", FaultMode::ReadbackMismatch);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p3".to_string(),
            generation: 3,
            expected_resource_rev: 0,
            now_awake_ns: 3,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_rb)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::Unknown);

    // 4. Timeout (OutcomeUnknown) -> TxOutcome::Unknown WITHOUT auto-compensation before retire (`C04`).
    let s_to = FaultyTxStep::new("ec.to", FaultMode::Timeout);
    let s_to_comp = Arc::clone(&s_to.compensated);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p4".to_string(),
            generation: 4,
            expected_resource_rev: 0,
            now_awake_ns: 4,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_to)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::Unknown);
    assert!(r.mode_reapply_pending);
    assert_eq!(s_to_comp.load(Ordering::SeqCst), 0);

    // 5a. RollbackErr -> PartiallyApplied + mode_reapply_pending = true.
    store.commit_transition(|st| st.applied.mode_reapply_pending = false);
    assert!(!store.snapshot().applied.mode_reapply_pending);
    let s_rbe = FaultyTxStep::new("ec.rbe", FaultMode::RollbackErr);
    let s_fail0 = FaultyTxStep::new("ec.fail0", FaultMode::ApplyErr);
    let r_rbe = engine.execute(
        TxRequest {
            target_profile_id: "p5a".to_string(),
            generation: 5,
            expected_resource_rev: 0,
            now_awake_ns: 5,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_rbe), Box::new(s_fail0)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r_rbe.outcome, TxOutcome::PartiallyApplied);
    assert!(r_rbe.mode_reapply_pending);

    // 5b. EC thermal override conflict -> PartiallyApplied without overwriting override.
    store.commit_transition(|st| st.applied.mode_reapply_pending = false);
    assert!(!store.snapshot().applied.mode_reapply_pending);
    let s_ov = FaultyTxStep::new("ec.fan", FaultMode::ThermalOverrideConflict);
    let s_ov_comp = Arc::clone(&s_ov.compensated);
    let s_ov_attempts = Arc::clone(&s_ov.compensate_attempts);
    let s_fail = FaultyTxStep::new("ec.fail", FaultMode::ApplyErr);
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p5".to_string(),
            generation: 5,
            expected_resource_rev: 0,
            now_awake_ns: 5,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_ov), Box::new(s_fail)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(r.outcome, TxOutcome::PartiallyApplied);
    assert!(r.mode_reapply_pending);
    assert_eq!(s_ov_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(s_ov_comp.load(Ordering::SeqCst), 0);

    // 6. Superseded mid-transaction -> reconcile_with_winner, NOT blind rollback.
    let mut s_sup = FaultyTxStep::new("ec.sup", FaultMode::Ok);
    let s_sup_comp = Arc::clone(&s_sup.compensated);
    let s_sup_rec = Arc::clone(&s_sup.reconciled);
    let eng_c = Arc::clone(&engine);
    s_sup.on_apply_hook = Some(Arc::new(move || {
        eng_c.advance_profile_gen(99);
    }));
    let r = engine.execute(
        TxRequest {
            target_profile_id: "p6".to_string(),
            generation: 6,
            expected_resource_rev: 0,
            now_awake_ns: 6,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s_sup)],
        },
        || PersistOutcome::Durable,
    );
    assert!(r.superseded);
    assert_eq!(s_sup_rec.load(Ordering::SeqCst), 1);
    assert_eq!(s_sup_comp.load(Ordering::SeqCst), 0);

    // 7. AppliedButDurabilityUnknown & RecoveryRequired sync StateStore (`F-09` / `C05`).
    let r_dur = engine.execute(
        TxRequest {
            target_profile_id: "p8".to_string(),
            generation: 100,
            expected_resource_rev: 0,
            now_awake_ns: 8,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(FaultyTxStep::new("ec.dur", FaultMode::Ok))],
        },
        || PersistOutcome::AppliedButDurabilityUnknown {
            reason: "dir fsync EIO".to_string(),
        },
    );
    assert_eq!(r_dur.outcome, TxOutcome::Unknown);
    assert!(r_dur.durability_unknown);
    assert_eq!(store.snapshot().desired.revisions.profile_gen, 100);
    assert!(store.snapshot().applied.durability_unknown);
    assert_eq!(
        store.snapshot().transition_status,
        TransitionStatus::Unknown
    );
    // AppliedButDurabilityUnknown must remain unresolved in the durable journal across restart.
    let rec_after_dur = journal.replay_and_recover().expect("replay after dur");
    assert!(
        rec_after_dur.unresolved_tx_ids.contains(&r_dur.tx_id),
        "AppliedButDurabilityUnknown tx {} must stay unresolved in journal",
        r_dur.tx_id
    );

    // Reset durability_unknown before RecoveryRequired so the assertion below is non-vacuous.
    store.commit_transition(|st| st.applied.durability_unknown = false);
    assert!(!store.snapshot().applied.durability_unknown);

    let r_rec = engine.execute(
        TxRequest {
            target_profile_id: "p9".to_string(),
            generation: 101,
            expected_resource_rev: 0,
            now_awake_ns: 9,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(FaultyTxStep::new("ec.rec", FaultMode::Ok))],
        },
        || PersistOutcome::RecoveryRequired {
            reason: "post-verify mismatch".to_string(),
        },
    );
    assert_eq!(r_rec.outcome, TxOutcome::Unknown);
    assert!(r_rec.durability_unknown);
    assert!(store.snapshot().applied.durability_unknown);
}

#[test]
fn tx_journal_enospc_torn_tail_downgrade_fail_closed_and_tx_id_resume() {
    let store = Arc::new(StateStore::default());
    let (_dir, journal_path) = unique_temp_journal("enospc_torn");
    let journal = Arc::new(TxJournal::new(&journal_path));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // ENOSPC fails closed before hardware write.
    journal.set_inject_enospc(true);
    let step = FaultyTxStep::new("ec.enospc", FaultMode::Ok);
    let writes = Arc::clone(&step.writes);
    let rep = engine.execute(
        TxRequest {
            target_profile_id: "p_enospc".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(step)],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep.outcome, TxOutcome::RolledBack);
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    // Clean tx -> tx_id = 2, then append torn tail and recover via safe set_len.
    journal.set_inject_enospc(false);
    let ok_rep = engine.execute(
        TxRequest {
            target_profile_id: "p_ok".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(FaultyTxStep::new("ec.ok", FaultMode::Ok))],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(ok_rep.outcome, TxOutcome::Committed);

    {
        let mut f = OpenOptions::new().append(true).open(&journal_path).unwrap();
        f.write_all(b"{\"schema_version\":1,\"tx_id\":99,\"torn")
            .unwrap();
        f.sync_all().unwrap();
    }
    let replay = journal.replay_and_recover().expect("torn tail recovery");
    assert!(replay.truncated_torn_tail);
    assert_eq!(replay.max_tx_id, ok_rep.tx_id);

    // New engine instance resumes next_tx_id > max_tx_id (no tx_id collision across restarts!).
    let engine2 = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));
    let rep2 = engine2.execute(
        TxRequest {
            target_profile_id: "p_ok2".to_string(),
            generation: 3,
            expected_resource_rev: 0,
            now_awake_ns: 300,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(FaultyTxStep::new("ec.ok2", FaultMode::Ok))],
        },
        || PersistOutcome::Durable,
    );
    assert!(rep2.tx_id > ok_rep.tx_id);

    // Atomic compaction removes resolved transactions.
    journal.compact(&[]).expect("compact");
    assert!(journal
        .replay_and_recover()
        .unwrap()
        .valid_entries
        .is_empty());

    // Downgrade guard: schema_version = 2 on the LAST line must FAIL CLOSED (not be truncated!).
    {
        let mut f = OpenOptions::new().append(true).open(&journal_path).unwrap();
        f.write_all(b"{\"schema_version\":2,\"tx_id\":10,\"future_field\":true}\n")
            .unwrap();
        f.sync_all().unwrap();
    }
    assert!(journal.replay_and_recover().is_err());
}
