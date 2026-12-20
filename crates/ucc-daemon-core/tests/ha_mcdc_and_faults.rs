// SPDX-License-Identifier: GPL-3.0-or-later
//! HA-02 Combined Faults, HA-05 Mutation Survivor Killers, and HA-06 MC/DC Safety-Critical
//! Decision Independence Tests.

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionId, ActionOrigin, ActionOutcome,
    ActionPayload, ActionRequest, AuthContext, CallerPrincipal, CapabilitySnapshot, CoreCommand,
    LeasePriority, LeaseRequest, LeaseResource, LeaseScope, LifecycleState, PrivilegeLevel,
    TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::MockDeterministicClock;
use ucc_core::{FanControlLogic, FanLogicType, FanPoint, FanProfile};
use ucc_daemon_core::arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
};
use ucc_daemon_core::controllers::{
    CapabilityRegistry, PowerThermalController, TelemetrySampleInput, TelemetryStore,
};
use ucc_daemon_core::executor::{ActionExecutor, ActionHardwarePort, EventBus};
use ucc_daemon_core::lease::{LeaseManager, LeaseQuotas};
use ucc_daemon_core::state::{AppliedDomainStatus, StateSnapshot, StateStore, ThermalSafetyState};
use ucc_daemon_core::telemetry::is_valid_temperature_c;

fn p(key: &str, uid: Option<u32>, transport: Option<&str>) -> CallerPrincipal {
    CallerPrincipal {
        quota_key: key.to_string(),
        uid,
        pid: Some(42),
        transport_id: transport.map(str::to_string),
    }
}

fn auth(zone: TrustZone, granted: PrivilegeLevel, principal: CallerPrincipal) -> AuthContext {
    AuthContext {
        trust_zone: zone,
        granted,
        principal,
    }
}

/// HA-05 M22 killer: `PowerThermalController::set_charge_thresholds` MUST propagate hardware
/// write failure, mark charging domain `Failed`/`Degraded`, and leave `charging_gen == 0`.
#[test]
fn ha05_m22_charge_thresholds_hw_failure_propagates_and_marks_failed() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let ctrl = PowerThermalController::new(arbiter, Arc::clone(&store));

    let err = ctrl
        .set_charge_thresholds(40, 80, 1_000_000_000, |_, _| Err("EC EIO".to_string()))
        .expect_err("hardware write failure must propagate");
    assert!(err.contains("EC EIO"));

    let snap = store.load();
    assert_eq!(snap.desired.revisions.charging_gen, 0);
    assert_eq!(snap.applied.charging_status, AppliedDomainStatus::Failed);
}

