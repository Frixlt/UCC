// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave-4 deterministic integration tests for `ucc-daemon-core` covering remaining
//! uncovered behavioral paths across:
//! - `lifecycle.rs` (invalid transitions, fans_auto error, panic-unwind guards, transition status)
//! - `ports.rs`, `arbiter.rs`, `arbiter_queue.rs`, `arbiter_conflict.rs`, `arbiter_shutdown.rs`
//! - `executor.rs`, `executor_dispatch.rs`, `executor_leases.rs`, `executor_helpers.rs`
//! - `journal.rs`, `journal_io.rs`, `journal_guard.rs`, `tx.rs`, `tx_superseded.rs`
//! - `controllers.rs`, `controllers_helpers.rs`, `lease.rs`, `lease_ops.rs`, `state.rs`,
//!   `event_bus.rs`, `telemetry.rs`

mod common;
use common::BoundedBarrier as Barrier;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CapabilitySnapshot, CasOutcome, CoreCommand,
    JournalEntry, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, LeaseSpec,
    LifecycleState, OpId as ContractOpId, OwnershipState, PrivilegeLevel, ResourceKey,
    ResourceValue, SessionIdentity, SystemEvent, TrustZone, TxOutcome, WriteState,
    CONTRACT_VERSION,
};
use ucc_core::clock::{AwakeDeadline, AwakeInstant, MockDeterministicClock, OpDeadline};
use ucc_core::execution::{
    AuthToken, CommandPort, DispatchReject, EffectCommand, OffloadLane, OpId as CoreOpId,
};
use ucc_daemon_core::ports::ArbiterCommandPort;
use ucc_daemon_core::{
    ensure_parent_dir_durable, ActionExecutor, ActionHardwarePort, ArbiterError, ArbiterLimits,
    ArbiterPriority, CapabilityRegistry, CoolingController, DisplayDeviceController, EdgeEmitError,
    EventBus, HardwareArbiter, HardwareDomain, HardwareHealth, JournalTransactionGuard,
    LeaseManager, LeaseQuotas, LifecycleCoordinator, LifecycleError, LightingController,
    P0SafetyHardwarePort, PersistOutcome, ProfileTxEngine, StateSnapshot, StateStore,
    StepApplyOutcome, StepError, TelemetrySampleInput, TelemetryStore, ThermalSafetyState,
    TransitionStatus, TxJournal, TxRequest, TxStep, SENSOR_WATCHDOG_TIMEOUT_NS,
};

// ============================================================================
// Shared test helpers
// ============================================================================

fn core_auth(name: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::internal(name),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn plugin_admin_auth(name: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::internal(name),
        granted: PrivilegeLevel::ManagePlugins,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn user_auth(uid: u32, key: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal {
            quota_key: key.to_string(),
            uid: Some(uid),
            pid: Some(4321),
            transport_id: Some(format!("dbus:{uid}")),
        },
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn make_session(conn: &str, principal: &str, generation: u64) -> SessionIdentity {
    SessionIdentity {
        connection_id: conn.to_string(),
        principal: principal.to_string(),
        generation,
    }
}

fn make_envelope(
    auth: AuthContext,
    payload: ActionPayload,
    deadline_ms: Option<u64>,
    idem_key: Option<&str>,
    session: Option<SessionIdentity>,
) -> ActionEnvelope {
    let id = payload.action_id();
    ActionEnvelope {
        correlation_id: 1,
        request: ActionRequest {
            schema_version: CONTRACT_VERSION,
            id,
            payload,
            expected_revision: None,
            idempotency_key: idem_key.map(str::to_string),
            deadline_ms,
            lease: None,
        },
        auth,
        session,
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
    }
}

fn make_running_executor(
    clock: Arc<MockDeterministicClock>,
    port: Option<Arc<dyn ActionHardwarePort>>,
    quotas: Option<LeaseQuotas>,
) -> (Arc<StateStore>, Arc<HardwareArbiter>, Arc<ActionExecutor>) {
    let state = Arc::new(StateStore::new(StateSnapshot::default()));
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let _epoch = arbiter.claim_ownership().expect("claim ownership");
    let (own, ep) = arbiter.ownership_and_epoch();
    state.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.observed.ownership = own;
        st.observed.arbiter_epoch = ep;
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
    });
    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let leases = Arc::new(LeaseManager::new(quotas.unwrap_or_default()));
    let bus = Arc::new(EventBus::new());
    let exec = match port {
        Some(p) => ActionExecutor::with_hardware_port(
            Arc::clone(&state),
            leases,
            Arc::clone(&arbiter),
            caps,
            bus,
            clock,
            false,
            p,
        ),
        None => ActionExecutor::new(
            Arc::clone(&state),
            leases,
            Arc::clone(&arbiter),
            caps,
            bus,
            clock,
            false,
        ),
    };
    (state, arbiter, Arc::new(exec))
}

fn effect_cmd(op: u64, lane: OffloadLane) -> EffectCommand {
    EffectCommand {
        op_id: CoreOpId(op),
        lane,
        resource: ResourceKey::new("sysfs.brightness"),
        target: ResourceValue::U64(50),
        deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000_000))),
    }
}

fn auth_token(generation: u64) -> AuthToken {
    AuthToken {
        principal: "uid:1000".into(),
        generation,
    }
}

struct OkP0Hw;
impl P0SafetyHardwarePort for OkP0Hw {
    fn set_pwup(&self, _enabled: bool, _delay_s: u8) -> Result<(), String> {
        Ok(())
    }
    fn set_mode_enable(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        Ok(())
    }
}

struct FansAutoErrP0Hw;
impl P0SafetyHardwarePort for FansAutoErrP0Hw {
    fn set_pwup(&self, _enabled: bool, _delay_s: u8) -> Result<(), String> {
        Ok(())
    }
    fn set_mode_enable(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        Err("ec fan auto register rejected".to_string())
    }
}

/// Drops with a panic when dropped on the caller thread (e.g. when the arbiter
/// rejects `execute_lifecycle_handoff` because workers are already stopped),
/// recording that `Drop` actually executed before panicking.
struct PanicOnDropP0Hw(Arc<AtomicBool>);
impl P0SafetyHardwarePort for PanicOnDropP0Hw {
    fn set_pwup(&self, _enabled: bool, _delay_s: u8) -> Result<(), String> {
        Ok(())
    }
    fn set_mode_enable(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        Ok(())
    }
}
impl Drop for PanicOnDropP0Hw {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        panic!("simulated panic during P0 handoff cleanup");
    }
}

// ============================================================================
// 1. Lifecycle: invalid transitions, fans_auto error, panic-unwind guards, status
// ============================================================================

