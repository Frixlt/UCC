// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave-3 deterministic integration tests for `ucc-daemon-core` covering remaining
//! uncovered patch paths across:
//! - `state.rs`
//! - `odm_tdp.rs`
//! - `telemetry.rs`
//! - `journal_io.rs` and `journal_guard.rs`
//! - `lifecycle.rs`
//! - `arbiter.rs`, `arbiter_queue.rs`, and `arbiter_conflict.rs`
//! - `executor.rs`, `executor_leases.rs`, `executor_dispatch.rs`, and `idempotency.rs`

mod common;
use common::BoundedBarrier as Barrier;
use std::borrow::Cow;
use std::fs;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CapabilityAvailability, CapabilityConstraints,
    CapabilityDescriptor, CapabilityDomain, CapabilityId, CapabilitySnapshot, CasOutcome,
    CoreCommand, JournalEntry, LeasePriority, LeaseRequest, LeaseResource, LeaseScope, LeaseSpec,
    LifecycleState, OpId as ContractOpId, OwnershipState, PrivilegeLevel, ResourceKey,
    ResourceValue, SessionIdentity, TrustZone, WriteState, CONTRACT_VERSION,
};
use ucc_core::clock::{
    AwakeInstant, BootTimestamp, DeterministicClock, MockDeterministicClock, OpDeadline,
};
use ucc_daemon_core::arbiter::{PhysicalBus, PhysicalConflictSet};
use ucc_daemon_core::lifecycle::{ResumePreconditions, ResumeSafetyCheck};
use ucc_daemon_core::{
    ensure_parent_dir_durable, ActionExecutor, ActionHardwarePort, ArbiterError, ArbiterLimits,
    ArbiterPriority, CapabilityRegistry, DomainMask, EventBus, FreshnessMetrics, HardwareArbiter,
    HardwareDomain, HardwareHealth, JournalTransactionGuard, LeaseManager, LeaseQuotas,
    LifecycleCoordinator, LifecycleError, Observation, OdmTdpHardwarePort, OdmTdpStep,
    P0SafetyHardwarePort, StateSnapshot, StateStore, StepApplyOutcome, StepError,
    TelemetrySampleInput, TelemetryStore, ThermalSafetyState, TransitionStatus, TxJournal, TxStep,
    SENSOR_WATCHDOG_TIMEOUT_NS,
};

// ============================================================================
// Shared test helpers
// ============================================================================

fn boot_ts(id_byte: u8, ns: u64) -> BootTimestamp {
    BootTimestamp::new([id_byte; 16], ns)
}

