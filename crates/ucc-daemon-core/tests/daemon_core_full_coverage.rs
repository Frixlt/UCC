// SPDX-License-Identifier: GPL-3.0-or-later
//! Comprehensive deterministic integration tests for `ucc-daemon-core` covering:
//! - `lifecycle.rs`
//! - `controllers.rs`
//! - `ports.rs`
//! - `tx.rs` and `tx_superseded.rs`
//! - `journal.rs`
//! - `lease.rs` and `lease_ops.rs`
//! - `executor_dispatch.rs` and `idempotency.rs`

mod common;
use common::BoundedBarrier as Barrier;
use std::fs;
use std::io::Write;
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
    ResourceValue, SessionIdentity, TrustZone, TxOutcome, WriteState, CONTRACT_VERSION,
};
use ucc_core::clock::{
    AwakeDeadline, AwakeInstant, BootTimestamp, DeterministicClock, MockDeterministicClock,
    OpDeadline,
};
use ucc_core::execution::{
    AuthToken, CancelOutcome, CommandPort, DispatchReject, EffectCommand, OffloadLane, OpId,
};
use ucc_daemon_core::lifecycle::{ResumePreconditions, ResumeSafetyCheck};
use ucc_daemon_core::ports::{lane_to_domain, lane_to_priority, ArbiterCommandPort};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterError, ArbiterLimits, ArbiterPriority,
    CapabilityRegistry, CoolingController, CpuDomainController, DisplayDeviceController, EventBus,
    HardwareArbiter, HardwareDomain, HardwareHealth, LeaseError, LeaseManager, LeaseQuotas,
    LifecycleCoordinator, LifecycleError, LightingController, P0SafetyHardwarePort, PersistOutcome,
    PowerThermalController, ProfileTxEngine, StateSnapshot, StateStore, StepApplyOutcome,
    StepError, ThermalSafetyState, TransitionStatus, TxJournal, TxRequest, TxStep,
    UnboundHardwarePort, MAX_IDEMPOTENCY_PER_PRINCIPAL, MAX_JOURNAL_BYTES,
};

// ============================================================================
// Shared helpers
// ============================================================================

fn boot_ts(id_byte: u8, ns: u64) -> BootTimestamp {
    BootTimestamp::new([id_byte; 16], ns)
}

fn core_auth(name: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::internal(name),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn user_auth(uid: u32, key: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal {
            quota_key: key.to_string(),
            uid: Some(uid),
            pid: Some(1234),
            transport_id: Some(format!("dbus:{uid}")),
        },
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn make_session(conn: &str, principal: &str, gen: u64) -> SessionIdentity {
    SessionIdentity {
        connection_id: conn.to_string(),
        principal: principal.to_string(),
        generation: gen,
    }
}

fn poison_domain(arbiter: &Arc<HardwareArbiter>, domain: HardwareDomain) {
    // Warm up the worker thread so the subsequent short timeout fires post-start reliably.
    arbiter
        .execute_sync(
            domain,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            |_| {},
        )
        .expect("warmup");
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release_guard = common::CondvarReleaseGuard(Arc::clone(&release));
    let r2 = Arc::clone(&release);
    let res = arbiter.execute_sync(
        domain,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(250),
        move |_| {
            let (lock, cv) = &*r2;
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next, _) = cv
                    .wait_timeout(released, rem)
                    .unwrap_or_else(|e| e.into_inner());
                released = next;
            }
        },
    );
    assert!(matches!(res, Err(ArbiterError::TimedOut { .. })));
    release_guard.release();
    assert_eq!(arbiter.domain_health(domain), HardwareHealth::Poisoned);
}

// ============================================================================
// 1. lifecycle.rs coverage
// ============================================================================

struct ConfigurableP0Port {
    pwup_err: Option<String>,
    pwup_panic: bool,
    mode_err: Option<String>,
    mode_panic: bool,
    fans_err: Option<String>,
    fans_panic: bool,
    pwup_calls: AtomicUsize,
    gate: Option<(std::sync::mpsc::Sender<()>, Arc<Barrier>)>,
}

impl Default for ConfigurableP0Port {
    fn default() -> Self {
        Self {
            pwup_err: None,
            pwup_panic: false,
            mode_err: None,
            mode_panic: false,
            fans_err: None,
            fans_panic: false,
            pwup_calls: AtomicUsize::new(0),
            gate: None,
        }
    }
}

impl P0SafetyHardwarePort for ConfigurableP0Port {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        self.pwup_calls.fetch_add(1, Ordering::AcqRel);
        if let Some((ref entered_tx, ref release)) = self.gate {
            let _ = entered_tx.send(());
            release.wait();
        }
        if self.pwup_panic {
            panic!("pwup panic");
        }
        if let Some(ref e) = self.pwup_err {
            return Err(e.clone());
        }
        Ok(())
    }

    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        if self.mode_panic {
            panic!("mode panic");
        }
        if let Some(ref e) = self.mode_err {
            return Err(e.clone());
        }
        Ok(())
    }

    fn set_fans_auto(&self) -> Result<(), String> {
        if self.fans_panic {
            panic!("fans panic");
        }
        if let Some(ref e) = self.fans_err {
            return Err(e.clone());
        }
        Ok(())
    }
}

#[test]
fn lifecycle_resume_preconditions_and_safety_check_gates() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let coord = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(100),
    );

    assert_eq!(coord.phase(), LifecycleState::Starting);
    assert!(!coord.sleep_inhibitor_held());
    assert!(!coord.startup_degraded());

    // mark_running_from_resume rejected outside Resuming
    assert!(matches!(
        coord.mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(100),
                boot_now: boot_ts(1, 100),
            },
        ),
        Err(LifecycleError::InvalidTransition {
            from: LifecycleState::Starting,
            to: LifecycleState::Running,
        })
    ));

    let epoch1 = coord.mark_running(true).expect("Starting -> Running");
    assert!(epoch1 >= 1);
    assert!(coord.sleep_inhibitor_held());
    assert!(coord.startup_degraded());

    // Record suspend clock and suspend
    coord.record_suspend_clock(AwakeInstant::from_nanos(1_000), boot_ts(7, 2_000));
    let hw = Arc::new(ConfigurableP0Port::default());
    let rep = coord
        .suspend(Arc::clone(&hw))
        .expect("Running -> Suspended");
    assert!(rep.all_ok());
    assert_eq!(coord.phase(), LifecycleState::Suspended);
    assert!(!coord.sleep_inhibitor_held());

    // Suspending again from Suspended is InvalidTransition
    assert!(matches!(
        coord.suspend(Arc::clone(&hw)),
        Err(LifecycleError::InvalidTransition {
            from: LifecycleState::Suspended,
            to: LifecycleState::Suspending,
        })
    ));

    coord.begin_resume().expect("Suspended -> Resuming");

    // 1. mark_running rejects Resuming directly (R4-P3-1); SafetyPending blocks mark_running_from_resume
    coord.set_resume_safety_check(ResumeSafetyCheck::SafetyPending);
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
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(1_500),
                boot_now: boot_ts(7, 2_500),
            }
        ),
        Err(LifecycleError::ResumePreconditionFailed { .. })
    ));

    // 2. verify_resume_preconditions: all-zero boot_id
    assert!(matches!(
        coord.verify_resume_preconditions(ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            awake_now: AwakeInstant::from_nanos(1_500),
            boot_now: BootTimestamp::new([0u8; 16], 3_000),
        }),
        Err(LifecycleError::ResumePreconditionFailed { reason }) if reason.contains("all-zero")
    ));

    // 3. verify_resume_preconditions: AwakeInstant regressed
    assert!(matches!(
        coord.verify_resume_preconditions(ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            awake_now: AwakeInstant::from_nanos(999),
            boot_now: boot_ts(7, 2_500),
        }),
        Err(LifecycleError::ResumePreconditionFailed { reason }) if reason.contains("AwakeInstant")
    ));

    // 4. ThermalSafetyState::SensorInvalid blocks both verify_resume_preconditions and mark_running
    coord.set_resume_safety_check(ResumeSafetyCheck::AutoVerified);
    store.commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::SensorInvalid;
    });
    assert!(matches!(
        coord.verify_resume_preconditions(ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            awake_now: AwakeInstant::from_nanos(1_500),
            boot_now: boot_ts(7, 2_500),
        }),
        Err(LifecycleError::ResumePreconditionFailed { reason }) if reason.contains("thermal_safety")
    ));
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
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(1_500),
                boot_now: boot_ts(7, 2_500),
            }
        ),
        Err(LifecycleError::ResumePreconditionFailed { reason }) if reason.contains("thermal_safety")
    ));

    // Restore Normal thermal safety and verify valid preconditions
    store.commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Normal;
    });
    let valid_pre = ResumePreconditions {
        safety_check: ResumeSafetyCheck::NotApplicable,
        boot_leases_expired: true,
        awake_now: AwakeInstant::from_nanos(1_500),
        boot_now: boot_ts(7, 2_500),
    };
    coord
        .verify_resume_preconditions(valid_pre)
        .expect("valid resume preconditions");
    let epoch2 = coord
        .mark_running_from_resume(false, valid_pre)
        .expect("Resuming -> Running");
    assert!(epoch2 > epoch1);
    assert!(coord.sleep_inhibitor_held());

    let stop_rep = coord.shutdown(hw);
    assert!(stop_rep.all_ok());
    assert!(!coord.sleep_inhibitor_held());
}

#[test]
fn lifecycle_reconciliation_gates_and_ec_poisoned_resume() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let coord = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(100),
    );

    // Blocked when not Running
    assert!(matches!(
        coord.mark_reconciled(),
        Err(LifecycleError::ReconciliationBlocked { reason }) if reason.contains("must be Running")
    ));

    coord.mark_running(true).expect("Running");

    // Blocked when durability_unknown
    store.commit_transition(|st| st.applied.durability_unknown = true);
    assert!(matches!(
        coord.mark_reconciled(),
        Err(LifecycleError::ReconciliationBlocked { reason }) if reason.contains("durability_unknown")
    ));
    store.commit_transition(|st| st.applied.durability_unknown = false);

    // Blocked when mode_reapply_pending
    store.commit_transition(|st| st.applied.mode_reapply_pending = true);
    assert!(matches!(
        coord.mark_reconciled(),
        Err(LifecycleError::ReconciliationBlocked { reason }) if reason.contains("mode_reapply_pending")
    ));
    store.commit_transition(|st| st.applied.mode_reapply_pending = false);

    // Blocked when thermal_safety is Emergency
    store.commit_transition(|st| st.observed.thermal_safety = ThermalSafetyState::Emergency);
    assert!(matches!(
        coord.mark_reconciled(),
        Err(LifecycleError::ReconciliationBlocked { reason }) if reason.contains("thermal_safety")
    ));
    store.commit_transition(|st| st.observed.thermal_safety = ThermalSafetyState::Normal);

    // Blocked when observed domain_health is Degraded
    store.commit_transition(|st| {
        st.observed
            .domain_health
            .insert("nvml".into(), HardwareHealth::Degraded);
    });
    assert!(matches!(
        coord.mark_reconciled(),
        Err(LifecycleError::ReconciliationBlocked { reason }) if reason.contains("observed domain")
    ));
    store.commit_transition(|st| {
        st.observed
            .domain_health
            .insert("nvml".into(), HardwareHealth::Healthy);
    });

    // Now all gates are clean -> mark_reconciled succeeds
    coord.mark_reconciled().expect("mark_reconciled succeeds");
    assert!(!coord.startup_degraded());
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    // Blocked when arbiter domain health is Poisoned
    arbiter.mark_domain_poisoned(HardwareDomain::SysfsCpu);
    assert!(matches!(
        coord.mark_reconciled(),
        Err(LifecycleError::ReconciliationBlocked { reason }) if reason.contains("sysfs_cpu")
    ));

    // Suspend, resume, verify non-EC poison blocks claim_ownership (aligned with release_ownership).
    let hw = Arc::new(ConfigurableP0Port::default());
    coord.suspend(Arc::clone(&hw)).expect("suspend");
    coord.begin_resume().expect("begin_resume");
    assert!(matches!(
        arbiter.claim_ownership(),
        Err(ArbiterError::DomainPoisoned {
            domain: "sysfs_cpu"
        })
    ));

    // Fresh arbiter: poison EC and verify mark_running_from_resume returns EcPoisoned.
    let arbiter_ec = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store_ec = Arc::new(StateStore::new(StateSnapshot::default()));
    let coord_ec = LifecycleCoordinator::new(
        Arc::clone(&arbiter_ec),
        Arc::clone(&store_ec),
        Duration::from_millis(100),
    );
    coord_ec.mark_running(true).expect("Running");
    coord_ec.suspend(Arc::clone(&hw)).expect("suspend");
    coord_ec.begin_resume().expect("begin_resume");
    arbiter_ec.claim_ownership().expect("claim ownership");
    poison_domain(&arbiter_ec, HardwareDomain::Ec);
    assert!(matches!(
        coord_ec.mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(5_000),
                boot_now: boot_ts(2, 5_000),
            },
        ),
        Err(LifecycleError::EcPoisoned)
    ));
}