/// HA-06 D6, D7, D8: MC/DC independence pairs for temperature plausibility, `SensorInvalid`
/// recovery (including omitted previously-seen sensor and `>= 80°C`), and 3s watchdog
/// boundary + `SensorInvalid` / `Emergency` non-re-escalation.
#[test]
fn ha06_mcdc_d6_d7_d8_thermal_plausibility_recovery_and_watchdog() {
    // D6: is_valid_temperature_c(temp_c) = is_finite && >= 1.0 && <= 150.0
    assert!(is_valid_temperature_c(1.0));
    assert!(is_valid_temperature_c(150.0));
    assert!(!is_valid_temperature_c(f64::NAN));
    assert!(!is_valid_temperature_c(f64::INFINITY));
    assert!(!is_valid_temperature_c(0.99));
    assert!(!is_valid_temperature_c(150.1));

    // D8: exact 3s boundary does NOT trip; 3s + 1ns trips once; second call does NOT re-escalate.
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let tel = TelemetryStore::new(Arc::clone(&store));
    let escalations = Arc::new(AtomicUsize::new(0));
    let esc_c = Arc::clone(&escalations);

    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 1_000_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(55.0),
        gpu_temp_c: Some(82.0), // >= 80°C so if omitted later it blocks recovery!
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![],
        pl1_w: None,
    });

    // Exact 3.0s boundary (4_000_000_000) -> does NOT trip.
    let st_exact = tel.evaluate_sensor_watchdog_with(4_000_000_000, || {
        esc_c.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(st_exact, ThermalSafetyState::Normal);
    assert_eq!(escalations.load(Ordering::SeqCst), 0);

    // 3s + 1ns -> trips once.
    let st_trip = tel.evaluate_sensor_watchdog_with(4_000_000_001, || {
        esc_c.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(st_trip, ThermalSafetyState::SensorInvalid);
    assert_eq!(escalations.load(Ordering::SeqCst), 1);

    // D8 (T, F, T): already SensorInvalid -> must NOT invoke on_escalate a second time.
    let st_repeat = tel.evaluate_sensor_watchdog_with(8_000_000_000, || {
        esc_c.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(st_repeat, ThermalSafetyState::SensorInvalid);
    assert_eq!(escalations.load(Ordering::SeqCst), 1);

    // D7a (T, F): valid sample with exact boundary max_valid_temp == 80.0 must NOT clear SensorInvalid.
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 8_100_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(80.0),
        gpu_temp_c: Some(60.0),
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![],
        pl1_w: None,
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // Raise GPU back to >= 80°C so omitting GPU on the next sample exercises D7c/D7d.
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 8_150_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(50.0),
        gpu_temp_c: Some(82.0),
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![],
        pl1_w: None,
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // D7c/D7d (T, F): CPU-only sample (< 80°C) while previously-seen GPU is omitted & unsafe (>= 80°C)
    // must NOT clear SensorInvalid!
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 8_200_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(50.0),
        gpu_temp_c: None,
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![],
        pl1_w: None,
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid
    );

    // Both CPU and GPU fresh & < 80°C -> clears SensorInvalid to Normal.
    tel.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 8_300_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(50.0),
        gpu_temp_c: Some(55.0),
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![],
        pl1_w: None,
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::Normal
    );

    // D8 (T, T, F): Emergency state must NOT be downgraded to SensorInvalid by watchdog.
    store.patch_observed(
        8_300_000_001,
        0,
        false,
        |obs| {
            obs.thermal_safety = ThermalSafetyState::Emergency;
        },
        |_| {},
    );
    let st_em = tel.evaluate_sensor_watchdog_with(20_000_000_000, || {
        esc_c.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(st_em, ThermalSafetyState::Emergency);
    assert_eq!(escalations.load(Ordering::SeqCst), 1);
}

/// HA-06 D11: Timeout poison-latching MC/DC pair `(T, F, F)` (started non-EC non-P0 poisons
/// its domain; subsequent call fails with `DomainPoisoned`).
#[test]
fn ha06_mcdc_d11_timeout_poison_latching_non_ec() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    arbiter
        .execute_sync(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            |_| {},
        )
        .expect("warmup HidLighting worker");
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    struct ReleaseOnDrop(Option<Arc<Barrier>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(b) = self.0.take() {
                b.release_best_effort();
            }
        }
    }
    let release = Arc::new(Barrier::new(2));
    let r1 = Arc::clone(&release);
    let arb1 = Arc::clone(&arbiter);
    let t1 = std::thread::spawn(move || {
        arb1.execute_sync(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(200),
            move |_| {
                let _ = started_tx.send(());
                r1.wait();
                Ok::<_, ()>(())
            },
        )
    });
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("HidLighting worker entered closure");
    let _release_guard = ReleaseOnDrop(Some(Arc::clone(&release)));
    let res = t1.join().unwrap();
    assert!(matches!(res, Err(ArbiterError::TimedOut { .. })));

    let follow_up = arbiter.execute_sync(
        HardwareDomain::HidLighting,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_millis(50),
        |_| Ok::<_, ()>(()),
    );
    assert!(
        matches!(follow_up, Err(ArbiterError::DomainPoisoned { .. })),
        "started non-EC task timeout must poison its domain; got {follow_up:?}"
    );
}

/// HA-06 D13, D14, D16: MC/DC independence pairs for contract privilege elevation &
/// `LeaseManager` core spoofing / release authorization.
#[test]
fn ha06_mcdc_d13_d14_d16_privilege_and_lease_auth() {
    // D13a: ctgpOffset and nvidiaCTGPOffset top-level aliases require ManageHardware.
    for key in ["ctgpOffset", "nvidiaCTGPOffset"] {
        let cmd = ActionPayload::Core(CoreCommand::ApplyProfile {
            profile_json: serde_json::json!({ key: 15 }).to_string(),
        });
        assert_eq!(cmd.required_privilege(), PrivilegeLevel::ManageHardware);
    }

    // D13b: AcquireLease(TempProfile) with extra smuggled key escalates when hardware key present.
    let smuggle = ActionPayload::Core(CoreCommand::AcquireLease {
        resource: LeaseResource::TempProfile,
        scope: LeaseScope::ExplicitOrProfileBound,
        ttl_ms: Some(1_000),
        payload: serde_json::json!({ "profile_id": "p", "nvidiaDynamicBoostW": 25 }),
    });
    assert_eq!(smuggle.required_privilege(), PrivilegeLevel::ManageHardware);

    // D14a: top-level fan profile objects — non-bool enableWaterCooler & manualFanSpeed==0
    // require ManageHardware, while benign bool enableWaterCooler & manualFanSpeed==50 stay Control.
    let benign_wc = ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: serde_json::json!({ "enableWaterCooler": true, "manualFanSpeed": 50 })
            .to_string(),
    });
    assert_eq!(benign_wc.required_privilege(), PrivilegeLevel::Control);
    let non_bool_wc = ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: serde_json::json!({ "enableWaterCooler": "yes" }).to_string(),
    });
    assert_eq!(
        non_bool_wc.required_privilege(),
        PrivilegeLevel::ManageHardware
    );
    let zero_manual = ActionPayload::Core(CoreCommand::ApplyFanProfiles {
        fan_profiles_json: serde_json::json!({ "manualFanSpeed": 0 }).to_string(),
    });
    assert_eq!(
        zero_manual.required_privilege(),
        PrivilegeLevel::ManageHardware
    );

    // D16a: core quota reservation requires ALL THREE: prefix "internal:", uid == Some(0), transport_id == None.
    let lm_core_only = LeaseManager::new(LeaseQuotas {
        max_total_leases: 0,
        max_leases_per_principal: 0,
        core_reserved_slots: 8,
        ..LeaseQuotas::default()
    });
    let req = |principal: CallerPrincipal| LeaseRequest {
        resource: LeaseResource::TempProfile,
        scope: LeaseScope::ExplicitOrProfileBound,
        priority: LeasePriority::Safety,
        principal,
        session: None,
        ttl_ms: Some(1_000),
        revoke_on_power_state_change: false,
        is_active_console: false,
        payload: serde_json::json!({"profile_id": "x"}),
    };
    // (F, T, T): non-internal prefix with uid=0, transport=None -> denied non-core quota
    assert!(lm_core_only
        .acquire(req(p("uid:0", Some(0), None)), 100)
        .is_err());
    // (T, F, T): internal: prefix with uid=1000, transport=None -> denied non-core quota
    assert!(lm_core_only
        .acquire(req(p("internal:x", Some(1000), None)), 100)
        .is_err());
    // (T, T, F): internal: prefix with uid=0, transport=Some -> denied non-core quota
    assert!(lm_core_only
        .acquire(req(p("internal:x", Some(0), Some(":1.1"))), 100)
        .is_err());
    // (T, T, T): all three true -> admitted via reserved_core_slots
    assert!(lm_core_only
        .acquire(req(p("internal:x", Some(0), None)), 100)
        .is_ok());

    let lm = LeaseManager::new(LeaseQuotas::default());
    let safety = lm
        .acquire(req(p("internal:x", Some(0), None)), 100)
        .unwrap();

    // D16b: Zone1Core CAN release Safety lease; non-core admin CANNOT.
    let non_core_admin = auth(
        TrustZone::Zone3UserSession,
        PrivilegeLevel::ManageHardware,
        p("uid:0", Some(0), Some(":1.2")),
    );
    assert!(lm
        .release_authorized(safety.lease_id, &non_core_admin, 200)
        .is_err());
    let core_zone = auth(
        TrustZone::Zone1Core,
        PrivilegeLevel::Control,
        p("internal:x", Some(0), None),
    );
    assert!(lm
        .release_authorized(safety.lease_id, &core_zone, 200)
        .is_ok());

    // D16b: non-owner non-admin CANNOT release User lease; non-core admin CAN.
    let user_a = p("uid:1000", Some(1000), Some(":1.10"));
    let user_b = p("uid:1001", Some(1001), Some(":1.11"));
    let user_lease = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: user_a,
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "u"}),
            },
            300,
        )
        .unwrap();
    let other_user_auth = auth(TrustZone::Zone3UserSession, PrivilegeLevel::Control, user_b);
    assert!(lm
        .release_authorized(user_lease.lease_id, &other_user_auth, 350)
        .is_err());
    assert!(lm
        .release_authorized(user_lease.lease_id, &non_core_admin, 360)
        .is_ok());
}

