// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for the 6 domain controllers, `CapabilityRegistry`, 4-class `EventBus`,
//! and `ActionExecutor` (7-step ingress, FIFO idempotency eviction, ReadOnlyPreview, CAS, 4 M16 DTOs).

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
    assert!(cpu
        .apply_cpu_policy(5_300_000_000, || Err("EACCES".to_string()))
        .is_err());
    assert_eq!(store.snapshot().desired.revisions.cpu_overlay_rev, 0);
    assert!(cpu.apply_cpu_policy(5_310_000_000, || Ok(())).is_ok());
    assert_eq!(store.snapshot().desired.revisions.cpu_overlay_rev, 1);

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
    // Oldest key ("idem-1") must have been FIFO-evicted so a different payload succeeds.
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
        matches!(evicted_old.outcome, ActionOutcome::Applied { .. }),
        "FIFO-evicted oldest key must not conflict, got {:?}",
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