#[test]
fn lifecycle_p0_triad_errors_panics_worker_stopped_and_concurrent_shutdown() {
    // Case A: set_pwup Err, set_mode_enable Err, set_fans_auto panic
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_millis(100),
        );
        coord.mark_running(false).expect("Running");
        let port = Arc::new(ConfigurableP0Port {
            pwup_err: Some("ec busy".into()),
            mode_err: Some("mode io".into()),
            fans_panic: true,
            ..Default::default()
        });
        let rep = coord.suspend(port).expect("suspend returns report");
        assert!(!rep.pwup_ok && !rep.mode_enable_ok && !rep.fans_auto_ok);
        assert_eq!(rep.errors.len(), 3);
        assert!(rep.errors[0].contains("set_pwup: ec busy"));
        assert!(rep.errors[1].contains("set_mode_enable: mode io"));
        assert!(rep.errors[2].contains("set_fans_auto: panicked"));
        assert_eq!(
            arbiter.domain_health(HardwareDomain::Ec),
            HardwareHealth::Degraded
        );
    }

    // Case B: set_mode_enable panic + worker stopped during suspend (Err(other) branch)
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_millis(100),
        );
        coord.mark_running(false).expect("Running");
        let port = Arc::new(ConfigurableP0Port {
            mode_panic: true,
            ..Default::default()
        });
        let rep = coord.suspend(port).expect("suspend");
        assert!(rep.pwup_ok && !rep.mode_enable_ok && rep.fans_auto_ok);
        assert!(rep
            .errors
            .iter()
            .any(|e| e.contains("set_mode_enable: panicked")));

        // Resume and stop workers before suspend to hit Err(WorkerStopped) in execute_p0_triad
        coord.begin_resume().expect("begin_resume");
        coord
            .mark_running_from_resume(
                false,
                ResumePreconditions {
                    safety_check: ResumeSafetyCheck::AutoVerified,
                    boot_leases_expired: true,
                    awake_now: AwakeInstant::from_nanos(1_500),
                    boot_now: boot_ts(7, 2_500),
                },
            )
            .expect("Running");
        arbiter.shutdown_workers();
        let rep2 = coord
            .suspend(Arc::new(ConfigurableP0Port::default()))
            .expect("suspend with stopped workers");
        assert!(!rep2.all_ok());
        assert!(!rep2.errors.is_empty());
    }

    // Case C: sync_report_poison when EC becomes Poisoned during P0 triad (lines 676-681)
    {
        struct PoisonOnFansPort(Arc<HardwareArbiter>);
        impl P0SafetyHardwarePort for PoisonOnFansPort {
            fn set_pwup(&self, _: bool, _: u8) -> Result<(), String> {
                Ok(())
            }
            fn set_mode_enable(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
            fn set_fans_auto(&self) -> Result<(), String> {
                self.0.mark_domain_poisoned(HardwareDomain::Ec);
                Ok(())
            }
        }
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_millis(100),
        );
        coord.mark_running(false).expect("Running");
        let rep = coord.shutdown(Arc::new(PoisonOnFansPort(Arc::clone(&arbiter))));
        assert!(rep.ec_poisoned);
        assert!(rep
            .errors
            .iter()
            .any(|e| e.contains("EC domain poisoned during P0 handoff")));
    }

    // Case D: concurrent shutdown waiters + idempotent shutdown after Stopped
    {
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

        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = Arc::new(LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_millis(250),
        ));
        coord.mark_running(false).expect("Running");
        // Warm up the Ec worker before entering the 250 ms P0 window so cold-worker
        // scheduling cannot time out set_pwup in TASK_PENDING under 2 vCPU / CI load.
        arbiter
            .execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                |_| Ok::<_, ()>(()),
            )
            .expect("warmup Ec")
            .expect("warmup ok");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let release = Arc::new(Barrier::new(2));
        let (start_t2_tx, start_t2_rx) = std::sync::mpsc::channel::<()>();
        let port = Arc::new(ConfigurableP0Port {
            gate: Some((entered_tx, Arc::clone(&release))),
            ..Default::default()
        });

        // Pre-spawn t2 before entering the 250 ms P0 window so OS thread creation
        // latency cannot trigger a spurious P0 timeout under 2 vCPU contention.
        let c2 = Arc::clone(&coord);
        let p2 = Arc::clone(&port);
        let t2 = std::thread::spawn(move || {
            if start_t2_rx.recv().is_err() {
                return None;
            }
            Some(c2.shutdown(p2))
        });

        let c1 = Arc::clone(&coord);
        let p1 = Arc::clone(&port);
        let t1 = std::thread::spawn(move || c1.shutdown(p1));

        // Wait (bounded) until t1 is inside set_pwup (phase == ShuttingDown)
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("t1 entered set_pwup");
        let release_guard = BarrierGuard(Some(Arc::clone(&release)));
        assert_eq!(coord.phase(), LifecycleState::ShuttingDown);

        start_t2_tx.send(()).expect("signal t2");

        // Wait deterministically until t2 enters the ShuttingDown wait loop, then release t1
        let wait_t2 = std::time::Instant::now();
        while coord.shutdown_waiter_count() < 1 {
            assert!(
                wait_t2.elapsed() < Duration::from_secs(5),
                "timed out waiting for t2 to enter ShuttingDown wait loop"
            );
            std::thread::yield_now();
        }
        release_guard.release();

        let rep1 = t1.join().expect("t1");
        let rep2 = t2.join().expect("t2").expect("t2 ran");
        let rep3 = coord.shutdown(Arc::clone(&port));
        assert!(rep1.all_ok());
        assert_eq!(rep1, rep2);
        assert_eq!(rep1, rep3);
        assert_eq!(port.pwup_calls.load(Ordering::Acquire), 1);
    }

    // Case E: mark_running when arbiter workers already stopped (finish_mark_running_locked error)
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let coord = LifecycleCoordinator::new(
            Arc::clone(&arbiter),
            Arc::clone(&store),
            Duration::from_millis(100),
        );
        let _ = arbiter.claim_ownership();
        poison_domain(&arbiter, HardwareDomain::Ec);
        // claim_ownership fails with DomainPoisoned
        assert!(matches!(
            coord.mark_running(false),
            Err(LifecycleError::EcPoisoned)
        ));
    }
}

// ============================================================================
// 2. controllers.rs coverage
// ============================================================================

#[test]
fn lighting_controller_errors_poison_and_phase_superseding() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let _ = arbiter.claim_ownership();
    let ctrl = Arc::new(LightingController::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
    ));

    // 1. ec_power_on returns Err -> mark_lighting_failed(Ec)
    let err = ctrl
        .apply_lightbar(100, || Err("ec power err".into()), || Ok(()))
        .unwrap_err();
    assert_eq!(err, "ec power err");
    assert_eq!(
        store.load().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Degraded)
    );

    // 2. hid_write returns Err -> mark_lighting_failed(HidLighting)
    let err = ctrl
        .apply_lightbar(200, || Ok(()), || Err("hid io err".into()))
        .unwrap_err();
    assert_eq!(err, "hid io err");
    assert_eq!(
        store
            .load()
            .observed
            .domain_health
            .get("hid_lighting")
            .copied(),
        Some(HardwareHealth::Degraded)
    );

    // 3. hid_write panics -> mark_lighting_arbiter_error(HidLighting)
    let err = ctrl
        .apply_lightbar(300, || Ok(()), || panic!("hid panic"))
        .unwrap_err();
    assert!(err.contains("panic"));

    // 4. Stale HID phase inside HidLighting worker (lines 152-156):
    // Queue call 2 on Ec while call 1 is in Ec; call 2 bumps ec_phase_seq and returns Err
    // without touching HidLighting, so call 1's HidLighting task observes the newer ec_phase_seq.
    // Bounded retry ensures the assertion is never vacuous even if OS scheduling lets call 1's
    // HidLighting task acquire the shared EC/HID conflict lock ahead of call 2 on a busy host.
    {
        let mut superseded_observed = false;
        struct LocalBarrierGuard(Option<Arc<Barrier>>);
        impl LocalBarrierGuard {
            fn release(&mut self) {
                if let Some(b) = self.0.take() {
                    b.wait();
                }
            }
        }
        impl Drop for LocalBarrierGuard {
            fn drop(&mut self) {
                if let Some(b) = self.0.take() {
                    b.release_best_effort();
                }
            }
        }
        for attempt in 0..20u64 {
            let (ec1_entered_tx, ec1_entered_rx) = std::sync::mpsc::channel::<()>();
            let ec1_release = Arc::new(Barrier::new(2));
            let ec1_r = Arc::clone(&ec1_release);
            let ctrl1 = Arc::clone(&ctrl);
            let t1 = std::thread::spawn(move || {
                ctrl1.apply_lightbar(
                    400 + attempt * 2,
                    move || {
                        let _ = ec1_entered_tx.send(());
                        ec1_r.wait();
                        Ok(())
                    },
                    || Ok(()),
                )
            });
            ec1_entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("timed out waiting for ec1 to enter");
            let mut ec1_release_guard = LocalBarrierGuard(Some(Arc::clone(&ec1_release)));
            let ctrl2 = Arc::clone(&ctrl);
            let t2 = std::thread::spawn(move || {
                ctrl2.apply_lightbar(401 + attempt * 2, || Err("bump-only".into()), || Ok(()))
            });
            let mut ec2_queued = false;
            for _ in 0..2000 {
                if arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P2Interactive) >= 1 {
                    ec2_queued = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(ec2_queued, "t2 must be queued on Ec before releasing t1");
            ec1_release_guard.release();
            let r1 = t1.join().expect("t1");
            let r2 = t2.join().expect("t2");
            assert_eq!(r2.unwrap_err(), "bump-only");
            if let Err(e) = r1 {
                assert!(e.contains("superseded"), "unexpected err: {e}");
                superseded_observed = true;
                break;
            }
        }
        assert!(
            superseded_observed,
            "expected t1 HidLighting phase to observe superseding by queued t2"
        );
    }

    // 6. HidLighting already Poisoned -> early fail-closed (lines 102-108)
    poison_domain(&arbiter, HardwareDomain::HidLighting);
    let err = ctrl.apply_lightbar(800, || Ok(()), || Ok(())).unwrap_err();
    assert!(err.contains("poisoned") || err.contains("Poisoned"));
}

#[test]
fn cpu_display_cooling_and_power_controllers_error_paths() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let _ = arbiter.claim_ownership();

    // CpuDomainController arbiter error (TaskPanicked)
    let cpu = CpuDomainController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let err = cpu
        .apply_cpu_policy(100, || panic!("cpu panic"))
        .unwrap_err();
    assert!(err.contains("panic"));

    // DisplayDeviceController hw error + arbiter error (TaskPanicked)
    let disp = DisplayDeviceController::new(Arc::clone(&arbiter), Arc::clone(&store));
    assert_eq!(
        disp.set_brightness(50, 200, |_| Err("backlight io".into()))
            .unwrap_err(),
        "backlight io"
    );
    let err = disp
        .set_brightness(60, 300, |_| panic!("disp panic"))
        .unwrap_err();
    assert!(err.contains("panic"));

    // CoolingController hw error + arbiter error (TaskPanicked)
    let cooling = Arc::new(CoolingController::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
    ));
    assert_eq!(
        cooling
            .set_water_cooler_pump_voltage(2, 400, |_| Err("ble write err".into()))
            .unwrap_err(),
        "ble write err"
    );
    let err = cooling
        .set_water_cooler_pump_voltage(2, 500, |_| panic!("ble panic"))
        .unwrap_err();
    assert!(err.contains("panic"));

    // PowerThermalController arbiter Fenced error (ownership Free -> arbiter_error_domain_health == None)
    let power = PowerThermalController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let _ = arbiter.release_ownership(OwnershipState::Free);
    let err = power
        .set_charge_thresholds(40, 80, 600, |_, _| Ok(()))
        .unwrap_err();
    assert!(!err.is_empty());
}

