// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Wave 5 F2 defects: W5-06, W5-07, W5-08, W5-09, and W5-15.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CasOutcome, CoreCommand, JournalEntry, LeasePriority,
    LeaseRequest, LeaseResource, LeaseScope, LeaseSpec, LifecycleState, OpId, PrivilegeLevel,
    ResourceKey, ResourceValue, SessionIdentity, TrustZone, TxOutcome, WriteState,
    CONTRACT_VERSION,
};
use ucc_core::clock::{BootTimestamp, DeterministicClock, MockDeterministicClock, OpDeadline};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, HardwareDomain, LeaseManager, PersistOutcome, ProfileTxEngine, StateStore,
    StepApplyOutcome, StepError, TransitionStatus, TxJournal, TxRequest, TxStep,
};

fn user_auth(uid: u32) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::unix_uid(uid, Some(format!(":1.{uid}"))),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn core_auth() -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::internal("core_safety"),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone1Core,
    }
}

fn make_env(
    correlation_id: u64,
    auth: AuthContext,
    payload: ActionPayload,
    lease: Option<LeaseSpec>,
) -> ActionEnvelope {
    ActionEnvelope {
        correlation_id,
        origin: ActionOrigin::Dbus {
            sender: ":1.42".to_string(),
            uid: 0,
        },
        auth,
        session: None,
        request: ActionRequest {
            schema_version: CONTRACT_VERSION,
            id: payload.action_id(),
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            lease,
            payload,
        },
    }
}

fn running_store() -> Arc<StateStore> {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
    });
    store
}

// ===========================================================================
// W5-06: TempProfile drift reconciled on on_session_disconnected and
// on_power_state_changed even when the expired lease was already pruned.
// ===========================================================================
#[test]
fn w5_06_temp_profile_drift_reconciled_on_session_disconnect_and_power_state_change() {
    #[derive(Default)]
    struct ProfileTrackingPort {
        applied: Mutex<Vec<String>>,
        cleared: AtomicUsize,
    }
    impl ActionHardwarePort for ProfileTrackingPort {
        fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
            self.applied
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(profile_id.to_owned());
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            self.cleared.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let store = running_store();
    let lease_mgr = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x22; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(ProfileTrackingPort::default());
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lease_mgr),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // (a) Acquire short-lived TempProfile lease, advance clock past TTL, silently prune it,
    // then call on_session_disconnected for an unrelated session (revoked == 0).
    let acq1 = exec.execute(make_env(
        1,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({ "profile_id": "boost" }),
        }),
        None,
    ));
    assert!(matches!(acq1.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "boost");

    clock.advance_awake(Duration::from_millis(2_000));
    let (_, active) = lease_mgr.active_leases_dual(clock.awake_now().as_nanos(), clock.boot_now());
    assert!(active.is_empty(), "lease should be silently pruned");
    assert_eq!(store.load().desired.active_profile_id, "boost");

    let unrelated = SessionIdentity {
        connection_id: "unrelated-conn".to_owned(),
        principal: "uid:9999".to_owned(),
        generation: 1,
    };
    let revoked = exec
        .on_session_disconnected(&unrelated)
        .expect("on_session_disconnected");
    assert_eq!(revoked, 0);
    assert_eq!(
        port.cleared.load(Ordering::Acquire),
        1,
        "on_session_disconnected must reconcile drifted TempProfile via needs_temp_profile_reconcile"
    );
    assert_eq!(store.load().desired.active_profile_id, "default");

    // (b) Same drift check for on_power_state_changed.
    let acq2 = exec.execute(make_env(
        2,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({ "profile_id": "gaming" }),
        }),
        None,
    ));
    assert!(matches!(acq2.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.active_profile_id, "gaming");

    clock.advance_awake(Duration::from_millis(2_000));
    let (_, active2) = lease_mgr.active_leases_dual(clock.awake_now().as_nanos(), clock.boot_now());
    assert!(active2.is_empty(), "second lease should be silently pruned");
    assert_eq!(store.load().desired.active_profile_id, "gaming");

    let pwr_revoked = exec
        .on_power_state_changed()
        .expect("on_power_state_changed");
    assert_eq!(pwr_revoked, 0);
    assert_eq!(
        port.cleared.load(Ordering::Acquire),
        2,
        "on_power_state_changed must reconcile drifted TempProfile via needs_temp_profile_reconcile"
    );
    assert_eq!(store.load().desired.active_profile_id, "default");
}