struct AdvancingFailingPort {
    clock: Arc<MockDeterministicClock>,
    advance_ns: u64,
}

impl ActionHardwarePort for AdvancingFailingPort {
    fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        self.clock
            .advance_awake(Duration::from_nanos(self.advance_ns));
        Err(ActionError::retryable(
            ActionErrorCode::HardwareUnavailable,
            "simulated slow IO failure",
        ))
    }
    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        Ok(())
    }
}

/// HA-02 Combined Fault (HA-02-P2-01): If a previous `TempProfile` lease expires WHILE a
/// subsequent `SetTempProfileById` hardware I/O call is executing and then fails, rollback MUST
/// use post-I/O `now_ns` so the already-expired previous lease is NOT resurrected.
#[test]
fn ha02_combined_fault_lease_expiry_during_hw_io_does_not_resurrect() {
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        1_000_000_000,
        1_000_000_000,
        1_000_000_000,
    ));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.patch_observed(
        1_000_000_000,
        0,
        false,
        |obs| {
            obs.lifecycle = LifecycleState::Running;
        },
        |_| {},
    );
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let bus = Arc::new(EventBus::new());
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lm),
        arbiter,
        caps,
        bus,
        Arc::clone(&clock) as Arc<dyn ucc_core::clock::DeterministicClock>,
        false,
        Arc::new(AdvancingFailingPort {
            clock: Arc::clone(&clock),
            advance_ns: 200_000_000, // 200 ms > 100 ms TTL of prior lease
        }),
    );

    let caller = p("uid:1000", Some(1000), Some(":1.5"));
    let _old = lm
        .acquire(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: caller.clone(),
                session: None,
                ttl_ms: Some(100),
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: serde_json::json!({"profile_id": "old_temp"}),
            },
            1_000_000_000,
        )
        .unwrap();

    let env = ActionEnvelope {
        request: ActionRequest {
            id: ActionId("core.profile.set_temp".into()),
            schema_version: CONTRACT_VERSION,
            payload: ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "new_temp".into(),
            }),
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            lease: None,
        },
        auth: auth(TrustZone::Zone3UserSession, PrivilegeLevel::Control, caller),
        origin: ActionOrigin::Dbus {
            sender: ":1.5".into(),
            uid: 1000,
        },
        session: None,
        correlation_id: 99,
    };
    let out = exec.execute(env);
    match out.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(
                err.code,
                ActionErrorCode::HardwareUnavailable,
                "expected hardware IO failure (not validation error), got {err:?}"
            );
        }
        other => panic!("expected Rejected(HardwareUnavailable), got {other:?}"),
    }
    use ucc_core::clock::DeterministicClock;
    assert_eq!(
        clock.awake_now().as_nanos(),
        1_200_000_000,
        "AdvancingFailingPort must have executed and advanced clock past prior lease TTL"
    );
    assert!(
        lm.is_empty(),
        "expired prior lease must be pruned and not resurrected after post-IO rollback"
    );
}

