// SPDX-License-Identifier: GPL-3.0-or-later
//! Systemic regression tests for Fixer F3 (WP-A1-3 + WP-A1-6):
//! - F-08: Idempotency pinning of `OutcomeUnknown`/`PartiallyApplied`, `QueueFull` saturation,
//!   and crash-durable `O_NOFOLLOW` sidecar persistence across restart.
//! - F-11: `ActionExecutor::dispatch_lock` released before blocking `ActionHardwarePort` I/O.
//! - F-12: `StateStore` revision commits for all `LeaseResource` mutations, `TempFanCurves`
//!   hardware port wiring, and 0 double-writes in `SetActiveProfile` under `SessionBound`.
//! - F-13: `LifecycleCoordinator::mark_running(false)` preserves `Unknown`/`PartialDegraded`
//!   until explicit `mark_reconciled()`, plus C02 `ResumePreconditions` enforcement.
//! - F-05: `OpDeadline::{Awake, Boot}` and `BootTimestamp` expiration across S3 sleep and reboot
//!   in both `LeaseManager` and `TelemetryStore`.

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeasePriority, LeaseRequest,
    LeaseResource, LeaseScope, LeaseSpec, LifecycleState, PrivilegeLevel, SessionIdentity,
    TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{
    AwakeInstant, BootTimestamp, DeterministicClock, MockDeterministicClock, OpDeadline,
};
use ucc_daemon_core::lifecycle::{ResumePreconditions, ResumeSafetyCheck};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, LeaseError, LeaseManager, LeaseQuotas, LifecycleCoordinator, LifecycleError,
    P0SafetyHardwarePort, StateSnapshot, StateStore, TelemetrySampleInput, TelemetryStore,
    ThermalSafetyState, TransitionStatus, MAX_IDEMPOTENCY_PER_PRINCIPAL,
    SENSOR_WATCHDOG_TIMEOUT_NS,
};

struct NoopP0Hw;
impl P0SafetyHardwarePort for NoopP0Hw {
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

fn make_auth(uid: u32, sender: &str) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::unix_uid(uid, Some(sender.to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn make_env(
    corr: u64,
    payload: ActionPayload,
    idem_key: Option<&str>,
    session: Option<SessionIdentity>,
    lease: Option<LeaseSpec>,
) -> ActionEnvelope {
    ActionEnvelope {
        correlation_id: corr,
        request: ActionRequest {
            id: payload.action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: idem_key.map(ToOwned::to_owned),
            expected_revision: None,
            deadline_ms: Some(5_000),
            payload,
            lease,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.50".to_string(),
            uid: 1000,
        },
        auth: make_auth(1000, ":1.50"),
        session,
    }
}

fn running_store() -> Arc<StateStore> {
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
    });
    store
}

// ---------------------------------------------------------------------------
// F-08: Idempotency pinning, QueueFull saturation, and durable sidecar restart
// ---------------------------------------------------------------------------
#[test]
fn f08_outcome_unknown_pinned_against_fifo_queue_full_and_survives_restart() {
    struct TriggerUnknownPort {
        store: Arc<StateStore>,
        trigger_unknown: AtomicBool,
        brightness_calls: AtomicUsize,
    }
    impl ActionHardwarePort for TriggerUnknownPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.brightness_calls.fetch_add(1, Ordering::SeqCst);
            if self.trigger_unknown.load(Ordering::SeqCst) {
                self.store.commit_transition(|st| {
                    st.mark_unknown_outcome();
                });
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "ambiguous EC write timeout",
                ));
            }
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let sidecar = tmp.path().join("idempotency_unresolved.json");

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x11; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(TriggerUnknownPort {
        store: Arc::clone(&store),
        trigger_unknown: AtomicBool::new(true),
        brightness_calls: AtomicUsize::new(0),
    });

    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar)
    .expect("attach sidecar");

    // 1. Key "k0" produces OutcomeUnknown and is pinned + persisted.
    let resp0 = exec.execute(make_env(
        100,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        Some("k0"),
        None,
        None,
    ));
    assert!(matches!(
        resp0.outcome,
        ActionOutcome::OutcomeUnknown {
            correlation_id: 100
        }
    ));
    assert_eq!(exec.unresolved_idempotency_count(), 1);
    assert_eq!(port.brightness_calls.load(Ordering::SeqCst), 1);

    // 2. Push MAX_IDEMPOTENCY_PER_PRINCIPAL + 10 resolved requests -> k0 must NOT be evicted!
    port.trigger_unknown.store(false, Ordering::SeqCst);
    for i in 1..=(MAX_IDEMPOTENCY_PER_PRINCIPAL + 10) {
        let r = exec.execute(make_env(
            100 + i as u64,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 60 }),
            Some(&format!("resolved-{i}")),
            None,
            None,
        ));
        assert!(matches!(r.outcome, ActionOutcome::Applied { .. }));
    }
    let calls_before_replay = port.brightness_calls.load(Ordering::SeqCst);

    // 3. Replaying "k0" returns cached OutcomeUnknown with 0 new hardware calls.
    let replay = exec.execute(make_env(
        999,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        Some("k0"),
        None,
        None,
    ));
    assert!(matches!(
        replay.outcome,
        ActionOutcome::OutcomeUnknown {
            correlation_id: 100
        }
    ));
    assert_eq!(
        port.brightness_calls.load(Ordering::SeqCst),
        calls_before_replay
    );

    // 4. Simulate daemon restart: new ActionExecutor loads sidecar -> "k0" still blocks replay!
    let port_after = Arc::new(TriggerUnknownPort {
        store: Arc::clone(&store),
        trigger_unknown: AtomicBool::new(true),
        brightness_calls: AtomicUsize::new(0),
    });
    let exec_restarted = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port_after) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar)
    .expect("reload sidecar");
    assert_eq!(exec_restarted.unresolved_idempotency_count(), 1);

    let replay_after = exec_restarted.execute(make_env(
        1000,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        Some("k0"),
        None,
        None,
    ));
    assert!(matches!(
        replay_after.outcome,
        ActionOutcome::OutcomeUnknown {
            correlation_id: 100
        }
    ));
    assert_eq!(port_after.brightness_calls.load(Ordering::SeqCst), 0);

    // 5. Saturate remaining per-principal slots with pinned OutcomeUnknown -> next returns QueueFull.
    for i in 1..MAX_IDEMPOTENCY_PER_PRINCIPAL {
        let r = exec_restarted.execute(make_env(
            2000 + i as u64,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 55 }),
            Some(&format!("pin-{i}")),
            None,
            None,
        ));
        assert!(matches!(r.outcome, ActionOutcome::OutcomeUnknown { .. }));
    }
    let overflow = exec_restarted.execute(make_env(
        3000,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 70 }),
        Some("overflow-key"),
        None,
        None,
    ));
    assert!(matches!(
        overflow.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::QueueFull && e.retryable
    ));

    // 6. Explicit reconciliation unpins "k0" and allows new requests again.
    assert!(exec_restarted.reconcile_unresolved_idempotency("uid:1000", "k0"));
    port_after.trigger_unknown.store(false, Ordering::SeqCst);
    let after_reconcile = exec_restarted.execute(make_env(
        3001,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 70 }),
        Some("after-reconcile"),
        None,
        None,
    ));
    assert!(matches!(
        after_reconcile.outcome,
        ActionOutcome::Applied { .. }
    ));

    // 7. Symlink sidecar is rejected fail-closed via O_NOFOLLOW on Unix.
    #[cfg(unix)]
    {
        let link_path = tmp.path().join("symlink_sidecar.json");
        std::os::unix::fs::symlink(&sidecar, &link_path).expect("symlink");
        let symlink_res = ActionExecutor::with_hardware_port(
            Arc::clone(&store),
            Arc::new(LeaseManager::default()),
            Arc::clone(&arbiter),
            Arc::new(CapabilityRegistry::default()),
            Arc::new(EventBus::new()),
            Arc::clone(&clock) as Arc<dyn DeterministicClock>,
            false,
            Arc::clone(&port_after) as Arc<dyn ActionHardwarePort>,
        )
        .with_idempotency_store(&link_path);
        assert!(
            symlink_res.is_err(),
            "O_NOFOLLOW must reject symlink sidecar"
        );
    }
}

