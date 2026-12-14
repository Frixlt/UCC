// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 2 regression tests for `TelemetryStore` boot-clock invariants (R6-1, R6-2):
//! (a) Partial NaN sample (valid CPU, NaN GPU) must NOT extend `watchdog_boot_deadline`.
//! (b) Discarded out-of-order (and cancelled) samples must NOT mutate `last_boot_timestamp`
//!     or `watchdog_boot_deadline`.
//! (c) Recovery `SensorInvalid -> Normal` atomically updates `watchdog_boot_deadline` before
//!     publishing `Normal`, preventing concurrent watchdog re-tripping.

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use ucc_core::clock::{BootTimestamp, OpDeadline};
use ucc_daemon_core::state::{StateStore, TelemetryPatchOutcome, ThermalSafetyState};
use ucc_daemon_core::telemetry::{
    TelemetrySampleInput, TelemetryStore, SENSOR_WATCHDOG_TIMEOUT_NS,
};

const BOOT_ID_A: [u8; 16] = [0xAA; 16];

#[test]
fn r6_1_partial_nan_does_not_extend_watchdog_boot_deadline() {
    let store = Arc::new(StateStore::default());
    let telemetry = TelemetryStore::new(Arc::clone(&store));

    let t0 = 1_000_000_000;
    telemetry.arm_watchdog_boot(t0, BootTimestamp::new(BOOT_ID_A, t0));

    // Initial valid sample with both CPU and GPU establishes baseline boot deadline at t1 + 3s.
    let t1 = 2_000_000_000;
    let out1 = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t1,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(52.0),
            gpu_temp_c: Some(48.0),
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, t1),
    );
    assert!(matches!(out1, TelemetryPatchOutcome::PublishedFull { .. }));
    let baseline_deadline = OpDeadline::Boot(BootTimestamp::new(
        BOOT_ID_A,
        t1 + SENSOR_WATCHDOG_TIMEOUT_NS,
    ));
    assert_eq!(telemetry.watchdog_deadline(), baseline_deadline);

    // Partial NaN sample: CPU is valid, GPU is NaN -> last_boot_timestamp advances,
    // but watchdog_boot_deadline MUST NOT be extended.
    let t2 = 4_000_000_000;
    let out2 = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t2,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(55.0),
            gpu_temp_c: Some(f64::NAN),
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, t2),
    );
    assert!(matches!(out2, TelemetryPatchOutcome::PublishedFull { .. }));
    assert_eq!(
        telemetry.last_boot_timestamp(),
        Some(BootTimestamp::new(BOOT_ID_A, t2))
    );
    assert_eq!(
        telemetry.watchdog_deadline(),
        baseline_deadline,
        "partial NaN sample must not extend watchdog_boot_deadline"
    );

    // Omitting previously-seen GPU while it is Unavailable also must not extend watchdog_boot_deadline.
    let t3 = 4_500_000_000;
    let out3 = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t3,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(54.0),
            gpu_temp_c: None,
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, t3),
    );
    assert!(matches!(out3, TelemetryPatchOutcome::PublishedFull { .. }));
    assert_eq!(
        telemetry.watchdog_deadline(),
        baseline_deadline,
        "sample omitting an Unavailable previously-seen sensor must not extend watchdog_boot_deadline"
    );

    // Watchdog MUST trip at baseline_deadline (t1 + 3s) on the boot clock.
    let tripped = telemetry.evaluate_sensor_watchdog_dual(
        t3,
        BootTimestamp::new(BOOT_ID_A, t1 + SENSOR_WATCHDOG_TIMEOUT_NS),
    );
    assert_eq!(tripped, ThermalSafetyState::SensorInvalid);
}