fn core_auth(name: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::internal(name),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn plugin_admin_auth(name: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::internal(name),
        granted: PrivilegeLevel::ManagePlugins,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn user_auth(uid: u32, key: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal {
            quota_key: key.to_string(),
            uid: Some(uid),
            pid: Some(4321),
            transport_id: Some(format!("dbus:{uid}")),
        },
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn make_session(conn: &str, principal: &str, gen: u64) -> SessionIdentity {
    SessionIdentity {
        connection_id: conn.to_string(),
        principal: principal.to_string(),
        generation: gen,
    }
}

fn make_env(
    payload: ActionPayload,
    auth: AuthContext,
    session: Option<SessionIdentity>,
    idem_key: Option<&str>,
    lease: Option<LeaseSpec>,
) -> ActionEnvelope {
    let id = payload.action_id();
    ActionEnvelope {
        correlation_id: 1,
        request: ActionRequest {
            schema_version: CONTRACT_VERSION,
            id,
            payload,
            expected_revision: None,
            idempotency_key: idem_key.map(str::to_string),
            deadline_ms: None,
            lease,
        },
        auth,
        session,
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
    }
}

fn make_running_state_store() -> Arc<StateStore> {
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.observed.ownership = OwnershipState::Claimed(1);
        st.observed.arbiter_epoch = 1;
        st.observed
            .domain_health
            .insert(Cow::Borrowed("ec"), HardwareHealth::Healthy);
    });
    store
}

fn mk_journal_entry(op_id: u64, resource: &str, state: WriteState) -> JournalEntry {
    JournalEntry {
        op_id: ContractOpId(op_id),
        resource: ResourceKey::new(resource),
        baseline_value: ResourceValue::U64(10),
        target_value: ResourceValue::U64(20),
        expected_resource_rev: 1,
        state,
    }
}

// ============================================================================
// 1. state.rs coverage
// ============================================================================

#[test]
fn state_observation_freshness_enums_poison_and_serde_roundtrip() {
    let stale = Observation::Stale {
        last_value: 42u32,
        last_at_ns: 1_000,
        source: Cow::Borrowed("test"),
        resource_rev: 1,
    };
    assert_eq!(stale.value(), Some(&42));
    assert_eq!(Observation::<u32>::Unknown.value(), None);
    assert_eq!(Observation::<u32>::Unsupported.value(), None);
    assert_eq!(Observation::<u32>::Unavailable.value(), None);

    assert_eq!(TransitionStatus::InProgress.as_str(), "in_progress");
    assert_eq!(HardwareHealth::Recovering.as_str(), "recovering");
    assert_eq!(ThermalSafetyState::Warning.as_str(), "warning");

    let store = StateStore::new(StateSnapshot::default());
    store.commit_transition(|st| {
        st.observed.freshness.last_tick_attempt_ns = Some(5_000);
        st.observed.freshness.last_device_contact_ns = Some(4_000);
        st.observed.freshness.last_verified_readback_ns = Some(3_000);
        st.observed.freshness.last_valid_temperature_ns = Some(2_000);
        st.observed
            .domain_health
            .insert(Cow::Borrowed("ec"), HardwareHealth::Poisoned);
    });

    // Overwrite freshness with None and clear domain_health; commit_transition must preserve both
    // monotonic freshness timestamps (None, Some(b)) and poisoned domain health (re-insertion).
    store.commit_transition(|st| {
        st.observed.freshness = FreshnessMetrics::default();
        st.observed.domain_health.clear();
    });

    let snap = store.load();
    assert_eq!(snap.observed.freshness.last_tick_attempt_ns, Some(5_000));
    assert_eq!(snap.observed.freshness.last_device_contact_ns, Some(4_000));
    assert_eq!(
        snap.observed.freshness.last_verified_readback_ns,
        Some(3_000)
    );
    assert_eq!(
        snap.observed.freshness.last_valid_temperature_ns,
        Some(2_000)
    );
    assert_eq!(
        snap.observed.domain_health.get("ec"),
        Some(&HardwareHealth::Poisoned)
    );

    // Serde roundtrip of StateSnapshot exercises arc_serde::{serialize, deserialize}.
    let json = serde_json::to_string(snap.as_ref()).expect("serialize StateSnapshot");
    let decoded: StateSnapshot = serde_json::from_str(&json).expect("deserialize StateSnapshot");
    assert_eq!(decoded, **snap);
}

// ============================================================================
// 2. odm_tdp.rs coverage
// ============================================================================

struct MockOdmTdpPort {
    tdp: Mutex<Vec<u32>>,
    odm: Mutex<Option<u8>>,
    rev: AtomicU64,
    thermal_override: AtomicBool,
}

impl MockOdmTdpPort {
    fn new(tdp: Vec<u32>, odm: Option<u8>, rev: u64) -> Self {
        Self {
            tdp: Mutex::new(tdp),
            odm: Mutex::new(odm),
            rev: AtomicU64::new(rev),
            thermal_override: AtomicBool::new(false),
        }
    }
}

impl OdmTdpHardwarePort for MockOdmTdpPort {
    fn read_tdp(&self) -> Result<Vec<u32>, String> {
        Ok(self.tdp.lock().unwrap().clone())
    }

    fn write_tdp(&self, channels: &[u32]) -> Result<(), String> {
        *self.tdp.lock().unwrap() = channels.to_vec();
        Ok(())
    }

    fn read_odm_mode(&self) -> Result<Option<u8>, String> {
        Ok(*self.odm.lock().unwrap())
    }

    fn write_odm_mode(&self, mode: u8) -> Result<(), String> {
        *self.odm.lock().unwrap() = Some(mode);
        Ok(())
    }

    fn current_resource_rev(&self) -> u64 {
        self.rev.load(Ordering::Acquire)
    }

    fn is_thermal_override_active(&self) -> bool {
        self.thermal_override.load(Ordering::Acquire)
    }
}

#[test]
fn odm_tdp_step_encoding_readback_mismatch_and_compensation_branches() {
    let port = Arc::new(MockOdmTdpPort::new(vec![25, 35], None, 7));
    let step = OdmTdpStep::new(Arc::clone(&port), 2, vec![45, 55]);

    assert_eq!(step.domain(), HardwareDomain::Ec);
    assert_eq!(step.resource_key(), ResourceKey::new("ec.odm_tdp"));

    // capture_baseline when read_odm_mode returns Ok(None) exercises encode_state(None, ...).
    let baseline = step.capture_baseline().expect("capture baseline");
    assert_eq!(
        step.verify_readback(&baseline),
        Ok(()),
        "decode_state_raw with odm tag 0 succeeds"
    );

    // Malformed expected values in verify_readback exercise decode_state_raw error paths.
    assert!(matches!(
        step.verify_readback(&ResourceValue::U64(9)),
        Err(StepError::ApplyError(_))
    ));
    assert!(matches!(
        step.verify_readback(&ResourceValue::Bytes(vec![1])),
        Err(StepError::ApplyError(_))
    ));
    assert!(matches!(
        step.verify_readback(&ResourceValue::Bytes(vec![1, 2, 3])),
        Err(StepError::ApplyError(_))
    ));
    assert!(matches!(
        step.verify_readback(&ResourceValue::Bytes(vec![9, 0, 25, 0, 0, 0])),
        Err(StepError::ApplyError(_))
    ));

    // Apply target and verify TDP mismatch and ODM mismatch readbacks.
    let applied = step.apply().expect("apply");
    let target = step.planned_target();
    assert!(matches!(applied, StepApplyOutcome::Applied { .. }));
    assert_eq!(step.verify_readback(&target), Ok(()));

    // Mutate TDP -> ReadbackMismatch on TDP.
    *port.tdp.lock().unwrap() = vec![10, 20];
    assert!(matches!(
        step.verify_readback(&target),
        Err(StepError::ReadbackMismatch { .. })
    ));

    // Restore TDP, mutate ODM mode -> ReadbackMismatch on ODM mode.
    *port.tdp.lock().unwrap() = vec![45, 55];
    *port.odm.lock().unwrap() = Some(1);
    assert!(matches!(
        step.verify_readback(&target),
        Err(StepError::ReadbackMismatch { .. })
    ));

    // compensate() branches: StaleRev, thermal override Conflict, invalid baseline/target, default None.
    assert_eq!(
        step.compensate(&baseline, &target, 6),
        CasOutcome::StaleRev { actual_rev: 7 }
    );

    port.thermal_override.store(true, Ordering::Release);
    assert!(matches!(
        step.compensate(&baseline, &target, 7),
        CasOutcome::Conflict { .. }
    ));
    port.thermal_override.store(false, Ordering::Release);

    assert!(matches!(
        step.compensate(&ResourceValue::U64(0), &target, 7),
        CasOutcome::Failed(msg) if msg.contains("invalid baseline")
    ));
    assert!(matches!(
        step.compensate(&baseline, &ResourceValue::Bytes(vec![9, 0]), 7),
        CasOutcome::Failed(msg) if msg.contains("invalid target")
    ));
    assert!(matches!(
        step.compensate(&baseline, &target, 7),
        CasOutcome::Failed(msg) if msg.contains("unsupported")
    ));

    // reconcile_with_winner is an explicit no-op Ok(()).
    assert_eq!(step.reconcile_with_winner(99, &baseline), Ok(()));
}

// ============================================================================
// 3. telemetry.rs coverage
// ============================================================================

#[test]
fn telemetry_capability_degraded_watchdog_bounds_and_recovery_gates() {
    let reg = CapabilityRegistry::new(CapabilitySnapshot::default());
    assert_eq!(reg.mark_degraded("missing.cap", "absent"), None);

    let g1 = reg.upsert(CapabilityDescriptor {
        id: CapabilityId::new("ec.fans"),
        version: CONTRACT_VERSION,
        domain: CapabilityDomain::Cooling,
        supported: true,
        availability: CapabilityAvailability::Available,
        constraints: CapabilityConstraints::Bool,
        read_only: false,
    });
    assert_eq!(g1, 1);

    let g2 = reg.mark_degraded("ec.fans", "ec timeout");
    assert_eq!(g2, Some(2));
    let cap_snap = reg.snapshot();
    assert_eq!(
        cap_snap.entries["ec.fans"].availability,
        CapabilityAvailability::Degraded {
            reason: "ec timeout".to_string()
        }
    );

    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let tel = TelemetryStore::new(Arc::clone(&store));
    tel.arm_watchdog(1_000);
    // watchdog_deadline before any BootTimestamp returns OpDeadline::Awake.
    let dl = tel.watchdog_deadline();
    assert!(
        matches!(dl, OpDeadline::Awake(ad) if ad.0.as_nanos() == 1_000 + SENSOR_WATCHDOG_TIMEOUT_NS)
    );

    // Invalid CPU temp, negative/non-finite power draw, and no-temp sample ((false, false)).
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 2_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(f64::NAN),
        gpu_temp_c: None,
        cpu_power_draw_w: Some(-5.0),
        gpu_power_draw_w: Some(f64::INFINITY),
        fan_rpms: vec![],
        pl1_w: None,
    });
    let s1 = store.load();
    assert_eq!(s1.observed.cpu_temp_c, Observation::Unavailable);
    assert_eq!(s1.observed.cpu_power_draw_w, Observation::Unavailable);
    assert_eq!(s1.observed.gpu_power_draw_w, Observation::Unavailable);

    // Sample with neither CPU nor GPU temp exercises (false, false) => false.
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 3_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: None,
        gpu_temp_c: None,
        cpu_power_draw_w: Some(15.0),
        gpu_power_draw_w: Some(20.0),
        fan_rpms: vec![2000],
        pl1_w: None,
    });

    // Trip the sensor watchdog to enter SensorInvalid.
    let trip_ns = 3_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 10;
    let tripped = tel.evaluate_sensor_watchdog(trip_ns);
    assert_eq!(tripped, ThermalSafetyState::SensorInvalid);

    // Put CPU temp into UnverifiedWriteThrough (unsafe: >= 80 C), omit CPU temp, send valid GPU temp ->
    // stays SensorInvalid via UnverifiedWriteThrough arm in obs_unsafe.
    store.commit_transition(|st| {
        st.observed.cpu_temp_c = Observation::UnverifiedWriteThrough {
            value: 85.0,
            written_at_ns: trip_ns + 5,
            source: Cow::Borrowed("test"),
            resource_rev: 1,
        };
    });
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: trip_ns + 10,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: None,
        gpu_temp_c: Some(50.0),
        ..Default::default()
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // Put CPU temp into Unsupported, omit CPU temp -> stays SensorInvalid via Unsupported arm.
    store.commit_transition(|st| {
        st.observed.cpu_temp_c = Observation::Unsupported;
    });
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: trip_ns + 20,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: None,
        gpu_temp_c: Some(50.0),
        ..Default::default()
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // Put CPU temp into fresh safe UnverifiedWriteThrough (< 80 C, >= tripped_at), then test boot_ts
    // recovery when last_cpu_boot_ts is None (never seen on boot axis) -> boot_sensor_unsafe `_ => true`.
    store.commit_transition(|st| {
        st.observed.cpu_temp_c = Observation::UnverifiedWriteThrough {
            value: 55.0,
            written_at_ns: trip_ns + 25,
            source: Cow::Borrowed("test"),
            resource_rev: 1,
        };
    });
    tel.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: trip_ns + 30,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: None,
            gpu_temp_c: Some(50.0),
            ..Default::default()
        },
        boot_ts(0x22, trip_ns + 30),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // Now publish both CPU and GPU valid temps with boot_ts -> recovers to Normal.
    tel.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: trip_ns + 40,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(55.0),
            gpu_temp_c: Some(50.0),
            ..Default::default()
        },
        boot_ts(0x22, trip_ns + 40),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::Normal
    );
}

