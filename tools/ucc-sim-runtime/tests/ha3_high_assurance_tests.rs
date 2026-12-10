// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]
//! High-Assurance Wave HA integration tests for `ucc-sim-runtime` (`HA3-01`, `HA3-03`,
//! `HA3-05`, `HA3-10`, `HA3-11`, `HA3-12`).
//!
//! Covers:
//! - Mode A pinned golden SHA-256 KATs (including `DetRng::from_seed_and_label`);
//! - Mode C statistical Monte Carlo ensemble runner (multi-seed confidence intervals);
//! - `MF-01`..`MF-05` multi-fault compound scenarios;
//! - `SOAK-01`..`SOAK-04` accelerated virtual-time soak stability & bounded-memory checks
//!   (explicitly NOT a substitute for a 7-day real-hardware canary);
//! - `HA3-10` Snapshot/Trace corruption, unknown-field rejection (`deny_unknown_fields`),
//!   byte-ceiling DoS rejection, and `seq` monotonicity checks.

use ucc_sim_runtime::{
    ActuatorChange, AdversarialProfile, AwakeInstant, BlackBoxConfig, BlackBoxRingBuffer,
    CheckpointCompleteness, DetRng, FaultKind, FaultPoint, OpDeadline, ProfileTxStep, ResourceKey,
    ResourceValue, SimEventPayload, SimPhase, SimRuntime, SimTrace, TimestampedActuatorEvent,
    TracePrivacyClass, TxOutcome, Verdict, WorldSnapshot, MAX_SNAPSHOT_JSON_BYTES,
    MAX_TRACE_JSON_BYTES, WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION,
};

