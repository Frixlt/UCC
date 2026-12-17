// SPDX-License-Identifier: GPL-3.0-or-later
//! Round 1 stabilization regression tests for `HardwareArbiter` and `LifecycleCoordinator`:
//! - Finding 1: `HardwareArbiter::wait_quiescent_until` uses real monotonic `Instant` deadline.
//! - Finding 2: `LifecycleCoordinator::execute_p0_triad` honors `FencingToken::is_cancelled()`
//!   between P0 EC safety writes.
//! - Finding 4: `LifecycleCoordinator` resets `resume_safety_check` in `suspend()` /
//!   `begin_resume()` and clears `resume_preconditions_verified` when downgraded to `SafetyPending`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use ucc_contracts::{LifecycleState, OwnershipState};
use ucc_core::clock::{AwakeInstant, BootTimestamp};
use ucc_daemon_core::lifecycle::{ResumePreconditions, ResumeSafetyCheck};
use ucc_daemon_core::{
    ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain, HardwareHealth,
    LifecycleCoordinator, LifecycleError, P0SafetyHardwarePort, StateStore,
};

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

struct CancellingP0Port {
    arbiter: Arc<HardwareArbiter>,
    cancel_on_step: u8, // 1 = fence during set_pwup, 2 = poison Ec during set_mode_enable
    pwup_calls: AtomicUsize,
    mode_enable_calls: AtomicUsize,
    fans_auto_calls: AtomicUsize,
}

impl P0SafetyHardwarePort for CancellingP0Port {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        self.pwup_calls.fetch_add(1, Ordering::SeqCst);
        if self.cancel_on_step == 1 {
            let _ = self.arbiter.engage_p0_fence(OwnershipState::Fenced(0));
        }
        Ok(())
    }

    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        self.mode_enable_calls.fetch_add(1, Ordering::SeqCst);
        if self.cancel_on_step == 2 {
            self.arbiter.mark_domain_poisoned(HardwareDomain::Ec);
        }
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), String> {
        self.fans_auto_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn r1_wait_quiescent_until_uses_monotonic_deadline_not_nominal_sleep_count() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let _epoch = arbiter.claim_ownership().expect("initial claim");

    let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let arb_worker = Arc::clone(&arbiter);
    let worker_handle = std::thread::spawn(move || {
        arb_worker.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_token| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            },
        )
    });
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker task must start");

    // Zero timeout checks once and returns false immediately while busy.
    assert!(!arbiter.wait_quiescent_until(Duration::ZERO, || false));

    // Each iteration incurs a 10 ms delay inside `cancelled()`; with a 25 ms monotonic deadline
    // the loop must stop after at most a few iterations instead of 25+ nominal 1 ms steps.
    let probe_calls = AtomicUsize::new(0);
    let started = Instant::now();
    let became_idle = arbiter.wait_quiescent_until(Duration::from_millis(25), || {
        probe_calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(10));
        false
    });
    let elapsed = started.elapsed();

    assert!(!became_idle, "busy worker must time out");
    let calls = probe_calls.load(Ordering::SeqCst);
    assert!(
        (1..=5).contains(&calls),
        "wait_quiescent_until should bound iterations by real elapsed monotonic time, got {calls} calls in {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "wait_quiescent_until overran wall-clock budget: {elapsed:?}"
    );

    let _ = release_tx.send(());
    let _ = worker_handle.join().expect("worker join");

    // Once drained, even a zero-duration check observes quiescence.
    assert!(arbiter.wait_quiescent_until(Duration::ZERO, || false));
    arbiter.shutdown_workers();
}

