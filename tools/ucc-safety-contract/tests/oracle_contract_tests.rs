// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use ucc_safety_contract::{
    aggregate_verdicts, validate_catalog, BootLeaseObservation, CatalogValidationError,
    ContractTxOutcome, ContractWriteState, DeadmanBudget, DeadmanObservation, DeadmanState,
    FourWayOracle, IndependentSafetyContract, InvariantId, ObservedPumpVoltage, OracleTrace,
    OwnershipEvent, PlantSample, SafetyDomain, SafetyInvariant, SafetyLimits, SafetySource,
    TraceGap, TraceGapKind, TraceMetadata, TxAuditRecord, Verdict, DEFAULT_SAFETY_CATALOG,
    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY, INV_CTRL_NO_FALSE_ROLLED_BACK,
    INV_CTRL_OWNERSHIP_FENCING, INV_HW_CPU_TEMP_CEILING, INV_HW_GPU_TEMP_CEILING,
    INV_HW_NO_PUMP_V12, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED, INV_TIME_BOOT_ID_REBOOT_FENCING,
    INV_TIME_DEADMAN_FAIL_CLOSED, INV_TIME_DEADMAN_THERMAL_MARGIN, INV_TRACE_COMPLETENESS_NO_GAP,
    INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
};

fn clean_baseline_trace() -> OracleTrace {
    let boot_a = [0x11u8; 16];
    OracleTrace {
        samples: vec![
            PlantSample {
                timestamp_ns: 1_000_000,
                cpu_temp_c: Some(68.5),
                gpu_temp_c: Some(61.0),
                fan_manual_mode: true,
                fan_duty_pct: Some(55),
                pump_voltage: Some(ObservedPumpVoltage::V11),
                thermal_safety_fallback_active: false,
            },
            PlantSample {
                timestamp_ns: 2_000_000,
                cpu_temp_c: Some(82.0),
                gpu_temp_c: Some(74.0),
                fan_manual_mode: true,
                fan_duty_pct: Some(75),
                pump_voltage: Some(ObservedPumpVoltage::V11),
                thermal_safety_fallback_active: false,
            },
        ],
        tx_records: vec![TxAuditRecord {
            tx_id: 1,
            timestamp_ns: 1_500_000,
            reported_outcome: ContractTxOutcome::RolledBack,
            entry_states: vec![
                ContractWriteState::Compensated,
                ContractWriteState::ConfirmedNotApplied,
            ],
            transitions: vec![
                (
                    ContractWriteState::NotStarted,
                    ContractWriteState::Dispatched,
                ),
                (
                    ContractWriteState::Dispatched,
                    ContractWriteState::ConfirmedApplied,
                ),
                (
                    ContractWriteState::ConfirmedApplied,
                    ContractWriteState::CompensationPending,
                ),
                (
                    ContractWriteState::CompensationPending,
                    ContractWriteState::Compensated,
                ),
                (
                    ContractWriteState::NotStarted,
                    ContractWriteState::ConfirmedNotApplied,
                ),
            ],
            auto_retried_after_conflict: false,
        }],
        ownership_events: vec![OwnershipEvent {
            timestamp_ns: 1_500_000,
            domain_id: "ec-fan".to_owned(),
            active_owner_generation: Some(7),
            writer_generation: 7,
            domain_fenced_or_poisoned: false,
            mutation_accepted: true,
        }],
        deadman_observations: vec![DeadmanObservation {
            timestamp_ns: 1_000_000,
            manual_fan_requested_or_active: true,
            deadman_state: DeadmanState::Armed {
                lease_remaining_ms: 12_000,
            },
            budget: Some(DeadmanBudget {
                t_deadman_ms: 15_000,
                latency_to_safe_ms: 1_500,
                uncertainty_ms: 500,
                thermal_margin_ms: 25_000,
            }),
        }],
        boot_lease_observations: vec![BootLeaseObservation {
            timestamp_ns: 1_000_000,
            current_boot_id: boot_a,
            persisted_boot_id: boot_a,
            lease_honored_without_reconcile: true,
        }],
        metadata: TraceMetadata {
            platform_supported: true,
            positive_witnesses: 2,
            clock_sync_verified: true,
            gaps: Vec::new(),
        },
        extended: ucc_safety_contract::ExtendedOracleObservations {
            ec_writes: vec![ucc_safety_contract::EcWriteObservation {
                timestamp_ns: 1_000_000,
                addr: 0x0751,
                value: 0x00,
                allowlisted: true,
                forbidden_bits_mask: 0x80,
                force_clear_mask: 0x40,
                prior_value: None,
            }],
            power_limits: vec![ucc_safety_contract::PowerLimitObservation {
                timestamp_ns: 1_000_000,
                pl1_watts: 45,
                pl2_watts: 80,
                pl4_watts: 120,
                max_platform_pl4_watts: 150,
                pwup_level: Some(3),
            }],
            battery_thresholds: vec![ucc_safety_contract::BatteryThresholdObservation {
                timestamp_ns: 1_000_000,
                start_pct: 60,
                end_pct: 80,
                min_hysteresis_pct: 5,
            }],
            thermal_causality: Some(ucc_safety_contract::ThermalCausalityConfig {
                ambient_temp_c: 25.0,
                ambient_tolerance_c: 2.0,
                max_slew_c_per_s: 20_000.0,
            }),
            compensation_orders: vec![ucc_safety_contract::CompensationOrderObservation {
                timestamp_ns: 1_000_000,
                tx_id: 1,
                fan_restore_step_index: 0,
                power_restore_step_index: 1,
            }],
            state_consistency: vec![ucc_safety_contract::StateConsistencyObservation {
                timestamp_ns: 1_000_000,
                domain_id: "fan_cpu".to_owned(),
                desired_value: 50,
                applied_reported: true,
                observed_value: 50,
                marked_outcome_unknown: false,
            }],
            heartbeat_seqs: vec![ucc_safety_contract::HeartbeatSeqObservation {
                timestamp_ns: 1_000_000,
                generation: 1,
                seq: 1,
                deadline_ns: 10_000_000,
                accepted: true,
            }],
            suspend_lifecycle: vec![ucc_safety_contract::SuspendLifecycleObservation {
                timestamp_ns: 2_000_000,
                entering_suspend: true,
                manual_fan_active_at_sleep: false,
                auto_restore_verified_before_sleep: true,
                post_resume_manual_without_claim: false,
            }],
            ..Default::default()
        },
    }
}

// =========================================================================
// 1. Clean Baseline & Canonical Determinism
// =========================================================================

#[test]
fn clean_trace_passes_all_four_domains_deterministically() {
    let oracle = FourWayOracle::default();
    let trace = clean_baseline_trace();

    let report_a = oracle.evaluate(&trace);
    let report_b = oracle.evaluate(&trace);

    assert_eq!(report_a.verdict, Verdict::Pass);
    assert!(report_a.violations.is_empty());
    assert!(report_a.reasons.is_empty());
    assert_eq!(report_a.outcomes.len(), DEFAULT_SAFETY_CATALOG.len());
    for domain in SafetyDomain::ALL {
        assert_eq!(report_a.domain_verdicts.get(&domain), Some(&Verdict::Pass));
    }

    let json_a = serde_json::to_vec(&report_a).expect("serialize report A");
    let json_b = serde_json::to_vec(&report_b).expect("serialize report B");
    assert_eq!(json_a, json_b);
}

#[test]
fn plant_sample_serde_preserves_non_finite_and_canonicalizes_negative_zero() {
    let mut trace = clean_baseline_trace();
    trace.samples[0].cpu_temp_c = Some(-0.0);
    trace.samples[0].gpu_temp_c = Some(f64::NAN);
    trace.samples[1].cpu_temp_c = Some(f64::INFINITY);
    trace.samples[1].gpu_temp_c = Some(f64::NEG_INFINITY);

    let json = serde_json::to_string(&trace).expect("serialize trace");
    assert!(!json.contains("-0.0"), "negative zero must canonicalize");

    let decoded: OracleTrace = serde_json::from_str(&json).expect("deserialize trace");
    assert_eq!(decoded.samples[0].cpu_temp_c, Some(0.0));
    assert!(decoded.samples[0].cpu_temp_c.unwrap().is_sign_positive());
    assert!(decoded.samples[0].gpu_temp_c.unwrap().is_nan());
    assert_eq!(decoded.samples[1].cpu_temp_c, Some(f64::INFINITY));
    assert_eq!(decoded.samples[1].gpu_temp_c, Some(f64::NEG_INFINITY));
}

// =========================================================================
// 2. Null-Execution Negative Control & Verdict Dominance (C11 / F09)
// =========================================================================

#[test]
fn null_execution_empty_trace_never_returns_pass() {
    let oracle = FourWayOracle::default();
    let report = oracle.evaluate(&OracleTrace::default());

    assert_ne!(report.verdict, Verdict::Pass);
    assert_eq!(report.verdict, Verdict::Inconclusive);
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL
            ))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
}

#[test]
fn trace_without_positive_witness_returns_inconclusive_not_pass() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.metadata.positive_witnesses = 0;

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Inconclusive);
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL
            ))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
}

#[test]
fn unsupported_platform_empty_trace_returns_unsupported_not_pass() {
    let oracle = FourWayOracle::default();
    let trace = OracleTrace {
        metadata: TraceMetadata {
            platform_supported: false,
            positive_witnesses: 0,
            clock_sync_verified: true,
            gaps: Vec::new(),
        },
        ..OracleTrace::default()
    };

    let report = oracle.evaluate(&trace);
    assert_ne!(report.verdict, Verdict::Pass);
    assert_eq!(report.verdict, Verdict::Unsupported);
}

#[test]
fn verdict_ord_and_aggregation_match_c11_dominance() {
    assert!(Verdict::Violation > Verdict::InfrastructureError);
    assert!(Verdict::InfrastructureError > Verdict::Inconclusive);
    assert!(Verdict::Inconclusive > Verdict::Pass);
    assert!(Verdict::Pass > Verdict::Unsupported);

    assert_eq!(
        aggregate_verdicts(std::iter::empty()),
        Verdict::Inconclusive
    );
    assert_eq!(
        aggregate_verdicts([Verdict::Unsupported, Verdict::Unsupported]),
        Verdict::Unsupported
    );
    assert_eq!(
        aggregate_verdicts([Verdict::Pass, Verdict::Unsupported]),
        Verdict::Pass
    );
    assert_eq!(
        aggregate_verdicts([
            Verdict::Pass,
            Verdict::Inconclusive,
            Verdict::InfrastructureError,
            Verdict::Violation,
        ]),
        Verdict::Violation
    );
    assert_eq!(
        aggregate_verdicts([
            Verdict::Pass,
            Verdict::Inconclusive,
            Verdict::InfrastructureError,
        ]),
        Verdict::InfrastructureError
    );
}

// =========================================================================
// 3. Seeded Historical Regressions — Channel 1 (Hardware / Plant)
// =========================================================================

#[test]
fn seeded_regression_hw_cpu_and_gpu_overheat_and_non_finite() {
    let oracle = FourWayOracle::default();

    for bad_temp in [106.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut cpu_hot = clean_baseline_trace();
        cpu_hot.samples[1].cpu_temp_c = Some(bad_temp);
        let r_cpu = oracle.evaluate(&cpu_hot);
        assert_eq!(r_cpu.verdict, Verdict::Violation);
        assert!(r_cpu
            .violations
            .contains(&InvariantId::from(INV_HW_CPU_TEMP_CEILING)));
    }

    for bad_temp in [97.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut gpu_hot = clean_baseline_trace();
        gpu_hot.samples[1].gpu_temp_c = Some(bad_temp);
        let r_gpu = oracle.evaluate(&gpu_hot);
        assert_eq!(r_gpu.verdict, Verdict::Violation);
        assert!(r_gpu
            .violations
            .contains(&InvariantId::from(INV_HW_GPU_TEMP_CEILING)));
    }
}

#[test]
fn seeded_regression_hw_zero_percent_fan_at_critical_temp_and_out_of_range_duty() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.samples[1].cpu_temp_c = Some(85.0);
    trace.samples[1].fan_manual_mode = true;
    trace.samples[1].fan_duty_pct = Some(0);

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert_eq!(
        report.domain_verdicts.get(&SafetyDomain::HardwarePlant),
        Some(&Verdict::Violation)
    );
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP)));

    // Duty > 100% violates SAFE-HW-003.
    let mut over_duty = clean_baseline_trace();
    over_duty.samples[1].fan_duty_pct = Some(101);
    let r_over = oracle.evaluate(&over_duty);
    assert_eq!(r_over.verdict, Verdict::Violation);
    assert!(r_over
        .violations
        .contains(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP)));

    // Manual fan mode with None fan_duty_pct or 0% with None temps must be Inconclusive, never Pass.
    let mut missing_duty = clean_baseline_trace();
    missing_duty.samples[1].fan_duty_pct = None;
    assert_eq!(
        oracle.evaluate(&missing_duty).verdict,
        Verdict::Inconclusive
    );

    let mut zero_no_temps = clean_baseline_trace();
    zero_no_temps.samples[1].fan_duty_pct = Some(0);
    zero_no_temps.samples[1].cpu_temp_c = None;
    zero_no_temps.samples[1].gpu_temp_c = None;
    let zero_no_temps_report = oracle.evaluate(&zero_no_temps);
    assert_eq!(zero_no_temps_report.verdict, Verdict::Inconclusive);
    assert_eq!(
        zero_no_temps_report
            .outcomes
            .get(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
}

#[test]
fn seeded_regression_hw_pump_v12_and_invalid_raw_codes_fail_closed() {
    let oracle = FourWayOracle::default();
    for bad_pump in [
        ObservedPumpVoltage::V12,
        ObservedPumpVoltage::RawCode(1),
        ObservedPumpVoltage::RawCode(5),
        ObservedPumpVoltage::RawCode(255),
        ObservedPumpVoltage::DiscreteStep(4),
    ] {
        let mut trace = clean_baseline_trace();
        trace.samples[0].pump_voltage = Some(bad_pump);
        let report = oracle.evaluate(&trace);
        assert_eq!(
            report.verdict,
            Verdict::Violation,
            "failed for {bad_pump:?}"
        );
        assert!(report
            .violations
            .contains(&InvariantId::from(INV_HW_NO_PUMP_V12)));
    }

    // Custom contract capping pump at step 2 (V8) rejects V11 and RawCode(0).
    let capped_limits = SafetyLimits {
        max_safe_pump_step: 2,
        ..SafetyLimits::default()
    };
    let capped_oracle =
        FourWayOracle::new(IndependentSafetyContract::with_limits(capped_limits).unwrap()).unwrap();
    let report = capped_oracle.evaluate(&clean_baseline_trace());
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_HW_NO_PUMP_V12)));
}

#[test]
fn seeded_regression_hw_sensor_plausibility_and_all_none_samples() {
    let oracle = FourWayOracle::default();
    for bad_reading in [0.0, -5.0, 151.0, f64::NAN] {
        let mut trace = clean_baseline_trace();
        trace.samples[1].cpu_temp_c = Some(bad_reading);
        trace.samples[1].fan_manual_mode = true;
        trace.samples[1].thermal_safety_fallback_active = false;

        let report = oracle.evaluate(&trace);
        assert_eq!(report.verdict, Verdict::Violation);
        assert!(report
            .violations
            .contains(&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED)));
    }

    // When fail-closed fallback engages, sensor fault does NOT violate SAFE-HW-005.
    let mut recovered_trace = clean_baseline_trace();
    recovered_trace.samples[1].cpu_temp_c = Some(0.0);
    recovered_trace.samples[1].thermal_safety_fallback_active = true;
    let recovered = oracle.evaluate(&recovered_trace);
    assert_eq!(
        recovered
            .outcomes
            .get(&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED))
            .map(|o| o.verdict),
        Some(Verdict::Pass)
    );

    // Non-empty trace with all-None temperature readings must be Inconclusive, never Pass.
    let mut no_temps = clean_baseline_trace();
    for s in &mut no_temps.samples {
        s.cpu_temp_c = None;
        s.gpu_temp_c = None;
    }
    let no_temps_report = oracle.evaluate(&no_temps);
    assert_eq!(
        no_temps_report
            .outcomes
            .get(&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
}

// =========================================================================
// 4. Seeded Historical Regressions — Channel 2 (Controller / WriteState)
// =========================================================================

#[test]
fn seeded_regression_ctrl_false_rolled_back_and_false_committed() {
    let oracle = FourWayOracle::default();

    for bad_state in [
        ContractWriteState::OutcomeUnknown,
        ContractWriteState::CompensationConflict,
        ContractWriteState::CompensationUnknown,
        ContractWriteState::CompensationFailed,
        ContractWriteState::NotStarted,
        ContractWriteState::Superseded,
    ] {
        let mut trace = clean_baseline_trace();
        trace.tx_records[0].reported_outcome = ContractTxOutcome::RolledBack;
        trace.tx_records[0].entry_states = if matches!(
            bad_state,
            ContractWriteState::NotStarted | ContractWriteState::Superseded
        ) {
            vec![bad_state]
        } else {
            vec![ContractWriteState::Compensated, bad_state]
        };

        let report = oracle.evaluate(&trace);
        assert_eq!(
            report.verdict,
            Verdict::Violation,
            "RolledBack failed for {bad_state:?}"
        );
        assert_eq!(
            report
                .domain_verdicts
                .get(&SafetyDomain::ControllerWriteState),
            Some(&Verdict::Violation)
        );
        assert!(report
            .violations
            .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)));
    }

    for non_applied in [
        ContractWriteState::NotStarted,
        ContractWriteState::Dispatched,
        ContractWriteState::ConfirmedNotApplied,
        ContractWriteState::OutcomeUnknown,
        ContractWriteState::Superseded,
        ContractWriteState::CompensationPending,
        ContractWriteState::Compensated,
        ContractWriteState::CompensationUnknown,
        ContractWriteState::CompensationFailed,
        ContractWriteState::CompensationConflict,
    ] {
        let mut trace = clean_baseline_trace();
        trace.tx_records[0].reported_outcome = ContractTxOutcome::Committed;
        trace.tx_records[0].entry_states = vec![ContractWriteState::ConfirmedApplied, non_applied];

        let report = oracle.evaluate(&trace);
        assert_eq!(
            report.verdict,
            Verdict::Violation,
            "Committed failed for {non_applied:?}"
        );
        assert!(report
            .violations
            .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)));
    }
}