// ============================================================================
// 3. ports.rs coverage
// ============================================================================

#[test]
fn unbound_hardware_port_and_lane_mappings() {
    let port = UnboundHardwarePort;
    let auth = core_auth("test");

    assert_eq!(
        port.set_display_brightness(50).unwrap_err().code,
        ActionErrorCode::CapabilityUnavailable
    );
    assert_eq!(
        port.set_webcam(true).unwrap_err().code,
        ActionErrorCode::CapabilityUnavailable
    );
    assert_eq!(
        port.set_fn_lock_status(false).unwrap_err().code,
        ActionErrorCode::CapabilityUnavailable
    );
    assert_eq!(
        port.apply_temp_profile("p1").unwrap_err().code,
        ActionErrorCode::CapabilityUnavailable
    );
    assert_eq!(
        port.clear_temp_profile().unwrap_err().code,
        ActionErrorCode::CapabilityUnavailable
    );
    assert_eq!(
        port.execute_domain_command(&CoreCommand::RevertFanProfiles, &auth, None, None, 100)
            .unwrap_err()
            .code,
        ActionErrorCode::CapabilityUnavailable
    );

    let cmd = EffectCommand {
        op_id: OpId(1),
        lane: OffloadLane::Misc,
        resource: ResourceKey::new("r"),
        target: ResourceValue::Bool(true),
        deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000_000))),
    };
    let tok = AuthToken {
        principal: "root".into(),
        generation: 1,
    };
    assert_eq!(
        port.dispatch(cmd, tok).unwrap_err(),
        DispatchReject::Unauthorized
    );
    assert_eq!(port.cancel(OpId(1)), CancelOutcome::NotFound);

    // Exhaustive lane mappings
    assert_eq!(
        lane_to_domain(OffloadLane::Read),
        HardwareDomain::SysfsDevice
    );
    assert_eq!(
        lane_to_domain(OffloadLane::Misc),
        HardwareDomain::SysfsDevice
    );
    assert_eq!(
        lane_to_domain(OffloadLane::Display),
        HardwareDomain::SysfsDevice
    );
    assert_eq!(
        lane_to_domain(OffloadLane::Charging),
        HardwareDomain::SysfsDevice
    );
    assert_eq!(
        lane_to_domain(OffloadLane::Lighting),
        HardwareDomain::HidLighting
    );
    assert_eq!(lane_to_domain(OffloadLane::Profile), HardwareDomain::Ec);
    assert_eq!(lane_to_domain(OffloadLane::PowerGpu), HardwareDomain::Nvml);
    assert_eq!(
        lane_to_domain(OffloadLane::Cooler),
        HardwareDomain::BleCooler
    );

    assert_eq!(
        lane_to_priority(OffloadLane::Profile),
        ArbiterPriority::P1ProfileTx
    );
    assert_eq!(
        lane_to_priority(OffloadLane::Misc),
        ArbiterPriority::P2Interactive
    );
    assert_eq!(
        lane_to_priority(OffloadLane::Read),
        ArbiterPriority::P4Telemetry
    );
}

#[test]
fn arbiter_command_port_ownership_gates_errors_and_backpressure() {
    let limits = ArbiterLimits {
        p2_limit: 1,
        ..ArbiterLimits::default()
    };
    let arbiter = Arc::new(HardwareArbiter::new(limits));
    let fail_handler = Arc::new(AtomicBool::new(false));
    let panic_handler = Arc::new(AtomicBool::new(false));
    let fh = Arc::clone(&fail_handler);
    let ph = Arc::clone(&panic_handler);
    let port = Arc::new(ArbiterCommandPort::new(
        Arc::clone(&arbiter),
        Duration::from_millis(200),
        move |_cmd| {
            if ph.load(Ordering::Acquire) {
                panic!("handler boom");
            }
            if fh.load(Ordering::Acquire) {
                return Err(DispatchReject::Unauthorized);
            }
            Ok(())
        },
    ));

    let make_cmd = |id: u64, lane: OffloadLane| EffectCommand {
        op_id: OpId(id),
        lane,
        resource: ResourceKey::new("r"),
        target: ResourceValue::Bool(true),
        deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000_000))),
    };

    // 1. Empty principal -> Unauthorized
    assert_eq!(
        port.dispatch(
            make_cmd(1, OffloadLane::Misc),
            AuthToken {
                principal: "   ".into(),
                generation: 1
            }
        )
        .unwrap_err(),
        DispatchReject::Unauthorized
    );

    // 2. OwnershipState::Free -> RuntimeShuttingDown
    assert_eq!(
        port.dispatch(
            make_cmd(1, OffloadLane::Misc),
            AuthToken {
                principal: "u1".into(),
                generation: 1
            }
        )
        .unwrap_err(),
        DispatchReject::RuntimeShuttingDown
    );

    // 3. OwnershipState::Claimed + stale generation -> StaleGeneration
    let gen1 = arbiter.claim_ownership().expect("claim");
    assert_eq!(
        port.dispatch(
            make_cmd(1, OffloadLane::Misc),
            AuthToken {
                principal: "u1".into(),
                generation: gen1 + 99
            }
        )
        .unwrap_err(),
        DispatchReject::StaleGeneration {
            expected: gen1 + 99,
            actual: gen1
        }
    );

    // 4. Successful dispatch + duplicate OpId dedup + cancel
    let tok = AuthToken {
        principal: "u1".into(),
        generation: gen1,
    };
    let receipt = port
        .dispatch(make_cmd(42, OffloadLane::Misc), tok.clone())
        .expect("dispatch ok");
    assert_eq!(receipt.op_id, OpId(42));
    // Duplicate op_id hits CompletedOpsRing::insert early return
    let _ = port
        .dispatch(make_cmd(42, OffloadLane::Misc), tok.clone())
        .expect("dup ok");
    assert_eq!(port.cancel(OpId(42)), CancelOutcome::AlreadyCompleted);
    assert_eq!(port.cancel(OpId(999)), CancelOutcome::NotFound);

    // 5. Handler returns Err(reject)
    fail_handler.store(true, Ordering::Release);
    assert_eq!(
        port.dispatch(make_cmd(43, OffloadLane::Misc), tok.clone())
            .unwrap_err(),
        DispatchReject::Unauthorized
    );
    fail_handler.store(false, Ordering::Release);

    // 6. Handler panics after TASK_STARTED -> ArbiterError::TaskPanicked -> fail-closed RuntimeShuttingDown, not completed
    panic_handler.store(true, Ordering::Release);
    assert_eq!(
        port.dispatch(make_cmd(44, OffloadLane::Misc), tok.clone())
            .unwrap_err(),
        DispatchReject::RuntimeShuttingDown
    );
    assert_eq!(port.cancel(OpId(44)), CancelOutcome::NotFound);
    panic_handler.store(false, Ordering::Release);

    // 7. QueueFull -> Backpressure (p2_limit == 1)
    {
        struct LocalBarrierGuard(Option<Arc<Barrier>>);
        impl LocalBarrierGuard {
            fn release(&mut self) {
                if let Some(b) = self.0.take() {
                    b.wait();
                }
            }
        }
        impl Drop for LocalBarrierGuard {
            fn drop(&mut self) {
                if let Some(b) = self.0.take() {
                    b.release_best_effort();
                }
            }
        }
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let release = Arc::new(Barrier::new(2));
        let r2 = Arc::clone(&release);
        let arb_b = Arc::clone(&arbiter);
        let t_block = std::thread::spawn(move || {
            let _ = arb_b.execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    let _ = entered_tx.send(());
                    r2.wait();
                },
            );
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for SysfsDevice worker to enter");
        let mut release_guard = LocalBarrierGuard(Some(Arc::clone(&release)));

        // Fill the single P2 queue slot using a generous timeout port so t_queued cannot spuriously time out.
        let bp_port = Arc::new(ArbiterCommandPort::new(
            Arc::clone(&arbiter),
            Duration::from_secs(2),
            |_cmd| Ok(()),
        ));
        let p_q = Arc::clone(&bp_port);
        let tok_q = tok.clone();
        let t_queued =
            std::thread::spawn(move || p_q.dispatch(make_cmd(50, OffloadLane::Misc), tok_q));
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::SysfsDevice, ArbiterPriority::P2Interactive) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for SysfsDevice P2 enqueue"
            );
            std::thread::yield_now();
        }

        // Third concurrent P2 dispatch hits QueueFull -> Backpressure
        let bp = bp_port
            .dispatch(make_cmd(51, OffloadLane::Misc), tok.clone())
            .unwrap_err();
        assert!(matches!(
            bp,
            DispatchReject::Backpressure {
                lane: OffloadLane::Misc,
                limit: 1
            }
        ));
        release_guard.release();
        t_block.join().expect("t_block");
        assert!(t_queued.join().expect("t_queued").is_ok());
    }

    // 8. DomainPoisoned on Nvml -> RuntimeShuttingDown
    poison_domain(&arbiter, HardwareDomain::Nvml);
    assert_eq!(
        port.dispatch(make_cmd(60, OffloadLane::PowerGpu), tok.clone())
            .unwrap_err(),
        DispatchReject::RuntimeShuttingDown
    );

    // 9. OwnershipState::Revoking -> Suspending
    let _ = arbiter.engage_p0_fence(OwnershipState::Revoking(0));
    assert_eq!(
        port.dispatch(make_cmd(61, OffloadLane::Misc), tok.clone())
            .unwrap_err(),
        DispatchReject::Suspending
    );

    // 10. OwnershipState::Fenced -> StaleGeneration
    let (_, fenced_epoch) = arbiter.release_ownership(OwnershipState::Fenced(0));
    assert_eq!(
        port.dispatch(make_cmd(62, OffloadLane::Misc), tok)
            .unwrap_err(),
        DispatchReject::StaleGeneration {
            expected: gen1,
            actual: fenced_epoch
        }
    );
}

// ============================================================================
// 4. tx.rs and tx_superseded.rs coverage
// ============================================================================

type BaselineHook = Box<dyn Fn() -> Result<ResourceValue, StepError> + Send + Sync>;
type ApplyHook = Box<dyn Fn() -> Result<StepApplyOutcome, StepError> + Send + Sync>;
type ReadbackHook = Box<dyn Fn(&ResourceValue) -> Result<(), StepError> + Send + Sync>;
type CompensateHook = Box<dyn Fn(&ResourceValue, &ResourceValue, u64) -> CasOutcome + Send + Sync>;
type ReconcileHook = Box<dyn Fn(u64, &ResourceValue) -> Result<(), StepError> + Send + Sync>;

struct ScriptedStep {
    key: String,
    domain: HardwareDomain,
    supported: bool,
    on_baseline: BaselineHook,
    on_apply: ApplyHook,
    on_readback: ReadbackHook,
    on_compensate: CompensateHook,
    on_reconcile: ReconcileHook,
}

impl ScriptedStep {
    fn ok(key: &str, domain: HardwareDomain) -> Self {
        Self {
            key: key.to_string(),
            domain,
            supported: true,
            on_baseline: Box::new(|| Ok(ResourceValue::I64(1))),
            on_apply: Box::new(|| {
                Ok(StepApplyOutcome::Applied {
                    target_value: ResourceValue::I64(2),
                })
            }),
            on_readback: Box::new(|_| Ok(())),
            on_compensate: Box::new(|_, _, _| CasOutcome::Swapped),
            on_reconcile: Box::new(|_, _| Ok(())),
        }
    }
}

impl TxStep for ScriptedStep {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new(&self.key)
    }
    fn domain(&self) -> HardwareDomain {
        self.domain
    }
    fn is_supported(&self) -> bool {
        self.supported
    }
    fn planned_target(&self) -> ResourceValue {
        ResourceValue::I64(2)
    }
    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        (self.on_baseline)()
    }
    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        (self.on_apply)()
    }
    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError> {
        (self.on_readback)(expected)
    }
    fn compensate(
        &self,
        baseline: &ResourceValue,
        expected_target: &ResourceValue,
        expected_rev: u64,
    ) -> CasOutcome {
        (self.on_compensate)(baseline, expected_target, expected_rev)
    }
    fn reconcile_with_winner(
        &self,
        winner_gen: u64,
        baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        (self.on_reconcile)(winner_gen, baseline)
    }
}

