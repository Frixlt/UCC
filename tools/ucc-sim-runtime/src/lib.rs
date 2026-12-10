// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-sim-runtime`: Deterministic Mode A Simulation Runtime for UCC v1.1+.
//!
//! Provides:
//! - [`SimClock`]: 3-axis deterministic clock (`AwakeInstant`, `BootTimestamp`, `CalendarTimestamp`)
//! - [`DeterministicScheduler`]: discrete-event queue on `BTreeMap` with canonical ordering
//!   `(t_ns, phase, microstep, source_id, seq)`, retro-event protection, and same-time microstep cap
//! - [`BackwardEulerSolver`]: pure-Rust deterministic ODE solver (`abs_tol = 1e-9`, `rel_tol = 1e-9`,
//!   `max_iters = 32`) backed by pure-Rust IEEE-754 `det_exp`/`det_ln`/`det_pow`
//! - [`WorldSnapshot`]: canonical schema v2 10-section snapshot (including `plant_state` & `replay_state`) with FIPS-180-4 SHA-256 digest and bit-exact
//!   `SimRuntime::snapshot()` / `SimRuntime::restore()`
//! - [`FaultEngine`]: causal fault injection at 4 points for 6 fault kinds
//! - [`SimExecutionPorts`] + M16 [`ProfileTxController`] / [`FanSafetyController`]

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

pub use ucc_safety_contract;

pub mod clock;
pub mod controller;
pub mod diff_runner;
pub mod fault;
pub mod m16_integration;
pub mod math;
pub mod mode_b;
pub mod mode_b_ipc;
pub mod plant;
pub mod ports;
pub mod runtime;
pub mod scheduler;
pub mod snapshot;
pub mod solver;
pub mod trace;