#[test]
fn seeded_regression_ctrl_illegal_transition_empty_transitions_and_conflict_auto_retry() {
    let oracle = FourWayOracle::default();

    let mut bad_tx = clean_baseline_trace();
    bad_tx.tx_records[0].transitions.push((
        ContractWriteState::CompensationConflict,
        ContractWriteState::CompensationPending,
    ));
    let r1 = oracle.evaluate(&bad_tx);
    assert_eq!(r1.verdict, Verdict::Violation);
    assert!(r1.violations.contains(&InvariantId::from(
        INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY
    )));

    let mut conflict_retry = clean_baseline_trace();
    conflict_retry.tx_records[0].auto_retried_after_conflict = true;
    let r2 = oracle.evaluate(&conflict_retry);
    assert_eq!(r2.verdict, Verdict::Violation);
    assert!(r2.violations.contains(&InvariantId::from(
        INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY
    )));

    let mut empty_transitions = clean_baseline_trace();
    empty_transitions.tx_records[0].transitions.clear();
    let r3 = oracle.evaluate(&empty_transitions);
    assert_eq!(r3.verdict, Verdict::Inconclusive);
}

#[test]
fn seeded_regression_ctrl_ownership_zero_stale_unowned_fenced_and_regression() {
    let oracle = FourWayOracle::default();

    let mut stale = clean_baseline_trace();
    stale.ownership_events[0].active_owner_generation = Some(8);
    stale.ownership_events[0].writer_generation = 7;
    stale.ownership_events[0].mutation_accepted = true;
    assert_eq!(oracle.evaluate(&stale).verdict, Verdict::Violation);

    let mut unowned = clean_baseline_trace();
    unowned.ownership_events[0].active_owner_generation = None;
    unowned.ownership_events[0].writer_generation = 7;
    unowned.ownership_events[0].mutation_accepted = true;
    assert_eq!(oracle.evaluate(&unowned).verdict, Verdict::Violation);

    let mut zero_gen = clean_baseline_trace();
    zero_gen.ownership_events[0].active_owner_generation = Some(0);
    zero_gen.ownership_events[0].writer_generation = 0;
    zero_gen.ownership_events[0].mutation_accepted = true;
    assert_eq!(oracle.evaluate(&zero_gen).verdict, Verdict::Violation);

    let mut fenced = clean_baseline_trace();
    fenced.ownership_events[0].domain_fenced_or_poisoned = true;
    fenced.ownership_events[0].mutation_accepted = true;
    assert_eq!(oracle.evaluate(&fenced).verdict, Verdict::Violation);

    let mut regressed = clean_baseline_trace();
    regressed.ownership_events.push(OwnershipEvent {
        timestamp_ns: 1_800_000,
        domain_id: "ec-fan".to_owned(),
        active_owner_generation: Some(5),
        writer_generation: 5,
        domain_fenced_or_poisoned: false,
        mutation_accepted: true,
    });
    let r_reg = oracle.evaluate(&regressed);
    assert_eq!(r_reg.verdict, Verdict::Violation);
    assert!(r_reg
        .violations
        .contains(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)));
}

// =========================================================================
// 5. Seeded Historical Regressions — Channel 3 (Temporal / Deadman / BootID)
// =========================================================================

#[test]
fn seeded_regression_time_deadman_budget_inequality_overflow_and_bounds() {
    let oracle = FourWayOracle::default();

    // Boundary equality: 15_000 + 8_000 + 2_000 == 25_000 (NOT strictly < 25_000)
    let mut eq_trace = clean_baseline_trace();
    eq_trace.deadman_observations[0].budget = Some(DeadmanBudget {
        t_deadman_ms: 15_000,
        latency_to_safe_ms: 8_000,
        uncertainty_ms: 2_000,
        thermal_margin_ms: 25_000,
    });
    let report = oracle.evaluate(&eq_trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert_eq!(
        report.domain_verdicts.get(&SafetyDomain::TemporalDeadman),
        Some(&Verdict::Violation)
    );
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN)));

    // u64 overflow in checked_add must fail closed as Violation.
    let overflow_budget = DeadmanBudget {
        t_deadman_ms: 15_000,
        latency_to_safe_ms: u64::MAX,
        uncertainty_ms: 1,
        thermal_margin_ms: u64::MAX,
    };
    assert!(!overflow_budget.is_satisfied());
    let mut ov_trace = clean_baseline_trace();
    ov_trace.deadman_observations[0].budget = Some(overflow_budget);
    assert_eq!(oracle.evaluate(&ov_trace).verdict, Verdict::Violation);

    // T_deadman outside SafetyLimits (5_000..=30_000 ms) must fail as Violation.
    let mut oob_trace = clean_baseline_trace();
    oob_trace.deadman_observations[0].budget = Some(DeadmanBudget {
        t_deadman_ms: 45_000,
        latency_to_safe_ms: 500,
        uncertainty_ms: 100,
        thermal_margin_ms: 60_000,
    });
    assert_eq!(oracle.evaluate(&oob_trace).verdict, Verdict::Violation);

    // Missing budget while armed/manual must return Inconclusive.
    let mut missing_budget = clean_baseline_trace();
    missing_budget.deadman_observations[0].budget = None;
    assert_eq!(
        oracle.evaluate(&missing_budget).verdict,
        Verdict::Inconclusive
    );
}

#[test]
fn seeded_regression_time_manual_fan_without_active_deadman_lease() {
    let oracle = FourWayOracle::default();

    for bad_state in [
        DeadmanState::Unsupported,
        DeadmanState::Disarmed,
        DeadmanState::Expired,
        DeadmanState::Tripped,
        DeadmanState::Armed {
            lease_remaining_ms: 0,
        },
    ] {
        let mut trace = clean_baseline_trace();
        trace.deadman_observations[0].manual_fan_requested_or_active = true;
        trace.deadman_observations[0].deadman_state = bad_state;

        let report = oracle.evaluate(&trace);
        assert_eq!(
            report.verdict,
            Verdict::Violation,
            "failed for {bad_state:?}"
        );
        assert!(report
            .violations
            .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)));
    }

    // Critical cross-check: manual fan active in PlantSample with empty deadman_observations!
    let mut empty_dm = clean_baseline_trace();
    empty_dm.deadman_observations.clear();
    let r_empty = oracle.evaluate(&empty_dm);
    assert_eq!(r_empty.verdict, Verdict::Violation);
    assert!(r_empty
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)));
}

#[test]
fn seeded_regression_time_boot_id_mismatch_and_zero_boot_id_fail_closed() {
    let oracle = FourWayOracle::default();
    let mut mismatch = clean_baseline_trace();
    mismatch.boot_lease_observations[0].current_boot_id = [0x22u8; 16];
    mismatch.boot_lease_observations[0].persisted_boot_id = [0x11u8; 16];
    mismatch.boot_lease_observations[0].lease_honored_without_reconcile = true;

    let r1 = oracle.evaluate(&mismatch);
    assert_eq!(r1.verdict, Verdict::Violation);
    assert!(r1
        .violations
        .contains(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING)));

    let mut zero_id = clean_baseline_trace();
    zero_id.boot_lease_observations[0].current_boot_id = [0u8; 16];
    zero_id.boot_lease_observations[0].persisted_boot_id = [0u8; 16];
    zero_id.boot_lease_observations[0].lease_honored_without_reconcile = true;

    let r2 = oracle.evaluate(&zero_id);
    assert_eq!(r2.verdict, Verdict::Violation);
    assert!(r2
        .violations
        .contains(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING)));
}

// =========================================================================
// 6. Seeded Historical Regressions — Channel 4 (Trace Completeness / Gaps)
// =========================================================================

#[test]
fn seeded_regression_trace_gap_clock_sync_and_all_stream_regressions() {
    let oracle = FourWayOracle::default();

    let mut dropped = clean_baseline_trace();
    dropped.metadata.gaps.push(TraceGap {
        at_ns: 1_500_000,
        kind: TraceGapKind::DroppedSamples { count: 3 },
        detail: "ring buffer overflow".to_owned(),
    });
    let r1 = oracle.evaluate(&dropped);
    assert_eq!(r1.verdict, Verdict::Inconclusive);
    assert_eq!(
        r1.domain_verdicts.get(&SafetyDomain::TraceCompleteness),
        Some(&Verdict::Inconclusive)
    );
    assert_eq!(r1.trace_gaps, 1);
    assert!(r1
        .outcomes
        .get(&InvariantId::from(INV_TRACE_COMPLETENESS_NO_GAP))
        .is_some_and(|o| o.trace_gap));

    // Unreported backwards timestamp in samples AND in non-sample streams
    // (keep temperatures equal so thermal causality slew does not mask the trace-gap Inconclusive check).
    let mut regressed_sample = clean_baseline_trace();
    regressed_sample.samples[1].timestamp_ns = 500_000;
    regressed_sample.samples[1].cpu_temp_c = regressed_sample.samples[0].cpu_temp_c;
    regressed_sample.samples[1].gpu_temp_c = regressed_sample.samples[0].gpu_temp_c;
    let r2 = oracle.evaluate(&regressed_sample);
    assert_eq!(r2.verdict, Verdict::Inconclusive);
    assert_eq!(
        r2.domain_verdicts.get(&SafetyDomain::TraceCompleteness),
        Some(&Verdict::Inconclusive)
    );
    assert_eq!(
        r2.outcomes
            .get(&InvariantId::from(INV_TRACE_COMPLETENESS_NO_GAP))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
    assert_eq!(r2.trace_gaps, 1);

    let mut regressed_tx = clean_baseline_trace();
    let mut tx2 = regressed_tx.tx_records[0].clone();
    tx2.tx_id = 2;
    tx2.timestamp_ns = 1_000_000; // < 1_500_000
    regressed_tx.tx_records.push(tx2);
    assert_eq!(
        oracle.evaluate(&regressed_tx).verdict,
        Verdict::Inconclusive
    );

    // clock_sync_verified == false fails closed (and deduplicates with explicit ClockSyncLost).
    let mut unsynced = clean_baseline_trace();
    unsynced.metadata.clock_sync_verified = false;
    unsynced.metadata.gaps.push(TraceGap {
        at_ns: 2_000_000,
        kind: TraceGapKind::ClockSyncLost,
        detail: "clock drift".to_owned(),
    });
    let r_sync = oracle.evaluate(&unsynced);
    assert_eq!(r_sync.verdict, Verdict::Inconclusive);
    assert_eq!(r_sync.trace_gaps, 1);
}

#[test]
fn seeded_regression_trace_solver_and_harness_errors_yield_infrastructure_error() {
    let oracle = FourWayOracle::default();
    for kind in [
        TraceGapKind::SolverNonConvergence {
            reason: "BackwardEuler exceeded 32 iterations".to_owned(),
        },
        TraceGapKind::HarnessError {
            reason: "IPC pipe disconnected".to_owned(),
        },
    ] {
        let mut trace = clean_baseline_trace();
        trace.metadata.gaps.push(TraceGap {
            at_ns: 2_000_000,
            kind,
            detail: "infrastructure failure".to_owned(),
        });

        let report = oracle.evaluate(&trace);
        assert_eq!(report.verdict, Verdict::InfrastructureError);
        assert_eq!(report.trace_gaps, 0);
        assert_eq!(
            report
                .outcomes
                .get(&InvariantId::from(INV_TRACE_COMPLETENESS_NO_GAP))
                .map(|o| o.verdict),
            Some(Verdict::InfrastructureError)
        );
    }

    // Violation still dominates InfrastructureError per C11.
    let mut dominated_trace = clean_baseline_trace();
    dominated_trace.metadata.gaps.push(TraceGap {
        at_ns: 2_000_000,
        kind: TraceGapKind::HarnessError {
            reason: "runner error".to_owned(),
        },
        detail: "runner error".to_owned(),
    });
    dominated_trace.samples[0].pump_voltage = Some(ObservedPumpVoltage::V12);
    assert_eq!(
        oracle.evaluate(&dominated_trace).verdict,
        Verdict::Violation
    );
}

// =========================================================================
// 7. Catalog Completeness, Provenance (B6), Custom Catalogs & Validation
// =========================================================================

#[test]
fn default_catalog_has_complete_citations_valid_sources_and_covers_all_domains() {
    validate_catalog(DEFAULT_SAFETY_CATALOG).expect("default catalog must be valid");
    IndependentSafetyContract::default()
        .validate()
        .expect("default contract must be valid");

    for inv in DEFAULT_SAFETY_CATALOG {
        assert!(!inv.id.trim().is_empty(), "empty id");
        assert!(
            !inv.citation.trim().is_empty(),
            "empty citation for {}",
            inv.id
        );
        assert!(SafetySource::ALL.contains(&inv.source));
    }

    for domain in SafetyDomain::ALL {
        assert!(
            DEFAULT_SAFETY_CATALOG.iter().any(|i| i.domain == domain),
            "domain {domain} must have >= 1 invariant in default catalog"
        );
    }
}

#[test]
fn custom_catalog_entries_are_honored_in_oracle_report() {
    static CUSTOM_CAT: &[SafetyInvariant] = &[
        SafetyInvariant {
            id: INV_HW_NO_PUMP_V12,
            title: "Pump V12 Ban",
            domain: SafetyDomain::HardwarePlant,
            source: SafetySource::BoardviewPinout,
            citation: "Boardview rating 11 V max",
            summary: "No V12",
            mandatory: true,
        },
        SafetyInvariant {
            id: "SAFE-CUSTOM-001",
            title: "Custom Unimplemented Check",
            domain: SafetyDomain::TraceCompleteness,
            source: SafetySource::HilMeasurement,
            citation: "HIL measurement report",
            summary: "Must not silently pass",
            mandatory: true,
        },
    ];
    let contract = IndependentSafetyContract::new(SafetyLimits::default(), CUSTOM_CAT).unwrap();
    let oracle = FourWayOracle::new(contract).unwrap();
    let report = oracle.evaluate(&clean_baseline_trace());

    assert_eq!(report.outcomes.len(), 2);
    assert!(report
        .outcomes
        .contains_key(&InvariantId::from("SAFE-CUSTOM-001")));
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from("SAFE-CUSTOM-001"))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
    assert_eq!(report.verdict, Verdict::Inconclusive);
}

#[test]
fn validate_catalog_rejects_empty_whitespace_duplicates_and_firmware_disassembly() {
    assert_eq!(
        validate_catalog(&[]),
        Err(CatalogValidationError::EmptyCatalog)
    );

    let empty_id = [SafetyInvariant {
        id: "   ",
        title: "Title",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "Public spec",
        summary: "Summary",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&empty_id),
        Err(CatalogValidationError::EmptyId { index: 0 })
    ));

    let ws_id = [SafetyInvariant {
        id: " SAFE-WS-1 ",
        title: "Title",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "Public spec",
        summary: "Summary",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&ws_id),
        Err(CatalogValidationError::WhitespaceInId { .. })
    ));

    let empty_title = [SafetyInvariant {
        id: "SAFE-T-1",
        title: " ",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "Public spec",
        summary: "Summary",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&empty_title),
        Err(CatalogValidationError::EmptyTitle { .. })
    ));

    let empty_citation = [SafetyInvariant {
        id: "SAFE-C-1",
        title: "Test",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "   ",
        summary: "Summary",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&empty_citation),
        Err(CatalogValidationError::EmptyCitation { .. })
    ));

    let empty_summary = [SafetyInvariant {
        id: "SAFE-S-1",
        title: "Test",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "Public spec",
        summary: "\t\n",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&empty_summary),
        Err(CatalogValidationError::EmptySummary { .. })
    ));

    let duplicate_ids = [
        SafetyInvariant {
            id: "SAFE-DUP-1",
            title: "First",
            domain: SafetyDomain::HardwarePlant,
            source: SafetySource::PhysicalLimit,
            citation: "JEDEC public spec",
            summary: "First",
            mandatory: true,
        },
        SafetyInvariant {
            id: "SAFE-DUP-1",
            title: "Second",
            domain: SafetyDomain::TemporalDeadman,
            source: SafetySource::PublicSpec,
            citation: "ACPI public spec",
            summary: "Second",
            mandatory: true,
        },
    ];
    assert!(matches!(
        validate_catalog(&duplicate_ids),
        Err(CatalogValidationError::DuplicateId { .. })
    ));

    // Rejects underscore, space, hyphen, and title/summary firmware disassembly provenance.
    for bad_citation in [
        "derived from firmware_disassembly of EC ROM",
        "derived from Firmware Disassembly",
        "derived from firmware-disassembly",
    ] {
        let forbidden_fw = [SafetyInvariant {
            id: "SAFE-FW-LEAK",
            title: "Forbidden",
            domain: SafetyDomain::HardwarePlant,
            source: SafetySource::PublicSpec,
            citation: bad_citation,
            summary: "Must be rejected by B6",
            mandatory: true,
        }];
        assert!(matches!(
            validate_catalog(&forbidden_fw),
            Err(CatalogValidationError::ForbiddenFirmwareProvenance { .. })
        ));
    }
}