// ===========================================================================
// W5-07: Zero boot_id during Awake lease operations must NOT prune active
// OpDeadline::Boot leases.
// ===========================================================================
#[test]
fn w5_07_zero_boot_id_on_awake_ops_preserves_active_boot_leases() {
    let mgr = LeaseManager::default();
    let boot_id = [0xAA; 16];
    let start_awake = 5_000_000_000u64;
    let start_boot = BootTimestamp::new(boot_id, 5_000_000_000);
    let zero_boot = BootTimestamp::new([0u8; 16], 6_000_000_000);

    let auth_a = user_auth(1001);
    let auth_b = user_auth(1002);

    let boot_lease = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth_a.principal.clone(),
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "boot_active" }),
            },
            start_awake,
            start_boot,
        )
        .expect("acquire boot lease");
    assert!(matches!(
        mgr.lease_deadline(boot_lease.lease_id),
        Some(OpDeadline::Boot(_))
    ));

    // Acquire an Awake lease while passing a zero boot_id.
    let (awake_lease, _) = mgr
        .acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth_b.principal.clone(),
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "fan_profiles_json": "[]" }),
            },
            start_awake + 1_000_000_000,
            zero_boot,
            false,
        )
        .expect("acquire awake lease with zero boot_id");

    // Active Boot lease must still be alive.
    let eff_boot = mgr.effective_lease_dual(
        &LeaseResource::TempProfile,
        start_awake + 1_000_000_000,
        start_boot,
    );
    assert_eq!(
        eff_boot.as_ref().map(|h| h.lease_id),
        Some(boot_lease.lease_id),
        "acquire_with_deadline(use_boot_clock=false) with zero boot_id must not prune Boot leases"
    );

    // Renew the Awake lease while passing a zero boot_id.
    let renewed = mgr
        .renew_dual(
            awake_lease.lease_id,
            &auth_b,
            60_000,
            start_awake + 2_000_000_000,
            zero_boot,
        )
        .expect("renew_dual awake lease with zero boot_id");
    assert_eq!(renewed.lease_id, awake_lease.lease_id);

    // Boot lease must STILL be alive after renew_dual and dual queries with zero_boot.
    assert!(mgr
        .expire_due_dual(start_awake + 2_000_000_000, zero_boot)
        .is_empty());
    let (_, active) = mgr.active_leases_dual(start_awake + 2_000_000_000, zero_boot);
    assert_eq!(active.len(), 2);
    assert!(active.iter().any(|h| h.lease_id == boot_lease.lease_id));
}

