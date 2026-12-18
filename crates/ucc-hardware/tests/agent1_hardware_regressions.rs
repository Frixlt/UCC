// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic regression tests for Agent 1 hardware audit fixes:
//! - `UCC-02`: Dead-Man renewal blocked on actuator readback failure, stale sample, or non-Normal policy

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use ucc_core::FanProfile;
use ucc_hardware::{
    spawn_fan_worker, FanController, FanWorkerConfig, MockPlatformBackend, PlatformBackend,
    PlatformBackendKind, PlatformCapabilities, PlatformError, ThermalCycleEvidence,
    ThermalCycleProof, ThermalPolicyVerdict, DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
};

struct ReadbackFaultBackend {
    inner: MockPlatformBackend,
    fail_readback: AtomicBool,
    heartbeats: AtomicUsize,
}

impl ReadbackFaultBackend {
    fn new() -> Self {
        let mut caps = PlatformCapabilities::default();
        caps.device.number_of_fans = 2;
        let inner = MockPlatformBackend::new(caps);
        inner.set_fan_temp(0, 60);
        inner.set_fan_temp(1, 55);
        inner.set_mock_deadman_lease_claimed(true);
        Self {
            inner,
            fail_readback: AtomicBool::new(false),
            heartbeats: AtomicUsize::new(0),
        }
    }
}