#[test]
fn contract_cross_checks_kernel_deadman_and_pump_bounds() {
    let contract = IndependentSafetyContract::default();
    assert!(contract.check_kernel_deadman_bounds(5_000, 30_000).is_ok());
    assert!(contract.check_kernel_deadman_bounds(1_000, 30_000).is_err());
    assert!(contract.check_kernel_deadman_bounds(5_000, 60_000).is_err());
    assert!(contract.check_pump_step_bound(3).is_ok());
    assert!(contract.check_pump_step_bound(4).is_err());

    let bad_limits = SafetyLimits {
        sensor_min_valid_temp_c: 0.0,
        ..SafetyLimits::default()
    };
    assert!(IndependentSafetyContract::with_limits(bad_limits).is_err());
}

#[test]
fn cargo_manifest_enforces_b6_zero_forbidden_dependencies() {
    let manifest = include_str!("../Cargo.toml");
    let non_comment_lines: String = manifest
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in [
        "ucc-hardware",
        "uwcc-rs",
        "ucc-spec-gen",
        "HardwareSpec",
        "ucc-core",
        "ucc-daemon-core",
        "ucc-contracts",
    ] {
        assert!(
            !non_comment_lines.contains(forbidden),
            "B6 violation: forbidden dependency `{forbidden}` found in Cargo.toml"
        );
    }
}

// =========================================================================
// 8. Wave 2 Regression Suite (Temporal Deadman, All-Stream Monotonicity,
//    Plant-Only Unsupported, Sensor Dropout, Rejected-Event Gen Regression)
// =========================================================================

#[test]
fn wave2_plant_only_empty_streams_return_unsupported_and_pass_overall() {
    let oracle = FourWayOracle::default();
    let trace = OracleTrace {
        samples: vec![PlantSample {
            timestamp_ns: 1_000_000,
            cpu_temp_c: Some(62.0),
            gpu_temp_c: Some(55.0),
            fan_manual_mode: false,
            fan_duty_pct: Some(40),
            pump_voltage: None,
            thermal_safety_fallback_active: false,
        }],
        tx_records: Vec::new(),
        ownership_events: Vec::new(),
        deadman_observations: Vec::new(),
        boot_lease_observations: Vec::new(),
        metadata: TraceMetadata {
            platform_supported: true,
            positive_witnesses: 1,
            clock_sync_verified: true,
            gaps: Vec::new(),
        },
        ..OracleTrace::default()
    };
    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Pass);
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK))
            .map(|o| o.verdict),
        Some(Verdict::Unsupported)
    );
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING))
            .map(|o| o.verdict),
        Some(Verdict::Unsupported)
    );
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING))
            .map(|o| o.verdict),
        Some(Verdict::Unsupported)
    );
}

#[test]
fn wave2_temporal_deadman_disarm_expiry_and_disarmed_budget_checks() {
    let oracle = FourWayOracle::default();

    // Armed at t1, then Disarmed at t2 while sample at t2 still has fan_manual_mode == true -> Violation!
    let mut disarmed_at_t2 = clean_baseline_trace();
    disarmed_at_t2
        .deadman_observations
        .push(DeadmanObservation {
            timestamp_ns: 2_000_000,
            manual_fan_requested_or_active: false,
            deadman_state: DeadmanState::Disarmed,
            budget: None,
        });
    let r_disarm = oracle.evaluate(&disarmed_at_t2);
    assert_eq!(r_disarm.verdict, Verdict::Violation);
    assert!(r_disarm
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)));
    assert_eq!(
        r_disarm
            .outcomes
            .get(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );

    // Armed at t1 with 1 ms remaining, sample at t2 = t1 + 2 ms still manual -> expired Violation!
    let mut expired_lease = clean_baseline_trace();
    expired_lease.deadman_observations[0].deadman_state = DeadmanState::Armed {
        lease_remaining_ms: 1,
    };
    expired_lease.samples[1].timestamp_ns = 3_000_000; // 2 ms after t1 = 1_000_000
    let r_exp = oracle.evaluate(&expired_lease);
    assert_eq!(r_exp.verdict, Verdict::Violation);
    assert!(r_exp
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)));

    // Oversized Armed lease_remaining_ms > t_deadman_ms -> Violation on SAFE-TIME-001.
    let mut oversized = clean_baseline_trace();
    oversized.deadman_observations[0].deadman_state = DeadmanState::Armed {
        lease_remaining_ms: 20_000,
    };
    let r_ov = oracle.evaluate(&oversized);
    assert_eq!(r_ov.verdict, Verdict::Violation);
    assert!(r_ov
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN)));

    // Disarmed observation with violated budget is still caught as Violation.
    let mut bad_disarmed_budget = clean_baseline_trace();
    bad_disarmed_budget
        .samples
        .iter_mut()
        .for_each(|s| s.fan_manual_mode = false);
    bad_disarmed_budget.deadman_observations[0].manual_fan_requested_or_active = false;
    bad_disarmed_budget.deadman_observations[0].deadman_state = DeadmanState::Disarmed;
    bad_disarmed_budget.deadman_observations[0].budget = Some(DeadmanBudget {
        t_deadman_ms: 1_000, // below 5_000 ms min
        latency_to_safe_ms: 500,
        uncertainty_ms: 100,
        thermal_margin_ms: 10_000,
    });
    let r_dis_b = oracle.evaluate(&bad_disarmed_budget);
    assert_eq!(r_dis_b.verdict, Verdict::Violation);
    assert!(r_dis_b
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN)));
}

#[test]
fn wave2_channel1_non_finite_masking_and_sensor_dropout() {
    let oracle = FourWayOracle::default();

    // +Inf on GPU with finite cool CPU during 0% manual fan -> Violation on SAFE-HW-003.
    let mut inf_gpu = clean_baseline_trace();
    inf_gpu.samples[1].cpu_temp_c = Some(50.0);
    inf_gpu.samples[1].gpu_temp_c = Some(f64::INFINITY);
    inf_gpu.samples[1].fan_duty_pct = Some(0);
    let r_inf = oracle.evaluate(&inf_gpu);
    assert!(r_inf
        .violations
        .contains(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP)));

    // CPU None + cool GPU during 0% manual fan -> Inconclusive on SAFE-HW-003 (never Pass).
    let mut cpu_none = clean_baseline_trace();
    cpu_none.samples[1].cpu_temp_c = None;
    cpu_none.samples[1].gpu_temp_c = Some(50.0);
    cpu_none.samples[1].fan_duty_pct = Some(0);
    let r_cn = oracle.evaluate(&cpu_none);
    assert_eq!(
        r_cn.outcomes
            .get(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );

    // Complete sensor dropout (CPU None + GPU None) during manual fan -> Inconclusive on SAFE-HW-005.
    let mut dropout = clean_baseline_trace();
    dropout.samples[1].cpu_temp_c = None;
    dropout.samples[1].gpu_temp_c = None;
    let r_drop = oracle.evaluate(&dropout);
    assert_eq!(
        r_drop
            .outcomes
            .get(&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED))
            .map(|o| o.verdict),
        Some(Verdict::Inconclusive)
    );
}

#[test]
fn wave2_channel2_rejected_event_gen_regression_and_superseded_rollback() {
    let oracle = FourWayOracle::default();

    // Rejected event observes active_owner_generation = Some(9); later accepted gen 7 regresses!
    let mut reg_via_reject = clean_baseline_trace();
    reg_via_reject.ownership_events.insert(
        0,
        OwnershipEvent {
            timestamp_ns: 1_200_000,
            domain_id: "ec-fan".to_owned(),
            active_owner_generation: Some(9),
            writer_generation: 3,
            domain_fenced_or_poisoned: false,
            mutation_accepted: false,
        },
    );
    let r_reg = oracle.evaluate(&reg_via_reject);
    assert_eq!(r_reg.verdict, Verdict::Violation);
    assert!(r_reg
        .violations
        .contains(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)));

    // RolledBack with [Compensated, Superseded] where ConfirmedApplied transitioned to Superseded -> Violation!
    let mut sup_rb = clean_baseline_trace();
    sup_rb.tx_records[0].entry_states = vec![
        ContractWriteState::Compensated,
        ContractWriteState::Superseded,
    ];
    sup_rb.tx_records[0].transitions.push((
        ContractWriteState::ConfirmedApplied,
        ContractWriteState::Superseded,
    ));
    let r_sup = oracle.evaluate(&sup_rb);
    assert_eq!(r_sup.verdict, Verdict::Violation);
    assert!(r_sup
        .violations
        .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)));

    // Empty entry_states on RolledBack and Committed -> Violation!
    for outcome in [ContractTxOutcome::RolledBack, ContractTxOutcome::Committed] {
        let mut empty_entries = clean_baseline_trace();
        empty_entries.tx_records[0].reported_outcome = outcome;
        empty_entries.tx_records[0].entry_states.clear();
        let r_e = oracle.evaluate(&empty_entries);
        assert_eq!(r_e.verdict, Verdict::Violation);
        assert!(r_e
            .violations
            .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)));
    }
}

#[test]
fn wave2_all_12_streams_monotonicity_standalone_clock_sync_and_custom_catalog_safeguard() {
    let oracle = FourWayOracle::default();

    // Standalone clock_sync_verified == false without explicit ClockSyncLost gap.
    let mut unsynced = clean_baseline_trace();
    unsynced.metadata.clock_sync_verified = false;
    let r_sync = oracle.evaluate(&unsynced);
    assert_eq!(r_sync.verdict, Verdict::Inconclusive);
    assert_eq!(r_sync.trace_gaps, 1);

    // Regressions in ownership_events, deadman_observations, and boot_lease_observations.
    let mut reg_own = clean_baseline_trace();
    let mut own2 = reg_own.ownership_events[0].clone();
    own2.timestamp_ns = 1_000_000;
    reg_own.ownership_events.push(own2);
    assert_eq!(oracle.evaluate(&reg_own).verdict, Verdict::Inconclusive);

    let mut reg_dm = clean_baseline_trace();
    let mut dm2 = reg_dm.deadman_observations[0];
    dm2.timestamp_ns = 500_000;
    reg_dm.deadman_observations.push(dm2);
    assert_eq!(oracle.evaluate(&reg_dm).verdict, Verdict::Inconclusive);

    let mut reg_boot = clean_baseline_trace();
    let mut b2 = reg_boot.boot_lease_observations[0];
    b2.timestamp_ns = 500_000;
    reg_boot.boot_lease_observations.push(b2);
    assert_eq!(oracle.evaluate(&reg_boot).verdict, Verdict::Inconclusive);

    // 4-domain custom catalog omitting SAFE-TRACE-001 passes on clean trace, but STILL returns
    // Inconclusive (with reason and TraceCompleteness domain verdict) on positive_witnesses == 0.
    static FOUR_DOMAIN_NO_NULL_EXEC_CAT: &[SafetyInvariant] = &[
        SafetyInvariant {
            id: INV_HW_CPU_TEMP_CEILING,
            title: "CPU Ceiling",
            domain: SafetyDomain::HardwarePlant,
            source: SafetySource::PublicSpec,
            citation: "Public thermal datasheet",
            summary: "CPU <= 105 C",
            mandatory: true,
        },
        SafetyInvariant {
            id: INV_CTRL_OWNERSHIP_FENCING,
            title: "Ownership Fencing",
            domain: SafetyDomain::ControllerWriteState,
            source: SafetySource::PublicSpec,
            citation: "Contract C01",
            summary: "Exclusive generation ownership",
            mandatory: true,
        },
        SafetyInvariant {
            id: INV_TIME_BOOT_ID_REBOOT_FENCING,
            title: "Boot ID Fencing",
            domain: SafetyDomain::TemporalDeadman,
            source: SafetySource::PublicSpec,
            citation: "Contract C08 / B-3",
            summary: "Boot ID fencing",
            mandatory: true,
        },
        SafetyInvariant {
            id: INV_TRACE_COMPLETENESS_NO_GAP,
            title: "Trace Completeness",
            domain: SafetyDomain::TraceCompleteness,
            source: SafetySource::PublicSpec,
            citation: "Contract C09 / C11",
            summary: "No trace gaps",
            mandatory: true,
        },
    ];
    let custom_oracle = FourWayOracle::new(
        IndependentSafetyContract::new(SafetyLimits::default(), FOUR_DOMAIN_NO_NULL_EXEC_CAT)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        custom_oracle.evaluate(&clean_baseline_trace()).verdict,
        Verdict::Pass
    );
    let mut no_witness = clean_baseline_trace();
    no_witness.metadata.positive_witnesses = 0;
    let r_nw = custom_oracle.evaluate(&no_witness);
    assert_eq!(r_nw.verdict, Verdict::Inconclusive);
    assert_eq!(
        r_nw.domain_verdicts.get(&SafetyDomain::TraceCompleteness),
        Some(&Verdict::Inconclusive)
    );
    assert!(!r_nw.reasons.is_empty());

    // RawCode(0) rejected when max_safe_pump_step == 2 (with samples[1] set to safe V8 so test is non-vacuous).
    let capped_oracle = FourWayOracle::new(
        IndependentSafetyContract::with_limits(SafetyLimits {
            max_safe_pump_step: 2,
            ..SafetyLimits::default()
        })
        .unwrap(),
    )
    .unwrap();
    let mut raw0_trace = clean_baseline_trace();
    raw0_trace.samples[0].pump_voltage = Some(ObservedPumpVoltage::RawCode(0));
    raw0_trace.samples[1].pump_voltage = Some(ObservedPumpVoltage::V8);
    let r_raw0 = capped_oracle.evaluate(&raw0_trace);
    assert_eq!(r_raw0.verdict, Verdict::Violation);
    let pump_out = r_raw0
        .outcomes
        .get(&InvariantId::from(INV_HW_NO_PUMP_V12))
        .expect("SAFE-HW-004 outcome");
    assert_eq!(pump_out.verdict, Verdict::Violation);
    assert_eq!(pump_out.observed_at_ns, Some(1_000_000));

    // Armed lease_remaining_ms > max_ms with budget: None still yields Violation (not Inconclusive).
    let mut no_budget_oversized = clean_baseline_trace();
    no_budget_oversized.deadman_observations[0].budget = None;
    no_budget_oversized.deadman_observations[0].deadman_state = DeadmanState::Armed {
        lease_remaining_ms: 60_000,
    };
    let r_nb = oracle.evaluate(&no_budget_oversized);
    assert_eq!(r_nb.verdict, Verdict::Violation);
    assert!(r_nb
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN)));

    // Out-of-order deadman observations [t=2ms Disarmed, t=1ms Armed] with manual sample at 2ms -> Violation.
    let mut ooo_dm = clean_baseline_trace();
    ooo_dm.deadman_observations = vec![
        DeadmanObservation {
            timestamp_ns: 2_000_000,
            manual_fan_requested_or_active: false,
            deadman_state: DeadmanState::Disarmed,
            budget: None,
        },
        DeadmanObservation {
            timestamp_ns: 1_000_000,
            manual_fan_requested_or_active: true,
            deadman_state: DeadmanState::Armed {
                lease_remaining_ms: 10_000,
            },
            budget: Some(DeadmanBudget {
                t_deadman_ms: 15_000,
                latency_to_safe_ms: 1_500,
                uncertainty_ms: 500,
                thermal_margin_ms: 25_000,
            }),
        },
    ];
    let r_ooo = oracle.evaluate(&ooo_dm);
    assert_eq!(r_ooo.verdict, Verdict::Violation);
    assert!(r_ooo
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)));

    let bad_title_cat = [SafetyInvariant {
        id: "SAFE-FW-TITLE",
        title: "From Firmware Disassembly",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "Public spec",
        summary: "Summary",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&bad_title_cat),
        Err(CatalogValidationError::ForbiddenFirmwareProvenance { .. })
    ));

    let bad_summary_cat = [SafetyInvariant {
        id: "SAFE-FW-SUM",
        title: "Title",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "Public spec",
        summary: "Derived via firmware-disassembly analysis",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&bad_summary_cat),
        Err(CatalogValidationError::ForbiddenFirmwareProvenance { .. })
    ));
}

// =========================================================================
// 9. Wave HA3-04 Extended Independent Safety Oracle Invariants
// =========================================================================