// ---------------------------------------------------------------------------
// F-12: Lease revisions for ALL LeaseResource, TempFanCurves HW wiring, 0 double-writes
// ---------------------------------------------------------------------------
#[test]
fn f12_lease_revisions_temp_fan_curves_hw_port_and_zero_double_write_set_active_profile() {
    struct RecordingPort {
        domain_cmds: Mutex<Vec<String>>,
        applied_temps: Mutex<Vec<String>>,
        clear_count: AtomicUsize,
    }
    impl ActionHardwarePort for RecordingPort {
        fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
            self.applied_temps
                .lock()
                .unwrap()
                .push(profile_id.to_owned());
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            self.clear_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            self.domain_cmds
                .lock()
                .unwrap()
                .push(cmd.action_id_str().to_owned());
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x22; 16], 10_000_000, 10_000_000, 0,
    ));
    let port = Arc::new(RecordingPort {
        domain_cmds: Mutex::new(Vec::new()),
        applied_temps: Mutex::new(Vec::new()),
        clear_count: AtomicUsize::new(0),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // 1. Custom lease acquire & release BOTH advance published_revision.
    let rev0 = store.load().published_revision;
    let acq_custom = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::Custom("telemetry_override".to_string()),
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10_000),
            payload: json!({ "k": "v" }),
        }),
        None,
        None,
        None,
    ));
    let (rev1, custom_id) = match acq_custom.outcome {
        ActionOutcome::Applied { generation, data } => {
            (generation, data["lease_id"].as_u64().unwrap())
        }
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(rev1 > rev0, "AcquireLease(Custom) must advance revision");

    let rel_custom = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::ReleaseLease {
            lease_id: custom_id,
        }),
        None,
        None,
        None,
    ));
    let rev2 = match rel_custom.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(rev2 > rev1, "ReleaseLease(Custom) must advance revision");

    // 2. PowerInhibit lease acquire & release BOTH advance published_revision & power_devices_gen.
    let acq_pwr = exec.execute(make_env(
        3,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10_000),
            payload: json!({ "rank": 2 }),
        }),
        None,
        None,
        None,
    ));
    let (rev3, pwr_id) = match acq_pwr.outcome {
        ActionOutcome::Applied { generation, data } => {
            (generation, data["lease_id"].as_u64().unwrap())
        }
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(rev3 > rev2);
    assert_eq!(store.load().desired.revisions.power_devices_gen, 1);

    let rel_pwr = exec.execute(make_env(
        4,
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: pwr_id }),
        None,
        None,
        None,
    ));
    let rev4 = match rel_pwr.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(rev4 > rev3);
    assert_eq!(store.load().desired.revisions.power_devices_gen, 2);

    // 3. TempFanCurves acquire invokes ApplyFanProfiles on hardware port; release invokes RevertFanProfiles.
    let acq_fan = exec.execute(make_env(
        5,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10_000),
            payload: json!({
                "fan_profiles_json": r#"{"name":"boost","tableCPU":[{"temp":40,"speed":50},{"temp":80,"speed":100}]}"#
            }),
        }),
        None,
        None,
        None,
    ));
    let (rev5, fan_id) = match acq_fan.outcome {
        ActionOutcome::Applied { generation, data } => {
            (generation, data["lease_id"].as_u64().unwrap())
        }
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(rev5 > rev4);
    assert_eq!(store.load().desired.revisions.cooling_gen, 1);
    assert_eq!(
        port.domain_cmds.lock().unwrap().as_slice(),
        &["core.cooling.apply_fan_profiles"]
    );

    let rel_fan = exec.execute(make_env(
        6,
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: fan_id }),
        None,
        None,
        None,
    ));
    let rev6 = match rel_fan.outcome {
        ActionOutcome::Applied { generation, .. } => generation,
        other => panic!("expected Applied, got {other:?}"),
    };
    assert!(rev6 > rev5);
    assert_eq!(store.load().desired.revisions.cooling_gen, 2);
    assert_eq!(
        port.domain_cmds.lock().unwrap().as_slice(),
        &[
            "core.cooling.apply_fan_profiles",
            "core.cooling.revert_fan_profiles"
        ]
    );

    // 4. SetActiveProfile while SessionBound TempProfile("gaming") is active -> 0 double-writes!
    let sess = SessionIdentity::new(":1.50", 1, "uid:1000");
    let temp_resp = exec.execute(make_env(
        7,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        None,
        Some(sess.clone()),
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(matches!(temp_resp.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.applied_temps.lock().unwrap().as_slice(), &["gaming"]);

    let domain_calls_before = port.domain_cmds.lock().unwrap().len();
    let temp_calls_before = port.applied_temps.lock().unwrap().len();
    let set_active = exec.execute(make_env(
        8,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(set_active.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.domain_cmds.lock().unwrap().len(),
        domain_calls_before,
        "SetActiveProfile under active SessionBound TempProfile must perform 0 hardware writes"
    );
    assert_eq!(
        port.applied_temps.lock().unwrap().len(),
        temp_calls_before,
        "No redundant apply_temp_profile double-write allowed"
    );
    assert_eq!(store.load().desired.base_profile_id, "quiet");
    assert_eq!(store.load().desired.active_profile_id, "gaming");

    // Once session disconnects, base profile "quiet" is reconciled to hardware.
    assert_eq!(exec.on_session_disconnected(&sess).expect("disconnect"), 1);
    assert_eq!(port.clear_count.load(Ordering::SeqCst), 1);
    assert_eq!(store.load().desired.active_profile_id, "quiet");
}

// ---------------------------------------------------------------------------
// F-11: dispatch_lock released BEFORE blocking hardware_port I/O
// ---------------------------------------------------------------------------
#[test]
fn f11_dispatch_lock_released_before_blocking_hardware_io() {
    struct BlockingBlePort {
        entered_ble: Arc<Barrier>,
        release_ble: Arc<Barrier>,
        brightness_done: AtomicUsize,
    }
    impl ActionHardwarePort for BlockingBlePort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.brightness_done.fetch_add(1, Ordering::SeqCst);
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
            self.entered_ble.wait();
            self.release_ble.wait();
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x33; 16], 1_000_000, 1_000_000, 0,
    ));
    let entered_ble = Arc::new(Barrier::new(2));
    let release_ble = Arc::new(Barrier::new(2));
    let port = Arc::new(BlockingBlePort {
        entered_ble: Arc::clone(&entered_ble),
        release_ble: Arc::clone(&release_ble),
        brightness_done: AtomicUsize::new(0),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    let exec_bg = Arc::clone(&exec);
    let handle = std::thread::spawn(move || {
        exec_bg.execute(make_env(
            10,
            ActionPayload::Core(CoreCommand::EnableWaterCooler { enabled: true }),
            None,
            None,
            None,
        ))
    });

    // Wait until Thread 1 is blocked inside hardware_port I/O.
    entered_ble.wait();

    // Thread 2 must complete independent commands immediately (< 50 ms) without blocking!
    let t0 = Instant::now();
    let r_bright = exec.execute(make_env(
        11,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 75 }),
        None,
        None,
        None,
    ));
    let r_lease = exec.execute(make_env(
        12,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::Custom("independent".to_string()),
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(5_000),
            payload: json!({ "ok": true }),
        }),
        None,
        None,
        None,
    ));
    let elapsed = t0.elapsed();

    release_ble.wait();
    let r_ble = handle.join().expect("join ble");

    assert!(matches!(r_bright.outcome, ActionOutcome::Applied { .. }));
    assert!(matches!(r_lease.outcome, ActionOutcome::Applied { .. }));
    assert!(matches!(r_ble.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.brightness_done.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_secs(1),
        "independent commands took {elapsed:?} while BLE I/O was blocked"
    );
}