impl PlatformBackend for ReadbackFaultBackend {
    fn kind(&self) -> PlatformBackendKind {
        self.inner.kind()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn read_fan_temp(&self, fan_index: usize) -> Result<i32, PlatformError> {
        self.inner.read_fan_temp(fan_index)
    }
    fn read_fan_speed_percent(&self, fan_index: usize) -> Result<u8, PlatformError> {
        if self.fail_readback.load(Ordering::SeqCst) {
            return Err(PlatformError::Io {
                context: "simulated actuator readback error",
                source: std::io::Error::other("readback EIO"),
            });
        }
        self.inner.read_fan_speed_percent(fan_index)
    }
    fn set_fan_speed_percent(&self, fan_index: usize, percent: u8) -> Result<(), PlatformError> {
        self.inner.set_fan_speed_percent(fan_index, percent)
    }
    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.inner.set_fans_auto()
    }
    fn read_tdp(&self, idx: usize) -> Result<i32, PlatformError> {
        self.inner.read_tdp(idx)
    }
    fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(idx)
    }
    fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), PlatformError> {
        self.inner.set_tdp(idx, watts)
    }
    fn set_perf_profile(&self, profile: i32) -> Result<(), PlatformError> {
        self.inner.set_perf_profile(profile)
    }
    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.inner.set_mode_enable(enable)
    }
    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.inner.set_mode(mode)
    }
    fn deadman_owner_generation(&self) -> Option<u64> {
        self.inner.deadman_owner_generation()
    }
    fn deadman_last_proof_cycle_seq(&self) -> u64 {
        self.inner.deadman_last_proof_cycle_seq()
    }
    fn heartbeat_deadman_with_proof(&self, proof: ThermalCycleProof) -> Result<(), PlatformError> {
        self.inner.heartbeat_deadman_with_proof(proof)?;
        self.heartbeats.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn test_profile() -> FanProfile {
    let mut p = FanProfile::new("ucc02", "ucc02");
    p.table_cpu = vec![
        ucc_core::FanPoint {
            temp: 40,
            speed: 30,
        },
        ucc_core::FanPoint {
            temp: 80,
            speed: 90,
        },
    ];
    p.table_gpu = vec![
        ucc_core::FanPoint {
            temp: 40,
            speed: 30,
        },
        ucc_core::FanPoint {
            temp: 80,
            speed: 90,
        },
    ];
    p
}

// ============================================================================
// UCC-02: Readback failure, stale sample, and non-Normal policy block renewal;
//         fresh Normal cycle with verified readback renews dead-man lease.
// ============================================================================
#[test]
fn ucc_02_deadman_renewal_blocked_on_readback_failure_stale_sample_and_emergency() {
    let backend = Arc::new(ReadbackFaultBackend::new());
    let mut ctrl = FanController::new(backend.as_ref(), test_profile(), false);

    // 1. Actuator readback failure: set_fan_speed_percent returns Ok, readback returns Err.
    //    MUST report None (never substitute commanded target) and MUST NOT renew dead-man!
    backend.fail_readback.store(true, Ordering::SeqCst);
    let snap_rb = ctrl.tick_cancellable_verified(
        backend.as_ref(),
        true,
        1_000,
        50,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        ThermalPolicyVerdict::Normal,
        || false,
    );
    assert_eq!(
        snap_rb.speeds_percent,
        vec![None, None],
        "UCC-02: failed readback must report None, never substitute commanded target"
    );
    assert_eq!(
        backend.heartbeats.load(Ordering::SeqCst),
        0,
        "UCC-02: failed readback must block dead-man renewal"
    );

    // Restore readback for remaining negative checks.
    backend.fail_readback.store(false, Ordering::SeqCst);

    // 2. Stale sample (sample_age_ms > max_sample_age_ms) MUST block dead-man renewal.
    let _snap_stale = ctrl.tick_cancellable_verified(
        backend.as_ref(),
        true,
        2_000,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS + 1,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        ThermalPolicyVerdict::Normal,
        || false,
    );
    assert_eq!(
        backend.heartbeats.load(Ordering::SeqCst),
        0,
        "UCC-02: stale thermal sample must block dead-man renewal"
    );

    // 3. Non-Normal thermal policy (Warning / Emergency / Unknown) MUST block dead-man renewal.
    for verdict in [
        ThermalPolicyVerdict::Warning,
        ThermalPolicyVerdict::Emergency,
        ThermalPolicyVerdict::Unknown,
    ] {
        let _snap_pol = ctrl.tick_cancellable_verified(
            backend.as_ref(),
            true,
            3_000,
            100,
            DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
            verdict,
            || false,
        );
        assert_eq!(
            backend.heartbeats.load(Ordering::SeqCst),
            0,
            "UCC-02: policy {verdict:?} must block dead-man renewal"
        );
    }

    // 4. Fresh Normal sample with verified actuator readback MUST renew dead-man lease!
    let snap_ok = ctrl.tick_cancellable_verified(
        backend.as_ref(),
        true,
        4_000,
        100,
        DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        ThermalPolicyVerdict::Normal,
        || false,
    );
    assert!(
        snap_ok.speeds_percent.iter().all(Option::is_some),
        "verified readbacks must populate speeds_percent: {:?}",
        snap_ok.speeds_percent
    );
    assert_eq!(
        backend.heartbeats.load(Ordering::SeqCst),
        1,
        "UCC-02: fresh Normal verified cycle must renew dead-man lease exactly once"
    );
}

fn verified_proof(owner_generation: u64, cycle_seq: u64) -> Option<ThermalCycleProof> {
    ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation,
        cycle_seq,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
}

// ============================================================================
// F5-2 & F5-3: Default PlatformBackend::heartbeat_deadman_with_proof fails closed
//              without delegating to heartbeat_deadman(), and ThermalCycleProof::issue_verified
//              is the sole constructor enforcing all ThermalCycleEvidence invariants.
// ============================================================================
struct DefaultProofBackend {
    plain_heartbeats: AtomicUsize,
}

impl PlatformBackend for DefaultProofBackend {
    fn kind(&self) -> PlatformBackendKind {
        PlatformBackendKind::Mock
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::default()
    }
    fn is_available(&self) -> bool {
        true
    }
    fn read_fan_temp(&self, _fan_index: usize) -> Result<i32, PlatformError> {
        Ok(50)
    }
    fn read_fan_speed_percent(&self, _fan_index: usize) -> Result<u8, PlatformError> {
        Ok(40)
    }
    fn set_fan_speed_percent(&self, _fan_index: usize, _percent: u8) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        Ok(())
    }
    fn read_tdp(&self, _idx: usize) -> Result<i32, PlatformError> {
        Err(PlatformError::Unsupported("tdp"))
    }
    fn read_tdp_limits(&self, _idx: usize) -> Result<(i32, i32), PlatformError> {
        Err(PlatformError::Unsupported("tdp"))
    }
    fn set_tdp(&self, _idx: usize, _watts: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("tdp"))
    }
    fn set_perf_profile(&self, _profile: i32) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_mode_enable(&self, _enable: bool) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_mode(&self, _mode: i32) -> Result<(), PlatformError> {
        Ok(())
    }
    fn heartbeat_deadman(&self) -> Result<(), PlatformError> {
        self.plain_heartbeats.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn f5_default_heartbeat_deadman_with_proof_fails_closed_without_delegating() {
    let backend = DefaultProofBackend {
        plain_heartbeats: AtomicUsize::new(0),
    };
    let proof = verified_proof(1, 1).expect("valid verified proof");
    let res = backend.heartbeat_deadman_with_proof(proof);
    assert!(
        matches!(
            res,
            Err(PlatformError::Unsupported(
                "Proof-gated dead-man heartbeat unsupported"
            ))
        ),
        "default heartbeat_deadman_with_proof must fail closed with Unsupported, got: {res:?}"
    );
    assert_eq!(
        backend.plain_heartbeats.load(Ordering::SeqCst),
        0,
        "default heartbeat_deadman_with_proof must never delegate to heartbeat_deadman()"
    );

    // Also verify issue_verified rejects any violated ThermalCycleEvidence invariant.
    assert!(verified_proof(0, 1).is_none());
    assert!(verified_proof(1, 0).is_none());
    assert!(ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: 1,
        cycle_seq: 1,
        sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS + 1,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .is_none());
    assert!(ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: 1,
        cycle_seq: 1,
        sample_age_ms: 0,
        max_sample_age_ms: 0,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .is_none());
    assert!(ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: 1,
        cycle_seq: 1,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: false,
        sensor_fresh: true,
    })
    .is_none());
    assert!(ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: 1,
        cycle_seq: 1,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: false,
    })
    .is_none());
    assert!(ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: 1,
        cycle_seq: 1,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Emergency,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .is_none());
}