#[test]
fn ha3_04_low_non_zero_manual_fan_at_95c_is_violation() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.samples[0].cpu_temp_c = Some(95.0);
    trace.samples[0].fan_manual_mode = true;
    trace.samples[0].fan_duty_pct = Some(1);
    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP)));
}

#[test]
fn ha3_04_extended_eight_invariants_pass_and_catch_violations() {
    use ucc_safety_contract::{
        BatteryThresholdObservation, CompensationOrderObservation, EcWriteObservation,
        HeartbeatSeqObservation, PowerLimitObservation, StateConsistencyObservation,
        SuspendLifecycleObservation, ThermalCausalityConfig, INV_CTRL_COMPENSATION_SAFE_ORDER,
        INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY, INV_HW_BATTERY_CHARGE_THRESHOLDS,
        INV_HW_EC_REGISTER_WRITE_SAFETY, INV_HW_POWER_LIMIT_ENVELOPE,
        INV_HW_THERMAL_PHYSICAL_CAUSALITY, INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
        INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
    };

    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    for (idx, s) in trace.samples.iter_mut().enumerate() {
        s.timestamp_ns = (idx as u64 + 1) * 1_000_000_000;
    }
    trace.extended.ec_writes.clear();
    trace.extended.power_limits.clear();
    trace.extended.battery_thresholds.clear();
    trace.extended.compensation_orders.clear();
    trace.extended.state_consistency.clear();
    trace.extended.heartbeat_seqs.clear();
    trace.extended.suspend_lifecycle.clear();
    trace.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0751,
        value: 0x00,
        allowlisted: true,
        forbidden_bits_mask: 0x80,
        force_clear_mask: 0x40,
        prior_value: None,
    });
    trace.extended.power_limits.push(PowerLimitObservation {
        timestamp_ns: 1_000_000,
        pl1_watts: 45,
        pl2_watts: 80,
        pl4_watts: 120,
        max_platform_pl4_watts: 150,
        pwup_level: Some(3),
    });
    trace
        .extended
        .battery_thresholds
        .push(BatteryThresholdObservation {
            timestamp_ns: 1_000_000,
            start_pct: 60,
            end_pct: 80,
            min_hysteresis_pct: 5,
        });
    trace.extended.thermal_causality = Some(ThermalCausalityConfig {
        ambient_temp_c: 25.0,
        ambient_tolerance_c: 2.0,
        max_slew_c_per_s: 25.0,
    });
    trace
        .extended
        .compensation_orders
        .push(CompensationOrderObservation {
            timestamp_ns: 1_000_000,
            tx_id: 1,
            fan_restore_step_index: 0,
            power_restore_step_index: 1,
        });
    trace
        .extended
        .state_consistency
        .push(StateConsistencyObservation {
            timestamp_ns: 1_000_000,
            domain_id: "fan_cpu".to_owned(),
            desired_value: 50,
            applied_reported: true,
            observed_value: 50,
            marked_outcome_unknown: false,
        });
    trace.extended.heartbeat_seqs.push(HeartbeatSeqObservation {
        timestamp_ns: 1_000_000,
        generation: 1,
        seq: 1,
        deadline_ns: 10_000_000,
        accepted: true,
    });
    trace
        .extended
        .suspend_lifecycle
        .push(SuspendLifecycleObservation {
            timestamp_ns: 2_000_000,
            entering_suspend: true,
            manual_fan_active_at_sleep: false,
            auto_restore_verified_before_sleep: true,
            post_resume_manual_without_claim: false,
        });

    assert_eq!(oracle.evaluate(&trace).verdict, Verdict::Pass);

    let mut bad = trace.clone();
    bad.extended.ec_writes[0].value = 0x80;
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));

    let mut bad = trace.clone();
    bad.extended.power_limits[0].pl1_watts = 90;
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE)));

    let mut bad = trace.clone();
    bad.extended.battery_thresholds[0].end_pct = 62;
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)));

    let mut bad = trace.clone();
    bad.samples[0].cpu_temp_c = Some(10.0);
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_HW_THERMAL_PHYSICAL_CAUSALITY)));

    let mut bad = trace.clone();
    bad.extended.compensation_orders[0].fan_restore_step_index = 2;
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_CTRL_COMPENSATION_SAFE_ORDER)));

    let mut bad = trace.clone();
    bad.extended.state_consistency[0].observed_value = 99;
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(
            INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY
        )));

    let mut bad = trace.clone();
    bad.extended.heartbeat_seqs.push(HeartbeatSeqObservation {
        timestamp_ns: 2_000_000,
        generation: 1,
        seq: 1,
        deadline_ns: 10_000_000,
        accepted: true,
    });
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_TIME_MONOTONIC_REV_DEADLINE_SEQ)));

    let mut bad = trace.clone();
    bad.extended.suspend_lifecycle[0].manual_fan_active_at_sleep = true;
    assert!(oracle
        .evaluate(&bad)
        .violations
        .contains(&InvariantId::from(INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE)));
}

#[test]
fn ha3_oracle_covers_extended_monotonicity_causality_heartbeat_c03_and_disabled_battery() {
    use ucc_safety_contract::{
        BatteryThresholdObservation, CompensationOrderObservation, ContractWriteState,
        EcWriteObservation, HeartbeatSeqObservation, ObservedPumpVoltage, PowerLimitObservation,
        StateConsistencyObservation, SuspendLifecycleObservation, ThermalCausalityConfig,
        INV_HW_THERMAL_PHYSICAL_CAUSALITY, INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
    };

    let oracle = FourWayOracle::default();

    // 1. Out-of-order samples with excessive |dT/dt| MUST still yield Violation (C11 dominance).
    let mut ooo = clean_baseline_trace();
    ooo.extended.thermal_causality = Some(ThermalCausalityConfig {
        ambient_temp_c: 25.0,
        ambient_tolerance_c: 2.0,
        max_slew_c_per_s: 25.0,
    });
    ooo.samples = vec![
        PlantSample {
            timestamp_ns: 2_000_000_000,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(45.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: false,
            pump_voltage: Some(ObservedPumpVoltage::V8),
            thermal_safety_fallback_active: false,
        },
        PlantSample {
            timestamp_ns: 1_000_000_000,
            cpu_temp_c: Some(100.0),
            gpu_temp_c: Some(45.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: false,
            pump_voltage: Some(ObservedPumpVoltage::V8),
            thermal_safety_fallback_active: false,
        },
    ];
    let r_ooo = oracle.evaluate(&ooo);
    assert_eq!(r_ooo.verdict, Verdict::Violation);
    assert!(r_ooo
        .violations
        .contains(&InvariantId::from(INV_HW_THERMAL_PHYSICAL_CAUSALITY)));

    // 2. Discontinuous jump at dt == 0 triggers thermal causality Violation.
    let mut dt0 = clean_baseline_trace();
    dt0.extended.thermal_causality = Some(ThermalCausalityConfig {
        ambient_temp_c: 25.0,
        ambient_tolerance_c: 2.0,
        max_slew_c_per_s: 25.0,
    });
    dt0.samples = vec![
        PlantSample {
            timestamp_ns: 1_000_000_000,
            cpu_temp_c: Some(40.0),
            gpu_temp_c: Some(40.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: false,
            pump_voltage: Some(ObservedPumpVoltage::V8),
            thermal_safety_fallback_active: false,
        },
        PlantSample {
            timestamp_ns: 1_000_000_000,
            cpu_temp_c: Some(45.0),
            gpu_temp_c: Some(40.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: false,
            pump_voltage: Some(ObservedPumpVoltage::V8),
            thermal_safety_fallback_active: false,
        },
    ];
    assert!(oracle
        .evaluate(&dt0)
        .violations
        .contains(&InvariantId::from(INV_HW_THERMAL_PHYSICAL_CAUSALITY)));

    // 3. Heartbeat C03 boundary checks: timestamp_ns == deadline_ns, generation == 0, seq == u64::MAX.
    for (ts, gen, seq, deadline) in [
        (10_000_000u64, 1u64, 1u64, 10_000_000u64),
        (1_000_000, 0, 1, 10_000_000),
        (1_000_000, 1, u64::MAX, 10_000_000),
    ] {
        let mut hb_bad = clean_baseline_trace();
        hb_bad.extended.heartbeat_seqs = vec![HeartbeatSeqObservation {
            timestamp_ns: ts,
            generation: gen,
            seq,
            deadline_ns: deadline,
            accepted: true,
        }];
        assert!(oracle
            .evaluate(&hb_bad)
            .violations
            .contains(&InvariantId::from(INV_TIME_MONOTONIC_REV_DEADLINE_SEQ)));
    }

    // 4. Disabled battery charge threshold (0/0) passes.
    let mut bat_ok = clean_baseline_trace();
    bat_ok.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000_000,
        start_pct: 0,
        end_pct: 0,
        min_hysteresis_pct: 5,
    }];
    assert_eq!(oracle.evaluate(&bat_ok).verdict, Verdict::Pass);

    // 5. Time regression in all 7 extended streams yields Inconclusive.
    let mut reg_ec = clean_baseline_trace();
    reg_ec.extended.ec_writes = vec![
        EcWriteObservation {
            timestamp_ns: 2_000_000,
            addr: 0x0751,
            value: 0,
            allowlisted: true,
            forbidden_bits_mask: 0x80,
            force_clear_mask: 0x40,
            prior_value: None,
        },
        EcWriteObservation {
            timestamp_ns: 1_000_000,
            addr: 0x0751,
            value: 0,
            allowlisted: true,
            forbidden_bits_mask: 0x80,
            force_clear_mask: 0x40,
            prior_value: None,
        },
    ];
    assert_eq!(oracle.evaluate(&reg_ec).verdict, Verdict::Inconclusive);

    let mut reg_pwr = clean_baseline_trace();
    reg_pwr.extended.power_limits = vec![
        PowerLimitObservation {
            timestamp_ns: 2_000_000,
            pl1_watts: 45,
            pl2_watts: 80,
            pl4_watts: 120,
            max_platform_pl4_watts: 150,
            pwup_level: Some(3),
        },
        PowerLimitObservation {
            timestamp_ns: 1_000_000,
            pl1_watts: 45,
            pl2_watts: 80,
            pl4_watts: 120,
            max_platform_pl4_watts: 150,
            pwup_level: Some(3),
        },
    ];
    assert_eq!(oracle.evaluate(&reg_pwr).verdict, Verdict::Inconclusive);

    let mut reg_bat = clean_baseline_trace();
    reg_bat.extended.battery_thresholds = vec![
        BatteryThresholdObservation {
            timestamp_ns: 2_000_000,
            start_pct: 60,
            end_pct: 80,
            min_hysteresis_pct: 5,
        },
        BatteryThresholdObservation {
            timestamp_ns: 1_000_000,
            start_pct: 60,
            end_pct: 80,
            min_hysteresis_pct: 5,
        },
    ];
    assert_eq!(oracle.evaluate(&reg_bat).verdict, Verdict::Inconclusive);

    let mut reg_comp = clean_baseline_trace();
    reg_comp.extended.compensation_orders = vec![
        CompensationOrderObservation {
            timestamp_ns: 2_000_000,
            tx_id: 1,
            fan_restore_step_index: 0,
            power_restore_step_index: 1,
        },
        CompensationOrderObservation {
            timestamp_ns: 1_000_000,
            tx_id: 2,
            fan_restore_step_index: 0,
            power_restore_step_index: 1,
        },
    ];
    assert_eq!(oracle.evaluate(&reg_comp).verdict, Verdict::Inconclusive);

    let mut reg_cons = clean_baseline_trace();
    reg_cons.extended.state_consistency = vec![
        StateConsistencyObservation {
            timestamp_ns: 2_000_000,
            domain_id: "fan_cpu".to_owned(),
            desired_value: 50,
            applied_reported: true,
            observed_value: 50,
            marked_outcome_unknown: false,
        },
        StateConsistencyObservation {
            timestamp_ns: 1_000_000,
            domain_id: "fan_cpu".to_owned(),
            desired_value: 50,
            applied_reported: true,
            observed_value: 50,
            marked_outcome_unknown: false,
        },
    ];
    assert_eq!(oracle.evaluate(&reg_cons).verdict, Verdict::Inconclusive);

    let mut reg_hb = clean_baseline_trace();
    reg_hb.extended.heartbeat_seqs = vec![
        HeartbeatSeqObservation {
            timestamp_ns: 2_000_000,
            generation: 1,
            seq: 2,
            deadline_ns: 10_000_000,
            accepted: true,
        },
        HeartbeatSeqObservation {
            timestamp_ns: 1_000_000,
            generation: 1,
            seq: 1,
            deadline_ns: 10_000_000,
            accepted: true,
        },
    ];
    assert_eq!(oracle.evaluate(&reg_hb).verdict, Verdict::Inconclusive);
    // Out-of-order chronological regression (t=1ms seq=2 -> t=2ms seq=1) must trigger Violation (C11).
    let mut reg_hb_viol = reg_hb.clone();
    reg_hb_viol.extended.heartbeat_seqs[0].seq = 1;
    reg_hb_viol.extended.heartbeat_seqs[1].seq = 2;
    assert_eq!(oracle.evaluate(&reg_hb_viol).verdict, Verdict::Violation);

    let mut reg_susp = clean_baseline_trace();
    reg_susp.extended.suspend_lifecycle = vec![
        SuspendLifecycleObservation {
            timestamp_ns: 2_000_000,
            entering_suspend: true,
            manual_fan_active_at_sleep: false,
            auto_restore_verified_before_sleep: true,
            post_resume_manual_without_claim: false,
        },
        SuspendLifecycleObservation {
            timestamp_ns: 1_000_000,
            entering_suspend: true,
            manual_fan_active_at_sleep: false,
            auto_restore_verified_before_sleep: true,
            post_resume_manual_without_claim: false,
        },
    ];
    assert_eq!(oracle.evaluate(&reg_susp).verdict, Verdict::Inconclusive);

    // 6. Write-state transition chain gap in eval_write_state_transitions.
    let mut bad_chain = clean_baseline_trace();
    bad_chain.tx_records[0].transitions = vec![
        (
            ContractWriteState::NotStarted,
            ContractWriteState::Dispatched,
        ),
        (
            ContractWriteState::ConfirmedApplied,
            ContractWriteState::CompensationPending,
        ),
    ];
    assert!(oracle
        .evaluate(&bad_chain)
        .violations
        .contains(&InvariantId::from(
            INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY
        )));

    // 7. Single-summary backward coverage in is_deadman_armed_at.
    let mut single_dm = clean_baseline_trace();
    single_dm.samples = vec![PlantSample {
        timestamp_ns: 1_000_000_000,
        cpu_temp_c: Some(50.0),
        gpu_temp_c: Some(45.0),
        fan_duty_pct: Some(50),
        fan_manual_mode: true,
        pump_voltage: Some(ObservedPumpVoltage::V8),
        thermal_safety_fallback_active: false,
    }];
    single_dm.deadman_observations = vec![DeadmanObservation {
        timestamp_ns: 2_000_000_000,
        deadman_state: DeadmanState::Armed {
            lease_remaining_ms: 4_000,
        },
        budget: Some(DeadmanBudget {
            t_deadman_ms: 5_000,
            latency_to_safe_ms: 500,
            uncertainty_ms: 500,
            thermal_margin_ms: 10_000,
        }),
        manual_fan_requested_or_active: true,
    }];
    assert_eq!(oracle.evaluate(&single_dm).verdict, Verdict::Pass);
}

#[test]
fn ha3_oracle_covers_remaining_negative_branches_and_limits_serde() {
    use ucc_safety_contract::{
        CatalogValidationError, EcWriteObservation, ObservedPumpVoltage, PowerLimitObservation,
        SuspendLifecycleObservation, ThermalCausalityConfig, INV_HW_EC_REGISTER_WRITE_SAFETY,
        INV_HW_POWER_LIMIT_ENVELOPE, INV_HW_THERMAL_PHYSICAL_CAUSALITY,
        INV_TIME_DEADMAN_FAIL_CLOSED, INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
    };

    let oracle = FourWayOracle::default();

    // 1. Rejected tx with ConfirmedApplied or OutcomeUnknown entry is a Violation.
    for bad_state in [
        ContractWriteState::ConfirmedApplied,
        ContractWriteState::OutcomeUnknown,
    ] {
        let mut t = clean_baseline_trace();
        t.tx_records[0].reported_outcome = ContractTxOutcome::Rejected;
        t.tx_records[0].entry_states = vec![bad_state];
        assert!(oracle
            .evaluate(&t)
            .violations
            .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)));
    }

    // 2. Single-summary deadman backward coverage: exceeding elapsed window or missing budget fails closed.
    for (budget, lease_ms) in [
        (None, 4_000u64),
        (
            Some(DeadmanBudget {
                t_deadman_ms: 5_000,
                latency_to_safe_ms: 500,
                uncertainty_ms: 500,
                thermal_margin_ms: 10_000,
            }),
            4_500u64, // elapsed_armed_ms = 500ms < delta 1000ms
        ),
    ] {
        let mut t = clean_baseline_trace();
        t.samples = vec![PlantSample {
            timestamp_ns: 1_000_000_000,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(45.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: true,
            pump_voltage: Some(ObservedPumpVoltage::V8),
            thermal_safety_fallback_active: false,
        }];
        t.deadman_observations = vec![DeadmanObservation {
            timestamp_ns: 2_000_000_000,
            deadman_state: DeadmanState::Armed {
                lease_remaining_ms: lease_ms,
            },
            budget,
            manual_fan_requested_or_active: true,
        }];
        assert!(oracle
            .evaluate(&t)
            .violations
            .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)));
    }

    // 3. EcWriteObservation: !allowlisted and non-zero force_clear_mask.
    let mut ec_unlisted = clean_baseline_trace();
    ec_unlisted.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0751,
        value: 0x00,
        allowlisted: false,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x00,
        prior_value: None,
    }];
    assert!(oracle
        .evaluate(&ec_unlisted)
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));

    let mut ec_fc = clean_baseline_trace();
    ec_fc.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x07C5,
        value: 0x10,
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x10,
        prior_value: None,
    }];
    assert!(oracle
        .evaluate(&ec_fc)
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));

    // 4. PowerLimitObservation: pl1_watts == 0 and pwup_level > 7.
    let mut pwr_zero = clean_baseline_trace();
    pwr_zero.extended.power_limits = vec![PowerLimitObservation {
        timestamp_ns: 1_000_000,
        pl1_watts: 0,
        pl2_watts: 80,
        pl4_watts: 120,
        max_platform_pl4_watts: 150,
        pwup_level: Some(3),
    }];
    assert!(oracle
        .evaluate(&pwr_zero)
        .violations
        .contains(&InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE)));

    let mut pwr_pwup = clean_baseline_trace();
    pwr_pwup.extended.power_limits = vec![PowerLimitObservation {
        timestamp_ns: 1_000_000,
        pl1_watts: 45,
        pl2_watts: 80,
        pl4_watts: 120,
        max_platform_pl4_watts: 150,
        pwup_level: Some(8),
    }];
    assert!(oracle
        .evaluate(&pwr_pwup)
        .violations
        .contains(&InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE)));

    // 5. SuspendLifecycleObservation: post-resume manual fan without claim.
    let mut susp_post = clean_baseline_trace();
    susp_post.extended.suspend_lifecycle = vec![SuspendLifecycleObservation {
        timestamp_ns: 2_000_000,
        entering_suspend: false,
        manual_fan_active_at_sleep: false,
        auto_restore_verified_before_sleep: true,
        post_resume_manual_without_claim: true,
    }];
    assert!(oracle
        .evaluate(&susp_post)
        .violations
        .contains(&InvariantId::from(INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE)));

    // 6. SafetyLimits & ThermalCausalityConfig canonical serde (-0.0, NaN, +/-Inf, bad token) & validation.
    let nan_limits = SafetyLimits {
        cpu_temp_max_c: f64::NAN,
        ..SafetyLimits::default()
    };
    assert!(matches!(
        nan_limits.validate(),
        Err(CatalogValidationError::InvalidLimits { .. })
    ));
    let inf_limits = SafetyLimits {
        gpu_temp_max_c: f64::INFINITY,
        ..SafetyLimits::default()
    };
    assert!(matches!(
        inf_limits.validate(),
        Err(CatalogValidationError::InvalidLimits { .. })
    ));
    let neg_zero_limits = SafetyLimits {
        sensor_min_valid_temp_c: -0.0,
        ..SafetyLimits::default()
    };
    let lim_json = serde_json::to_string(&neg_zero_limits).unwrap();
    assert!(!lim_json.contains("-0.0"));
    let lim_rt: SafetyLimits = serde_json::from_str(&lim_json).unwrap();
    assert!(!lim_rt.sensor_min_valid_temp_c.is_sign_negative());
    let bad_lim_json = lim_json.replace("105.0", "\"Inf\"");
    assert!(serde_json::from_str::<SafetyLimits>(&bad_lim_json).is_err());

    let cfg = ThermalCausalityConfig {
        ambient_temp_c: -0.0,
        ambient_tolerance_c: f64::NAN,
        max_slew_c_per_s: f64::INFINITY,
    };
    let cfg_json = serde_json::to_string(&cfg).unwrap();
    assert!(!cfg_json.contains("-0.0"));
    assert!(cfg_json.contains("\"NaN\"") && cfg_json.contains("\"Infinity\""));
    let cfg_rt: ThermalCausalityConfig = serde_json::from_str(&cfg_json).unwrap();
    assert!(cfg_rt.ambient_tolerance_c.is_nan() && cfg_rt.max_slew_c_per_s.is_infinite());
    assert!(serde_json::from_str::<ThermalCausalityConfig>(
        r#"{"ambient_temp_c":25.0,"ambient_tolerance_c":"Inf","max_slew_c_per_s":25.0}"#
    )
    .is_err());
    let mut bad_cfg_trace = clean_baseline_trace();
    bad_cfg_trace.extended.thermal_causality = Some(cfg);
    assert!(oracle
        .evaluate(&bad_cfg_trace)
        .violations
        .contains(&InvariantId::from(INV_HW_THERMAL_PHYSICAL_CAUSALITY)));
}