// ===========================================================================
// W5-08: Acquiring or releasing a shadowed (non-effective) TempFanCurves lease
// must not issue redundant hardware I/O.
// ===========================================================================
#[test]
fn w5_08_temp_fan_non_effective_acquire_and_release_skip_redundant_io() {
    #[derive(Default)]
    struct FanCountPort {
        apply_count: AtomicUsize,
        revert_count: AtomicUsize,
    }
    impl ActionHardwarePort for FanCountPort {
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            match cmd {
                CoreCommand::ApplyFanProfiles { .. } => {
                    self.apply_count.fetch_add(1, Ordering::AcqRel);
                }
                CoreCommand::RevertFanProfiles => {
                    self.revert_count.fetch_add(1, Ordering::AcqRel);
                }
                _ => {}
            }
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x33; 16],
        1_000_000_000,
        1_000_000_000,
        0,
    ));
    let port = Arc::new(FanCountPort::default());
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // 1. Acquire high-priority Safety TempFanCurves lease -> triggers ApplyFanProfiles (count = 1).
    let r_high = exec.execute(make_env(
        1,
        core_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
            payload: json!({ "fan_profiles_json": "{\"fan\":\"safety\"}" }),
        }),
        None,
    ));
    let high_id = match r_high.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().expect("high lease_id"),
        other => panic!("expected Applied, got {other:?}"),
    };
    assert_eq!(port.apply_count.load(Ordering::Acquire), 1);

    // 2. Acquire lower-priority User TempFanCurves lease -> shadowed by Safety -> NO extra I/O!
    let r_low = exec.execute(make_env(
        2,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
            payload: json!({ "fan_profiles_json": "{\"fan\":\"user\"}" }),
        }),
        None,
    ));
    let low_id = match r_low.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().expect("low lease_id"),
        other => panic!("expected Applied, got {other:?}"),
    };
    assert_eq!(
        port.apply_count.load(Ordering::Acquire),
        1,
        "acquiring a shadowed TempFanCurves lease must not trigger redundant ApplyFanProfiles I/O"
    );

    // 3. Release shadowed User lease -> Safety is still effective -> NO extra I/O!
    let r_rel_low = exec.execute(make_env(
        3,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: low_id }),
        None,
    ));
    assert!(matches!(r_rel_low.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        port.apply_count.load(Ordering::Acquire),
        1,
        "releasing a shadowed TempFanCurves lease must not trigger redundant ApplyFanProfiles I/O"
    );
    assert_eq!(port.revert_count.load(Ordering::Acquire), 0);

    // 4. Release Safety lease -> effective becomes None -> triggers RevertFanProfiles (count = 1).
    let r_rel_high = exec.execute(make_env(
        4,
        core_auth(),
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: high_id }),
        None,
    ));
    assert!(matches!(r_rel_high.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.revert_count.load(Ordering::Acquire), 1);
}

// ===========================================================================
// W5-09: reconcile_temp_fan_curves_io re-reads clock under fan_curves_io_lock
// and loops when effective TempFanCurves lease changes during hardware I/O.
// ===========================================================================
#[test]
fn w5_09_reconcile_temp_fan_curves_rechecks_clock_and_loops_on_concurrent_change() {
    struct ClockAdvancingFanPort {
        clock: Arc<MockDeterministicClock>,
        ops: Mutex<Vec<String>>,
    }
    impl ActionHardwarePort for ClockAdvancingFanPort {
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            match cmd {
                CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                    self.ops
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(format!("apply:{fan_profiles_json}"));
                    // Simulate lease B expiring while ApplyFanProfiles(B) is in-flight!
                    if fan_profiles_json.contains("user_b") {
                        self.clock.advance_awake(Duration::from_millis(1_000));
                    }
                }
                CoreCommand::RevertFanProfiles => {
                    self.ops
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push("revert".to_owned());
                }
                _ => {}
            }
            Ok(json!({ "ok": true }))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x44; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(ClockAdvancingFanPort {
        clock: Arc::clone(&clock),
        ops: Mutex::new(Vec::new()),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // Acquire Safety lease A (TTL = 1000ms) and User lease B (TTL = 2000ms).
    let r_a = exec.execute(make_env(
        1,
        core_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({ "fan_profiles_json": "{\"fan\":\"safety_a\"}" }),
        }),
        None,
    ));
    assert!(matches!(r_a.outcome, ActionOutcome::Applied { .. }));

    let r_b = exec.execute(make_env(
        2,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(2_000),
            payload: json!({ "fan_profiles_json": "{\"fan\":\"user_b\"}" }),
        }),
        None,
    ));
    assert!(matches!(r_b.outcome, ActionOutcome::Applied { .. }));

    // Advance to t = +1500ms: A expired, B is effective.
    // During reconcile pass 1, ApplyFanProfiles(user_b) advances clock to +2500ms so B also expires.
    // Pass 2 must detect the change and issue RevertFanProfiles, converging in one reconcile call.
    clock.advance_awake(Duration::from_millis(1_500));
    exec.reconcile_expired_leases()
        .expect("reconcile_expired_leases");

    let ops = port.ops.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        ops,
        vec![
            "apply:{\"fan\":\"safety_a\"}".to_owned(),
            "apply:{\"fan\":\"user_b\"}".to_owned(),
            "revert".to_owned(),
        ],
        "reconcile_temp_fan_curves_io must loop and revert after B expires during pass 1 I/O"
    );
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    // Calling reconcile_expired_leases again must perform 0 additional I/O.
    exec.reconcile_expired_leases()
        .expect("reconcile_expired_leases no-op");
    assert_eq!(
        port.ops.lock().unwrap_or_else(|e| e.into_inner()).len(),
        3,
        "already-converged TempFanCurves state must not perform redundant I/O"
    );
}

