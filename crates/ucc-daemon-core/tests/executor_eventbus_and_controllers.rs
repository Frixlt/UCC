// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for the 6 domain controllers, `CapabilityRegistry`, 4-class `EventBus`,
//! and `ActionExecutor` (7-step ingress, FIFO idempotency eviction, ReadOnlyPreview, CAS, 4 M16 DTOs).

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use ucc_contracts::{
    ActionEnvelope, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CapabilityAvailability, CapabilityConstraints,
    CapabilityDescriptor, CapabilityDomain, CapabilityId, CoreCommand, InputEdge, LeaseScope,
    LeaseSpec, LifecycleState, PrivilegeLevel, SessionIdentity, SystemEvent, TrustZone,
    CONTRACT_VERSION,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, CoolingController,
    CpuDomainController, DisplayDeviceController, EdgeEmitError, EventBus, HardwareArbiter,
    LeaseManager, LightingController, PowerThermalController, SafetyLatchSnapshot, StateStore,
    TelemetrySampleInput, TelemetryStore, ThermalSafetyState, MAX_IDEMPOTENCY_PER_PRINCIPAL,
    SENSOR_WATCHDOG_TIMEOUT_NS,
};

#[test]
fn six_controllers_watchdog_recovery_safety_plane_and_strict_bounds() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let store = Arc::new(StateStore::default());

    // 1. TelemetryStore: grace window -> 3s watchdog escalation -> auto-recovery < 80 C.
    let telemetry = TelemetryStore::new(Arc::clone(&store));
    telemetry.arm_watchdog(1_000_000_000);
    assert_eq!(
        telemetry.evaluate_sensor_watchdog(2_000_000_000),
        ThermalSafetyState::Normal
    );

    let escalated = Arc::new(AtomicBool::new(false));
    let esc_c = Arc::clone(&escalated);
    assert_eq!(
        telemetry.evaluate_sensor_watchdog_with(
            1_000_000_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 1,
            move || esc_c.store(true, Ordering::SeqCst)
        ),
        ThermalSafetyState::SensorInvalid
    );
    assert!(escalated.load(Ordering::SeqCst));

    // CoolingController MUST block manual pump voltage while SensorInvalid is active!
    let cooling = CoolingController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let pump_calls = Arc::new(AtomicUsize::new(0));
    let pump_calls_c = Arc::clone(&pump_calls);
    let pump_err = cooling
        .set_water_cooler_pump_voltage(2, 4_500_000_000, move |_| {
            pump_calls_c.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap_err();
    assert!(
        pump_err.contains("blocked by Safety Plane") && pump_err.contains("sensor_invalid"),
        "expected Safety Plane sensor_invalid rejection, got: {pump_err}"
    );
    assert_eq!(pump_calls.load(Ordering::SeqCst), 0);

    // Fresh valid sample < 80 C recovers SensorInvalid -> Normal.
    telemetry.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 5_000_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(55.0),
        gpu_temp_c: Some(48.0),
        cpu_power_draw_w: Some(25.0),
        gpu_power_draw_w: Some(15.0),
        fan_rpms: vec![2200, 2100],
        pl1_w: Some(45),
    });
    assert_eq!(
        telemetry.evaluate_sensor_watchdog(5_100_000_000),
        ThermalSafetyState::Normal
    );

    // CoolingController now allows valid code 2, still forbids V12 (code 1).
    assert!(cooling
        .set_water_cooler_pump_voltage(1, 5_150_000_000, |_| Ok(()))
        .is_err());
    assert!(cooling
        .set_water_cooler_pump_voltage(2, 5_150_000_000, |_| Ok(()))
        .is_ok());

    // 2. LightingController: 64-profile quota + EC/HID split.
    let lighting = LightingController::new(Arc::clone(&arbiter), Arc::clone(&store));
    for i in 0..LightingController::MAX_CUSTOM_PROFILES {
        lighting
            .save_custom_profile(format!("p{i}"), "{}".to_string())
            .expect("within quota");
    }
    assert!(lighting
        .save_custom_profile("p64".to_string(), "{}".to_string())
        .is_err());
    // Updating existing key at 64 succeeds.
    assert!(lighting
        .save_custom_profile("p0".to_string(), "{\"v\":2}".to_string())
        .is_ok());

    let (ec_ran, hid_ran) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (ec_c, hid_c) = (Arc::clone(&ec_ran), Arc::clone(&hid_ran));
    lighting
        .apply_lightbar(
            5_200_000_000,
            move || {
                ec_c.store(true, Ordering::SeqCst);
                Ok(())
            },
            move || {
                hid_c.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("lightbar split");
    assert!(ec_ran.load(Ordering::SeqCst) && hid_ran.load(Ordering::SeqCst));

    // 3. CpuDomainController propagates I/O errors instead of swallowing them!
    let cpu = CpuDomainController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let before_gen = store.snapshot().applied.committed_gen;
    assert!(cpu
        .apply_cpu_policy(5_300_000_000, || Err("EACCES".to_string()))
        .is_err());
    assert_eq!(store.snapshot().applied.committed_gen, before_gen);
    assert!(cpu.apply_cpu_policy(5_310_000_000, || Ok(())).is_ok());
    assert_eq!(store.snapshot().applied.committed_gen, before_gen + 1);

    // 4. DisplayDeviceController rejects percent > 100.
    let display = DisplayDeviceController::new(Arc::clone(&arbiter), Arc::clone(&store));
    assert!(display
        .set_brightness(101, 5_400_000_000, |_| Ok(()))
        .is_err());
    assert!(display
        .set_brightness(80, 5_410_000_000, |_| Ok(()))
        .is_ok());
    assert_eq!(
        store.snapshot().observed.ec_live.display_brightness.value(),
        Some(&80)
    );

    // 5. PowerThermalController enforces start in 20..=95, end in 20..=100, start < end.
    let power = PowerThermalController::new(Arc::clone(&arbiter), Arc::clone(&store));
    let charge_calls = Arc::new(AtomicUsize::new(0));
    for (s, e) in [(10u8, 80u8), (96, 100), (80, 80), (85, 80)] {
        let cc = Arc::clone(&charge_calls);
        assert!(power
            .set_charge_thresholds(s, e, 5_500_000_000, move |_, _| {
                cc.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .is_err());
    }
    assert_eq!(charge_calls.load(Ordering::SeqCst), 0);
    assert!(power
        .set_charge_thresholds(40, 80, 5_500_000_000, |_, _| Ok(()))
        .is_ok());
}

#[test]
fn action_executor_ingress_fifo_idempotency_read_only_cas_and_event_bus() {
    let store = Arc::new(StateStore::default());
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let caps = Arc::new(CapabilityRegistry::default());
    caps.upsert(CapabilityDescriptor {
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
    let events = Arc::new(EventBus::new());
    let mut state_rx = events.subscribe_state();
    let safety_rx = events.subscribe_safety();
    let stream_rx = events.subscribe_stream();
    let clock = Arc::new(MockDeterministicClock::new(
        [0x11; 16],
        10_000_000_000,
        10_000_000_000,
        1_700_000_000_000_000_000,
    ));

    struct TestOkHardwarePort;
    impl ActionHardwarePort for TestOkHardwarePort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ucc_contracts::ActionError> {
            Ok(())
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ucc_contracts::ActionError> {
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ucc_contracts::ActionError> {
            Ok(())
        }
    }
    let executor = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        Arc::clone(&arbiter),
        Arc::clone(&caps),
        Arc::clone(&events),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::new(TestOkHardwarePort),
    );

    let session = SessionIdentity::new(":1.99", 1, "uid:1000");
    let auth = AuthContext {
        principal: CallerPrincipal::unix_uid(1000, Some(":1.99".to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };

    // 1. Valid leased SetTempProfile + exact idempotency replay + conflict.
    let env = ActionEnvelope {
        correlation_id: 1,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "gaming".to_string(),
            })
            .action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("idem-1".to_string()),
            expected_revision: Some(0),
            deadline_ms: Some(1_000),
            payload: ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "gaming".to_string(),
            }),
            lease: Some(LeaseSpec {
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
            }),
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    };
    let resp1 = executor.execute(env.clone());
    assert!(matches!(resp1.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(executor.execute(env.clone()).outcome, resp1.outcome);

    // Same key + different payload -> IdempotencyConflict.
    let conflict = executor.execute(ActionEnvelope {
        correlation_id: 2,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 90 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("idem-1".to_string()),
            expected_revision: None,
            deadline_ms: Some(1_000),
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 90 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    });
    assert!(matches!(
        conflict.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
    ));

    // 2. Stale expected_revision CAS returns StaleRevision.
    let stale = executor.execute(ActionEnvelope {
        correlation_id: 3,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: Some(0),
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    });
    assert!(matches!(
        stale.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
    ));

    // 3. Per-principal FIFO eviction: 65th unique key MUST still be cached (never freezes!).
    for i in 0..=MAX_IDEMPOTENCY_PER_PRINCIPAL {
        let key = format!("fifo-{i}");
        let r = executor.execute(ActionEnvelope {
            correlation_id: 100 + i as u64,
            request: ActionRequest {
                id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 })
                    .action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: Some(key),
                expected_revision: None,
                deadline_ms: None,
                payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
                lease: None,
            },
            origin: ActionOrigin::Dbus {
                sender: ":1.99".to_string(),
                uid: 1000,
            },
            auth: auth.clone(),
            session: Some(session.clone()),
        });
        assert!(matches!(r.outcome, ActionOutcome::Applied { .. }));
    }
    let last_key = format!("fifo-{MAX_IDEMPOTENCY_PER_PRINCIPAL}");
    let replay_65 = executor.execute(ActionEnvelope {
        correlation_id: 999,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 51 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some(last_key),
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 51 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    });
    assert!(matches!(
        replay_65.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
    ));
    // UCC-09: FIFO-evicted historical key ("idem-1") must be rejected with IdempotencyConflict
    // via the bounded evicted-key tombstone ring rather than silently re-dispatched as a new mutation.
    let evicted_old = executor.execute(ActionEnvelope {
        correlation_id: 998,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 52 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some("idem-1".to_string()),
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 52 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    });
    assert!(
        matches!(
            evicted_old.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::IdempotencyConflict
        ),
        "UCC-09: FIFO-evicted oldest key must return IdempotencyConflict, got {:?}",
        evicted_old.outcome
    );

    // 4. ReadOnlyPreview blocks EVEN a still-cached idempotency replay!
    executor.set_read_only_preview(true);
    let cached_env = ActionEnvelope {
        correlation_id: 1000,
        request: ActionRequest {
            id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }).action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: Some(format!("fifo-{MAX_IDEMPOTENCY_PER_PRINCIPAL}")),
            expected_revision: None,
            deadline_ms: None,
            payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.99".to_string(),
            uid: 1000,
        },
        auth: auth.clone(),
        session: Some(session.clone()),
    };
    let ro_cached = executor.execute(cached_env);
    assert!(matches!(
        ro_cached.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ReadOnlyPreview
    ));

    // 5. Consistent active_lease_count in GetDiagnosticsJSON vs GetActiveLeasesJSON after TTL expiry.
    assert_eq!(executor.get_diagnostics_dto().active_lease_count, 1);
    clock.advance_awake(std::time::Duration::from_secs(10));
    assert_eq!(executor.get_diagnostics_dto().active_lease_count, 0);
    assert_eq!(executor.get_active_leases_dto().leases.len(), 0);

    // 6. EventBus 4 classes: State, Stream, Safety, Edge (including Full error).
    assert!(matches!(
        state_rx.try_recv(),
        Ok(SystemEvent::ProfileApplied { ref profile_id, .. }) if profile_id == "gaming"
    ));
    assert!(*stream_rx.borrow() >= 1);
    events.publish_safety(SafetyLatchSnapshot {
        thermal_safety: ThermalSafetyState::Emergency,
        lifecycle: LifecycleState::Running,
        arbiter_epoch: 1,
    });
    assert_eq!(
        safety_rx.borrow().thermal_safety,
        ThermalSafetyState::Emergency
    );
    let _edge_rx = events.take_edge_receiver().expect("edge receiver");
    for seq in 0..64u64 {
        assert!(events
            .try_emit_edge(SystemEvent::HardwareKey {
                seq,
                device_incarnation: 1,
                edge: InputEdge::Tap,
                code: 0x00B0,
                source: "wmi".to_string(),
                received_at_awake_ns: seq,
            })
            .is_ok());
    }
    assert_eq!(
        events.try_emit_edge(SystemEvent::HardwareKey {
            seq: 64,
            device_incarnation: 1,
            edge: InputEdge::Tap,
            code: 0x00B0,
            source: "wmi".to_string(),
            received_at_awake_ns: 64,
        }),
        Err(EdgeEmitError::Full)
    );
}

/// W1-08 (R3-02): Optimistic CAS (`expected_revision: Some(r)`) and concurrent non-CAS (`None`)
/// mutations linearize cleanly via the `DispatchInFlight` barrier without holding `dispatch_lock`
/// across blocking hardware I/O and without lost updates.
#[test]
fn w1_08_cas_vs_concurrent_non_cas_linearizes_without_lost_update() {
    use std::sync::Mutex;
    use std::time::Duration;

    struct BarrierBrightnessPort {
        cas_entered: Arc<Barrier>,
        cas_release: Arc<Barrier>,
        cas_in_io: Arc<AtomicBool>,
        non_cas_interleaved: Arc<AtomicBool>,
        non_cas_entered: Arc<Barrier>,
        non_cas_release: Arc<Barrier>,
        calls: Arc<Mutex<Vec<u8>>>,
    }

    impl ActionHardwarePort for BarrierBrightnessPort {
        fn set_display_brightness(&self, percent: u8) -> Result<(), ucc_contracts::ActionError> {
            self.calls.lock().unwrap().push(percent);
            if percent == 40 {
                self.cas_in_io.store(true, Ordering::Release);
                self.cas_entered.wait();
                self.cas_release.wait();
                self.cas_in_io.store(false, Ordering::Release);
            } else if percent == 80 {
                if self.cas_in_io.load(Ordering::Acquire) {
                    self.non_cas_interleaved.store(true, Ordering::Release);
                }
            } else if percent == 60 {
                self.non_cas_entered.wait();
                self.non_cas_release.wait();
            }
            Ok(())
        }
    }

    let store = Arc::new(StateStore::default());
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [0x44; 16],
        10_000_000_000,
        10_000_000_000,
        1_700_000_000_000_000_000,
    ));

    let cas_entered = Arc::new(Barrier::new(2));
    let cas_release = Arc::new(Barrier::new(2));
    let cas_in_io = Arc::new(AtomicBool::new(false));
    let non_cas_interleaved = Arc::new(AtomicBool::new(false));
    let non_cas_entered = Arc::new(Barrier::new(2));
    let non_cas_release = Arc::new(Barrier::new(2));
    let calls = Arc::new(Mutex::new(Vec::new()));

    let port = Arc::new(BarrierBrightnessPort {
        cas_entered: Arc::clone(&cas_entered),
        cas_release: Arc::clone(&cas_release),
        cas_in_io: Arc::clone(&cas_in_io),
        non_cas_interleaved: Arc::clone(&non_cas_interleaved),
        non_cas_entered: Arc::clone(&non_cas_entered),
        non_cas_release: Arc::clone(&non_cas_release),
        calls: Arc::clone(&calls),
    });

    let executor = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        leases,
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
        port as Arc<dyn ActionHardwarePort>,
    ));

    let make_brightness_env = |corr: u64, percent: u8, expected_revision: Option<u64>| {
        let session = SessionIdentity::new(":1.99", 1, "uid:1000");
        let auth = AuthContext {
            principal: CallerPrincipal::unix_uid(1000, Some(":1.99".to_string())),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone3UserSession,
        };
        ActionEnvelope {
            correlation_id: corr,
            request: ActionRequest {
                id: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }).action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: None,
                expected_revision,
                deadline_ms: Some(5_000),
                payload: ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent }),
                lease: None,
            },
            origin: ActionOrigin::Dbus {
                sender: ":1.99".to_string(),
                uid: 1000,
            },
            auth,
            session: Some(session),
        }
    };

    // Part 1: Thread A (CAS at rev0) pauses in mock hardware I/O; Thread B (non-CAS) starts
    // concurrently and must wait until A completes so revisions linearize without lost updates.
    let rev0 = store.load().published_revision;
    let exec_a = Arc::clone(&executor);
    let env_a = make_brightness_env(1, 40, Some(rev0));
    let thr_a = std::thread::spawn(move || exec_a.execute(env_a));

    cas_entered.wait();

    // Competing CAS fails fast with StaleRevision while A is in flight.
    let competing_cas = executor.execute(make_brightness_env(2, 45, Some(rev0)));
    assert!(
        matches!(
            competing_cas.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
        ),
        "competing CAS must fail fast with StaleRevision, got {:?}",
        competing_cas.outcome
    );

    // Spawn Thread B (non-CAS) while A is paused in hardware I/O.
    let exec_b = Arc::clone(&executor);
    let env_b = make_brightness_env(3, 80, None);
    let thr_b = std::thread::spawn(move || exec_b.execute(env_b));

    let wait_b = std::time::Instant::now();
    while executor.dispatch_waiter_count() < 1 {
        assert!(
            wait_b.elapsed() < Duration::from_secs(5),
            "timed out waiting for non-CAS Thread B to block on dispatch_cv"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        *calls.lock().unwrap(),
        vec![40],
        "non-CAS Thread B must not interleave hardware I/O while CAS Thread A is in flight"
    );

    cas_release.wait();

    let resp_a = thr_a.join().expect("join thread A");
    let resp_b = thr_b.join().expect("join thread B");

    let gen_a = match resp_a.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Thread A Applied, got {other:?}"),
    };
    let gen_b = match resp_b.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Thread B Applied, got {other:?}"),
    };
    assert_eq!(gen_a, rev0 + 1);
    assert_eq!(gen_b, gen_a + 1);
    assert!(
        !non_cas_interleaved.load(Ordering::Acquire),
        "non-CAS must not overlap CAS hardware I/O"
    );
    assert_eq!(*calls.lock().unwrap(), vec![40, 80]);
    assert_eq!(
        store.load().desired.display_brightness_overlay,
        Some(80),
        "final state must reflect Thread B without lost update"
    );
    assert_eq!(store.load().published_revision, gen_b);

    // Part 2: Reverse direction — Thread D (non-CAS) paused in hardware I/O; Thread E (CAS at
    // gen_b) waits for D to finish, re-checks published_revision, and returns StaleRevision.
    let exec_d = Arc::clone(&executor);
    let env_d = make_brightness_env(4, 60, None);
    let thr_d = std::thread::spawn(move || exec_d.execute(env_d));

    non_cas_entered.wait();

    let exec_e = Arc::clone(&executor);
    let env_e = make_brightness_env(5, 90, Some(gen_b));
    let thr_e = std::thread::spawn(move || exec_e.execute(env_e));

    let wait_e = std::time::Instant::now();
    while executor.dispatch_waiter_count() < 1 {
        assert!(
            wait_e.elapsed() < Duration::from_secs(5),
            "timed out waiting for CAS Thread E to block on dispatch_cv"
        );
        std::thread::yield_now();
    }
    non_cas_release.wait();

    let resp_d = thr_d.join().expect("join thread D");
    let resp_e = thr_e.join().expect("join thread E");

    assert!(matches!(
        resp_d.outcome,
        ActionOutcome::Applied { generation, .. } if generation == gen_b + 1
    ));
    assert!(
        matches!(
            resp_e.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
        ),
        "CAS arriving during in-flight non-CAS must re-check revision and return StaleRevision, got {:?}",
        resp_e.outcome
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![40, 80, 60],
        "rejected CAS must not perform hardware I/O"
    );
}