// ============================================================================
// 4. journal_io.rs and journal_guard.rs coverage
// ============================================================================

#[test]
fn journal_io_nested_parent_compaction_collision_boot_id_and_schema_validation() {
    let dir = TempDir::new().expect("tempdir");

    // 1. Nested non-existent parent directory creation in open_journal_append.
    let nested_path = dir.path().join("deep/nested/tx.jsonl");
    let journal = TxJournal::new(&nested_path);
    let e1 = mk_journal_entry(1, "ec.tdp", WriteState::ConfirmedApplied);
    journal
        .append_durable_batch(1, &[e1])
        .expect("append creates nested parent dirs");
    assert!(nested_path.exists());

    // 2. Compaction temp-file AlreadyExists retry loop in create_compact_temp.
    // Pre-create candidate temp files for low sequence numbers so at least one collides.
    let pid = std::process::id();
    for seq in 0..8u64 {
        let mut tmp_os = nested_path.as_os_str().to_os_string();
        tmp_os.push(format!(".tmp.{pid}.{seq}"));
        fs::write(tmp_os, b"occupied").expect("pre-create collision file");
    }
    journal
        .compact(&[1])
        .expect("compact skips existing temp files");

    // 3. Journal whose parent is a regular file fails sync_parent_dir / append cleanly.
    let file_as_dir = dir.path().join("not_a_dir");
    fs::write(&file_as_dir, b"regular file").expect("write regular file");
    let bad_journal = TxJournal::new(file_as_dir.join("tx.jsonl"));
    let err = bad_journal
        .append_durable_batch(2, &[mk_journal_entry(2, "ec.tdp", WriteState::NotStarted)])
        .expect_err("parent is a regular file");
    assert!(matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
    ));

    // 4. boot_id_hex::deserialize paths: null, uppercase hex, wrong length, invalid hex chars.
    let boot_path = dir.path().join("boot_cases.jsonl");
    let entry_json = serde_json::to_string(&mk_journal_entry(
        10,
        "ec.odm",
        WriteState::ConfirmedApplied,
    ))
    .expect("serialize entry");

    // Null boot_id, uppercase hex boot_id, wrong length, and invalid hex chars (serde parses
    // boot_id before checksum validation, so each exercises boot_id_hex::deserialize and then
    // fails closed with InvalidData).
    for (tx_id, boot_json) in [
        (1u64, "null"),
        (2u64, "\"AABBCCDDEEFF00112233445566778899\""),
        (3u64, "\"abcd\""),
        (4u64, "\"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\""),
    ] {
        let line = format!(
            "{{\"schema_version\":1,\"tx_id\":{tx_id},\"checksum_fnv64\":0,\"boot_id\":{boot_json},\"entry\":{entry_json}}}\n"
        );
        fs::write(&boot_path, &line).expect("write boot_id case");
        let err = TxJournal::new(&boot_path)
            .replay_and_recover()
            .expect_err("corrupt/mismatched checksum line must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // 5. Raw schema_version validation: malformed token (`1abc`).
    let schema_path = dir.path().join("schema_cases.jsonl");
    let line_bad_token = "{\"schema_version\":1abc,\"tx_id\":5}\n";
    fs::write(&schema_path, line_bad_token).expect("write bad schema token");
    let err_tok = TxJournal::new(&schema_path)
        .replay_and_recover()
        .expect_err("malformed schema_version token must fail closed");
    assert_eq!(err_tok.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn journal_guard_validation_idempotent_dispatch_and_finish_errors() {
    let dir = TempDir::new().expect("tempdir");
    let journal_path = dir.path().join("guard/tx.jsonl");
    ensure_parent_dir_durable(&journal_path).expect("ensure_parent_dir_durable");
    let journal = TxJournal::new(&journal_path);

    // Empty intent batch -> InvalidInput.
    let empty_err = match JournalTransactionGuard::begin(&journal, 1, vec![]) {
        Ok(_) => panic!("expected empty intent batch to fail"),
        Err(e) => e,
    };
    assert_eq!(empty_err.kind(), io::ErrorKind::InvalidInput);

    // Non-NotStarted intent entry -> InvalidInput.
    let bad_state_err = match JournalTransactionGuard::begin(
        &journal,
        2,
        vec![mk_journal_entry(2, "ec.tdp", WriteState::Dispatched)],
    ) {
        Ok(_) => panic!("expected non-NotStarted intent entry to fail"),
        Err(e) => e,
    };
    assert_eq!(bad_state_err.kind(), io::ErrorKind::InvalidInput);

    // Valid guard: tx_id(), idempotent mark_dispatched(), and mismatched finish() length.
    let intent = mk_journal_entry(3, "ec.tdp", WriteState::NotStarted);
    let mut guard =
        JournalTransactionGuard::begin(&journal, 42, vec![intent]).expect("begin valid guard");
    assert_eq!(guard.tx_id(), 42);
    assert!(!guard.is_dispatched());
    guard.mark_dispatched().expect("first mark_dispatched");
    assert!(guard.is_dispatched());
    // Second call is an idempotent no-op.
    guard
        .mark_dispatched()
        .expect("second mark_dispatched idempotent");

    let finish_err = guard
        .finish(&[])
        .expect_err("finish with mismatched batch length must fail");
    assert_eq!(finish_err.kind(), io::ErrorKind::InvalidInput);
}

// ============================================================================
// 5. lifecycle.rs coverage
// ============================================================================

struct OkP0Port;

impl P0SafetyHardwarePort for OkP0Port {
    fn set_pwup(&self, _enable: bool, _level: u8) -> Result<(), String> {
        Ok(())
    }
    fn set_mode_enable(&self, _enable: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_fans_auto(&self) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn lifecycle_resume_awake_check_and_claim_ownership_worker_stopped() {
    // 1. Valid resume with recorded suspend awake + boot timestamps passes awake regression check.
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let coord = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(200),
    );
    coord.mark_running(false).expect("Starting -> Running");
    coord.record_suspend_clock(AwakeInstant::from_nanos(10_000), boot_ts(0x55, 20_000));
    let rep = coord.suspend(Arc::new(OkP0Port)).expect("suspend");
    assert!(rep.all_ok());
    coord.begin_resume().expect("begin_resume");

    let epoch = coord
        .mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(15_000),
                boot_now: boot_ts(0x55, 30_000),
            },
        )
        .expect("resume with monotonic awake & boot clocks succeeds");
    assert!(epoch >= 2);
    arbiter.shutdown_workers();

    // 2. WorkerStopped during claim_ownership inside mark_running maps to InvalidTransition.
    let arbiter2 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store2 = Arc::new(StateStore::new(StateSnapshot::default()));
    let coord2 = LifecycleCoordinator::new(
        Arc::clone(&arbiter2),
        Arc::clone(&store2),
        Duration::from_millis(200),
    );
    arbiter2.shutdown_workers();
    let err = coord2
        .mark_running(false)
        .expect_err("mark_running after shutdown_workers must fail");
    assert!(matches!(
        err,
        LifecycleError::InvalidTransition {
            from: LifecycleState::Starting,
            to: LifecycleState::Running
        }
    ));
}

// ============================================================================
// 6. arbiter.rs, arbiter_queue.rs, and arbiter_conflict.rs coverage
// ============================================================================

#[test]
fn arbiter_conflict_masks_limits_reentrant_poison_and_cancellation() {
    // Domain conflict masks & PhysicalBus / PhysicalConflictSet helpers.
    assert_eq!(
        HardwareDomain::SysfsCpu.conflict_mask(),
        DomainMask::SYSFS_CPU
    );
    assert_eq!(HardwareDomain::Nvml.conflict_mask(), DomainMask::NVML);
    assert_eq!(
        HardwareDomain::BleCooler.conflict_mask(),
        DomainMask::BLE_COOLER
    );
    assert_eq!(
        PhysicalBus::EcAcpi.domain_mask(),
        DomainMask::EC_ACPI_CONFLICT
    );
    assert_eq!(PhysicalBus::CpuSysfs.domain_mask(), DomainMask::SYSFS_CPU);
    assert_eq!(PhysicalBus::GpuNvml.domain_mask(), DomainMask::NVML);
    assert_eq!(PhysicalBus::BleGatt.domain_mask(), DomainMask::BLE_COOLER);
    for d in HardwareDomain::ALL {
        assert_eq!(PhysicalConflictSet::conflict_mask(d), d.conflict_mask());
    }

    // ArbiterLimits::limit_for across all 5 priorities.
    let limits = ArbiterLimits::default();
    assert_eq!(limits.limit_for(ArbiterPriority::P0Safety), limits.p0_limit);
    assert_eq!(
        limits.limit_for(ArbiterPriority::P1ProfileTx),
        limits.p1_limit
    );
    assert_eq!(
        limits.limit_for(ArbiterPriority::P2Interactive),
        limits.p2_limit
    );
    assert_eq!(
        limits.limit_for(ArbiterPriority::P3Periodic),
        limits.p3_limit
    );
    assert_eq!(
        limits.limit_for(ArbiterPriority::P4Telemetry),
        limits.p4_limit
    );

    let arbiter = Arc::new(HardwareArbiter::new(limits));

    // P0 submitted while ownership is Free -> Fenced.
    let free_p0 = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P0Safety,
        None,
        Duration::from_millis(50),
        |_| 1,
    );
    assert!(matches!(
        free_p0,
        Err(ArbiterError::Fenced {
            ownership: OwnershipState::Free,
            ..
        })
    ));

    let epoch = arbiter.claim_ownership().expect("claim_ownership");
    assert_eq!(arbiter.arbiter_epoch(), epoch);
    assert_eq!(
        arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P2Interactive),
        0
    );
    assert_eq!(
        arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P3Periodic),
        0
    );
    assert_eq!(
        arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P4Telemetry),
        0
    );
    let health_map = arbiter.all_domain_health();
    assert_eq!(health_map.len(), 6);
    assert_eq!(health_map.get("ec"), Some(&HardwareHealth::Healthy));

    // Reentrant call from inside EC worker to SysfsCpu worker -> ReentrantCall.
    let arb_reent = Arc::clone(&arbiter);
    let reent_res = arbiter
        .execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(200),
            move |_| {
                arb_reent.execute_sync(
                    HardwareDomain::SysfsCpu,
                    ArbiterPriority::P2Interactive,
                    None,
                    Duration::from_millis(50),
                    |_| (),
                )
            },
        )
        .expect("outer task succeeds");
    assert_eq!(
        reent_res,
        Err(ArbiterError::ReentrantCall {
            from_domain: "ec",
            target_domain: "sysfs_cpu",
        })
    );

    // FencingToken::is_cancelled() when domain is poisoned while task is running.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let e2 = Arc::clone(&entered);
    let r2 = Arc::clone(&release);
    let arb_t1 = Arc::clone(&arbiter);
    let t1 = std::thread::spawn(move || {
        arb_t1.execute_sync(
            HardwareDomain::Nvml,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |tok| {
                e2.wait();
                r2.wait();
                tok.is_cancelled()
            },
        )
    });
    entered.wait();
    arbiter.mark_domain_poisoned(HardwareDomain::Nvml);
    release.wait();
    assert_eq!(t1.join().expect("join t1"), Ok(true));

    // Non-P0 submitted while p0_latch is active -> Fenced.
    let _p0_epoch = arbiter.engage_p0_fence(OwnershipState::Claimed(epoch));
    let latched_res = arbiter.execute_sync(
        HardwareDomain::SysfsCpu,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(50),
        |_| (),
    );
    assert!(matches!(latched_res, Err(ArbiterError::Fenced { .. })));

    // claim_ownership when EC is poisoned -> DomainPoisoned.
    arbiter.mark_domain_poisoned(HardwareDomain::Ec);
    assert_eq!(
        arbiter.claim_ownership(),
        Err(ArbiterError::DomainPoisoned { domain: "ec" })
    );

    // FencingToken::is_cancelled() when shutting_down is set while task is running.
    let arbiter2 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter2.claim_ownership().expect("claim arbiter2");
    let ent2 = Arc::new(Barrier::new(2));
    let ent2_c = Arc::clone(&ent2);
    let arb2_t = Arc::clone(&arbiter2);
    let t2 = std::thread::spawn(move || {
        arb2_t.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |tok| {
                ent2_c.wait();
                for _ in 0..2_000 {
                    if tok.is_cancelled() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                tok.is_cancelled()
            },
        )
    });
    ent2.wait();
    let arb2_shut = Arc::clone(&arbiter2);
    let shut_thread = std::thread::spawn(move || {
        arb2_shut.shutdown_workers();
    });
    assert_eq!(t2.join().expect("join t2"), Ok(true));
    shut_thread.join().expect("join shutdown");

    // claim_ownership after shutdown_workers -> WorkerStopped.
    assert_eq!(
        arbiter2.claim_ownership(),
        Err(ArbiterError::WorkerStopped { domain: "ec" })
    );

    arbiter.shutdown_workers();
}