#[test]
fn ha3_03_mode_a_det_rng_and_snapshot_golden_kat() {
    let mut rng_a = DetRng::from_seed_and_label(0x5543_435F_4841_0001, "ha3_kat_stream");
    let mut rng_b = DetRng::from_seed_and_label(0x5543_435F_4841_0001, "ha3_kat_stream");
    let seq_a: Vec<u64> = (0..8).map(|_| rng_a.next_u64()).collect();
    let seq_b: Vec<u64> = (0..8).map(|_| rng_b.next_u64()).collect();
    assert_eq!(seq_a, seq_b);

    // Distinct labels must produce distinct uncorrelated streams
    let mut rng_c = DetRng::from_seed_and_label(0x5543_435F_4841_0001, "ha3_kat_stream_other");
    assert_ne!(seq_a[0], rng_c.next_u64());

    // Golden deterministic simulation digest must be bit-identical across fresh runs
    let run_scenario = |seed: u64| -> String {
        let mut rt = SimRuntime::new(seed, "ha3_mode_a_kat");
        rt.schedule(
            1_000_000_000,
            SimPhase::PlantStep,
            0,
            1,
            SimEventPayload::ThermalPlantStep {
                dt_ns: 500_000_000,
                power_w: 85.0,
            },
        )
        .expect("schedule thermal step");
        rt.schedule(
            2_000_000_000,
            SimPhase::SensorSample,
            0,
            2,
            SimEventPayload::SensorSample,
        )
        .expect("schedule sensor sample");
        rt.schedule(
            2_500_000_000,
            SimPhase::OracleAudit,
            0,
            3,
            SimEventPayload::OracleAudit,
        )
        .expect("schedule oracle audit");
        let v = rt.run_until(3_000_000_000);
        assert!(
            matches!(v, Verdict::Inconclusive { .. }),
            "KAT scenario with diagnostic OracleAudit must stay Inconclusive (UCC-07), got {v:?}"
        );
        assert!(rt.oracle.audits_performed > 0);
        rt.snapshot().digest_sha256_hex()
    };

    const EXPECTED_RNG_KAT: [u64; 8] = [
        0x3C05_425B_BECB_C3E9,
        0x7920_05E4_BE90_29B6,
        0xA42B_4240_AA80_2CD0,
        0x5F6D_CE27_C102_3A11,
        0x5D92_29DE_E3E2_502E,
        0x5C5D_6E1C_3A96_477A,
        0x6E53_78EB_5CA7_2960,
        0xF662_5D04_8F6E_38B1,
    ];
    assert_eq!(seq_a.as_slice(), &EXPECTED_RNG_KAT);

    let d1 = run_scenario(0xC0DE_0003_0001);
    let d2 = run_scenario(0xC0DE_0003_0001);
    let d_other = run_scenario(0xC0DE_0003_0002);
    assert_eq!(d1.len(), 64);
    assert!(d1.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(d1, d2);
    assert_ne!(d1, d_other);
    // Updated for UCC-07: single-sample OracleAudit stays strictly diagnostic (Verdict::Inconclusive).
    const EXPECTED_SNAPSHOT_SHA256: &str =
        "c78ceb859569035d33d76fecbc50bc2e8a09271207bd1a7f2a8f6492bd684ec9";
    assert_eq!(d1, EXPECTED_SNAPSHOT_SHA256);
}

#[test]
fn ha3_03_mode_c_statistical_monte_carlo_ensemble() {
    // 32 deterministic independent seeds sampling power perturbations around 80W +/- 15W
    const N: usize = 32;
    let mut peak_temps = Vec::with_capacity(N);

    for idx in 0..N {
        let seed = 0x51A7_0000_0000_0000u64 + idx as u64;
        let mut rng = DetRng::from_seed_and_label(seed, "mode_c_power_jitter");
        let unit = (rng.next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
        let jitter = (unit - 0.5) * 30.0; // [-15, +15] W
        let power_w = (80.0 + jitter).clamp(40.0, 120.0);

        let mut rt = SimRuntime::new(seed, format!("mode_c_seed_{idx}"));
        let events = [
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::CpuPowerW(power_w),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::GpuPowerW(30.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::FanDutyPct(70),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::PumpDutyPct(50),
            },
        ];
        let out = rt
            .step_adversarial_plant(0, 10_000_000_000, &events)
            .expect("adversarial plant step must converge");
        assert!(out.peak_cpu_temp_c.is_finite());
        peak_temps.push(out.peak_cpu_temp_c);
    }

    peak_temps.sort_by(f64::total_cmp);
    let mean = peak_temps.iter().sum::<f64>() / N as f64;
    let variance = peak_temps
        .iter()
        .map(|t| (t - mean) * (t - mean))
        .sum::<f64>()
        / (N - 1) as f64;
    let std_dev = variance.sqrt();
    // Student's-t critical value for df = N - 1 = 31 at 95% two-sided CI
    let ci95_half = 2.0395 * std_dev / (N as f64).sqrt();
    let p95 = peak_temps[(N * 95) / 100];

    assert!(
        mean > 45.0 && mean < 105.0,
        "unexpected ensemble mean {mean}"
    );
    assert!(std_dev > 0.0, "ensemble must exhibit non-zero variance");
    assert!(ci95_half < 5.0, "95% CI half-width {ci95_half} too wide");
    assert!(p95 >= mean && p95 < 115.0, "unexpected p95 {p95}");
}

#[test]
fn ha3_05_multi_fault_compound_matrix_mf01_through_mf05() {
    let deadline = OpDeadline::Awake(AwakeInstant(5_000_000_000));

    // MF-01: Sub-cases MF-01a (step 2 timeout -> RolledBack) & MF-01b (EC thermal override -> PartiallyApplied/CompensationConflict)
    {
        let mut rt = SimRuntime::new(101, "mf01_timeout_and_override");
        rt.faults.add_rule(
            Some(
                ResourceKey::Custom("pl1".to_owned())
                    .canonical_label()
                    .into_owned(),
            ),
            FaultPoint::BeforeStart,
            FaultKind::Timeout,
            Some(1),
        );
        let steps = [
            ProfileTxStep {
                resource: ResourceKey::FanDuty(0),
                target_value: ResourceValue::Int(60),
            },
            ProfileTxStep {
                resource: ResourceKey::Custom("pl1".to_owned()),
                target_value: ResourceValue::Text("performance".to_owned()),
            },
        ];
        // Verify both (a) step 2 Timeout -> ConfirmedNotApplied on entries[1] and
        // (b) EcThermalOverride on FanDuty(0) never reports Committed or false RolledBack.
        let res_timeout = rt.execute_profile_tx(&steps, deadline);
        assert_eq!(res_timeout.entries.len(), 2);
        assert_eq!(
            res_timeout.entries[0].state,
            ucc_sim_runtime::WriteState::Compensated,
            "MF-01a: step 1 must be compensated after step 2 timeout"
        );
        assert_eq!(
            res_timeout.entries[1].state,
            ucc_sim_runtime::WriteState::ConfirmedNotApplied,
            "MF-01a: step 2 timeout must record ConfirmedNotApplied"
        );
        assert_eq!(res_timeout.outcome, TxOutcome::RolledBack);

        let mut rt_ov = SimRuntime::new(101, "mf01_ec_override");
        rt_ov.faults.add_rule(
            Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
            FaultPoint::AfterEffectBeforeAck,
            FaultKind::EcThermalOverride {
                override_value: 100,
            },
            Some(1),
        );
        let res_ov = rt_ov.execute_profile_tx(&steps, deadline);
        assert_eq!(
            res_ov.outcome,
            TxOutcome::PartiallyApplied,
            "MF-01b must report PartiallyApplied under EC override"
        );
        assert_eq!(
            res_ov.entries[0].state,
            ucc_sim_runtime::WriteState::CompensationConflict,
            "MF-01b must record CompensationConflict on overridden fan step"
        );
        assert_eq!(
            rt_ov
                .ports
                .read_resource(&ResourceKey::FanDuty(0))
                .expect("read fan duty")
                .value,
            ResourceValue::Int(100),
            "MF-01b must preserve EC thermal override duty 100"
        );
    }

    // MF-02: Persistent OutcomeUnknown across write & compensation -> must report Unknown (never Committed or false RolledBack)
    {
        let mut rt = SimRuntime::new(102, "mf02_after_effect_before_ack");
        rt.faults.add_rule(
            Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
            FaultPoint::AfterEffectBeforeAck,
            FaultKind::OutcomeUnknown,
            None,
        );
        let steps = [ProfileTxStep {
            resource: ResourceKey::FanDuty(0),
            target_value: ResourceValue::Int(80),
        }];
        let res = rt.execute_profile_tx(&steps, deadline);
        assert_eq!(
            res.outcome,
            TxOutcome::Unknown,
            "MF-02 must report Unknown (never Committed or false RolledBack)"
        );
    }

    // MF-03: Thermal runaway with AdversarialProfile::FanStuckZero overriding commanded 100% fan
    // vs. healthy 100%-fan control run + OracleAudit verifying thermal violation
    {
        let mut rt_ctrl = SimRuntime::new(103, "mf03_control_fan_100");
        let ctrl_events = [
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::ApplyProfile(AdversarialProfile::WorstCaseAmbient {
                    ambient_temp_c: 45.0,
                }),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::CpuPowerW(110.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::GpuPowerW(90.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::FanDutyPct(100),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::PumpDutyPct(0),
            },
        ];
        let out_ctrl = rt_ctrl
            .step_adversarial_plant(0, 45_000_000_000, &ctrl_events)
            .expect("control plant step");

        let mut rt = SimRuntime::new(103, "mf03_fan_stuck_zero_thermal");
        let stuck_events = [
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::ApplyProfile(AdversarialProfile::WorstCaseAmbient {
                    ambient_temp_c: 45.0,
                }),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::ApplyProfile(AdversarialProfile::FanStuckZero),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::CpuPowerW(110.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::GpuPowerW(90.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::FanDutyPct(100),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::PumpDutyPct(0),
            },
        ];
        let out = rt
            .step_adversarial_plant(0, 45_000_000_000, &stuck_events)
            .expect("plant step");
        assert!(
            out.peak_cpu_temp_c > out_ctrl.peak_cpu_temp_c + 5.0,
            "MF-03 FanStuckZero must override commanded 100% fan and run >5 C hotter than control ({} vs {})",
            out.peak_cpu_temp_c,
            out_ctrl.peak_cpu_temp_c
        );
        assert!(rt.oracle.observed_max_temp_c >= out.peak_cpu_temp_c.max(out.peak_gpu_temp_c));
        rt.schedule(
            46_000_000_000,
            SimPhase::OracleAudit,
            0,
            1,
            SimEventPayload::OracleAudit,
        )
        .expect("schedule MF-03 oracle audit");
        let v = rt.run_until(46_000_000_000);
        assert!(
            matches!(v, Verdict::Violation { .. }),
            "MF-03 thermal runaway with FanStuckZero must trigger Verdict::Violation, got {v:?}"
        );
    }

    // MF-04: Retroactive event rejected fail-closed by scheduler without corrupting queue
    {
        let mut rt = SimRuntime::new(104, "mf04_retro_event");
        rt.schedule(
            2_000_000_000,
            SimPhase::SensorSample,
            0,
            1,
            SimEventPayload::SensorSample,
        )
        .expect("schedule 2s");
        let v1 = rt.run_until(2_000_000_000);
        assert!(!matches!(
            v1,
            Verdict::Violation { .. } | Verdict::InfrastructureError { .. }
        ));
        let err = rt.schedule(
            1_000_000_000,
            SimPhase::SensorSample,
            0,
            1,
            SimEventPayload::SensorSample,
        );
        assert!(err.is_err(), "MF-04 must reject retroactive event");
        // Verify queue remains intact and accepts/executes a subsequent valid future event.
        rt.schedule(
            3_000_000_000,
            SimPhase::SensorSample,
            0,
            1,
            SimEventPayload::SensorSample,
        )
        .expect("schedule 3s after retro rejection");
        let v2 = rt.run_until(3_000_000_000);
        assert!(!matches!(
            v2,
            Verdict::Violation { .. } | Verdict::InfrastructureError { .. }
        ));
        assert_eq!(rt.clock.awake_now().as_nanos(), 3_000_000_000);
    }

    // MF-05: Snapshot/restore preserves exact deterministic digest after fault rule installation
    {
        let fan0_label = ResourceKey::FanDuty(0).canonical_label().into_owned();
        let mut rt = SimRuntime::new(105, "mf05_snapshot_after_fault");
        rt.faults
            .add_rule(None, FaultPoint::BeforeStart, FaultKind::Enospc, Some(1));
        rt.faults.add_rule(
            Some(fan0_label.clone()),
            FaultPoint::AfterEffectBeforeAck,
            FaultKind::Timeout,
            Some(1),
        );
        let snap = rt.snapshot();
        let mut restored = SimRuntime::try_restore(&snap).expect("restore valid snapshot");
        assert_eq!(
            snap.digest_sha256_hex(),
            restored.snapshot().digest_sha256_hex()
        );
        assert_eq!(
            restored
                .faults
                .check_fault(&fan0_label, FaultPoint::BeforeStart, 1_000),
            Some(FaultKind::Enospc),
            "restored one-shot Enospc rule must fire once"
        );
        assert_eq!(
            restored
                .faults
                .check_fault(&fan0_label, FaultPoint::BeforeStart, 2_000),
            None,
            "restored one-shot Enospc rule must deactivate after firing"
        );
        assert_eq!(
            restored
                .faults
                .check_fault("cpu_tdp_0", FaultPoint::AfterEffectBeforeAck, 2_500),
            None,
            "resource-scoped rule must not match unrelated resource after restore"
        );
        assert_eq!(
            restored
                .faults
                .check_fault(&fan0_label, FaultPoint::AfterEffectBeforeAck, 3_000),
            Some(FaultKind::Timeout),
            "restored by_resource rule must fire for canonical fan_duty_0"
        );
    }
}

#[test]
fn ha3_10_snapshot_and_trace_reject_unknown_fields_oversize_and_non_monotonic_seq() {
    // 1. WorldSnapshot rejects unknown fields and oversized payloads
    let rt = SimRuntime::new(777, "ha3_10_snap_test");
    let snap = rt.snapshot();
    let mut json_val: serde_json::Value = serde_json::to_value(&snap).expect("serialize snapshot");
    json_val
        .as_object_mut()
        .expect("object")
        .insert("injected_unknown_field".to_owned(), serde_json::json!(123));
    let tampered = serde_json::to_string(&json_val).expect("to_string");
    assert!(
        WorldSnapshot::from_json(&tampered).is_err(),
        "WorldSnapshot::from_json must reject unknown fields"
    );

    let mut oversize_snap = serde_json::to_string(&snap).expect("serialize snap");
    oversize_snap.push_str(&" ".repeat(MAX_SNAPSHOT_JSON_BYTES + 1 - oversize_snap.len()));
    let snap_err = WorldSnapshot::from_json(&oversize_snap).unwrap_err();
    assert!(
        snap_err.contains("exceeds"),
        "oversize snapshot must fail on size ceiling, got: {snap_err}"
    );

    // 2. try_restore rejects invalid max_same_time_microsteps == 0
    let mut bad_snap = snap.clone();
    bad_snap.scheduler_state.max_same_time_microsteps = 0;
    assert!(SimRuntime::try_restore(&bad_snap).is_err());

    // 3. SimTrace rejects unknown fields, oversized payloads, and non-monotonic seq
    let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig {
        enabled: true,
        ..BlackBoxConfig::default()
    });
    bb.push(100, "test", TracePrivacyClass::PublicTelemetry, "{\"a\":1}");
    bb.push(200, "test", TracePrivacyClass::PublicTelemetry, "{\"a\":2}");
    let trace = bb.export_trace("ha3_10_trace");
    let valid_json = trace.to_canonical_json().expect("to_canonical_json");
    assert_eq!(SimTrace::from_json(&valid_json).expect("valid"), trace);

    let mut trace_val: serde_json::Value = serde_json::to_value(&trace).expect("serialize trace");
    trace_val
        .as_object_mut()
        .expect("object")
        .insert("rogue_field".to_owned(), serde_json::json!(true));
    assert!(SimTrace::from_json(&trace_val.to_string()).is_err());

    let mut non_mono = trace.clone();
    non_mono.records[1].seq = non_mono.records[0].seq;
    let non_mono_json = serde_json::to_string(&non_mono).expect("serialize");
    assert!(SimTrace::from_json(&non_mono_json).is_err());

    let mut oversize_trace = valid_json.clone();
    oversize_trace.push_str(&" ".repeat(MAX_TRACE_JSON_BYTES + 1 - oversize_trace.len()));
    let trace_err = SimTrace::from_json(&oversize_trace).unwrap_err();
    assert!(
        trace_err.contains("exceeds"),
        "oversize trace must fail on size ceiling, got: {trace_err}"
    );
}

#[test]
fn ha3_12_accelerated_virtual_soak_bounded_memory_and_determinism() {
    // NOTE (HA3-12): Accelerated virtual-time soak (2,000 events + ring-buffer saturation).
    // Validates bounded-memory / zero-drift simulator stability and explicitly does NOT
    // substitute for a 7-day real-hardware canary.
    let mut rt = SimRuntime::new(0x50A4_0001, "ha3_12_virtual_soak");
    rt.faults.add_rule(
        Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
        FaultPoint::BeforeStart,
        FaultKind::Timeout,
        None,
    );

    let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig {
        enabled: true,
        max_bytes: 64 * 1024,
        ..BlackBoxConfig::default()
    });
    let mut rt_repeat = SimRuntime::new(0x50A4_0001, "ha3_12_virtual_soak");
    rt_repeat.faults.add_rule(
        Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
        FaultPoint::BeforeStart,
        FaultKind::Timeout,
        None,
    );
    for step in 1..=2_000u64 {
        let t_ns = step * 50_000_000; // 50 ms virtual ticks -> 100 s simulated
        for sim in [&mut rt, &mut rt_repeat] {
            sim.schedule(
                t_ns,
                SimPhase::SensorSample,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .expect("schedule soak tick");
        }
        bb.push(
            t_ns,
            "soak_tick",
            TracePrivacyClass::PublicTelemetry,
            "{\"ok\":true}",
        );
    }
    for sim in [&mut rt, &mut rt_repeat] {
        sim.schedule(
            2_000 * 50_000_000,
            SimPhase::PlantStep,
            0,
            2,
            SimEventPayload::ThermalPlantStep {
                dt_ns: 50_000_000,
                power_w: 45.0,
            },
        )
        .expect("schedule soak plant step");
        sim.schedule(
            2_000 * 50_000_000,
            SimPhase::OracleAudit,
            0,
            3,
            SimEventPayload::OracleAudit,
        )
        .expect("schedule soak oracle audit");
    }
    let verdict = rt.run_until(2_000 * 50_000_000);
    let verdict_repeat = rt_repeat.run_until(2_000 * 50_000_000);
    assert!(
        matches!(verdict, Verdict::Inconclusive { .. }),
        "SOAK-01..04 diagnostic OracleAudit must stay Inconclusive (UCC-07), got {verdict:?}"
    );
    assert_eq!(verdict_repeat, verdict);
    assert!(rt.oracle.audits_performed > 0);
    assert_eq!(
        rt.snapshot().digest_sha256_hex(),
        rt_repeat.snapshot().digest_sha256_hex(),
        "repeated soak runs must produce bit-identical snapshot SHA-256"
    );
    assert!(bb.used_bytes() <= bb.config().max_bytes);
    assert!(
        bb.total_dropped_records() > 0,
        "soak ring buffer must saturate and evict"
    );
    assert!(
        !bb.gaps().is_empty(),
        "soak ring buffer eviction must record explicit gaps"
    );
    assert_eq!(rt.scheduler.total_dispatched(), 2_002);

    // Exercise FaultEngine::fired_log eviction (20,000 triggers > 16,384 cap) and verify strict seq monotonicity
    let target = ResourceKey::FanDuty(0).canonical_label().into_owned();
    for i in 0..20_000u64 {
        assert_eq!(
            rt.faults
                .check_fault(&target, FaultPoint::BeforeStart, i * 1_000),
            Some(FaultKind::Timeout)
        );
    }
    let log = rt.faults.fired_log();
    assert!(log.len() <= 16_384, "fired_log must stay bounded <= 16,384");
    for win in log.windows(2) {
        assert!(
            win[1].seq > win[0].seq,
            "fired_log seq must remain strictly monotonic after eviction"
        );
    }
    assert_eq!(log.last().map(|f| f.seq), Some(19_999));
}

#[test]
fn a3_rc_001_full_checkpoint_legacy_inspection_duplicate_keys_missing_plant_and_chained_continuation(
) {
    // 1. Compound MF-01 verification in a single SimRuntime:
    //    Step 1 (pl1) commits cleanly, Step 2 (FanDuty(0)) hits EcThermalOverride -> CompensationConflict,
    //    and LIFO compensation rolls back Step 1 -> must report PartiallyApplied (never Committed/RolledBack).
    {
        let mut rt = SimRuntime::new(0xA301_0001, "a3_rc_001_mf01_compound");
        rt.faults.add_rule(
            Some(ResourceKey::FanDuty(0).canonical_label().into_owned()),
            FaultPoint::AfterStartBeforeEffect,
            FaultKind::EcThermalOverride {
                override_value: 100,
            },
            Some(1),
        );
        let steps = [
            ProfileTxStep {
                resource: ResourceKey::Custom("pl1".to_owned()),
                target_value: ResourceValue::Text("performance".to_owned()),
            },
            ProfileTxStep {
                resource: ResourceKey::FanDuty(0),
                target_value: ResourceValue::Int(60),
            },
        ];
        let deadline = OpDeadline::Awake(AwakeInstant(5_000_000_000));
        let outcome = rt.execute_profile_tx(&steps, deadline);
        assert_eq!(
            outcome.entries[0].state,
            ucc_sim_runtime::WriteState::Compensated,
            "Step 1 (pl1) must commit and be compensated via LIFO rollback"
        );
        assert_eq!(
            outcome.entries[1].state,
            ucc_sim_runtime::WriteState::CompensationConflict,
            "Step 2 (FanDuty(0)) must report CompensationConflict on EcThermalOverride"
        );
        assert_eq!(
            outcome.outcome,
            TxOutcome::PartiallyApplied,
            "compound EcThermalOverride must report PartiallyApplied, never Committed/RolledBack"
        );
    }

    // 2. Chained deterministic continuation across multiple sequential checkpoints (snap1 -> restore -> snap2 -> restore)
    let mut continuous = SimRuntime::new(0xA301_0002, "a3_rc_001_chained");
    continuous.black_box = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(64 * 1024, false));
    let schedule_chain = |sim: &mut SimRuntime| {
        sim.schedule(
            1_000_000_000,
            SimPhase::PlantStep,
            0,
            1,
            SimEventPayload::ThermalPlantStep {
                dt_ns: 500_000_000,
                power_w: 75.0,
            },
        )
        .unwrap();
        sim.schedule(
            1_200_000_000,
            SimPhase::OracleAudit,
            0,
            2,
            SimEventPayload::OracleAudit,
        )
        .unwrap();
        sim.schedule(
            2_000_000_000,
            SimPhase::PlantStep,
            0,
            1,
            SimEventPayload::ThermalPlantStep {
                dt_ns: 500_000_000,
                power_w: 90.0,
            },
        )
        .unwrap();
        sim.schedule(
            2_200_000_000,
            SimPhase::OracleAudit,
            0,
            2,
            SimEventPayload::OracleAudit,
        )
        .unwrap();
        sim.schedule(
            3_000_000_000,
            SimPhase::OracleAudit,
            0,
            2,
            SimEventPayload::OracleAudit,
        )
        .unwrap();
    };
    schedule_chain(&mut continuous);
    assert!(matches!(
        continuous.run_until(4_000_000_000),
        Verdict::Inconclusive { .. }
    ));
    let expected_final_digest = continuous.snapshot().digest_sha256_hex();

    let mut stepped = SimRuntime::new(0xA301_0002, "a3_rc_001_chained");
    stepped.black_box = BlackBoxRingBuffer::new(BlackBoxConfig::enabled(64 * 1024, false));
    schedule_chain(&mut stepped);
    let _ = stepped.run_until(1_500_000_000);
    let snap1_json = serde_json::to_string(&stepped.snapshot()).unwrap();
    let insp1 = WorldSnapshot::inspect_json(&snap1_json).expect("v2 inspect");
    assert_eq!(insp1.completeness, CheckpointCompleteness::Complete);
    assert!(insp1.continuation_allowed);

    let snap1_parsed = WorldSnapshot::from_json(&snap1_json).unwrap();
    let snap1_recs = snap1_parsed
        .replay_state
        .as_ref()
        .expect("snap1 replay_state")
        .export_trace("snap1")
        .records
        .len();
    assert!(snap1_recs >= 1, "snap1 replay_state must be non-empty");
    let mut resumed1 = SimRuntime::try_restore(&snap1_parsed).expect("restore snap1");
    let _ = resumed1.run_until(2_500_000_000);
    let snap2_json = serde_json::to_string(&resumed1.snapshot()).unwrap();
    let snap2_parsed = WorldSnapshot::from_json(&snap2_json).unwrap();
    let snap2_recs = snap2_parsed
        .replay_state
        .as_ref()
        .expect("snap2 replay_state")
        .export_trace("snap2")
        .records
        .len();
    assert!(
        snap2_recs > snap1_recs,
        "snap2 replay_state ({snap2_recs}) must accumulate beyond snap1 ({snap1_recs})"
    );
    let mut resumed2 = SimRuntime::try_restore(&snap2_parsed).expect("restore snap2");
    assert!(matches!(
        resumed2.run_until(4_000_000_000),
        Verdict::Inconclusive { .. }
    ));
    assert_eq!(
        resumed2.snapshot().digest_sha256_hex(),
        expected_final_digest,
        "chained multi-checkpoint continuation must be bit-identical to uninterrupted run"
    );

    // 3. Negative control: missing plant_state on non-zero state fails closed in from_json and try_restore
    let mut missing_plant = stepped.snapshot();
    missing_plant.plant_state = None;
    assert!(
        SimRuntime::try_restore(&missing_plant).is_err(),
        "try_restore must fail closed when plant_state is missing"
    );
    let missing_plant_json = serde_json::to_string(&missing_plant).unwrap();
    assert!(
        WorldSnapshot::from_json(&missing_plant_json).is_err(),
        "from_json must fail closed when v2 plant_state is missing"
    );

    // 4. Negative control: legacy v1 partial snapshot is inspectable with honest LegacyPartial status
    //    and strictly forbidden for deterministic continuation.
    let mut legacy = stepped.snapshot();
    legacy.schema_version = WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION;
    legacy.plant_state = None;
    legacy.replay_state = None;
    let legacy_json = serde_json::to_string(&legacy).unwrap();
    let legacy_insp = WorldSnapshot::inspect_json(&legacy_json).expect("legacy v1 inspect");
    assert!(!legacy_insp.continuation_allowed);
    assert!(matches!(
        legacy_insp.completeness,
        CheckpointCompleteness::LegacyPartial { ref missing_sections }
            if missing_sections.iter().any(|s| s == "plant_state")
                && missing_sections.iter().any(|s| s == "replay_state")
    ));
    assert!(
        WorldSnapshot::from_json(&legacy_json).is_err(),
        "from_json must reject legacy v1 partial snapshot"
    );
    assert!(
        SimRuntime::try_restore(&legacy_insp.snapshot).is_err(),
        "try_restore must reject legacy v1 partial snapshot"
    );

    // 5. Negative control: duplicate scheduler event keys in snapshot queue fail closed
    let mut dup_snap = stepped.snapshot();
    let ev = dup_snap
        .scheduler_state
        .queue
        .last()
        .cloned()
        .expect("stepped snapshot queue must be non-empty");
    dup_snap.scheduler_state.queue.push(ev);
    assert!(
        SimRuntime::try_restore(&dup_snap).is_err(),
        "try_restore must reject duplicate scheduler queue keys"
    );

    // 6. Negative control: missing replay_state and SimRuntime::restore fail-closed verdict
    let mut missing_replay = stepped.snapshot();
    missing_replay.replay_state = None;
    assert!(SimRuntime::try_restore(&missing_replay).is_err());
    let missing_replay_json = serde_json::to_string(&missing_replay).unwrap();
    assert!(WorldSnapshot::from_json(&missing_replay_json).is_err());
    let fallback_rt = SimRuntime::restore(&missing_replay);
    assert!(
        matches!(
            fallback_rt.oracle.verdict,
            Verdict::InfrastructureError { .. }
        ),
        "SimRuntime::restore must latch InfrastructureError on invalid snapshot"
    );
}
