// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]
//! Zero-dependency reproducible performance benchmark harness for `ucc-sim-runtime` (`HA3-13`, `F-54`).
//!
//! Uses warmup runs, `>= 5` measured repetitions, `std::hint::black_box` to prevent dead-code
//! elimination, and 95% Student's-t confidence intervals (`mean ± t * std / sqrt(n)`).
//!
//! Measures:
//! 1. Scheduler throughput (events/sec & avg ns/event)
//! 2. 3-node adversarial thermal plant step throughput (steps/sec & real-time factor)
//! 3. `WorldSnapshot` capture + SHA-256 + `try_restore` roundtrip latency
//! 4. `BlackBoxRingBuffer` push + `SimTrace::to_canonical_json` / `from_json` throughput
//! 5. `FaultEngine` active-rule evaluation overhead

use std::hint::black_box;
use std::time::Instant;

use ucc_sim_runtime::{
    ActuatorChange, BlackBoxConfig, BlackBoxRingBuffer, FaultKind, FaultPoint, ResourceKey,
    SimEventPayload, SimPhase, SimRuntime, SimTrace, TimestampedActuatorEvent, TracePrivacyClass,
};

const WARMUP_RUNS: usize = 2;
const MEASURED_RUNS: usize = 7;

struct BenchStats {
    mean_s: f64,
    std_s: f64,
    ci95_half_s: f64,
}

fn student_t_95(df: usize) -> f64 {
    match df {
        1 => 12.7062,
        2 => 4.3027,
        3 => 3.1824,
        4 => 2.7764,
        5 => 2.5706,
        6 => 2.4469,
        7 => 2.3646,
        8 => 2.3060,
        9 => 2.2622,
        10 => 2.2281,
        _ => 1.9600,
    }
}

fn run_with_setup<S, Setup, F>(mut setup: Setup, mut f: F) -> BenchStats
where
    Setup: FnMut() -> S,
    F: FnMut(&mut S) -> u64,
{
    for _ in 0..WARMUP_RUNS {
        let mut state = setup();
        let _ = black_box(f(&mut state));
        drop(state);
    }
    let mut samples = [0.0f64; MEASURED_RUNS];
    for slot in &mut samples {
        let mut state = setup();
        let t0 = Instant::now();
        let checksum = f(&mut state);
        let _ = black_box(checksum);
        *slot = t0.elapsed().as_secs_f64().max(1e-9);
        drop(state);
    }
    let n = samples.len() as f64;
    let mean_s = samples.iter().sum::<f64>() / n;
    let var = samples
        .iter()
        .map(|&x| {
            let d = x - mean_s;
            d * d
        })
        .sum::<f64>()
        / (n - 1.0);
    let std_s = var.sqrt();
    let t = student_t_95(samples.len() - 1);
    let ci95_half_s = t * std_s / n.sqrt();
    BenchStats {
        mean_s,
        std_s,
        ci95_half_s,
    }
}

fn run_with_stats<F>(mut f: F) -> BenchStats
where
    F: FnMut() -> u64,
{
    run_with_setup(|| (), |&mut ()| f())
}

