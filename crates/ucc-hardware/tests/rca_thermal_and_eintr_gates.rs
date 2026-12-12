// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave RCA Systemic Gates (`A1-RC-003`, `A1-RC-004`, `A1-RC-005`).

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use ucc_core::{FanControlLogic, FanLogicType, FanPoint, FanProfile, ThermalSafetyPolicy};
use ucc_hardware::traits::{read_to_end_bounded_eintr, write_all_bounded_eintr};
use ucc_hardware::{
    retry_eintr_bounded, FanController, MockPlatformBackend, MockUwccTransport, PlatformBackend,
    PlatformError, ThermalCycleEvidence, ThermalCycleProof, ThermalPolicyVerdict, UwccBackend,
    UwccTransport, DEFAULT_MAX_EINTR_RETRIES, DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
};

fn verified_proof(owner_generation: u64, cycle_seq: u64) -> ThermalCycleProof {
    ThermalCycleProof::issue_verified(ThermalCycleEvidence {
        owner_generation,
        cycle_seq,
        sample_age_ms: 0,
        max_sample_age_ms: DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
        policy: ThermalPolicyVerdict::Normal,
        actuator_readback_verified: true,
        sensor_fresh: true,
    })
    .expect("valid verified proof")
}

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
    let proof1 = verified_proof(gen1, 1);
    uwcc.heartbeat_deadman_with_proof(proof1)
        .expect("fresh proof accepted once");

    // Replayed cycle_seq == 1 MUST be rejected.
    let replay = verified_proof(gen1, 1);
    assert!(matches!(
        uwcc.heartbeat_deadman_with_proof(replay),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Revoke + re-claim (transfer) advances generation -> old gen1 proof MUST be rejected.
    uwcc.reset_deadman_lease();
    uwcc.set_fan_speed_percent(0, 55).unwrap();
    let gen2 = uwcc.deadman_owner_generation().unwrap();
    assert_ne!(gen1, gen2);
    let stale_gen_proof = verified_proof(gen1, 99);
    assert!(matches!(
        uwcc.heartbeat_deadman_with_proof(stale_gen_proof),
        Err(PlatformError::InvalidArgument(_))
    ));
    let fresh_gen2_proof = verified_proof(gen2, 1);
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
        .heartbeat_deadman_with_proof(verified_proof(gen1, 10))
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

struct MockEintrReader {
    payload: Vec<u8>,
    pos: usize,
    chunk_size: usize,
    eintr_per_chunk: usize,
    eintr_remaining: usize,
    total_calls: usize,
}

impl MockEintrReader {
    fn new(payload: Vec<u8>, chunk_size: usize, eintr_per_chunk: usize) -> Self {
        Self {
            payload,
            pos: 0,
            chunk_size,
            eintr_per_chunk,
            eintr_remaining: eintr_per_chunk,
            total_calls: 0,
        }
    }
}

impl Read for MockEintrReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.total_calls += 1;
        if self.eintr_remaining > 0 {
            self.eintr_remaining -= 1;
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "mock read EINTR",
            ));
        }
        if self.pos >= self.payload.len() {
            return Ok(0);
        }
        let n = (self.payload.len() - self.pos)
            .min(self.chunk_size)
            .min(buf.len());
        buf[..n].copy_from_slice(&self.payload[self.pos..self.pos + n]);
        self.pos += n;
        self.eintr_remaining = self.eintr_per_chunk;
        Ok(n)
    }
}

struct MockEintrWriter {
    written: Vec<u8>,
    chunk_size: usize,
    eintr_per_chunk: usize,
    eintr_remaining: usize,
    total_calls: usize,
    force_zero_write: bool,
}

impl MockEintrWriter {
    fn new(chunk_size: usize, eintr_per_chunk: usize) -> Self {
        Self {
            written: Vec::new(),
            chunk_size,
            eintr_per_chunk,
            eintr_remaining: eintr_per_chunk,
            total_calls: 0,
            force_zero_write: false,
        }
    }
}