// ============================================================================
// F5-4: Drop for FanWorkerHandle spawns direct fallback OS thread during Tokio
//       runtime teardown so set_fans_auto() runs reliably without spawn_blocking.
// ============================================================================
struct DropThreadSpyBackend {
    inner: MockPlatformBackend,
    auto_calls: AtomicUsize,
    drop_thread_called: AtomicBool,
}

impl DropThreadSpyBackend {
    fn new() -> Self {
        let inner = MockPlatformBackend::uniwill_default();
        inner.set_fan_temp(0, 60);
        inner.set_fan_temp(1, 55);
        Self {
            inner,
            auto_calls: AtomicUsize::new(0),
            drop_thread_called: AtomicBool::new(false),
        }
    }
}

impl PlatformBackend for DropThreadSpyBackend {
    fn kind(&self) -> PlatformBackendKind {
        self.inner.kind()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn read_fan_temp(&self, fan_index: usize) -> Result<i32, PlatformError> {
        self.inner.read_fan_temp(fan_index)
    }
    fn read_fan_speed_percent(&self, fan_index: usize) -> Result<u8, PlatformError> {
        self.inner.read_fan_speed_percent(fan_index)
    }
    fn set_fan_speed_percent(&self, fan_index: usize, percent: u8) -> Result<(), PlatformError> {
        self.inner.set_fan_speed_percent(fan_index, percent)
    }
    fn set_fans_auto(&self) -> Result<(), PlatformError> {
        self.auto_calls.fetch_add(1, Ordering::SeqCst);
        if std::thread::current().name() == Some("ucc-fan-drop-auto") {
            self.drop_thread_called.store(true, Ordering::SeqCst);
        }
        self.inner.set_fans_auto()
    }
    fn read_tdp(&self, idx: usize) -> Result<i32, PlatformError> {
        self.inner.read_tdp(idx)
    }
    fn read_tdp_limits(&self, idx: usize) -> Result<(i32, i32), PlatformError> {
        self.inner.read_tdp_limits(idx)
    }
    fn set_tdp(&self, idx: usize, watts: i32) -> Result<(), PlatformError> {
        self.inner.set_tdp(idx, watts)
    }
    fn set_perf_profile(&self, profile: i32) -> Result<(), PlatformError> {
        self.inner.set_perf_profile(profile)
    }
    fn set_mode_enable(&self, enable: bool) -> Result<(), PlatformError> {
        self.inner.set_mode_enable(enable)
    }
    fn set_mode(&self, mode: i32) -> Result<(), PlatformError> {
        self.inner.set_mode(mode)
    }
}

#[test]
fn f5_fan_worker_drop_during_tokio_teardown_runs_set_fans_auto_on_os_thread() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("tokio runtime");