/// HA09-1 Regression: Sudden raw temperature spike 50°C -> 90°C on a 0% fan curve MUST
/// immediately force 100% fan speed (and 80°C must force >= 80%) without EWMA lag allowing 0%.
#[test]
fn ha09_1_raw_thermal_spike_forbids_zero_fan_duty_at_80c_and_90c() {
    let mut flat_zero = FanProfile::new("zero", "Zero");
    flat_zero.table_cpu = vec![FanPoint::new(0, 0), FanPoint::new(100, 0)];

    let mut logic = FanControlLogic::new(flat_zero.clone(), FanLogicType::Cpu);
    assert_eq!(logic.report_temperature(50), 0);
    assert_eq!(logic.report_temperature(90), 100);

    let mut logic80 = FanControlLogic::new(flat_zero, FanLogicType::Cpu);
    assert_eq!(logic80.report_temperature(50), 0);
    assert!(logic80.report_temperature(80) >= 80);
}

/// HA-05 M04 killer: stale-generation `software_only` transaction MUST short-circuit at
/// pre-execution generation check (`tx.rs:111`) without invoking `persist_fn`.
#[test]
fn ha05_m04_stale_software_only_tx_short_circuits_before_persist() {
    use ucc_daemon_core::journal::TxJournal;
    use ucc_daemon_core::tx::{PersistOutcome, ProfileTxEngine, TxRequest};

    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    let journal = Arc::new(TxJournal::new(dir.join("tx.jsonl")));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let engine = ProfileTxEngine::new(store, journal);

    // Advance latest_profile_gen to 5.
    let r1 = engine.execute(
        TxRequest {
            generation: 5,
            target_profile_id: "p5".into(),
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: true,
            steps: vec![],
        },
        || PersistOutcome::Durable,
    );
    assert!(!r1.superseded);

    // Now submit stale generation 3 (software_only): MUST be superseded BEFORE persist_fn!
    let persist_called = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&persist_called);
    let r2 = engine.execute(
        TxRequest {
            generation: 3,
            target_profile_id: "p3".into(),
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: true,
            steps: vec![],
        },
        move || {
            pc.fetch_add(1, Ordering::SeqCst);
            PersistOutcome::Durable
        },
    );
    assert!(r2.superseded, "stale software_only tx must be superseded");
    assert_eq!(
        persist_called.load(Ordering::SeqCst),
        0,
        "stale software_only tx must never call persist_fn"
    );
}

