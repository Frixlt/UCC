// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! Zero-dependency reproducible 8000 Hz HID input pipeline benchmark (`HA3-13`).

use std::time::Instant;

use ucc_sim_periph::{
    BoundedInputPipeline, InputPipelineConfig, PeripheralTransport, TargetOs, VirtualPeripheral,
};

fn main() {
    println!("=== HA3-13 ucc-sim-periph 8000 Hz Input Pipeline Benchmark ===");
    const FRAMES: u64 = 160_000; // 20 seconds @ 8000 Hz (125 us period)
    let mut dev =
        VirtualPeripheral::new(1, "bench-kbd", PeripheralTransport::UsbHid, TargetOs::Linux);
    let mut pipe = BoundedInputPipeline::new(InputPipelineConfig::default()).expect("pipeline");

    let t0 = Instant::now();
    for i in 0..FRAMES {
        let ts_ns = i * 125_000;
        let pressed = (i & 1) == 0;
        if let Some(frame) = dev.emit_key_event(ts_ns, 0x001E, pressed) {
            let _ = pipe.ingest(frame);
        }
        let _ = pipe.process_batch(ts_ns + 5_000, 1);
    }
    let report = pipe.report();
    let elapsed = t0.elapsed();
    let secs = elapsed.as_secs_f64().max(1e-9);
    let sim_s = (FRAMES as f64) * 125e-6;
    println!(
        "hid_8khz_pipeline: frames={FRAMES} processed={} dropped={} elapsed_ms={:.2} frames_per_sec={:.0} realtime_factor={:.1}x p99_ns={}",
        report.total_processed,
        report.total_dropped,
        secs * 1e3,
        FRAMES as f64 / secs,
        sim_s / secs,
        report.p99_ns
    );
}