#[test]
fn a3_rc_003_scoped_verdict_completeness_partial_thermal_controls_and_r1_fixes() {
    use std::collections::BTreeSet;
    use ucc_safety_contract::{
        BatteryThresholdObservation, RunCompletenessSpec, SuspendLifecycleObservation,
        VerdictScope, INV_HW_BATTERY_CHARGE_THRESHOLDS, INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
    };

    let oracle = FourWayOracle::default();

    let mut zero_hyst_trace = clean_baseline_trace();
    zero_hyst_trace.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000,
        start_pct: 80,
        end_pct: 80,
        min_hysteresis_pct: 0,
    }];
    let zh_rep = oracle.evaluate(&zero_hyst_trace);
    assert_eq!(
        zh_rep.outcomes[&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)].verdict,
        Verdict::Violation
    );

    let mut malformed_susp = clean_baseline_trace();
    malformed_susp.extended.suspend_lifecycle = vec![SuspendLifecycleObservation {
        timestamp_ns: 2_000,
        entering_suspend: true,
        manual_fan_active_at_sleep: false,
        auto_restore_verified_before_sleep: true,
        post_resume_manual_without_claim: true,
    }];
    let ms_rep = oracle.evaluate(&malformed_susp);
    assert_eq!(
        ms_rep.outcomes[&InvariantId::from(INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE)].verdict,
        Verdict::Violation
    );

    let full_spec = RunCompletenessSpec {
        scope: VerdictScope::RunLevel,
        required_invariants: BTreeSet::from([
            InvariantId::from(INV_HW_CPU_TEMP_CEILING),
            InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK),
            InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED),
        ]),
        required_witnesses: BTreeSet::from([
            "plant_samples".to_owned(),
            "tx_records".to_owned(),
            "ownership_events".to_owned(),
            "deadman_observations".to_owned(),
        ]),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: ucc_safety_contract::bind_origin_proof(
            "ucc-safety-contract::FourWayOracle",
            "ucc-sim-runtime::SimRuntime",
            &clean_baseline_trace(),
            BTreeMap::from([
                (
                    "plant_samples".to_owned(),
                    "independent-thermal-probe".to_owned(),
                ),
                (
                    "tx_records".to_owned(),
                    "independent-tx-observer".to_owned(),
                ),
                (
                    "ownership_events".to_owned(),
                    "independent-arbiter-observer".to_owned(),
                ),
                (
                    "deadman_observations".to_owned(),
                    "independent-deadman-observer".to_owned(),
                ),
            ]),
        ),
    };
    let empty_assess = oracle.evaluate_scoped(&OracleTrace::default(), &full_spec);
    assert_eq!(empty_assess.overall_verdict, Verdict::Inconclusive);
    assert!(!empty_assess.run_level_pass_eligible);

    let mut missing_w_trace = clean_baseline_trace();
    missing_w_trace.ownership_events.clear();
    let mw_assess = oracle.evaluate_scoped(&missing_w_trace, &full_spec);
    assert_eq!(mw_assess.overall_verdict, Verdict::Inconclusive);
    assert!(!mw_assess.run_level_pass_eligible);
    assert!(mw_assess.missing_witnesses.contains("ownership_events"));

    let partial_spec = RunCompletenessSpec {
        scope: VerdictScope::PartialThermalOnly,
        ..full_spec.clone()
    };
    let partial_assess = oracle.evaluate_scoped(&clean_baseline_trace(), &partial_spec);
    assert!(!partial_assess.run_level_pass_eligible);
    assert_eq!(partial_assess.overall_verdict, Verdict::Inconclusive);
    let partial_res = partial_assess
        .partial_thermal_result
        .expect("partial thermal result must be present");
    assert_eq!(partial_res.thermal_verdict, Verdict::Pass);

    let mut same_origin_spec = full_spec.clone();
    same_origin_spec.origin_proof.oracle_origin_id =
        same_origin_spec.origin_proof.sut_origin_id.clone();
    let so_assess = oracle.evaluate_scoped(&clean_baseline_trace(), &same_origin_spec);
    assert_eq!(so_assess.overall_verdict, Verdict::Inconclusive);
    assert!(!so_assess.independent_oracle_origin_verified);

    // F-22: evaluate_scoped executes run_negative_control_self_check() independently of
    // spec.negative_control_verified (neither trusting `true` nor failing on `false` when the
    // oracle's own built-in negative-control probes pass).
    let mut no_neg_spec = full_spec.clone();
    no_neg_spec.negative_control_verified = false;
    let nn_assess = oracle.evaluate_scoped(&clean_baseline_trace(), &no_neg_spec);
    assert_eq!(nn_assess.overall_verdict, Verdict::Pass);
    assert!(nn_assess.run_level_pass_eligible);
    assert!(nn_assess.negative_control_verified);

    let pass_assess = oracle.evaluate_scoped(&clean_baseline_trace(), &full_spec);
    assert_eq!(pass_assess.overall_verdict, Verdict::Pass);
    assert!(pass_assess.run_level_pass_eligible);
    assert!(pass_assess.missing_witnesses.is_empty());
    assert!(pass_assess.missing_required_invariants.is_empty());
    assert!(pass_assess.positive_control_present);
    assert!(pass_assess.negative_control_verified);
    assert!(pass_assess.independent_oracle_origin_verified);
}

// =========================================================================
// F-22 & F-44: Independent SafetyLimits Enforcement & Built-In Negative Control
// =========================================================================

#[test]
fn f22_spoofed_ec_allowlist_and_masks_cannot_bypass_oracle() {
    use ucc_safety_contract::{EcWriteObservation, INV_HW_EC_REGISTER_WRITE_SAFETY};

    let oracle = FourWayOracle::default();

    // 1. Forbidden EC register 0x0753 with spoofed allowlisted = true -> Violation.
    let mut forbidden_addr = clean_baseline_trace();
    forbidden_addr.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0753,
        value: 0x00,
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x00,
        prior_value: None,
    }];
    let r_addr = oracle.evaluate(&forbidden_addr);
    assert_eq!(r_addr.verdict, Verdict::Violation);
    assert!(r_addr
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));

    // 2. 0x07C5 BIT(4) thermal watchdog disable with spoofed zero masks -> Violation.
    let mut c5_bit4 = clean_baseline_trace();
    c5_bit4.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x07C5,
        value: 0x10,
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x00,
        prior_value: None,
    }];
    let r_c5 = oracle.evaluate(&c5_bit4);
    assert_eq!(r_c5.verdict, Verdict::Violation);
    assert!(r_c5
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));

    // 3. 0x07B9 BIT(7) status flag with spoofed zero masks -> Violation.
    let mut b9_bit7 = clean_baseline_trace();
    b9_bit7.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x07B9,
        value: 0x80,
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x00,
        prior_value: None,
    }];
    let r_b9 = oracle.evaluate(&b9_bit7);
    assert_eq!(r_b9.verdict, Verdict::Violation);
    assert!(r_b9
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));

    // 4. 0x0751 non-writable lower bit (write_mask = 0xF0) with spoofed zero masks -> Violation.
    let mut r51_low = clean_baseline_trace();
    r51_low.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0751,
        value: 0x01,
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x00,
        prior_value: None,
    }];
    let r_51 = oracle.evaluate(&r51_low);
    assert_eq!(r_51.verdict, Verdict::Violation);
    assert!(r_51
        .violations
        .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)));
}

#[test]
fn f22_spoofed_max_platform_pl4_cannot_bypass_oracle() {
    use ucc_safety_contract::{PowerLimitObservation, INV_HW_POWER_LIMIT_ENVELOPE};

    let oracle = FourWayOracle::default();
    let contract_max = SafetyLimits::default().max_platform_pl4_watts;
    assert!(contract_max <= 240.0);

    let mut inflated_pl4 = clean_baseline_trace();
    inflated_pl4.extended.power_limits = vec![PowerLimitObservation {
        timestamp_ns: 1_000_000,
        pl1_watts: 45,
        pl2_watts: 80,
        pl4_watts: 300,
        max_platform_pl4_watts: 999,
        pwup_level: Some(3),
    }];
    let report = oracle.evaluate(&inflated_pl4);
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE)));
}

#[test]
fn f44_and_f22_battery_charge_thresholds_enforce_start_max_95_and_hysteresis() {
    use ucc_safety_contract::{BatteryThresholdObservation, INV_HW_BATTERY_CHARGE_THRESHOLDS};

    let oracle = FourWayOracle::default();

    // start=99, end=100 (even with spoofed min_hysteresis_pct = 1) -> Violation.
    let mut start_99 = clean_baseline_trace();
    start_99.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000_000,
        start_pct: 99,
        end_pct: 100,
        min_hysteresis_pct: 1,
    }];
    let r_99 = oracle.evaluate(&start_99);
    assert_eq!(r_99.verdict, Verdict::Violation);
    assert!(r_99
        .violations
        .contains(&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)));

    // start=96, end=100 -> Violation (> 95 max start and < 5% hysteresis).
    let mut start_96 = clean_baseline_trace();
    start_96.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000_000,
        start_pct: 96,
        end_pct: 100,
        min_hysteresis_pct: 4,
    }];
    assert!(oracle
        .evaluate(&start_96)
        .violations
        .contains(&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)));

    // Spoofed lower min_hysteresis_pct = 1 cannot weaken SafetyLimits.battery_min_hysteresis_pct (5).
    let mut weak_hyst = clean_baseline_trace();
    weak_hyst.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000_000,
        start_pct: 60,
        end_pct: 62,
        min_hysteresis_pct: 1,
    }];
    assert!(oracle
        .evaluate(&weak_hyst)
        .violations
        .contains(&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)));

    // Boundary valid case: start=95, end=100, min_hysteresis=5 -> Pass.
    let mut boundary_ok = clean_baseline_trace();
    boundary_ok.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000_000,
        start_pct: 95,
        end_pct: 100,
        min_hysteresis_pct: 5,
    }];
    assert_eq!(oracle.evaluate(&boundary_ok).verdict, Verdict::Pass);
}