#[test]
fn lifecycle_invalid_transitions_fans_auto_error_and_panic_guards() {
    // 1a. Invalid transitions for mark_running & begin_resume, plus PartialDegraded/Converged
    //     in publish_state_locked and set_fans_auto Err branch.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state),
            Duration::from_millis(200),
        );

        // Invalid begin_resume from Starting.
        assert!(matches!(
            coord.begin_resume(),
            Err(LifecycleError::InvalidTransition {
                from: LifecycleState::Starting,
                to: LifecycleState::Resuming
            })
        ));

        state.commit_transition(|st| {
            *st.transition_status = TransitionStatus::InProgress;
        });
        // Transition Starting -> Running (degraded=true) sets PartialDegraded when not Unknown.
        let _ep = coord.mark_running(true).expect("mark_running degraded");
        assert_eq!(
            state.load().transition_status,
            TransitionStatus::PartialDegraded
        );

        // Invalid mark_running from Running.
        assert!(matches!(
            coord.mark_running(false),
            Err(LifecycleError::InvalidTransition {
                from: LifecycleState::Running,
                to: LifecycleState::Running
            })
        ));

        // Invalid begin_resume from Running.
        assert!(matches!(
            coord.begin_resume(),
            Err(LifecycleError::InvalidTransition {
                from: LifecycleState::Running,
                to: LifecycleState::Resuming
            })
        ));

        // Suspend with set_fans_auto returning Err -> fans_auto_ok == false, error logged.
        let rep = coord
            .suspend(Arc::new(FansAutoErrP0Hw))
            .expect("suspend with fans_auto err");
        assert!(rep.pwup_ok);
        assert!(rep.mode_enable_ok);
        assert!(!rep.fans_auto_ok);
        assert!(rep
            .errors
            .iter()
            .any(|e| e.contains("set_fans_auto: ec fan auto register rejected")));

        let _ = coord.shutdown(Arc::new(OkP0Hw));
    }

    // 1b. P0FlightGuard::drop on panic during suspend (EC Healthy -> Degraded).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state),
            Duration::from_millis(200),
        );
        state.commit_transition(|st| {
            *st.transition_status = TransitionStatus::InProgress;
        });
        let _ep = coord.mark_running(false).expect("mark_running");
        coord.mark_reconciled().expect("mark_reconciled");
        assert_eq!(state.load().transition_status, TransitionStatus::Converged);

        // Stop arbiter workers so execute_lifecycle_handoff rejects and drops the sole Arc<PanicOnDropP0Hw>
        // synchronously on the caller thread; arbiter catch_unwind isolates the drop panic while suspend
        // degrades EC and transitions cleanly to Suspended/Unknown.
        arbiter.shutdown_workers();
        let dropped = Arc::new(AtomicBool::new(false));
        let report = coord
            .suspend(Arc::new(PanicOnDropP0Hw(Arc::clone(&dropped))))
            .expect("suspend isolates PanicOnDropP0Hw drop panic");
        assert!(
            dropped.load(Ordering::Acquire),
            "PanicOnDropP0Hw::drop must run"
        );
        assert!(
            !report.errors.is_empty(),
            "expected P0 handoff error report"
        );
        assert_eq!(coord.phase(), LifecycleState::Suspended);
        assert!(!coord.sleep_inhibitor_held());
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Degraded
        );
        assert_eq!(state.load().transition_status, TransitionStatus::Unknown);
    }

    // 1c. P0FlightGuard::drop on unwind when EC is already Poisoned (preserves Poisoned).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state),
            Duration::from_millis(200),
        );
        let _ep = coord.mark_running(false).expect("mark_running");

        arbiter.mark_domain_poisoned(HardwareDomain::Ec);
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Poisoned
        );
        arbiter.shutdown_workers();

        let dropped = Arc::new(AtomicBool::new(false));
        let panic_res = catch_unwind(AssertUnwindSafe(|| {
            let _ = coord.suspend(Arc::new(PanicOnDropP0Hw(Arc::clone(&dropped))));
        }));
        assert!(
            panic_res.is_err(),
            "expected PanicOnDropP0Hw unwind on Poisoned early-return"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "PanicOnDropP0Hw::drop must run"
        );
        assert_eq!(coord.phase(), LifecycleState::Suspended);
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Poisoned
        );
    }

    // 1d. ShutdownGuard::drop on panic during shutdown (EC Healthy -> Degraded).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state),
            Duration::from_millis(200),
        );
        let _ep = coord.mark_running(false).expect("mark_running");

        arbiter.shutdown_workers();
        let dropped = Arc::new(AtomicBool::new(false));
        let report = coord.shutdown(Arc::new(PanicOnDropP0Hw(Arc::clone(&dropped))));
        assert!(
            dropped.load(Ordering::Acquire),
            "PanicOnDropP0Hw::drop must run"
        );
        assert!(
            !report.errors.is_empty(),
            "expected P0 handoff error report"
        );
        assert_eq!(coord.phase(), LifecycleState::Stopped);
        assert!(!coord.sleep_inhibitor_held());
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Degraded
        );
        assert_eq!(state.load().transition_status, TransitionStatus::Unknown);

        // Subsequent shutdown call reuses the recorded shutdown report.
        let cached = coord.shutdown(Arc::new(OkP0Hw));
        assert!(!cached.errors.is_empty());
    }

    // 1e. ShutdownGuard::drop on unwind when EC is already Poisoned (preserves Poisoned).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&state),
            Duration::from_millis(200),
        );
        let _ep = coord.mark_running(false).expect("mark_running");

        arbiter.mark_domain_poisoned(HardwareDomain::Ec);
        arbiter.shutdown_workers();

        let dropped = Arc::new(AtomicBool::new(false));
        let panic_res = catch_unwind(AssertUnwindSafe(|| {
            let _ = coord.shutdown(Arc::new(PanicOnDropP0Hw(Arc::clone(&dropped))));
        }));
        assert!(
            panic_res.is_err(),
            "expected PanicOnDropP0Hw unwind on Poisoned early-return"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "PanicOnDropP0Hw::drop must run"
        );
        assert_eq!(coord.phase(), LifecycleState::Stopped);
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Poisoned
        );
    }
}

// ============================================================================
// 2. Ports, Arbiter, Queue, Conflict, and Shutdown edge cases
// ============================================================================