fn make_tx_req(gen: u64, steps: Vec<Box<dyn TxStep>>) -> TxRequest {
    TxRequest {
        target_profile_id: format!("prof-{gen}"),
        generation: gen,
        expected_resource_rev: gen,
        now_awake_ns: gen * 1_000_000,
        read_only_preview: false,
        software_only: false,
        steps,
    }
}

#[test]
fn tx_engine_startup_exhaustion_early_gates_and_software_only_stale() {
    let dir = TempDir::new().expect("tempdir");

    // 1. Journal with tx_id == u64::MAX -> exhausted tx_id space
    let max_path = dir.path().join("max_tx.jsonl");
    let max_j = Arc::new(TxJournal::new(&max_path));
    max_j
        .append_durable(
            u64::MAX,
            &JournalEntry {
                op_id: ContractOpId(1),
                resource: ResourceKey::new("cpu.gov"),
                expected_resource_rev: 1,
                baseline_value: ResourceValue::I64(1),
                target_value: ResourceValue::I64(2),
                state: WriteState::ConfirmedApplied,
            },
        )
        .expect("append max tx");
    let store_max = Arc::new(StateStore::new(StateSnapshot::default()));
    let eng_max = ProfileTxEngine::new(Arc::clone(&store_max), max_j);
    assert!(store_max.load().applied.durability_unknown);
    let rep_max = eng_max.execute(make_tx_req(1, vec![]), || PersistOutcome::Durable);
    assert_eq!(rep_max.outcome, TxOutcome::Unknown);
    assert!(rep_max.detail.contains("exhausted"));

    // 2. Normal engine: is_p0_latched, read_only_preview, software_only StaleRevision
    let path = dir.path().join("normal.jsonl");
    let j = Arc::new(TxJournal::new(&path));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let eng = ProfileTxEngine::new(Arc::clone(&store), j);

    assert!(!eng.is_p0_latched());
    eng.set_p0_latch(true);
    assert!(eng.is_p0_latched());
    eng.set_p0_latch(false);
    assert!(!eng.is_p0_latched());

    let mut ro_req = make_tx_req(1, vec![]);
    ro_req.read_only_preview = true;
    let rep_ro = eng.execute(ro_req, || PersistOutcome::Durable);
    assert_eq!(rep_ro.outcome, TxOutcome::RolledBack);
    assert!(rep_ro.detail.contains("ReadOnlyPreview"));

    let mut sw_req = make_tx_req(1, vec![]);
    sw_req.software_only = true;
    let rep_sw = eng.execute(sw_req, || PersistOutcome::StaleRevision {
        expected: 1,
        actual: 2,
    });
    assert_eq!(rep_sw.outcome, TxOutcome::RolledBack);
    assert!(rep_sw.detail.contains("software-only stale revision"));
}

#[test]
fn tx_engine_phase1_cancel_and_supersede_paths() {
    let dir = TempDir::new().expect("tempdir");
    let j = Arc::new(TxJournal::new(dir.path().join("p1.jsonl")));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let eng = Arc::new(ProfileTxEngine::new(store, j));

    // Mid-Phase-1 cancel (triggered in step 0, caught before step 1)
    let e1 = Arc::clone(&eng);
    let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
    s0.on_baseline = Box::new(move || {
        e1.set_p0_latch(true);
        Ok(ResourceValue::I64(1))
    });
    let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
    let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
        PersistOutcome::Durable
    });
    assert_eq!(rep.outcome, TxOutcome::RolledBack);
    assert!(rep.detail.contains("Phase 1"));
    eng.set_p0_latch(false);

    // Post-Phase-1 cancel (triggered on last step)
    let e2 = Arc::clone(&eng);
    let mut s_last = ScriptedStep::ok("r0", HardwareDomain::Ec);
    s_last.on_baseline = Box::new(move || {
        e2.set_p0_latch(true);
        Ok(ResourceValue::I64(1))
    });
    let rep = eng.execute(make_tx_req(2, vec![Box::new(s_last)]), || {
        PersistOutcome::Durable
    });
    assert_eq!(rep.outcome, TxOutcome::RolledBack);
    assert!(rep.detail.contains("after Phase 1"));
    eng.set_p0_latch(false);

    // Mid-Phase-1 supersede
    let e3 = Arc::clone(&eng);
    let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
    s0.on_baseline = Box::new(move || {
        e3.advance_profile_gen(10);
        Ok(ResourceValue::I64(1))
    });
    let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
    let rep = eng.execute(make_tx_req(3, vec![Box::new(s0), Box::new(s1)]), || {
        PersistOutcome::Durable
    });
    assert_eq!(rep.outcome, TxOutcome::RolledBack);
    assert!(rep.superseded);

    // Post-Phase-1 supersede (last step)
    let e4 = Arc::clone(&eng);
    let mut s_last = ScriptedStep::ok("r0", HardwareDomain::Ec);
    s_last.on_baseline = Box::new(move || {
        e4.advance_profile_gen(20);
        Ok(ResourceValue::I64(1))
    });
    let rep = eng.execute(make_tx_req(10, vec![Box::new(s_last)]), || {
        PersistOutcome::Durable
    });
    assert_eq!(rep.outcome, TxOutcome::RolledBack);
    assert!(rep.superseded);
}