fn main() {
    println!(
        "=== HA3-13 ucc-sim-runtime Reproducible Benchmark (warmup={WARMUP_RUNS}, runs={MEASURED_RUNS}, 95% CI) ==="
    );

    // 1. Scheduler throughput (50,000 events)
    {
        const N: u64 = 50_000;
        let stats = run_with_stats(|| {
            let mut rt = SimRuntime::new(black_box(0xBEEF_0001), "bench_scheduler");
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
            let verdict = rt.run_until(black_box(N * 1_000_000));
            let _ = black_box(verdict);
            rt.clock.awake_now().as_nanos()
        });
        let eps = N as f64 / stats.mean_s;
        let ns_per_ev = (stats.mean_s * 1e9) / N as f64;
        println!(
            "scheduler_throughput: events={N} runs={MEASURED_RUNS} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2}) events_per_sec={:.0} ns_per_event={:.1}",
            stats.mean_s * 1e3,
            stats.ci95_half_s * 1e3,
            stats.std_s * 1e3,
            eps,
            ns_per_ev
        );
    }

    // 2. Adversarial 3-node thermal plant throughput (10,000 x 100ms steps = 1,000s sim time)
    {
        const STEPS: u64 = 10_000;
        const DT_NS: u64 = 100_000_000;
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
        let stats = run_with_stats(|| {
            let mut rt = SimRuntime::new(black_box(0xBEEF_0002), "bench_thermal");
            let mut last_bits = 0u64;
            for i in 0..STEPS {
                let start = i * DT_NS;
                let out = rt
                    .step_adversarial_plant(
                        start,
                        start + DT_NS,
                        if i == 0 { black_box(&events[..]) } else { &[] },
                    )
                    .expect("thermal step");
                last_bits = out.cpu_temp_c.to_bits();
            }
            last_bits
        });
        let sim_secs = (STEPS as f64) * 0.1;
        println!(
            "thermal_plant_3node: steps={STEPS} sim_s={sim_secs:.1} runs={MEASURED_RUNS} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2}) steps_per_sec={:.0} realtime_factor={:.1}x",
            stats.mean_s * 1e3,
            stats.ci95_half_s * 1e3,
            stats.std_s * 1e3,
            STEPS as f64 / stats.mean_s,
            sim_secs / stats.mean_s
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
        let mut last_hex = String::new();
        let stats = run_with_stats(|| {
            let mut acc = 0u64;
            for _ in 0..ITERS {
                let snap = black_box(&rt).snapshot();
                last_hex = snap.digest_sha256_hex();
                let restored = SimRuntime::try_restore(black_box(&snap)).expect("restore");
                acc = acc.wrapping_add(u64::from(restored.clock.boot_id()[0]));
            }
            acc
        });
        println!(
            "snapshot_sha256_restore: iters={ITERS} runs={MEASURED_RUNS} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2}) us_per_roundtrip={:.1} digest_prefix={}",
            stats.mean_s * 1e3,
            stats.ci95_half_s * 1e3,
            stats.std_s * 1e3,
            (stats.mean_s * 1e6) / ITERS as f64,
            &last_hex[..12]
        );
    }

    // 4. Trace recording + JSON export + strict from_json roundtrip
    {
        const RECS: u64 = 5_000;
        let mut retained = 0usize;
        let mut json_bytes = 0usize;
        let stats = run_with_stats(|| {
            let mut bb = BlackBoxRingBuffer::new(BlackBoxConfig {
                enabled: true,
                ..BlackBoxConfig::default()
            });
            for i in 0..RECS {
                bb.push(
                    i * 1_000_000,
                    "telemetry",
                    TracePrivacyClass::PublicTelemetry,
                    black_box("{\"cpu\":68.5,\"fan\":55}"),
                );
            }
            let trace = bb.export_trace("bench_trace");
            let json = trace.to_canonical_json().expect("to_canonical_json");
            let parsed = SimTrace::from_json(black_box(&json)).expect("from_json");
            retained = parsed.records.len();
            json_bytes = json.len();
            (retained as u64).wrapping_add(json_bytes as u64)
        });
        println!(
            "trace_record_and_json: records={RECS} retained={retained} json_bytes={json_bytes} runs={MEASURED_RUNS} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2})",
            stats.mean_s * 1e3,
            stats.ci95_half_s * 1e3,
            stats.std_s * 1e3
        );
    }

    // 5. FaultEngine evaluation overhead (isolated per run: hot-path miss & hit)
    {
        const CHECKS: u64 = 100_000;
        let make_rt = || {
            let mut rt = SimRuntime::new(0xBEEF_0005, "bench_faults");
            for idx in 0..8u8 {
                rt.faults.add_rule(
                    Some(ResourceKey::FanDuty(idx).canonical_label().into_owned()),
                    FaultPoint::BeforeStart,
                    FaultKind::Timeout,
                    None,
                );
            }
            rt
        };
        let miss_target = "cpu_tdp_0";
        let miss_stats = run_with_setup(make_rt, |rt| {
            let mut hits = 0u64;
            for i in 0..CHECKS {
                if rt
                    .faults
                    .check_fault(black_box(miss_target), FaultPoint::BeforeStart, i * 1_000)
                    .is_some()
                {
                    hits += 1;
                }
            }
            hits
        });
        println!(
            "fault_engine_eval_miss: checks={CHECKS} runs={MEASURED_RUNS} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2}) ns_per_check={:.1}",
            miss_stats.mean_s * 1e3,
            miss_stats.ci95_half_s * 1e3,
            miss_stats.std_s * 1e3,
            (miss_stats.mean_s * 1e9) / CHECKS as f64
        );

        let hit_target = ResourceKey::FanDuty(0).canonical_label().into_owned();
        let mut last_hits = 0u64;
        let hit_stats = run_with_setup(make_rt, |rt| {
            let mut hits = 0u64;
            for i in 0..CHECKS {
                if rt
                    .faults
                    .check_fault(black_box(&hit_target), FaultPoint::BeforeStart, i * 1_000)
                    .is_some()
                {
                    hits += 1;
                }
            }
            last_hits = hits;
            hits
        });
        println!(
            "fault_engine_eval_hit: checks={CHECKS} hits={last_hits} runs={MEASURED_RUNS} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2}) ns_per_check={:.1}",
            hit_stats.mean_s * 1e3,
            hit_stats.ci95_half_s * 1e3,
            hit_stats.std_s * 1e3,
            (hit_stats.mean_s * 1e9) / CHECKS as f64
        );
    }
}