#[test]
fn r6_2_discarded_out_of_order_sample_does_not_mutate_boot_clock() {
    let store = Arc::new(StateStore::default());
    let telemetry = TelemetryStore::new(Arc::clone(&store));

    let t1 = 10_000_000_000;
    let boot_t1 = BootTimestamp::new(BOOT_ID_A, 10_000_000_000);
    let out1 = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t1,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(46.0),
            ..Default::default()
        },
        boot_t1,
    );
    assert!(matches!(out1, TelemetryPatchOutcome::PublishedFull { .. }));

    let expected_last_boot = Some(boot_t1);
    let expected_deadline = OpDeadline::Boot(BootTimestamp::new(
        BOOT_ID_A,
        boot_t1.boot_ns + SENSOR_WATCHDOG_TIMEOUT_NS,
    ));
    assert_eq!(telemetry.last_boot_timestamp(), expected_last_boot);
    assert_eq!(telemetry.watchdog_deadline(), expected_deadline);

    // Out-of-order sample (sample_started_at_ns < t1) with a much larger boot_ns must be discarded
    // and must NOT change last_boot_timestamp or watchdog_boot_deadline.
    let out_ooo = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t1 - 1,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(49.0),
            gpu_temp_c: Some(45.0),
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, 99_000_000_000),
    );
    assert_eq!(out_ooo, TelemetryPatchOutcome::DiscardedCancelled);
    assert_eq!(
        telemetry.last_boot_timestamp(),
        expected_last_boot,
        "discarded out-of-order sample must not mutate last_boot_timestamp"
    );
    assert_eq!(
        telemetry.watchdog_deadline(),
        expected_deadline,
        "discarded out-of-order sample must not mutate watchdog_boot_deadline"
    );

    // Cancelled sample must also leave boot_clock untouched.
    let out_cancelled = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t1 + 1_000_000_000,
            sampled_committed_gen: 0,
            cancelled: true,
            cpu_temp_c: Some(49.0),
            gpu_temp_c: Some(45.0),
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, 88_000_000_000),
    );
    assert_eq!(out_cancelled, TelemetryPatchOutcome::DiscardedCancelled);
    assert_eq!(telemetry.last_boot_timestamp(), expected_last_boot);
    assert_eq!(telemetry.watchdog_deadline(), expected_deadline);

    // Accepted sample with same boot_id and smaller boot_ns must clamp monotonically.
    let out_mono = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t1 + 1_000_000_000,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(49.0),
            gpu_temp_c: Some(45.0),
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, boot_t1.boot_ns - 500_000_000),
    );
    assert!(matches!(
        out_mono,
        TelemetryPatchOutcome::PublishedFull { .. }
    ));
    assert_eq!(telemetry.last_boot_timestamp(), expected_last_boot);
    assert_eq!(telemetry.watchdog_deadline(), expected_deadline);
}

