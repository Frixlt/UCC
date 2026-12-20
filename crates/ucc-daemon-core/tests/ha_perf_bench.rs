// SPDX-License-Identifier: GPL-3.0-or-later
//! HA-08 / HA+-08: Qualified Reproducible Performance & Safe-State Latency Benchmark Suite.
//!
//! Includes warm-up, 5 independent repeated series with mean/stddev/95% CI, concurrent 4-thread
//! contention benchmarks, host environment logging, and explicit `SOFTWARE_ONLY` labeling for
//! `NoopP0Port` measurements (never conflated with physical EC latency or hard real-time WCET).
//!
//! Run in release mode:
//! `cargo test --release -p ucc-daemon-core --test ha_perf_bench -- --ignored --nocapture`

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::Arc;
use std::time::{Duration, Instant};
use ucc_contracts::{
    ActionEnvelope, ActionId, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CapabilitySnapshot, CoreCommand, JournalEntry, LeasePriority,
    LeaseRequest, LeaseResource, LeaseScope, LifecycleState, OpId, PrivilegeLevel, ResourceKey,
    ResourceValue, TrustZone, WriteState, CONTRACT_VERSION,
};
use ucc_core::clock::MockDeterministicClock;
use ucc_daemon_core::arbiter::{ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain};
use ucc_daemon_core::controllers::CapabilityRegistry;
use ucc_daemon_core::executor::{ActionExecutor, EventBus};
use ucc_daemon_core::journal::TxJournal;
use ucc_daemon_core::lease::{LeaseManager, LeaseQuotas};
use ucc_daemon_core::lifecycle::{LifecycleCoordinator, P0SafetyHardwarePort};
use ucc_daemon_core::state::{StateSnapshot, StateStore};

struct NoopP0Port;
impl P0SafetyHardwarePort for NoopP0Port {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        Ok(())
    }
    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        Ok(())
    }
}

fn read_vm_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

fn read_loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unavailable".to_string())
}

fn percentiles(samples_ns: &mut [u64]) -> (u64, u64, u64, u64, u64) {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let p = |num: usize, den: usize| -> u64 {
        let rank = (n * num).div_ceil(den);
        let idx = rank.saturating_sub(1).min(n.saturating_sub(1));
        samples_ns[idx]
    };
    let max = *samples_ns.last().unwrap_or(&0);
    (p(50, 100), p(95, 100), p(99, 100), p(999, 1000), max)
}

fn summarize_runs(
    name: &str,
    scope: &str,
    iters: usize,
    run_p50s: &[f64],
    tails: (u64, u64, u64, u64),
) {
    let (worst_p95, worst_p99, worst_p999, worst_max) = tails;
    let runs = run_p50s.len();
    assert!(runs >= 2, "summarize_runs requires at least 2 runs");
    let mean = run_p50s.iter().sum::<f64>() / (runs as f64);
    let var = run_p50s
        .iter()
        .map(|x| (x - mean) * (x - mean))
        .sum::<f64>()
        / ((runs - 1) as f64);
    let stddev = var.sqrt();
    // t_0.975,df=4 = 2.776 for 95% confidence interval across 5 independent runs.
    let t_crit = if runs == 5 { 2.776 } else { 1.96 };
    let ci95 = t_crit * stddev / (runs as f64).sqrt();
    println!(
        "QBENCH|{name}|scope={scope}|runs={runs}|n={iters}|p50_mean_ns={mean:.1}|p50_sd_ns={stddev:.1}|p50_ci95_ns={ci95:.1}|worst_p95_ns={worst_p95}|worst_p99_ns={worst_p99}|worst_p999_ns={worst_p999}|max_ns={worst_max}"
    );
}

fn run_qualified_with_setup<T, R, S: FnMut() -> T, F: FnMut(&mut T) -> R>(
    name: &str,
    scope: &str,
    warmup: usize,
    iters: usize,
    mut setup: S,
    mut f: F,
) {
    const RUNS: usize = 5;
    for _ in 0..warmup {
        let mut state = setup();
        let _out = f(&mut state);
    }
    let mut run_p50s = Vec::with_capacity(RUNS);
    let mut worst_p95 = 0u64;
    let mut worst_p99 = 0u64;
    let mut worst_p999 = 0u64;
    let mut worst_max = 0u64;
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..RUNS {
        samples.clear();
        for _ in 0..iters {
            let mut state = setup();
            let t0 = Instant::now();
            let out = f(&mut state);
            samples.push(t0.elapsed().as_nanos() as u64);
            std::hint::black_box(out);
            drop(state);
        }
        let (p50, p95, p99, p999, max) = percentiles(&mut samples);
        run_p50s.push(p50 as f64);
        worst_p95 = worst_p95.max(p95);
        worst_p99 = worst_p99.max(p99);
        worst_p999 = worst_p999.max(p999);
        worst_max = worst_max.max(max);
    }
    summarize_runs(
        name,
        scope,
        iters,
        &run_p50s,
        (worst_p95, worst_p99, worst_p999, worst_max),
    );
}