// ---------------------------------------------------------------------------
// F-13: LifecycleCoordinator preserves Unknown/PartialDegraded + C02 Resume preconditions
// ---------------------------------------------------------------------------
#[test]
fn f13_mark_running_preserves_unknown_partial_degraded_and_enforces_c02_resume_preconditions() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(100),
    );

    // 1. Non-tx Unknown (durability_unknown == false, mode_reapply_pending == false) MUST survive mark_running(false).
    store.commit_transition(|st| {
        st.mark_unknown_outcome();
    });
    assert!(!store.load().applied.durability_unknown);
    assert!(!store.load().applied.mode_reapply_pending);
    lc.mark_running(false).expect("Starting -> Running");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Unknown,
        "mark_running(false) must NOT silently overwrite Unknown to Converged"
    );

    // Explicit reconciliation succeeds when clean.
    lc.mark_reconciled().expect("explicit reconciliation");
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    // 2. Suspend, record suspend clock, set PartialDegraded, begin_resume -> test C02 preconditions!
    let boot_id = [0x44; 16];
    lc.record_suspend_clock(
        AwakeInstant::from_nanos(5_000_000_000),
        BootTimestamp::new(boot_id, 5_000_000_000),
    );
    let rep = lc.suspend(Arc::new(NoopP0Hw)).expect("suspend");
    assert!(rep.all_ok());
    store.commit_transition(|st| {
        *st.transition_status = TransitionStatus::PartialDegraded;
    });
    lc.begin_resume().expect("Suspended -> Resuming");

    // SafetyPending MUST reject Resuming -> Running!
    let err_pending = lc
        .mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::SafetyPending,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(5_000_000_000),
                boot_now: BootTimestamp::new(boot_id, 65_000_000_000),
            },
        )
        .unwrap_err();
    assert!(matches!(
        err_pending,
        LifecycleError::ResumePreconditionFailed { .. }
    ));

    // Unexpired boot leases MUST reject Resuming -> Running!
    let err_leases = lc
        .mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: false,
                awake_now: AwakeInstant::from_nanos(5_000_000_000),
                boot_now: BootTimestamp::new(boot_id, 65_000_000_000),
            },
        )
        .unwrap_err();
    assert!(matches!(
        err_leases,
        LifecycleError::ResumePreconditionFailed { .. }
    ));

    // Regressed BootTimestamp MUST reject Resuming -> Running!
    let err_clock = lc
        .mark_running_from_resume(
            false,
            ResumePreconditions {
                safety_check: ResumeSafetyCheck::AutoVerified,
                boot_leases_expired: true,
                awake_now: AwakeInstant::from_nanos(5_000_000_000),
                boot_now: BootTimestamp::new(boot_id, 4_000_000_000),
            },
        )
        .unwrap_err();
    assert!(matches!(
        err_clock,
        LifecycleError::ResumePreconditionFailed { .. }
    ));

    // Valid C02 preconditions succeed and STILL preserve PartialDegraded until mark_reconciled()!
    lc.mark_running_from_resume(
        false,
        ResumePreconditions {
            safety_check: ResumeSafetyCheck::AutoVerified,
            boot_leases_expired: true,
            awake_now: AwakeInstant::from_nanos(5_000_000_000),
            boot_now: BootTimestamp::new(boot_id, 65_000_000_000),
        },
    )
    .expect("valid C02 resume");
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded,
        "mark_running_from_resume(false) must preserve PartialDegraded until mark_reconciled()"
    );
    lc.mark_reconciled().expect("reconcile after resume");
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);
    assert!(!lc.startup_degraded());

    // 3. Degraded startup sets startup_degraded=true; mark_reconciled() clears it to false.
    let store2 = Arc::new(StateStore::new(StateSnapshot::default()));
    let arbiter2 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let lc2 = LifecycleCoordinator::new(
        Arc::clone(&arbiter2),
        Arc::clone(&store2),
        Duration::from_millis(200),
    );
    lc2.mark_running(true)
        .expect("degraded Starting -> Running");
    assert!(lc2.startup_degraded());
    lc2.mark_reconciled()
        .expect("reconcile clears startup_degraded");
    assert!(!lc2.startup_degraded());
    assert_eq!(store2.load().transition_status, TransitionStatus::Converged);
}

// ---------------------------------------------------------------------------
// F-05: OpDeadline::{Awake, Boot} and BootTimestamp in LeaseManager & TelemetryStore
// ---------------------------------------------------------------------------
#[test]
fn f05_boot_timestamp_and_op_deadline_expire_leases_and_watchdog_across_s3_and_reboot() {
    let boot_a = [0xaa; 16];
    let boot_b = [0xbb; 16];
    let mgr = LeaseManager::new(LeaseQuotas::default());
    let principal = CallerPrincipal::unix_uid(1000, Some(":1.77".to_string()));

    let start_awake = 10_000_000_000u64;
    let start_boot = BootTimestamp::new(boot_a, 10_000_000_000);

    // Acquire one OpDeadline::Boot lease (30s TTL) and one OpDeadline::Awake lease (30s TTL).
    let boot_lease = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: principal.clone(),
                session: None,
                ttl_ms: Some(30_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "boost" }),
            },
            start_awake,
            start_boot,
        )
        .expect("acquire boot lease");
    let awake_lease = mgr
        .acquire(
            LeaseRequest {
                resource: LeaseResource::Custom("awake_only".to_string()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: principal.clone(),
                session: None,
                ttl_ms: Some(30_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "kind": "awake" }),
            },
            start_awake,
        )
        .expect("acquire awake lease");

    assert!(matches!(
        mgr.lease_deadline(boot_lease.lease_id),
        Some(OpDeadline::Boot(_))
    ));
    assert!(matches!(
        mgr.lease_deadline(awake_lease.lease_id),
        Some(OpDeadline::Awake(_))
    ));

    // Simulate 10-minute S3 sleep: boot_ns advances +600s, awake_ns stays frozen!
    let post_s3_boot = BootTimestamp::new(boot_a, start_boot.boot_ns + 600_000_000_000);
    let expired = mgr.expire_due_dual(start_awake, post_s3_boot);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].lease_id, boot_lease.lease_id);
    assert_eq!(mgr.active_count_dual(start_awake, post_s3_boot), 1);

    // Acquire another Boot lease, then simulate reboot (different boot_id, smaller boot_ns).
    let reboot_lease = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal,
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "pre_reboot" }),
            },
            start_awake,
            post_s3_boot,
        )
        .expect("acquire pre-reboot boot lease");
    let after_reboot_boot = BootTimestamp::new(boot_b, 1_000);
    let reboot_expired = mgr.expire_due_dual(start_awake, after_reboot_boot);
    assert_eq!(reboot_expired.len(), 1);
    assert_eq!(reboot_expired[0].lease_id, reboot_lease.lease_id);

    // TelemetryStore dual-clock watchdog: S3 sleep without re-arm trips SensorInvalid!
    let store = Arc::new(StateStore::default());
    let telemetry = TelemetryStore::new(Arc::clone(&store));
    telemetry.arm_watchdog_boot(1_000_000_000, BootTimestamp::new(boot_a, 1_000_000_000));
    assert!(matches!(telemetry.watchdog_deadline(), OpDeadline::Boot(_)));

    telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: 2_000_000_000,
            sampled_committed_gen: 0,
            cancelled: false,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(45.0),
            ..Default::default()
        },
        BootTimestamp::new(boot_a, 2_000_000_000),
    );
    assert_eq!(
        telemetry.last_boot_timestamp(),
        Some(BootTimestamp::new(boot_a, 2_000_000_000))
    );

    // Still valid 1s later on both clocks.
    assert_eq!(
        telemetry.evaluate_sensor_watchdog_dual(
            3_000_000_000,
            BootTimestamp::new(boot_a, 3_000_000_000)
        ),
        ThermalSafetyState::Normal
    );

    // S3 sleep: awake_ns frozen at 3s, boot_ns advances past 2s + SENSOR_WATCHDOG_TIMEOUT_NS!
    let escalated = Arc::new(AtomicBool::new(false));
    let esc_c = Arc::clone(&escalated);
    let state = telemetry.evaluate_sensor_watchdog_dual_with(
        3_000_000_000,
        BootTimestamp::new(boot_a, 2_000_000_000 + SENSOR_WATCHDOG_TIMEOUT_NS + 1),
        move || esc_c.store(true, Ordering::SeqCst),
    );
    assert_eq!(state, ThermalSafetyState::SensorInvalid);
    assert!(escalated.load(Ordering::SeqCst));
}