pub use clock::{AwakeInstant, BootTimestamp, CalendarTimestamp, ClockState, OpDeadline, SimClock};
pub use controller::{
    ControllerHealth, ControllerState, DegradedExitPath, FanSafetyController, JournalEntry,
    ProfileTxController, ProfileTxReport, ProfileTxStep, ResumeReconcileReport, SleepPrepareReport,
    ThermalSafetyState, TxDiagnostic, TxOutcome, WriteState,
};
pub use diff_runner::{
    compare_differential, DiffCohort, DifferentialReport, NormalizedOutcome, ScenarioDiffResult,
    ScenarioRunSummary, ScopedDiffAllowlistEntry,
};
pub use fault::{FaultEngine, FaultKind, FaultPoint, FaultRule, FaultState, FiredFault};
pub use m16_integration::{
    default_differential_allowlist, default_differential_scenarios,
    full_domain_differential_scenarios, normalize_m16_outcome, run_baseline_vs_m16_differential,
    run_mode_b_m16_concurrent, run_pinned_baseline_vs_m16_differential, run_verified_differential,
    DiffScenarioAction, DiffScenarioSpec, DifferentialProvenance, M16StandHarness,
    ObservedHardwareEffect, PinnedBaselineConfig, VerifiedDifferentialRun,
};
pub use math::{
    canonicalize_f64, det_exp, det_ln, det_pow, digest_to_hex, sha256, sha256_hex, DetRng,
    Sha256Hasher,
};
pub use mode_b::{run_mode_b_concurrent, ModeBConfig, ModeBReport};
#[cfg(unix)]
pub use mode_b_ipc::{
    run_mode_b_ipc_worker_from_env, run_mode_b_multiprocess_ipc, IpcInterleavingEvent,
    IpcInterleavingEventKind, ModeBProcessConfig, ModeBProcessReport, WorkerBehaviorMode,
};
pub use plant::{
    ActuatorChange, AdversarialPlantEnvelope, AdversarialProfile, PlantStepOutput,
    ThermalMarginReport, ThermalNode, ThermalPlantParams, TimestampedActuatorEvent,
    PLANT_SNAPSHOT_RESOURCE_KEY,
};
pub use ports::{
    AuthToken, CancelOutcome, CasOutcome, CommandPort, DispatchReject, DurableJournalRecord,
    EffectCommand, ExecutionOutcome, ExecutionState, HardwareState, LifecycleState, OpReceipt,
    OwnershipState, PendingOp, PersistOutcome, PersistenceState, ResourceKey, ResourceSlot,
    ResourceValue, SimExecutionPorts, WriteOrigin,
};
pub use runtime::{SimRuntime, DEFAULT_INITIAL_CALENDAR_NS};
pub use scheduler::{
    DeterministicScheduler, EventKey, RetroPolicy, SchedulerError, SchedulerState, SimEvent,
    SimEventPayload, SimPhase,
};
pub use snapshot::{
    CheckpointCompleteness, OracleState, SessionState, SnapshotInspection, WorldSnapshot,
    MAX_SNAPSHOT_JSON_BYTES, WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION, WORLD_SNAPSHOT_SCHEMA_VERSION,
};
pub use solver::{BackwardEulerSolver, InfraErrorReason, SolverError, Verdict};
pub use trace::{
    BlackBoxConfig, BlackBoxRingBuffer, SimTrace, SimTraceRecord, TraceGapKind, TraceGapRecord,
    TracePrivacyClass, BLACK_BOX_MAX_BYTES, MAX_SCENARIO_NAME_LEN, MAX_TRACE_JSON_BYTES,
    SIM_TRACE_SCHEMA_VERSION,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn build_standard_scenario(seed: u64) -> SimRuntime {
        let mut rt = SimRuntime::new(seed, "mode-a-thermal-tx-smoke");
        for step in 1..=20u64 {
            let t_ns = step * 100_000_000; // every 100 ms
            rt.schedule(
                t_ns,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::ThermalPlantStep {
                    dt_ns: 100_000_000,
                    power_w: 45.0,
                },
            )
            .unwrap();
            rt.schedule(
                t_ns,
                SimPhase::SensorSample,
                0,
                2,
                SimEventPayload::SensorSample,
            )
            .unwrap();
            if step % 5 == 0 {
                rt.schedule(
                    t_ns,
                    SimPhase::OracleAudit,
                    0,
                    3,
                    SimEventPayload::OracleAudit,
                )
                .unwrap();
            }
        }
        rt
    }

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn streaming_sha256_matches_one_shot_and_canonical_bytes() {
        let mut rt = build_standard_scenario(0x1234_5678);
        assert!(matches!(
            rt.run_until(500_000_000),
            Verdict::Inconclusive { .. }
        ));
        assert!(rt.oracle.audits_performed > 0);
        let snap = rt.snapshot();
        let bytes = snap.canonical_bytes().unwrap();
        assert_eq!(snap.digest_sha256(), sha256(&bytes));
    }

    #[test]
    fn det_math_accuracy_and_special_cases() {
        assert_eq!(det_exp(0.0), 1.0);
        assert_eq!(det_ln(1.0), 0.0);
        assert!((det_exp(1.0) - core::f64::consts::E).abs() < 1e-14);
        assert!((det_exp(-2.5) - (-2.5_f64).exp()).abs() < 1e-14);
        assert!((det_ln(core::f64::consts::E) - 1.0).abs() < 1e-14);
        assert!((det_ln(10.0) - core::f64::consts::LN_10).abs() < 1e-14);
        assert!((det_pow(2.0, 10.0) - 1024.0).abs() < 1e-11);
        assert!((det_pow(-2.0, 3.0) - (-8.0)).abs() < 1e-12);
        assert!(det_ln(-1.0).is_nan());
        assert!(det_exp(f64::NAN).is_nan());
        // Negative base with large even exponent (>= 2^53) must not saturate `as i64` to odd i64::MAX.
        assert_eq!(det_pow(-1.0, 9_007_199_254_740_992.0), 1.0);
        assert_eq!(det_pow(-1.0, 1e20), 1.0);
        assert_eq!(det_pow(-1.0, -1e20), 1.0);
    }

    #[test]
    fn bit_exact_reproducibility_two_runs_same_seed() {
        let mut rt1 = build_standard_scenario(0xDEAD_BEEF_CAFE_BABE);
        let mut rt2 = build_standard_scenario(0xDEAD_BEEF_CAFE_BABE);

        let v1 = rt1.run_until(2_000_000_000);
        let v2 = rt2.run_until(2_000_000_000);
        assert!(matches!(v1, Verdict::Inconclusive { .. }));
        assert_eq!(v1, v2);
        assert!(rt1.oracle.audits_performed > 0);

        let snap1 = rt1.snapshot();
        let snap2 = rt2.snapshot();
        assert_eq!(snap1.digest_sha256(), snap2.digest_sha256());
        assert_eq!(snap1.digest_sha256_hex(), snap2.digest_sha256_hex());

        // Different seed must produce a distinct digest.
        let mut rt3 = build_standard_scenario(0x1234_5678_9ABC_DEF0);
        assert!(matches!(
            rt3.run_until(2_000_000_000),
            Verdict::Inconclusive { .. }
        ));
        assert_ne!(snap1.digest_sha256(), rt3.snapshot().digest_sha256());
    }

    #[test]
    fn snapshot_restore_reproduces_identical_final_sha256_and_rolls_back_clock() {
        let mut continuous = build_standard_scenario(42);
        assert!(matches!(
            continuous.run_until(1_000_000_000),
            Verdict::Inconclusive { .. }
        ));
        let mid_snap = continuous.snapshot();
        let mid_awake = continuous.clock.awake_now();

        // Continue original runtime to the end (2.0s).
        assert!(matches!(
            continuous.run_until(2_000_000_000),
            Verdict::Inconclusive { .. }
        ));
        assert!(continuous.clock.awake_now() > mid_awake);
        let expected_final_digest = continuous.snapshot().digest_sha256();

        // Restore from midpoint snapshot (clock rolls back to mid_awake) and finish to 2.0s.
        let mut restored = SimRuntime::restore(&mid_snap);
        assert_eq!(restored.clock.awake_now(), mid_awake);
        assert_eq!(
            restored.snapshot().digest_sha256(),
            mid_snap.digest_sha256()
        );

        assert!(matches!(
            restored.run_until(2_000_000_000),
            Verdict::Inconclusive { .. }
        ));
        assert_eq!(restored.snapshot().digest_sha256(), expected_final_digest);
    }

    #[test]
    fn world_snapshot_json_roundtrip_after_solver_non_convergence() {
        let mut rt = SimRuntime::new(123, "solver-non-convergence-roundtrip");
        // Trigger SolverNonConvergence via invalid thermal RC parameters (r_th_base = 0.0 -> residual: None).
        rt.ports.hardware.r_th_base = 0.0;
        rt.schedule(
            100_000_000,
            SimPhase::PlantStep,
            0,
            1,
            SimEventPayload::ThermalPlantStep {
                dt_ns: 100_000_000,
                power_w: 45.0,
            },
        )
        .unwrap();

        let verdict = rt.run_until(200_000_000);
        assert!(matches!(
            verdict,
            Verdict::InfrastructureError {
                reason: InfraErrorReason::SolverNonConvergence { residual: None, .. }
            }
        ));

        let snap = rt.snapshot();
        let json_bytes = serde_json::to_vec(&snap).expect("WorldSnapshot must serialize to JSON");
        let decoded: WorldSnapshot =
            serde_json::from_slice(&json_bytes).expect("WorldSnapshot must deserialize from JSON");
        assert_eq!(decoded, snap);
        assert_eq!(decoded.digest_sha256(), snap.digest_sha256());
    }

    #[test]
    fn world_snapshot_canonicalizes_negative_zero_and_preserves_custom_solver() {
        let mut rt_pos = SimRuntime::new(777, "neg-zero-and-solver");
        let mut rt_neg = SimRuntime::new(777, "neg-zero-and-solver");

        let custom_solver = BackwardEulerSolver::new(1e-6, 1e-7, 16);
        rt_pos.solver = custom_solver;
        rt_neg.solver = BackwardEulerSolver::new(1e-6, 1e-7, 16);

        rt_pos.ports.hardware.cpu_temp_c = 0.0;
        rt_pos.ports.hardware.ambient_temp_c = 0.0;
        rt_neg.ports.hardware.cpu_temp_c = -0.0;
        rt_neg.ports.hardware.ambient_temp_c = -0.0;
        rt_neg.oracle.observed_max_temp_c = -0.0;

        rt_pos
            .schedule(
                100,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::ThermalPlantStep {
                    dt_ns: 100,
                    power_w: 0.0,
                },
            )
            .unwrap();
        rt_neg
            .schedule(
                100,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::ThermalPlantStep {
                    dt_ns: 100,
                    power_w: -0.0,
                },
            )
            .unwrap();
        rt_pos
            .schedule(
                200,
                SimPhase::HardwareEffect,
                0,
                2,
                SimEventPayload::EcThermalCheck {
                    threshold_c: 0.0,
                    override_duty: 100,
                },
            )
            .unwrap();
        rt_neg
            .schedule(
                200,
                SimPhase::HardwareEffect,
                0,
                2,
                SimEventPayload::EcThermalCheck {
                    threshold_c: -0.0,
                    override_duty: 100,
                },
            )
            .unwrap();

        let snap_pos = rt_pos.snapshot();
        let snap_neg = rt_neg.snapshot();
        assert_eq!(snap_pos.digest_sha256(), snap_neg.digest_sha256());

        let restored = SimRuntime::restore(&snap_neg);
        assert_eq!(restored.solver, custom_solver);
    }

    #[test]
    fn sim_clock_three_axes_suspend_reboot_and_restore() {
        let mut clock = SimClock::from_seed(7, DEFAULT_INITIAL_CALENDAR_NS);
        clock.advance_awake(500);
        assert_eq!(clock.awake_now(), AwakeInstant(500));
        assert_eq!(clock.boot_now().boot_ns, 500);

        let saved = clock.snapshot_state();

        // Suspend pauses awake but advances boot & calendar.
        clock.advance_suspend(10_000);
        assert_eq!(clock.awake_now(), AwakeInstant(500));
        assert_eq!(clock.boot_now().boot_ns, 10_500);

        let boot_lease = OpDeadline::Boot(BootTimestamp::new(clock.boot_id(), 20_000));
        assert!(!clock.is_expired(&boot_lease));

        // Reboot changes boot_id -> boot lease expires immediately (B-3).
        clock.reboot([0xAA; 16], 1_000_000);
        assert_eq!(clock.awake_now(), AwakeInstant(0));
        assert_eq!(clock.boot_now().boot_ns, 0);
        assert!(clock.is_expired(&boot_lease));

        // Exact rollback via restore_state.
        clock.restore_state(saved);
        assert_eq!(clock.awake_now(), AwakeInstant(500));
        assert_eq!(clock.boot_now().boot_ns, 500);
    }

    #[test]
    fn scheduler_canonical_order_retro_events_and_microstep_limit() {
        let mut clock = SimClock::from_seed(1, 0);
        let mut sched = DeterministicScheduler::new(3, RetroPolicy::Reject);

        // Insert out of order across phases/microsteps/sources.
        sched
            .schedule(
                100,
                SimPhase::OracleAudit,
                0,
                1,
                SimEventPayload::OracleAudit,
            )
            .unwrap();
        sched
            .schedule(
                100,
                SimPhase::Controller,
                1,
                2,
                SimEventPayload::SensorSample,
            )
            .unwrap();
        sched
            .schedule(
                100,
                SimPhase::Controller,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .unwrap();

        let e1 = sched.pop_next(&mut clock).unwrap().unwrap();
        assert_eq!(e1.key.phase, SimPhase::Controller);
        assert_eq!(e1.key.microstep, 0);

        // Retro-event in earlier/closed phase at same timestamp must be rejected.
        let retro = sched.schedule(
            100,
            SimPhase::ExternalInput,
            0,
            9,
            SimEventPayload::SensorSample,
        );
        assert!(matches!(retro, Err(SchedulerError::RetroEvent { .. })));

        // Switching to RescheduleNextTick moves retro-event to frontier + tick_ns.
        sched.set_retro_policy(RetroPolicy::RescheduleNextTick { tick_ns: 50 });
        let rescheduled = sched
            .schedule(
                100,
                SimPhase::ExternalInput,
                0,
                9,
                SimEventPayload::SensorSample,
            )
            .unwrap();
        assert_eq!(rescheduled.t_ns, 150);

        // Trigger same-time microstep limit (> 3 events at t_ns=100).
        sched
            .schedule(
                100,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .unwrap();
        sched
            .schedule(
                100,
                SimPhase::SensorSample,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .unwrap();
        let _ = sched.pop_next(&mut clock).unwrap(); // count = 1
        let _ = sched.pop_next(&mut clock).unwrap(); // count = 2
        let _ = sched.pop_next(&mut clock).unwrap(); // count = 3
        let overflow = sched.pop_next(&mut clock); // count = 4 > limit 3
        assert!(matches!(
            overflow,
            Err(Verdict::InfrastructureError {
                reason: InfraErrorReason::SameTimeMicrostepLimitExceeded {
                    t_ns: 100,
                    limit: 3
                }
            })
        ));
    }

    #[test]
    fn solver_non_convergence_on_nan_inf_and_max_iters() {
        let solver = BackwardEulerSolver::default();

        // NaN input -> residual: None
        let nan_err = solver.step_scalar(0.1, f64::NAN, 0.1, |_t, y| -y, |_t, _y| -1.0);
        assert!(matches!(
            nan_err,
            Err(SolverError::SolverNonConvergence { residual: None, .. })
        ));

        // Non-finite RHS -> residual: None
        let inf_err = solver.step_scalar(0.1, 1.0, 0.1, |_t, _y| f64::INFINITY, |_t, _y| 0.0);
        assert!(matches!(
            inf_err,
            Err(SolverError::SolverNonConvergence { residual: None, .. })
        ));

        // Singular Jacobian: 1 - dt * df/dy == 0 when dt = 1.0, df/dy = 1.0 -> finite residual
        let singular_err = solver.step_scalar(1.0, 1.0, 1.0, |_t, y| y + 5.0, |_t, _y| 1.0);
        assert!(matches!(
            singular_err,
            Err(SolverError::SolverNonConvergence {
                residual: Some(_),
                ..
            })
        ));

        // Exceeds max_iters (oscillating/wrong derivative so Newton cannot converge in 4 steps)
        let tight = BackwardEulerSolver::new(1e-12, 1e-12, 4);
        let non_conv = tight.step_scalar(1.0, 10.0, 1.0, |_t, y| -0.5 * y + 1.0, |_t, _y| 0.49);
        assert!(matches!(
            non_conv,
            Err(SolverError::SolverNonConvergence {
                residual: Some(_),
                ..
            })
        ));
        let verdict: Verdict = non_conv.unwrap_err().into();
        assert!(matches!(
            verdict,
            Verdict::InfrastructureError {
                reason: InfraErrorReason::SolverNonConvergence {
                    residual: Some(_),
                    ..
                }
            }
        ));
    }

    #[test]
    fn fault_engine_outcome_unknown_triggers_lifo_compensation_and_rollback() {
        let mut rt = SimRuntime::new(99, "outcome-unknown-rollback");
        // Inject OutcomeUnknown on second step (cpu_tdp_0) after effect before ack.
        rt.faults.add_rule(
            Some("cpu_tdp_0".to_owned()),
            FaultPoint::AfterEffectBeforeAck,
            FaultKind::OutcomeUnknown,
            Some(1),
        );

        let steps = vec![
            ProfileTxStep {
                resource: ResourceKey::OdmProfile,
                target_value: ResourceValue::Int(2),
            },
            ProfileTxStep {
                resource: ResourceKey::CpuTdp(0),
                target_value: ResourceValue::Int(65),
            },
        ];
        let deadline = OpDeadline::Awake(AwakeInstant(1_000_000_000));
        let report = rt.execute_profile_tx(&steps, deadline);

        // Both step 0 (ConfirmedApplied) and step 1 (OutcomeUnknown) compensated back to baseline.
        assert_eq!(report.outcome, TxOutcome::RolledBack);
        assert_eq!(report.entries[0].state, WriteState::Compensated);
        assert_eq!(report.entries[1].state, WriteState::Compensated);
        assert_eq!(
            rt.ports
                .read_resource(&ResourceKey::OdmProfile)
                .unwrap()
                .value,
            ResourceValue::Int(0)
        );
        assert_eq!(
            rt.ports
                .read_resource(&ResourceKey::CpuTdp(0))
                .unwrap()
                .value,
            ResourceValue::Int(35)
        );
        assert_eq!(rt.controller.state.health, ControllerHealth::Healthy);
    }

    #[test]
    fn fault_engine_ec_thermal_override_causes_compensation_conflict_and_blocks_auto_reconcile() {
        let mut rt = SimRuntime::new(100, "ec-thermal-override-conflict");

        // Step 0 sets fan_duty_0 = 50 (succeeds).
        // Step 1 fails with Timeout before start, triggering LIFO compensation of fan_duty_0.
        // During compensation of fan_duty_0, EC injects thermal override = 100!
        rt.faults.add_rule(
            Some("cpu_tdp_0".to_owned()),
            FaultPoint::BeforeStart,
            FaultKind::Timeout,
            Some(1),
        );
        rt.faults.add_rule(
            Some("fan_duty_0".to_owned()),
            FaultPoint::AfterStartBeforeEffect,
            FaultKind::EcThermalOverride {
                override_value: 100,
            },
            Some(1),
        );

        // First apply fan_duty_0 = 50, then cpu_tdp_0 = 80 (which times out before start).
        // Note: fan_duty_0's normal write fires the AfterStartBeforeEffect EC override rule,
        // leaving fan_duty_0 = 100 (EcAutonomous) while controller sees OutcomeUnknown -> CAS sees
        // observed(100) != target(50) && != baseline(30) -> CompensationConflict (0 writes)!
        let steps = vec![
            ProfileTxStep {
                resource: ResourceKey::FanDuty(0),
                target_value: ResourceValue::Int(50),
            },
            ProfileTxStep {
                resource: ResourceKey::CpuTdp(0),
                target_value: ResourceValue::Int(80),
            },
        ];
        let deadline = OpDeadline::Awake(AwakeInstant(1_000_000_000));
        let report = rt.execute_profile_tx(&steps, deadline);

        assert_eq!(report.outcome, TxOutcome::PartiallyApplied);
        assert_eq!(report.entries[0].state, WriteState::CompensationConflict);
        // Hardware retains EC thermal override value 100 (0 compensating writes!).
        assert_eq!(
            rt.ports
                .read_resource(&ResourceKey::FanDuty(0))
                .unwrap()
                .value,
            ResourceValue::Int(100)
        );
        assert_eq!(
            rt.controller.state.health,
            ControllerHealth::Degraded {
                mode_reapply_pending: true,
                has_compensation_conflict: true,
            }
        );

        // Exit path 1 (auto-reconcile) MUST be blocked while CompensationConflict is active.
        let auth = AuthToken {
            principal: "reconciler".to_owned(),
            owner_generation: rt.ports.current_generation(),
            authorized: true,
        };
        let auto_res = rt.controller.exit_degraded_reconcile(
            &auth,
            deadline,
            &mut rt.ports,
            &rt.clock,
            &mut rt.faults,
        );
        assert!(auto_res.is_err());

        // Exit path 3 (Abort / ResetToSafeAuto) restores safe triad -> Healthy.
        let health = rt
            .controller
            .exit_degraded_abort_safe_auto(&mut rt.ports, false);
        assert_eq!(health, ControllerHealth::Healthy);
        assert_eq!(
            rt.ports.read_resource(&ResourceKey::FanMode).unwrap().value,
            ResourceValue::Text("auto".to_owned())
        );
        assert_eq!(
            rt.ports.read_resource(&ResourceKey::Pwup).unwrap().value,
            ResourceValue::Bool(false)
        );
    }

    #[test]
    fn prepare_for_sleep_and_resume_reconciliation_lifecycle() {
        let mut rt = SimRuntime::new(55, "suspend-resume");
        rt.controller.state.thermal_state = ThermalSafetyState::ManualArmed;
        let lease_dl = OpDeadline::Boot(BootTimestamp::new(rt.clock.boot_id(), 5_000));
        rt.controller
            .state
            .active_boot_leases
            .insert("temp-boost".to_owned(), lease_dl);

        let sleep_rep = FanSafetyController::prepare_for_sleep(&mut rt.controller, &mut rt.ports);
        assert_eq!(sleep_rep.lifecycle, LifecycleState::Suspended);
        assert!(matches!(sleep_rep.ownership, OwnershipState::Fenced(_)));
        assert_eq!(
            rt.controller.state.thermal_state,
            ThermalSafetyState::AutoVerified
        );

        // Sleep for 10_000 ns on Boot axis (expiring the 5_000 ns Boot lease).
        rt.clock.advance_suspend(10_000);
        let resume_rep = FanSafetyController::resume_reconciliation(
            &mut rt.controller,
            &mut rt.ports,
            &rt.clock,
        );
        assert_eq!(resume_rep.expired_boot_leases, 1);
        assert_eq!(resume_rep.lifecycle, LifecycleState::Running);
        assert_eq!(resume_rep.ownership, OwnershipState::Claimed(2));
        assert_eq!(resume_rep.thermal_state, ThermalSafetyState::AutoVerified);
    }

    #[test]
    fn fault_engine_enospc_and_torn_tail_durability_tracking() {
        let mut rt = SimRuntime::new(77, "durability-faults");
        rt.faults.add_rule(
            Some("odm_profile".to_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::TornTail,
            Some(1),
        );
        rt.faults.add_rule(
            Some("cpu_tdp_0".to_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::Enospc,
            Some(1),
        );

        let auth = AuthToken {
            principal: "ucc-sim-client".to_owned(),
            owner_generation: rt.ports.current_generation(),
            authorized: true,
        };
        let dl = OpDeadline::Awake(AwakeInstant(1_000_000));

        let r1 = rt
            .ports
            .dispatch(
                EffectCommand {
                    tx_id: 1,
                    resource: ResourceKey::OdmProfile,
                    target_value: ResourceValue::Int(1),
                    deadline: dl,
                    origin: WriteOrigin::Normal(1),
                    lane: "profile".to_owned(),
                },
                &auth,
            )
            .unwrap();
        let (exec1, persist1) = rt.ports.execute_op(r1.op_id, &rt.clock, &mut rt.faults);
        assert!(matches!(exec1, ExecutionOutcome::ConfirmedApplied { .. }));
        assert_eq!(persist1, PersistOutcome::AppliedDurabilityUnknown);
        assert!(rt.ports.persistence.journal_corrupted);
        assert_eq!(rt.ports.persistence.torn_tail_hits, 1);

        let r2 = rt
            .ports
            .dispatch(
                EffectCommand {
                    tx_id: 2,
                    resource: ResourceKey::CpuTdp(0),
                    target_value: ResourceValue::Int(45),
                    deadline: dl,
                    origin: WriteOrigin::Normal(2),
                    lane: "profile".to_owned(),
                },
                &auth,
            )
            .unwrap();
        let (_exec2, persist2) = rt.ports.execute_op(r2.op_id, &rt.clock, &mut rt.faults);
        assert_eq!(persist2, PersistOutcome::AppliedDurabilityUnknown);
        assert_eq!(rt.ports.persistence.enospc_hits, 1);
    }

    #[test]
    fn adversarial_plant_world_snapshot_restore_is_bit_exact() {
        let mut rt = SimRuntime::new(2026, "adversarial-plant-checkpoint");
        rt.plant
            .apply_profile(AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: 40.0,
            });
        rt.plant
            .apply_profile(AdversarialProfile::DustCloggedHeatsink {
                resistance_multiplier: 1.5,
            });

        let events_first_half = vec![
            TimestampedActuatorEvent {
                boot_ns: 250_000_000,
                change: ActuatorChange::CpuPowerW(95.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 500_000_000,
                change: ActuatorChange::GpuPowerW(110.0),
            },
        ];
        let out1 = rt
            .step_adversarial_plant(0, 1_000_000_000, &events_first_half)
            .unwrap();
        assert_eq!(out1.substeps_executed, 3);

        let mid_snap = rt.snapshot();
        let mid_digest = mid_snap.digest_sha256();

        let events_second_half = vec![
            TimestampedActuatorEvent {
                boot_ns: 1_400_000_000,
                change: ActuatorChange::FanDutyPct(100),
            },
            TimestampedActuatorEvent {
                boot_ns: 1_700_000_000,
                change: ActuatorChange::ApplyProfile(AdversarialProfile::PumpFailure),
            },
        ];
        let out_cont = rt
            .step_adversarial_plant(1_000_000_000, 2_000_000_000, &events_second_half)
            .unwrap();
        let expected_final_digest = rt.snapshot().digest_sha256();

        let mut restored = SimRuntime::restore(&mid_snap);
        assert_eq!(restored.snapshot().digest_sha256(), mid_digest);

        // Re-check before second half: restored.plant matches mid_snap plant.
        let restored_out = restored
            .step_adversarial_plant(1_000_000_000, 2_000_000_000, &events_second_half)
            .unwrap();
        assert_eq!(restored_out, out_cont);
        assert_eq!(restored.snapshot().digest_sha256(), expected_final_digest);
    }

    #[test]
    fn sim_runtime_adversarial_plant_and_four_way_oracle_end_to_end() {
        use ucc_safety_contract::{
            DeadmanBudget, DeadmanObservation, DeadmanState, FourWayOracle, OracleTrace,
            PlantSample, TraceMetadata, Verdict as OracleVerdict,
            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP, INV_TIME_DEADMAN_THERMAL_MARGIN,
        };

        let oracle = FourWayOracle::default();

        // 1. Clean scenario: moderate load with active fan -> Verdict::Pass
        let mut clean_rt = SimRuntime::new(202_601, "e2e-clean-plant-oracle");
        clean_rt.plant.cpu_power_w = 55.0;
        clean_rt.plant.gpu_power_w = 45.0;
        clean_rt.plant.fan_duty_pct = 85;

        let mut clean_samples = Vec::new();
        for step in 0..8u64 {
            let t0 = step * 250_000_000;
            let t1 = (step + 1) * 250_000_000;
            let out = clean_rt.step_adversarial_plant(t0, t1, &[]).unwrap();
            clean_samples.push(PlantSample {
                timestamp_ns: t1,
                cpu_temp_c: Some(out.cpu_temp_c),
                gpu_temp_c: Some(out.gpu_temp_c),
                fan_manual_mode: true,
                fan_duty_pct: Some(clean_rt.plant.effective_fan_duty_pct()),
                pump_voltage: None,
                thermal_safety_fallback_active: false,
            });
        }
        let clean_margin = clean_rt
            .evaluate_thermal_margin(15.0, 1.5, 2.0, 105.0, 95.0, 0.25, 60.0)
            .unwrap();
        assert!(clean_margin.satisfied);

        let clean_trace = OracleTrace {
            samples: clean_samples,
            deadman_observations: vec![DeadmanObservation {
                timestamp_ns: 0,
                manual_fan_requested_or_active: true,
                deadman_state: DeadmanState::Armed {
                    lease_remaining_ms: 15_000,
                },
                budget: Some(DeadmanBudget {
                    t_deadman_ms: 15_000,
                    latency_to_safe_ms: 1_500,
                    uncertainty_ms: 2_000,
                    thermal_margin_ms: (clean_margin.thermal_margin_s * 1_000.0) as u64,
                }),
            }],
            metadata: TraceMetadata {
                platform_supported: true,
                positive_witnesses: 1,
                clock_sync_verified: true,
                gaps: Vec::new(),
            },
            ..OracleTrace::default()
        };
        let clean_report = oracle.evaluate(&clean_trace);
        assert_eq!(clean_report.verdict, OracleVerdict::Pass);

        // 2. Seeded safety bug scenario: FanStuckZero + WorstCaseAmbient + SuddenLoadStep
        //    under manual fan mode -> FourWayOracle catches safety violations!
        let mut buggy_rt = SimRuntime::new(202_602, "e2e-seeded-thermal-bug");
        buggy_rt.plant.cpu_temp_c = 82.0;
        buggy_rt.plant.gpu_temp_c = 76.0;
        buggy_rt.plant.heatsink_temp_c = 68.0;
        buggy_rt
            .plant
            .apply_profile(AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: 42.0,
            });
        buggy_rt
            .plant
            .apply_profile(AdversarialProfile::FanStuckZero);

        let events = vec![TimestampedActuatorEvent {
            boot_ns: 500_000_000,
            change: ActuatorChange::ApplyProfile(AdversarialProfile::SuddenLoadStep {
                cpu_power_w: 145.0,
                gpu_power_w: 150.0,
            }),
        }];
        let out = buggy_rt
            .step_adversarial_plant(0, 5_000_000_000, &events)
            .unwrap();
        let buggy_margin = buggy_rt
            .evaluate_thermal_margin(15.0, 1.5, 2.0, 105.0, 95.0, 0.1, 60.0)
            .unwrap();
        assert!(!buggy_margin.satisfied);

        let buggy_trace = OracleTrace {
            samples: vec![PlantSample {
                timestamp_ns: 5_000_000_000,
                cpu_temp_c: Some(out.cpu_temp_c),
                gpu_temp_c: Some(out.gpu_temp_c),
                fan_manual_mode: true,
                fan_duty_pct: Some(buggy_rt.plant.effective_fan_duty_pct()),
                pump_voltage: None,
                thermal_safety_fallback_active: false,
            }],
            deadman_observations: vec![DeadmanObservation {
                timestamp_ns: 5_000_000_000,
                manual_fan_requested_or_active: true,
                deadman_state: DeadmanState::Armed {
                    lease_remaining_ms: 14_000,
                },
                budget: Some(DeadmanBudget {
                    t_deadman_ms: 15_000,
                    latency_to_safe_ms: 1_500,
                    uncertainty_ms: 2_000,
                    thermal_margin_ms: (buggy_margin.thermal_margin_s * 1_000.0) as u64,
                }),
            }],
            metadata: TraceMetadata {
                platform_supported: true,
                positive_witnesses: 1,
                clock_sync_verified: true,
                gaps: Vec::new(),
            },
            ..OracleTrace::default()
        };
        let buggy_report = oracle.evaluate(&buggy_trace);
        assert_eq!(buggy_report.verdict, OracleVerdict::Violation);
        assert!(
            buggy_report.outcomes.values().any(|o| {
                o.verdict == OracleVerdict::Violation
                    && (o.invariant_id.as_str() == INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP
                        || o.invariant_id.as_str() == INV_TIME_DEADMAN_THERMAL_MARGIN)
            }),
            "expected thermal/fan safety violation, got: {:?}",
            buggy_report.outcomes
        );
    }

    #[test]
    fn corrupted_embedded_plant_snapshot_fails_closed() {
        let rt = SimRuntime::new(404, "corrupt-plant-snap");
        let mut snap = rt.snapshot();
        snap.hardware_state.resources.insert(
            ResourceKey::Custom(PLANT_SNAPSHOT_RESOURCE_KEY.to_owned()),
            ResourceSlot {
                value: ResourceValue::Text("{not-valid-json".to_owned()),
                rev: 1,
                last_origin: WriteOrigin::Initial,
                cas_supported: false,
                thermal_override_active: false,
            },
        );
        assert!(SimRuntime::try_restore(&snap).is_err());
        let restored = SimRuntime::restore(&snap);
        assert!(matches!(
            restored.oracle.verdict,
            Verdict::InfrastructureError { .. }
        ));
    }

    #[test]
    fn step_adversarial_plant_preserves_existing_violation_dominance() {
        let mut rt = SimRuntime::new(7, "violation-dominance");
        rt.oracle.verdict = Verdict::Violation {
            reasons: vec!["seeded thermal ceiling violation".to_owned()],
        };
        let err = rt.step_adversarial_plant(200, 100, &[]).unwrap_err();
        assert!(matches!(err, Verdict::InfrastructureError { .. }));
        assert!(
            matches!(rt.oracle.verdict, Verdict::Violation { .. }),
            "Violation must dominate InfrastructureError (C11)"
        );
    }
    #[test]
    fn phase3_backlog_schema_version_nan_audit_durability_resume_and_cas() {
        // 1. try_restore rejects mismatched schema_version fail-closed.
        let rt = SimRuntime::new(42, "backlog-check");
        let mut snap = rt.snapshot();
        snap.schema_version = WORLD_SNAPSHOT_SCHEMA_VERSION + 1;
        assert!(SimRuntime::try_restore(&snap).is_err());

        // 2. OracleAudit catches NaN CPU temperature as Violation.
        let mut rt_nan = SimRuntime::new(43, "nan-audit");
        rt_nan.ports.hardware.cpu_temp_c = f64::NAN;
        rt_nan
            .schedule(
                1_000,
                SimPhase::OracleAudit,
                0,
                1,
                SimEventPayload::OracleAudit,
            )
            .unwrap();
        let v = rt_nan.run_until(2_000);
        assert!(matches!(v, Verdict::Violation { .. }));

        // 3. exit_degraded_resume_verify rejects unsafe temperature or deadman_tripped.
        let mut ctrl = ProfileTxController::new();
        ctrl.state.health = ControllerHealth::Degraded {
            has_compensation_conflict: false,
            mode_reapply_pending: false,
        };
        let mut ports = SimExecutionPorts::default();
        ports.hardware.cpu_temp_c = 96.0;
        assert!(ctrl.exit_degraded_resume_verify(&mut ports).is_err());
        ports.hardware.cpu_temp_c = 55.0;
        ports.hardware.deadman_tripped = true;
        assert!(ctrl.exit_degraded_resume_verify(&mut ports).is_err());
        ports.hardware.deadman_tripped = false;
        assert_eq!(
            ctrl.exit_degraded_resume_verify(&mut ports).unwrap(),
            ControllerHealth::Healthy
        );

        // 4. prepare_for_sleep clears thermal_override_active on FanMode.
        ports
            .hardware
            .resources
            .get_mut(&ResourceKey::FanMode)
            .expect("FanMode slot must exist")
            .thermal_override_active = true;
        let sleep_report = FanSafetyController::prepare_for_sleep(&mut ctrl, &mut ports);
        assert_eq!(sleep_report.lifecycle, LifecycleState::Suspended);
        assert!(
            !ports
                .hardware
                .resources
                .get(&ResourceKey::FanMode)
                .unwrap()
                .thermal_override_active
        );

        // 5. compare_and_compensate returns StaleRev on Compensation / SafeReset and Conflict on AfterEffectBeforeAck EcThermalOverride.
        let clock = SimClock::from_seed(7, DEFAULT_INITIAL_CALENDAR_NS);
        let mut faults = FaultEngine::new();
        let mut ports2 = SimExecutionPorts::default();
        let slot = ports2
            .hardware
            .resources
            .get_mut(&ResourceKey::FanDuty(0))
            .unwrap();
        slot.value = ResourceValue::Int(80);
        slot.rev = 5;
        slot.last_origin = WriteOrigin::SafeReset;
        let cas_sr = ports2.compare_and_compensate(
            1,
            &ResourceKey::FanDuty(0),
            3,
            &ResourceValue::Int(80),
            &ResourceValue::Int(40),
            &clock,
            &mut faults,
        );
        assert!(matches!(cas_sr, CasOutcome::StaleRev { actual_rev: 5 }));

        let slot = ports2
            .hardware
            .resources
            .get_mut(&ResourceKey::FanDuty(0))
            .unwrap();
        slot.last_origin = WriteOrigin::Normal(1);
        faults.add_rule(
            Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
            FaultPoint::AfterEffectBeforeAck,
            FaultKind::EcThermalOverride {
                override_value: 100,
            },
            Some(1),
        );
        let cas_conflict = ports2.compare_and_compensate(
            1,
            &ResourceKey::FanDuty(0),
            5,
            &ResourceValue::Int(80),
            &ResourceValue::Int(40),
            &clock,
            &mut faults,
        );
        assert_eq!(
            cas_conflict,
            CasOutcome::Conflict {
                observed: ResourceValue::Int(100)
            }
        );
    }

    #[test]
    fn phase3_wave_c_durability_unknown_override_conflict_and_nan_black_box_json() {
        let mut rt = SimRuntime::new(901, "wave-c-backlog");
        rt.configure_black_box(BlackBoxConfig::enabled(8192, false));
        rt.ports.hardware.cpu_temp_c = f64::NAN;
        rt.schedule(
            1_000,
            SimPhase::OracleAudit,
            0,
            1,
            SimEventPayload::OracleAudit,
        )
        .unwrap();
        let _ = rt.run_until(2_000);
        let exported = rt.black_box.export_trace("nan-audit");
        assert_eq!(exported.records.len(), 1);
        let parsed: serde_json::Value =
            serde_json::from_str(&exported.records[0].payload_json).expect("valid RFC8259 JSON");
        assert!(parsed["cpu_temp_c"].is_null());

        // WorldSnapshot digest distinguishes NaN vs +Inf and round-trips cleanly.
        let mut rt_inf = SimRuntime::new(901, "wave-c-backlog");
        rt_inf.ports.hardware.cpu_temp_c = f64::INFINITY;
        let snap_nan = rt.snapshot();
        let snap_inf = rt_inf.snapshot();
        assert_ne!(snap_nan.digest_sha256(), snap_inf.digest_sha256());
        let rt_bytes = snap_nan.canonical_bytes().unwrap();
        let decoded: WorldSnapshot = serde_json::from_slice(&rt_bytes).expect("round-trip NaN");
        assert!(decoded.hardware_state.cpu_temp_c.is_nan());

        // AppliedDurabilityUnknown via execute_tx enters Degraded and exit_degraded_reconcile fails if still Degraded.
        let mut ports = SimExecutionPorts::new(4);
        let mut ctrl = ProfileTxController::new();
        let clock = SimClock::new([0x77; 16], 1_000_000, 1_000_000, 1_767_225_600_000_000_000);
        let mut faults = FaultEngine::default();
        faults.add_rule(
            Some("fan_duty_0".to_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::Enospc,
            Some(1),
        );
        let auth = AuthToken {
            principal: "test".to_owned(),
            owner_generation: ports.current_generation(),
            authorized: true,
        };
        let rep = ctrl.execute_tx(
            &[ProfileTxStep {
                resource: ResourceKey::FanDuty(0),
                target_value: ResourceValue::Int(55),
            }],
            &auth,
            OpDeadline::Awake(AwakeInstant(5_000_000_000)),
            &mut ports,
            &clock,
            &mut faults,
        );
        assert_eq!(rep.outcome, TxOutcome::Committed);
        assert!(matches!(
            ctrl.state.health,
            ControllerHealth::Degraded {
                has_compensation_conflict: false,
                ..
            }
        ));

        // Directly exercise exit_degraded_reconcile while has_compensation_conflict == false:
        // a second AfterAckBeforeDurability Enospc must return Err (not Ok(Degraded)).
        faults.add_rule(
            Some("fan_duty_0".to_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::Enospc,
            Some(1),
        );
        let rec_err = ctrl
            .exit_degraded_reconcile(
                &auth,
                OpDeadline::Awake(AwakeInstant(5_500_000_000)),
                &mut ports,
                &clock,
                &mut faults,
            )
            .expect_err("reconcile with AppliedDurabilityUnknown must not return Ok(Degraded)");
        assert!(rec_err.contains("reconcile did not restore Healthy state"));

        // WorldSnapshot round-trip with non-finite AdversarialPlantEnvelope nominal_power_w & nominal_ambient_temp_c.
        let mut rt_plant_nan = SimRuntime::new(902, "plant-nan-opt");
        rt_plant_nan.plant.cpu_power_w = f64::NAN;
        rt_plant_nan
            .plant
            .apply_profile(AdversarialProfile::SuddenLoadStep {
                cpu_power_w: 100.0,
                gpu_power_w: 100.0,
            });
        let snap_plant = rt_plant_nan.snapshot();
        // WorldSnapshot JSON serialization must not panic on non-finite nominal_power_w,
        // while try_restore() must fail closed via plant.validate_state().
        assert!(serde_json::to_vec(&snap_plant).is_ok());
        assert!(SimRuntime::try_restore(&snap_plant).is_err());

        // AfterAckBeforeDurability EcThermalOverride must latch has_compensation_conflict=true.
        let mut faults2 = FaultEngine::default();
        faults2.add_rule(
            Some("fan_duty_0".to_owned()),
            FaultPoint::AfterAckBeforeDurability,
            FaultKind::EcThermalOverride {
                override_value: 100,
            },
            Some(1),
        );
        let _ = ctrl.execute_tx(
            &[ProfileTxStep {
                resource: ResourceKey::FanDuty(0),
                target_value: ResourceValue::Int(50),
            }],
            &auth,
            OpDeadline::Awake(AwakeInstant(5_000_000_000)),
            &mut ports,
            &clock,
            &mut faults2,
        );
        assert!(matches!(
            ctrl.state.health,
            ControllerHealth::Degraded {
                has_compensation_conflict: true,
                ..
            }
        ));
        assert!(ctrl
            .exit_degraded_reconcile(
                &auth,
                OpDeadline::Awake(AwakeInstant(6_000_000_000)),
                &mut ports,
                &clock,
                &mut faults2,
            )
            .is_err());

        // prepare_for_sleep clears thermal_override_active on FanDuty(_) as well as FanMode.
        let sleep_report =
            crate::controller::FanSafetyController::prepare_for_sleep(&mut ctrl, &mut ports);
        assert_eq!(sleep_report.lifecycle, LifecycleState::Suspended);
        assert!(
            !ports
                .read_resource(&ResourceKey::FanDuty(0))
                .unwrap()
                .thermal_override_active
        );
    }
}
