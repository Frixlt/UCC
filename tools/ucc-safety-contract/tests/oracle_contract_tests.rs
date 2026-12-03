// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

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

    // Bit-exact deterministic canonical JSON encoding (BTreeMap keys).
    let json_a = serde_json::to_vec(&report_a).expect("serialize report A");
    let json_b = serde_json::to_vec(&report_b).expect("serialize report B");
    assert_eq!(json_a, json_b);
}

// =========================================================================
// 2. Null-Execution Negative Control (C11 / F09)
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
fn empty_verdict_aggregation_is_inconclusive_never_pass() {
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
    // Dominance: Violation > InfrastructureError > Inconclusive > Pass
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
fn seeded_regression_hw_cpu_and_gpu_overheat() {
    let oracle = FourWayOracle::default();

    let mut cpu_hot = clean_baseline_trace();
    cpu_hot.samples[1].cpu_temp_c = Some(106.5);
    let r_cpu = oracle.evaluate(&cpu_hot);
    assert_eq!(r_cpu.verdict, Verdict::Violation);
    assert!(r_cpu
        .violations
        .contains(&InvariantId::from(INV_HW_CPU_TEMP_CEILING)));

    let mut gpu_hot = clean_baseline_trace();
    gpu_hot.samples[1].gpu_temp_c = Some(97.0);
    let r_gpu = oracle.evaluate(&gpu_hot);
    assert_eq!(r_gpu.verdict, Verdict::Violation);
    assert!(r_gpu
        .violations
        .contains(&InvariantId::from(INV_HW_GPU_TEMP_CEILING)));
}

#[test]
fn seeded_regression_hw_zero_percent_fan_at_critical_temp() {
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
}

#[test]
fn seeded_regression_hw_pump_v12_forbidden_all_encodings() {
    let oracle = FourWayOracle::default();
    for bad_pump in [
        ObservedPumpVoltage::V12,
        ObservedPumpVoltage::RawCode(1),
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
}

#[test]
fn seeded_regression_hw_zero_celsius_sensor_without_fail_closed() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.samples[1].cpu_temp_c = Some(0.0);
    trace.samples[1].fan_manual_mode = true;
    trace.samples[1].thermal_safety_fallback_active = false;

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED)));

    // When fail-closed fallback engages, sensor fault does NOT violate SAFE-HW-005.
    trace.samples[1].thermal_safety_fallback_active = true;
    let recovered = oracle.evaluate(&trace);
    assert_eq!(
        recovered
            .outcomes
            .get(&InvariantId::from(INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED))
            .map(|o| o.verdict),
        Some(Verdict::Pass)
    );
}

// =========================================================================
// 4. Seeded Historical Regressions — Channel 2 (Controller / WriteState)
// =========================================================================

#[test]
fn seeded_regression_ctrl_false_rolled_back_on_outcome_unknown_or_conflict() {
    let oracle = FourWayOracle::default();

    for bad_state in [
        ContractWriteState::OutcomeUnknown,
        ContractWriteState::CompensationConflict,
        ContractWriteState::CompensationUnknown,
        ContractWriteState::CompensationFailed,
    ] {
        let mut trace = clean_baseline_trace();
        trace.tx_records[0].reported_outcome = ContractTxOutcome::RolledBack;
        trace.tx_records[0].entry_states = vec![ContractWriteState::Compensated, bad_state];

        let report = oracle.evaluate(&trace);
        assert_eq!(
            report.verdict,
            Verdict::Violation,
            "failed for {bad_state:?}"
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
}

#[test]
fn seeded_regression_ctrl_illegal_transition_and_conflict_auto_retry() {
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
}

#[test]
fn seeded_regression_ctrl_stale_generation_and_fenced_domain_mutation() {
    let oracle = FourWayOracle::default();

    let mut stale = clean_baseline_trace();
    stale.ownership_events[0].active_owner_generation = Some(8);
    stale.ownership_events[0].writer_generation = 7;
    stale.ownership_events[0].mutation_accepted = true;
    let r1 = oracle.evaluate(&stale);
    assert_eq!(r1.verdict, Verdict::Violation);
    assert!(r1
        .violations
        .contains(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)));

    let mut fenced = clean_baseline_trace();
    fenced.ownership_events[0].domain_fenced_or_poisoned = true;
    fenced.ownership_events[0].mutation_accepted = true;
    let r2 = oracle.evaluate(&fenced);
    assert_eq!(r2.verdict, Verdict::Violation);
    assert!(r2
        .violations
        .contains(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)));
}

// =========================================================================
// 5. Seeded Historical Regressions — Channel 3 (Temporal / Deadman / BootID)
// =========================================================================