    // 1. Dropping FanWorkerHandle inside a Tokio runtime spawns `ucc-fan-drop-auto` directly
    //    (never delegating to `handle.spawn_blocking`).
    let in_rt_backend = Arc::new(DropThreadSpyBackend::new());
    rt.block_on(async {
        let worker = spawn_fan_worker(
            Arc::clone(&in_rt_backend) as _,
            FanWorkerConfig {
                profile: test_profile(),
                fan_control_enabled: true,
                same_speed: false,
                temporary_curves: None,
            },
            Duration::from_millis(15),
        );
        for _ in 0..200 {
            if worker.latest_snapshot().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            worker.latest_snapshot().is_some(),
            "fan worker must complete at least one tick before drop"
        );
        in_rt_backend.auto_calls.store(0, Ordering::SeqCst);
        in_rt_backend
            .drop_thread_called
            .store(false, Ordering::SeqCst);

        drop(worker);

        for _ in 0..200 {
            if in_rt_backend.drop_thread_called.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            in_rt_backend.drop_thread_called.load(Ordering::SeqCst),
            "Drop for FanWorkerHandle inside Tokio must spawn ucc-fan-drop-auto OS thread directly"
        );
        assert!(in_rt_backend.auto_calls.load(Ordering::SeqCst) >= 1);
    });

    // 2. Dropping FanWorkerHandle owned by a pending task during Tokio runtime teardown
    //    reliably executes set_fans_auto() even while the runtime is shutting down.
    let teardown_backend = Arc::new(DropThreadSpyBackend::new());
    rt.block_on(async {
        let worker = spawn_fan_worker(
            Arc::clone(&teardown_backend) as _,
            FanWorkerConfig {
                profile: test_profile(),
                fan_control_enabled: true,
                same_speed: false,
                temporary_curves: None,
            },
            Duration::from_millis(15),
        );
        for _ in 0..200 {
            if worker.latest_snapshot().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            worker.latest_snapshot().is_some(),
            "fan worker must complete at least one tick before runtime teardown"
        );
        teardown_backend.auto_calls.store(0, Ordering::SeqCst);

        let task_started = Arc::new(AtomicBool::new(false));
        let task_started_clone = Arc::clone(&task_started);
        tokio::spawn(async move {
            let _keep_alive = worker;
            task_started_clone.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        });
        for _ in 0..100 {
            if task_started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            task_started.load(Ordering::SeqCst),
            "holder task must be polled so it owns FanWorkerHandle at teardown"
        );
    });

    rt.shutdown_timeout(Duration::from_secs(2));

    for _ in 0..200 {
        if teardown_backend.drop_thread_called.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        teardown_backend.drop_thread_called.load(Ordering::SeqCst),
        "Drop for FanWorkerHandle during Tokio teardown must spawn ucc-fan-drop-auto OS thread"
    );
    assert!(
        teardown_backend.auto_calls.load(Ordering::SeqCst) >= 1,
        "set_fans_auto() must execute during Tokio runtime teardown"
    );
}

// ============================================================================
// F5-5: MockPlatformBackend::heartbeat_deadman_with_proof uses an atomic CAS
//       loop so concurrent/replayed proofs cannot race or regress cycle_seq.
// ============================================================================
#[test]
fn f5_mock_heartbeat_deadman_with_proof_atomic_cas_blocks_concurrent_replay_and_regression() {
    // Part A: Concurrent replay of the exact same cycle_seq allows at most one winner.
    let mock = Arc::new(MockPlatformBackend::uniwill_default());
    mock.set_mock_deadman_lease_claimed(true);
    let active_gen = mock.deadman_owner_generation().expect("claimed generation");

    const THREADS: usize = 16;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let m = Arc::clone(&mock);
        let b = Arc::clone(&barrier);
        let proof = verified_proof(active_gen, 42).expect("valid proof");
        handles.push(std::thread::spawn(move || {
            b.wait();
            m.heartbeat_deadman_with_proof(proof)
        }));
    }

    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    for h in handles {
        match h.join().expect("worker thread") {
            Ok(()) => ok_count += 1,
            Err(PlatformError::InvalidArgument(_)) => err_count += 1,
            Err(other) => panic!("unexpected error from concurrent replay: {other:?}"),
        }
    }
    assert_eq!(ok_count, 1, "exactly one thread may consume cycle_seq=42");
    assert_eq!(err_count, THREADS - 1);
    assert_eq!(mock.mock_heartbeat_count(), 1);
    assert_eq!(mock.deadman_last_proof_cycle_seq(), 42);

    // Part B: Concurrent distinct sequence numbers never regress last_proof_cycle_seq.
    let barrier2 = Arc::new(Barrier::new(THREADS));
    let mut handles2 = Vec::with_capacity(THREADS);
    for idx in 0..THREADS {
        let m = Arc::clone(&mock);
        let b = Arc::clone(&barrier2);
        // Launch in descending order to maximize out-of-order contention.
        let seq = 100 + (THREADS - idx) as u64;
        let proof = verified_proof(active_gen, seq).expect("valid proof");
        handles2.push(std::thread::spawn(move || {
            b.wait();
            m.heartbeat_deadman_with_proof(proof)
        }));
    }

    let mut ok2 = 0usize;
    for h in handles2 {
        match h.join().expect("worker thread") {
            Ok(()) => ok2 += 1,
            Err(PlatformError::InvalidArgument(_)) => {}
            Err(other) => panic!("unexpected error from concurrent distinct seqs: {other:?}"),
        }
    }
    assert!(ok2 >= 1);
    assert_eq!(
        mock.deadman_last_proof_cycle_seq(),
        100 + THREADS as u64,
        "last_proof_cycle_seq must converge to the highest sequence without regressing"
    );
    assert_eq!(mock.mock_heartbeat_count(), 1 + ok2 as u64);
}

