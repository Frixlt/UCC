// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave RCA Systemic Gates (`A1-RC-003`, `A1-RC-004`, `A1-RC-005`).

use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use ucc_core::{FanControlLogic, FanLogicType, FanPoint, FanProfile, ThermalSafetyPolicy};
use ucc_hardware::{
    retry_eintr_bounded, FanController, MockPlatformBackend, MockUwccTransport, PlatformBackend,
    PlatformError, ThermalCycleProof, UwccBackend, UwccTransport, DEFAULT_MAX_EINTR_RETRIES,
};

/// A1-RC-003: Flat-zero curve on 50 -> 90 C step MUST NOT emit 0% even on the very first 90 C sample;
/// return hysteresis and HW limits are honored; FanController falls back to auto on invalid/missing sensor.
#[test]
fn a1_rc_003_raw_emergency_predicate_flat_zero_50_to_90c_and_hysteresis() {
    let mut flat_zero = FanProfile::new("flat-zero", "Flat Zero");
    flat_zero.table_cpu = vec![FanPoint::new(30, 0), FanPoint::new(100, 0)];
    flat_zero.table_gpu = flat_zero.table_cpu.clone();

    let policy = ThermalSafetyPolicy::DEFAULT;
    assert_eq!(policy.evaluate_raw_emergency_floor(79), None);
    assert_eq!(policy.evaluate_raw_emergency_floor(80), Some(80));
    assert_eq!(policy.evaluate_raw_emergency_floor(90), Some(100));

    let mut logic = FanControlLogic::with_policy(flat_zero.clone(), FanLogicType::Cpu, policy);
    assert_eq!(logic.report_temperature_checked(50), Some(0));
    // Very first 90 C sample MUST immediately jump to 100% (zero smoothing lag).
    assert_eq!(
        logic.report_temperature_checked(90),
        Some(100),
        "flat-zero curve must emit 100% on the first 90 C sample"
    );

    // Public-path FanController on 50 -> 90 C with flat-zero curve and invalid sensor fallback.
    let backend = MockPlatformBackend::uniwill_default();
    let mut ctrl = FanController::new(&backend, flat_zero, false);
    backend.set_fan_temp(0, 50);
    backend.set_fan_temp(1, 50);
    let snap50 = ctrl.tick(&backend, true, 1_000);
    assert_eq!(snap50.calculated_speeds[0], Some(0));

    backend.set_fan_temp(0, 90);
    let snap90 = ctrl.tick(&backend, true, 2_000);
    assert_eq!(
        snap90.calculated_speeds[0],
        Some(100),
        "public-path FanController must emit 100% on first 90 C sample"
    );

    // Invalid sensor (0 C / out-of-range) triggers fail-closed firmware auto fallback.
    backend.set_fan_temp(0, 0);
    let snap_invalid = ctrl.tick(&backend, true, 3_000);
    assert!(snap_invalid.fallback_auto);
}