#[test]
fn arbiter_ports_queue_conflict_and_shutdown_edge_cases() {
    // 2a. ArbiterCommandPort::dispatch error & fencing mappings.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let port =
            ArbiterCommandPort::new(Arc::clone(&arbiter), Duration::from_millis(200), |_| Ok(()));
        let cmd = effect_cmd(1, OffloadLane::Display);

        // OwnershipState::Free with matching epoch 0 -> RuntimeShuttingDown (ports.rs 270).
        let err = port
            .dispatch(cmd.clone(), auth_token(0))
            .expect_err("Free ownership rejects");
        assert!(matches!(err, DispatchReject::RuntimeShuttingDown));

        // OwnershipState::Fenced(actual) with matching epoch -> StaleGeneration (ports.rs 272-277).
        let _ = arbiter.claim_ownership().expect("claim");
        let (_own, fenced_ep) = arbiter.release_ownership(OwnershipState::Fenced(0));
        let err = port
            .dispatch(cmd.clone(), auth_token(fenced_ep))
            .expect_err("Fenced ownership rejects");
        assert!(matches!(
            err,
            DispatchReject::StaleGeneration {
                expected,
                actual
            } if expected == fenced_ep && actual == fenced_ep
        ));

        // Active ownership with wrong expected_gen -> StaleGeneration inside handler (ports.rs 230-233).
        let active_ep = arbiter.claim_ownership().expect("re-claim");
        let err = port
            .dispatch(
                effect_cmd(2, OffloadLane::Display),
                auth_token(active_ep + 99),
            )
            .expect_err("wrong expected_gen rejects");
        assert!(matches!(
            err,
            DispatchReject::StaleGeneration {
                expected,
                actual
            } if expected == active_ep + 99 && actual == active_ep
        ));

        // Queued dispatch invalidated by P0 fence -> ArbiterError::StaleEpoch -> DispatchReject::StaleGeneration
        // (ports.rs 258-263).
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let s2 = Arc::clone(&started);
        let r2 = Arc::clone(&release);
        let a_blocker = Arc::clone(&arbiter);
        let blocker_t = std::thread::spawn(move || {
            let _ = a_blocker.execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2.wait();
                    r2.wait();
                },
            );
        });
        started.wait();

        let p_disp = Arc::new(ArbiterCommandPort::new(
            Arc::clone(&arbiter),
            Duration::from_secs(2),
            |_| Ok(()),
        ));
        let p2 = Arc::clone(&p_disp);
        let disp_t = std::thread::spawn(move || {
            p2.dispatch(effect_cmd(3, OffloadLane::Display), auth_token(active_ep))
        });
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::SysfsDevice, ArbiterPriority::P2Interactive) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for SysfsDevice P2 enqueue"
            );
            std::thread::yield_now();
        }

        // Engage P0 fence so epoch advances while disp_t is queued.
        let _ = arbiter.engage_p0_fence(OwnershipState::Revoking(0));
        release.wait();
        let _ = blocker_t.join();
        let disp_res = disp_t.join().expect("disp_t");
        assert!(matches!(
            disp_res,
            Err(DispatchReject::StaleGeneration { .. })
        ));

        arbiter.shutdown_workers();
    }

    // 2b. Aborted P0 pruning in worker loop, enqueue, and claim_ownership, plus retain-live in prune_aborted.
    {
        let limits = ArbiterLimits {
            p0_limit: 4,
            p1_limit: 4,
            p2_limit: 4,
            p3_limit: 4,
            p4_limit: 4,
        };
        let arbiter = Arc::new(HardwareArbiter::new(limits));
        let _ = arbiter.claim_ownership().expect("claim");

        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let s2 = Arc::clone(&started);
        let r2 = Arc::clone(&release);
        let a_blk = Arc::clone(&arbiter);
        let blk_t = std::thread::spawn(move || {
            let _ = a_blk.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2.wait();
                    r2.wait();
                },
            );
        });
        started.wait();

        // Queue an aborted P2 task and a live P2 task BEFORE poisoning Ec so prune_aborted
        // retains the live one and pop_live skips the aborted one.
        let p2_abort = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(15),
            |_tok| 2u8,
        );
        assert!(matches!(p2_abort, Err(ArbiterError::TimedOut { .. })));

        let a_p2_live = Arc::clone(&arbiter);
        let p2_live_t = std::thread::spawn(move || {
            a_p2_live.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                |_tok| 3u8,
            )
        });
        let mut p2_queued = false;
        for _ in 0..2000 {
            if arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P2Interactive) >= 1 {
                p2_queued = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            p2_queued,
            "live P2 task should be queued while Ec worker is blocked"
        );

        // Release blocker so worker skips aborted P2 (pop_live) and executes live P2.
        release.wait();
        let _ = blk_t.join();
        assert_eq!(
            p2_live_t.join().expect("p2_live_t").expect("p2_live ok"),
            3u8
        );

        // Now block Ec again and queue a P0 safety task that times out quickly (pruned_p0 > 0
        // and poisons Ec).
        let started2 = Arc::new(Barrier::new(2));
        let release2 = Arc::new(Barrier::new(2));
        let s2_b = Arc::clone(&started2);
        let r2_b = Arc::clone(&release2);
        let a_blk2 = Arc::clone(&arbiter);
        let blk_t2 = std::thread::spawn(move || {
            let _ = a_blk2.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2_b.wait();
                    r2_b.wait();
                },
            );
        });
        started2.wait();
        let p0_res = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_millis(15),
            |_tok| 1u8,
        );
        assert!(matches!(p0_res, Err(ArbiterError::TimedOut { .. })));
        release2.wait();
        let _ = blk_t2.join();

        // Also test release_ownership when EC is Poisoned -> forces OwnershipState::Fenced(next)
        // (arbiter.rs 413).
        arbiter.mark_domain_poisoned(HardwareDomain::Ec);
        let (own, _ep) = arbiter.release_ownership(OwnershipState::Revoking(0));
        assert!(matches!(own, OwnershipState::Fenced(_)));
        arbiter.shutdown_workers();
    }

    // 2c. Arbiter shutdown draining queued P0 tasks + concurrent shutdown_workers() waiters
    //     (arbiter_shutdown.rs 89, 100-108).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _ = arbiter.claim_ownership().expect("claim");

        let started = Arc::new(Barrier::new(2));
        let release_blk = Arc::new(AtomicBool::new(false));
        let s2 = Arc::clone(&started);
        let r_blk = Arc::clone(&release_blk);
        let a_blk = Arc::clone(&arbiter);
        let blk_t = std::thread::spawn(move || {
            let _ = a_blk.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2.wait();
                    for _ in 0..2000 {
                        if r_blk.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                },
            );
        });
        started.wait();

        // Queue a P0 safety task while EC worker is busy, then shut down from two threads concurrently.
        let a_p0 = Arc::clone(&arbiter);
        let p0_t = std::thread::spawn(move || {
            a_p0.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P0Safety,
                None,
                Duration::from_secs(2),
                |_tok| 99u8,
            )
        });
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for EC P0 enqueue"
            );
            std::thread::yield_now();
        }

        let a_sd1 = Arc::clone(&arbiter);
        let a_sd2 = Arc::clone(&arbiter);
        let sd1 = std::thread::spawn(move || a_sd1.shutdown_workers());
        let sd2 = std::thread::spawn(move || a_sd2.shutdown_workers());

        let p0_res = p0_t.join().expect("p0_t");
        assert!(
            matches!(
                p0_res,
                Err(ArbiterError::WorkerStopped { .. } | ArbiterError::CancelledBeforeStart)
            ),
            "unexpected p0_t shutdown outcome: {p0_res:?}"
        );
        release_blk.store(true, Ordering::Release);
        sd1.join().expect("sd1");
        sd2.join().expect("sd2");
        let _ = blk_t.join();
    }

    // 2d. claim_ownership pruning aborted P0 tasks from queue (arbiter.rs 353).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _ = arbiter.claim_ownership().expect("claim");
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let s2 = Arc::clone(&started);
        let r2 = Arc::clone(&release);
        let a_blk = Arc::clone(&arbiter);
        let blk_t = std::thread::spawn(move || {
            let _ = a_blk.execute_sync(
                HardwareDomain::HidLighting,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2.wait();
                    r2.wait();
                },
            );
        });
        started.wait();

        // Enqueue a P0 task on HidLighting that times out while queued.
        let res = arbiter.execute_sync(
            HardwareDomain::HidLighting,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_millis(15),
            |_tok| 1u8,
        );
        assert!(matches!(res, Err(ArbiterError::TimedOut { .. })));

        // Release ownership and attempt claim_ownership while HidLighting has an aborted P0 in queue.
        let _ = arbiter.release_ownership(OwnershipState::Free);
        assert!(matches!(
            arbiter.claim_ownership(),
            Err(ArbiterError::Fenced { .. })
        ));
        release.wait();
        let _ = blk_t.join();
        arbiter.shutdown_workers();
    }

    // 2e. Release worker directly after P0 and P2 timeouts (no subsequent enqueue) so the
    //     worker loop itself pops aborted P0 and P2 via pop_next/pop_live (arbiter.rs 235, 248, 259-260;
    //     arbiter_queue.rs 337-338, 366-368).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _ = arbiter.claim_ownership().expect("claim");
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let s2 = Arc::clone(&started);
        let r2 = Arc::clone(&release);
        let a_blk = Arc::clone(&arbiter);
        let blk_t = std::thread::spawn(move || {
            let _ = a_blk.execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2.wait();
                    r2.wait();
                },
            );
        });
        started.wait();

        // Queue one aborted P2 and one aborted P0, then immediately release the worker with no further enqueues.
        let _ = arbiter.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(10),
            |_tok| 1u8,
        );
        let _ = arbiter.execute_sync(
            HardwareDomain::SysfsDevice,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_millis(10),
            |_tok| 2u8,
        );
        release.wait();
        let _ = blk_t.join();
        // Wait deterministically until worker drains aborted tasks and loops back to wait.
        let drain_start = std::time::Instant::now();
        while arbiter.queued_count(HardwareDomain::SysfsDevice) > 0 {
            assert!(
                drain_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for worker to drain aborted tasks"
            );
            std::thread::yield_now();
        }
        arbiter.shutdown_workers();
    }
}