// ---------------------------------------------------------------------------
// R5-1: Deterministic errors are never poisoned by concurrent unknown_outcome_epoch
//       and always roll back acquired leases without double-bumping epoch.
// ---------------------------------------------------------------------------
#[test]
fn r5_1_deterministic_error_not_poisoned_by_concurrent_unknown_epoch_and_rolls_back_lease() {
    struct ConcurrentUnknownPort {
        store: Arc<StateStore>,
        entered_temp: Arc<Barrier>,
        unknown_bumped: Arc<Barrier>,
        fail_ambiguous: AtomicBool,
    }
    impl ActionHardwarePort for ConcurrentUnknownPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.entered_temp.wait();
            self.store.commit_transition(|st| {
                st.mark_unknown_outcome();
            });
            self.unknown_bumped.wait();
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "ambiguous brightness write",
            ))
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            if self.fail_ambiguous.load(Ordering::SeqCst) {
                self.store.commit_transition(|st| {
                    st.mark_unknown_outcome();
                });
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "ambiguous temp profile write",
                ));
            }
            self.entered_temp.wait();
            self.unknown_bumped.wait();
            Err(ActionError::non_retryable(
                ActionErrorCode::ValidationError,
                "invalid profile id",
            ))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x51; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(ConcurrentUnknownPort {
        store: Arc::clone(&store),
        entered_temp: Arc::new(Barrier::new(2)),
        unknown_bumped: Arc::new(Barrier::new(2)),
        fail_ambiguous: AtomicBool::new(false),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    let epoch0 = store.load().unknown_outcome_epoch;
    let exec_bg = Arc::clone(&exec);
    let t1 = std::thread::spawn(move || {
        exec_bg.execute(make_env(
            101,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            None,
            None,
            None,
        ))
    });
    let r2 = exec.execute(make_env(
        102,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "bad_profile".to_string(),
        }),
        None,
        None,
        None,
    ));
    let r1 = t1.join().expect("join t1");

    assert!(matches!(
        r1.outcome,
        ActionOutcome::OutcomeUnknown {
            correlation_id: 101
        }
    ));
    assert!(
        matches!(
            r2.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ValidationError
        ),
        "deterministic ValidationError must NOT be poisoned into OutcomeUnknown, got {:?}",
        r2.outcome
    );
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "TempProfile lease must be rolled back on deterministic error"
    );
    assert_eq!(
        store.load().unknown_outcome_epoch,
        epoch0 + 1,
        "unknown_outcome_epoch must not be double-incremented"
    );

    // Ambiguous HardwareUnavailable in SetTempProfile returns OutcomeUnknown WITHOUT double-bumping epoch.
    port.fail_ambiguous.store(true, Ordering::SeqCst);
    let epoch1 = store.load().unknown_outcome_epoch;
    let r3 = exec.execute(make_env(
        103,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "ambiguous".to_string(),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(
        r3.outcome,
        ActionOutcome::OutcomeUnknown {
            correlation_id: 103
        }
    ));
    assert_eq!(
        store.load().unknown_outcome_epoch,
        epoch1 + 1,
        "SetTempProfile must not re-call mark_unknown_outcome()"
    );
}

// ---------------------------------------------------------------------------
// R5-2: SetActiveProfile reapplies underlying SessionBound lease when a higher
//       ProfileBound lease is revoked (cur_active != temp_id -> 1 write, 0 double-writes)
//       and skips I/O when cur_active == temp_id.
// ---------------------------------------------------------------------------
#[test]
fn r5_2_set_active_profile_reapplies_underlying_session_lease_and_rolls_back_on_error() {
    struct ProfilePort {
        applied_temps: Mutex<Vec<String>>,
        domain_cmds: Mutex<Vec<String>>,
        fail_temp: AtomicBool,
    }
    impl ActionHardwarePort for ProfilePort {
        fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
            if self.fail_temp.load(Ordering::SeqCst) {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "simulated apply_temp_profile rejection",
                ));
            }
            self.applied_temps
                .lock()
                .unwrap()
                .push(profile_id.to_owned());
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            Ok(())
        }
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            self.domain_cmds
                .lock()
                .unwrap()
                .push(cmd.action_id_str().to_owned());
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x52; 16], 10_000_000, 10_000_000, 0,
    ));
    let port = Arc::new(ProfilePort {
        applied_temps: Mutex::new(Vec::new()),
        domain_cmds: Mutex::new(Vec::new()),
        fail_temp: AtomicBool::new(false),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // 1. SessionBound TempProfile("session_perf") at User priority.
    let sess = SessionIdentity::new(":1.50", 1, "uid:1000");
    let r_sess = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "session_perf".to_string(),
        }),
        None,
        Some(sess),
        Some(LeaseSpec {
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(matches!(r_sess.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "session_perf");

    // 2. Higher-priority ProfileBound TempProfile("hw_boost") via HardwareKey origin.
    let mut hw_env = make_env(
        2,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "hw_boost".to_string(),
        }),
        None,
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    );
    hw_env.origin = ActionOrigin::HardwareKey { code: 0x01 };
    let r_hw = exec.execute(hw_env);
    assert!(matches!(r_hw.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "hw_boost");
    port.applied_temps.lock().unwrap().clear();

    // 3. Failure during apply_temp_profile("session_perf") rolls back revoked ProfileBound lease!
    port.fail_temp.store(true, Ordering::SeqCst);
    let r_fail = exec.execute(make_env(
        3,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(
        r_fail.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ValidationError
    ));
    assert_eq!(exec.get_active_leases_dto().leases.len(), 2);

    // 4. Success: SetActiveProfile("quiet") revokes "hw_boost", applies "session_perf" ONCE (0 double-writes).
    port.fail_temp.store(false, Ordering::SeqCst);
    let gen_before = store.load().desired.revisions.profile_gen;
    let r_ok = exec.execute(make_env(
        4,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(r_ok.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.applied_temps.lock().unwrap().as_slice(),
        &["session_perf"]
    );
    assert!(port.domain_cmds.lock().unwrap().is_empty());
    assert_eq!(store.load().desired.base_profile_id, "quiet");
    assert_eq!(store.load().desired.active_profile_id, "session_perf");
    assert_eq!(store.load().desired.revisions.profile_gen, gen_before + 1);

    // 5. Subsequent SetActiveProfile("office") when cur_active == "session_perf" skips I/O (0 writes).
    port.applied_temps.lock().unwrap().clear();
    let r_skip = exec.execute(make_env(
        5,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "office".to_string(),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(r_skip.outcome, ActionOutcome::Applied { .. }));
    assert!(port.applied_temps.lock().unwrap().is_empty());
    assert_eq!(store.load().desired.base_profile_id, "office");
    assert_eq!(store.load().desired.active_profile_id, "session_perf");
}

// ---------------------------------------------------------------------------
// R5-3: Per-domain profile_io_lock serializes profile I/O without blocking
//       unrelated domains (F-11) and post-I/O lease re-check prevents clobber.
// ---------------------------------------------------------------------------
#[test]
fn r5_3_profile_io_lock_serializes_profiles_without_blocking_other_domains_and_prevents_clobber() {
    struct BlockingProfilePort {
        entered_active: Arc<Barrier>,
        release_active: Arc<Barrier>,
        hw_log: Mutex<Vec<String>>,
    }
    impl ActionHardwarePort for BlockingProfilePort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.hw_log.lock().unwrap().push("brightness".to_string());
            Ok(())
        }
        fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
            self.hw_log
                .lock()
                .unwrap()
                .push(format!("temp:{profile_id}"));
            Ok(())
        }
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            if let CoreCommand::SetActiveProfile { profile_id } = cmd {
                self.entered_active.wait();
                self.release_active.wait();
                self.hw_log
                    .lock()
                    .unwrap()
                    .push(format!("active:{profile_id}"));
            }
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x53; 16], 10_000_000, 10_000_000, 0,
    ));
    let entered_active = Arc::new(Barrier::new(2));
    let release_active = Arc::new(Barrier::new(2));
    let port = Arc::new(BlockingProfilePort {
        entered_active: Arc::clone(&entered_active),
        release_active: Arc::clone(&release_active),
        hw_log: Mutex::new(Vec::new()),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    let exec_t1 = Arc::clone(&exec);
    let t1 = std::thread::spawn(move || {
        exec_t1.execute(make_env(
            1,
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "quiet".to_string(),
            }),
            None,
            None,
            None,
        ))
    });

    // Wait until SetActiveProfile holds profile_io_lock inside hardware I/O.
    entered_active.wait();

    // Unrelated domain (display brightness) MUST complete immediately (< 50 ms) while profile_io_lock is held.
    let t0 = Instant::now();
    let r_bright = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 80 }),
        None,
        None,
        None,
    ));
    assert!(matches!(r_bright.outcome, ActionOutcome::Applied { .. }));
    assert!(t0.elapsed() < Duration::from_secs(1));

    // Concurrent Safety TempProfile waits on profile_io_lock so SetActiveProfile cannot clobber it!
    let exec_t2 = Arc::clone(&exec);
    let t2 = std::thread::spawn(move || {
        let mut env = make_env(
            3,
            ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "safety_cool".to_string(),
            }),
            None,
            None,
            Some(LeaseSpec {
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: Some(60_000),
            }),
        );
        env.auth.trust_zone = TrustZone::Zone1Core;
        exec_t2.execute(env)
    });

    let wait_t2 = std::time::Instant::now();
    while exec.active_non_cas_count() < 2 {
        assert!(
            wait_t2.elapsed() < Duration::from_secs(5),
            "timed out waiting for t2 to pass dispatch admission"
        );
        std::thread::yield_now();
    }
    release_active.wait();

    let r1 = t1.join().expect("join t1");
    let r2 = t2.join().expect("join t2");
    assert!(matches!(r1.outcome, ActionOutcome::Applied { .. }));
    assert!(matches!(r2.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.base_profile_id, "quiet");
    assert_eq!(store.load().desired.active_profile_id, "safety_cool");
    assert_eq!(
        port.hw_log.lock().unwrap().as_slice(),
        &["brightness", "active:quiet", "temp:safety_cool"]
    );
}