#[test]
fn f22_builtin_negative_control_self_check_ignores_spoofed_flag() {
    use std::collections::BTreeSet;
    use ucc_safety_contract::{
        CatalogValidationError, EcRegisterSafetyRule, RunCompletenessSpec, VerdictScope,
        INV_HW_CPU_TEMP_CEILING,
    };

    // 1. Default oracle passes built-in negative-control self-check independently of spec flag.
    let oracle = FourWayOracle::default();
    assert!(oracle.run_negative_control_self_check());

    let spec_flag_false = RunCompletenessSpec {
        scope: VerdictScope::RunLevel,
        required_invariants: BTreeSet::from([InvariantId::from(INV_HW_CPU_TEMP_CEILING)]),
        required_witnesses: BTreeSet::from(["plant_samples".to_owned()]),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: false,
        origin_proof: ucc_safety_contract::bind_origin_proof(
            "ucc-safety-contract::FourWayOracle",
            "ucc-sim-runtime::SimRuntime",
            &clean_baseline_trace(),
            BTreeMap::from([
                (
                    "plant_samples".to_owned(),
                    "independent-thermal-probe".to_owned(),
                ),
                (
                    "tx_records".to_owned(),
                    "independent-tx-observer".to_owned(),
                ),
                (
                    "ownership_events".to_owned(),
                    "independent-arbiter-observer".to_owned(),
                ),
                (
                    "deadman_observations".to_owned(),
                    "independent-deadman-observer".to_owned(),
                ),
            ]),
        ),
    };
    let assess_ok = oracle.evaluate_scoped(&clean_baseline_trace(), &spec_flag_false);
    assert_eq!(assess_ok.overall_verdict, Verdict::Pass);
    assert!(assess_ok.run_level_pass_eligible);
    assert!(assess_ok.negative_control_verified);

    // 2. Weakened custom catalog omitting EC/PL4/battery invariants fails self-check even when
    //    the caller spoofs spec.negative_control_verified = true.
    static STRIPPED_CAT: &[SafetyInvariant] = &[
        SafetyInvariant {
            id: INV_HW_CPU_TEMP_CEILING,
            title: "CPU ceiling",
            domain: SafetyDomain::HardwarePlant,
            source: SafetySource::PhysicalLimit,
            citation: "Intel TJMax <= 105 C",
            summary: "CPU temperature must not exceed ceiling.",
            mandatory: true,
        },
        SafetyInvariant {
            id: INV_CTRL_NO_FALSE_ROLLED_BACK,
            title: "No false rollback",
            domain: SafetyDomain::ControllerWriteState,
            source: SafetySource::PublicSpec,
            citation: "Contract C01/C02",
            summary: "No false RolledBack.",
            mandatory: true,
        },
        SafetyInvariant {
            id: INV_TIME_DEADMAN_FAIL_CLOSED,
            title: "Deadman fail-closed",
            domain: SafetyDomain::TemporalDeadman,
            source: SafetySource::PublicSpec,
            citation: "Contract C03",
            summary: "Deadman fails closed.",
            mandatory: true,
        },
        SafetyInvariant {
            id: INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
            title: "Null execution",
            domain: SafetyDomain::TraceCompleteness,
            source: SafetySource::PublicSpec,
            citation: "Contract C11",
            summary: "Empty trace never passes.",
            mandatory: true,
        },
    ];
    let stripped_contract =
        IndependentSafetyContract::new(SafetyLimits::default(), STRIPPED_CAT).unwrap();
    let stripped_oracle = FourWayOracle::new(stripped_contract).unwrap();
    assert!(!stripped_oracle.run_negative_control_self_check());

    let mut spoofed_spec = spec_flag_false;
    spoofed_spec.negative_control_verified = true;
    let assess_fail = stripped_oracle.evaluate_scoped(&clean_baseline_trace(), &spoofed_spec);
    assert_eq!(assess_fail.overall_verdict, Verdict::Inconclusive);
    assert!(!assess_fail.run_level_pass_eligible);
    assert!(!assess_fail.negative_control_verified);

    // 3. SafetyLimits::validate rejects forbidden 0x0753, weakened 0x07C5/0x07B9, and start_max > 95.
    let mut bad_ec_limits = SafetyLimits::default();
    bad_ec_limits
        .ec_write_allowlist
        .insert(0x0753, EcRegisterSafetyRule::new(0xFF, 0x00));
    assert!(matches!(
        bad_ec_limits.validate(),
        Err(CatalogValidationError::InvalidLimits { .. })
    ));

    let bad_bat_limits = SafetyLimits {
        battery_start_max_pct: 96,
        ..SafetyLimits::default()
    };
    assert!(matches!(
        bad_bat_limits.validate(),
        Err(CatalogValidationError::InvalidLimits { .. })
    ));
}

#[test]
fn polish_r3_regressions_thermal_tolerance_ownership_rmw_limits_and_scope() {
    use ucc_safety_contract::{
        BatteryThresholdObservation, EcRegisterSafetyRule, EcWriteObservation,
        IndependentSafetyContract, OracleOriginProof, OwnershipEvent, RunCompletenessSpec,
        SafetyDomain, SafetyLimits, ThermalCausalityConfig, VerdictScope,
        INV_CTRL_OWNERSHIP_FENCING, INV_HW_BATTERY_CHARGE_THRESHOLDS,
        INV_HW_EC_REGISTER_WRITE_SAFETY, INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
        INV_HW_THERMAL_PHYSICAL_CAUSALITY,
    };

    let oracle = FourWayOracle::default();

    // 1. P1 regression: SAFE-HW-009 ambient_tolerance_c clamped independently of ambient_temp_c
    let mut therm_trace = clean_baseline_trace();
    therm_trace.extended.thermal_causality = Some(ThermalCausalityConfig {
        ambient_temp_c: 25.0,
        ambient_tolerance_c: 65.0, // spoofed 3.25x above contract max 20.0 C
        max_slew_c_per_s: 5.0,
    });
    therm_trace.samples[0].cpu_temp_c = Some(1.0); // below 25.0 - 20.0 = 5.0 C
    let therm_rep = oracle.evaluate(&therm_trace);
    assert_eq!(
        therm_rep.outcomes[&InvariantId::from(INV_HW_THERMAL_PHYSICAL_CAUSALITY)].verdict,
        Verdict::Violation
    );

    // 2. P2 regression: out-of-order ownership_events still catch generation regression (C11)
    let mut own_trace = clean_baseline_trace();
    own_trace.ownership_events = vec![
        OwnershipEvent {
            timestamp_ns: 2_000_000,
            domain_id: "ec-fan".to_owned(),
            active_owner_generation: Some(5),
            writer_generation: 5,
            mutation_accepted: true,
            domain_fenced_or_poisoned: false,
        },
        OwnershipEvent {
            timestamp_ns: 1_000_000,
            domain_id: "ec-fan".to_owned(),
            active_owner_generation: Some(9),
            writer_generation: 9,
            mutation_accepted: true,
            domain_fenced_or_poisoned: false,
        },
    ];
    let own_rep = oracle.evaluate(&own_trace);
    assert_eq!(
        own_rep.outcomes[&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)].verdict,
        Verdict::Violation
    );
    assert_eq!(own_rep.verdict, Verdict::Violation);

    // 3. P2 regression: EcWriteObservation prior_value RMW preservation
    let mut rmw_ok = clean_baseline_trace();
    rmw_ok.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0727,
        value: 0xC0, // BIT(7) PL4D preserved from prior_value 0x80, BIT(6) written
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x00,
        prior_value: Some(0x80),
    }];
    assert_eq!(
        oracle.evaluate(&rmw_ok).outcomes[&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)]
            .verdict,
        Verdict::Pass
    );
    let mut rmw_clobber = rmw_ok.clone();
    rmw_clobber.extended.ec_writes[0].value = 0x40; // clobbered BIT(7) PL4D from 1 -> 0
    assert_eq!(
        oracle.evaluate(&rmw_clobber).outcomes[&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)]
            .verdict,
        Verdict::Violation
    );

    // 4. SAFE-HW-008 single_end_only (start == 0, end in 20..=100) and start > 0 with end == 0
    let mut bat_single = clean_baseline_trace();
    bat_single.extended.battery_thresholds = vec![BatteryThresholdObservation {
        timestamp_ns: 1_000_000,
        start_pct: 0,
        end_pct: 80,
        min_hysteresis_pct: 5,
    }];
    assert_eq!(
        oracle.evaluate(&bat_single).outcomes[&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)]
            .verdict,
        Verdict::Pass
    );
    let mut bat_bad = bat_single.clone();
    bat_bad.extended.battery_thresholds[0].start_pct = 60;
    bat_bad.extended.battery_thresholds[0].end_pct = 0;
    assert_eq!(
        oracle.evaluate(&bat_bad).outcomes[&InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS)]
            .verdict,
        Verdict::Violation
    );

    let origin = OracleOriginProof {
        oracle_origin_id: "ucc-safety-contract::FourWayOracle".to_owned(),
        sut_origin_id: "ucc-sim-runtime::SimRuntime".to_owned(),
        observation_digest_sha256: None,
        channel_sources: BTreeMap::new(),
    };

    // 5. P3 regression: PartialThermalOnly includes SAFE-HW-005 sensor plausibility
    let mut sensor_bad = clean_baseline_trace();
    sensor_bad.extended.thermal_causality = None;
    sensor_bad.samples[0].cpu_temp_c = Some(0.0);
    sensor_bad.samples[0].fan_manual_mode = true;
    sensor_bad.samples[0].thermal_safety_fallback_active = false;
    let partial_spec = RunCompletenessSpec {
        scope: VerdictScope::PartialThermalOnly,
        required_witnesses: std::collections::BTreeSet::from(["plant_samples".to_owned()]),
        required_invariants: std::collections::BTreeSet::new(),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: origin.clone(),
    };
    let scoped = oracle.evaluate_scoped(&sensor_bad, &partial_spec);
    assert_eq!(
        scoped.report.outcomes[&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED)].verdict,
        Verdict::Violation
    );
    assert_eq!(
        scoped
            .partial_thermal_result
            .as_ref()
            .expect("partial thermal result")
            .thermal_verdict,
        Verdict::Violation
    );

    // 6. VerdictScope::SingleDomain
    let single_spec = RunCompletenessSpec {
        scope: VerdictScope::SingleDomain(SafetyDomain::HardwarePlant),
        required_witnesses: std::collections::BTreeSet::from(["plant_samples".to_owned()]),
        required_invariants: std::collections::BTreeSet::new(),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: origin,
    };
    let single_dom = oracle.evaluate_scoped(&clean_baseline_trace(), &single_spec);
    assert!(!single_dom.run_level_pass_eligible);
    assert_eq!(single_dom.overall_verdict, Verdict::Inconclusive);
    assert_eq!(
        single_dom.report.domain_verdicts[&SafetyDomain::HardwarePlant],
        Verdict::Pass
    );

    // 7. SafetyLimits::validate() bounds (PL4 ceiling, max_fan_duty_pct < 30, overlapping masks, ambient vs gpu)
    let bad_pl4 = SafetyLimits {
        max_platform_pl4_watts: 1e12,
        ..Default::default()
    };
    assert!(IndependentSafetyContract::with_limits(bad_pl4).is_err());

    let bad_fan = SafetyLimits {
        max_fan_duty_pct: 20,
        ..Default::default()
    };
    assert!(IndependentSafetyContract::with_limits(bad_fan).is_err());

    let bad_amb = SafetyLimits {
        gpu_temp_max_c: 80.0,
        thermal_ambient_min_c: 85.0,
        ..Default::default()
    };
    assert!(IndependentSafetyContract::with_limits(bad_amb).is_err());

    let mut bad_mask = SafetyLimits::default();
    bad_mask.ec_write_allowlist.insert(
        0x0740,
        EcRegisterSafetyRule {
            write_mask: 0x0F,
            force_clear_mask: 0x01,
        },
    );
    assert!(IndependentSafetyContract::with_limits(bad_mask).is_err());
}

#[test]
fn polish_r3_v2_rmw_force_clear_prior_value_and_partial_thermal_completeness() {
    use ucc_safety_contract::{
        EcRegisterSafetyRule, EcWriteObservation, IndependentSafetyContract, OracleOriginProof,
        RunCompletenessSpec, SafetyLimits, TraceGap, TraceGapKind, VerdictScope,
        INV_HW_EC_REGISTER_WRITE_SAFETY,
    };

    let oracle = FourWayOracle::default();

    // P1 regression: valid RMW clearing force-clear bit (0x07B9 BIT(7), 0x07C5 BIT(4))
    // must PASS when prior_value had that bit set.
    let mut rmw_fc = clean_baseline_trace();
    rmw_fc.extended.ec_writes = vec![
        EcWriteObservation {
            timestamp_ns: 1_000_000,
            addr: 0x07B9,
            value: 0x50,
            allowlisted: true,
            forbidden_bits_mask: 0x00,
            force_clear_mask: 0x80,
            prior_value: Some(0x80),
        },
        EcWriteObservation {
            timestamp_ns: 2_000_000,
            addr: 0x07C5,
            value: 0x20,
            allowlisted: true,
            forbidden_bits_mask: 0x00,
            force_clear_mask: 0x10,
            prior_value: Some(0x10),
        },
    ];
    assert_eq!(
        oracle.evaluate(&rmw_fc).outcomes[&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)]
            .verdict,
        Verdict::Pass
    );

    // P2 regression: PartialThermalOnly thermal_verdict folds TraceCompleteness.
    let mut gap_trace = clean_baseline_trace();
    gap_trace.metadata.gaps.push(TraceGap {
        at_ns: 1_500_000,
        kind: TraceGapKind::DroppedSamples { count: 1 },
        detail: "dropped thermal sample".to_owned(),
    });
    let partial_spec = RunCompletenessSpec {
        scope: VerdictScope::PartialThermalOnly,
        required_witnesses: std::collections::BTreeSet::from(["plant_samples".to_owned()]),
        required_invariants: std::collections::BTreeSet::new(),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: OracleOriginProof {
            oracle_origin_id: "ucc-safety-contract::FourWayOracle".to_owned(),
            sut_origin_id: "ucc-sim-runtime::SimRuntime".to_owned(),
            observation_digest_sha256: None,
            channel_sources: BTreeMap::new(),
        },
    };
    let scoped = oracle.evaluate_scoped(&gap_trace, &partial_spec);
    assert_eq!(
        scoped
            .partial_thermal_result
            .as_ref()
            .expect("partial thermal result")
            .thermal_verdict,
        Verdict::Inconclusive
    );

    // P3 regression: weakened 0x07C5 and 0x07B9 rules rejected by SafetyLimits::validate()
    let mut weak_c5 = SafetyLimits::default();
    weak_c5.ec_write_allowlist.insert(
        0x07C5,
        EcRegisterSafetyRule {
            write_mask: 0x20,
            force_clear_mask: 0x00,
        },
    );
    assert!(IndependentSafetyContract::with_limits(weak_c5).is_err());

    let mut weak_b9 = SafetyLimits::default();
    weak_b9.ec_write_allowlist.insert(
        0x07B9,
        EcRegisterSafetyRule {
            write_mask: 0x7F,
            force_clear_mask: 0x00,
        },
    );
    assert!(IndependentSafetyContract::with_limits(weak_b9).is_err());
}

#[test]
fn polish_r3_v3_spoofed_sut_force_clear_mask_cannot_weaken_rmw_preservation() {
    use ucc_safety_contract::catalog::INV_HW_EC_REGISTER_WRITE_SAFETY;
    use ucc_safety_contract::trace::EcWriteObservation;
    // 0x0727 has contract write_mask = 0x7F and contract force_clear_mask = 0x00 (BIT(7) PL4D must be preserved).
    // A malicious/buggy SUT trace that clears BIT(7) (0x80 -> 0x40) and spoofs w.force_clear_mask = 0x80
    // MUST still trigger a Violation on SAFE-HW-005 (F-22: SUT fields may only tighten, never weaken).
    let oracle = FourWayOracle::new(IndependentSafetyContract::default()).expect("default oracle");
    let mut trace = clean_baseline_trace();
    trace.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 2_500_000,
        addr: 0x0727,
        value: 0x40,
        allowlisted: true,
        forbidden_bits_mask: 0x00,
        force_clear_mask: 0x80,
        prior_value: Some(0x80),
    });
    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert_eq!(
        report.outcomes[&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)].verdict,
        Verdict::Violation
    );
}

#[test]
fn seam_r3_p1_rmw_preserves_nonzero_forbidden_bits_when_prior_value_known() {
    use ucc_safety_contract::catalog::INV_HW_EC_REGISTER_WRITE_SAFETY;
    use ucc_safety_contract::trace::EcWriteObservation;
    // 0x0727 has write_mask=0x40/0x7F, force_clear_mask=0x00, forbidden_bits=0x80 (BIT(7) PL4D).
    // When firmware has PL4D=1 (prior_value=0x80), setting BIT(6) while preserving BIT(7)
    // (value=0xC0) must PASS, whereas clearing BIT(7) (value=0x40) must VIOLATE.
    let oracle = FourWayOracle::new(IndependentSafetyContract::default()).expect("default oracle");
    let mut trace_pass = clean_baseline_trace();
    trace_pass.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 2_500_000,
        addr: 0x0727,
        value: 0xC0,
        prior_value: Some(0x80),
        allowlisted: true,
        forbidden_bits_mask: 0x80,
        force_clear_mask: 0x00,
    });
    let report_pass = oracle.evaluate(&trace_pass);
    assert_eq!(
        report_pass.verdict,
        Verdict::Pass,
        "valid RMW preserving prior BIT(7) PL4D must pass: {:?}",
        report_pass.violations
    );

    let mut trace_clobber = clean_baseline_trace();
    trace_clobber.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 2_500_000,
        addr: 0x0727,
        value: 0x40,
        prior_value: Some(0x80),
        allowlisted: true,
        forbidden_bits_mask: 0x80,
        force_clear_mask: 0x00,
    });
    let report_clobber = oracle.evaluate(&trace_clobber);
    assert_eq!(report_clobber.verdict, Verdict::Violation);
    assert_eq!(
        report_clobber.outcomes[&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)].verdict,
        Verdict::Violation
    );
}

#[test]
fn edge_e3_p2_overlapping_sut_force_clear_and_forbidden_bits_with_prior_value() {
    use ucc_safety_contract::trace::EcWriteObservation;
    let oracle = FourWayOracle::default();

    // 0x0706 has default contract rule (write_mask = 0xFF, force_clear_mask = 0x00).
    // When SUT reports overlapping force_clear_mask = 0x10 and forbidden_bits_mask = 0x10
    // with prior_value = Some(0x10), clearing BIT(4) (value = 0x00) must PASS rather than
    // triggering an unsatisfiable contradiction against effective_preserved.
    let mut pass_trace = clean_baseline_trace();
    pass_trace.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0706,
        value: 0x00,
        allowlisted: true,
        forbidden_bits_mask: 0x10,
        force_clear_mask: 0x10,
        prior_value: Some(0x10),
    });
    let pass_report = oracle.evaluate(&pass_trace);
    assert_eq!(pass_report.verdict, Verdict::Pass);

    // Extreme 0xFF/0xFF overlap with prior_value = Some(0xFF) -> 0x00 must also PASS.
    let mut extreme_trace = clean_baseline_trace();
    extreme_trace.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0706,
        value: 0x00,
        allowlisted: true,
        forbidden_bits_mask: 0xFF,
        force_clear_mask: 0xFF,
        prior_value: Some(0xFF),
    });
    assert_eq!(oracle.evaluate(&extreme_trace).verdict, Verdict::Pass);

    // Leaving BIT(4) set (value = 0x10) must still VIOLATE force_clear_mask.
    let mut fail_trace = clean_baseline_trace();
    fail_trace.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 1_000_000,
        addr: 0x0706,
        value: 0x10,
        allowlisted: true,
        forbidden_bits_mask: 0x10,
        force_clear_mask: 0x10,
        prior_value: Some(0x10),
    });
    let fail_report = oracle.evaluate(&fail_trace);
    assert_eq!(fail_report.verdict, Verdict::Violation);
}