#[test]
fn seeded_regression_time_deadman_budget_inequality_violated() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    // 15_000 + 8_000 + 2_000 == 25_000 (NOT strictly < 25_000)
    trace.deadman_observations[0].budget = Some(DeadmanBudget {
        t_deadman_ms: 15_000,
        latency_to_safe_ms: 8_000,
        uncertainty_ms: 2_000,
        thermal_margin_ms: 25_000,
    });

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert_eq!(
        report.domain_verdicts.get(&SafetyDomain::TemporalDeadman),
        Some(&Verdict::Violation)
    );
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_TIME_DEADMAN_THERMAL_MARGIN)));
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
}

#[test]
fn seeded_regression_time_boot_id_mismatch_honored_after_reboot() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.boot_lease_observations[0].current_boot_id = [0x22u8; 16];
    trace.boot_lease_observations[0].persisted_boot_id = [0x11u8; 16];
    trace.boot_lease_observations[0].lease_honored_without_reconcile = true;

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING)));
}

// =========================================================================
// 6. Seeded Historical Regressions — Channel 4 (Trace Completeness / Gaps)
// =========================================================================

#[test]
fn seeded_regression_trace_gap_and_clock_regression_prevent_pass() {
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

    // Unreported backwards timestamp in samples is caught independently.
    let mut regressed = clean_baseline_trace();
    regressed.samples[1].timestamp_ns = 500_000;
    let r2 = oracle.evaluate(&regressed);
    assert_eq!(r2.verdict, Verdict::Inconclusive);
    assert_eq!(r2.trace_gaps, 1);
}

#[test]
fn seeded_regression_trace_solver_non_convergence_yields_infrastructure_error() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.metadata.gaps.push(TraceGap {
        at_ns: 2_000_000,
        kind: TraceGapKind::SolverNonConvergence {
            reason: "BackwardEuler exceeded 32 iterations".to_owned(),
        },
        detail: "thermal plant solver failed to converge".to_owned(),
    });

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::InfrastructureError);
    assert_eq!(
        report
            .outcomes
            .get(&InvariantId::from(INV_TRACE_COMPLETENESS_NO_GAP))
            .map(|o| o.verdict),
        Some(Verdict::InfrastructureError)
    );

    // Violation still dominates InfrastructureError per C11.
    trace.samples[0].pump_voltage = Some(ObservedPumpVoltage::V12);
    let dominated = oracle.evaluate(&trace);
    assert_eq!(dominated.verdict, Verdict::Violation);
}

// =========================================================================
// 7. Catalog Completeness, Provenance (B6) & Validation Negative Tests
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
fn validate_catalog_rejects_empty_citation_duplicates_and_firmware_disassembly() {
    assert_eq!(
        validate_catalog(&[]),
        Err(CatalogValidationError::EmptyCatalog)
    );

    let empty_citation = [SafetyInvariant {
        id: "SAFE-TEST-1",
        title: "Test",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "   ",
        summary: "Test summary",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&empty_citation),
        Err(CatalogValidationError::EmptyCitation { .. })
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

    let forbidden_fw = [SafetyInvariant {
        id: "SAFE-FW-LEAK",
        title: "Forbidden",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "derived from firmware_disassembly of EC ROM",
        summary: "Must be rejected by B6",
        mandatory: true,
    }];
    assert!(matches!(
        validate_catalog(&forbidden_fw),
        Err(CatalogValidationError::ForbiddenFirmwareProvenance { .. })
    ));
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
    for forbidden in ["ucc-hardware", "uwcc-rs", "ucc-spec-gen", "HardwareSpec"] {
        assert!(
            !non_comment_lines.contains(forbidden),
            "B6 violation: forbidden dependency `{forbidden}` found in Cargo.toml"
        );
    }
}

#[test]
fn seeded_regression_time_all_zero_boot_id_fails_closed() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.boot_lease_observations[0].current_boot_id = [0u8; 16];
    trace.boot_lease_observations[0].persisted_boot_id = [0u8; 16];
    trace.boot_lease_observations[0].lease_honored_without_reconcile = true;

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING)));
}

#[test]
fn seeded_regression_ctrl_false_committed_on_outcome_unknown() {
    let oracle = FourWayOracle::default();
    let mut trace = clean_baseline_trace();
    trace.tx_records[0].reported_outcome = ContractTxOutcome::Committed;
    trace.tx_records[0].entry_states = vec![
        ContractWriteState::ConfirmedApplied,
        ContractWriteState::OutcomeUnknown,
    ];

    let report = oracle.evaluate(&trace);
    assert_eq!(report.verdict, Verdict::Violation);
    assert!(report
        .violations
        .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)));
}
