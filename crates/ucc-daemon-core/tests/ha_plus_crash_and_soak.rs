// SPDX-License-Identifier: GPL-3.0-or-later
//! HA+-05 (Crash Consistency & Durability Fault Injection) and
//! HA+-06 (Resource Exhaustion, P0 Saturation Safety, & Long-Running Stability Soak).

mod common;
use common::BoundedBarrier as Barrier;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(target_os = "linux")]
use ucc_contracts::{
    CallerPrincipal, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, SessionIdentity,
};
use ucc_contracts::{JournalEntry, LifecycleState, OpId, ResourceKey, ResourceValue, WriteState};
use ucc_daemon_core::arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
};
use ucc_daemon_core::journal::{TxJournal, MAX_JOURNAL_BYTES};
#[cfg(target_os = "linux")]
use ucc_daemon_core::lease::{LeaseManager, LeaseQuotas};
use ucc_daemon_core::lifecycle::{LifecycleCoordinator, P0SafetyHardwarePort};
use ucc_daemon_core::state::{StateSnapshot, StateStore};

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

#[cfg(target_os = "linux")]
fn read_proc_metric_kib(prefix: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

/// HA+-06 Critical Safety Proof: Even when the `Ec` P0 queue is 100% saturated (`p0_limit` full)
/// by older-epoch P0 tasks, a mandatory `LifecycleCoordinator::shutdown()` (which advances epoch
/// via `engage_p0_fence`) MUST evict stale-epoch P0 tasks with `StaleEpoch`, MUST NOT get
/// `QueueFull`, and MUST execute the full M16 safety triad (`set_pwup -> set_mode_enable -> set_fans_auto`).
#[test]
fn ha_plus_06_saturated_p0_queue_never_drops_mandatory_shutdown_safety_triad() {
    let lim = ArbiterLimits {
        p0_limit: 2,
        ..ArbiterLimits::default()
    };
    let arbiter = Arc::new(HardwareArbiter::new(lim));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    struct BarrierGuard(Option<Arc<Barrier>>);
    impl BarrierGuard {
        fn release(mut self) {
            if let Some(b) = self.0.take() {
                b.wait();
            }
        }
    }
    impl Drop for BarrierGuard {
        fn drop(&mut self) {
            if let Some(b) = self.0.take() {
                b.release_best_effort();
            }
        }
    }

    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(1000),
    );
    lc.mark_running(false).expect("mark running");

    // Warm up the lazy Ec worker thread so cold spawn latency never eats into budgets.
    arbiter
        .execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            |_| {},
        )
        .expect("warm up Ec worker");

    // Pre-spawn shutdown_thr onto a channel so OS thread creation latency never eats
    // into the 250 ms P0 budget and dropping the sender on panic unblocks shutdown_thr.
    let port = Arc::new(RecordingP0Port {
        steps: Mutex::new(Vec::new()),
    });
    let (start_shutdown_tx, start_shutdown_rx) = std::sync::mpsc::channel::<()>();
    let port_c = Arc::clone(&port);
    let shutdown_thr = std::thread::spawn(move || {
        if start_shutdown_rx.recv().is_err() {
            return None;
        }
        Some(lc.shutdown(port_c))
    });

    // Hold the Ec worker on a bounded entered channel + guarded release barrier.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let release = Arc::new(Barrier::new(2));
    let r_c = Arc::clone(&release);
    let arb_hold = Arc::clone(&arbiter);
    let hold_thr = std::thread::spawn(move || {
        arb_hold.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_| {
                let _ = entered_tx.send(());
                r_c.wait();
                Ok::<_, ()>(())
            },
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for Ec hold_thr to enter");
    let release_guard = BarrierGuard(Some(Arc::clone(&release)));

    // Saturate Ec P0 lane with 2 older-epoch P0 tasks.
    let mut old_p0_threads = Vec::new();
    for _ in 0..2 {
        let a = Arc::clone(&arbiter);
        old_p0_threads.push(std::thread::spawn(move || {
            a.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P0Safety,
                None,
                Duration::from_secs(2),
                |_| Ok::<_, ()>(()),
            )
        }));
    }
    // Deterministically wait until both stale P0 tasks are queued (bounded deadline).
    let q_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 2 {
        assert!(
            std::time::Instant::now() < q_deadline,
            "timed out waiting for 2 stale P0 tasks to enqueue"
        );
        std::thread::yield_now();
    }

    // Trigger pre-spawned mandatory shutdown while q.p0 is 100% saturated,
    // then release the blocking P2 task so shutdown's new-epoch P0 triad executes.
    start_shutdown_tx
        .send(())
        .expect("signal pre-spawned shutdown_thr");

    // Wait until shutdown has BOTH fenced AND evicted stale P0s to enqueue its new-epoch P0
    // while `hold_thr` is STILL holding the Ec worker (proves `prune_stale_p0` prevents QueueFull!).
    let spin_start = std::time::Instant::now();
    while !shutdown_thr.is_finished()
        && spin_start.elapsed() < Duration::from_secs(2)
        && (matches!(
            arbiter.ownership(),
            ucc_contracts::OwnershipState::Claimed(_)
        ) || arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) != 1)
    {
        std::thread::yield_now();
    }
    let fenced_and_pruned = !matches!(
        arbiter.ownership(),
        ucc_contracts::OwnershipState::Claimed(_)
    ) && arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety)
        == 1;
    release_guard.release();
    assert!(
        fenced_and_pruned,
        "shutdown must fence and prune stale P0s before worker is released"
    );

    let report = shutdown_thr.join().unwrap().expect("shutdown executed");
    assert!(
        report.pwup_ok,
        "mandatory set_pwup must succeed under P0 saturation"
    );
    assert!(
        report.mode_enable_ok,
        "mandatory set_mode_enable must succeed under P0 saturation"
    );
    assert!(
        report.fans_auto_ok,
        "mandatory set_fans_auto must succeed under P0 saturation"
    );
    assert_eq!(store.load().observed.lifecycle, LifecycleState::Stopped);
    assert_eq!(
        *port.steps.lock().unwrap(),
        vec!["set_pwup", "set_mode_enable", "set_fans_auto"]
    );

    let _ = hold_thr.join().unwrap();
    for t in old_p0_threads {
        let r = t.join().unwrap();
        assert!(
            matches!(
                r,
                Err(ArbiterError::StaleEpoch { .. }) | Err(ArbiterError::CancelledBeforeStart)
            ),
            "older-epoch P0 task must be cleanly cancelled/fenced, got {r:?}"
        );
    }
}

