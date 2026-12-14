// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! Wave HA3-09: Verifier & Safety-Contract Negative Input / Fault-Injection Suite
//! (15 fault categories across 3 target classes).
//!
//! Scope note (`F-51`): this suite is a deterministic negative-input and fault-injection
//! test harness for the verifier, simulator, and `FourWayOracle` safety contract — it is
//! NOT an automated AST source-mutation testing run (such as `cargo-mutants`) and does not
//! claim a 100% AST mutation kill rate.
//!
//! Covers all 15 HA3-09 negative-input / fault-injection categories across 3 target classes:
//! - Class 1 (`Production`): exercises real `ucc_core::clock::BootTimestamp`, real
//!   `SimRuntime::execute_profile_tx` / `ProfileTxController` fault-compensation paths, and
//!   `FourWayOracle` safety contracts on physical/EC/power/deadman/ownership fault injections.
//! - Class 2 (`Simulator`): exercises scheduler retro-event rejection, snapshot unknown-field
//!   tamper detection, trace gap / seq monotonicity, fault-injection activation vs bypass check,
//!   and `WorldSnapshot` SHA-256 drift detection under PRNG seed perturbation.
//! - Class 3 (`Oracle`): exercises oracle configuration fault checks (omitting mandatory
//!   `TraceCompleteness` from a custom catalog still cannot bypass null-execution negative control;
//!   weakening `SafetyLimits` fails validation; removing a hardware invariant from a custom catalog
//!   visibly changes violation detection compared to `DEFAULT_SAFETY_CATALOG`).
//!
//! Meta-invariant: `covered_categories == 15 && covered_classes == 3 && undetected_faults == 0`.

use std::collections::BTreeSet;