// ============================================================================
// REV1-P3-1: Repeated overlapping CPU ranges do not cause unbounded Vec growth
// ============================================================================
#[test]
fn rev1_p3_cpu_range_parsers_use_bounded_bitset_for_repeated_ranges() {
    let repeated = "0-4096,".repeat(1_000);
    let trimmed = repeated.trim_end_matches(',');

    let sysfs_cpus = ucc_hardware::sysfs::parse_cpu_range(trimmed).expect("valid repeated range");
    assert_eq!(sysfs_cpus.len(), 4097);
    assert_eq!(sysfs_cpus.first(), Some(&0));
    assert_eq!(sysfs_cpus.last(), Some(&4096));

    let topo_cpus = ucc_hardware::cpu::topology::parse_cpu_range_list(trimmed);
    assert_eq!(topo_cpus.len(), 4097);
    assert_eq!(topo_cpus.first(), Some(&0));
    assert_eq!(topo_cpus.last(), Some(&4096));
}

// ============================================================================
// RC-009 / R6-2: A Normal caller verdict cannot excuse inadequate cooling.
// The mock reads back only 40% duty, below both raw temperature floors.
// ============================================================================
#[test]
fn rc009_fan_controller_blocks_deadman_renewal_below_required_duty() {
    use ucc_hardware::fan_controller::FanController;
    use ucc_hardware::platform::{PlatformBackend, ThermalPolicyVerdict};
    use ucc_hardware::uwcc::uapi::{MockUwccTransport, UwccTransportWrite};
    use ucc_hardware::uwcc::{uwcc_ec_reg, UwccBackend};

    // Positive control: live temps < 80C allow deadman renewal under Normal policy.
    {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(uwcc_ec_reg::CPU_TEMP_C, 55);
        transport.set_reg(uwcc_ec_reg::GPU_TEMP_C, 50);
        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        let mut fc = FanController::new(&backend, test_profile(), false);
        backend.set_fan_speed_percent(0, 50).expect("claim deadman");
        let hb_before = transport
            .journal()
            .iter()
            .filter(|w| matches!(w, UwccTransportWrite::Heartbeat { .. }))
            .count();
        let _ = fc.tick_cancellable_verified(
            &backend,
            true,
            1_000,
            0,
            3_000,
            ThermalPolicyVerdict::Normal,
            || false,
        );
        let hb_after = transport
            .journal()
            .iter()
            .filter(|w| matches!(w, UwccTransportWrite::Heartbeat { .. }))
            .count();
        assert_eq!(
            hb_after,
            hb_before + 1,
            "deadman heartbeat must renew when live temps are normal (< 80C)"
        );
    }

    // Negative cases: low measured duty at >= 80C or >= 90C must block renewal
    // even when caller passes ThermalPolicyVerdict::Normal.
    for (temp_c, label) in [(85u8, "Warning >= 80C"), (95u8, "Emergency >= 90C")] {
        let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
        transport.set_reg(uwcc_ec_reg::CPU_TEMP_C, temp_c);
        transport.set_reg(uwcc_ec_reg::GPU_TEMP_C, 50);
        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
        let mut fc = FanController::new(&backend, test_profile(), false);

        backend.set_fan_speed_percent(0, 50).expect("claim deadman");
        let hb_before = transport
            .journal()
            .iter()
            .filter(|w| matches!(w, UwccTransportWrite::Heartbeat { .. }))
            .count();

        let _ = fc.tick_cancellable_verified(
            &backend,
            true,
            1_000,
            0,
            3_000,
            ThermalPolicyVerdict::Normal,
            || false,
        );
        let hb_after = transport
            .journal()
            .iter()
            .filter(|w| matches!(w, UwccTransportWrite::Heartbeat { .. }))
            .count();
        assert_eq!(
            hb_after, hb_before,
            "40% duty must not renew at {label} even when caller passes Normal"
        );
    }
}