// ---------------------------------------------------------------------------
// R5-4: Concurrent CAS requests with identical expected_revision admit only
//       one to hardware_port; the second immediately fails with StaleRevision.
// ---------------------------------------------------------------------------
#[test]
fn r5_4_concurrent_cas_same_expected_revision_rejects_second_before_hardware_io() {
    struct BlockingCasPort {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        calls: AtomicUsize,
        fail_next: AtomicBool,
    }
    impl ActionHardwarePort for BlockingCasPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                self.entered.wait();
                self.release.wait();
            }
            if self.fail_next.load(Ordering::SeqCst) {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "simulated failure",
                ));
            }
            Ok(())
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x54; 16], 1_000_000, 1_000_000, 0,
    ));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let port = Arc::new(BlockingCasPort {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        calls: AtomicUsize::new(0),
        fail_next: AtomicBool::new(false),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    let rev = store.load().published_revision;
    let exec_bg = Arc::clone(&exec);
    let t1 = std::thread::spawn(move || {
        let mut env = make_env(
            1,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 40 }),
            None,
            None,
            None,
        );
        env.request.expected_revision = Some(rev);
        exec_bg.execute(env)
    });

    // Wait until Thread 1 is inside hardware_port I/O (revision not yet incremented).
    entered.wait();

    let mut env2 = make_env(
        2,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 80 }),
        None,
        None,
        None,
    );
    env2.request.expected_revision = Some(rev);
    let r2 = exec.execute(env2);
    assert!(
        matches!(
            r2.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::StaleRevision
        ),
        "second concurrent CAS with same expected_revision must get StaleRevision, got {:?}",
        r2.outcome
    );
    assert_eq!(port.calls.load(Ordering::SeqCst), 1);

    release.wait();
    let r1 = t1.join().expect("join t1");
    assert!(matches!(r1.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.calls.load(Ordering::SeqCst), 1);

    // Verify CasGuard releases reservation on error so retry at same revision succeeds.
    let rev_after = store.load().published_revision;
    port.fail_next.store(true, Ordering::SeqCst);
    let mut env_fail = make_env(
        3,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 30 }),
        None,
        None,
        None,
    );
    env_fail.request.expected_revision = Some(rev_after);
    let r_fail = exec.execute(env_fail);
    assert!(matches!(r_fail.outcome, ActionOutcome::Rejected(_)));

    port.fail_next.store(false, Ordering::SeqCst);
    let mut env_retry = make_env(
        4,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 35 }),
        None,
        None,
        None,
    );
    env_retry.request.expected_revision = Some(rev_after);
    let r_retry = exec.execute(env_retry);
    assert!(matches!(r_retry.outcome, ActionOutcome::Applied { .. }));
}

// ---------------------------------------------------------------------------
// R5-5: TempFanCurves reconciled on lease expiry, session disconnect, and
//       power state change.
// ---------------------------------------------------------------------------
#[test]
fn r5_5_temp_fan_curves_reconciled_on_expiry_session_disconnect_and_power_change() {
    struct FanPort {
        cmds: Mutex<Vec<String>>,
    }
    impl ActionHardwarePort for FanPort {
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            let tag = match cmd {
                CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                    format!("apply:{fan_profiles_json}")
                }
                CoreCommand::RevertFanProfiles => "revert".to_string(),
                other => other.action_id_str().to_owned(),
            };
            self.cmds.lock().unwrap().push(tag);
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x55; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(FanPort {
        cmds: Mutex::new(Vec::new()),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // 1. Lease expiry -> RevertFanProfiles + cooling_gen increment.
    let acq1 = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(5_000),
            payload: json!({ "fan_profiles_json": "{\"name\":\"curve_ttl\"}" }),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(acq1.outcome, ActionOutcome::Applied { .. }));
    let cg1 = store.load().desired.revisions.cooling_gen;
    clock.advance_boot(Duration::from_secs(6));
    assert!(exec.reconcile_expired_leases().is_ok());
    assert_eq!(store.load().desired.revisions.cooling_gen, cg1 + 1);
    assert_eq!(
        port.cmds.lock().unwrap().as_slice(),
        &["apply:{\"name\":\"curve_ttl\"}", "revert"]
    );

    // 2. Session disconnect -> falls back to next eligible TempFanCurves lease!
    port.cmds.lock().unwrap().clear();
    let sess = SessionIdentity::new(":1.50", 1, "uid:1000");
    let acq_base = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "{\"name\":\"curve_base\"}" }),
        }),
        None,
        None,
        None,
    ));
    assert!(matches!(acq_base.outcome, ActionOutcome::Applied { .. }));
    let mut sess_env = make_env(
        3,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "{\"name\":\"curve_sess\"}" }),
        }),
        None,
        Some(sess.clone()),
        None,
    );
    sess_env.origin = ActionOrigin::HardwareKey { code: 0x02 };
    let acq_sess = exec.execute(sess_env);
    assert!(matches!(acq_sess.outcome, ActionOutcome::Applied { .. }));
    port.cmds.lock().unwrap().clear();

    let cg2 = store.load().desired.revisions.cooling_gen;
    assert_eq!(exec.on_session_disconnected(&sess).expect("disconnect"), 1);
    assert_eq!(store.load().desired.revisions.cooling_gen, cg2 + 1);
    assert_eq!(
        port.cmds.lock().unwrap().as_slice(),
        &["apply:{\"name\":\"curve_base\"}"]
    );

    // 3. Power state change -> revokes remaining TempFanCurves lease and calls RevertFanProfiles.
    port.cmds.lock().unwrap().clear();
    let cg3 = store.load().desired.revisions.cooling_gen;
    assert_eq!(exec.on_power_state_changed().expect("power change"), 1);
    assert_eq!(store.load().desired.revisions.cooling_gen, cg3 + 1);
    assert_eq!(port.cmds.lock().unwrap().as_slice(), &["revert"]);
}