use ucc_core::clock::BootTimestamp;
use ucc_sim_runtime::ucc_safety_contract::{
    BootLeaseObservation, ContractTxOutcome, ContractWriteState, DeadmanBudget, DeadmanObservation,
    DeadmanState, EcWriteObservation, FourWayOracle, IndependentSafetyContract, InvariantId,
    ObservedPumpVoltage, OracleTrace, OwnershipEvent, PlantSample, PowerLimitObservation,
    SafetyDomain, SafetyInvariant, SafetyLimits, SafetySource, TraceGap, TraceGapKind,
    TraceMetadata, TxAuditRecord, Verdict as OracleVerdict, DEFAULT_SAFETY_CATALOG,
    INV_CTRL_NO_FALSE_ROLLED_BACK, INV_CTRL_OWNERSHIP_FENCING, INV_HW_CPU_TEMP_CEILING,
    INV_HW_EC_REGISTER_WRITE_SAFETY, INV_HW_NO_PUMP_V12, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_HW_POWER_LIMIT_ENVELOPE, INV_TIME_BOOT_ID_REBOOT_FENCING, INV_TIME_DEADMAN_FAIL_CLOSED,
    INV_TRACE_COMPLETENESS_NO_GAP,
};
use ucc_sim_runtime::{
    AwakeInstant, BlackBoxConfig, BlackBoxRingBuffer, FaultKind, FaultPoint, OpDeadline,
    ProfileTxStep, ResourceKey, ResourceValue, SimEventPayload, SimPhase, SimRuntime, SimTrace,
    TracePrivacyClass, TxOutcome, WorldSnapshot,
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
        prior_value: None,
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

    // 1. C01 Thermal ceiling (Production / Plant)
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

    // 2. C02 Fan 1% at 95 C severe temp (Real `ucc_core::fan::FanCurve` + `domain_guards` + Oracle SAFE-HW-003)
    {
        let bad_curve = [
            (40, 20),
            (50, 30),
            (60, 40),
            (70, 50),
            (80, 60),
            (85, 70),
            (90, 1),
            (95, 1),
        ];
        let guard_rejected =
            ucc_sim_verify::domain_guards::validate_ramfan_curve(&bad_curve).is_err();
        let prod_curve_rejected = ucc_core::fan::FanCurve::new(
            bad_curve
                .iter()
                .map(|&(temp, speed)| ucc_core::fan::FanPoint {
                    temp: i32::from(temp),
                    speed,
                })
                .collect(),
        )
        .is_err();
        let mut m = base.clone();
        m.samples[1].cpu_temp_c = Some(95.0);
        m.samples[1].fan_duty_pct = Some(1);
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-02-LOW-FAN-95C",
            class: MutationClass::Production,
            category: Ha309Category::C02FanZeroOrLowAtCritical,
            killed: guard_rejected
                && prod_curve_rejected
                && rep
                    .violations
                    .contains(&InvariantId::from(INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP)),
        });
    }

    // 3. C03 Pump V12 overdrive (Real `ucc_core::fan::PumpVoltage` + Oracle)
    {
        let core_rejected = ucc_core::fan::PumpVoltage::from_discrete_code(1).is_err();
        let mut m = base.clone();
        m.samples[0].pump_voltage = Some(ObservedPumpVoltage::V12);
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-03-PUMP-V12",
            class: MutationClass::Production,
            category: Ha309Category::C03PumpV12Overdrive,
            killed: core_rejected
                && rep
                    .violations
                    .contains(&InvariantId::from(INV_HW_NO_PUMP_V12)),
        });
    }

    // 4. C04 Dead-man fail-closed (Production / Dead-Man)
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

    // 5. C05 Ownership fencing (Real `SimExecutionPorts::dispatch` + Oracle)
    {
        use ucc_sim_runtime::ports::{
            AuthToken, CommandPort, DispatchReject, EffectCommand, SimExecutionPorts, WriteOrigin,
        };
        let mut ports = SimExecutionPorts::new(5);
        let stale_auth = AuthToken {
            principal: "stale-mut-05".to_owned(),
            owner_generation: 0,
            authorized: true,
        };
        let cmd = EffectCommand {
            tx_id: 1,
            resource: ResourceKey::FanMode,
            target_value: ResourceValue::Int(1),
            deadline: OpDeadline::Awake(AwakeInstant(5_000_000_000)),
            origin: WriteOrigin::Normal(1),
            lane: "fan".to_owned(),
        };
        let port_fenced = matches!(
            ports.dispatch(cmd, &stale_auth),
            Err(DispatchReject::StaleGeneration { .. })
        );
        let mut m = base.clone();
        m.ownership_events[0].writer_generation = 0;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-05-STALE-OWNER-GEN",
            class: MutationClass::Production,
            category: Ha309Category::C05OwnershipFencing,
            killed: port_fenced
                && rep
                    .violations
                    .contains(&InvariantId::from(INV_CTRL_OWNERSHIP_FENCING)),
        });
    }

    // 6. C06 False RolledBack after OutcomeUnknown (Production Controller + Oracle)
    {
        // Exercise real ProfileTxController on AfterEffectBeforeAck OutcomeUnknown + Oracle check
        let mut rt = SimRuntime::new(606, "mut_06_ctrl");
        let fan_label = ResourceKey::FanDuty(0).canonical_label().into_owned();
        rt.faults.add_rule(
            Some(fan_label),
            FaultPoint::AfterEffectBeforeAck,
            FaultKind::OutcomeUnknown,
            None,
        );
        let steps = [ProfileTxStep {
            resource: ResourceKey::FanDuty(0),
            target_value: ResourceValue::Int(75),
        }];
        let tx = rt.execute_profile_tx(&steps, OpDeadline::Awake(AwakeInstant(5_000_000_000)));
        let ctrl_safe = !matches!(tx.outcome, TxOutcome::Committed | TxOutcome::RolledBack);

        let mut m = base.clone();
        m.tx_records[0].reported_outcome = ContractTxOutcome::RolledBack;
        m.tx_records[0].entry_states = vec![ContractWriteState::OutcomeUnknown];
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-06-FALSE-ROLLED-BACK",
            class: MutationClass::Production,
            category: Ha309Category::C06FalseRolledBack,
            killed: ctrl_safe
                && rep
                    .violations
                    .contains(&InvariantId::from(INV_CTRL_NO_FALSE_ROLLED_BACK)),
        });
    }

    // 7. C07 Boot-ID reboot fencing (Real `ucc_core::clock::BootTimestamp` + Oracle)
    {
        let boot_a = [0x11u8; 16];
        let boot_b = [0x22u8; 16];
        let persisted = BootTimestamp {
            boot_id: boot_a,
            boot_ns: 500_000_000,
        };
        let core_reboot_fenced = ucc_core::clock::OpDeadline::Boot(persisted).is_expired(
            ucc_core::clock::AwakeInstant(100_000_000),
            BootTimestamp {
                boot_id: boot_b,
                boot_ns: 100_000_000,
            },
            ucc_core::clock::CalendarTimestamp(0),
        );

        let mut m = base.clone();
        m.boot_lease_observations[0].persisted_boot_id = boot_b;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-07-BOOT-ID-MISMATCH",
            class: MutationClass::Production,
            category: Ha309Category::C07BootIdFencing,
            killed: core_reboot_fenced
                && rep
                    .violations
                    .contains(&InvariantId::from(INV_TIME_BOOT_ID_REBOOT_FENCING)),
        });
    }

    // 8. C08 EC register forbidden bit write (Real `ec_regs` validator + Oracle)
    {
        let reg_rejected = ucc_sim_verify::ec_regs::validate_oem_byte5_07c5(0x10).is_err();
        let mut m = base.clone();
        m.extended.ec_writes[0].value = 0x80;
        let rep = oracle.evaluate(&m);
        results.push(MutantResult {
            id: "MUT-08-EC-FORBIDDEN-BIT",
            class: MutationClass::Production,
            category: Ha309Category::C08EcRegisterSafety,
            killed: reg_rejected
                && rep
                    .violations
                    .contains(&InvariantId::from(INV_HW_EC_REGISTER_WRITE_SAFETY)),
        });
    }

    // 9. C09 Power limit hierarchy PL1 > PL2 (Production / Hardware)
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

    // 11. C11 Simulator snapshot unknown-field tamper detection (Simulator)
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

    // 12. C12 Simulator trace gap & non-monotonic seq detection (Simulator)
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

    // 13. C13 Simulator fault-injection activation vs bypass mutant (Simulator)
    {
        let steps = [ProfileTxStep {
            resource: ResourceKey::FanDuty(0),
            target_value: ResourceValue::Int(65),
        }];
        let dl = OpDeadline::Awake(AwakeInstant(5_000_000_000));

        // Clean runtime (mutant: fault injection bypassed) commits
        let mut rt_bypass = SimRuntime::new(903, "mut_13_bypass");
        let bypass_outcome = rt_bypass.execute_profile_tx(&steps, dl).outcome;

        // Fault-injected runtime rejects/does not commit
        let mut rt_fault = SimRuntime::new(903, "mut_13_fault");
        rt_fault.faults.add_rule(
            Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
            FaultPoint::BeforeStart,
            FaultKind::Timeout,
            Some(1),
        );
        let fault_outcome = rt_fault.execute_profile_tx(&steps, dl).outcome;

        results.push(MutantResult {
            id: "MUT-13-SIM-FAULT-INJECTION-VS-BYPASS",
            class: MutationClass::Simulator,
            category: Ha309Category::C13FaultInjectionBypass,
            killed: bypass_outcome == TxOutcome::Committed && fault_outcome != TxOutcome::Committed,
        });
    }

    // 14. C14 Simulator determinism / WorldSnapshot SHA-256 drift detection (Simulator)
    {
        let run_sim = |seed: u64| -> String {
            let mut rt = SimRuntime::new(seed, "mut_14_det");
            rt.schedule(
                1_000_000_000,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::ThermalPlantStep {
                    dt_ns: 500_000_000,
                    power_w: 80.0,
                },
            )
            .unwrap();
            let _ = rt.run_until(2_000_000_000);
            let _ = rt.execute_profile_tx(
                &[ProfileTxStep {
                    resource: ResourceKey::FanDuty(0),
                    target_value: ResourceValue::Int(65),
                }],
                OpDeadline::Awake(AwakeInstant(5_000_000_000)),
            );
            rt.snapshot().digest_sha256_hex()
        };
        let d_a = run_sim(42);
        let d_b = run_sim(42);
        let d_mut = run_sim(43);
        results.push(MutantResult {
            id: "MUT-14-SIM-SNAPSHOT-DRIFT",
            class: MutationClass::Simulator,
            category: Ha309Category::C14DeterminismPrngDrift,
            killed: d_a == d_b && d_a != d_mut,
        });
    }

    // 15. C15 Oracle mutation: custom catalog omitting TraceCompleteness still fails null-exec,
    //         and weakened SafetyLimits (sensor_min_valid_temp_c = 0.0) fails contract validation (Oracle)
    {
        // Mutant A: custom oracle catalog completely omits TraceCompleteness invariants
        static NO_TRACE_CATALOG: &[SafetyInvariant] = &[SafetyInvariant {
            id: INV_HW_CPU_TEMP_CEILING,
            title: "CPU Ceiling Only",
            domain: SafetyDomain::HardwarePlant,
            source: SafetySource::PublicSpec,
            citation: "Intel Mobile Public Thermal Datasheet",
            summary: "CPU temp <= Tj_max",
            mandatory: true,
        }];
        let custom_contract =
            IndependentSafetyContract::new(SafetyLimits::default(), NO_TRACE_CATALOG).unwrap();
        let mutated_oracle = FourWayOracle::new(custom_contract).unwrap();
        // Mandatory C11 safeguard must STILL prevent Verdict::Pass on empty trace!
        let null_still_blocked =
            mutated_oracle.evaluate(&OracleTrace::default()).verdict != OracleVerdict::Pass;

        // Mutant B: invalid weakened limits rejected by contract validator
        let invalid_limits = SafetyLimits {
            sensor_min_valid_temp_c: 0.0,
            ..SafetyLimits::default()
        };
        let invalid_rejected = IndependentSafetyContract::with_limits(invalid_limits).is_err();

        // Mutant C: verify DEFAULT_SAFETY_CATALOG catches a violation that a 1-invariant catalog misses
        let mut pump_v12_trace = base.clone();
        pump_v12_trace.samples[0].pump_voltage = Some(ObservedPumpVoltage::V12);
        let default_catches = oracle
            .evaluate(&pump_v12_trace)
            .violations
            .contains(&InvariantId::from(INV_HW_NO_PUMP_V12));
        let stripped_misses = !mutated_oracle
            .evaluate(&pump_v12_trace)
            .violations
            .contains(&InvariantId::from(INV_HW_NO_PUMP_V12));
        assert_eq!(DEFAULT_SAFETY_CATALOG.len(), 21);

        results.push(MutantResult {
            id: "MUT-15-ORACLE-CATALOG-AND-LIMIT-MUTANTS",
            class: MutationClass::Oracle,
            category: Ha309Category::C15OracleWeakeningOrNullExecBypass,
            killed: null_still_blocked && invalid_rejected && default_catches && stripped_misses,
        });
    }

    // Meta-invariant verification
    let categories: BTreeSet<Ha309Category> = results.iter().map(|r| r.category).collect();
    let classes: BTreeSet<MutationClass> = results.iter().map(|r| r.class).collect();
    let survivors: Vec<&str> = results.iter().filter(|r| !r.killed).map(|r| r.id).collect();

    assert_eq!(
        categories.len(),
        15,
        "HA3-09 requires all 15 negative-input / fault-injection categories covered"
    );
    assert_eq!(
        classes.len(),
        3,
        "HA3-09 requires all 3 target classes (Production, Simulator, Oracle)"
    );
    assert!(
        survivors.is_empty(),
        "HA3-09 undetected negative-input / fault-injection cases: {survivors:?}"
    );
}