// ============================================================================
// 3. Executor, Dispatch, Leases, and Helpers coverage
// ============================================================================

struct ScriptedPort {
    state: Arc<StateStore>,
    set_reapply_pending: AtomicBool,
    temp_profile_calls: AtomicUsize,
    fail_second_temp_apply: AtomicBool,
    block_domain_start: Mutex<Option<Arc<Barrier>>>,
    block_domain_release: Mutex<Option<Arc<Barrier>>>,
}

impl ScriptedPort {
    fn new(state: Arc<StateStore>) -> Self {
        Self {
            state,
            set_reapply_pending: AtomicBool::new(false),
            temp_profile_calls: AtomicUsize::new(0),
            fail_second_temp_apply: AtomicBool::new(false),
            block_domain_start: Mutex::new(None),
            block_domain_release: Mutex::new(None),
        }
    }

    fn arm_barriers(&self, start: Arc<Barrier>, release: Arc<Barrier>) {
        *self.block_domain_start.lock().unwrap() = Some(start);
        *self.block_domain_release.lock().unwrap() = Some(release);
    }
}

impl ActionHardwarePort for ScriptedPort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        Ok(())
    }

    fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        let n = self.temp_profile_calls.fetch_add(1, Ordering::SeqCst);
        if n == 1 && self.fail_second_temp_apply.load(Ordering::SeqCst) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected second-pass temp profile error",
            ));
        }
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        Ok(())
    }

    fn execute_domain_command(
        &self,
        _cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        let start = self.block_domain_start.lock().unwrap().take();
        let rel = self.block_domain_release.lock().unwrap().take();
        if let Some(b) = start {
            b.wait();
        }
        if let Some(b) = rel {
            b.wait();
        }
        if self.set_reapply_pending.load(Ordering::SeqCst) {
            self.state.commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
            });
        }
        Ok(json!({ "ok": true }))
    }
}