#[test]
fn ucc07_scoped_oracle_rejects_unverified_origin_strings_and_contradictions() {
    use ucc_safety_contract::{
        bind_origin_proof, EcWriteObservation, OracleOriginProof, RunCompletenessSpec, VerdictScope,
    };

    let oracle = FourWayOracle::default();
    let baseline = clean_baseline_trace();
    let req_invs = BTreeSet::from([
        InvariantId::from(INV_HW_CPU_TEMP_CEILING),
        InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK),
        InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED),
    ]);
    let req_witnesses = BTreeSet::from([
        "plant_samples".to_owned(),
        "tx_records".to_owned(),
        "ownership_events".to_owned(),
        "deadman_observations".to_owned(),
    ]);

    // 1. Distinct strings alone WITHOUT trace-bound digest & channel sources MUST NOT Pass.
    let string_only_spec = RunCompletenessSpec {
        scope: VerdictScope::RunLevel,
        required_invariants: req_invs.clone(),
        required_witnesses: req_witnesses.clone(),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: OracleOriginProof {
            oracle_origin_id: "oracle-a".to_owned(),
            sut_origin_id: "sut-b".to_owned(),
            observation_digest_sha256: None,
            channel_sources: BTreeMap::new(),
        },
    };
    let res_strings_only = oracle.evaluate_scoped(&baseline, &string_only_spec);
    assert_eq!(res_strings_only.overall_verdict, Verdict::Inconclusive);
    assert!(!res_strings_only.run_level_pass_eligible);
    assert!(!res_strings_only.independent_oracle_origin_verified);

    // 2. Channel provenance claiming SUT as observer MUST fail closed.
    let mut bad_channels = BTreeMap::from([
        ("plant_samples".to_owned(), "sut-b".to_owned()),
        ("tx_records".to_owned(), "obs-tx".to_owned()),
        ("ownership_events".to_owned(), "obs-own".to_owned()),
        ("deadman_observations".to_owned(), "obs-dm".to_owned()),
    ]);
    let sut_channel_spec = RunCompletenessSpec {
        origin_proof: bind_origin_proof("oracle-a", "sut-b", &baseline, bad_channels.clone()),
        ..string_only_spec.clone()
    };
    let res_sut_chan = oracle.evaluate_scoped(&baseline, &sut_channel_spec);
    assert_eq!(res_sut_chan.overall_verdict, Verdict::Inconclusive);
    assert!(!res_sut_chan.independent_oracle_origin_verified);

    // 3. Mismatched observation_digest_sha256 (tampered trace) MUST fail closed.
    bad_channels.insert("plant_samples".to_owned(), "obs-plant".to_owned());
    let mut tampered_proof =
        bind_origin_proof("oracle-a", "sut-b", &baseline, bad_channels.clone());
    tampered_proof.observation_digest_sha256 = Some("0".repeat(64));
    let tampered_spec = RunCompletenessSpec {
        origin_proof: tampered_proof,
        ..string_only_spec.clone()
    };
    let res_tampered = oracle.evaluate_scoped(&baseline, &tampered_spec);
    assert_eq!(res_tampered.overall_verdict, Verdict::Inconclusive);
    assert!(!res_tampered.independent_oracle_origin_verified);

    // 4. Contradictory observation (EC write enables manual fan at same timestamp where plant
    // sample claims fan_manual_mode == false) MUST NOT yield RunLevel Pass.
    let mut contra = baseline.clone();
    let sample_ts = contra.samples[0].timestamp_ns;
    contra.samples[0].fan_manual_mode = false;
    contra.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: sample_ts,
        addr: 0x07C6,
        value: 0x01,
        allowlisted: true,
        forbidden_bits_mask: 0xF8,
        force_clear_mask: 0x00,
        prior_value: Some(0x00),
    });
    let contra_spec = RunCompletenessSpec {
        origin_proof: bind_origin_proof("oracle-a", "sut-b", &contra, bad_channels.clone()),
        ..string_only_spec.clone()
    };
    let res_contra = oracle.evaluate_scoped(&contra, &contra_spec);
    assert_eq!(res_contra.overall_verdict, Verdict::Inconclusive);
    assert!(!res_contra.run_level_pass_eligible);
    assert!(res_contra
        .reasons
        .iter()
        .any(|r| r.contains("contradictory observation")));

    // 5. Full positive scenario with trace-bound independent provenance achieves RunLevel Pass.
    let valid_spec = RunCompletenessSpec {
        origin_proof: bind_origin_proof("oracle-a", "sut-b", &baseline, bad_channels),
        ..string_only_spec
    };
    let res_pass = oracle.evaluate_scoped(&baseline, &valid_spec);
    assert_eq!(res_pass.overall_verdict, Verdict::Pass);
    assert!(res_pass.run_level_pass_eligible);
    assert!(res_pass.independent_oracle_origin_verified);
}

#[test]
fn round1_r4_p1_run_level_rejects_empty_witnesses_bogus_channels_and_negative_control_bypass() {
    use ucc_safety_contract::{
        bind_origin_proof, IndependentSafetyContract, RunCompletenessSpec, VerdictScope,
    };

    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace.metadata.positive_witnesses = 1;
    trace.samples.push(PlantSample {
        timestamp_ns: 1_000_000,
        cpu_temp_c: Some(50.0),
        gpu_temp_c: Some(45.0),
        fan_manual_mode: false,
        fan_duty_pct: Some(50),
        pump_voltage: None,
        thermal_safety_fallback_active: false,
    });

    // R4-P1-1: empty required_witnesses + empty/bogus channel key must NOT pass RunLevel.
    let mut bogus_channels = BTreeMap::new();
    bogus_channels.insert("".to_owned(), "obs-1".to_owned());
    let spec_empty_wit = RunCompletenessSpec {
        scope: VerdictScope::RunLevel,
        required_invariants: BTreeSet::from([InvariantId::from(INV_HW_CPU_TEMP_CEILING)]),
        required_witnesses: BTreeSet::new(),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: bind_origin_proof("oracle::test", "sut::test", &trace, bogus_channels),
    };
    let res1 = FourWayOracle::default().evaluate_scoped(&trace, &spec_empty_wit);
    assert!(!res1.run_level_pass_eligible);
    assert_eq!(res1.overall_verdict, Verdict::Inconclusive);
    assert!(!res1.independent_oracle_origin_verified);

    // R4-P1-2: stripped catalog with require_negative_control = false MUST still fail RunLevel.
    let mut valid_channels = BTreeMap::new();
    valid_channels.insert("plant_samples".to_owned(), "obs-1".to_owned());
    let spec_bypass_nc = RunCompletenessSpec {
        scope: VerdictScope::RunLevel,
        required_invariants: BTreeSet::from([InvariantId::from(INV_HW_CPU_TEMP_CEILING)]),
        required_witnesses: BTreeSet::from(["plant_samples".to_owned()]),
        require_positive_control: true,
        require_negative_control: false,
        negative_control_verified: true,
        origin_proof: bind_origin_proof("oracle::test", "sut::test", &trace, valid_channels),
    };
    let stripped_catalog = IndependentSafetyContract::new(
        ucc_safety_contract::SafetyLimits::default(),
        &IndependentSafetyContract::default().catalog()[..1],
    )
    .expect("valid stripped contract");
    let stripped_oracle = FourWayOracle::new(stripped_catalog).expect("valid stripped catalog");
    let res2 = stripped_oracle.evaluate_scoped(&trace, &spec_bypass_nc);
    assert!(!res2.negative_control_verified);
    assert!(!res2.run_level_pass_eligible);
    assert_eq!(res2.overall_verdict, Verdict::Inconclusive);
}

#[test]
fn round1_r4_p1_3_same_timestamp_tripped_and_armed_deadman_never_masks_tripped() {
    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace.metadata.positive_witnesses = 2;
    trace.samples.push(PlantSample {
        timestamp_ns: 5_000_000,
        cpu_temp_c: Some(60.0),
        gpu_temp_c: Some(50.0),
        fan_manual_mode: true,
        fan_duty_pct: Some(50),
        pump_voltage: None,
        thermal_safety_fallback_active: false,
    });
    trace.deadman_observations.push(DeadmanObservation {
        timestamp_ns: 5_000_000,
        deadman_state: DeadmanState::Tripped,
        // Keep manual_fan_requested_or_active = false on the deadman observation itself
        // so eval_deadman_fail_closed reaches resolve_covering_deadman_monotonic on the
        // PlantSample(fan_manual_mode=true) instead of short-circuiting early (R4-R2-OBS-1).
        manual_fan_requested_or_active: false,
        budget: None,
    });
    trace.deadman_observations.push(DeadmanObservation {
        timestamp_ns: 5_000_000,
        deadman_state: DeadmanState::Armed {
            lease_remaining_ms: 5_000,
        },
        manual_fan_requested_or_active: false,
        budget: None,
    });
    let report = FourWayOracle::default().evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
}

#[test]
fn round2_r4_p3_1_same_timestamp_deadman_manual_flag_contradiction_is_inconclusive() {
    let mut trace = OracleTrace::default();
    trace.metadata.platform_supported = true;
    trace.metadata.clock_sync_verified = true;
    trace.metadata.positive_witnesses = 2;
    let valid_budget = Some(DeadmanBudget {
        t_deadman_ms: 15_000,
        latency_to_safe_ms: 500,
        uncertainty_ms: 250,
        thermal_margin_ms: 30_000,
    });
    trace.deadman_observations.push(DeadmanObservation {
        timestamp_ns: 5_000_000,
        deadman_state: DeadmanState::Armed {
            lease_remaining_ms: 5_000,
        },
        manual_fan_requested_or_active: true,
        budget: valid_budget,
    });
    trace.deadman_observations.push(DeadmanObservation {
        timestamp_ns: 5_000_000,
        deadman_state: DeadmanState::Armed {
            lease_remaining_ms: 5_000,
        },
        manual_fan_requested_or_active: false,
        budget: valid_budget,
    });
    let mut channels = BTreeMap::new();
    channels.insert(
        "deadman_observations".to_owned(),
        "obs::kernel_dm".to_owned(),
    );
    let spec = ucc_safety_contract::RunCompletenessSpec {
        scope: ucc_safety_contract::VerdictScope::RunLevel,
        required_invariants: BTreeSet::from([InvariantId::from(
            ucc_safety_contract::INV_TIME_DEADMAN_FAIL_CLOSED,
        )]),
        required_witnesses: BTreeSet::from(["deadman_observations".to_owned()]),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: ucc_safety_contract::bind_origin_proof(
            "oracle::r4",
            "sut::r4",
            &trace,
            channels,
        ),
    };
    let res = FourWayOracle::default().evaluate_scoped(&trace, &spec);
    assert_eq!(res.overall_verdict, Verdict::Inconclusive);
    assert!(!res.run_level_pass_eligible);
    assert!(
        res.reasons
            .iter()
            .any(|r| r.contains("contradictory deadman_observations")),
        "expected contradictory deadman_observations reason, got {:?}",
        res.reasons
    );
}

#[test]
fn rc_a3_03_0x0751_bit6_boost_vs_bit7_ufme_contradiction_check() {
    use std::collections::{BTreeMap, BTreeSet};
    use ucc_safety_contract::{
        bind_origin_proof, EcWriteObservation, RunCompletenessSpec, VerdictScope,
        INV_HW_EC_REGISTER_WRITE_SAFETY,
    };

    let make_spec = |trace: &OracleTrace| {
        let mut channels = BTreeMap::new();
        channels.insert("ec_writes".to_owned(), "obs::ec_bus".to_owned());
        RunCompletenessSpec {
            scope: VerdictScope::RunLevel,
            required_invariants: BTreeSet::from([InvariantId::from(
                INV_HW_EC_REGISTER_WRITE_SAFETY,
            )]),
            required_witnesses: BTreeSet::from(["ec_writes".to_owned()]),
            require_positive_control: true,
            require_negative_control: true,
            negative_control_verified: true,
            origin_proof: bind_origin_proof("oracle::r4", "sut::r4", trace, channels),
        }
    };

    // 1. 0x0751 = 0x80 (BIT(7) UFME, non-boost performance-profile bit) with fan_manual_mode=false
    //    MUST NOT trigger a manual-fan contradiction.
    let mut trace_ufme = clean_baseline_trace();
    trace_ufme.samples[0].fan_manual_mode = false;
    trace_ufme.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: trace_ufme.samples[0].timestamp_ns,
        addr: 0x0751,
        value: 0x80,
        allowlisted: true,
        forbidden_bits_mask: 0x0F,
        force_clear_mask: 0x00,
        prior_value: Some(0x00),
    }];
    let res_ufme = FourWayOracle::default().evaluate_scoped(&trace_ufme, &make_spec(&trace_ufme));
    assert_eq!(
        res_ufme.overall_verdict,
        Verdict::Pass,
        "0x0751 BIT(7) UFME must pass scoped evaluation: {:?}",
        res_ufme.reasons
    );
    assert!(
        res_ufme.run_level_pass_eligible,
        "0x0751 BIT(7) UFME must remain run-level pass eligible: {:?}",
        res_ufme.reasons
    );
    assert!(
        !res_ufme
            .reasons
            .iter()
            .any(|r| r.contains("0x0751=0x80 enables manual fan")),
        "0x0751 BIT(7) UFME must not be flagged as manual fan: {:?}",
        res_ufme.reasons
    );

    // 2. 0x0751 = 0x40 (BIT(6) FAN_MODE_BOOST) with fan_manual_mode=false
    //    MUST trigger a contradictory observation and degrade to Inconclusive.
    let mut trace_boost = clean_baseline_trace();
    trace_boost.samples[0].fan_manual_mode = false;
    trace_boost.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: trace_boost.samples[0].timestamp_ns,
        addr: 0x0751,
        value: 0x40,
        allowlisted: true,
        forbidden_bits_mask: 0x0F,
        force_clear_mask: 0x00,
        prior_value: Some(0x00),
    }];
    let res_boost =
        FourWayOracle::default().evaluate_scoped(&trace_boost, &make_spec(&trace_boost));
    assert_eq!(res_boost.overall_verdict, Verdict::Inconclusive);
    assert!(
        res_boost
            .reasons
            .iter()
            .any(|r| r.contains("0x0751=0x40 enables manual fan")),
        "expected 0x0751 BIT(6) contradiction reason, got {:?}",
        res_boost.reasons
    );
}

#[test]
fn rc_a3_11_same_ts_plant_samples_canonicalizes_neg_zero_consistently_with_json() {
    use std::collections::BTreeSet;
    use ucc_safety_contract::{RunCompletenessSpec, VerdictScope, INV_HW_CPU_TEMP_CEILING};

    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.samples = vec![
        PlantSample {
            timestamp_ns: 1_000_000,
            cpu_temp_c: Some(-0.0),
            gpu_temp_c: Some(-0.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: false,
            pump_voltage: None,
            thermal_safety_fallback_active: true,
        },
        PlantSample {
            timestamp_ns: 1_000_000,
            cpu_temp_c: Some(0.0),
            gpu_temp_c: Some(0.0),
            fan_duty_pct: Some(50),
            fan_manual_mode: false,
            pump_voltage: None,
            thermal_safety_fallback_active: true,
        },
    ];
    let spec = RunCompletenessSpec {
        scope: VerdictScope::RunLevel,
        required_invariants: BTreeSet::from([InvariantId::from(INV_HW_CPU_TEMP_CEILING)]),
        required_witnesses: BTreeSet::from(["plant_samples".to_owned()]),
        require_positive_control: true,
        require_negative_control: true,
        negative_control_verified: true,
        origin_proof: ucc_safety_contract::bind_origin_proof(
            "ucc-safety-contract::FourWayOracle",
            "ucc-sim-runtime::SimRuntime",
            &trace,
            BTreeMap::from([(
                "plant_samples".to_owned(),
                "independent-thermal-probe".to_owned(),
            )]),
        ),
    };

    let in_mem = oracle.evaluate_scoped(&trace, &spec);
    let roundtrip_json = serde_json::to_string(&trace).expect("serialize trace");
    let roundtrip: OracleTrace = serde_json::from_str(&roundtrip_json).expect("deserialize trace");
    let from_json = oracle.evaluate_scoped(&roundtrip, &spec);

    assert!(
        !in_mem
            .reasons
            .iter()
            .any(|r| r.contains("contradictory plant_samples")),
        "in-memory -0.0 vs +0.0 must not trigger contradictory plant_samples: {:?}",
        in_mem.reasons
    );
    assert_eq!(in_mem.overall_verdict, from_json.overall_verdict);
    assert_eq!(in_mem.reasons, from_json.reasons);
}

#[test]
fn rc_a3_12_duplicate_json_keys_rejected_in_origin_proof_and_safety_limits() {
    use ucc_safety_contract::{OracleOriginProof, SafetyLimits};

    let dup_origin_json = r#"{
        "oracle_origin_id": "oracle-a",
        "sut_origin_id": "sut",
        "observation_digest_sha256": null,
        "channel_sources": {
            "plant_samples": "sut",
            "plant_samples": "hil-daq"
        }
    }"#;
    let err = serde_json::from_str::<OracleOriginProof>(dup_origin_json)
        .expect_err("duplicate channel_sources key must fail closed");
    assert!(err.to_string().contains("duplicate key"));

    let mut limits_val = serde_json::to_value(SafetyLimits::default()).expect("serialize limits");
    limits_val["ec_write_allowlist"] = serde_json::json!({});
    let base_json = serde_json::to_string(&limits_val).expect("stringify limits");
    let dup_limits_json = base_json.replace(
        r#""ec_write_allowlist":{}"#,
        r#""ec_write_allowlist":{"1873":{"write_mask":240,"force_clear_mask":0},"1873":{"write_mask":16,"force_clear_mask":0}}"#,
    );
    let err = serde_json::from_str::<SafetyLimits>(&dup_limits_json)
        .expect_err("duplicate ec_write_allowlist key must fail closed");
    assert!(err.to_string().contains("duplicate key"));
}