#[test]
fn arbiter_queue_aborted_pruning_p3_eviction_starvation_and_handoff_replacement() {
    // 1. Aborted P0 pruning in worker loop + aborted P2 skipped by pop_live + P3 eviction.
    let limits = ArbiterLimits {
        p3_limit: 1,
        ..ArbiterLimits::default()
    };
    let arbiter = Arc::new(HardwareArbiter::new(limits));
    arbiter.claim_ownership().expect("claim");

    // Block SysfsCpu worker, let a P0Safety task time out (aborted), release worker ->
    // worker pops aborted P0, decrements p0_pending, and loops cleanly.
    {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let e_c = Arc::clone(&entered);
        let r_c = Arc::clone(&release);
        let a_c = Arc::clone(&arbiter);
        let blocker = std::thread::spawn(move || {
            a_c.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    e_c.wait();
                    r_c.wait();
                },
            )
        });
        entered.wait();

        let p0_timeout = arbiter.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_millis(15),
            |_| (),
        );
        assert!(matches!(p0_timeout, Err(ArbiterError::TimedOut { .. })));

        // Also let a P2 task time out (aborted) and queue a live P2 task behind it.
        let p2_timeout = arbiter.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(15),
            |_| (),
        );
        assert!(matches!(p2_timeout, Err(ArbiterError::TimedOut { .. })));

        let a_live = Arc::clone(&arbiter);
        let live_p2 = std::thread::spawn(move || {
            a_live.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                |_| 77u32,
            )
        });
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P2Interactive) == 0 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for P2 enqueue"
            );
            std::thread::yield_now();
        }
        release.wait();
        assert_eq!(blocker.join().unwrap(), Ok(()));
        assert_eq!(live_p2.join().unwrap(), Ok(77));
    }

    // 2. P3 queue full eviction (p3_limit = 1) -> older P3 gets CancelledBeforeStart.
    {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let e_c = Arc::clone(&entered);
        let r_c = Arc::clone(&release);
        let a_c = Arc::clone(&arbiter);
        let blocker = std::thread::spawn(move || {
            a_c.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    e_c.wait();
                    r_c.wait();
                },
            )
        });
        entered.wait();

        let a_p3_1 = Arc::clone(&arbiter);
        let p3_first = std::thread::spawn(move || {
            a_p3_1.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P3Periodic,
                None,
                Duration::from_secs(2),
                |_| 1u32,
            )
        });
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P3Periodic) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for P3 enqueue"
            );
            std::thread::yield_now();
        }

        let a_p3_2 = Arc::clone(&arbiter);
        let p3_second = std::thread::spawn(move || {
            a_p3_2.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P3Periodic,
                None,
                Duration::from_secs(2),
                |_| 2u32,
            )
        });
        assert_eq!(
            p3_first.join().unwrap(),
            Err(ArbiterError::CancelledBeforeStart)
        );
        release.wait();
        assert_eq!(blocker.join().unwrap(), Ok(()));
        assert_eq!(p3_second.join().unwrap(), Ok(2));
    }

    // 3. P3 starvation prevention (consecutive_high_pri >= 8 pops P3 before 9th P2).
    {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let e_c = Arc::clone(&entered);
        let r_c = Arc::clone(&release);
        let a_c = Arc::clone(&arbiter);
        let blocker = std::thread::spawn(move || {
            a_c.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    e_c.wait();
                    r_c.wait();
                },
            )
        });
        entered.wait();

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut handles = Vec::new();
        for _ in 0..9 {
            let a_i = Arc::clone(&arbiter);
            let o_i = Arc::clone(&order);
            handles.push(std::thread::spawn(move || {
                a_i.execute_sync(
                    HardwareDomain::SysfsCpu,
                    ArbiterPriority::P2Interactive,
                    None,
                    Duration::from_secs(2),
                    move |_| {
                        o_i.lock().unwrap().push("p2");
                    },
                )
            }));
        }
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P2Interactive) < 9 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for 9 P2 enqueues"
            );
            std::thread::yield_now();
        }
        let a_p3 = Arc::clone(&arbiter);
        let o_p3 = Arc::clone(&order);
        let p3_h = std::thread::spawn(move || {
            a_p3.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P3Periodic,
                None,
                Duration::from_secs(2),
                move |_| {
                    o_p3.lock().unwrap().push("p3");
                },
            )
        });
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::SysfsCpu, ArbiterPriority::P3Periodic) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for P3 enqueue"
            );
            std::thread::yield_now();
        }
        release.wait();
        assert_eq!(blocker.join().unwrap(), Ok(()));
        for h in handles {
            assert_eq!(h.join().unwrap(), Ok(()));
        }
        assert_eq!(p3_h.join().unwrap(), Ok(()));
        let recorded = order.lock().unwrap();
        assert_eq!(recorded.len(), 10);
        let p3_pos = recorded.iter().position(|&x| x == "p3").expect("p3 ran");
        assert!(p3_pos <= 8, "p3 must preempt before 9th p2, got {p3_pos}");
    }

    // 4. Aborted lifecycle_handoff pruning + lifecycle_handoff replacement (same-epoch & newer-epoch)
    //    + mark_domain_poisoned draining queued P0 and lifecycle_handoff.
    {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let e_c = Arc::clone(&entered);
        let r_c = Arc::clone(&release);
        let a_c = Arc::clone(&arbiter);
        let blocker = std::thread::spawn(move || {
            a_c.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    e_c.wait();
                    r_c.wait();
                },
            )
        });
        entered.wait();

        // Aborted lifecycle_handoff on SysfsCpu (EC P0 timeout poisons EC by design).
        let entered_ho = Arc::new(Barrier::new(2));
        let release_ho = Arc::new(Barrier::new(2));
        let e_ho = Arc::clone(&entered_ho);
        let r_ho = Arc::clone(&release_ho);
        let a_ho = Arc::clone(&arbiter);
        let blocker_ho = std::thread::spawn(move || {
            a_ho.execute_sync(
                HardwareDomain::SysfsCpu,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    e_ho.wait();
                    r_ho.wait();
                },
            )
        });
        entered_ho.wait();
        let ho_to = arbiter.execute_lifecycle_handoff(
            HardwareDomain::SysfsCpu,
            Duration::from_millis(15),
            |_| (),
        );
        assert!(matches!(ho_to, Err(ArbiterError::TimedOut { .. })));
        release_ho.wait();
        assert_eq!(blocker_ho.join().unwrap(), Ok(()));
        release.wait();
        assert_eq!(blocker.join().unwrap(), Ok(()));

        // Now block EC again to test same-epoch & newer-epoch handoff replacement + poison drain.
        let entered2 = Arc::new(Barrier::new(2));
        let release2 = Arc::new(Barrier::new(2));
        let e2_c = Arc::clone(&entered2);
        let r2_c = Arc::clone(&release2);
        let a2_c = Arc::clone(&arbiter);
        let blocker2 = std::thread::spawn(move || {
            a2_c.execute_sync(
                HardwareDomain::Ec,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_| {
                    e2_c.wait();
                    r2_c.wait();
                },
            )
        });
        entered2.wait();

        let a_h1 = Arc::clone(&arbiter);
        let h1 = std::thread::spawn(move || {
            a_h1.execute_lifecycle_handoff(HardwareDomain::Ec, Duration::from_secs(2), |_| 1u32)
        });
        let wait_start = std::time::Instant::now();
        while arbiter.queued_len(HardwareDomain::Ec, ArbiterPriority::P0Safety) < 1 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(5),
                "timed out waiting for P0 enqueue"
            );
            std::thread::yield_now();
        }

        // Same-epoch replacement -> h1 evicted with CancelledBeforeStart.
        let a_h2 = Arc::clone(&arbiter);
        let h2 = std::thread::spawn(move || {
            a_h2.execute_lifecycle_handoff(HardwareDomain::Ec, Duration::from_secs(2), |_| 2u32)
        });
        assert_eq!(h1.join().unwrap(), Err(ArbiterError::CancelledBeforeStart));

        // Bump epoch, then replace h2 -> h2 evicted with StaleEpoch.
        let _ = arbiter.engage_p0_fence(OwnershipState::Revoking(0));
        let a_h3 = Arc::clone(&arbiter);
        let h3 = std::thread::spawn(move || {
            a_h3.execute_lifecycle_handoff(HardwareDomain::Ec, Duration::from_secs(2), |_| 3u32)
        });
        assert!(matches!(
            h2.join().unwrap(),
            Err(ArbiterError::StaleEpoch { .. })
        ));

        // Poison EC while h3 is queued -> drains lifecycle_handoff and cancels with DomainPoisoned.
        arbiter.mark_domain_poisoned(HardwareDomain::Ec);
        assert_eq!(
            h3.join().unwrap(),
            Err(ArbiterError::DomainPoisoned { domain: "ec" })
        );
        release2.wait();
        let _ = blocker2.join();
    }

    arbiter.shutdown_workers();
}