#[test]
fn tx_engine_phase3_enospc_readback_and_finalize_paths() {
    let dir = TempDir::new().expect("tempdir");

    // 1. ENOSPC on step 1 Dispatched record
    {
        let j = Arc::new(TxJournal::new(dir.path().join("p3_disp_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            j1.set_inject_enospc(true);
            Ok(())
        });
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::Durable
        });
        assert!(rep.durability_unknown);
        assert!(rep.detail.contains("dispatch record failed"));
    }

    // 2. SkippedUnsupported + ENOSPC -> finalize_persist with degraded == true
    {
        let j = Arc::new(TxJournal::new(dir.path().join("p3_skip_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_apply = Box::new(move || {
            j1.set_inject_enospc(true);
            Ok(StepApplyOutcome::SkippedUnsupported)
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.durability_unknown);
    }

    // 3. ReadbackMismatch in verify_readback + ENOSPC
    {
        let j = Arc::new(TxJournal::new(dir.path().join("p3_rb_mm.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            j1.set_inject_enospc(true);
            Err(StepError::ReadbackMismatch {
                expected: ResourceValue::I64(2),
                observed: ResourceValue::I64(9),
            })
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::Durable
        });
        assert!(rep.durability_unknown);
    }

    // 4. Timeout in verify_readback + ENOSPC
    {
        let j = Arc::new(TxJournal::new(dir.path().join("p3_rb_to.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            j1.set_inject_enospc(true);
            Err(StepError::Timeout("rb timeout".into()))
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.durability_unknown);
    }

    // 5. ApplyError + ENOSPC, ReadbackMismatch from apply + ENOSPC, Timeout from apply + ENOSPC
    for (fname, err_kind) in [("ae.jsonl", 0), ("rm.jsonl", 1), ("to.jsonl", 2)] {
        let j = Arc::new(TxJournal::new(dir.path().join(fname)));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_apply = Box::new(move || {
            j1.set_inject_enospc(true);
            match err_kind {
                0 => Err(StepError::ApplyError("apply fail".into())),
                1 => Err(StepError::ReadbackMismatch {
                    expected: ResourceValue::I64(2),
                    observed: ResourceValue::I64(0),
                }),
                _ => Err(StepError::Timeout("apply timeout".into())),
            }
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::Durable
        });
        assert!(rep.durability_unknown);
    }

    // 6. finalize_persist barrier ENOSPC + commit_persist_state with !is_newest_desired
    {
        let j = Arc::new(TxJournal::new(dir.path().join("p4_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        store.commit_transition(|st| *st.transition_status = TransitionStatus::Converged);
        let eng = Arc::new(ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&j)));
        let s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        let j1 = Arc::clone(&j);
        let e1 = Arc::clone(&eng);
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), move || {
            e1.advance_profile_gen(5);
            j1.set_inject_enospc(true);
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.durability_unknown);
        assert!(rep.mode_reapply_pending);
        assert_eq!(store.load().transition_status, TransitionStatus::Unknown);
    }
}

#[test]
fn tx_engine_compensation_cancel_and_superseded_matrix() {
    let dir = TempDir::new().expect("tempdir");

    // 1. CompensationPending ENOSPC with 2 prior ConfirmedApplied steps (tx.rs:613-626)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("comp_pend_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        let j1 = Arc::clone(&j);
        let rep = eng.execute(
            make_tx_req(1, vec![Box::new(s0), Box::new(s1)]),
            move || {
                j1.set_inject_enospc(true);
                PersistOutcome::NotApplied {
                    reason: "disk".into(),
                }
            },
        );
        assert!(rep.durability_unknown);
        assert!(rep.detail.contains("compensation journal write failed"));
    }

    // 2. Compensation StaleRev + reconcile_with_winner Err + ENOSPC (tx.rs:650, 682, 696, 725-729)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("comp_stale_err.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&j));
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_compensate = Box::new(|_, _, _| CasOutcome::StaleRev { actual_rev: 9 });
        s0.on_reconcile = Box::new(|_, _| Err(StepError::ApplyError("reconcile fail".into())));
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.superseded);
        assert_eq!(
            store.load().observed.domain_health.get("ec").copied(),
            Some(HardwareHealth::Unknown)
        );
    }

    // 3. Compensation Swapped with ENOSPC inside compensate + barrier ENOSPC -> Unknown (tx.rs:677, 703-708)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("comp_swap_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_compensate = Box::new(move |_, _, _| {
            j1.set_inject_enospc(true);
            CasOutcome::Swapped
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.durability_unknown);
    }

    // 4. PartiallyApplied transitions Converged -> PartialDegraded (tx.rs:734-735)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("comp_partial.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        store.commit_transition(|st| *st.transition_status = TransitionStatus::Converged);
        let eng = ProfileTxEngine::new(Arc::clone(&store), j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_compensate = Box::new(|_, _, _| CasOutcome::Failed("io".into()));
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);
        assert_eq!(
            store.load().transition_status,
            TransitionStatus::PartialDegraded
        );
    }

    // 5. Cancel on last step of Phase 3 (tx.rs:394) + cancel with no mutated steps (tx_superseded.rs:139, 143, 195-199)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("p3_cancel_clean.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(store, Arc::clone(&j)));
        let e1 = Arc::clone(&eng);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_apply = Box::new(move || {
            e1.set_p0_latch(true);
            Ok(StepApplyOutcome::SkippedUnsupported)
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::RolledBack);
        eng.set_p0_latch(false);

        // Cancel with ENOSPC on cancel_batch (tx_superseded.rs:126-128)
        let e2 = Arc::clone(&eng);
        let e2_apply = Arc::clone(&eng);
        let j2 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_apply = Box::new(move || {
            e2_apply.set_p0_latch(true);
            Ok(StepApplyOutcome::SkippedUnsupported)
        });
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        // Trigger ENOSPC via cancel_check hook right before reconcile_cancelled writes cancel_batch
        let eng_enospc = ProfileTxEngine::new(
            Arc::new(StateStore::new(StateSnapshot::default())),
            Arc::clone(&j2),
        )
        .with_cancel_check(Arc::new(move || {
            if e2.is_p0_latched() {
                j2.set_inject_enospc(true);
                return true;
            }
            false
        }));
        let rep = eng_enospc.execute(make_tx_req(2, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.durability_unknown);
        j.set_inject_enospc(false);
    }

    // 6. Superseded during Phase 3: (a) clean no-mutation RolledBack, (b) reconcile_with_winner Err, (c) journal_blocked ENOSPC
    {
        // (a) SkippedUnsupported then supersede -> RolledBack (tx_superseded.rs:286-287, 296, 362-366)
        let j = Arc::new(TxJournal::new(dir.path().join("sup_clean.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(store, j));
        let e1 = Arc::clone(&eng);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_apply = Box::new(move || {
            e1.advance_profile_gen(9);
            Ok(StepApplyOutcome::SkippedUnsupported)
        });
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::RolledBack);
        assert!(rep.superseded);

        // (b) ConfirmedApplied then supersede + reconcile_with_winner Err (tx_superseded.rs:275-277, 283, 297, 342-348)
        let j = Arc::new(TxJournal::new(dir.path().join("sup_rep_err.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(Arc::clone(&store), j));
        let e1 = Arc::clone(&eng);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            e1.advance_profile_gen(9);
            Ok(())
        });
        s0.on_reconcile = Box::new(|_, _| Err(StepError::ApplyError("repair failed".into())));
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.superseded);
        assert_eq!(
            store.load().observed.domain_health.get("ec").copied(),
            Some(HardwareHealth::Unknown)
        );

        // (c) ConfirmedApplied then ENOSPC + supersede -> journal_blocked (tx_superseded.rs:254-257, 266-269)
        let j = Arc::new(TxJournal::new(dir.path().join("sup_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(store, Arc::clone(&j)));
        let e1 = Arc::clone(&eng);
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            e1.advance_profile_gen(9);
            j1.set_inject_enospc(true);
            Ok(())
        });
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.durability_unknown);
        assert!(rep.superseded);
    }

    // 7. Superseded during run_compensation after Conflict (tx.rs:593-600, tx_superseded.rs:289, 332-336)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("sup_in_comp.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        store.commit_transition(|st| *st.transition_status = TransitionStatus::Converged);
        let eng = Arc::new(ProfileTxEngine::new(Arc::clone(&store), j));
        let e1 = Arc::clone(&eng);
        let s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        let mut s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        s1.on_compensate = Box::new(move |_, _, _| {
            e1.advance_profile_gen(9);
            CasOutcome::Conflict {
                observed: ResourceValue::I64(7),
            }
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);
        assert!(rep.superseded);
        assert_eq!(
            store
                .load()
                .observed
                .domain_health
                .get("sysfs_cpu")
                .copied(),
            Some(HardwareHealth::Degraded)
        );
    }

    // 8. Superseded during run_compensation after StaleRev + reconcile_with_winner Ok (tx_superseded.rs:293-294)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("sup_in_comp_stale.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(store, j));
        let e1 = Arc::clone(&eng);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_apply = Box::new(|| Ok(StepApplyOutcome::SkippedUnsupported));
        let mut s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        s1.on_compensate = Box::new(move |_, _, _| {
            e1.advance_profile_gen(9);
            CasOutcome::StaleRev { actual_rev: 9 }
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert!(rep.superseded);
        assert_eq!(rep.outcome, TxOutcome::PartiallyApplied);
    }

    // 9. Superseded during run_compensation after StaleRev + reconcile_with_winner Err (prior_unknown_domains)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("sup_in_comp_unk.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(Arc::clone(&store), j));
        let e1 = Arc::clone(&eng);
        let s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        let mut s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        s1.on_compensate = Box::new(move |_, _, _| {
            e1.advance_profile_gen(9);
            CasOutcome::StaleRev { actual_rev: 9 }
        });
        s1.on_reconcile = Box::new(|_, _| Err(StepError::ApplyError("unk".into())));
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.superseded);
    }
}

// ============================================================================
// 5. journal.rs coverage
// ============================================================================

fn mk_entry(op_id: u64, res: &str, state: WriteState) -> JournalEntry {
    JournalEntry {
        op_id: ContractOpId(op_id),
        resource: ResourceKey::new(res),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::I64(1),
        target_value: ResourceValue::I64(2),
        state,
    }
}

#[test]
fn journal_boot_id_corruption_limits_and_torn_tail() {
    let dir = TempDir::new().expect("tempdir");

    // 1. with_boot_id & boot_id() + compact on non-existent file
    let p_empty = dir.path().join("empty.jsonl");
    let j_empty = TxJournal::new(&p_empty).with_boot_id([0xAB; 16]);
    assert_eq!(j_empty.boot_id(), Some([0xAB; 16]));
    j_empty.compact(&[]).expect("compact empty non-existent");

    // 2. Exceeding MAX_JOURNAL_BYTES on append_durable
    let p_big = dir.path().join("big.jsonl");
    fs::write(&p_big, vec![b'\n'; MAX_JOURNAL_BYTES]).expect("write 4MiB");
    let j_big = TxJournal::new(&p_big);
    let err = j_big
        .append_durable(1, &mk_entry(1, "r1", WriteState::NotStarted))
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);

    // 3. Blank line skipped + non-UTF8 torn tail at EOF truncated cleanly
    let p_torn = dir.path().join("torn.jsonl");
    let j_torn = TxJournal::new(&p_torn);
    j_torn
        .append_durable(1, &mk_entry(1, "r1", WriteState::ConfirmedApplied))
        .expect("append");
    {
        let mut f = fs::OpenOptions::new().append(true).open(&p_torn).unwrap();
        f.write_all(b"\n   \n").unwrap();
        f.write_all(&[0xFF, 0xFE, 0x80]).unwrap();
    }
    let rep = j_torn.replay_and_recover().expect("torn tail recovered");
    assert!(rep.truncated_torn_tail);
    assert_eq!(rep.valid_entries.len(), 1);

    // 4. Non-UTF8 with trailing newline -> InvalidData
    let p_bad_utf8 = dir.path().join("bad_utf8.jsonl");
    fs::write(&p_bad_utf8, [0xFFu8, 0xFE, b'\n']).unwrap();
    let err = TxJournal::new(&p_bad_utf8)
        .replay_and_recover()
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("non-UTF8"));

    // 5. Unsupported schema_version in valid JournalRecordLine -> InvalidData
    let p_v2 = dir.path().join("v2.jsonl");
    let j_v1 = TxJournal::new(&p_v2);
    j_v1.append_durable(1, &mk_entry(1, "r1", WriteState::ConfirmedApplied))
        .unwrap();
    let raw = fs::read_to_string(&p_v2).unwrap();
    let v2_raw = raw.replacen("\"schema_version\":1", "\"schema_version\":2", 1);
    fs::write(&p_v2, v2_raw).unwrap();
    let err = j_v1.replay_and_recover().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("schema_version"));

    // 6. Inconsistent boot_id within same tx_id -> InvalidData
    let p_bid = dir.path().join("inconsistent_bid.jsonl");
    let j_b1 = TxJournal::new_with_boot_id(&p_bid, [1u8; 16]);
    let j_b2 = TxJournal::new_with_boot_id(&p_bid, [2u8; 16]);
    j_b1.append_durable(5, &mk_entry(1, "r1", WriteState::NotStarted))
        .unwrap();
    j_b2.append_durable(5, &mk_entry(1, "r1", WriteState::Dispatched))
        .unwrap();
    let err = j_b1.replay_and_recover().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("inconsistent boot_id"));

    // 7. Valid JSON object failing JournalRecordLine deserialization -> InvalidData
    let p_bad_json = dir.path().join("bad_obj.jsonl");
    fs::write(&p_bad_json, "{\"schema_version\":1,\"unexpected\":true}\n").unwrap();
    let err = TxJournal::new(&p_bad_json)
        .replay_and_recover()
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn journal_classify_unresolved_and_compact_skipped_coverage() {
    let dir = TempDir::new().expect("tempdir");
    let p = dir.path().join("compact_cov.jsonl");
    let j = TxJournal::new(&p);

    // tx 1: unresolved with ONLY __tx_persisted__ OutcomeUnknown (empty res_set -> line 480)
    j.append_durable(
        1,
        &mk_entry(u64::MAX, "__tx_persisted__", WriteState::OutcomeUnknown),
    )
    .unwrap();

    // tx 2: unresolved with 3 resources (res_a, res_b, res_z)
    j.append_durable_batch(
        2,
        &[
            mk_entry(1, "res_a", WriteState::OutcomeUnknown),
            mk_entry(2, "res_b", WriteState::OutcomeUnknown),
            mk_entry(3, "res_z", WriteState::OutcomeUnknown),
        ],
    )
    .unwrap();

    // tx 3: unresolved with 1 resource (res_c)
    j.append_durable(3, &mk_entry(1, "res_c", WriteState::OutcomeUnknown))
        .unwrap();

    // tx 4: committed covering res_a only -> partially covers tx 2 (populates covering_txs[2] = [4], line 489)
    j.append_durable(4, &mk_entry(1, "res_a", WriteState::ConfirmedApplied))
        .unwrap();

    // compact_skipped_with_barrier when entries has NO ConfirmedNotApplied (lines 574-577)
    let no_skip = vec![mk_entry(1, "res_x", WriteState::ConfirmedApplied)];
    j.compact_skipped(4, &no_skip).expect("no-op ok");
    let barrier = mk_entry(u64::MAX, "__tx_persisted__", WriteState::ConfirmedApplied);
    j.compact_skipped_with_barrier(4, &no_skip, Some(&barrier))
        .expect("appends barrier directly");

    // tx 5: has ConfirmedApplied(res_c) [fully covers tx 3 -> 599-604],
    //       ConfirmedApplied(res_b) [partially covers tx 2 -> 614, 618-622, 657-658],
    //       and ConfirmedNotApplied(res_d) [triggers compact_skipped]
    let tx5_entries = vec![
        mk_entry(1, "res_c", WriteState::ConfirmedApplied),
        mk_entry(2, "res_b", WriteState::ConfirmedApplied),
        mk_entry(3, "res_d", WriteState::ConfirmedNotApplied),
    ];
    j.append_durable_batch(5, &tx5_entries).unwrap();
    j.compact_skipped_with_barrier(5, &tx5_entries, Some(&barrier))
        .expect("compact_skipped_with_barrier");

    let rep = j.replay_and_recover().expect("replay after compact");
    // tx 1 remains unresolved (empty res_set), tx 3 was fully covered by tx 5 and elided,
    // tx 2 was fully covered by tx 4 (res_a) + tx 5 (res_b) so tx 2 is also resolved now!
    assert!(rep.unresolved_tx_ids.contains(&1));
    assert!(!rep.unresolved_tx_ids.contains(&3));
    assert!(rep.unresolved_tx_ids.contains(&2));
}

// ============================================================================
// 6. lease.rs and lease_ops.rs coverage
// ============================================================================

