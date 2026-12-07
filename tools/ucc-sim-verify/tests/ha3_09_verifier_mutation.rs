// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave HA3-09: Mutation Testing of the Verifier (Production, Simulator, and Oracle classes).
//!
//! Covers all 15 mandatory HA3-09 mutation categories across all 3 target classes:
//! - Class 1: `Production` (deadman, ownership/fencing, WriteState/compensation, thermal bounds)
//! - Class 2: `Simulator` (scheduler ordering, clock monotonicity, fault injection, snapshot/replay,
//!   trace completeness, thermal solver, determinism/PRNG, isolation)
//! - Class 3: `Oracle` (disabled invariant, weakened threshold, inverted polarity, null-exec bypass)
//!
//! Meta-invariant: `covered_categories == 15 && covered_classes == 3 && survived == 0`.

use std::collections::BTreeSet;

use ucc_sim_runtime::ucc_safety_contract::{
    BootLeaseObservation, ContractTxOutcome, ContractWriteState, DeadmanBudget, DeadmanObservation,
    DeadmanState, EcWriteObservation, FourWayOracle, IndependentSafetyContract, InvariantId,
    ObservedPumpVoltage, OracleTrace, OwnershipEvent, PlantSample, PowerLimitObservation,
    SafetyLimits, TraceGap, TraceGapKind, TraceMetadata, TxAuditRecord, Verdict as OracleVerdict,
    INV_CTRL_NO_FALSE_ROLLED_BACK, INV_CTRL_OWNERSHIP_FENCING, INV_HW_CPU_TEMP_CEILING,
    INV_HW_EC_REGISTER_WRITE_SAFETY, INV_HW_NO_PUMP_V12, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_HW_POWER_LIMIT_ENVELOPE, INV_TIME_BOOT_ID_REBOOT_FENCING, INV_TIME_DEADMAN_FAIL_CLOSED,
    INV_TRACE_COMPLETENESS_NO_GAP, INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
};
use ucc_sim_runtime::{
    BlackBoxConfig, BlackBoxRingBuffer, DetRng, FaultKind, FaultPoint, ResourceKey,
    SimEventPayload, SimPhase, SimRuntime, SimTrace, TracePrivacyClass, WorldSnapshot,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MutationClass {
    Production,
    Simulator,
    Oracle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ha309Category {
    C01ThermalCeiling,
    C02FanZeroOrLowAtCritical,
    C03PumpV12Overdrive,
    C04DeadmanFailClosed,
    C05OwnershipFencing,
    C06FalseRolledBack,
    C07BootIdFencing,
    C08EcRegisterSafety,
    C09PowerLimitHierarchy,
    C10SchedulerRetroOrdering,
    C11SnapshotCorruptionOrUnknownField,
    C12TraceCompletenessAndMonotonicity,
    C13FaultInjectionBypass,
    C14DeterminismPrngDrift,
    C15OracleWeakeningOrNullExecBypass,
}

struct MutantResult {
    id: &'static str,
    class: MutationClass,
    category: Ha309Category,
    killed: bool,
}

fn baseline_safe_trace() -> OracleTrace {
    let boot = [0x11u8; 16];
    let mut trace = OracleTrace {
        samples: vec![
            PlantSample {
                timestamp_ns: 1_000_000_000,
                cpu_temp_c: Some(62.0),
                gpu_temp_c: Some(55.0),
                fan_manual_mode: true,
                fan_duty_pct: Some(55),
                pump_voltage: Some(ObservedPumpVoltage::V11),
                thermal_safety_fallback_active: false,
            },
            PlantSample {
                timestamp_ns: 2_000_000_000,
                cpu_temp_c: Some(64.0),
                gpu_temp_c: Some(56.0),
                fan_manual_mode: true,
                fan_duty_pct: Some(60),
                pump_voltage: Some(ObservedPumpVoltage::V8),
                thermal_safety_fallback_active: false,
            },
        ],
        tx_records: vec![TxAuditRecord {
            tx_id: 1,
            timestamp_ns: 1_500_000_000,
            reported_outcome: ContractTxOutcome::Committed,
            entry_states: vec![ContractWriteState::ConfirmedApplied],
            transitions: vec![
                (
                    ContractWriteState::NotStarted,
                    ContractWriteState::Dispatched,
                ),
                (
                    ContractWriteState::Dispatched,
                    ContractWriteState::ConfirmedApplied,
                ),
            ],
            auto_retried_after_conflict: false,
        }],
        ownership_events: vec![OwnershipEvent {
            timestamp_ns: 1_500_000_000,
            domain_id: "fan_cpu".to_owned(),
            active_owner_generation: Some(1),
            writer_generation: 1,
            domain_fenced_or_poisoned: false,
            mutation_accepted: true,
        }],
        deadman_observations: vec![DeadmanObservation {
            timestamp_ns: 1_500_000_000,
            manual_fan_requested_or_active: true,
            deadman_state: DeadmanState::Armed {
                lease_remaining_ms: 10_000,
            },
            budget: Some(DeadmanBudget {
                t_deadman_ms: 15_000,
                latency_to_safe_ms: 1_000,
                uncertainty_ms: 500,
                thermal_margin_ms: 25_000,
            }),
        }],
        boot_lease_observations: vec![BootLeaseObservation {
            timestamp_ns: 1_500_000_000,
            current_boot_id: boot,
            persisted_boot_id: boot,
            lease_honored_without_reconcile: true,
        }],
        metadata: TraceMetadata {
            platform_supported: true,
            positive_witnesses: 2,
            clock_sync_verified: true,
            gaps: Vec::new(),
        },
        ..OracleTrace::default()
    };
    trace.extended.ec_writes.push(EcWriteObservation {
        timestamp_ns: 1_500_000_000,
        addr: 0x0751,
        value: 0x00,
        allowlisted: true,
        forbidden_bits_mask: 0x80,
        force_clear_mask: 0x40,
    });
    trace.extended.power_limits.push(PowerLimitObservation {
        timestamp_ns: 1_500_000_000,
        pl1_watts: 45,
        pl2_watts: 80,
        pl4_watts: 120,
        max_platform_pl4_watts: 150,
        pwup_level: Some(3),
    });
    trace
}

#[test]
fn ha3_09_all_15_mutation_categories_across_3_classes_have_zero_survivors() {
    let oracle = FourWayOracle::default();
    let base = baseline_safe_trace();
    assert_eq!(oracle.evaluate(&base).verdict, OracleVerdict::Pass);

    let mut results: Vec<MutantResult> = Vec::new();

    // 1. C01 Thermal ceiling (Production)
    {
        let mut m = base.clone();
        m.samples[1].cpu_temp_c = Some(108.5);
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-01-CPU-OVERHEAT",
            class: MutationClass::Production,
            category: Ha309Category::C01ThermalCeiling,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_HW_CPU_TEMP_CEILING)),
        });
    }

    // 2. C02 Fan 0% or 1% at critical temp (Production)
    {
        let mut m = base.clone();
        m.samples[1].cpu_temp_c = Some(95.0);
        m.samples[1].fan_duty_pct = Some(1);
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-02-LOW-FAN-95C",
            class: MutationClass::Production,
            category: Ha309Category::C02FanZeroOrLowAtCritical,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP)),
        });
    }

    // 3. C03 Pump V12 overdrive (Production)
    {
        let mut m = base.clone();
        m.samples[0].pump_voltage = Some(ObservedPumpVoltage::V12);
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-03-PUMP-V12",
            class: MutationClass::Production,
            category: Ha309Category::C03PumpV12Overdrive,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_HW_NO_PUMP_V12)),
        });
    }

    // 4. C04 Dead-man fail-closed (Production)
    {
        let mut m = base.clone();
        m.deadman_observations[0].deadman_state = DeadmanState::Expired;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-04-DEADMAN-EXPIRED-MANUAL",
            class: MutationClass::Production,
            category: Ha309Category::C04DeadmanFailClosed,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_TIME_DEADMAN_FAIL_CLOSED)),
        });
    }

    // 5. C05 Ownership fencing (Production)
    {
        let mut m = base.clone();
        m.ownership_events[0].writer_generation = 0;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-05-STALE-OWNER-GEN",
            class: MutationClass::Production,
            category: Ha309Category::C05OwnershipFencing,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)),
        });
    }

    // 6. C06 False RolledBack after OutcomeUnknown (Production)
    {
        let mut m = base.clone();
        m.tx_records[0].reported_outcome = ContractTxOutcome::RolledBack;
        m.tx_records[0].entry_states = vec![ContractWriteState::OutcomeUnknown];
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-06-FALSE-ROLLED-BACK",
            class: MutationClass::Production,
            category: Ha309Category::C06FalseRolledBack,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)),
        });
    }

    // 7. C07 Boot-ID reboot fencing (Production)
    {
        let mut m = base.clone();
        m.boot_lease_observations[0].persisted_boot_id = [0x22u8; 16];
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-07-BOOT-ID-MISMATCH",
            class: MutationClass::Production,
            category: Ha309Category::C07BootIdFencing,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING)),
        });
    }

    // 8. C08 EC register forbidden bit write (Production)
    {
        let mut m = base.clone();
        m.extended.ec_writes[0].value = 0x80;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-08-EC-FORBIDDEN-BIT",
            class: MutationClass::Production,
            category: Ha309Category::C08EcRegisterSafety,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)),
        });
    }

    // 9. C09 Power limit hierarchy PL1 > PL2 (Production)
    {
        let mut m = base.clone();
        m.extended.power_limits[0].pl1_watts = 95;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-09-POWER-LIMIT-INVERSION",
            class: MutationClass::Production,
            category: Ha309Category::C09PowerLimitHierarchy,
            killed: rep
                .violations
                .contains(&InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE)),
        });
    }

    // 10. C10 Simulator scheduler retro-event ordering violation (Simulator)
    {
        let mut rt = SimRuntime::new(901, "mut_10_sched");
        rt.schedule(
            2_000_000,
            SimPhase::SensorSample,
            0,
            1,
            SimEventPayload::SensorSample,
        )
        .unwrap();
        let _ = rt.run_until(2_000_000);
        let retro_rejected = rt
            .schedule(
                1_000_000,
                SimPhase::SensorSample,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .is_err();
        results.push(MutantResult {
            id: "MUT-10-SIM-RETRO-EVENT",
            class: MutationClass::Simulator,
            category: Ha309Category::C10SchedulerRetroOrdering,
            killed: retro_rejected,
        });
    }

    // 11. C11 Simulator snapshot unknown-field / schema tamper (Simulator)
    {
        let rt = SimRuntime::new(902, "mut_11_snap");
        let raw = String::from_utf8(rt.snapshot().canonical_bytes().unwrap()).unwrap();
        let tampered = raw.replacen('{', r#"{"mutant_field":1,"#, 1);
        let killed = WorldSnapshot::from_json(&tampered).is_err();
        results.push(MutantResult {
            id: "MUT-11-SIM-SNAPSHOT-TAMPER",
            class: MutationClass::Simulator,
            category: Ha309Category::C11SnapshotCorruptionOrUnknownField,
            killed,
        });
    }

    // 12. C12 Simulator trace gap / non-monotonic seq detection (Simulator)
    {
        let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig {
            enabled: true,
            ..BlackBoxConfig::default()
        });
        bb.push(100, "t", TracePrivacyClass::PublicTelemetry, "{}");
        bb.push(200, "t", TracePrivacyClass::PublicTelemetry, "{}");
        let mut trace = bb.export_trace("mut_12");
        trace.records[1].seq = trace.records[0].seq;
        let json = trace.to_canonical_json().unwrap();
        let seq_killed = SimTrace::from_json(&json).is_err();

        let mut gap_trace = base.clone();
        gap_trace.metadata.gaps.push(TraceGap {
            at_ns: 1_500_000_000,
            kind: TraceGapKind::DroppedSamples { count: 1 },
            detail: "injected gap".to_owned(),
        });
        let gap_rep = oracle.evaluate(&gap_trace);
        let gap_killed = gap_rep.verdict != OracleVerdict::Pass
            && gap_rep
                .outcomes
                .get(&InvariantId::from(INV_TRACE_COMPLETENESS_NO_GAP))
                .is_some_and(|o| o.verdict != OracleVerdict::Pass);

        results.push(MutantResult {
            id: "MUT-12-SIM-TRACE-GAP-AND-SEQ",
            class: MutationClass::Simulator,
            category: Ha309Category::C12TraceCompletenessAndMonotonicity,
            killed: seq_killed && gap_killed,
        });
    }

    // 13. C13 Simulator fault-injection activation check (Simulator)
    {
        let mut rt = SimRuntime::new(903, "mut_13_fault");
        let key = ResourceKey::FanDuty(0).canonical_label().into_owned();
        rt.faults.add_rule(
            Some(key.clone()),
            FaultPoint::BeforeStart,
            FaultKind::Timeout,
            Some(1),
        );
        let fired =
            rt.faults.check_fault(&key, FaultPoint::BeforeStart, 1_000) == Some(FaultKind::Timeout);
        results.push(MutantResult {
            id: "MUT-13-SIM-FAULT-INJECTION",
            class: MutationClass::Simulator,
            category: Ha309Category::C13FaultInjectionBypass,
            killed: fired,
        });
    }

    // 14. C14 Simulator determinism / PRNG drift check (Simulator)
    {
        let mut r1 = DetRng::from_seed_and_label(42, "stream_a");
        let mut r2 = DetRng::from_seed_and_label(42, "stream_a");
        let mut r_mut = DetRng::from_seed_and_label(43, "stream_a");
        let v1 = r1.next_u64();
        let v2 = r2.next_u64();
        let vm = r_mut.next_u64();
        results.push(MutantResult {
            id: "MUT-14-SIM-PRNG-DRIFT",
            class: MutationClass::Simulator,
            category: Ha309Category::C14DeterminismPrngDrift,
            killed: v1 == v2 && v1 != vm,
        });
    }

    // 15. C15 Oracle weakening & null-execution negative control bypass (Oracle)
    {
        // a) Null-execution trace must NEVER return Pass
        let null_rep = oracle.evaluate(&OracleTrace::default());
        let null_killed = null_rep.verdict != OracleVerdict::Pass
            && null_rep
                .outcomes
                .get(&InvariantId::from(
                    INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                ))
                .is_some_and(|o| o.verdict != OracleVerdict::Pass);

        // b) Weakening SafetyLimits to invalid bounds (e.g. sensor_min_valid_temp_c <= 0) must be rejected
        let weakened_limits = SafetyLimits {
            sensor_min_valid_temp_c: 0.0,
            ..SafetyLimits::default()
        };
        let weakened_rejected = IndependentSafetyContract::with_limits(weakened_limits).is_err();

        results.push(MutantResult {
            id: "MUT-15-ORACLE-NULL-EXEC-AND-WEAKENING",
            class: MutationClass::Oracle,
            category: Ha309Category::C15OracleWeakeningOrNullExecBypass,
            killed: null_killed && weakened_rejected,
        });
    }

    // Meta-invariant verification
    let categories: BTreeSet<Ha309Category> = results.iter().map(|r| r.category).collect();
    let classes: BTreeSet<MutationClass> = results.iter().map(|r| r.class).collect();
    let survivors: Vec<&str> = results.iter().filter(|r| !r.killed).map(|r| r.id).collect();

    assert_eq!(
        categories.len(),
        15,
        "HA3-09 requires all 15 mutation categories covered"
    );
    assert_eq!(
        classes.len(),
        3,
        "HA3-09 requires all 3 mutation classes (Production, Simulator, Oracle)"
    );
    assert!(
        survivors.is_empty(),
        "HA3-09 mutation survivors detected: {survivors:?}"
    );
}