/// Runs `warmup` unmeasured iterations, then `RUNS` independent series of `iters` samples each,
/// computing mean/stddev/95% CI across series P50s and worst-case tail percentiles.
fn run_qualified<F: FnMut()>(name: &str, scope: &str, warmup: usize, iters: usize, mut f: F) {
    const RUNS: usize = 5;
    for _ in 0..warmup {
        f();
    }
    let mut run_p50s = Vec::with_capacity(RUNS);
    let mut worst_p95 = 0u64;
    let mut worst_p99 = 0u64;
    let mut worst_p999 = 0u64;
    let mut worst_max = 0u64;

    let mut samples = Vec::with_capacity(iters);
    for _ in 0..RUNS {
        samples.clear();
        for _ in 0..iters {
            let t0 = Instant::now();
            f();
            samples.push(t0.elapsed().as_nanos() as u64);
        }
        let (p50, p95, p99, p999, max) = percentiles(&mut samples);
        run_p50s.push(p50 as f64);
        worst_p95 = worst_p95.max(p95);
        worst_p99 = worst_p99.max(p99);
        worst_p999 = worst_p999.max(p999);
        worst_max = worst_max.max(max);
    }

    let mean = run_p50s.iter().sum::<f64>() / (RUNS as f64);
    let var = run_p50s
        .iter()
        .map(|x| (x - mean) * (x - mean))
        .sum::<f64>()
        / ((RUNS - 1) as f64);
    let stddev = var.sqrt();
    // t_0.975,df=4 = 2.776 for 95% confidence interval across 5 independent runs.
    let ci95 = 2.776 * stddev / (RUNS as f64).sqrt();

    println!(
        "QBENCH|{name}|scope={scope}|runs={RUNS}|n={iters}|p50_mean_ns={mean:.1}|p50_sd_ns={stddev:.1}|p50_ci95_ns={ci95:.1}|worst_p95_ns={worst_p95}|worst_p99_ns={worst_p99}|worst_p999_ns={worst_p999}|max_ns={worst_max}"
    );
}