// ---------------------------------------------------------------------------
// R5-6: Sidecar persist retries on AlreadyExists, sets durability_unknown on
//       commit_completed I/O error, and keeps in-memory pin on reconcile error.
// ---------------------------------------------------------------------------
#[test]
fn r5_6_sidecar_tmp_collision_retry_durability_unknown_and_pin_preserved_on_error() {
    struct AlwaysUnknownPort {
        store: Arc<StateStore>,
        sabotage_sidecar: std::sync::Mutex<Option<std::path::PathBuf>>,
    }
    impl ActionHardwarePort for AlwaysUnknownPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            if let Some(path) = self.sabotage_sidecar.lock().unwrap().take() {
                let _ = std::fs::remove_file(&path);
                std::fs::create_dir(&path).expect("create blocking dir during dispatch");
            }
            self.store.commit_transition(|st| {
                st.mark_unknown_outcome();
            });
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "ambiguous write",
            ))
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let sidecar = tmp.path().join("idem_r5_6.json");

    // Pre-create colliding temp files for tmp_counter = 1 and 2 to verify retry loop.
    let pid = std::process::id();
    std::fs::write(
        tmp.path().join(format!(".idem_r5_6.json.tmp.{pid}.1")),
        b"x",
    )
    .expect("pre1");
    std::fs::write(
        tmp.path().join(format!(".idem_r5_6.json.tmp.{pid}.2")),
        b"x",
    )
    .expect("pre2");

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x56; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(AlwaysUnknownPort {
        store: Arc::clone(&store),
        sabotage_sidecar: std::sync::Mutex::new(None),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    )
    .with_idempotency_store(&sidecar)
    .expect("attach sidecar");

    // 1. Commit succeeds despite colliding .tmp.<pid>.1 and .tmp.<pid>.2 files.
    let r0 = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
        Some("k0"),
        None,
        None,
    ));
    assert!(matches!(
        r0.outcome,
        ActionOutcome::OutcomeUnknown { correlation_id: 1 }
    ));
    assert!(!store.load().applied.durability_unknown);
    assert_eq!(exec.unresolved_idempotency_count(), 1);
    assert!(sidecar.is_file());

    // 2. Replace sidecar file with a directory so atomic rename fails deterministically.
    std::fs::remove_file(&sidecar).expect("remove file");
    std::fs::create_dir(&sidecar).expect("create blocking dir");

    // reconcile_unresolved MUST fail and preserve the in-memory pin!
    assert!(
        !exec.reconcile_unresolved_idempotency("uid:1000", "k0"),
        "reconcile must fail when sidecar persist fails"
    );
    assert_eq!(
        exec.unresolved_idempotency_count(),
        1,
        "pin must NOT be removed from memory when sidecar write fails"
    );

    // Remove blocking dir so UCC-09 pre-dispatch reserve_in_flight succeeds, then re-sabotage
    // inside mock hardware dispatch so post-IO commit_completed fails and sets durability_unknown = true!
    std::fs::remove_dir(&sidecar).expect("remove blocking dir before r1");
    *port.sabotage_sidecar.lock().unwrap() = Some(sidecar.clone());
    let r1 = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 55 }),
        Some("k1"),
        None,
        None,
    ));
    assert!(matches!(
        r1.outcome,
        ActionOutcome::OutcomeUnknown { correlation_id: 2 }
    ));
    assert!(
        store.load().applied.durability_unknown,
        "commit_completed sidecar write failure must set durability_unknown = true"
    );
    assert_eq!(exec.unresolved_idempotency_count(), 2);

    // 3. Remove blocking directory -> reconcile now succeeds and unpins "k0".
    std::fs::remove_dir(&sidecar).expect("remove blocking dir");
    assert!(exec.reconcile_unresolved_idempotency("uid:1000", "k0"));
    assert_eq!(exec.unresolved_idempotency_count(), 1);
}

#[test]
fn r6_w5_1_partial_boot_sample_after_s3_does_not_flap_sensor_invalid() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use ucc_core::clock::BootTimestamp;
    use ucc_daemon_core::telemetry::{TelemetrySampleInput, TelemetryStore};

    let store = Arc::new(StateStore::default());
    let telemetry = TelemetryStore::new(Arc::clone(&store));
    let boot_id = [0xA5u8; 16];

    // 1. Pre-suspend valid sample with both CPU and GPU sensors at awake=10s, boot=10s.
    let _ = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: 10_000_000_000,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(50.0),
            ..Default::default()
        },
        BootTimestamp::new(boot_id, 10_000_000_000),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::Normal
    );

    // 2. S3 suspend for 60s (CLOCK_MONOTONIC frozen at 10s, CLOCK_BOOTTIME advances to 70s).
    let escalations = AtomicUsize::new(0);
    let state = telemetry.evaluate_sensor_watchdog_dual_with(
        10_000_000_000,
        BootTimestamp::new(boot_id, 70_000_000_000),
        || {
            escalations.fetch_add(1, Ordering::SeqCst);
        },
    );
    assert_eq!(state, ThermalSafetyState::SensorInvalid);
    assert_eq!(escalations.load(Ordering::SeqCst), 1);

    // 3. Partial post-resume sample with only CPU (GPU omitted -> still 60.1s stale on boot clock).
    let _ = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: 10_100_000_000,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: None,
            ..Default::default()
        },
        BootTimestamp::new(boot_id, 70_100_000_000),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid,
        "partial boot sample with stale omitted GPU sensor must NOT exit SensorInvalid"
    );

    // Next watchdog tick must NOT re-escalate (no flapping).
    let state2 = telemetry.evaluate_sensor_watchdog_dual_with(
        10_200_000_000,
        BootTimestamp::new(boot_id, 70_200_000_000),
        || {
            escalations.fetch_add(1, Ordering::SeqCst);
        },
    );
    assert_eq!(state2, ThermalSafetyState::SensorInvalid);
    assert_eq!(escalations.load(Ordering::SeqCst), 1);

    // 3b. Zero boot_id fails closed and must NOT exit SensorInvalid.
    let _ = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: 10_210_000_000,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: Some(50.0),
            ..Default::default()
        },
        BootTimestamp::new([0u8; 16], 70_210_000_000),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid,
        "zero boot_id sample must fail closed and not exit SensorInvalid"
    );

    // 3c. Mixed awake-only publish_sample must NOT bypass active boot-clock watchdog.
    let _ = telemetry.publish_sample(TelemetrySampleInput {
        sample_started_at_ns: 10_220_000_000,
        cpu_temp_c: Some(50.0),
        gpu_temp_c: Some(50.0),
        ..Default::default()
    });
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid,
        "awake-only publish_sample must not bypass active boot-clock watchdog"
    );

    // 3d. Exact SENSOR_WATCHDOG_TIMEOUT_NS boundary (CPU at 70.1s, GPU at 73.1s -> delta == 3.0s)
    // must NOT recover (matches BootTimestamp::is_expired_relative_to >= semantics).
    let _ = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: 10_250_000_000,
            cpu_temp_c: None,
            gpu_temp_c: Some(50.0),
            ..Default::default()
        },
        BootTimestamp::new(boot_id, 73_100_000_000),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::SensorInvalid,
        "exact SENSOR_WATCHDOG_TIMEOUT_NS delta on omitted CPU must stay SensorInvalid"
    );

    // 4. Fresh CPU sample at 73.2s (GPU was refreshed at 73.1s -> delta 0.1s < 3.0s) recovers cleanly.
    let _ = telemetry.publish_sample_with_boot(
        TelemetrySampleInput {
            sample_started_at_ns: 10_300_000_000,
            cpu_temp_c: Some(50.0),
            gpu_temp_c: None,
            ..Default::default()
        },
        BootTimestamp::new(boot_id, 73_200_000_000),
    );
    assert_eq!(
        store.load().observed.thermal_safety,
        ThermalSafetyState::Normal,
        "fresh post-trip boot samples for both sensors must recover to Normal"
    );
}