impl Write for MockEintrWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.total_calls += 1;
        if self.eintr_remaining > 0 {
            self.eintr_remaining -= 1;
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "mock write EINTR",
            ));
        }
        if self.force_zero_write {
            return Ok(0);
        }
        let n = buf.len().min(self.chunk_size);
        self.written.extend_from_slice(&buf[..n]);
        self.eintr_remaining = self.eintr_per_chunk;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// W2-06: `read_to_end_bounded_eintr` and `write_all_bounded_eintr` fail closed with
/// `ErrorKind::Interrupted` after `DEFAULT_MAX_EINTR_RETRIES` retries and succeed on
/// transient EINTR bursts with payloads >= 256 bytes.
#[test]
fn w2_06_bounded_eintr_read_and_write_helpers_enforce_retry_limit_and_large_payloads() {
    // 1. Persistent EINTR on Read stops at DEFAULT_MAX_EINTR_RETRIES + 1 attempts.
    let mut stuck_reader = MockEintrReader::new(vec![b'A'; 512], 64, DEFAULT_MAX_EINTR_RETRIES + 5);
    let mut out = Vec::new();
    let err =
        read_to_end_bounded_eintr(&mut stuck_reader, &mut out, 1024, DEFAULT_MAX_EINTR_RETRIES)
            .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(stuck_reader.total_calls, DEFAULT_MAX_EINTR_RETRIES + 1);

    // 2. Transient EINTR (< DEFAULT_MAX_EINTR_RETRIES) on Read succeeds for payload >= 256 bytes.
    let payload: Vec<u8> = (0..512usize).map(|i| (i % 251) as u8).collect();
    let mut flaky_reader = MockEintrReader::new(payload.clone(), 96, 3);
    let mut read_buf = Vec::new();
    let n = read_to_end_bounded_eintr(
        &mut flaky_reader,
        &mut read_buf,
        1024,
        DEFAULT_MAX_EINTR_RETRIES,
    )
    .expect("transient EINTR read must succeed");
    assert_eq!(n, payload.len());
    assert_eq!(read_buf, payload);

    // 3. Read exceeding max_bytes stops at max_bytes + 1 bytes to allow overflow detection.
    let mut oversized_reader = MockEintrReader::new(vec![b'Z'; 600], 128, 1);
    let mut bounded_buf = Vec::new();
    let n_over = read_to_end_bounded_eintr(
        &mut oversized_reader,
        &mut bounded_buf,
        300,
        DEFAULT_MAX_EINTR_RETRIES,
    )
    .expect("bounded read should stop cleanly at max_bytes + 1");
    assert_eq!(n_over, 301);
    assert_eq!(bounded_buf.len(), 301);

    // 4. Persistent EINTR on Write stops at DEFAULT_MAX_EINTR_RETRIES + 1 attempts.
    let mut stuck_writer = MockEintrWriter::new(64, DEFAULT_MAX_EINTR_RETRIES + 5);
    let err = write_all_bounded_eintr(&mut stuck_writer, &payload, DEFAULT_MAX_EINTR_RETRIES)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(stuck_writer.total_calls, DEFAULT_MAX_EINTR_RETRIES + 1);

    // 5. Transient EINTR (< DEFAULT_MAX_EINTR_RETRIES) on Write succeeds for payload >= 256 bytes.
    let mut flaky_writer = MockEintrWriter::new(80, 3);
    write_all_bounded_eintr(&mut flaky_writer, &payload, DEFAULT_MAX_EINTR_RETRIES)
        .expect("transient EINTR write must succeed");
    assert_eq!(flaky_writer.written, payload);

    // 6. Write returning Ok(0) fails closed with WriteZero.
    let mut zero_writer = MockEintrWriter::new(64, 0);
    zero_writer.force_zero_write = true;
    let err =
        write_all_bounded_eintr(&mut zero_writer, &payload, DEFAULT_MAX_EINTR_RETRIES).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);
}