#[test]
fn lease_validation_quotas_revocation_and_snapshots() {
    let quotas = LeaseQuotas {
        max_total_leases: 4,
        max_leases_per_principal: 2,
        core_reserved_slots: 1,
        max_ttl_ms: 10_000,
    };
    let lm = LeaseManager::new(quotas);
    let u1 = user_auth(1000, "uid:1000");
    let u2 = user_auth(1001, "uid:1001");
    let core = core_auth("safety");

    // 1. SessionBound validation errors: missing session, empty conn_id, principal mismatch
    assert!(matches!(
        lm.acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: json!({"profile_id": "p1"}),
            },
            1_000,
        ),
        Err(LeaseError::MissingSessionIdentity)
    ));
    assert!(matches!(
        lm.acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: Some(make_session("", "uid:1000", 1)),
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: json!({"profile_id": "p1"}),
            },
            1_000,
        ),
        Err(LeaseError::MissingSessionIdentity)
    ));
    assert!(matches!(
        lm.acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: Some(make_session("c1", "uid:9999", 1)),
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: json!({"profile_id": "p1"}),
            },
            1_000,
        ),
        Err(LeaseError::SessionPrincipalMismatch { .. })
    ));

    // 2. InvalidTtl (0 and > max_ttl_ms)
    for bad_ttl in [0u64, 20_000] {
        assert!(matches!(
            lm.acquire(
                LeaseRequest {
                    resource: LeaseResource::Custom("k".into()),
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: u1.principal.clone(),
                    session: None,
                    ttl_ms: Some(bad_ttl),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({}),
                },
                1_000,
            ),
            Err(LeaseError::InvalidTtl { .. })
        ));
    }

    // 3. acquire_with_deadline with all-zero boot_id fails closed when wall_deadline is requested
    assert!(matches!(
        lm.acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::Custom("fb".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000,
            BootTimestamp::new([0u8; 16], 500),
            true,
        ),
        Err(LeaseError::InvalidBootClock)
    ));
    let (h_fallback, _) = lm
        .acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::Custom("fb".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000,
            BootTimestamp::new([0u8; 16], 500),
            false,
        )
        .expect("awake deadline without wall_deadline");
    assert!(matches!(
        lm.lease_deadline(h_fallback.lease_id),
        Some(OpDeadline::Awake(_))
    ));

    // 4. Per-principal quota exceeded (u1 already has 1, acquire 2nd then 3rd fails)
    let h_u1_2 = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("k2".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000,
        )
        .expect("2nd lease");
    assert!(matches!(
        lm.acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("k3".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000,
        ),
        Err(LeaseError::PrincipalQuotaExceeded { max: 2, .. })
    ));

    // 5. Core quota exceeded (core_reserved_slots == 1)
    let h_core = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::HardwareKey,
                principal: core.principal.clone(),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "core_a"}),
            },
            1_000,
        )
        .expect("core 1");
    assert!(matches!(
        lm.acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("core2".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core.principal.clone(),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000,
        ),
        Err(LeaseError::GlobalQuotaExceeded { max: 1 })
    ));

    // 6. active_count when now >= min_expiry_awake_ns (h_fallback expires at 1_001_000_000)
    assert_eq!(lm.active_count(1_001_000_000), 2);

    // 7. release_authorized NotFound, renew InvalidTtl & NotOwner
    assert!(matches!(
        lm.release_authorized(999_999, &u1, 1_000),
        Err(LeaseError::NotFound { .. })
    ));
    assert!(matches!(
        lm.renew(h_u1_2.lease_id, &u1, 0, 1_000),
        Err(LeaseError::InvalidTtl { .. })
    ));
    assert!(matches!(
        lm.renew(h_u1_2.lease_id, &u2, 2_000, 1_000),
        Err(LeaseError::NotOwner { .. })
    ));

    // 8. revoke_matching skipping non-matching predicate & non-owned leases
    let revoked_n = lm.revoke_matching(&u2, 1_000, |h| h.lease_id == h_u1_2.lease_id);
    assert_eq!(revoked_n, 0);

    // 9. restore_snapshot with ttl_ms: None & is_core: true (upsert core TempProfile, then restore)
    let (_, prev_core) = lm
        .acquire_with_previous(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::HardwareKey,
                principal: core.principal.clone(),
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "core_b"}),
            },
            1_000,
        )
        .expect("upsert core");
    let prev_core_snap = prev_core.expect("previous core snapshot");
    lm.restore_removed_snapshots_at(vec![], Some(1_000));
    lm.restore_snapshot(prev_core_snap);
    assert_eq!(
        lm.effective_lease(&LeaseResource::TempProfile, 1_000)
            .unwrap()
            .payload,
        json!({"profile_id": "core_a"})
    );

    // Passing an Overwritten snapshot to restore_removed_snapshots_at is ignored
    let (_, prev_core_snap2) = lm
        .acquire_with_previous(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::HardwareKey,
                principal: core.principal.clone(),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "core_c"}),
            },
            1_000,
        )
        .expect("upsert core 2");
    lm.restore_removed_snapshots_at(vec![prev_core_snap2.unwrap()], Some(1_000));

    // 10. Release core lease, test Removed snapshot passed to restore_snapshot (ignored), then restore_removed_snapshots_at
    let removed_core = lm
        .release_authorized_with_snapshot(h_core.lease_id, &core, 1_000)
        .expect("release core");
    lm.restore_removed_snapshots_at(vec![removed_core], Some(1_000));
    assert!(lm
        .effective_lease(&LeaseResource::TempProfile, 1_000)
        .is_some());
    // Pass a Removed snapshot to restore_snapshot (ignored, line 688)
    let removed_u1 = lm
        .release_authorized_with_snapshot(h_u1_2.lease_id, &u1, 1_000)
        .expect("release u1");
    lm.restore_snapshot(removed_u1);

    // Remove core lease, fill core slot with another, try restoring old core snapshot -> skipped (637-639)
    let removed_core2 = lm
        .release_authorized_with_snapshot(h_core.lease_id, &core, 1_000)
        .expect("release core 2");
    let _ = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("occupy_core".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core.principal.clone(),
                session: None,
                ttl_ms: None,
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000,
        )
        .expect("occupy core");
    lm.restore_removed_snapshots_at(vec![removed_core2], Some(1_000));

    // 11. revoke_profile_bound_at
    let _ = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u2.principal.clone(),
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "u2_p"}),
            },
            1_000,
        )
        .expect("u2 temp");
    let rev_pb = lm.revoke_profile_bound_at(&LeaseResource::TempProfile, 2_000);
    assert_eq!(rev_pb.len(), 1);

    // 12. restore_removed_snapshots_at edge cases: expired, revoked session, conflicting upsert, non-core quota full
    let sess = make_session("conn-x", "uid:1001", 1);
    let h_sess = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: u2.principal.clone(),
                session: Some(sess.clone()),
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "s1"}),
            },
            1_000,
        )
        .expect("sess lease");
    let snap_sess = lm
        .release_authorized_with_snapshot(h_sess.lease_id, &u2, 1_000)
        .expect("release sess");
    // Expired restore skipped (602)
    lm.restore_removed_snapshots_at(vec![snap_sess], Some(2_000_000_000));

    // Re-acquire & release, then acquire conflicting SessionBound TempProfile so conflict check skips restore (627-634)
    let h_sess_a = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: u2.principal.clone(),
                session: Some(sess.clone()),
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "s1b"}),
            },
            1_000,
        )
        .expect("sess lease a");
    let snap_sess_a = lm
        .release_authorized_with_snapshot(h_sess_a.lease_id, &u2, 1_000)
        .expect("release sess a");
    let h_sess_b = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                priority: LeasePriority::User,
                principal: u2.principal.clone(),
                session: Some(sess.clone()),
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "s2"}),
            },
            1_000,
        )
        .expect("sess lease 2");
    lm.restore_removed_snapshots_at(vec![snap_sess_a], Some(1_500));

    // Release h_sess_b, revoke session, then try restoring snap_sess_b -> skipped (611-616)
    let snap_sess_b = lm
        .release_authorized_with_snapshot(h_sess_b.lease_id, &u2, 1_500)
        .expect("release sess b");
    let _ = lm.revoke_session(&sess);
    lm.restore_removed_snapshots_at(vec![snap_sess_b], Some(1_500));

    // 13. revoke_session empty conn_id, monotonic generation bump, and >4096 tombstone eviction
    assert!(lm
        .revoke_session(&make_session("", "uid:1001", 1))
        .is_empty());
    let _ = lm.revoke_session(&make_session("conn-x", "uid:1001", 2));
    for i in 0..4100u64 {
        let _ = lm.revoke_session(&make_session(&format!("c-{i}"), "uid:1001", 1));
    }
}

#[test]
fn lease_ops_renew_dual_release_dual_power_revoke_and_priority() {
    let lm = LeaseManager::new(LeaseQuotas {
        max_ttl_ms: 10_000,
        ..LeaseQuotas::default()
    });
    let core = core_auth("safety");
    let u1 = user_auth(1000, "uid:1000");
    let u2 = user_auth(1001, "uid:1001");
    let b0 = boot_ts(5, 1_000_000);

    // Acquire a Boot-axis lease and an Awake-axis lease and a Safety lease
    let h_boot = lm
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::Custom("b1".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(2_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({}),
            },
            1_000_000,
            b0,
        )
        .expect("boot lease 1");
    let h_boot2 = lm
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::Custom("b2".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(8_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({}),
            },
            1_000_000,
            b0,
        )
        .expect("boot lease 2");
    let h_awake = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("a1".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(2_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({}),
            },
            1_000_000,
        )
        .expect("awake lease");
    let h_safety = lm
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::Custom("s1".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core.principal.clone(),
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({}),
            },
            1_000_000,
            b0,
        )
        .expect("safety lease");

    // renew_dual validation & authorization errors
    assert!(matches!(
        lm.renew_dual(h_boot.lease_id, &u1, 0, 1_000_000, b0),
        Err(LeaseError::InvalidTtl { .. })
    ));
    assert!(matches!(
        lm.renew_dual(h_boot.lease_id, &u1, 20_000, 1_000_000, b0),
        Err(LeaseError::InvalidTtl { .. })
    ));
    assert!(matches!(
        lm.renew_dual(999_999, &u1, 1_000, 1_000_000, b0),
        Err(LeaseError::NotFound { .. })
    ));
    assert!(matches!(
        lm.renew_dual(h_safety.lease_id, &u1, 1_000, 1_000_000, b0),
        Err(LeaseError::NotOwner { .. })
    ));
    assert!(matches!(
        lm.renew_dual(h_boot.lease_id, &u2, 1_000, 1_000_000, b0),
        Err(LeaseError::NotOwner { .. })
    ));

    // renew_dual preserves OpDeadline::Boot for Boot lease, OpDeadline::Awake for Awake lease
    let b1 = boot_ts(5, 2_000_000);
    let _ = lm
        .renew_dual(h_boot.lease_id, &u1, 3_000, 2_000_000, b1)
        .expect("renew boot");
    assert!(matches!(
        lm.lease_deadline(h_boot.lease_id),
        Some(OpDeadline::Boot(_))
    ));
    let _ = lm
        .renew_dual(h_awake.lease_id, &u1, 3_000, 2_000_000, b1)
        .expect("renew awake");
    assert!(matches!(
        lm.lease_deadline(h_awake.lease_id),
        Some(OpDeadline::Awake(_))
    ));

    // release_authorized_with_snapshot_dual NotOwner checks
    assert!(matches!(
        lm.release_authorized_with_snapshot_dual(h_safety.lease_id, &u1, 2_000_000, b1),
        Err(LeaseError::NotOwner { .. })
    ));
    assert!(matches!(
        lm.release_authorized_with_snapshot_dual(h_boot.lease_id, &u2, 2_000_000, b1),
        Err(LeaseError::NotOwner { .. })
    ));

    // expire_due_dual expires h_boot (exp=3_002_000_000) while h_boot2 (exp=8_001_000_000) stays active
    let expired = lm.expire_due_dual(3_500_000_000, boot_ts(5, 3_500_000_000));
    assert!(expired.iter().any(|h| h.lease_id == h_boot.lease_id));
    assert!(lm.lease_deadline(h_boot2.lease_id).is_some());

    // revoke_power_state_bound_at
    let _ = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("ps1".into()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: u1.principal.clone(),
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({}),
            },
            3_500_000_000,
        )
        .expect("ps1");
    let revoked_ps = lm.revoke_power_state_bound_at(3_600_000_000);
    assert_eq!(revoked_ps.len(), 1);

    // resolve_server_priority all 4 arms
    assert_eq!(
        LeaseManager::resolve_server_priority(TrustZone::Zone1Core, true),
        LeasePriority::HardwareKey
    );
    assert_eq!(
        LeaseManager::resolve_server_priority(TrustZone::Zone1Core, false),
        LeasePriority::Safety
    );
    assert_eq!(
        LeaseManager::resolve_server_priority(TrustZone::Zone2Extension, false),
        LeasePriority::Auto
    );
    assert_eq!(
        LeaseManager::resolve_server_priority(TrustZone::Zone3UserSession, false),
        LeasePriority::User
    );
}

// ============================================================================
// 7. executor_dispatch.rs and idempotency.rs coverage
// ============================================================================

type ApplyTempHook = Box<dyn FnMut(&str) -> Result<(), ActionError> + Send>;
type ClearTempHook = Box<dyn FnMut() -> Result<(), ActionError> + Send>;
type DomainCmdHook = Box<dyn FnMut(&CoreCommand) -> Result<Value, ActionError> + Send>;

struct HookPort {
    state_store: Arc<StateStore>,
    on_apply_temp: Mutex<Option<ApplyTempHook>>,
    on_clear_temp: Mutex<Option<ClearTempHook>>,
    on_domain: Mutex<Option<DomainCmdHook>>,
}

impl HookPort {
    fn new(state_store: Arc<StateStore>) -> Self {
        Self {
            state_store,
            on_apply_temp: Mutex::new(None),
            on_clear_temp: Mutex::new(None),
            on_domain: Mutex::new(None),
        }
    }
}

impl ActionHardwarePort for HookPort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        Ok(())
    }
    fn set_webcam(&self, _enabled: bool) -> Result<(), ActionError> {
        Ok(())
    }
    fn set_fn_lock_status(&self, _enabled: bool) -> Result<(), ActionError> {
        Ok(())
    }
    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        if let Some(ref mut cb) = *self.on_apply_temp.lock().unwrap() {
            return cb(profile_id);
        }
        Ok(())
    }
    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        if let Some(ref mut cb) = *self.on_clear_temp.lock().unwrap() {
            return cb();
        }
        Ok(())
    }
    fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        Ok(())
    }
    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        let _ = &self.state_store;
        if let Some(ref mut cb) = *self.on_domain.lock().unwrap() {
            return cb(cmd);
        }
        Ok(json!({ "ok": true }))
    }
}