// ===========================================================================
// W5-15: ProfileTxEngine tracks unresolved_resources from replay_and_recover
// and only clears durability_unknown / mode_reapply_pending once all
// unresolved resources have been ConfirmedApplied in Durable transactions.
// ===========================================================================
#[test]
fn w5_15_unresolved_resources_gate_clearing_durability_unknown_and_mode_reapply_pending() {
    struct OkStep {
        key: &'static str,
        val: u64,
    }
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.key)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(self.val)
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(self.val),
            })
        }
        fn verify_readback(&self, _target: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _baseline: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ucc_w5_15_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let journal_path = dir.join("tx_journal.jsonl");

    // Seed journal with an unresolved transaction touching BOTH res_a and res_b.
    let seed_journal = TxJournal::new(&journal_path);
    seed_journal
        .append_durable_batch(
            1,
            &[
                JournalEntry {
                    op_id: OpId(1),
                    resource: ResourceKey::new("res_a"),
                    expected_resource_rev: 0,
                    baseline_value: ResourceValue::U64(0),
                    target_value: ResourceValue::U64(10),
                    state: WriteState::ConfirmedApplied,
                },
                JournalEntry {
                    op_id: OpId(2),
                    resource: ResourceKey::new("res_b"),
                    expected_resource_rev: 0,
                    baseline_value: ResourceValue::U64(0),
                    target_value: ResourceValue::U64(20),
                    state: WriteState::OutcomeUnknown,
                },
            ],
        )
        .expect("seed unresolved journal");

    let store = running_store();
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::new(TxJournal::new(&journal_path)));
    assert!(store.load().applied.durability_unknown);
    assert!(store.load().applied.mode_reapply_pending);

    // Tx 1: Durable commit covering ONLY res_a -> res_b is still unresolved, so flags MUST stay true.
    let rep_a = engine.execute(
        TxRequest {
            generation: 1,
            target_profile_id: "p1".to_owned(),
            expected_resource_rev: 0,
            now_awake_ns: 1_000_000,
            software_only: false,
            read_only_preview: false,
            steps: vec![Box::new(OkStep {
                key: "res_a",
                val: 11,
            })],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_a.outcome, TxOutcome::Committed);
    assert!(
        rep_a.durability_unknown,
        "durability_unknown must remain true while res_b is still unresolved"
    );
    assert!(
        rep_a.mode_reapply_pending,
        "mode_reapply_pending must remain true while res_b is still unresolved"
    );
    assert!(store.load().applied.durability_unknown);
    assert!(store.load().applied.mode_reapply_pending);

    // Tx 2: Durable commit covering res_b -> all unresolved resources cleared -> flags become false.
    let rep_b = engine.execute(
        TxRequest {
            generation: 2,
            target_profile_id: "p2".to_owned(),
            expected_resource_rev: 0,
            now_awake_ns: 2_000_000,
            software_only: false,
            read_only_preview: false,
            steps: vec![Box::new(OkStep {
                key: "res_b",
                val: 22,
            })],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep_b.outcome, TxOutcome::Committed);
    assert!(
        !rep_b.durability_unknown,
        "durability_unknown must clear once all unresolved resources are ConfirmedApplied"
    );
    assert!(
        !rep_b.mode_reapply_pending,
        "mode_reapply_pending must clear once all unresolved resources are ConfirmedApplied"
    );
    assert!(!store.load().applied.durability_unknown);
    assert!(!store.load().applied.mode_reapply_pending);
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    let _ = std::fs::remove_dir_all(&dir);
}