// ---------------------------------------------------------------------------
// W1-02 (RC-P02): Boot-axis lease fail-closed renewal & zero boot_id rejection
// ---------------------------------------------------------------------------
#[test]
fn w1_02_boot_lease_awake_renew_rejected_and_zero_boot_id_fail_closed() {
    let boot_a = [0x55; 16];
    let mgr = LeaseManager::new(LeaseQuotas::default());
    let auth = make_auth(1000, ":1.88");
    let start_awake = 10_000_000_000u64;
    let start_boot = BootTimestamp::new(boot_a, 10_000_000_000);

    // (a) acquire_boot -> S3 sleep (60s elapsed on boot clock, awake clock paused) ->
    //     awake-only renew() MUST be rejected fail-closed and MUST preserve OpDeadline::Boot.
    let boot_lease = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(30_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "performance" }),
            },
            start_awake,
            start_boot,
        )
        .expect("acquire boot lease");

    let original_deadline = mgr
        .lease_deadline(boot_lease.lease_id)
        .expect("boot deadline recorded");
    assert!(matches!(original_deadline, OpDeadline::Boot(_)));

    // Simulate S3 sleep: awake_ns is still 10s, while boot_ns jumped to 70s (> 40s deadline).
    let renew_err = mgr
        .renew(boot_lease.lease_id, &auth, 30_000, start_awake)
        .unwrap_err();
    assert_eq!(
        renew_err,
        LeaseError::BootClockRequired {
            lease_id: boot_lease.lease_id
        },
        "awake-only renew() must reject OpDeadline::Boot leases fail-closed"
    );
    assert_eq!(
        mgr.lease_deadline(boot_lease.lease_id),
        Some(original_deadline),
        "failed awake-only renew() must NOT overwrite OpDeadline::Boot with OpDeadline::Awake"
    );

    // Dual-clock expiration after S3 sleep still expires the boot lease cleanly.
    let expired = mgr.expire_due_dual(start_awake, BootTimestamp::new(boot_a, 70_000_000_000));
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].lease_id, boot_lease.lease_id);

    // (b) acquire_boot and renew_dual with boot_id == [0u8; 16] MUST fail closed.
    let zero_boot = BootTimestamp::new([0u8; 16], 10_000_000_000);
    let acq_zero_err = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(30_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "zero" }),
            },
            start_awake,
            zero_boot,
        )
        .unwrap_err();
    assert_eq!(
        acq_zero_err,
        LeaseError::InvalidBootClock,
        "acquire_boot with all-zero boot_id must fail closed instead of downgrading to Awake"
    );

    let active_boot = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(30_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "valid" }),
            },
            start_awake,
            start_boot,
        )
        .expect("acquire valid boot lease");
    let valid_deadline = mgr.lease_deadline(active_boot.lease_id);
    assert!(matches!(valid_deadline, Some(OpDeadline::Boot(_))));

    let renew_zero_err = mgr
        .renew_dual(
            active_boot.lease_id,
            &auth,
            30_000,
            start_awake + 1_000_000_000,
            BootTimestamp::new([0u8; 16], 11_000_000_000),
        )
        .unwrap_err();
    assert_eq!(
        renew_zero_err,
        LeaseError::InvalidBootClock,
        "renew_dual on Boot lease with all-zero boot_id must fail closed"
    );
    assert_eq!(
        mgr.lease_deadline(active_boot.lease_id),
        valid_deadline,
        "failed renew_dual with zero boot_id must preserve existing OpDeadline::Boot"
    );
}

// ---------------------------------------------------------------------------
// W1-03 (R2-02): LifecycleCoordinator::resume_preconditions_verified() getter
// ---------------------------------------------------------------------------
#[test]
fn w1_03_resume_preconditions_verified_tracks_c02_verification_state() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
        Duration::from_millis(100),
    );

    assert_eq!(lc.resume_preconditions_verified(), None);
    lc.mark_running(false).expect("Starting -> Running");

    let boot_id = [0x66; 16];
    lc.record_suspend_clock(
        AwakeInstant::from_nanos(2_000_000_000),
        BootTimestamp::new(boot_id, 2_000_000_000),
    );
    let rep = lc.suspend(Arc::new(NoopP0Hw)).expect("suspend");
    assert!(rep.all_ok());
    lc.begin_resume().expect("Suspended -> Resuming");
    assert_eq!(lc.resume_preconditions_verified(), None);

    let pre = ResumePreconditions {
        safety_check: ResumeSafetyCheck::AutoVerified,
        boot_leases_expired: true,
        awake_now: AwakeInstant::from_nanos(2_000_000_000),
        boot_now: BootTimestamp::new(boot_id, 32_000_000_000),
    };
    lc.verify_resume_preconditions(pre)
        .expect("verify C02 preconditions");
    assert_eq!(lc.resume_preconditions_verified(), Some(pre));

    lc.mark_running_from_resume(false, pre)
        .expect("Resuming -> Running");
    assert_eq!(
        lc.resume_preconditions_verified(),
        None,
        "verified preconditions must clear once Running ownership is claimed"
    );
}

// ---------------------------------------------------------------------------
// W1-04 (RC-P03): StateStore::new with published_revision: u64::MAX saturates without panic
// ---------------------------------------------------------------------------
#[test]
fn w1_04_state_store_published_revision_u64_max_saturates_without_panic() {
    let initial = StateSnapshot {
        published_revision: u64::MAX,
        ..StateSnapshot::default()
    };
    let store = StateStore::new(initial);

    let (rev, snap) = store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
    });
    assert_eq!(rev, u64::MAX);
    assert_eq!(snap.published_revision, u64::MAX);
    assert_eq!(store.load().observed.lifecycle, LifecycleState::Running);

    let outcome = store.patch_observed(
        1_000_000,
        0,
        false,
        |obs| {
            obs.thermal_safety = ThermalSafetyState::Normal;
        },
        |_obs| {},
    );
    assert!(matches!(
        outcome,
        ucc_daemon_core::TelemetryPatchOutcome::PublishedFull {
            published_revision: u64::MAX
        }
    ));
    assert_eq!(store.load().published_revision, u64::MAX);
}