// ============================================================================
// 7. executor.rs & idempotency.rs coverage
// ============================================================================

struct GatedActionPort {
    gate: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
    brightness_err: Mutex<Option<ActionError>>,
    on_brightness: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    apply_temp_err: Mutex<Option<ActionError>>,
    clear_temp_err: Mutex<Option<ActionError>>,
    domain_err: Mutex<Option<ActionError>>,
    on_apply_temp: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    brightness_calls: AtomicUsize,
}

impl Default for GatedActionPort {
    fn default() -> Self {
        Self {
            gate: Mutex::new(None),
            brightness_err: Mutex::new(None),
            on_brightness: Mutex::new(None),
            apply_temp_err: Mutex::new(None),
            clear_temp_err: Mutex::new(None),
            domain_err: Mutex::new(None),
            on_apply_temp: Mutex::new(None),
            brightness_calls: AtomicUsize::new(0),
        }
    }
}

impl ActionHardwarePort for GatedActionPort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        self.brightness_calls.fetch_add(1, Ordering::AcqRel);
        if let Some(cb) = self.on_brightness.lock().unwrap().as_ref() {
            cb();
        }
        let gate = self.gate.lock().unwrap().clone();
        if let Some((entered, release)) = gate {
            entered.wait();
            release.wait();
        }
        if let Some(err) = self.brightness_err.lock().unwrap().take() {
            return Err(err);
        }
        Ok(())
    }

    fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        Ok(())
    }

    fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        if let Some(cb) = self.on_apply_temp.lock().unwrap().as_ref() {
            cb();
        }
        if let Some(err) = self.apply_temp_err.lock().unwrap().clone() {
            return Err(err);
        }
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        if let Some(err) = self.clear_temp_err.lock().unwrap().clone() {
            return Err(err);
        }
        Ok(())
    }

    fn execute_domain_command(
        &self,
        _cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        if let Some(err) = self.domain_err.lock().unwrap().clone() {
            return Err(err);
        }
        Ok(json!({ "ok": true }))
    }
}

