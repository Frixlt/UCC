// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! Zero-dependency reproducible performance benchmark harness for `ucc-sim-runtime` (`HA3-13`).
//!
//! Measures:
//! 1. Scheduler throughput (events/sec & avg ns/event)
//! 2. 3-node adversarial thermal plant step throughput (steps/sec & real-time factor)
//! 3. `WorldSnapshot` capture + SHA-256 + `try_restore` roundtrip latency
//! 4. `BlackBoxRingBuffer` push + `SimTrace::to_canonical_json` / `from_json` throughput
//! 5. `FaultEngine` active-rule evaluation overhead

use std::time::Instant;

use ucc_sim_runtime::{
    ActuatorChange, BlackBoxConfig, BlackBoxRingBuffer, FaultKind, FaultPoint, ResourceKey,
    SimEventPayload, SimPhase, SimRuntime, SimTrace, TimestampedActuatorEvent, TracePrivacyClass,
};

fn main() {
    println!("=== HA3-13 ucc-sim-runtime Reproducible Benchmark ===");

    // 1. Scheduler throughput (50,000 events)
    {
        const N: u64 = 50_000;
        let mut rt = SimRuntime::new(0xBEEF_0001, "bench_scheduler");
        let t0 = Instant::now();
        for i in 1..=N {
            rt.schedule(
                i * 1_000_000,
                SimPhase::SensorSample,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .expect("schedule");
        }
        let _ = rt.run_until(N * 1_000_000);
        let elapsed = t0.elapsed();
        let secs = elapsed.as_secs_f64().max(1e-9);
        let eps = N as f64 / secs;
        let ns_per_ev = (secs * 1e9) / N as f64;
        println!(
            "scheduler_throughput: events={N} elapsed_ms={:.2} events_per_sec={:.0} ns_per_event={:.1}",
            secs * 1e3,
            eps,
            ns_per_ev
        );
    }

    // 2. Adversarial 3-node thermal plant throughput (10,000 x 100ms steps = 1,000s sim time)
    {
        const STEPS: u64 = 10_000;
        const DT_NS: u64 = 100_000_000;
        let mut rt = SimRuntime::new(0xBEEF_0002, "bench_thermal");
        let events = [
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::CpuPowerW(75.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::GpuPowerW(45.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::FanDutyPct(65),
            },
            TimestampedActuatorEvent {
                boot_ns: 0,
                change: ActuatorChange::PumpDutyPct(50),
            },
        ];
        let t0 = Instant::now();
        for i in 0..STEPS {
            let start = i * DT_NS;
            let _ = rt
                .step_adversarial_plant(
                    start,
                    start + DT_NS,
                    if i == 0 { &events[..] } else { &[] },
                )
                .expect("thermal step");
        }
        let elapsed = t0.elapsed();
        let secs = elapsed.as_secs_f64().max(1e-9);
        let sim_secs = (STEPS as f64) * 0.1;
        println!(
            "thermal_plant_3node: steps={STEPS} sim_s={sim_secs:.1} elapsed_ms={:.2} steps_per_sec={:.0} realtime_factor={:.1}x",
            secs * 1e3,
            STEPS as f64 / secs,
            sim_secs / secs
        );
    }

    // 3. Snapshot + SHA-256 + try_restore roundtrip (500 iterations)
    {
        const ITERS: u64 = 500;
        let mut rt = SimRuntime::new(0xBEEF_0003, "bench_snapshot");
        for i in 1..=64u64 {
            rt.schedule(
                i * 1_000_000,
                SimPhase::SensorSample,
                0,
                1,
                SimEventPayload::SensorSample,
            )
            .expect("schedule");
        }
        let t0 = Instant::now();
        let mut last_hex = String::new();
        for _ in 0..ITERS {
            let snap = rt.snapshot();
            last_hex = snap.digest_sha256_hex();
            let restored = SimRuntime::try_restore(&snap).expect("restore");
            std::hint::black_box(restored.clock.boot_id());
        }
        let elapsed = t0.elapsed();
        let secs = elapsed.as_secs_f64().max(1e-9);
        println!(
            "snapshot_sha256_restore: iters={ITERS} elapsed_ms={:.2} us_per_roundtrip={:.1} digest_prefix={}",
            secs * 1e3,
            (secs * 1e6) / ITERS as f64,
            &last_hex[..12]
        );
    }

    // 4. Trace recording + JSON export + strict from_json roundtrip
    {
        const RECS: u64 = 5_000;
        let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig {
            enabled: true,
            ..BlackBoxConfig::default()
        });
        let t0 = Instant::now();
        for i in 0..RECS {
            bb.push(
                i * 1_000_000,
                "telemetry",
                TracePrivacyClass::PublicTelemetry,
                "{\"cpu\":68.5,\"fan\":55}",
            );
        }
        let trace = bb.export_trace("bench_trace");
        let json = trace.to_canonical_json().expect("to_canonical_json");
        let parsed = SimTrace::from_json(&json).expect("from_json");
        let elapsed = t0.elapsed();
        let secs = elapsed.as_secs_f64().max(1e-9);
        println!(
            "trace_record_and_json: records={RECS} retained={} json_bytes={} elapsed_ms={:.2}",
            parsed.records.len(),
            json.len(),
            secs * 1e3
        );
    }

    // 5. FaultEngine evaluation overhead (100,000 checks against 8 rules)
    {
        const CHECKS: u64 = 100_000;
        let mut rt = SimRuntime::new(0xBEEF_0005, "bench_faults");
        for idx in 0..8u8 {
            rt.faults.add_rule(
                Some(ResourceKey::FanDuty(idx).canonical_label().into_owned()),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                None,
            );
        }
        let target = ResourceKey::FanDuty(0).canonical_label().into_owned();
        let t0 = Instant::now();
        let mut hits = 0u64;
        for i in 0..CHECKS {
            if rt
                .faults
                .check_fault(&target, FaultPoint::BeforeStart, i * 1_000)
                .is_some()
            {
                hits += 1;
            }
        }
        let elapsed = t0.elapsed();
        let secs = elapsed.as_secs_f64().max(1e-9);
        println!(
            "fault_engine_eval: checks={CHECKS} hits={hits} elapsed_ms={:.2} ns_per_check={:.1}",
            secs * 1e3,
            (secs * 1e9) / CHECKS as f64
        );
    }
}