#[test]
fn executor_dispatch_leases_and_helpers_coverage() {
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        1_000_000_000,
        1_000_000_000,
        1_700_000_000_000_000_000,
    ));
    let state = Arc::new(StateStore::new(StateSnapshot::default()));
    let port = Arc::new(ScriptedPort::new(Arc::clone(&state)));

    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let _ep = arbiter.claim_ownership().expect("claim");
    let (own, ep) = arbiter.ownership_and_epoch();
    state.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.observed.ownership = own;
        st.observed.arbiter_epoch = ep;
        st.desired.base_profile_id = "base".to_string();
        st.desired.active_profile_id = String::new(); // intentionally empty for line 678
    });

    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let leases = Arc::new(LeaseManager::new(LeaseQuotas {
        max_total_leases: 4,
        max_leases_per_principal: 1,
        core_reserved_slots: 1,
        max_ttl_ms: 3_600_000,
    }));
    let bus = Arc::new(EventBus::new());
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&state),
        leases,
        Arc::clone(&arbiter),
        caps,
        bus,
        Arc::clone(&clock) as Arc<dyn ucc_core::clock::DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    // 3a. get_capabilities_dto (executor.rs 214-216)
    let caps_dto = exec.get_capabilities_dto();
    assert_eq!(caps_dto.contract_version, CONTRACT_VERSION);

    // 3b. ManagePluginReserved with ManagePlugins privilege -> UnsupportedInVersion (executor_dispatch 497-500)
    let env_plugin = make_envelope(
        plugin_admin_auth("admin"),
        ActionPayload::Core(CoreCommand::ManagePluginReserved {
            plugin_id: "sample-plugin".to_string(),
        }),
        Some(1_000),
        None,
        None,
    );
    let out_plugin = exec.execute(env_plugin);
    assert!(matches!(
        out_plugin.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::UnsupportedInVersion
    ));

    // 3c. SetTempProfile when desired.active_profile_id is empty (executor_dispatch.rs 678)
    let env_temp = make_envelope(
        user_auth(1000, "u1"),
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some(1_000),
        None,
        Some(make_session(":1.1", "u1", 1)),
    );
    assert!(matches!(
        exec.execute(env_temp).outcome,
        ActionOutcome::Applied { .. }
    ));
    assert_eq!(state.load().desired.active_profile_id, "gaming");

    // get_active_leases_dto_for with a different viewer redacts principal details (executor.rs 247).
    let other_viewer = user_auth(2000, "u2");
    let redacted_leases =
        exec.get_active_leases_dto_for(&other_viewer.principal, other_viewer.trust_zone);
    assert_eq!(redacted_leases.leases.len(), 1);

    // 3d. Exceed per-principal lease quota -> LeaseLimitExceeded (executor_helpers.rs 128).
    let mut hit_quota = false;
    for i in 0..32 {
        let env_quota = make_envelope(
            user_auth(1000, "u1"),
            ActionPayload::Core(CoreCommand::AcquireLease {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(60_000),
                payload: json!({ "idx": i }),
            }),
            Some(1_000),
            None,
            Some(make_session(":1.1", "u1", 1)),
        );
        let out_quota = exec.execute(env_quota);
        if matches!(
            out_quota.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::LeaseLimitExceeded
        ) {
            hit_quota = true;
            break;
        }
    }
    assert!(
        hit_quota,
        "expected LeaseLimitExceeded after exceeding per-principal quota"
    );

    // 3e. SetActiveProfile when mode_reapply_pending becomes true -> PartiallyApplied (729-736).
    port.set_reapply_pending.store(true, Ordering::SeqCst);
    let env_set_prof = make_envelope(
        core_auth("core"),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "balanced".to_string(),
        }),
        Some(1_000),
        None,
        None,
    );
    let out_set_prof = exec.execute(env_set_prof);
    assert!(matches!(
        out_set_prof.outcome,
        ActionOutcome::PartiallyApplied { .. }
    ));
    port.set_reapply_pending.store(false, Ordering::SeqCst);
    state.commit_transition(|st| {
        st.applied.mode_reapply_pending = false;
    });

    // 3f. get_diagnostics_dto merges arbiter Degraded (via panicking task) & Poisoned over StateStore Healthy
    //     (executor_helpers 32-40).
    let _ = arbiter.execute_sync(
        HardwareDomain::SysfsDevice,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(200),
        |_tok| -> () {
            panic!("degrade sysfs_device");
        },
    );
    let diag_deg = exec.get_diagnostics_dto();
    assert_eq!(
        diag_deg
            .domain_health
            .get("sysfs_device")
            .map(String::as_str),
        Some("degraded")
    );

    arbiter.mark_domain_poisoned(HardwareDomain::HidLighting);
    let diag_pois = exec.get_diagnostics_dto();
    assert_eq!(
        diag_pois
            .domain_health
            .get("hid_lighting")
            .map(String::as_str),
        Some("poisoned")
    );

    // 3g. Concurrent profile_io_lock wait where durability_unknown or lifecycle blocks the waiter
    //     (executor_dispatch.rs 613, 616; executor_leases.rs 194, 197, 280, 283, 399, 402, 582).
    {
        let start = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        port.arm_barriers(Arc::clone(&start), Arc::clone(&release));

        let exec_hold = Arc::clone(&exec);
        let hold_t = std::thread::spawn(move || {
            exec_hold.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::SetActiveProfile {
                    profile_id: "perf".to_string(),
                }),
                Some(5_000),
                None,
                None,
            ))
        });
        start.wait();

        let exec_w1 = Arc::clone(&exec);
        let w1 = std::thread::spawn(move || {
            exec_w1.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::SetActiveProfile {
                    profile_id: "quiet".to_string(),
                }),
                Some(5_000),
                None,
                None,
            ))
        });
        let exec_w2 = Arc::clone(&exec);
        let w2 = std::thread::spawn(move || {
            exec_w2.execute(make_envelope(
                user_auth(2000, "u2"),
                ActionPayload::Core(CoreCommand::SetTempProfile {
                    profile_id: "temp2".to_string(),
                }),
                Some(5_000),
                None,
                Some(make_session(":1.2", "u2", 1)),
            ))
        });
        let exec_w3 = Arc::clone(&exec);
        let w3 = std::thread::spawn(move || {
            exec_w3.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::ClearTempProfile),
                Some(5_000),
                None,
                None,
            ))
        });
        let wait_start = std::time::Instant::now();
        while exec.active_non_cas_count() < 4 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for w1..w3 to pass dispatch admission"
            );
            std::thread::yield_now();
        }

        state.commit_transition(|st| {
            st.applied.durability_unknown = true;
        });
        release.wait();

        let _ = hold_t.join().expect("hold_t");
        assert!(matches!(
            w1.join().expect("w1").outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));
        assert!(matches!(
            w2.join().expect("w2").outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));
        assert!(matches!(
            w3.join().expect("w3").outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));

        state.commit_transition(|st| {
            st.applied.durability_unknown = false;
        });

        let start2 = Arc::new(Barrier::new(2));
        let release2 = Arc::new(Barrier::new(2));
        port.arm_barriers(Arc::clone(&start2), Arc::clone(&release2));

        let exec_hold2 = Arc::clone(&exec);
        let hold_t2 = std::thread::spawn(move || {
            exec_hold2.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::SetActiveProfile {
                    profile_id: "perf2".to_string(),
                }),
                Some(5_000),
                None,
                None,
            ))
        });
        start2.wait();

        let exec_w4 = Arc::clone(&exec);
        let w4 = std::thread::spawn(move || {
            exec_w4.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::SetActiveProfile {
                    profile_id: "quiet2".to_string(),
                }),
                Some(5_000),
                None,
                None,
            ))
        });
        let exec_w5 = Arc::clone(&exec);
        let w5 = std::thread::spawn(move || {
            exec_w5.execute(make_envelope(
                user_auth(2000, "u2"),
                ActionPayload::Core(CoreCommand::SetTempProfile {
                    profile_id: "temp3".to_string(),
                }),
                Some(5_000),
                None,
                Some(make_session(":1.2", "u2", 1)),
            ))
        });
        let exec_w6 = Arc::clone(&exec);
        let w6 = std::thread::spawn(move || {
            exec_w6.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::ClearTempProfile),
                Some(5_000),
                None,
                None,
            ))
        });
        let wait_start = std::time::Instant::now();
        while exec.active_non_cas_count() < 4 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for w4..w6 to pass dispatch admission"
            );
            std::thread::yield_now();
        }

        state.commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Suspended;
        });
        release2.wait();

        let _ = hold_t2.join().expect("hold_t2");
        assert!(matches!(
            w4.join().expect("w4").outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));
        assert!(matches!(
            w5.join().expect("w5").outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));
        assert!(matches!(
            w6.join().expect("w6").outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));

        state.commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Running;
        });
    }

    // 3h. Idempotency in-flight waiter deadline expiry when mock clock advances past deadline
    //     (executor.rs 606, 626-629).
    {
        let start = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        port.arm_barriers(Arc::clone(&start), Arc::clone(&release));

        let exec_a = Arc::clone(&exec);
        let t_a = std::thread::spawn(move || {
            exec_a.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::SetActiveProfile {
                    profile_id: "idem-p".to_string(),
                }),
                Some(5_000),
                Some("shared-idem-key"),
                None,
            ))
        });
        start.wait();

        let exec_b = Arc::clone(&exec);
        let t_b = std::thread::spawn(move || {
            exec_b.execute(make_envelope(
                core_auth("core"),
                ActionPayload::Core(CoreCommand::SetActiveProfile {
                    profile_id: "idem-p".to_string(),
                }),
                Some(20),
                Some("shared-idem-key"),
                None,
            ))
        });
        let wait_b = std::time::Instant::now();
        while exec.idempotency_waiter_count() < 1 {
            assert!(
                wait_b.elapsed() < Duration::from_secs(5),
                "timed out waiting for t_b to enter idempotency wait"
            );
            std::thread::yield_now();
        }
        clock.advance_awake(Duration::from_secs(10));
        let out_b = t_b.join().expect("t_b");
        assert!(matches!(
            out_b.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::DeadlineExceeded
        ));

        release.wait();
        let _ = t_a.join().expect("t_a");
    }

    arbiter.shutdown_workers();
}