/// HA+-04 M32 killer: ProfileTxEngine compensation MUST execute in strict reverse order
/// (`[step_1, step_0]`), never forward order (`[step_0, step_1]`).
#[test]
fn ha_plus_04_tx_compensation_executes_in_strict_reverse_order() {
    use std::sync::Mutex;
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};
    use ucc_daemon_core::journal::TxJournal;
    use ucc_daemon_core::tx::{
        PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxRequest, TxStep,
    };

    struct OrderStep {
        op: u64,
        res: &'static str,
        fail_apply: bool,
        rollback_log: Arc<Mutex<Vec<u64>>>,
    }
    impl TxStep for OrderStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.res)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Text("base".into()))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            if self.fail_apply {
                Err(StepError::ApplyError("step 3 fail".into()))
            } else {
                Ok(StepApplyOutcome::Applied {
                    target_value: ResourceValue::Text("target".into()),
                })
            }
        }
        fn verify_readback(&self, _target: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            self.rollback_log.lock().unwrap().push(self.op);
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _winner_val: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    let journal = Arc::new(TxJournal::new(dir.join("tx.jsonl")));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let engine = ProfileTxEngine::new(store, journal);
    let log = Arc::new(Mutex::new(Vec::<u64>::new()));

    let steps: Vec<Box<dyn TxStep>> = vec![
        Box::new(OrderStep {
            op: 1,
            res: "ec:odm",
            fail_apply: false,
            rollback_log: Arc::clone(&log),
        }),
        Box::new(OrderStep {
            op: 2,
            res: "ec:tdp",
            fail_apply: false,
            rollback_log: Arc::clone(&log),
        }),
        Box::new(OrderStep {
            op: 3,
            res: "ec:tcc",
            fail_apply: true,
            rollback_log: Arc::clone(&log),
        }),
    ];
    let rep = engine.execute(
        TxRequest {
            generation: 1,
            target_profile_id: "p1".into(),
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            steps,
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep.outcome, ucc_contracts::TxOutcome::RolledBack);
    assert_eq!(
        *log.lock().unwrap(),
        vec![2, 1],
        "compensation must run in strict reverse order [2, 1]"
    );
}
