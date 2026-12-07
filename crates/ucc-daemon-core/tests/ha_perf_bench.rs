// SPDX-License-Identifier: GPL-3.0-or-later
//! HA-08: Reproducible Performance & Safe-State Latency Benchmark Suite.
//!
//! Run in release mode:
//! `cargo test --release -p ucc-daemon-core --test ha_perf_bench -- --ignored --nocapture`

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

fn percentiles(samples_ns: &mut [u64]) -> (u64, u64, u64, u64) {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let p = |num: usize, den: usize| -> u64 {
        let idx = ((n.saturating_sub(1)) * num) / den;
        samples_ns[idx]
    };
    (p(50, 100), p(95, 100), p(99, 100), p(999, 1000))
}

fn report(name: &str, samples: &mut [u64]) {
    let (p50, p95, p99, p999) = percentiles(samples);
    let max = *samples.last().unwrap_or(&0);
    println!(
        "BENCH|{name}|n={}|p50_ns={p50}|p95_ns={p95}|p99_ns={p99}|p999_ns={p999}|max_ns={max}",
        samples.len()
    );
}

#[test]
#[ignore = "HA-08 reproducible release benchmark; run with --release -- --ignored --nocapture"]
fn ha08_reproducible_core_benchmarks() {
    let rss_start = read_vm_rss_kib().unwrap_or(0);
    println!("BENCH_META|rss_start_kib={rss_start}");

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
    let mut samples = Vec::with_capacity(20_000);
    for _ in 0..20_000 {
        let t0 = Instant::now();
        let snap = store.load();
        std::hint::black_box(snap.published_revision);
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("state_store_load", &mut samples);

    // 2. StateStore::commit_transition
    samples.clear();
    for _ in 0..10_000 {
        let t0 = Instant::now();
        let (rev, _) = store.commit_transition(|st| {
            st.desired.revisions.profile_gen = st.desired.revisions.profile_gen.saturating_add(1);
        });
        std::hint::black_box(rev);
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("state_store_commit_transition", &mut samples);

    // 3. HardwareArbiter::execute_sync (P2 & P0 round-trip across worker thread)
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    samples.clear();
    for _ in 0..2_000 {
        let t0 = Instant::now();
        let r = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(1),
            |_| 42u32,
        );
        std::hint::black_box(r.unwrap());
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("arbiter_execute_sync_p2", &mut samples);

    samples.clear();
    for _ in 0..2_000 {
        let t0 = Instant::now();
        let r = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_secs(1),
            |_| 7u32,
        );
        std::hint::black_box(r.unwrap());
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("arbiter_execute_sync_p0", &mut samples);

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
    samples.clear();
    for i in 0..5_000u64 {
        let now = 1_000_000_000 + i * 1_000;
        let t0 = Instant::now();
        let h = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: caller.clone(),
                    session: None,
                    ttl_ms: Some(10_000),
                    revoke_on_power_state_change: true,
                    is_active_console: false,
                    payload: serde_json::json!({"profile_id": "perf"}),
                },
                now,
            )
            .unwrap();
        let eff = lm.effective_lease(&LeaseResource::TempProfile, now);
        std::hint::black_box(eff.is_some());
        lm.release_authorized(h.lease_id, &caller_auth, now + 10)
            .unwrap();
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("lease_acquire_resolve_release", &mut samples);

    // 5. ActionExecutor idempotency cache hit path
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
    assert!(
        matches!(first.outcome, ActionOutcome::Applied { .. }),
        "priming call must apply and populate idempotency cache, got {:?}",
        first.outcome
    );
    samples.clear();
    for _ in 0..5_000 {
        let t0 = Instant::now();
        let out = exec.execute(make_env());
        assert!(matches!(out.outcome, ActionOutcome::Applied { .. }));
        std::hint::black_box(out);
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("action_executor_idempotency_hit", &mut samples);

    // 6. TxJournal::append_durable_batch (real fsync)
    let jdir = std::env::temp_dir().join(format!("ucc_ha08_bench_{}", std::process::id()));
    std::fs::create_dir_all(&jdir).unwrap();
    let jpath = jdir.join("tx.jsonl");
    let journal = TxJournal::new(jpath);
    samples.clear();
    for tx_id in 1..=200u64 {
        let entry = JournalEntry {
            op_id: OpId(1),
            resource: ResourceKey::new("ec:tdp"),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::Text("35".into()),
            target_value: ResourceValue::Text("45".into()),
            state: WriteState::Dispatched,
        };
        let t0 = Instant::now();
        journal.append_durable_batch(tx_id, &[entry]).unwrap();
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("tx_journal_append_batch_fsync", &mut samples);
    let _ = std::fs::remove_dir_all(&jdir);

    // 7. Safe-state transition time: LifecycleCoordinator::shutdown() (M16 P0 triad + 6 workers join)
    samples.clear();
    let noop = Arc::new(NoopP0Port);
    for _ in 0..30 {
        let a = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let s = Arc::new(StateStore::new(StateSnapshot::default()));
        let lc = LifecycleCoordinator::new(a, s, Duration::from_millis(200));
        lc.mark_running(false).expect("mark running");
        let t0 = Instant::now();
        let rep = lc.shutdown(Arc::clone(&noop));
        assert!(rep.fans_auto_ok);
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    report("lifecycle_safe_state_shutdown", &mut samples);

    let rss_end = read_vm_rss_kib().unwrap_or(0);
    println!("BENCH_META|rss_end_kib={rss_end}");
}