/// A1-RC-004: Single-use ThermalCycleProof gates dead-man heartbeat renewal strictly on
/// verified fresh thermal samples + successful I/O in the active owner_generation.
#[test]
fn a1_rc_004_single_use_thermal_cycle_proof_heartbeat_semantics() {
    let mut profile = FanProfile::new("balanced", "Balanced");
    profile.table_cpu = vec![FanPoint::new(30, 30), FanPoint::new(80, 80)];
    profile.table_gpu = profile.table_cpu.clone();

    let backend = MockPlatformBackend::uniwill_default();
    backend.set_mock_deadman_lease_claimed(true);
    let mut ctrl = FanController::new(&backend, profile, false);

    // 1. Valid sensor + successful write -> exactly 1 heartbeat.
    backend.set_fan_temp(0, 55);
    backend.set_fan_temp(1, 50);
    let _ = ctrl.tick(&backend, true, 1_000);
    assert_eq!(backend.mock_heartbeat_count(), 1);

    // 2. Missing/invalid sensor -> 0 new heartbeats.
    backend.set_fan_temp(0, 0);
    let _ = ctrl.tick(&backend, true, 2_000);
    assert_eq!(backend.mock_heartbeat_count(), 1);

    // 3. Cancelled cycle -> 0 new heartbeats.
    backend.set_fan_temp(0, 55);
    let cancelled = AtomicBool::new(true);
    let _ = ctrl.tick_cancellable(&backend, true, 3_000, || cancelled.load(Ordering::SeqCst));
    assert_eq!(backend.mock_heartbeat_count(), 1);

    // 4. Write failure -> 0 new heartbeats.
    backend.set_fail_writes(true);
    let _ = ctrl.tick(&backend, true, 4_000);
    assert_eq!(backend.mock_heartbeat_count(), 1);
    backend.set_fail_writes(false);

    // 5. Proof transfer/revoke/replay rejection on native UwccBackend over MockUwccTransport.
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let uwcc = UwccBackend::new(transport.clone() as Arc<dyn UwccTransport>, None, None);
    // Claim dead-man ownership by writing a manual fan speed.
    uwcc.set_fan_speed_percent(0, 50).unwrap();
    let gen1 = uwcc
        .deadman_owner_generation()
        .expect("deadman generation claimed");
    let proof1 = ThermalCycleProof::issue(gen1, 1).unwrap();
    uwcc.heartbeat_deadman_with_proof(proof1)
        .expect("fresh proof accepted once");

    // Replayed cycle_seq == 1 MUST be rejected.
    let replay = ThermalCycleProof::issue(gen1, 1).unwrap();
    assert!(matches!(
        uwcc.heartbeat_deadman_with_proof(replay),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Revoke + re-claim (transfer) advances generation -> old gen1 proof MUST be rejected.
    uwcc.reset_deadman_lease();
    uwcc.set_fan_speed_percent(0, 55).unwrap();
    let gen2 = uwcc.deadman_owner_generation().unwrap();
    assert_ne!(gen1, gen2);
    let stale_gen_proof = ThermalCycleProof::issue(gen1, 99).unwrap();
    assert!(matches!(
        uwcc.heartbeat_deadman_with_proof(stale_gen_proof),
        Err(PlatformError::InvalidArgument(_))
    ));
    let fresh_gen2_proof = ThermalCycleProof::issue(gen2, 1).unwrap();
    uwcc.heartbeat_deadman_with_proof(fresh_gen2_proof)
        .expect("new generation proof accepted");
}

/// A1-RC-005: Bounded EINTR retry helper never exceeds max_retries + 1 attempts and
/// separates retryable Interrupted from immediate non-retryable I/O errors.
#[test]
fn a1_rc_005_bounded_eintr_retry_never_exceeds_limit() {
    // 1. Persistent EINTR stops at exactly max_retries + 1 attempts and returns Interrupted.
    let calls = AtomicUsize::new(0);
    let err = retry_eintr_bounded(DEFAULT_MAX_EINTR_RETRIES, || {
        calls.fetch_add(1, Ordering::SeqCst);
        Err::<(), io::Error>(io::Error::new(io::ErrorKind::Interrupted, "mock EINTR"))
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(calls.load(Ordering::SeqCst), DEFAULT_MAX_EINTR_RETRIES + 1);

    // 2. Transient EINTR recovering on the final allowed attempt succeeds.
    let calls2 = AtomicUsize::new(0);
    let ok = retry_eintr_bounded(3, || {
        let n = calls2.fetch_add(1, Ordering::SeqCst);
        if n < 3 {
            Err(io::Error::new(io::ErrorKind::Interrupted, "transient"))
        } else {
            Ok(42usize)
        }
    })
    .unwrap();
    assert_eq!(ok, 42);
    assert_eq!(calls2.load(Ordering::SeqCst), 4);

    // 3. Non-retryable EIO fails immediately on attempt 1 without retrying.
    let calls3 = AtomicUsize::new(0);
    let eio = retry_eintr_bounded(DEFAULT_MAX_EINTR_RETRIES, || {
        calls3.fetch_add(1, Ordering::SeqCst);
        Err::<(), io::Error>(io::Error::other("mock EIO"))
    })
    .unwrap_err();
    assert_eq!(eio.kind(), io::ErrorKind::Other);
    assert_eq!(calls3.load(Ordering::SeqCst), 1);
}

/// R2-W3-1: FanController::thermal_cycle_seq synchronizes with backend deadman_last_proof_cycle_seq
/// and resets cleanly on owner_generation rollover so interleaved callers never trigger stale-seq rejection.
#[test]
fn r2_w3_1_fan_controller_thermal_cycle_seq_tracks_backend_and_owner_gen() {
    let backend = MockPlatformBackend::uniwill_default();
    backend.set_mock_deadman_lease_claimed(true);
    backend.set_fan_temp(0, 60);
    backend.set_fan_temp(1, 55);
    let gen1 = backend
        .deadman_owner_generation()
        .expect("deadman generation claimed");

    // Simulate another caller (e.g. uccd while manual fan control was disabled) consuming cycle_seq = 10.
    backend
        .heartbeat_deadman_with_proof(ThermalCycleProof::issue(gen1, 10).unwrap())
        .expect("external proof seq=10 accepted");
    assert_eq!(backend.mock_heartbeat_count(), 1);
    assert_eq!(backend.deadman_last_proof_cycle_seq(), 10);

    // Fresh FanController starting at thermal_cycle_seq=0 MUST immediately sync past 10 -> 11.
    let mut profile = FanProfile::new("balanced", "Balanced");
    profile.table_cpu = vec![FanPoint::new(30, 30), FanPoint::new(80, 80)];
    profile.table_gpu = profile.table_cpu.clone();
    let mut controller = FanController::new(&backend, profile, false);
    controller.tick(&backend, true, 1_000);
    assert_eq!(
        backend.mock_heartbeat_count(),
        2,
        "FanController must renew deadman using seq > backend.deadman_last_proof_cycle_seq()"
    );
    assert_eq!(backend.deadman_last_proof_cycle_seq(), 11);

    // Owner generation rollover resets backend last_proof_cycle_seq -> next tick succeeds with seq = 1.
    backend.reset_deadman_lease();
    backend.set_mock_deadman_lease_claimed(true);
    let gen2 = backend.deadman_owner_generation().unwrap();
    assert_ne!(gen1, gen2);
    controller.tick(&backend, true, 2_000);
    assert_eq!(backend.mock_heartbeat_count(), 3);
    assert_eq!(backend.deadman_last_proof_cycle_seq(), 1);
}