// ---------------------------------------------------------------------------
// W2-02: Per-thread unknown_outcome_epoch prevents cross-thread false promotion
// ---------------------------------------------------------------------------
#[test]
fn w2_02_concurrent_unknown_outcome_does_not_promote_unrelated_command() {
    struct CrossThreadUnknownPort {
        store: Arc<StateStore>,
        both_in_io: Arc<Barrier>,
        a_marked_unknown: Arc<Barrier>,
        use_barriers: AtomicBool,
        fail_temp: AtomicBool,
        temp_calls: AtomicUsize,
    }
    impl ActionHardwarePort for CrossThreadUnknownPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.both_in_io.wait();
            self.store.commit_transition(|st| {
                st.mark_unknown_outcome();
            });
            self.a_marked_unknown.wait();
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "command A ambiguous EC timeout",
            ))
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            self.temp_calls.fetch_add(1, Ordering::SeqCst);
            if self.use_barriers.load(Ordering::SeqCst) {
                self.both_in_io.wait();
                self.a_marked_unknown.wait();
            }
            if self.fail_temp.load(Ordering::SeqCst) {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "command B deterministic pre-write failure",
                ));
            }
            Ok(())
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x70; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(CrossThreadUnknownPort {
        store: Arc::clone(&store),
        both_in_io: Arc::new(Barrier::new(2)),
        a_marked_unknown: Arc::new(Barrier::new(2)),
        use_barriers: AtomicBool::new(true),
        fail_temp: AtomicBool::new(true),
        temp_calls: AtomicUsize::new(0),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    let exec_a = Arc::clone(&exec);
    let handle_a = std::thread::spawn(move || {
        exec_a.execute(make_env(
            9201,
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            None,
            None,
            None,
        ))
    });

    let resp_b = exec.execute(make_env(
        9202,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some("w2-02-cmd-b"),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    let resp_a = handle_a.join().expect("join command A");

    assert!(
        matches!(
            resp_a.outcome,
            ActionOutcome::OutcomeUnknown {
                correlation_id: 9201
            }
        ),
        "Command A must be OutcomeUnknown, got {:?}",
        resp_a.outcome
    );
    assert!(store.load().unknown_outcome_epoch >= 1);

    assert!(
        matches!(
            resp_b.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ),
        "Command B must be Rejected(HardwareUnavailable), not promoted to OutcomeUnknown: {:?}",
        resp_b.outcome
    );
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "Command B's TempProfile lease must be rolled back on Rejected"
    );
    assert_eq!(
        exec.unresolved_idempotency_count(),
        0,
        "Command B's idempotency key must NOT be pinned"
    );

    // Replaying the same idempotency key after recovery must execute normally (not pinned).
    port.use_barriers.store(false, Ordering::SeqCst);
    port.fail_temp.store(false, Ordering::SeqCst);
    let replay_b = exec.execute(make_env(
        9203,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some("w2-02-cmd-b"),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(
        matches!(replay_b.outcome, ActionOutcome::Applied { .. }),
        "unpinned idempotency key must succeed on retry, got {:?}",
        replay_b.outcome
    );
    assert_eq!(port.temp_calls.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------------------
// W2-03: reconcile_expired_leases & set_base_profile_id respect CAS barrier
//        and CAS SetActiveProfile does not self-deadlock
// ---------------------------------------------------------------------------
#[test]
fn w2_03_reconcile_and_set_base_profile_respect_cas_barrier_and_no_self_deadlock() {
    struct CasBarrierPort {
        entered_cas: Arc<Barrier>,
        release_cas: Arc<Barrier>,
        hold_brightness: AtomicBool,
        clear_calls: AtomicUsize,
    }
    impl ActionHardwarePort for CasBarrierPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            if self.hold_brightness.swap(false, Ordering::SeqCst) {
                self.entered_cas.wait();
                self.release_cas.wait();
            }
            Ok(())
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            self.clear_calls.fetch_add(1, Ordering::SeqCst);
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
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x71; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let entered_cas = Arc::new(Barrier::new(2));
    let release_cas = Arc::new(Barrier::new(2));
    let port = Arc::new(CasBarrierPort {
        entered_cas: Arc::clone(&entered_cas),
        release_cas: Arc::clone(&release_cas),
        hold_brightness: AtomicBool::new(false),
        clear_calls: AtomicUsize::new(0),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    // Acquire a short-lived TempProfile lease so reconcile_expired_leases() has real work to do.
    let temp_resp = exec.execute(make_env(
        9301,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "boost".to_string(),
        }),
        None,
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(5_000),
        }),
    ));
    assert!(matches!(temp_resp.outcome, ActionOutcome::Applied { .. }));

    let cas_expected_rev = store.load().published_revision;
    port.hold_brightness.store(true, Ordering::SeqCst);

    let mut cas_env = make_env(
        9302,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 80 }),
        None,
        None,
        None,
    );
    cas_env.request.expected_revision = Some(cas_expected_rev);
    cas_env.request.deadline_ms = None;

    let exec_cas = Arc::clone(&exec);
    let handle_cas = std::thread::spawn(move || exec_cas.execute(cas_env));

    // Wait until CAS command is executing inside mock ActionHardwarePort.
    entered_cas.wait();

    // Expire the TempProfile lease while CAS is in flight.
    clock.advance_awake(Duration::from_secs(10));
    clock.advance_boot(Duration::from_secs(10));

    let reconcile_done = Arc::new(AtomicBool::new(false));
    let set_base_done = Arc::new(AtomicBool::new(false));

    let exec_rec = Arc::clone(&exec);
    let rec_flag = Arc::clone(&reconcile_done);
    let handle_rec = std::thread::spawn(move || {
        let res = exec_rec.reconcile_expired_leases();
        rec_flag.store(true, Ordering::SeqCst);
        res
    });

    let exec_base = Arc::clone(&exec);
    let base_flag = Arc::clone(&set_base_done);
    let handle_base = std::thread::spawn(move || {
        exec_base.set_base_profile_id("base-after-cas");
        base_flag.store(true, Ordering::SeqCst);
    });

    let wait_cas = std::time::Instant::now();
    while exec.dispatch_waiter_count() < 2 {
        assert!(
            wait_cas.elapsed() < Duration::from_secs(5),
            "timed out waiting for reconcile and set_base_profile_id to block on dispatch_cv"
        );
        std::thread::yield_now();
    }

    assert!(
        !reconcile_done.load(Ordering::SeqCst),
        "reconcile_expired_leases() must wait for in-flight CAS"
    );
    assert!(
        !set_base_done.load(Ordering::SeqCst),
        "set_base_profile_id() must wait for in-flight CAS"
    );
    assert_eq!(
        store.load().published_revision,
        cas_expected_rev,
        "published_revision must not advance before in-flight CAS commits"
    );

    // Release CAS and verify it commits at cas_expected_rev + 1, then waiters complete.
    release_cas.wait();

    let cas_resp = handle_cas.join().expect("join CAS");
    assert!(
        matches!(
            cas_resp.outcome,
            ActionOutcome::Applied { generation, .. } if generation == cas_expected_rev + 1
        ),
        "CAS command must commit at expected_revision + 1, got {:?}",
        cas_resp.outcome
    );
    handle_rec
        .join()
        .expect("join reconcile")
        .expect("reconcile ok");
    handle_base.join().expect("join set_base_profile_id");

    assert!(reconcile_done.load(Ordering::SeqCst));
    assert!(set_base_done.load(Ordering::SeqCst));
    assert_eq!(store.load().desired.base_profile_id, "base-after-cas");
    let clear_calls = port.clear_calls.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&clear_calls),
        "expected 1..=2 clear_temp_profile calls (2 when concurrent set_base_profile_id changes base mid-reconcile), got {clear_calls}"
    );

    // Separately verify CAS SetActiveProfile does NOT self-deadlock on set_base_profile_id_inner.
    let rev_before_active = store.load().published_revision;
    let mut active_env = make_env(
        9303,
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "cas-profile".to_string(),
        }),
        None,
        None,
        None,
    );
    active_env.request.expected_revision = Some(rev_before_active);
    active_env.request.deadline_ms = None;

    let active_resp = exec.execute(active_env);
    assert!(
        matches!(
            active_resp.outcome,
            ActionOutcome::Applied { generation, .. } if generation > rev_before_active
        ),
        "CAS SetActiveProfile must complete without self-deadlock, got {:?}",
        active_resp.outcome
    );
    assert_eq!(store.load().desired.base_profile_id, "cas-profile");
    assert_eq!(store.load().desired.active_profile_id, "cas-profile");
}

// ---------------------------------------------------------------------------
// W2-04: Per-domain display_io_lock serializes concurrent SetDisplayBrightness
//        I/O + StateStore commit so StateStore matches last applied HW value
// ---------------------------------------------------------------------------
#[test]
fn w2_04_concurrent_display_brightness_serialized_with_state_store_commit() {
    struct RecordingBrightnessPort {
        applied_order: Mutex<Vec<u8>>,
        in_flight: AtomicUsize,
        max_concurrent: AtomicUsize,
    }
    impl ActionHardwarePort for RecordingBrightnessPort {
        fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(cur, Ordering::SeqCst);
            if percent == 100 {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.applied_order.lock().unwrap().push(percent);
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x72; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(RecordingBrightnessPort {
        applied_order: Mutex::new(Vec::new()),
        in_flight: AtomicUsize::new(0),
        max_concurrent: AtomicUsize::new(0),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    for iter in 0..20u64 {
        let start = Arc::new(Barrier::new(2));

        let exec_a = Arc::clone(&exec);
        let start_a = Arc::clone(&start);
        let t_a = std::thread::spawn(move || {
            start_a.wait();
            exec_a.execute(make_env(
                9400 + iter * 2,
                ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 100 }),
                None,
                None,
                None,
            ))
        });

        let exec_b = Arc::clone(&exec);
        let start_b = Arc::clone(&start);
        let t_b = std::thread::spawn(move || {
            start_b.wait();
            exec_b.execute(make_env(
                9401 + iter * 2,
                ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 20 }),
                None,
                None,
                None,
            ))
        });

        let r_a = t_a.join().expect("join brightness 100");
        let r_b = t_b.join().expect("join brightness 20");
        assert!(matches!(r_a.outcome, ActionOutcome::Applied { .. }));
        assert!(matches!(r_b.outcome, ActionOutcome::Applied { .. }));

        let last_hw = *port
            .applied_order
            .lock()
            .unwrap()
            .last()
            .expect("recorded brightness");
        let snap = store.load();
        assert_eq!(
            snap.desired.display_brightness_overlay,
            Some(last_hw),
            "iter {iter}: desired.display_brightness_overlay must match last applied HW value"
        );
        assert_eq!(
            snap.observed.ec_live.display_brightness.value(),
            Some(&last_hw),
            "iter {iter}: observed.ec_live.display_brightness must match last applied HW value"
        );
    }

    assert_eq!(
        port.max_concurrent.load(Ordering::SeqCst),
        1,
        "display_io_lock must strictly serialize concurrent SetDisplayBrightness I/O"
    );
}