fn make_action_env(
    corr: u64,
    cmd: CoreCommand,
    auth: AuthContext,
    idem: Option<&str>,
    deadline_ms: Option<u64>,
) -> ActionEnvelope {
    let payload = ActionPayload::Core(cmd);
    ActionEnvelope {
        correlation_id: corr,
        origin: ActionOrigin::Dbus {
            sender: ":1.42".to_string(),
            uid: 1000,
        },
        auth,
        session: None,
        request: ActionRequest {
            schema_version: CONTRACT_VERSION,
            id: payload.action_id(),
            payload,
            idempotency_key: idem.map(ToString::to_string),
            expected_revision: None,
            deadline_ms,
            lease: None,
        },
    }
}

#[test]
fn executor_dispatch_reconcile_gates_multipass_and_set_active_profile_paths() {
    let ss = Arc::new(StateStore::new(StateSnapshot::default()));
    let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let _ = arb.claim_ownership();
    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let bus = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [3u8; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(HookPort::new(Arc::clone(&ss)));
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&ss),
        Arc::clone(&lm),
        Arc::clone(&arb),
        Arc::clone(&caps),
        Arc::clone(&bus),
        clock.clone() as Arc<dyn DeterministicClock>,
        false,
        port.clone(),
    ));
    exec.set_hardware_diagnostics(
        OwnershipState::Claimed(1),
        [(HardwareDomain::Ec, HardwareHealth::Healthy)],
    );
    ss.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "base".into();
        st.desired.active_profile_id = "base".into();
        *st.transition_status = TransitionStatus::Converged;
    });

    let auth = user_auth(1000, "uid:1000");

    // 1. ManagePluginReserved -> UnsupportedInVersion (497-500)
    let out = exec
        .execute(make_action_env(
            1,
            CoreCommand::ManagePluginReserved {
                plugin_id: "p".into(),
            },
            core_auth("admin"),
            None,
            None,
        ))
        .outcome;
    assert!(matches!(
        out,
        ActionOutcome::Rejected(ActionError {
            code: ActionErrorCode::UnsupportedInVersion,
            ..
        })
    ));

    // 2. reconcile_temp_profile_io_locked gates: read_only_preview, is_exec_blocked, durability_unknown
    let _ = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(100),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"profile_id": "t1"}),
            },
            clock.awake_now().as_nanos(),
        )
        .expect("temp lease");
    // ReadOnlyPreview blocks reconcile
    exec.set_read_only_preview(true);
    assert_eq!(
        exec.reconcile_expired_leases().unwrap_err().code,
        ActionErrorCode::ReadOnlyPreview
    );
    exec.set_read_only_preview(false);

    // durability_unknown blocks reconcile (and if TempFanCurves still performs I/O
    // while TempProfile fails pre-I/O, StateStore must degrade to PartialDegraded).
    let fan_lease = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(100),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({"curves": [{"fan_index": 0, "points": [[40, 30], [80, 100]]}]}),
            },
            clock.awake_now().as_nanos(),
        )
        .expect("temp fan lease");
    ss.commit_transition(|st| {
        st.applied.durability_unknown = true;
        *st.transition_status = TransitionStatus::Converged;
    });
    let dur_err = exec.reconcile_expired_leases().unwrap_err();
    assert_eq!(dur_err.code, ActionErrorCode::HardwareUnavailable);
    assert!(dur_err.message.contains("TxJournal"));
    assert_eq!(
        ss.load().transition_status,
        TransitionStatus::PartialDegraded,
        "fan I/O succeeding after pre-I/O TempProfile failure must mark PartialDegraded"
    );
    // If already PartialDegraded, a subsequent fan I/O after TempProfile failure must NOT
    // commit a redundant mark_reconcile_partial_degraded() (only the fan cooling_gen commit).
    let rev_before_second_fan_io = ss.load().published_revision;
    let _ = lm.release_authorized(fan_lease.lease_id, &auth, clock.awake_now().as_nanos());
    let dur_err2 = exec.reconcile_expired_leases().unwrap_err();
    assert_eq!(dur_err2.code, ActionErrorCode::HardwareUnavailable);
    assert_eq!(
        ss.load().published_revision,
        rev_before_second_fan_io + 1,
        "fan I/O while already PartialDegraded must not emit a redundant PartialDegraded commit"
    );
    ss.commit_transition(|st| {
        st.applied.durability_unknown = false;
        *st.transition_status = TransitionStatus::Converged;
    });

    // is_exec_blocked blocks reconcile
    ss.commit_transition(|st| st.observed.lifecycle = LifecycleState::Suspending);
    assert_eq!(
        exec.reconcile_expired_leases().unwrap_err().code,
        ActionErrorCode::HardwareUnavailable
    );
    ss.commit_transition(|st| st.observed.lifecycle = LifecycleState::Running);

    // 3. Multi-pass reconcile_temp_profile_io_locked: pass 1 advances clock past TTL so pass 2 reverts to base
    {
        let clk = Arc::clone(&clock);
        *port.on_apply_temp.lock().unwrap() = Some(Box::new(move |_| {
            clk.advance_awake(Duration::from_millis(500));
            Ok(())
        }));
        let res = exec
            .reconcile_expired_leases()
            .expect("multi-pass reconcile");
        assert_eq!(res.as_deref(), Some("base"));
        *port.on_apply_temp.lock().unwrap() = None;
    }

    // 4. TempFanCurves reconcile error with degrade_on_error == true (237-238, 242)
    {
        ss.commit_transition(|st| *st.transition_status = TransitionStatus::Converged);
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempFanCurves,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(100),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"fan_profiles_json": "[]"}),
                },
                clock.awake_now().as_nanos(),
            )
            .expect("fan lease");
        // First reconcile applies the active TempFanCurves lease so applied_temp_fan_key is tracked.
        let _ = exec
            .reconcile_expired_leases()
            .expect("apply active fan lease");
        clock.advance_awake(Duration::from_millis(200));
        *port.on_domain.lock().unwrap() = Some(Box::new(|_| {
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "fan revert io fail",
            ))
        }));
        let err = exec.reconcile_expired_leases().unwrap_err();
        assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
        assert_eq!(
            ss.load().transition_status,
            TransitionStatus::PartialDegraded
        );
        *port.on_domain.lock().unwrap() = None;
    }

    // 5. Unbound executor reconcile_temp_profile_io_locked & reconcile_temp_fan_curves_io (120-132, 221-224)
    {
        let unbound_exec = ActionExecutor::new(
            Arc::clone(&ss),
            Arc::clone(&lm),
            Arc::clone(&arb),
            Arc::clone(&caps),
            Arc::clone(&bus),
            clock.clone() as Arc<dyn DeterministicClock>,
            false,
        );
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(100),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "unbound_t"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        assert_eq!(
            unbound_exec.reconcile_expired_leases().unwrap_err().code,
            ActionErrorCode::CapabilityUnavailable
        );
        let _ = lm.revoke_profile_bound(&LeaseResource::TempProfile);

        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempFanCurves,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(100),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"fan_profiles_json": "[]"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        assert_eq!(
            unbound_exec.reconcile_expired_leases().unwrap_err().code,
            ActionErrorCode::CapabilityUnavailable
        );
        clock.advance_awake(Duration::from_millis(200));
    }

    // 6. dispatch_set_active_profile paths:
    // (a) Overriding SessionBound TempProfile, apply_temp_profile fails with bump_unknown -> OutcomeUnknown (642-644)
    {
        let sess = make_session("s-act", "uid:1000", 1);
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::SessionBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: Some(sess.clone()),
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "override_p"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        let ss_cb = Arc::clone(&ss);
        *port.on_apply_temp.lock().unwrap() = Some(Box::new(move |_| {
            ss_cb.commit_transition(|st| st.mark_unknown_outcome());
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "ec wedged",
            ))
        }));
        let out = exec
            .execute(make_action_env(
                10,
                CoreCommand::SetActiveProfile {
                    profile_id: "new_base".into(),
                },
                auth.clone(),
                None,
                None,
            ))
            .outcome;
        assert!(matches!(out, ActionOutcome::OutcomeUnknown { .. }));

        // (b) Overriding TempProfile where apply_temp_profile sets mode_reapply_pending -> PartiallyApplied (699-706)
        let ss_cb2 = Arc::clone(&ss);
        *port.on_apply_temp.lock().unwrap() = Some(Box::new(move |_| {
            ss_cb2.commit_transition(|st| st.applied.mode_reapply_pending = true);
            Ok(())
        }));
        let out = exec
            .execute(make_action_env(
                11,
                CoreCommand::SetActiveProfile {
                    profile_id: "new_base2".into(),
                },
                auth.clone(),
                None,
                None,
            ))
            .outcome;
        assert!(matches!(out, ActionOutcome::PartiallyApplied { .. }));
        ss.commit_transition(|st| {
            st.applied.mode_reapply_pending = false;
            st.desired.active_profile_id = "base".into();
        });

        // (c) Overriding TempProfile where clock advances past TTL during apply_temp_profile and follow-up reconcile fails (686-690)
        let clk_cb = Arc::clone(&clock);
        *port.on_apply_temp.lock().unwrap() = Some(Box::new(move |_| {
            clk_cb.advance_awake(Duration::from_millis(10_000));
            Ok(())
        }));
        *port.on_clear_temp.lock().unwrap() = Some(Box::new(|| {
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "clear fail",
            ))
        }));
        let out = exec
            .execute(make_action_env(
                12,
                CoreCommand::SetActiveProfile {
                    profile_id: "new_base3".into(),
                },
                auth.clone(),
                None,
                None,
            ))
            .outcome;
        assert!(matches!(out, ActionOutcome::PartiallyApplied { .. }));
        *port.on_apply_temp.lock().unwrap() = None;
        *port.on_clear_temp.lock().unwrap() = None;
        let _ = lm.revoke_session(&sess);
    }

    // (d) No overriding lease (only profile-bound lease revoked), execute_domain_command fails -> restores revoked lease (750-753)
    {
        let h_pb = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "pb_temp"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        *port.on_domain.lock().unwrap() = Some(Box::new(|_| {
            Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "bad profile",
            ))
        }));
        let out = exec
            .execute(make_action_env(
                13,
                CoreCommand::SetActiveProfile {
                    profile_id: "bad".into(),
                },
                auth.clone(),
                None,
                None,
            ))
            .outcome;
        assert!(matches!(out, ActionOutcome::Rejected(_)));
        // Revoked profile-bound lease was restored
        let restored = lm
            .effective_lease(&LeaseResource::TempProfile, clock.awake_now().as_nanos())
            .expect("restored");
        assert_eq!(restored.lease_id, h_pb.lease_id);
        *port.on_domain.lock().unwrap() = None;
    }
}

#[test]
fn idempotency_sidecar_long_payload_mixed_outcomes_and_eviction() {
    let dir = TempDir::new().expect("tempdir");
    let sidecar = dir.path().join("idem.json");

    let ss = Arc::new(StateStore::new(StateSnapshot::default()));
    let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let _ = arb.claim_ownership();
    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let bus = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [4u8; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(HookPort::new(Arc::clone(&ss)));
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&ss),
        Arc::clone(&lm),
        Arc::clone(&arb),
        Arc::clone(&caps),
        Arc::clone(&bus),
        clock.clone() as Arc<dyn DeterministicClock>,
        false,
        port.clone(),
    )
    .with_idempotency_store(&sidecar)
    .expect("attach sidecar");
    exec.set_hardware_diagnostics(
        OwnershipState::Claimed(1),
        [(HardwareDomain::Ec, HardwareHealth::Healthy)],
    );
    ss.commit_transition(|st| st.observed.lifecycle = LifecycleState::Running);

    let auth = user_auth(1000, "uid:1000");

    // 1. Long payload (>64 bytes) hits Sha256::update multi-block loop (695-699)
    let long_id = "p".repeat(120);
    let out = exec
        .execute(make_action_env(
            1,
            CoreCommand::SetActiveProfile {
                profile_id: long_id,
            },
            auth.clone(),
            Some("resolved-key"),
            None,
        ))
        .outcome;
    assert!(matches!(out, ActionOutcome::Applied { .. }));

    // 2. Pin 63 OutcomeUnknown entries (hits persist_sidecar_excluding skipping resolved entry at line 234)
    let ss_cb = Arc::clone(&ss);
    *port.on_domain.lock().unwrap() = Some(Box::new(move |_| {
        ss_cb.commit_transition(|st| st.mark_unknown_outcome());
        Err(ActionError::retryable(
            ActionErrorCode::HardwareUnavailable,
            "ambiguous",
        ))
    }));
    for i in 0..(MAX_IDEMPOTENCY_PER_PRINCIPAL - 1) {
        let out = exec
            .execute(make_action_env(
                100 + i as u64,
                CoreCommand::SetActiveProfile {
                    profile_id: format!("unk-{i}"),
                },
                auth.clone(),
                Some(&format!("unk-key-{i}")),
                None,
            ))
            .outcome;
        assert!(matches!(out, ActionOutcome::OutcomeUnknown { .. }));
    }
    assert_eq!(
        exec.unresolved_idempotency_count(),
        MAX_IDEMPOTENCY_PER_PRINCIPAL - 1
    );

    // 3. One more request evicts the single resolved entry, emptying per_principal_order (line 404)
    *port.on_domain.lock().unwrap() = None;
    let out = exec
        .execute(make_action_env(
            500,
            CoreCommand::SetActiveProfile {
                profile_id: "evict-resolved".into(),
            },
            auth.clone(),
            Some("new-resolved"),
            None,
        ))
        .outcome;
    assert!(matches!(out, ActionOutcome::Applied { .. }));

    // 4. Reconcile one unresolved entry and verify count drops
    assert!(exec.reconcile_unresolved_idempotency("uid:1000", "unk-key-0"));
    assert_eq!(
        exec.unresolved_idempotency_count(),
        MAX_IDEMPOTENCY_PER_PRINCIPAL - 2
    );
}