// ============================================================================
// 4. Journal, Journal IO, Journal Guard, ProfileTxEngine, and TxSuperseded
// ============================================================================

struct ScriptedTxStep {
    resource: ResourceKey,
    domain: HardwareDomain,
    apply_res: Mutex<Option<Result<StepApplyOutcome, StepError>>>,
    comp_outcome: CasOutcome,
    on_apply: Option<Box<dyn Fn() + Send + Sync>>,
    on_reconcile: Option<Box<dyn Fn() + Send + Sync>>,
}

impl TxStep for ScriptedTxStep {
    fn resource_key(&self) -> ResourceKey {
        self.resource.clone()
    }
    fn domain(&self) -> HardwareDomain {
        self.domain
    }
    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        Ok(ResourceValue::U64(0))
    }
    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        if let Some(ref f) = self.on_apply {
            f();
        }
        self.apply_res
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            }))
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
        self.comp_outcome.clone()
    }
    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        if let Some(ref f) = self.on_reconcile {
            f();
        }
        Ok(())
    }
}

#[test]
fn journal_io_guard_and_tx_edge_cases() {
    let tmp = TempDir::new().expect("tempdir");

    // 4a. ensure_parent_dir_durable & TxJournal append when parent is a regular file
    //     (journal_guard.rs 39-42, journal_io.rs 135-138).
    let file_as_parent = tmp.path().join("not_a_dir");
    fs::write(&file_as_parent, b"hello").expect("write file");
    let bad_child = file_as_parent.join("tx.jsonl");
    let err_guard = ensure_parent_dir_durable(&bad_child).expect_err("parent is file");
    assert!(matches!(
        err_guard.kind(),
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::InvalidInput
    ));

    let bad_journal = TxJournal::new(&bad_child);
    let sample_entry = JournalEntry {
        op_id: ContractOpId(1),
        resource: ResourceKey::new("ec.fan"),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::U64(0),
        target_value: ResourceValue::U64(50),
        state: WriteState::NotStarted,
    };
    assert!(bad_journal.append_durable(1, &sample_entry).is_err());

    // 4b. JournalTransactionGuard::mark_dispatched after finish_all_with_state -> InvalidInput
    //     (journal_guard.rs 112-115). Note: finish_all_with_state consumes self, so we test
    //     mark_dispatched idempotency and finish path here.
    {
        let jpath = tmp.path().join("guard_test.jsonl");
        let journal = TxJournal::new(&jpath);
        let mut guard =
            JournalTransactionGuard::begin(&journal, 1, vec![sample_entry.clone()]).expect("begin");
        guard.mark_dispatched().expect("first mark_dispatched");
        guard.mark_dispatched().expect("idempotent mark_dispatched");
        assert!(guard.is_dispatched());
        guard
            .finish_all_with_state(WriteState::ConfirmedApplied)
            .expect("finish");
    }

    // 4c. Large entry > 64KB triggers entry_buf & batch_buf shrink_to(64 * 1024) (journal.rs 146, 149).
    {
        let jpath = tmp.path().join("large_entry.jsonl");
        let journal = TxJournal::new(&jpath);
        let big_str = "x".repeat(70 * 1024);
        let entry = JournalEntry {
            op_id: ContractOpId(1),
            resource: ResourceKey::new("profile.blob"),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::Text("a".to_string()),
            target_value: ResourceValue::Text(big_str),
            state: WriteState::NotStarted,
        };
        journal.append_durable(1, &entry).expect("append >64KB");
        let loaded = journal.replay_and_recover().expect("replay");
        assert_eq!(loaded.valid_entries.len(), 1);
    }

    // 4d. Torn non-UTF8 tail at EOF with valid UTF-8 prefix (journal.rs 276).
    {
        let jpath = tmp.path().join("torn_non_utf8.jsonl");
        fs::write(
            &jpath,
            b"{\"schema_version\":1,\"tx_id\":1,\"bad\":\xff\xfe",
        )
        .expect("write");
        let journal = TxJournal::new(&jpath);
        let loaded = journal
            .replay_and_recover()
            .expect("replay with torn non-utf8 tail");
        assert!(loaded.truncated_torn_tail);
        assert!(loaded.valid_entries.is_empty());
    }

    // 4e. ProfileTxEngine: software-only TX with PersistOutcome::NotApplied -> RolledBack
    //     (tx.rs 528-537).
    {
        let jpath = tmp.path().join("sw_not_applied.jsonl");
        let journal = Arc::new(TxJournal::new(&jpath));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let engine = ProfileTxEngine::new(Arc::clone(&state), Arc::clone(&journal));
        let req = TxRequest {
            target_profile_id: "p1".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: true,
            steps: Vec::new(),
        };
        let rep = engine.execute(req, || PersistOutcome::NotApplied {
            reason: "config validation rejected".to_string(),
        });
        assert_eq!(rep.outcome, TxOutcome::RolledBack);
        assert!(rep.detail.contains("software-only persist not applied"));
    }

    // 4f. ProfileTxEngine: multi-step compensation failure with an earlier ConfirmedApplied step
    //     (tx.rs 618).
    {
        let jpath = tmp.path().join("multi_comp_fail.jsonl");
        let journal = Arc::new(TxJournal::new(&jpath));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let engine = ProfileTxEngine::new(Arc::clone(&state), Arc::clone(&journal));
        let step0 = Box::new(ScriptedTxStep {
            resource: ResourceKey::new("ec.s0"),
            domain: HardwareDomain::Ec,
            apply_res: Mutex::new(Some(Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            }))),
            comp_outcome: CasOutcome::Swapped,
            on_apply: None,
            on_reconcile: None,
        });
        let step1 = Box::new(ScriptedTxStep {
            resource: ResourceKey::new("cpu.s1"),
            domain: HardwareDomain::SysfsCpu,
            apply_res: Mutex::new(Some(Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            }))),
            comp_outcome: CasOutcome::Failed("cpu restore failed".to_string()),
            on_apply: None,
            on_reconcile: None,
        });
        let step2 = Box::new(ScriptedTxStep {
            resource: ResourceKey::new("sysfs.s2"),
            domain: HardwareDomain::SysfsDevice,
            apply_res: Mutex::new(Some(Err(StepError::ApplyError("s2 failed".to_string())))),
            comp_outcome: CasOutcome::Swapped,
            on_apply: None,
            on_reconcile: None,
        });
        let req = TxRequest {
            target_profile_id: "p2".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![step0, step1, step2],
        };
        let rep = engine.execute(req, || PersistOutcome::Durable);
        assert!(matches!(
            rep.outcome,
            TxOutcome::PartiallyApplied | TxOutcome::Unknown
        ));
    }

    // 4g. ProfileTxEngine: phase 4 barrier journal write failure (tx.rs 703-704) + superseded with
    //     Converged transition status (tx_superseded.rs 42, 150-151, 155, 294, 309).
    {
        let jdir = tmp.path().join("jfail_dir");
        fs::create_dir_all(&jdir).expect("mkdir");
        let jpath = jdir.join("tx.jsonl");
        let journal = Arc::new(TxJournal::new(&jpath));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        state.commit_transition(|st| {
            *st.transition_status = TransitionStatus::Converged;
        });
        let engine = Arc::new(ProfileTxEngine::new(
            Arc::clone(&state),
            Arc::clone(&journal),
        ));

        // Replace journal file with a directory mid-execution so phase 4 barrier append fails.
        let jpath_clone = jpath.clone();
        let eng_clone = Arc::clone(&engine);
        let step0 = Box::new(ScriptedTxStep {
            resource: ResourceKey::new("ec.s0"),
            domain: HardwareDomain::Ec,
            apply_res: Mutex::new(Some(Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            }))),
            comp_outcome: CasOutcome::Swapped,
            on_apply: Some(Box::new(move || {
                eng_clone.advance_profile_gen(5);
            })),
            on_reconcile: Some(Box::new(move || {
                let _ = fs::remove_file(&jpath_clone);
                let _ = fs::create_dir(&jpath_clone);
            })),
        });
        let req = TxRequest {
            target_profile_id: "p3".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![step0],
        };
        let rep = engine.execute(req, || PersistOutcome::Durable);
        assert!(rep.superseded);
        assert!(rep.durability_unknown);
        assert!(matches!(
            rep.outcome,
            TxOutcome::PartiallyApplied | TxOutcome::Unknown
        ));
    }
}