#[test]
fn r6_2_recovery_sensor_invalid_to_normal_updates_boot_deadline_before_publishing_normal() {
    let store = Arc::new(StateStore::default());
    let telemetry = Arc::new(TelemetryStore::new(Arc::clone(&store)));

    // Establish initial valid sample, then trip watchdog on boot clock.
    let t0 = 1_000_000_000;
    telemetry.arm_watchdog_boot(t0, BootTimestamp::new(BOOT_ID_A, t0));
    telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: t0,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(45.0),
            ..Default::default()
        },
        BootTimestamp::new(BOOT_ID_A, t0),
    );

    let trip_awake = t0 + 1_000_000_000;
    let trip_boot = BootTimestamp::new(BOOT_ID_A, t0 + SENSOR_WATCHDOG_TIMEOUT_NS + 1_000_000_000);
    assert_eq!(
        telemetry.evaluate_sensor_watchdog_dual(trip_awake, trip_boot),
        ThermalSafetyState::SensorInvalid
    );

    // Recover with valid safe temperatures (< 80 °C) at ts >= tripped_at and new boot timestamp.
    let recover_awake = trip_awake + 100_000_000;
    let recover_boot = BootTimestamp::new(BOOT_ID_A, trip_boot.boot_ns + 100_000_000);
    let out = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: recover_awake,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(55.0),
            gpu_temp_c: Some(50.0),
            ..Default::default()
        },
        recover_boot,
    );
    assert!(matches!(out, TelemetryPatchOutcome::PublishedFull { .. }));
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::Normal
    );
    assert_eq!(
        telemetry.watchdog_deadline(),
        OpDeadline::Boot(BootTimestamp::new(
            BOOT_ID_A,
            recover_boot.boot_ns + SENSOR_WATCHDOG_TIMEOUT_NS,
        ))
    );
    assert_eq!(
        telemetry.evaluate_sensor_watchdog_dual(recover_awake, recover_boot),
        ThermalSafetyState::Normal
    );

    // Concurrent check: a reader thread evaluating the watchdog at `next_recover_boot` while
    // the writer transitions SensorInvalid -> Normal must never observe Normal paired with an
    // expired boot deadline (which would falsely re-trip SensorInvalid).
    let mut base_awake = recover_awake;
    let mut base_boot_ns = recover_boot.boot_ns;
    for _ in 0..64 {
        let trip_a = base_awake + 500_000_000;
        let trip_b_ns = base_boot_ns + SENSOR_WATCHDOG_TIMEOUT_NS + 1_000_000_000;
        let trip_b = BootTimestamp::new(BOOT_ID_A, trip_b_ns);
        assert_eq!(
            telemetry.evaluate_sensor_watchdog_dual(trip_a, trip_b),
            ThermalSafetyState::SensorInvalid
        );

        let rec_a = trip_a + 100_000_000;
        let rec_b_ns = trip_b_ns + 100_000_000;
        let rec_b = BootTimestamp::new(BOOT_ID_A, rec_b_ns);

        let start_barrier = Arc::new(Barrier::new(2));
        let done = Arc::new(AtomicBool::new(false));
        let false_retrip = Arc::new(AtomicBool::new(false));

        let t_reader = Arc::clone(&telemetry);
        let s_reader = Arc::clone(&store);
        let b_reader = Arc::clone(&start_barrier);
        let d_reader = Arc::clone(&done);
        let f_reader = Arc::clone(&false_retrip);

        let handle = thread::spawn(move || {
            b_reader.wait();
            while !d_reader.load(Ordering::Acquire) {
                if s_reader.load().observed.thermal_safety == ThermalSafetyState::Normal {
                    let dl = t_reader.watchdog_deadline();
                    let expired = match dl {
                        OpDeadline::Boot(b) => b.is_expired_relative_to(rec_b),
                        _ => true,
                    };
                    if expired {
                        f_reader.store(true, Ordering::Release);
                    }
                    let eval = t_reader.evaluate_sensor_watchdog_dual(rec_a, rec_b);
                    if eval == ThermalSafetyState::SensorInvalid {
                        f_reader.store(true, Ordering::Release);
                    }
                }
            }
        });

        start_barrier.wait();
        telemetry.publish_sample_with_boot(
            TelemetrySampleInput {
                sample_started_at_ns: rec_a,
                sampled_committed_gen: 0,
                cancelled: false,
                cpu_temp_c: Some(54.0),
                gpu_temp_c: Some(49.0),
                ..Default::default()
            },
            rec_b,
        );
        done.store(true, Ordering::Release);
        handle.join().expect("reader thread must not panic");

        assert!(
            !false_retrip.load(Ordering::Acquire),
            "observed Normal before watchdog_boot_deadline was updated"
        );
        assert_eq!(
            store.load().observed.thermal_safety,
            ThermalSafetyState::Normal
        );

        base_awake = rec_a;
        base_boot_ns = rec_b_ns;
    }
}

/// W1-21 (R3-04, RC-P03): `CapabilityRegistry::upsert` and `mark_degraded` must saturate at
/// `u64::MAX` instead of panicking on generation overflow.
#[test]
fn w1_21_capability_registry_saturates_generation_at_u64_max() {
    use ucc_contracts::{
        CapabilityAvailability, CapabilityConstraints, CapabilityDescriptor, CapabilityDomain,
        CapabilityId, CapabilitySnapshot, CONTRACT_VERSION,
    };
    use ucc_daemon_core::telemetry::CapabilityRegistry;

    let reg = CapabilityRegistry::new(CapabilitySnapshot {
        generation: u64::MAX,
        ..CapabilitySnapshot::default()
    });

    let gen_after_upsert = reg.upsert(CapabilityDescriptor {
        id: CapabilityId::new("display.brightness"),
        version: CONTRACT_VERSION,
        domain: CapabilityDomain::Display,
        supported: true,
        availability: CapabilityAvailability::Available,
        constraints: CapabilityConstraints::Range {
            min: 0,
            max: 100,
            step: 1,
            unit: "%".to_string(),
        },
        read_only: false,
    });
    assert_eq!(gen_after_upsert, u64::MAX);
    assert_eq!(reg.snapshot().generation, u64::MAX);
    assert!(reg.snapshot().entries.contains_key("display.brightness"));

    let gen_after_degraded = reg.mark_degraded("display.brightness", "backlight i2c fault");
    assert_eq!(gen_after_degraded, Some(u64::MAX));
    let snap = reg.snapshot();
    assert_eq!(snap.generation, u64::MAX);
    assert!(matches!(
        snap.entries.get("display.brightness").map(|d| &d.availability),
        Some(CapabilityAvailability::Degraded { reason }) if reason == "backlight i2c fault"
    ));
}