/// HA+-05 Deterministic Process-Crash & Filesystem Torn-Tail Fault-Injection Matrix on `TxJournal`.
#[test]
fn ha_plus_05_tx_journal_crash_consistency_fault_injection_matrix() {
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let dir = tmp_dir.path();

    let mk = |op: u64, state: WriteState| JournalEntry {
        op_id: OpId(op),
        resource: ResourceKey::new("ec:tdp"),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::Text("35".into()),
        target_value: ResourceValue::Text("45".into()),
        state,
    };

    // Boundary 1: Crash after Dispatched (before hardware confirm) -> unresolved tx flagged.
    {
        let j = TxJournal::new(dir.join("crash_after_dispatched.jsonl"));
        j.append_durable_batch(1, &[mk(1, WriteState::Dispatched)])
            .unwrap();
        let rep = j.replay_and_recover().unwrap();
        assert_eq!(rep.max_tx_id, 1);
        assert!(
            !rep.unresolved_tx_ids.is_empty(),
            "Dispatched without terminal state must be flagged unresolved on restart"
        );
    }

    // Boundary 2: Crash mid-write (torn EOF line without '\n') -> truncated safely via set_len,
    // prior committed prefix preserved, next_tx_id monotonic.
    {
        let p = dir.join("crash_torn_eof.jsonl");
        let j = TxJournal::new(p.clone());
        j.append_durable_batch(1, &[mk(1, WriteState::ConfirmedApplied)])
            .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(b"{\"schema_version\":1,\"tx_id\":2,\"entry\":{\"op_id\":1")
                .unwrap();
        }
        let rep = j.replay_and_recover().unwrap();
        assert_eq!(rep.max_tx_id, 1);
        assert!(rep.truncated_torn_tail);
        assert!(rep.unresolved_tx_ids.is_empty());
    }

    // Boundary 3: Crash during CompensationPending (mid-rollback) -> unresolved on restart.
    {
        let j = TxJournal::new(dir.join("crash_mid_rollback.jsonl"));
        j.append_durable_batch(
            1,
            &[
                mk(1, WriteState::Dispatched),
                mk(1, WriteState::ConfirmedApplied),
                mk(1, WriteState::CompensationPending),
            ],
        )
        .unwrap();
        let rep = j.replay_and_recover().unwrap();
        assert!(!rep.unresolved_tx_ids.is_empty());
    }

    // Boundary 4: Corrupt checksum on complete line -> fail-closed InvalidData.
    {
        let p = dir.join("corrupt_checksum.jsonl");
        let j = TxJournal::new(p.clone());
        j.append_durable_batch(1, &[mk(1, WriteState::ConfirmedApplied)])
            .unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        let corrupted = raw.replace(
            "\"target_value\":{\"Text\":\"45\"}",
            "\"target_value\":{\"Text\":\"99\"}",
        );
        assert_ne!(raw, corrupted);
        std::fs::write(&p, corrupted).unwrap();
        let err = j
            .replay_and_recover()
            .expect_err("corrupt checksum must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    // Boundary 5: Oversized journal (> MAX_JOURNAL_BYTES) -> fail-closed InvalidData.
    {
        let p = dir.join("oversized.jsonl");
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&p)
            .unwrap();
        f.set_len(MAX_JOURNAL_BYTES as u64 + 16).unwrap();
        let j = TxJournal::new(p);
        let err = j
            .replay_and_recover()
            .expect_err("oversized journal must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    drop(tmp_dir);
}

/// HA+-06 Long-Running Stability & Resource Exhaustion Soak Test (measures VmRSS & Threads
/// across 10 time checkpoints T0..T9; run with `--release -- --ignored --nocapture`).
#[cfg(target_os = "linux")]
#[test]
#[ignore = "HA+-06 long-running soak test; run with --release -- --ignored --nocapture"]
fn ha_plus_06_long_running_soak_rss_and_thread_stability() {
    let lm = LeaseManager::new(LeaseQuotas::default());
    let store = StateStore::new(StateSnapshot::default());
    let caller = CallerPrincipal {
        quota_key: "uid:1000".into(),
        uid: Some(1000),
        pid: Some(42),
        transport_id: Some(":1.1".into()),
    };

    let threads_t0 =
        read_proc_metric_kib("Threads:").expect("/proc/self/status must expose Threads:");
    let rss_t0 = read_proc_metric_kib("VmRSS:").expect("/proc/self/status must expose VmRSS:");
    assert!(threads_t0 > 0 && rss_t0 > 0);
    println!("SOAK_T0|rss_kib={rss_t0}|threads={threads_t0}");

    let mut rss_series = Vec::with_capacity(10);
    for cp in 1..=10u64 {
        // 10,000 LeaseManager cycles + session revocations per checkpoint = 100,000 total
        // (repeatedly overflows MAX_REVOKED_SESSIONS = 4096 LRU cap).
        for i in 0..10_000u64 {
            let seq = (cp - 1) * 10_000 + i;
            let now = 1_000_000_000 + seq * 1_000;
            let sess = SessionIdentity {
                connection_id: format!(":1.{}", seq % 8192),
                generation: seq,
                principal: caller.quota_key.clone(),
            };
            let _h = lm
                .acquire(
                    LeaseRequest {
                        resource: LeaseResource::TempProfile,
                        scope: LeaseScope::SessionBound,
                        priority: LeasePriority::User,
                        principal: caller.clone(),
                        session: Some(sess.clone()),
                        ttl_ms: Some(1_000),
                        revoke_on_power_state_change: true,
                        is_active_console: false,
                        payload: serde_json::json!({"profile_id": "soak"}),
                    },
                    now,
                )
                .unwrap();
            let _ = lm.revoke_session(&sess);

            // 10,000 StateStore transitions per checkpoint = 100,000 total.
            let _ = store.commit_transition(|st| {
                st.desired.revisions.profile_gen =
                    st.desired.revisions.profile_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = now;
            });
        }

        // 2 full HardwareArbiter create -> execute -> shutdown lifecycles per checkpoint = 20 total
        // (120 OS worker threads spawned and cleanly joined).
        for _ in 0..2 {
            let a = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
            a.claim_ownership().expect("claim");
            let r = a.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(1),
                |_| 1u8,
            );
            assert_eq!(r.unwrap(), 1);
            a.shutdown_workers();
        }

        let rss = read_proc_metric_kib("VmRSS:").expect("/proc/self/status must expose VmRSS:");
        let thr = read_proc_metric_kib("Threads:").expect("/proc/self/status must expose Threads:");
        rss_series.push(rss);
        println!("SOAK_T{cp}|rss_kib={rss}|threads={thr}|lm_len={}", lm.len());
        assert_eq!(lm.len(), 0, "all revoked leases must be reclaimed");
    }

    let threads_end =
        read_proc_metric_kib("Threads:").expect("/proc/self/status must expose Threads:");
    // Steady-state plateau check: RSS after warmup (T2 -> T10) must not grow unboundedly (< 4 MiB drift).
    let rss_t2 = rss_series[1];
    let rss_t10 = rss_series[9];
    let steady_drift_kib = rss_t10.saturating_sub(rss_t2);
    println!(
        "SOAK_SUMMARY|rss_t2_kib={rss_t2}|rss_t10_kib={rss_t10}|steady_drift_kib={steady_drift_kib}|threads_t0={threads_t0}|threads_end={threads_end}"
    );
    assert!(
        steady_drift_kib < 4096,
        "steady-state RSS grew by {steady_drift_kib} KiB between T2 and T10"
    );
    assert_eq!(
        threads_end, threads_t0,
        "OS thread leak detected: start={threads_t0} end={threads_end}"
    );
}