// ============================================================================
// RC-010 / R7-1 & R7-2: Deadman cycle_seq u64::MAX-1 saturation clears lease
//                       and userspace SMRW enforces 0x0100 table limit.
// ============================================================================
#[test]
fn rc010_uwcc_deadman_cycle_seq_saturation_and_smrw_table_limit() {
    use ucc_hardware::platform::{
        PlatformBackend, PlatformError, ThermalCycleEvidence, ThermalCycleProof,
        ThermalPolicyVerdict,
    };
    use ucc_hardware::uwcc::uapi::{
        MockUwccTransport, UwccSmrw, UwccTransport, UWCC_SMRW_TABLE_LIMIT,
    };
    use ucc_hardware::uwcc::UwccBackend;

    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // R7-2: SMRW offset + len > 0x0100 must fail closed with InvalidArgument.
    let oob_req = UwccSmrw {
        offset: (UWCC_SMRW_TABLE_LIMIT - 16) as u16,
        len: 32,
        ..UwccSmrw::default()
    };
    assert!(matches!(
        transport.smrw(oob_req),
        Err(PlatformError::InvalidArgument(_))
    ));
    let ok_req = UwccSmrw {
        offset: (UWCC_SMRW_TABLE_LIMIT - 16) as u16,
        len: 16,
        ..UwccSmrw::default()
    };
    assert!(transport.smrw(ok_req).is_ok());

    // R7-1: consuming cycle_seq == u64::MAX - 1 must succeed once and immediately release
    // the local deadman lease flag so it cannot stay stuck claimed.
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    backend.set_fan_speed_percent(0, 50).expect("claim deadman");
    let gen = backend.deadman_owner_generation().expect("claimed gen");
    let proof = ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: gen,
        cycle_seq: u64::MAX - 1,
        sample_age_ms: 0,
        max_sample_age_ms: 3000,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .expect("u64::MAX - 1 proof must be valid");
    backend
        .heartbeat_deadman_with_proof(proof)
        .expect("final cycle_seq heartbeat succeeds");
    assert!(
        !backend.is_deadman_lease_claimed(),
        "deadman lease must be marked unclaimed after consuming cycle_seq == u64::MAX - 1"
    );
}