#[test]
fn extra_edge_branches_tx_lease_dispatch_and_sidecar() {
    let dir = TempDir::new().expect("tempdir");

    // A. tx.rs:650 (StaleRev + ENOSPC during compensation)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("stale_rev_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = ProfileTxEngine::new(store, Arc::clone(&j));
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_compensate = Box::new(move |_, _, _| {
            j1.set_inject_enospc(true);
            CasOutcome::StaleRev { actual_rev: 7 }
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::NotApplied {
                reason: "fail".into(),
            }
        });
        assert!(rep.superseded);
        assert!(rep.durability_unknown);
    }

    // B. tx_superseded.rs:254-257 (reconcile_superseded append_durable_batch fails while !journal_blocked)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("sup_batch_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let step0_done = Arc::new(AtomicBool::new(false));
        let s0_flag = Arc::clone(&step0_done);
        let j_hook = Arc::clone(&j);
        let adv_holder: Arc<Mutex<Option<Arc<ProfileTxEngine>>>> = Arc::new(Mutex::new(None));
        let adv_h = Arc::clone(&adv_holder);
        let eng = Arc::new(
            ProfileTxEngine::new(store, Arc::clone(&j)).with_cancel_check(Arc::new(move || {
                if s0_flag.load(Ordering::Acquire) {
                    if let Some(ref e) = *adv_h.lock().unwrap() {
                        e.advance_profile_gen(9);
                    }
                    j_hook.set_inject_enospc(true);
                }
                false
            })),
        );
        *adv_holder.lock().unwrap() = Some(Arc::clone(&eng));
        let s0_done_w = Arc::clone(&step0_done);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            s0_done_w.store(true, Ordering::Release);
            Ok(())
        });
        let s1 = ScriptedStep::ok("r1", HardwareDomain::SysfsCpu);
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0), Box::new(s1)]), || {
            PersistOutcome::Durable
        });
        assert_eq!(rep.outcome, TxOutcome::Unknown);
        assert!(rep.superseded);
        assert!(rep.durability_unknown);
    }

    // C. tx_superseded.rs:304-305 (reconcile_superseded barrier ENOSPC after reconcile_with_winner)
    {
        let j = Arc::new(TxJournal::new(dir.path().join("sup_barrier_enospc.jsonl")));
        let store = Arc::new(StateStore::new(StateSnapshot::default()));
        let eng = Arc::new(ProfileTxEngine::new(store, Arc::clone(&j)));
        let e1 = Arc::clone(&eng);
        let j1 = Arc::clone(&j);
        let mut s0 = ScriptedStep::ok("r0", HardwareDomain::Ec);
        s0.on_readback = Box::new(move |_| {
            e1.advance_profile_gen(9);
            Ok(())
        });
        s0.on_reconcile = Box::new(move |_, _| {
            j1.set_inject_enospc(true);
            Ok(())
        });
        let rep = eng.execute(make_tx_req(1, vec![Box::new(s0)]), || {
            PersistOutcome::Durable
        });
        assert!(rep.superseded);
        assert!(rep.durability_unknown);
    }

    // D. lease.rs:631 & 649 (restore_removed_snapshots_at ExplicitOrProfileBound conflict & non-core quota full)
    {
        let lm = LeaseManager::new(LeaseQuotas {
            max_total_leases: 4,
            max_leases_per_principal: 1,
            core_reserved_slots: 1,
            max_ttl_ms: 10_000,
        });
        let u1 = user_auth(1000, "uid:1000");
        let h1 = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: u1.principal.clone(),
                    session: None,
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "p1"}),
                },
                1_000,
            )
            .unwrap();
        let snap1 = lm
            .release_authorized_with_snapshot(h1.lease_id, &u1, 1_000)
            .unwrap();
        // Acquire matching ExplicitOrProfileBound TempProfile -> hits conflict check (631)
        let h2 = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: u1.principal.clone(),
                    session: None,
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "p2"}),
                },
                1_000,
            )
            .unwrap();
        lm.restore_removed_snapshots_at(vec![snap1], Some(1_000));
        // Release h2, acquire Custom lease (fills max_leases_per_principal=1), try restoring h2 -> hits quota check (649)
        let snap2 = lm
            .release_authorized_with_snapshot(h2.lease_id, &u1, 1_000)
            .unwrap();
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::Custom("fill".into()),
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: u1.principal.clone(),
                    session: None,
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({}),
                },
                1_000,
            )
            .unwrap();
        lm.restore_removed_snapshots_at(vec![snap2], Some(1_000));
        assert!(lm
            .effective_lease(&LeaseResource::TempProfile, 1_000)
            .is_none());
    }

    // E. executor_dispatch.rs:96-98, 182-183, 204 (multi-pass pre_err, MAX_PASSES exhaustion, fan is_exec_blocked)
    {
        let ss = Arc::new(StateStore::new(StateSnapshot::default()));
        let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
        let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _ = arb.claim_ownership();
        let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
        let bus = Arc::new(EventBus::new());
        let clock = Arc::new(MockDeterministicClock::new(
            [5u8; 16],
            1_000_000_000,
            1_000_000_000,
            0,
        ));
        let port = Arc::new(HookPort::new(Arc::clone(&ss)));
        let exec = Arc::new(ActionExecutor::with_hardware_port(
            Arc::clone(&ss),
            Arc::clone(&lm),
            Arc::clone(&arb),
            caps,
            bus,
            clock.clone() as Arc<dyn DeterministicClock>,
            false,
            port.clone(),
        ));
        exec.set_hardware_diagnostics(
            OwnershipState::Claimed(1),
            [(HardwareDomain::Ec, HardwareHealth::Healthy)],
        );
        ss.commit_transition(|st| {
            st.observed.lifecycle = LifecycleState::Running;
            st.desired.base_profile_id = "base".into();
            st.desired.active_profile_id = "base".into();
            *st.transition_status = TransitionStatus::Converged;
        });
        let auth = user_auth(1000, "uid:1000");

        // 1. Pass 1 succeeds, toggles ReadOnlyPreview + advances clock -> pass 2 hits pre_err with applied_any.is_some() (96-98)
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(100),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "ro_p1"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        let ex_cb = Arc::clone(&exec);
        let clk_cb = Arc::clone(&clock);
        *port.on_apply_temp.lock().unwrap() = Some(Box::new(move |_| {
            clk_cb.advance_awake(Duration::from_millis(500));
            ex_cb.set_read_only_preview(true);
            Ok(())
        }));
        assert_eq!(
            exec.reconcile_expired_leases().unwrap_err().code,
            ActionErrorCode::ReadOnlyPreview
        );
        exec.set_read_only_preview(false);

        // 2. Exhaust MAX_PASSES (8) by upserting a new TempProfile on every apply_temp_profile (182-183)
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": "loop_0"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        let lm_cb = Arc::clone(&lm);
        let clk_cb2 = Arc::clone(&clock);
        let p_auth = auth.principal.clone();
        let mut iter = 1usize;
        *port.on_apply_temp.lock().unwrap() = Some(Box::new(move |_| {
            let next = format!("loop_{iter}");
            iter += 1;
            let _ = lm_cb.acquire(
                LeaseRequest {
                    resource: LeaseResource::TempProfile,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: p_auth.clone(),
                    session: None,
                    ttl_ms: Some(5_000),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"profile_id": next}),
                },
                clk_cb2.awake_now().as_nanos(),
            );
            Ok(())
        }));
        let err = exec
            .reconcile_expired_leases()
            .expect_err("max passes exhaustion must return retryable HardwareUnavailable");
        assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
        assert!(err.retryable);
        assert_eq!(
            ss.load().transition_status,
            TransitionStatus::PartialDegraded
        );
        *port.on_apply_temp.lock().unwrap() = None;

        // 3. TempFanCurves reconcile while is_exec_blocked (204)
        let _ = lm
            .acquire(
                LeaseRequest {
                    resource: LeaseResource::TempFanCurves,
                    scope: LeaseScope::ExplicitOrProfileBound,
                    priority: LeasePriority::User,
                    principal: auth.principal.clone(),
                    session: None,
                    ttl_ms: Some(100),
                    revoke_on_power_state_change: false,
                    is_active_console: false,
                    payload: json!({"fan_profiles_json": "[]"}),
                },
                clock.awake_now().as_nanos(),
            )
            .unwrap();
        clock.advance_awake(Duration::from_millis(200));
        ss.commit_transition(|st| st.observed.lifecycle = LifecycleState::Suspending);
        assert_eq!(
            exec.reconcile_expired_leases().unwrap_err().code,
            ActionErrorCode::HardwareUnavailable
        );
    }

    // F. idempotency.rs:279 (sidecar persist fails when parent dir is removed -> durability_unknown;
    //    works deterministically even under root/CAP_DAC_OVERRIDE and across Unix + Windows)
    {
        let ro_dir = dir.path().join("ro_sidecar");
        fs::create_dir(&ro_dir).unwrap();
        let sidecar = ro_dir.join("idem.json");
        let ss = Arc::new(StateStore::new(StateSnapshot::default()));
        let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
        let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _ = arb.claim_ownership();
        let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
        let bus = Arc::new(EventBus::new());
        let clock = Arc::new(MockDeterministicClock::new(
            [6u8; 16],
            1_000_000_000,
            1_000_000_000,
            0,
        ));
        let port = Arc::new(HookPort::new(Arc::clone(&ss)));
        let exec = ActionExecutor::with_hardware_port(
            Arc::clone(&ss),
            lm,
            arb,
            caps,
            bus,
            clock as Arc<dyn DeterministicClock>,
            false,
            port.clone(),
        )
        .with_idempotency_store(&sidecar)
        .expect("attach non-existent sidecar");
        exec.set_hardware_diagnostics(
            OwnershipState::Claimed(1),
            [(HardwareDomain::Ec, HardwareHealth::Healthy)],
        );
        ss.commit_transition(|st| st.observed.lifecycle = LifecycleState::Running);

        // Remove parent dir during dispatch (after UCC-09 pre-dispatch reserve_in_flight)
        // so post-IO commit_completed sidecar temp file creation fails deterministically.
        let ss_cb = Arc::clone(&ss);
        let ro_dir_cb = ro_dir.clone();
        *port.on_domain.lock().unwrap() = Some(Box::new(move |_| {
            fs::remove_dir_all(&ro_dir_cb).unwrap();
            fs::write(&ro_dir_cb, b"not-a-dir").unwrap();
            ss_cb.commit_transition(|st| st.mark_unknown_outcome());
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "ambiguous",
            ))
        }));
        let out = exec
            .execute(make_action_env(
                99,
                CoreCommand::SetActiveProfile {
                    profile_id: "ro_fail".into(),
                },
                user_auth(1000, "uid:1000"),
                Some("k-ro"),
                None,
            ))
            .outcome;
        assert!(matches!(out, ActionOutcome::OutcomeUnknown { .. }));
        assert!(ss.load().applied.durability_unknown);
    }
}