#[test]
fn r1_execute_p0_triad_stops_on_fencing_token_cancellation_between_steps() {
    // Case A: Epoch fence advances during set_pwup -> set_mode_enable and set_fans_auto are skipped.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::default());
        let coord =
            LifecycleCoordinator::new(Arc::clone(&arbiter), store, Duration::from_millis(200));
        coord.mark_running(false).expect("Starting -> Running");

        let hw = Arc::new(CancellingP0Port {
            arbiter: Arc::clone(&arbiter),
            cancel_on_step: 1,
            pwup_calls: AtomicUsize::new(0),
            mode_enable_calls: AtomicUsize::new(0),
            fans_auto_calls: AtomicUsize::new(0),
        });
        let report = coord.suspend(Arc::clone(&hw)).expect("suspend completes");

        assert!(report.pwup_ok);
        assert!(!report.mode_enable_ok);
        assert!(!report.fans_auto_ok);
        assert!(!report.all_ok());
        assert_eq!(hw.pwup_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hw.mode_enable_calls.load(Ordering::SeqCst), 0);
        assert_eq!(hw.fans_auto_calls.load(Ordering::SeqCst), 0);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("set_mode_enable") && e.contains("cancelled")),
            "expected cancellation error for set_mode_enable, got {:?}",
            report.errors
        );
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Degraded
        );
        arbiter.shutdown_workers();
    }

    // Case B: EC domain poisoned during set_mode_enable -> set_fans_auto is skipped.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::default());
        let coord =
            LifecycleCoordinator::new(Arc::clone(&arbiter), store, Duration::from_millis(200));
        coord.mark_running(false).expect("Starting -> Running");

        let hw = Arc::new(CancellingP0Port {
            arbiter: Arc::clone(&arbiter),
            cancel_on_step: 2,
            pwup_calls: AtomicUsize::new(0),
            mode_enable_calls: AtomicUsize::new(0),
            fans_auto_calls: AtomicUsize::new(0),
        });
        let report = coord.suspend(Arc::clone(&hw)).expect("suspend completes");

        assert!(report.pwup_ok);
        assert!(report.mode_enable_ok);
        assert!(!report.fans_auto_ok);
        assert!(report.ec_poisoned);
        assert!(!report.all_ok());
        assert_eq!(hw.pwup_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hw.mode_enable_calls.load(Ordering::SeqCst), 1);
        assert_eq!(hw.fans_auto_calls.load(Ordering::SeqCst), 0);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("set_fans_auto") && e.contains("cancelled")),
            "expected cancellation error for set_fans_auto, got {:?}",
            report.errors
        );
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Poisoned
        );
        arbiter.shutdown_workers();
    }
}

#[test]
fn r1_resume_safety_check_reset_on_suspend_begin_resume_and_downgrade() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::default());
    let coord = LifecycleCoordinator::new(Arc::clone(&arbiter), store, Duration::from_millis(200));
    let hw = Arc::new(NoopP0Port);

    coord.mark_running(false).expect("Starting -> Running");
    coord.record_suspend_clock(
        AwakeInstant::from_nanos(1_000),
        BootTimestamp::new([7u8; 16], 2_000),
    );
    let rep = coord
        .suspend(Arc::clone(&hw))
        .expect("Running -> Suspended");
    assert!(rep.all_ok());
    coord.begin_resume().expect("Suspended -> Resuming");

    // 1. Downgrading to SafetyPending clears previously verified ResumePreconditions.
    let valid_pre = ResumePreconditions {
        safety_check: ResumeSafetyCheck::AutoVerified,
        boot_leases_expired: true,
        awake_now: AwakeInstant::from_nanos(1_500),
        boot_now: BootTimestamp::new([7u8; 16], 2_500),
    };
    coord
        .verify_resume_preconditions(valid_pre)
        .expect("valid preconditions verify");
    assert_eq!(coord.resume_preconditions_verified(), Some(valid_pre));

    coord.set_resume_safety_check(ResumeSafetyCheck::SafetyPending);
    assert_eq!(
        coord.resume_preconditions_verified(),
        None,
        "downgrading to SafetyPending must clear resume_preconditions_verified"
    );
    assert!(matches!(
        coord.mark_running(false),
        Err(LifecycleError::InvalidTransition {
            from: LifecycleState::Resuming,
            to: LifecycleState::Running,
        })
    ));
    assert!(matches!(
        coord.mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::SafetyPending,
                ..valid_pre
            }
        ),
        Err(LifecycleError::ResumePreconditionFailed { .. })
    ));

    // 2. Suspending from Resuming resets stale SafetyPending so the next resume starts clean.
    let rep2 = coord
        .suspend(Arc::clone(&hw))
        .expect("Resuming -> Suspended");
    assert!(rep2.all_ok());
    assert_eq!(coord.phase(), LifecycleState::Suspended);
    coord.begin_resume().expect("Suspended -> Resuming");
    coord
        .mark_running_from_resume(false, valid_pre)
        .expect("stale SafetyPending must be cleared across suspend/begin_resume");
    assert_eq!(coord.phase(), LifecycleState::Running);

    // 3. begin_resume() itself clears any stale resume_safety_check set prior to resuming.
    let rep3 = coord
        .suspend(Arc::clone(&hw))
        .expect("Running -> Suspended");
    assert!(rep3.all_ok());
    coord.set_resume_safety_check(ResumeSafetyCheck::SafetyPending);
    coord.begin_resume().expect("Suspended -> Resuming");
    coord
        .mark_running_from_resume(false, valid_pre)
        .expect("begin_resume must reset stale SafetyPending");
    assert_eq!(coord.phase(), LifecycleState::Running);

    arbiter.shutdown_workers();
}

#[test]
fn rev7_p3_wait_quiescent_until_handles_duration_max_without_panic() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    assert!(
        arbiter.wait_quiescent_until(Duration::MAX, || false),
        "idle arbiter with Duration::MAX must return true without Instant overflow panic"
    );
    assert!(
        !arbiter.wait_quiescent_until(Duration::MAX, || true),
        "cancelled wait_quiescent_until with Duration::MAX must return false without panic"
    );
    arbiter.shutdown_workers();
}