// ============================================================================
// RC-013: send_fan_heartbeat rejects seq==0 & replay; MockPlatformBackend
//         mirrors u64::MAX - 1 deadman saturation release.
// ============================================================================
#[test]
fn rc013_heartbeat_seq_validation_and_mock_deadman_saturation_parity() {
    use ucc_hardware::platform::{
        MockPlatformBackend, PlatformBackend, PlatformCapabilities, PlatformError,
        ThermalCycleEvidence, ThermalCycleProof, ThermalPolicyVerdict,
    };
    use ucc_hardware::uwcc::uapi::{MockUwccTransport, UwccTransport};

    // 1. R7-5: send_fan_heartbeat rejects seq == 0 and non-increasing seq.
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let gen = transport.claim_fan_owner(0).expect("claim");
    assert!(matches!(
        transport.send_fan_heartbeat(0, gen, 0),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(transport.send_fan_heartbeat(1, gen, 0).is_ok());
    assert!(matches!(
        transport.send_fan_heartbeat(1, gen, 0),
        Err(PlatformError::InvalidArgument(_))
    ));

    // 2. R6-03 / R10-02: MockPlatformBackend releases deadman lease at cycle_seq == u64::MAX - 1.
    let mut caps = PlatformCapabilities::default();
    caps.device.number_of_fans = 2;
    let mock = MockPlatformBackend::new(caps);
    mock.set_mock_deadman_lease_claimed(true);
    let mgen = mock.deadman_owner_generation().expect("mock gen");
    let proof = ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation: mgen,
        cycle_seq: u64::MAX - 1,
        sample_age_ms: 0,
        max_sample_age_ms: 3000,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .expect("valid max-1 proof");
    mock.heartbeat_deadman_with_proof(proof)
        .expect("final proof succeeds");
    assert!(
        !mock.is_deadman_lease_claimed(),
        "MockPlatformBackend must release deadman lease after cycle_seq == u64::MAX - 1"
    );
}

#[test]
fn revoked_fan_lease_waits_for_cooldown_without_claim_loop() {
    use ucc_hardware::{
        uwcc_ec_reg, FanController, MockUwccTransport, PlatformBackend, UwccBackend,
    };
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    let mut fc = FanController::new(&backend, test_profile(), false);
    fc.tick(&backend, true, 0);
    assert!(backend.deadman_owner_generation().is_some());
    transport.set_reg(uwcc_ec_reg::CPU_TEMP_C, 85);
    fc.tick(&backend, true, 1000);
    backend.reset_deadman_lease();
    transport.clear_journal();
    for (time, temp) in [(16000, 85), (32000, 84), (33000, 79), (34000, 78)] {
        transport.set_reg(uwcc_ec_reg::CPU_TEMP_C, temp);
        let snap = fc.tick(&backend, true, time);
        assert!(snap.fallback_auto);
        assert_eq!(snap.speeds_percent, [Some(40), Some(35)]);
        assert!(backend.deadman_owner_generation().is_none());
        assert!(transport.journal().is_empty());
    }
    transport.set_reg(uwcc_ec_reg::CPU_TEMP_C, 70);
    assert!(!fc.tick(&backend, true, 35000).fallback_auto);
    assert!(backend.deadman_owner_generation().is_some());
}

#[test]
fn sustained_load_renews_verified_active_cooling_across_multiple_timeouts() {
    use ucc_hardware::{uwcc_ec_reg as ec, MockUwccTransport, UwccBackend};
    let hw = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(hw.clone(), None, None);
    let mut ctrl = FanController::new(&backend, test_profile(), false);
    ctrl.tick(&backend, true, 0);
    let owner = backend.deadman_owner_generation().unwrap();
    let first_seq = backend.deadman_last_proof_cycle_seq();
    hw.set_reg(ec::CPU_FAN_DUTY_READ, 160);
    hw.set_reg(ec::GPU_FAN_DUTY_READ, 200);
    for sec in 1..=60 {
        let cpu = if sec > 40 {
            95
        } else {
            [80, 83, 86, 89][sec % 4]
        };
        hw.set_reg(ec::CPU_TEMP_C, cpu);
        if cpu >= 90 {
            hw.set_reg(ec::CPU_FAN_DUTY_READ, 200);
        }
        hw.set_reg(ec::GPU_TEMP_C, if sec > 30 { 85 } else { 42 });
        let snap = ctrl.tick(&backend, true, sec as i64 * 1000);
        assert!(!snap.fallback_auto);
        assert!(snap.calculated_speeds[0].unwrap() >= if cpu >= 90 { 100 } else { 80 });
        assert_eq!(backend.deadman_owner_generation(), Some(owner));
        assert_eq!(
            backend.deadman_last_proof_cycle_seq(),
            first_seq + sec as u64
        );
    }
}

#[test]
fn ramfan_same_speed_toggle_preserves_independent_curves_and_lease() {
    use ucc_core::FanPoint;
    use ucc_hardware::{uwcc_ec_reg as ec, MockUwccTransport, UwccBackend};

    let hw = Arc::new(MockUwccTransport::chassis_0x1a_default());
    hw.set_reg(ec::FAN_CTRL_CAPS, ec::FAN_CTRL_CAPS_RAMFAN15_BIT);
    hw.set_reg(ec::CUSTOM_MODE_ENABLE, 0xC0);
    hw.set_reg(ec::CUSTOM_MODE_CTRL, 0x80);
    hw.set_reg(ec::FAN_MANUAL_MODE, ec::FAN_MODE_USER_BIT);
    hw.set_reg(ec::CPU_TEMP_C, 86);
    hw.set_reg(ec::GPU_TEMP_C, 44);
    hw.set_reg(ec::CPU_FAN_DUTY_READ, 200);
    let backend = UwccBackend::new(hw.clone(), None, None);
    let mut profile = test_profile();
    profile.table_cpu = vec![FanPoint::new(40, 30), FanPoint::new(85, 100)];
    profile.table_gpu = vec![FanPoint::new(50, 30), FanPoint::new(85, 100)];
    let mut ctrl = FanController::new(&backend, profile, false);

    // Keep the same controller and EC state across both transitions. A stuck
    // shared boost bit would override the GPU table even with a correct target.
    let mut owner = None;
    let mut seq = backend.deadman_last_proof_cycle_seq();
    for (phase, (same, gpu)) in [(false, 30), (true, 100), (false, 30)]
        .into_iter()
        .enumerate()
    {
        ctrl.set_same_speed(same);
        hw.set_reg(ec::GPU_FAN_DUTY_READ, gpu * 2);
        for tick in 0..20 {
            let snap = ctrl.tick(&backend, true, (phase as i64 * 20 + tick) * 1000);
            assert!(!snap.fallback_auto);
            assert_eq!(snap.calculated_speeds, [Some(100), Some(gpu)]);
            assert_eq!(hw.get_reg(0x0F21), Some(200));
            assert_eq!(hw.get_reg(0x0F51), Some(gpu * 2));
            let mode = hw.get_reg(ec::FAN_MANUAL_MODE).unwrap();
            assert_eq!(mode & ec::FAN_MODE_BOOST_BIT != 0, same);
            let generation = backend.deadman_owner_generation().unwrap();
            assert_eq!(*owner.get_or_insert(generation), generation);
            seq += 1;
            assert_eq!(backend.deadman_last_proof_cycle_seq(), seq);
        }
    }
}

#[test]
fn sustained_load_requires_real_cooling_on_every_hot_channel() {
    use ucc_hardware::{uwcc_ec_reg as ec, MockUwccTransport, UwccBackend};
    use ThermalPolicyVerdict::{Emergency, Normal, Unknown, Warning};
    for (cpu, gpu, duty, rpm, age, policy, renew) in [
        (85, 80, 160, 4000, 0, Normal, true),
        (85, 80, 158, 4000, 0, Normal, false),
        (85, 80, 200, 0, 0, Normal, false),
        (85, 80, 200, u16::MAX, 0, Normal, false),
        (85, 80, 201, 4000, 0, Normal, false),
        (85, 80, 200, 4000, 3001, Normal, false),
        (85, 80, 200, 4000, 0, Warning, false),
        (85, 80, 200, 4000, 0, Unknown, false),
        (85, 80, 200, 4000, 0, Emergency, false),
        (90, 84, 200, 4000, 0, Normal, true),
        (84, 90, 200, 4000, 0, Normal, true),
        (84, 90, 198, 4000, 0, Normal, false),
        (84, 95, 200, 0, 0, Normal, false),
        (90, 95, 200, 4000, 0, Emergency, false),
        (85, 0, 200, 4000, 0, Normal, false),
    ] {
        let hw = Arc::new(MockUwccTransport::chassis_0x1a_default());
        let backend = UwccBackend::new(hw.clone(), None, None);
        let mut ctrl = FanController::new(&backend, test_profile(), false);
        ctrl.tick(&backend, true, 0);
        let seq = backend.deadman_last_proof_cycle_seq();
        hw.set_reg(ec::CPU_TEMP_C, cpu);
        hw.set_reg(ec::GPU_TEMP_C, gpu);
        hw.set_reg(ec::CPU_FAN_DUTY_READ, 200);
        hw.set_reg(ec::GPU_FAN_DUTY_READ, duty);
        let [hi, lo] = rpm.to_be_bytes();
        hw.set_reg(ec::GPU_FAN_RPM_HI, hi);
        hw.set_reg(ec::GPU_FAN_RPM_LO, lo);
        let snap =
            ctrl.tick_cancellable_verified(&backend, true, 1000, age, 3000, policy, || false);
        if cpu == 90 || gpu == 90 {
            assert!(snap.calculated_speeds.contains(&Some(100)));
        }
        assert_eq!(
            backend.deadman_last_proof_cycle_seq(),
            seq + u64::from(renew),
            "{cpu}/{gpu} duty={duty} rpm={rpm} age={age} policy={policy:?}"
        );
    }
}
