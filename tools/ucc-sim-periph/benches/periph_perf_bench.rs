// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! Zero-dependency reproducible 8000 Hz HID input pipeline benchmark (`HA3-13`, `F-54`).
//!
//! Uses warmup runs, `>= 5` measured repetitions, `std::hint::black_box` to prevent dead-code
//! elimination, and 95% Student's-t confidence intervals (`mean ± t * std / sqrt(n)`).

use std::hint::black_box;
use std::time::Instant;

use ucc_sim_periph::{
    BoundedInputPipeline, InputPipelineConfig, PeripheralTransport, TargetOs, VirtualPeripheral,
};

const WARMUP_RUNS: usize = 2;
const MEASURED_RUNS: usize = 7;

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

fn run_once(frames: u64) -> (u64, u64, u64) {
    let mut dev =
        VirtualPeripheral::try_new(1, "bench-kbd", PeripheralTransport::UsbHid, TargetOs::Linux)
            .expect("valid bench peripheral");
    let mut pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).expect("pipeline");

    for i in 0..frames {
        let ts_ns = i * 125_000;
        let pressed = (i & 1) == 0;
        if let Some(frame) = dev.emit_key_event(ts_ns, black_box(0x001E), pressed) {
            let _ = black_box(pipe.ingest(frame));
        }
        let _ = black_box(pipe.process_batch(ts_ns + 5_000, 1));
    }
    let report = pipe.report();
    (report.total_processed, report.total_dropped, report.p99_ns)
}

fn main() {
    println!(
        "=== HA3-13 ucc-sim-periph 8000 Hz Input Pipeline Benchmark (warmup={WARMUP_RUNS}, runs={MEASURED_RUNS}, 95% CI) ==="
    );
    const FRAMES: u64 = 160_000; // 20 seconds @ 8000 Hz (125 us period)

    for _ in 0..WARMUP_RUNS {
        let _ = black_box(run_once(black_box(FRAMES)));
    }

    let mut samples = [0.0f64; MEASURED_RUNS];
    let mut last_processed = 0u64;
    let mut last_dropped = 0u64;
    let mut last_p99_ns = 0u64;

    for slot in &mut samples {
        let t0 = Instant::now();
        let (processed, dropped, p99_ns) = run_once(black_box(FRAMES));
        let _ = black_box((processed, dropped, p99_ns));
        *slot = t0.elapsed().as_secs_f64().max(1e-9);
        last_processed = processed;
        last_dropped = dropped;
        last_p99_ns = p99_ns;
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
    let ci95_half_s = student_t_95(samples.len() - 1) * std_s / n.sqrt();
    let sim_s = (FRAMES as f64) * 125e-6;

    println!(
        "hid_8khz_pipeline: frames={FRAMES} runs={MEASURED_RUNS} processed={last_processed} dropped={last_dropped} mean_ms={:.2}±{:.2} (95%CI, std_ms={:.2}) frames_per_sec={:.0} realtime_factor={:.1}x p99_ns={last_p99_ns}",
        mean_s * 1e3,
        ci95_half_s * 1e3,
        std_s * 1e3,
        FRAMES as f64 / mean_s,
        sim_s / mean_s
    );
}