#[test]
#[ignore = "HA+-08 qualified release benchmark; run with --release -- --ignored --nocapture"]
fn ha08_reproducible_core_benchmarks() {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    let rss_start = read_vm_rss_kib().unwrap_or(0);
    println!(
        "BENCH_META|cpus={cpus}|loadavg={}|rss_start_kib={rss_start}",
        read_loadavg()
    );

    // 1. StateStore::load (lock-free ArcSwap read)
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.patch_observed(
        1_000_000_000,
        0,
        false,
        |obs| {
            obs.lifecycle = LifecycleState::Running;
        },
        |_| {},
    );
    run_qualified("state_store_load", "SOFTWARE_ONLY", 1_000, 5_000, || {
        let snap = store.load();
        std::hint::black_box(snap.published_revision);
    });

    // 2. StateStore::commit_transition
    run_qualified(
        "state_store_commit_transition",
        "SOFTWARE_ONLY",
        500,
        2_000,
        || {
            let (rev, _) = store.commit_transition(|st| {
                st.desired.revisions.profile_gen =
                    st.desired.revisions.profile_gen.saturating_add(1);
            });
            std::hint::black_box(rev);
        },
    );

    // 3. HardwareArbiter::execute_sync (P2 & P0 round-trip across worker thread)
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    run_qualified("arbiter_execute_sync_p2", "SOFTWARE_ONLY", 100, 500, || {
        let r = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(1),
            |_| 42u32,
        );
        std::hint::black_box(r.unwrap());
    });
    run_qualified("arbiter_execute_sync_p0", "SOFTWARE_ONLY", 100, 500, || {
        let r = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_secs(1),
            |_| 7u32,
        );
        std::hint::black_box(r.unwrap());
    });

    // 4. LeaseManager acquire + effective_lease + release cycle
    let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let caller = CallerPrincipal {
        quota_key: "uid:1000".into(),
        uid: Some(1000),
        pid: Some(100),
        transport_id: Some(":1.1".into()),
    };
    let caller_auth = AuthContext {
        trust_zone: TrustZone::Zone3UserSession,
        granted: PrivilegeLevel::Control,
        principal: caller.clone(),
    };
    let mut lease_seq = 0u64;
    run_qualified_with_setup(
        "lease_acquire_resolve_release",
        "SOFTWARE_ONLY",
        200,
        1_000,
        || {
            lease_seq += 1;
            let now = 1_000_000_000 + lease_seq * 1_000;
            let req = LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: caller.clone(),
                session: None,
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "perf"}),
            };
            (Some(req), now)
        },
        |state| {
            let (req_opt, now) = state;
            let req = req_opt.take().unwrap();
            let h = lm.acquire(req, *now).unwrap();
            let eff = lm.effective_lease(&LeaseResource::TempProfile, *now);
            let released = lm
                .release_authorized(h.lease_id, &caller_auth, *now + 10)
                .unwrap();
            (eff.is_some(), released)
        },
    );

    // 5. ActionExecutor idempotency cache hit path (verified Applied)
    let clock = Arc::new(MockDeterministicClock::new(
        [2u8; 16],
        1_000_000_000,
        1_000_000_000,
        1_000_000_000,
    ));
    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let bus = Arc::new(EventBus::new());
    let exec = ActionExecutor::new(
        Arc::clone(&store),
        Arc::clone(&lm),
        Arc::clone(&arbiter),
        caps,
        bus,
        clock as Arc<dyn ucc_core::clock::DeterministicClock>,
        false,
    );
    let make_env = || ActionEnvelope {
        request: ActionRequest {
            id: ActionId("core.lease.acquire".into()),
            schema_version: CONTRACT_VERSION,
            payload: ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: Some(10_000),
                payload: serde_json::json!({}),
            }),
            idempotency_key: Some("bench-idem-key".into()),
            expected_revision: None,
            deadline_ms: Some(5_000),
            lease: None,
        },
        auth: caller_auth.clone(),
        origin: ActionOrigin::Dbus {
            sender: ":1.1".into(),
            uid: 1000,
        },
        session: None,
        correlation_id: 1,
    };
    let first = exec.execute(make_env());
    assert!(matches!(first.outcome, ActionOutcome::Applied { .. }));
    run_qualified_with_setup(
        "action_executor_idempotency_hit",
        "SOFTWARE_ONLY",
        200,
        1_000,
        || Some(make_env()),
        |env_opt| exec.execute(env_opt.take().unwrap()),
    );

    // 6. TxJournal::append_durable_batch (real OS fsync)
    let jtmp = tempfile::TempDir::new().unwrap();
    let jpath = jtmp.path().join("tx.jsonl");
    let journal = TxJournal::new(jpath);
    let mut tx_id = 0u64;
    run_qualified("tx_journal_append_batch_fsync", "OS_FSYNC", 5, 40, || {
        tx_id += 1;
        let entry = JournalEntry {
            op_id: OpId(1),
            resource: ResourceKey::new("ec:tdp"),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::Text("35".into()),
            target_value: ResourceValue::Text("45".into()),
            state: WriteState::Dispatched,
        };
        journal.append_durable_batch(tx_id, &[entry]).unwrap();
    });
    drop(jtmp);

    // 7. Software-only Safe-State Shutdown (NoopP0Port — untimed setup isolates lc.shutdown())
    let noop = Arc::new(NoopP0Port);
    run_qualified_with_setup(
        "lifecycle_safe_state_shutdown",
        "SOFTWARE_ONLY_NOOP_PORT",
        3,
        10,
        || {
            let a = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
            let s = Arc::new(StateStore::new(StateSnapshot::default()));
            let lc = LifecycleCoordinator::new(a, s, Duration::from_millis(200));
            lc.mark_running(false).expect("mark running");
            lc
        },
        |lc| lc.shutdown(Arc::clone(&noop)),
    );

    // 8. Barrier-synchronized 5-run 4-Thread Concurrent Contention on HardwareArbiter
    let mut conc_p50s = Vec::with_capacity(5);
    let (mut cw95, mut cw99, mut cw999, mut cwmax) = (0u64, 0u64, 0u64, 0u64);
    for _ in 0..5 {
        let start_barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::with_capacity(4);
        for _ in 0..4 {
            let a = Arc::clone(&arbiter);
            let b = Arc::clone(&start_barrier);
            handles.push(std::thread::spawn(move || {
                // Per-thread warm-up before synchronized barrier release
                for _ in 0..25 {
                    let _ = a.execute_sync(
                        HardwareDomain::Ec,
                        ArbiterPriority::P2Interactive,
                        None,
                        Duration::from_secs(1),
                        |_| 1u8,
                    );
                }
                b.wait();
                let mut local = Vec::with_capacity(500);
                for _ in 0..500 {
                    let t0 = Instant::now();
                    let r = a.execute_sync(
                        HardwareDomain::Ec,
                        ArbiterPriority::P2Interactive,
                        None,
                        Duration::from_secs(1),
                        |_| 1u8,
                    );
                    std::hint::black_box(r.unwrap());
                    local.push(t0.elapsed().as_nanos() as u64);
                }
                local
            }));
        }
        let mut conc_samples = Vec::with_capacity(2_000);
        for h in handles {
            conc_samples.extend(h.join().unwrap());
        }
        let (p50, p95, p99, p999, max) = percentiles(&mut conc_samples);
        conc_p50s.push(p50 as f64);
        cw95 = cw95.max(p95);
        cw99 = cw99.max(p99);
        cw999 = cw999.max(p999);
        cwmax = cwmax.max(max);
    }
    summarize_runs(
        "arbiter_p2_4threads",
        "SOFTWARE_ONLY_CONTENDED",
        2_000,
        &conc_p50s,
        (cw95, cw99, cw999, cwmax),
    );

    let rss_end = read_vm_rss_kib().unwrap_or(0);
    println!(
        "BENCH_META|loadavg_end={}|rss_end_kib={rss_end}",
        read_loadavg()
    );
}