#[test]
fn executor_idempotency_in_flight_conflicts_deadlines_waiters_and_sidecar_exhaustion() {
    let store = make_running_state_store();
    let clock = Arc::new(MockDeterministicClock::new(
        [0x33; 16],
        1_000_000_000,
        1_000_000_000,
        1_700_000_000_000_000_000,
    ));
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let port = Arc::new(GatedActionPort::default());
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::new(LeaseQuotas::default())),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    // 1. In-flight idempotency key: conflict, already-expired deadline, timed-out waiter, and woken waiter.
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    *port.gate.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&release)));

    let exec_a = Arc::clone(&exec);
    let th_a = std::thread::spawn(move || {
        exec_a.execute(make_env(
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            core_auth("core"),
            None,
            Some("k-inflight"),
            None,
        ))
    });
    entered.wait();

    // Conflict while InFlight (different payload).
    let conflict = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 60 }),
        core_auth("core"),
        None,
        Some("k-inflight"),
        None,
    ));
    assert!(matches!(
        conflict.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
    ));

    // Already-expired deadline while InFlight (now_ns >= wait_deadline_ns).
    let now_ns = clock.awake_now().as_nanos();
    let expired_before_wait = exec.execute_before(
        make_env(
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            core_auth("core"),
            None,
            Some("k-inflight"),
            None,
        ),
        Some(now_ns),
    );
    assert!(matches!(
        expired_before_wait.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::DeadlineExceeded
    ));

    // Short future deadline times out on condvar wait while still InFlight.
    let timed_out_wait = exec.execute_before(
        make_env(
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            core_auth("core"),
            None,
            Some("k-inflight"),
            None,
        ),
        Some(now_ns + 15_000_000),
    );
    assert!(matches!(
        timed_out_wait.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::DeadlineExceeded
    ));

    // Generous deadline waiter that gets woken by Thread A's commit_completed -> notify_all().
    let exec_waiter = Arc::clone(&exec);
    let th_waiter = std::thread::spawn(move || {
        exec_waiter.execute_before(
            make_env(
                ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
                core_auth("core"),
                None,
                Some("k-inflight"),
                None,
            ),
            Some(now_ns + 5_000_000_000),
        )
    });
    let wait_w = std::time::Instant::now();
    while exec.idempotency_waiter_count() < 1 {
        assert!(
            wait_w.elapsed() < Duration::from_secs(5),
            "timed out waiting for th_waiter to block on idempotency_cv"
        );
        std::thread::yield_now();
    }
    release.wait();

    let res_a = th_a.join().unwrap();
    let res_w = th_waiter.join().unwrap();
    assert!(matches!(res_a.outcome, ActionOutcome::Applied { .. }));
    assert!(matches!(res_w.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.brightness_calls.load(Ordering::Acquire), 1);

    // Replay of completed key with already-expired deadline -> DeadlineExceeded.
    let replay_expired = exec.execute_before(
        make_env(
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            core_auth("core"),
            None,
            Some("k-inflight"),
            None,
        ),
        Some(now_ns - 1),
    );
    assert!(matches!(
        replay_expired.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::DeadlineExceeded
    ));

    // Request without idempotency key with already-expired deadline -> DeadlineExceeded.
    let no_key_expired = exec.execute_before(
        make_env(
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 55 }),
            core_auth("core"),
            None,
            None,
            None,
        ),
        Some(now_ns - 1),
    );
    assert!(matches!(
        no_key_expired.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::DeadlineExceeded
    ));

    // 2. IdemGuard::drop aborting in-flight on Rejected outcome and waking waiting thread.
    let entered2 = Arc::new(Barrier::new(2));
    let release2 = Arc::new(Barrier::new(2));
    *port.gate.lock().unwrap() = Some((Arc::clone(&entered2), Arc::clone(&release2)));
    *port.brightness_err.lock().unwrap() = Some(ActionError::non_retryable(
        ActionErrorCode::ValidationError,
        "simulated reject",
    ));

    let exec_f = Arc::clone(&exec);
    let th_f = std::thread::spawn(move || {
        exec_f.execute(make_env(
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 70 }),
            core_auth("core"),
            None,
            Some("k-abort"),
            None,
        ))
    });
    entered2.wait();

    let exec_g = Arc::clone(&exec);
    let th_g = std::thread::spawn(move || {
        exec_g.execute_before(
            make_env(
                ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 70 }),
                core_auth("core"),
                None,
                Some("k-abort"),
                None,
            ),
            Some(now_ns + 5_000_000_000),
        )
    });
    let wait_g = std::time::Instant::now();
    while exec.idempotency_waiter_count() < 1 {
        assert!(
            wait_g.elapsed() < Duration::from_secs(5),
            "timed out waiting for th_g to block on idempotency_cv"
        );
        std::thread::yield_now();
    }
    // Clear gate so Thread G does not block once woken by IdemGuard::drop.
    *port.gate.lock().unwrap() = None;
    release2.wait();
    let res_f = th_f.join().unwrap();
    assert!(matches!(res_f.outcome, ActionOutcome::Rejected(_)));
    let res_g = th_g.join().unwrap();
    assert!(matches!(res_g.outcome, ActionOutcome::Applied { .. }));

    // 3. Sidecar temporary filename exhaustion in idempotency.rs sets durability_unknown = true.
    let dir = TempDir::new().expect("tempdir");
    let sidecar_path = dir.path().join("idem.json");
    let pid = std::process::id();
    let dir_path_cb = dir.path().to_path_buf();
    let store2 = make_running_state_store();
    let port2 = Arc::new(GatedActionPort::default());
    let store2_cb = Arc::clone(&store2);
    *port2.on_brightness.lock().unwrap() = Some(Box::new(move || {
        // Exhaust temp names after UCC-09 pre-dispatch reserve_in_flight (counter=1) so commit_completed fails.
        for i in 2..=18u64 {
            let tmp = dir_path_cb.join(format!(".idem.json.tmp.{pid}.{i}"));
            fs::write(tmp, b"block").expect("create sidecar temp collision");
        }
        store2_cb.commit_transition(|st| {
            st.mark_unknown_outcome();
        });
    }));
    *port2.brightness_err.lock().unwrap() = Some(ActionError::retryable(
        ActionErrorCode::DeadlineExceeded,
        "timeout -> OutcomeUnknown",
    ));
    let exec2 = ActionExecutor::with_hardware_port(
        Arc::clone(&store2),
        Arc::new(LeaseManager::new(LeaseQuotas::default())),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port2) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar_path)
    .expect("attach sidecar");

    let out = exec2.execute(make_env(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 80 }),
        core_auth("core"),
        None,
        Some("k-sidecar-exhaust"),
        None,
    ));
    assert!(matches!(out.outcome, ActionOutcome::OutcomeUnknown { .. }));
    assert!(
        store2.load().applied.durability_unknown,
        "sidecar persistence failure must fail closed with durability_unknown = true"
    );

    arbiter.shutdown_workers();
}