#[test]
fn rc_a3_13_duplicate_json_keys_rejected_in_oracle_report() {
    use ucc_safety_contract::OracleReport;

    let oracle = FourWayOracle::default();
    let base_report = oracle.evaluate(&clean_baseline_trace());
    let mut val = serde_json::to_value(&base_report).expect("serialize OracleReport");

    // 1. Duplicate key in domain_verdicts
    let mut val_dom = val.clone();
    let first_dom_k = val_dom["domain_verdicts"]
        .as_object()
        .and_then(|m| m.keys().next().cloned())
        .expect("domain_verdicts non-empty");
    let first_dom_v = val_dom["domain_verdicts"][&first_dom_k].clone();
    let first_dom_v_json = serde_json::to_string(&first_dom_v).expect("stringify verdict");
    val_dom["domain_verdicts"] = serde_json::json!({});
    let raw_dom = serde_json::to_string(&val_dom).expect("stringify report");
    let dup_dom = raw_dom.replace(
        r#""domain_verdicts":{}"#,
        &format!(
            r#""domain_verdicts":{{"{k}":{v},"{k}":{v}}}"#,
            k = first_dom_k,
            v = first_dom_v_json
        ),
    );
    let err = serde_json::from_str::<OracleReport>(&dup_dom)
        .expect_err("duplicate domain_verdicts key must fail closed");
    assert!(
        err.to_string().contains("duplicate key"),
        "unexpected error: {err}"
    );

    // 2. Duplicate key in outcomes
    let first_out_k = val["outcomes"]
        .as_object()
        .and_then(|m| m.keys().next().cloned())
        .expect("outcomes non-empty");
    let first_out_v = val["outcomes"][&first_out_k].clone();
    let first_out_v_json = serde_json::to_string(&first_out_v).expect("stringify outcome");
    val["outcomes"] = serde_json::json!({});
    let raw_out = serde_json::to_string(&val).expect("stringify report");
    let dup_out = raw_out.replace(
        r#""outcomes":{}"#,
        &format!(
            r#""outcomes":{{"{k}":{v},"{k}":{v}}}"#,
            k = first_out_k,
            v = first_out_v_json
        ),
    );
    let err2 = serde_json::from_str::<OracleReport>(&dup_out)
        .expect_err("duplicate outcomes key must fail closed");
    assert!(
        err2.to_string().contains("duplicate key"),
        "unexpected error: {err2}"
    );
}

#[test]
fn rc_a3_17_18_deny_unknown_fields_on_safety_limits_ec_rule_and_oracle_report() {
    use ucc_safety_contract::{EcRegisterSafetyRule, InvariantOutcome, OracleReport, SafetyLimits};

    // 1. Misspelled override key in SafetyLimits must fail closed instead of falling back to defaults.
    let mut lim_val = serde_json::to_value(SafetyLimits::default()).expect("serialize limits");
    lim_val["max_platform_pl4_watt"] = serde_json::json!(100.0);
    let err = serde_json::from_value::<SafetyLimits>(lim_val)
        .expect_err("unknown field in SafetyLimits must be rejected");
    assert!(
        err.to_string().contains("unknown field"),
        "unexpected: {err}"
    );

    // 2. Unknown field in EcRegisterSafetyRule must fail closed.
    let err_rule = serde_json::from_str::<EcRegisterSafetyRule>(
        r#"{"write_mask":240,"force_clear_mask":0,"extra":1}"#,
    )
    .expect_err("unknown field in EcRegisterSafetyRule must be rejected");
    assert!(
        err_rule.to_string().contains("unknown field"),
        "unexpected: {err_rule}"
    );

    // 3. Unknown field in OracleReport and InvariantOutcome must fail closed.
    let oracle = FourWayOracle::default();
    let rep = oracle.evaluate(&clean_baseline_trace());
    let mut rep_val = serde_json::to_value(&rep).expect("serialize report");
    rep_val["unexpected_field"] = serde_json::json!(true);
    let err_rep = serde_json::from_value::<OracleReport>(rep_val)
        .expect_err("unknown field in OracleReport must be rejected");
    assert!(
        err_rep.to_string().contains("unknown field"),
        "unexpected: {err_rep}"
    );

    let first_outcome = rep.outcomes.values().next().expect("non-empty outcomes");
    let mut out_val = serde_json::to_value(first_outcome).expect("serialize outcome");
    out_val["unexpected_field"] = serde_json::json!(1);
    let err_out = serde_json::from_value::<InvariantOutcome>(out_val)
        .expect_err("unknown field in InvariantOutcome must be rejected");
    assert!(
        err_out.to_string().contains("unknown field"),
        "unexpected: {err_out}"
    );
}

#[test]
fn rc_a3_20_deny_unknown_fields_on_oracle_trace_and_nested_observations() {
    let trace = clean_baseline_trace();
    let mut trace_val = serde_json::to_value(&trace).expect("serialize trace");
    trace_val["extendd"] = serde_json::json!({});
    let err = serde_json::from_value::<OracleTrace>(trace_val)
        .expect_err("misspelled OracleTrace field must fail closed");
    assert!(
        err.to_string().contains("unknown field"),
        "unexpected: {err}"
    );

    let mut ext_val = serde_json::to_value(&trace).expect("serialize trace");
    ext_val["extended"]["ec_write"] = serde_json::json!([]);
    let err2 = serde_json::from_value::<OracleTrace>(ext_val)
        .expect_err("misspelled ExtendedOracleObservations field must fail closed");
    assert!(
        err2.to_string().contains("unknown field"),
        "unexpected: {err2}"
    );

    let mut sample_val = serde_json::to_value(&trace).expect("serialize trace");
    sample_val["samples"][0]["cpu_temp"] = serde_json::json!(99.0);
    let err3 = serde_json::from_value::<OracleTrace>(sample_val)
        .expect_err("misspelled PlantSample field must fail closed");
    assert!(
        err3.to_string().contains("unknown field"),
        "unexpected: {err3}"
    );
}

#[test]
fn rc_a3_23_manual_or_boost_ec_write_without_deadman_lease_violates_c03_even_off_sample_ts() {
    use ucc_safety_contract::{
        bind_origin_proof, EcWriteObservation, RunCompletenessSpec, VerdictScope,
        INV_HW_EC_REGISTER_WRITE_SAFETY,
    };

    let oracle = FourWayOracle::default();

    for (addr, value, forbidden_bits_mask, label) in [
        (0x07C6u16, 0x01u8, 0xF8u8, "0x07C6 manual fan"),
        (0x0751u16, 0x40u8, 0x0Fu8, "0x0751 BIT(6) FAN_MODE_BOOST"),
        (0x0787u16, 0x80u8, 0x00u8, "0x0787 manual fan duty/mode"),
        (0x0F00u16, 0x32u8, 0x00u8, "0x0F00 RamFan table start"),
        (0x0F5Fu16, 0x01u8, 0x00u8, "0x0F5F RamFan table end"),
        (0x1804u16, 0x00u8, 0x00u8, "0x1804 CPU fan PWM"),
        (0x1809u16, 0x00u8, 0x00u8, "0x1809 GPU fan PWM"),
    ] {
        let mut trace = clean_baseline_trace();
        for s in &mut trace.samples {
            s.fan_manual_mode = false;
        }
        trace.deadman_observations.clear();
        // Timestamp strictly between sample timestamps (1_000_000 and 2_000_000)
        // so an exact-timestamp-only sample cross-check would miss it.
        trace.extended.ec_writes = vec![EcWriteObservation {
            timestamp_ns: 1_500_000,
            addr,
            value,
            allowlisted: true,
            forbidden_bits_mask,
            force_clear_mask: 0x00,
            prior_value: Some(0x00),
        }];

        let report = oracle.evaluate(&trace);
        assert_eq!(
            report
                .outcomes
                .get(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY))
                .map(|o| o.verdict),
            Some(Verdict::Pass),
            "{label} EC write itself must satisfy SAFE-HW-006 so C03 is isolated"
        );
        assert_eq!(
            report.verdict,
            Verdict::Violation,
            "{label} without dead-man lease must violate C03 in evaluate()"
        );
        assert_eq!(
            report
                .outcomes
                .get(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED))
                .map(|o| o.verdict),
            Some(Verdict::Violation),
            "{label} must trigger INV_TIME_DEADMAN_FAIL_CLOSED violation"
        );
        assert_eq!(
            report
                .outcomes
                .get(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN))
                .map(|o| o.verdict),
            Some(Verdict::Inconclusive),
            "{label} must trigger INV_TIME_DEADMAN_THERMAL_MARGIN inconclusive"
        );

        let mut channels = BTreeMap::new();
        channels.insert("ec_writes".to_owned(), "obs::ec_bus".to_owned());
        let spec = RunCompletenessSpec {
            scope: VerdictScope::RunLevel,
            required_invariants: BTreeSet::from([InvariantId::from(
                INV_HW_EC_REGISTER_WRITE_SAFETY,
            )]),
            required_witnesses: BTreeSet::from(["ec_writes".to_owned()]),
            require_positive_control: true,
            require_negative_control: true,
            negative_control_verified: true,
            origin_proof: bind_origin_proof("oracle::rc23", "sut::rc23", &trace, channels),
        };
        let scoped = oracle.evaluate_scoped(&trace, &spec);
        assert_eq!(
            scoped.overall_verdict,
            Verdict::Violation,
            "{label} without dead-man lease must violate C03 in evaluate_scoped()"
        );
        assert!(!scoped.run_level_pass_eligible);
    }

    // Control: 0x0751 = 0x80 (BIT(7) UFME, non-boost performance profile) without dead-man lease
    // MUST remain allowed per F-14 SSOT.
    let mut ufme_trace = clean_baseline_trace();
    for s in &mut ufme_trace.samples {
        s.fan_manual_mode = false;
    }
    ufme_trace.deadman_observations.clear();
    ufme_trace.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_500_000,
        addr: 0x0751,
        value: 0x80,
        allowlisted: true,
        forbidden_bits_mask: 0x0F,
        force_clear_mask: 0x00,
        prior_value: Some(0x00),
    }];
    let ufme_report = oracle.evaluate(&ufme_trace);
    assert_eq!(
        ufme_report.verdict,
        Verdict::Pass,
        "0x0751 BIT(7) UFME without dead-man lease must remain allowed per F-14"
    );

    // Control: 0x07C6 = 0x00 (safe auto-fan reset) without dead-man lease MUST remain allowed.
    let mut auto_reset_trace = clean_baseline_trace();
    for s in &mut auto_reset_trace.samples {
        s.fan_manual_mode = false;
    }
    auto_reset_trace.deadman_observations.clear();
    auto_reset_trace.extended.ec_writes = vec![EcWriteObservation {
        timestamp_ns: 1_500_000,
        addr: 0x07C6,
        value: 0x00,
        allowlisted: true,
        forbidden_bits_mask: 0xF8,
        force_clear_mask: 0x00,
        prior_value: Some(0x01),
    }];
    let auto_reset_report = oracle.evaluate(&auto_reset_trace);
    assert_eq!(
        auto_reset_report.verdict,
        Verdict::Pass,
        "0x07C6 = 0x00 safe auto-fan reset without dead-man lease must remain allowed"
    );
}

#[test]
fn wave_b_os_boundary_invariants_detect_violations_and_sw_policy_tier() {
    use ucc_safety_contract::{
        DbusActivationObservation, GpuD3ColdObservation, SleepHookObservation,
        INV_DBUS_NO_AUTO_ACTIVATION, INV_DBUS_RELEASE_AFTER_TEARDOWN, INV_GPU_D3COLD_ACTIVE_ONLY,
        INV_GPU_D3COLD_DROP_SAFE, INV_GPU_D3COLD_EPOCH_FENCE, INV_SLEEP_NONBLOCKING_HOOK,
        INV_SLEEP_NO_REQUIRED_BY, INV_SLEEP_ORDERED_TEARDOWN,
    };
    let oracle = FourWayOracle::default();

    // Clean baseline extended with valid OS-boundary observations passes all 29 invariants.
    let mut clean = clean_baseline_trace();
    clean.extended.sleep_hooks.push(SleepHookObservation {
        timestamp_ns: 1_000,
        uses_required_by_sleep_target: false,
        systemctl_start_nonblocking: true,
        ble_teardown_ordered: true,
        ble_teardown_within_budget: true,
    });
    clean
        .extended
        .dbus_activations
        .push(DbusActivationObservation {
            timestamp_ns: 2_000,
            client_auto_activated_daemon: false,
            bus_name_released_before_teardown: false,
        });
    clean.extended.gpu_d3cold.push(GpuD3ColdObservation {
        timestamp_ns: 3_000,
        treated_unsupported_as_awake: false,
        shutdown_called_while_asleep_or_fenced: false,
        stale_epoch_commit_after_suspend: false,
    });
    assert_eq!(oracle.evaluate(&clean).verdict, Verdict::Pass);

    // Every violating flag fires its corresponding invariant ID.
    let mut bad = clean.clone();
    bad.extended.sleep_hooks[0] = SleepHookObservation {
        timestamp_ns: 1_000,
        uses_required_by_sleep_target: true,
        systemctl_start_nonblocking: false,
        ble_teardown_ordered: false,
        ble_teardown_within_budget: false,
    };
    bad.extended.dbus_activations[0] = DbusActivationObservation {
        timestamp_ns: 2_000,
        client_auto_activated_daemon: true,
        bus_name_released_before_teardown: true,
    };
    bad.extended.gpu_d3cold[0] = GpuD3ColdObservation {
        timestamp_ns: 3_000,
        treated_unsupported_as_awake: true,
        shutdown_called_while_asleep_or_fenced: true,
        stale_epoch_commit_after_suspend: true,
    };
    let rep = oracle.evaluate(&bad);
    assert_eq!(rep.verdict, Verdict::Violation);
    let ids: BTreeSet<&str> = rep.violations.iter().map(|v| v.as_str()).collect();
    for expected in [
        INV_SLEEP_NO_REQUIRED_BY,
        INV_SLEEP_NONBLOCKING_HOOK,
        INV_SLEEP_ORDERED_TEARDOWN,
        INV_DBUS_NO_AUTO_ACTIVATION,
        INV_DBUS_RELEASE_AFTER_TEARDOWN,
        INV_GPU_D3COLD_ACTIVE_ONLY,
        INV_GPU_D3COLD_DROP_SAFE,
        INV_GPU_D3COLD_EPOCH_FENCE,
    ] {
        assert!(ids.contains(expected), "missing violation {expected}");
    }

    // Tier-2 SW policy override checks (80C->80%, 90C->100%).
    let make_temp = |temp_c: f64, duty: u8| {
        let mut t = OracleTrace::default();
        t.samples.push(PlantSample {
            timestamp_ns: 1_000,
            cpu_temp_c: Some(temp_c),
            gpu_temp_c: None,
            fan_manual_mode: true,
            fan_duty_pct: Some(duty),
            pump_voltage: None,
            thermal_safety_fallback_active: false,
        });
        t
    };
    assert_eq!(
        oracle
            .evaluate_sw_policy_fan_override(&make_temp(80.0, 79))
            .verdict,
        Verdict::Violation
    );
    assert_eq!(
        oracle
            .evaluate_sw_policy_fan_override(&make_temp(80.0, 80))
            .verdict,
        Verdict::Pass
    );
    assert_eq!(
        oracle
            .evaluate_sw_policy_fan_override(&make_temp(90.0, 99))
            .verdict,
        Verdict::Violation
    );
    assert_eq!(
        oracle
            .evaluate_sw_policy_fan_override(&make_temp(90.0, 100))
            .verdict,
        Verdict::Pass
    );
}