// ============================================================================
// 5. Controllers, LeaseManager, StateStore, EventBus, and TelemetryStore
// ============================================================================

#[test]
fn controllers_lease_state_event_bus_and_telemetry_coverage() {
    // 5a. EventBus::default() + try_emit_edge after dropping receiver -> EdgeEmitError::Closed
    //     (event_bus.rs 49-51, 87).
    {
        let bus = EventBus::default();
        let rx = bus.take_edge_receiver().expect("take_edge_receiver");
        drop(rx);
        let err = bus
            .try_emit_edge(SystemEvent::ModeReapplyPendingChanged { pending: true })
            .expect_err("closed edge channel");
        assert_eq!(err, EdgeEmitError::Closed);
    }

    // 5b. StateStore: TransitionStatus::PartialDegraded.as_str() & custom domain health
    //     (state.rs 166, 356-359).
    {
        assert_eq!(
            TransitionStatus::PartialDegraded.as_str(),
            "partial_degraded"
        );
        let state = StateStore::new(StateSnapshot::default());
        state.commit_transition(|st| {
            st.observed
                .set_domain_health_preserving_poison("custom_aux_bus", HardwareHealth::Degraded);
        });
        assert_eq!(
            state
                .load()
                .observed
                .domain_health
                .get("custom_aux_bus")
                .copied(),
            Some(HardwareHealth::Degraded)
        );
    }

    // 5c. TelemetryStore: evaluate_sensor_watchdog when already SensorInvalid (telemetry.rs 581-582).
    {
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let tel = TelemetryStore::new(Arc::clone(&state));
        tel.arm_watchdog(1_000);
        let first = tel.evaluate_sensor_watchdog(1_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 1);
        assert_eq!(first, ThermalSafetyState::SensorInvalid);
        // Second call while already SensorInvalid takes the Err(()) no-op branch.
        let second = tel.evaluate_sensor_watchdog(1_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 500_000);
        assert_eq!(second, ThermalSafetyState::SensorInvalid);
        let _ = tel.publish_sample(TelemetrySampleInput {
            sample_started_at_ns: 1_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 1_000_000,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(45.0),
            fan_rpms: vec![2000],
            cpu_power_draw_w: None,
            gpu_power_draw_w: None,
            pl1_w: None,
        });
    }

    // 5d. LeaseManager::restore_removed_snapshots_at edge cases (lease.rs 607, 616, 618, 620)
    //     and revoke_matching (lease_ops.rs 396).
    {
        let mgr = LeaseManager::new(LeaseQuotas::default());
        let sess1 = make_session(":1.1", "u1", 1);
        let auth1 = user_auth(1000, "u1");

        // Acquire a TempProfile lease, release with snapshot, then test restore branches.
        let h1 = mgr
            .acquire(
                LeaseRequest {
                    principal: auth1.principal.clone(),
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::SessionBound,
                    priority: LeasePriority::User,
                    ttl_ms: Some(60_000),
                    session: Some(sess1.clone()),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: json!({ "profile_id": "gaming" }),
                },
                1_000,
            )
            .expect("acquire h1");
        let snap1 = mgr
            .release_authorized_with_snapshot(h1.lease_id, &auth1, 2_000)
            .expect("release h1");

        // Restore once -> succeeds.
        mgr.restore_removed_snapshots_at(vec![snap1], Some(3_000));
        assert_eq!(mgr.active_count(3_500), 1);

        // Revoke session, then release & test revoked_gen skip and singleton conflict.
        let auth2 = user_auth(2000, "u2");
        let sess2 = make_session(":1.2", "u2", 1);
        let h2 = mgr
            .acquire(
                LeaseRequest {
                    principal: auth2.principal.clone(),
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::SessionBound,
                    priority: LeasePriority::User,
                    ttl_ms: Some(60_000),
                    session: Some(sess2.clone()),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: json!({ "profile_id": "quiet" }),
                },
                5_000,
            )
            .expect("acquire h2");
        let snap2 = mgr
            .release_authorized_with_snapshot(h2.lease_id, &auth2, 6_000)
            .expect("release h2");

        // Acquire another TempProfile for the SAME principal (u2) -> restore skips snap2 (lease.rs 620).
        let _h3 = mgr
            .acquire(
                LeaseRequest {
                    principal: auth2.principal.clone(),
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    ttl_ms: Some(60_000),
                    session: None,
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: json!({ "profile_id": "perf" }),
                },
                7_000,
            )
            .expect("acquire h3");
        mgr.restore_removed_snapshots_at(vec![snap2], Some(8_000));

        // Revoked session generation skip (lease.rs 616, 618).
        let auth3 = user_auth(3000, "u3");
        let sess3 = make_session(":1.3", "u3", 1);
        let h4 = mgr
            .acquire(
                LeaseRequest {
                    principal: auth3.principal.clone(),
                    resource: LeaseResource::PowerInhibit,
                    scope: LeaseScope::SessionBound,
                    priority: LeasePriority::User,
                    ttl_ms: Some(60_000),
                    session: Some(sess3.clone()),
                    revoke_on_power_state_change: false,
                    is_active_console: true,
                    payload: json!({}),
                },
                8_100,
            )
            .expect("acquire h4");
        let snap4 = mgr
            .release_authorized_with_snapshot(h4.lease_id, &auth3, 8_200)
            .expect("release h4");
        let _ = mgr.revoke_session(&sess3);
        mgr.restore_removed_snapshots_at(vec![snap4], Some(8_300));

        // revoke_matching removes matching leases and returns the count (lease_ops.rs 396).
        let revoked = mgr.revoke_matching(&core_auth("core"), 9_000, |h| {
            h.resource == LeaseResource::TempProfile
        });
        assert!(revoked >= 1);
    }

    // 5e. Controllers & controllers_helpers: Converged -> PartialDegraded, EC Poisoned ownership sync,
    //     CoolingController P0 cancel.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let state = Arc::new(StateStore::new(StateSnapshot::default()));
        let _ep = arbiter.claim_ownership().expect("claim");
        let (own, ep) = arbiter.ownership_and_epoch();
        state.commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Running;
            st.observed.ownership = own;
            st.observed.arbiter_epoch = ep;
            *st.transition_status = TransitionStatus::Converged;
        });

        // DisplayDeviceController brightness error while Converged -> PartialDegraded (controllers_helpers 29-30).
        let display = DisplayDeviceController::new(Arc::clone(&arbiter), Arc::clone(&state));
        let err = display
            .set_brightness(50, 1_000, |_pct| Err("backlight sysfs error".to_string()))
            .expect_err("expected brightness err");
        assert!(err.contains("backlight sysfs error"));
        assert_eq!(
            state.load().transition_status,
            TransitionStatus::PartialDegraded
        );

        // CoolingController::set_water_cooler_pump_voltage cancelled by P0 fence (controllers.rs 524-527).
        let cooling = CoolingController::new(Arc::clone(&arbiter), Arc::clone(&state));
        let start = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let s2 = Arc::clone(&start);
        let r2 = Arc::clone(&release);
        let a_blk = Arc::clone(&arbiter);
        let blk_t = std::thread::spawn(move || {
            let _ = a_blk.execute_sync(
                HardwareDomain::BleCooler,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    s2.wait();
                    r2.wait();
                },
            );
        });
        start.wait();

        let cool_ref = Arc::new(cooling);
        let c2 = Arc::clone(&cool_ref);
        let pump_t =
            std::thread::spawn(move || c2.set_water_cooler_pump_voltage(2, 2_000, |_v| Ok(())));
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::BleCooler, ArbiterPriority::P2Interactive) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for BleCooler P2 enqueue"
            );
            std::thread::yield_now();
        }
        let _ = arbiter.engage_p0_fence(OwnershipState::Revoking(0));
        release.wait();
        let _ = blk_t.join();
        let pump_res = pump_t.join().expect("pump_t");
        assert!(pump_res.is_err());

        // Reclaim ownership and poison EC, then call LightingController::apply_lightbar to hit
        // EC Poisoned ownership/epoch update (controllers_helpers 61-63).
        let _ = arbiter.release_ownership(OwnershipState::Free);
        let mut reclaimed = false;
        for _ in 0..2000 {
            if arbiter.claim_ownership().is_ok() {
                reclaimed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            reclaimed,
            "reclaim must succeed once ble_cooler worker finishes"
        );
        let lighting = LightingController::new(Arc::clone(&arbiter), Arc::clone(&state));
        arbiter.mark_domain_poisoned(HardwareDomain::Ec);

        let light_err = lighting
            .apply_lightbar(3_000, || Ok(()), || Ok(()))
            .expect_err("poisoned EC rejects lightbar");
        assert!(light_err.contains("poisoned"));
        let snap = state.load();
        assert_eq!(
            snap.observed.domain_health.get("ec").copied(),
            Some(HardwareHealth::Poisoned)
        );

        arbiter.shutdown_workers();
    }
}

// ============================================================================
// 6. ReadOnlyPreview & SetModeButtonAction smoke
// ============================================================================

#[test]
fn executor_read_only_and_mode_button_action() {
    let clock = Arc::new(MockDeterministicClock::new(
        [2u8; 16],
        10_000_000_000,
        10_000_000_000,
        1_700_000_000_000_000_000,
    ));
    let (state, arbiter, exec) = make_running_executor(
        Arc::clone(&clock),
        Some(Arc::new(ScriptedPort::new(Arc::new(StateStore::new(
            StateSnapshot::default(),
        )))) as Arc<dyn ActionHardwarePort>),
        None,
    );

    exec.set_read_only_preview(true);
    let out = exec.execute(make_envelope(
        core_auth("core"),
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        Some(1_000),
        None,
        None,
    ));
    assert!(matches!(
        out.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ReadOnlyPreview
    ));

    exec.set_read_only_preview(false);
    let out2 = exec.execute(make_envelope(
        core_auth("core"),
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        Some(1_000),
        None,
        None,
    ));
    assert!(matches!(out2.outcome, ActionOutcome::Applied { .. }));
    let _ = state.load();

    arbiter.shutdown_workers();
}