// ============================================================================
// 8. executor_leases.rs & executor_dispatch.rs coverage
// ============================================================================

#[test]
fn executor_leases_and_dispatch_gates_redaction_read_only_and_reconcile_errors() {
    let store = make_running_state_store();
    let clock = Arc::new(MockDeterministicClock::new(
        [0x44; 16],
        10_000_000_000,
        10_000_000_000,
        1_700_000_000_000_000_000,
    ));
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let lease_mgr = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let port = Arc::new(GatedActionPort::default());
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lease_mgr),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    // 1. ReadOnlyPreview blocks mutations; ManagePluginReserved returns UnsupportedInVersion.
    exec.set_read_only_preview(true);
    let ro_res = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 40 }),
        core_auth("core"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        ro_res.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ReadOnlyPreview
    ));
    exec.set_read_only_preview(false);

    let plugin_res = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::ManagePluginReserved {
            plugin_id: "demo".to_string(),
        }),
        plugin_admin_auth("admin"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        plugin_res.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::UnsupportedInVersion
    ));

    // 2. SetTempProfile & AcquireLease(TempProfile) validation error (SessionBound without session).
    let bad_temp = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "perf".to_string(),
        }),
        core_auth("core"),
        None,
        None,
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(10_000),
        }),
    ));
    assert!(matches!(bad_temp.outcome, ActionOutcome::Rejected(_)));

    let bad_acq = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(10_000),
            payload: json!({ "profile_id": "perf" }),
        }),
        core_auth("core"),
        None,
        None,
        None,
    ));
    assert!(matches!(bad_acq.outcome, ActionOutcome::Rejected(_)));

    // 3. AcquireLease(TempProfile) preserves active_profile_id into base_profile_id when empty.
    store.commit_transition(|st| {
        st.desired.active_profile_id = "balanced".to_string();
        st.desired.base_profile_id.clear();
    });
    let acq_user = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({ "profile_id": "gaming" }),
        }),
        user_auth(1000, "uid:1000"),
        Some(make_session("conn-1000", "uid:1000", 1)),
        None,
        None,
    ));
    let user_lease_id = match acq_user.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().expect("lease_id"),
        other => panic!("expected Applied, got {other:?}"),
    };
    assert_eq!(store.load().desired.base_profile_id, "balanced");
    assert_eq!(store.load().desired.active_profile_id, "gaming");

    // 4. Non-admin redaction in get_active_leases_dto_for (executor.rs line 247).
    let other_user = user_auth(1001, "uid:1001");
    let redacted = exec.get_active_leases_dto_for(&other_user.principal, other_user.trust_zone);
    assert_eq!(redacted.leases.len(), 1);
    assert_ne!(redacted.leases[0].principal, "uid:1000");

    // 5. Higher-priority Safety TempProfile lease overrides User lease, and releasing the
    //    lower-priority User lease takes the `changed.is_none()` branch.
    let acq_safety = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "profile_id": "safety_cool" }),
        }),
        core_auth("safety"),
        None,
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
        }),
    ));
    let safety_lease_id = match acq_safety.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().expect("safety lease_id"),
        other => panic!("expected Applied, got {other:?}"),
    };

    // Release the lower-priority user lease while Safety lease remains effective -> changed is None.
    let rel_lower = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::ReleaseLease {
            lease_id: user_lease_id,
        }),
        user_auth(1000, "uid:1000"),
        None,
        None,
        None,
    ));
    assert!(matches!(rel_lower.outcome, ActionOutcome::Applied { .. }));

    // 6. durability_unknown gates across SetTempProfile, ClearTempProfile, AcquireLease,
    //    ReleaseLease (Safety unauthorized vs authorized), and SetActiveProfile.
    store.commit_transition(|st| {
        st.applied.durability_unknown = true;
    });
    for payload in [
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "turbo".to_string(),
        }),
        ActionPayload::Core(CoreCommand::ClearTempProfile),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10_000),
            payload: json!({ "profile_id": "turbo" }),
        }),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
    ] {
        let r = exec.execute(make_env(payload, core_auth("core"), None, None, None));
        assert!(matches!(
            r.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));
    }
    // Non-Zone1Core user trying to release Safety TempProfile lease while durability_unknown -> AuthDenied.
    let rel_safety_unauth = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::ReleaseLease {
            lease_id: safety_lease_id,
        }),
        user_auth(1000, "uid:1000"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        rel_safety_unauth.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::AuthDenied
    ));
    // Core releasing Safety TempProfile lease while durability_unknown -> HardwareUnavailable.
    let rel_safety_blocked = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::ReleaseLease {
            lease_id: safety_lease_id,
        }),
        core_auth("safety"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        rel_safety_blocked.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    store.commit_transition(|st| {
        st.applied.durability_unknown = false;
    });
    // Release the safety lease now.
    let rel_safety_ok = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::ReleaseLease {
            lease_id: safety_lease_id,
        }),
        core_auth("safety"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        rel_safety_ok.outcome,
        ActionOutcome::Applied { .. }
    ));

    // 7. SetActiveProfile when active_profile_id is empty while a TempProfile lease is overriding.
    let acq_override = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "override_p".to_string(),
        }),
        core_auth("core"),
        None,
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(matches!(
        acq_override.outcome,
        ActionOutcome::Applied { .. }
    ));
    store.commit_transition(|st| {
        st.desired.active_profile_id.clear();
    });
    let set_active_overridden = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
        core_auth("core"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        set_active_overridden.outcome,
        ActionOutcome::Applied { .. }
    ));
    assert_eq!(store.load().desired.active_profile_id, "override_p");
    assert_eq!(store.load().desired.base_profile_id, "quiet");

    // 8. Blocked execution (lifecycle == Suspended) across all lease & profile commands.
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Suspended;
    });
    for payload in [
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "x".to_string(),
        }),
        ActionPayload::Core(CoreCommand::ClearTempProfile),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10_000),
            payload: json!({ "profile_id": "x" }),
        }),
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: 1 }),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "x".to_string(),
        }),
    ] {
        let r = exec.execute(make_env(payload, core_auth("core"), None, None, None));
        assert!(matches!(
            r.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ));
    }
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
    });

    // 9. Post-I/O lease expiry during apply_temp_profile + reconcile clear_temp_profile error ->
    //    marks PartialDegraded (executor_leases lines 149-153).
    let clock_cb = Arc::clone(&clock);
    *port.on_apply_temp.lock().unwrap() = Some(Box::new(move || {
        // Advance clock past the 5_000 ms TTL so post_eff != effective.
        clock_cb.advance_awake(Duration::from_secs(10));
        clock_cb.advance_boot(Duration::from_secs(10));
    }));
    *port.clear_temp_err.lock().unwrap() = Some(ActionError::non_retryable(
        ActionErrorCode::HardwareUnavailable,
        "clear failed on reconcile",
    ));
    let race_acq = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "ephemeral".to_string(),
        }),
        core_auth("core"),
        None,
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(5_000),
        }),
    ));
    assert!(matches!(
        race_acq.outcome,
        ActionOutcome::PartiallyApplied { .. }
    ));
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );
    *port.on_apply_temp.lock().unwrap() = None;
    *port.clear_temp_err.lock().unwrap() = None;
    let _ = exec.reconcile_expired_leases();

    // 10. on_session_disconnected & on_power_state_changed reconcile failures mark PartialDegraded.
    let sess = make_session("conn-fan", "uid:2000", 1);
    let acq_sess_fan = exec.execute(make_env(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: None,
            payload: json!({ "fan_profile": "turbo" }),
        }),
        user_auth(2000, "uid:2000"),
        Some(sess.clone()),
        None,
        None,
    ));
    assert!(matches!(
        acq_sess_fan.outcome,
        ActionOutcome::Applied { .. }
    ));

    *port.domain_err.lock().unwrap() = Some(ActionError::non_retryable(
        ActionErrorCode::HardwareUnavailable,
        "fan revert failed",
    ));
    store.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
    });
    assert!(exec.on_session_disconnected(&sess).is_err());
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );

    // Acquire a power-change-revocable TempProfile lease directly in LeaseManager.
    let now_ns = clock.awake_now().as_nanos();
    let now_boot = clock.boot_now();
    lease_mgr
        .acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: CallerPrincipal::internal("power"),
                session: None,
                ttl_ms: Some(60_000),
                payload: json!({ "profile_id": "ac_boost" }),
                is_active_console: true,
                revoke_on_power_state_change: true,
            },
            now_ns,
            now_boot,
            true,
        )
        .expect("acquire power-bound temp profile lease");

    *port.apply_temp_err.lock().unwrap() = Some(ActionError::non_retryable(
        ActionErrorCode::HardwareUnavailable,
        "power fallback apply failed",
    ));
    *port.clear_temp_err.lock().unwrap() = Some(ActionError::non_retryable(
        ActionErrorCode::HardwareUnavailable,
        "power clear failed",
    ));
    store.commit_transition(|st| {
        st.desired.active_profile_id = "ac_boost".to_string();
        *st.transition_status = TransitionStatus::Converged;
    });
    assert!(exec.on_power_state_changed().is_err());
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );

    // 11. Unbound executor releasing a TempFanCurves lease returns CapabilityUnavailable.
    let unbound_store = make_running_state_store();
    let unbound_lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let _ = (now_ns, now_boot);
    let unbound_exec = ActionExecutor::new(
        unbound_store,
        unbound_lm,
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
    );
    let acq_unbound = unbound_exec.execute(make_env(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
            payload: json!({ "fan_profile": "quiet" }),
        }),
        core_auth("core"),
        None,
        None,
        None,
    ));
    assert!(matches!(
        acq_unbound.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::CapabilityUnavailable
    ));

    arbiter.shutdown_workers();
}
