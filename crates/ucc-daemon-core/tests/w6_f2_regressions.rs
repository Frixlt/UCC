// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Wave 6 F2 defects: W6-09, W6-10, and W6-11.

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeasePriority, LeaseRequest,
    LeaseResource, LeaseScope, LeaseSpec, LifecycleState, PrivilegeLevel, SessionIdentity,
    TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{BootTimestamp, DeterministicClock, MockDeterministicClock, OpDeadline};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, LeaseError, LeaseManager, StateStore,
};

fn user_auth(uid: u32) -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::unix_uid(uid, Some(format!(":1.{uid}"))),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn admin_auth() -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::unix_uid(0, Some(":1.0".to_owned())),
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

const VALID_FAN_CURVE_A: &str = r#"{"tableCPU":[{"temp":40,"speed":30},{"temp":80,"speed":85}],"tableGPU":[{"temp":40,"speed":30},{"temp":80,"speed":85}]}"#;
const VALID_FAN_CURVE_B: &str = r#"{"tableCPU":[{"temp":40,"speed":40},{"temp":80,"speed":95}],"tableGPU":[{"temp":40,"speed":40},{"temp":80,"speed":95}]}"#;

// ===========================================================================
// W6-09: Direct ApplyFanProfiles / RevertFanProfiles respect active
// TempFanCurves leases and reset applied_temp_fan_lease on success.
// ===========================================================================
#[test]
fn w6_09_direct_fan_commands_blocked_by_active_lease_and_reset_applied_key_after_expiry() {
    #[derive(Default)]
    struct FanTrackingPort {
        ops: Mutex<Vec<String>>,
        fail_next: AtomicBool,
    }

    impl ActionHardwarePort for FanTrackingPort {
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "injected fan error",
                ));
            }
            match cmd {
                CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
                    self.ops
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(format!("apply:{fan_profiles_json}"));
                    Ok(json!({ "applied": true }))
                }
                CoreCommand::RevertFanProfiles => {
                    self.ops
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push("revert".to_owned());
                    Ok(json!({ "reverted": true }))
                }
                _ => Ok(json!({})),
            }
        }
    }

    let store = running_store();
    let lease_mgr = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x69; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(FanTrackingPort::default());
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

    // 1. Acquire active TempFanCurves lease (TTL 1_000ms) -> applies curve A.
    let acq = exec.execute(make_env(
        1,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.ops.lock().unwrap().len(), 1);

    // 2. Direct ApplyFanProfiles while lease is active MUST be rejected without hardware I/O.
    let direct_apply = exec.execute(make_env(
        2,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::ApplyFanProfiles {
            fan_profiles_json: VALID_FAN_CURVE_B.to_owned(),
        }),
        None,
    ));
    match direct_apply.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::SafetyRejected);
            assert!(err.retryable);
        }
        other => panic!("expected Rejected(SafetyRejected), got {other:?}"),
    }

    // 3. Direct RevertFanProfiles while lease is active MUST also be rejected without hardware I/O.
    let direct_revert = exec.execute(make_env(
        3,
        core_auth(),
        ActionPayload::Core(CoreCommand::RevertFanProfiles),
        None,
    ));
    match direct_revert.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::SafetyRejected);
            assert!(err.retryable);
        }
        other => panic!("expected Rejected(SafetyRejected), got {other:?}"),
    }
    assert_eq!(
        port.ops.lock().unwrap().len(),
        1,
        "blocked direct fan commands must not touch hardware"
    );

    // 4. Advance clock past lease TTL WITHOUT calling reconcile_expired_leases().
    //    Inject a failure on direct ApplyFanProfiles: applied_temp_fan_lease must NOT be cleared.
    clock.advance_awake(Duration::from_millis(2_000));
    port.fail_next.store(true, Ordering::Release);
    let failed_apply = exec.execute(make_env(
        4,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::ApplyFanProfiles {
            fan_profiles_json: VALID_FAN_CURVE_B.to_owned(),
        }),
        None,
    ));
    assert!(matches!(failed_apply.outcome, ActionOutcome::Rejected(_)));

    // 5. Now direct ApplyFanProfiles succeeds -> applies curve B AND clears applied_temp_fan_lease.
    let ok_apply = exec.execute(make_env(
        5,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::ApplyFanProfiles {
            fan_profiles_json: VALID_FAN_CURVE_B.to_owned(),
        }),
        None,
    ));
    assert!(matches!(ok_apply.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(port.ops.lock().unwrap().len(), 2);

    // 6. Subsequent reconcile_expired_leases() MUST NOT issue a stale RevertFanProfiles that
    //    would clobber the directly applied fan profiles.
    let expired = exec
        .reconcile_expired_leases()
        .expect("reconcile_expired_leases");
    assert_eq!(expired, None);
    assert_eq!(
        port.ops.lock().unwrap().as_slice(),
        &[
            format!("apply:{VALID_FAN_CURVE_A}"),
            format!("apply:{VALID_FAN_CURVE_B}"),
        ],
        "reconcile after direct ApplyFanProfiles must not issue stale RevertFanProfiles"
    );

    // 7. Re-acquire, expire, run direct RevertFanProfiles -> clears applied_temp_fan_lease so
    //    subsequent reconcile_expired_leases() does NOT issue a duplicate RevertFanProfiles.
    let acq2 = exec.execute(make_env(
        6,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    ));
    assert!(matches!(acq2.outcome, ActionOutcome::Applied { .. }));
    clock.advance_awake(Duration::from_millis(2_000));

    let ok_revert = exec.execute(make_env(
        7,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::RevertFanProfiles),
        None,
    ));
    assert!(matches!(ok_revert.outcome, ActionOutcome::Applied { .. }));
    exec.reconcile_expired_leases()
        .expect("reconcile after direct revert");
    {
        let ops = port.ops.lock().unwrap();
        assert_eq!(
            ops.iter().filter(|op| op.as_str() == "revert").count(),
            1,
            "reconcile must not issue duplicate RevertFanProfiles after direct RevertFanProfiles: {ops:?}"
        );
    }

    // 8. Re-acquire, expire, inject failure on direct ApplyFanProfiles, then immediately run
    //    reconcile_expired_leases() -> MUST still issue RevertFanProfiles, proving that a failed
    //    direct ApplyFanProfiles does NOT clear applied_temp_fan_lease.
    let acq3 = exec.execute(make_env(
        8,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(1_000),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    ));
    assert!(matches!(acq3.outcome, ActionOutcome::Applied { .. }));
    clock.advance_awake(Duration::from_millis(2_000));
    port.fail_next.store(true, Ordering::Release);
    let failed_apply2 = exec.execute(make_env(
        9,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::ApplyFanProfiles {
            fan_profiles_json: VALID_FAN_CURVE_B.to_owned(),
        }),
        None,
    ));
    assert!(matches!(failed_apply2.outcome, ActionOutcome::Rejected(_)));
    exec.reconcile_expired_leases()
        .expect("reconcile after failed direct ApplyFanProfiles");
    let ops = port.ops.lock().unwrap();
    assert_eq!(
        ops.iter().filter(|op| op.as_str() == "revert").count(),
        2,
        "failed direct ApplyFanProfiles must not clear applied_temp_fan_lease before reconcile: {ops:?}"
    );
}

// ===========================================================================
// W6-10: LeaseManager::revoke_matching_dual prunes expired Boot+Awake leases,
// respects zero boot_id, and enforces owner / admin / Zone1Core auth rules.
// ===========================================================================
#[test]
fn w6_10_revoke_matching_dual_prunes_boot_leases_and_enforces_auth() {
    let mgr = LeaseManager::default();
    let boot_id = [0x10; 16];
    let t0_awake = 5_000_000_000u64;
    let t0_boot = BootTimestamp::new(boot_id, 5_000_000_000);

    // Acquire a Boot-clock lease for uid 1000 (TTL 1_000ms).
    let boot_expiring = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: user_auth(1000).principal,
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "tag": "expiring_boot" }),
            },
            t0_awake,
            t0_boot,
        )
        .expect("acquire boot_expiring");

    // Acquire a longer Boot-clock lease for uid 1000 (TTL 10_000ms).
    let boot_live = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: user_auth(1000).principal,
                session: None,
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "tag": "live_boot" }),
            },
            t0_awake,
            t0_boot,
        )
        .expect("acquire boot_live");

    // Acquire a Safety lease (Zone1Core).
    let safety_lease = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::Custom("thermal_guard".to_owned()),
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core_auth().principal,
                session: None,
                ttl_ms: Some(10_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "tag": "safety" }),
            },
            t0_awake,
            t0_boot,
        )
        .expect("acquire safety");

    // 1. Simulate S3 sleep: awake clock barely moved (+100ms), boot clock moved +2_000ms.
    //    Non-owner (uid 2000) calls revoke_matching_dual -> prunes expired boot_expiring,
    //    revokes 0 leases because uid 2000 is not owner/admin.
    let after_sleep_awake = t0_awake + 100_000_000;
    let after_sleep_boot = BootTimestamp::new(boot_id, t0_boot.boot_ns + 2_000_000_000);
    let rev_unauth = mgr.revoke_matching_dual(
        &user_auth(2000),
        after_sleep_awake,
        after_sleep_boot,
        |_| true,
    );
    assert_eq!(rev_unauth, 0);
    assert!(
        mgr.lease_deadline(boot_expiring.lease_id).is_none(),
        "expired Boot lease must be pruned before matching"
    );
    assert!(mgr.lease_deadline(boot_live.lease_id).is_some());

    // 2. Calling revoke_matching_dual with zero boot_id must NOT falsely prune boot_live.
    let zero_boot = BootTimestamp::new([0u8; 16], u64::MAX);
    let rev_zero =
        mgr.revoke_matching_dual(&user_auth(1000), after_sleep_awake, zero_boot, |_| false);
    assert_eq!(rev_zero, 0);
    assert!(mgr.lease_deadline(boot_live.lease_id).is_some());

    // 3. Privileged admin (Zone3 root) can revoke uid 1000's User lease, but NOT Safety lease.
    let rev_admin =
        mgr.revoke_matching_dual(&admin_auth(), after_sleep_awake, after_sleep_boot, |_| true);
    assert_eq!(rev_admin, 1, "admin must revoke only non-Safety lease");
    assert!(mgr.lease_deadline(boot_live.lease_id).is_none());
    assert!(
        mgr.lease_deadline(safety_lease.lease_id).is_some(),
        "Safety lease must survive non-Zone1Core admin revocation"
    );

    // 4. Zone1Core can revoke the Safety lease.
    let rev_core =
        mgr.revoke_matching_dual(&core_auth(), after_sleep_awake, after_sleep_boot, |h| {
            h.lease_id == safety_lease.lease_id
        });
    assert_eq!(rev_core, 1);
    assert!(mgr.is_empty());
}

// ===========================================================================
// W6-11: LeaseManager::renew_dual computes boot expiry only for Boot leases,
// avoiding false InvalidTtl on Awake leases when now_boot.boot_ns is large.
// ===========================================================================
#[test]
fn w6_11_renew_dual_awake_lease_does_not_overflow_on_large_boot_ns() {
    let mgr = LeaseManager::default();
    let boot_id = [0xBB; 16];
    let t0_awake = 1_000_000_000u64;
    let t0_boot = BootTimestamp::new(boot_id, 1_000_000_000);

    // Acquire an Awake-clock lease (use_boot_clock = false).
    let (awake_lease, _) = mgr
        .acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: user_auth(1000).principal,
                session: None,
                ttl_ms: Some(5_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "rank": 1 }),
            },
            t0_awake,
            t0_boot,
            false,
        )
        .expect("acquire awake lease");

    // Renew with huge now_boot.boot_ns (would overflow boot_ns + ttl_ns).
    let huge_boot = BootTimestamp::new(boot_id, u64::MAX - 10);
    let renewed = mgr
        .renew_dual(
            awake_lease.lease_id,
            &user_auth(1000),
            10_000,
            t0_awake + 1_000_000_000,
            huge_boot,
        )
        .expect("W6-11: renewing Awake lease must not fail due to boot_ns overflow");
    assert_eq!(
        renewed.expires_at_awake_ns,
        Some(t0_awake + 1_000_000_000 + 10_000 * 1_000_000)
    );
    assert!(matches!(
        mgr.lease_deadline(awake_lease.lease_id),
        Some(OpDeadline::Awake(_))
    ));

    // Conversely, renewing a Boot-clock lease with overflowing now_boot.boot_ns MUST still
    // return InvalidTtl AND must not mutate the existing lease deadline.
    let near_max_boot = BootTimestamp::new(boot_id, u64::MAX - 2_000_000_000);
    let boot_lease = mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::PowerInhibit,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: user_auth(1000).principal,
                session: None,
                ttl_ms: Some(1_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "rank": 2 }),
            },
            t0_awake,
            near_max_boot,
        )
        .expect("acquire boot lease");
    let orig_deadline = mgr.lease_deadline(boot_lease.lease_id);
    let err = mgr
        .renew_dual(
            boot_lease.lease_id,
            &user_auth(1000),
            10_000,
            t0_awake + 500_000_000,
            BootTimestamp::new(boot_id, u64::MAX - 1_500_000_000),
        )
        .expect_err("Boot lease renewal with boot_ns overflow must fail");
    assert!(matches!(err, LeaseError::InvalidTtl { .. }));
    assert_eq!(
        mgr.lease_deadline(boot_lease.lease_id),
        orig_deadline,
        "failed Boot renewal must leave deadline unchanged"
    );
}

// ===========================================================================
// W7-01: StaleRev reconcile_with_winner failure persists CompensationUnknown
// (not premature Compensated), keeping resource in unresolved_resources until
// a subsequent durable Committed tx covers it.
// ===========================================================================
#[test]
fn w7_01_stale_rev_reconcile_failure_keeps_resource_unresolved_until_reapplied() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome, WriteState};
    use ucc_daemon_core::{
        HardwareDomain, PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxJournal,
        TxRequest, TxStep,
    };

    struct StaleReconcileFailStep {
        key: &'static str,
    }
    impl TxStep for StaleReconcileFailStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.key)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(1))
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(2)
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(2),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::StaleRev { actual_rev: 3 }
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Err(StepError::ApplyError("ec reconcile failed".to_string()))
        }
    }
    struct FailSecondStep;
    impl TxStep for FailSecondStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("cpu:governor")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(1)
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Err(StepError::ApplyError("apply fail".to_string()))
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }
    struct OkStep {
        key: &'static str,
    }
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new(self.key)
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(1))
        }
        fn planned_target(&self) -> ResourceValue {
            ResourceValue::U64(3)
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(3),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let journal_path = tmp_dir.path().join("tx.journal");
    let store = running_store();
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::new(TxJournal::new(&journal_path)));

    let report = engine.execute(
        TxRequest {
            generation: 1,
            target_profile_id: "perf".to_string(),
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            software_only: false,
            read_only_preview: false,
            steps: vec![
                Box::new(StaleReconcileFailStep { key: "ec:tdp" }),
                Box::new(FailSecondStep),
            ],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(report.outcome, TxOutcome::Unknown);
    assert_eq!(report.entries[0].state, WriteState::CompensationUnknown);

    // Replay from disk: tx must be unresolved on disk.
    let replayed_journal = TxJournal::new(&journal_path);
    let replay_rep = replayed_journal.replay_and_recover().expect("replay");
    assert_eq!(replay_rep.unresolved_tx_ids.len(), 1);

    // Restart engine on the same journal: applying an UNRELATED resource must NOT clear flags.
    let store2 = running_store();
    let engine2 =
        ProfileTxEngine::new(Arc::clone(&store2), Arc::new(TxJournal::new(&journal_path)));
    assert!(store2.load().applied.mode_reapply_pending);
    let _ = engine2.execute(
        TxRequest {
            generation: 2,
            target_profile_id: "quiet".to_string(),
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            software_only: false,
            read_only_preview: false,
            steps: vec![Box::new(OkStep { key: "ec:other" })],
        },
        || PersistOutcome::Durable,
    );
    assert!(
        store2.load().applied.mode_reapply_pending,
        "unrelated resource must not clear mode_reapply_pending"
    );

    // Applying the unresolved resource ("ec:tdp") durably clears both in-memory and on-disk state.
    let _ = engine2.execute(
        TxRequest {
            generation: 3,
            target_profile_id: "balanced".to_string(),
            expected_resource_rev: 0,
            now_awake_ns: 3_000,
            software_only: false,
            read_only_preview: false,
            steps: vec![Box::new(OkStep { key: "ec:tdp" })],
        },
        || PersistOutcome::Durable,
    );
    assert!(!store2.load().applied.mode_reapply_pending);
    let final_journal = TxJournal::new(&journal_path);
    let final_rep = final_journal.replay_and_recover().expect("final replay");
    assert!(
        final_rep.unresolved_tx_ids.is_empty(),
        "expected resolved tx, got {:?}",
        final_rep.unresolved_tx_ids
    );

    drop(tmp_dir);
}

// ===========================================================================
// W7-04: finish_temp_profile_acquire returns post-reconciliation generation
// and effective_profile_id when lease expires mid-I/O.
// ===========================================================================
#[test]
fn w7_04_finish_temp_profile_acquire_reports_post_reconcile_generation_and_profile() {
    struct AdvanceClockOnApplyPort {
        clock: Arc<MockDeterministicClock>,
    }
    impl ActionHardwarePort for AdvanceClockOnApplyPort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            // Expire the 500ms lease while hardware I/O is in flight.
            self.clock.advance_awake(std::time::Duration::from_secs(1));
            self.clock.advance_boot(std::time::Duration::from_secs(1));
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            Ok(())
        }
    }

    let store = running_store();
    let lease_mgr = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x74; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(AdvanceClockOnApplyPort {
        clock: Arc::clone(&clock),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lease_mgr),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        port,
    );

    let resp = exec.execute(make_env(
        704,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
        }),
    ));

    let post_snap = store.load();
    assert_eq!(post_snap.desired.active_profile_id, "default");
    match resp.outcome {
        ActionOutcome::Applied { generation, data } => {
            assert_eq!(generation, post_snap.published_revision);
            assert_eq!(data["effective_profile_id"], "default");
        }
        other => panic!("expected Applied with post-reconcile state, got {other:?}"),
    }
}

// ===========================================================================
// W8-01: Failed post-I/O TempProfile reconciliation returns PartiallyApplied
// (not Applied), and SetActiveProfile returns post-reconcile generation/profile.
// ===========================================================================
#[test]
fn w8_01_temp_profile_reconcile_failure_returns_partially_applied_and_fresh_data() {
    struct FailReconcilePort {
        clock: Arc<MockDeterministicClock>,
        fail_clear: std::sync::atomic::AtomicBool,
    }
    impl ActionHardwarePort for FailReconcilePort {
        fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            self.clock.advance_awake(std::time::Duration::from_secs(2));
            self.clock.advance_boot(std::time::Duration::from_secs(2));
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            if self.fail_clear.load(std::sync::atomic::Ordering::SeqCst) {
                Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "simulated clear_temp_profile failure during reconcile",
                ))
            } else {
                Ok(())
            }
        }
    }

    let store = running_store();
    let _ = store.commit_transition(|st| {
        *st.transition_status = ucc_daemon_core::state::TransitionStatus::Converged;
    });
    let lease_mgr = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x81; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(FailReconcilePort {
        clock: Arc::clone(&clock),
        fail_clear: std::sync::atomic::AtomicBool::new(true),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lease_mgr),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        port,
    );

    // Case A: finish_temp_profile_acquire -> lease expires mid-I/O, clear_temp_profile fails.
    let resp = exec.execute(make_env(
        801,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
        }),
    ));
    assert!(
        matches!(resp.outcome, ActionOutcome::PartiallyApplied { .. }),
        "failed post-I/O reconcile must return PartiallyApplied, got {:?}",
        resp.outcome
    );
    assert_eq!(
        store.load().transition_status,
        ucc_daemon_core::state::TransitionStatus::PartialDegraded
    );

    // Case B: dispatch_set_active_profile with overriding TempProfile that expires mid-I/O
    // and fails reconciliation -> must also return PartiallyApplied, not Applied.
    let _ = lease_mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core_auth().principal,
                session: None,
                ttl_ms: Some(500),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "turbo" }),
            },
            clock.awake_now().as_nanos(),
            clock.boot_now(),
        )
        .expect("acquire temp profile lease");
    let resp_active = exec.execute(make_env(
        802,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
        None,
    ));
    assert!(
        matches!(
            resp_active.outcome,
            ActionOutcome::PartiallyApplied { ref details, .. }
                if !details.as_object().is_some_and(|m| m.contains_key("persist_error"))
        ),
        "SetActiveProfile with failed post-I/O reconcile must return PartiallyApplied (not persist_error), got {:?}",
        resp_active.outcome
    );
    assert_eq!(store.load().desired.base_profile_id, "quiet");
}

// ===========================================================================
// W8-02: TelemetryStore must ignore zero boot_id in record_boot_timestamp so a
// valid last_boot_timestamp is never overwritten by [0u8; 16].
// ===========================================================================
#[test]
fn w8_02_record_boot_timestamp_ignores_zero_boot_id() {
    use ucc_daemon_core::telemetry::{TelemetrySampleInput, TelemetryStore};

    let store = running_store();
    let telemetry = TelemetryStore::new(store);
    let valid_boot_id = [0x42; 16];

    let sample_valid = TelemetrySampleInput {
        sample_started_at_ns: 1_000_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(55.0),
        gpu_temp_c: Some(50.0),
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![2000],
        pl1_w: None,
    };
    telemetry.publish_sample_with_boot(
        sample_valid,
        BootTimestamp::new(valid_boot_id, 5_000_000_000),
    );
    assert_eq!(
        telemetry.last_boot_timestamp(),
        Some(BootTimestamp::new(valid_boot_id, 5_000_000_000))
    );

    let sample_zero = TelemetrySampleInput {
        sample_started_at_ns: 2_000_000_000,
        sampled_committed_gen: 0,
        cancelled: false,
        cpu_temp_c: Some(56.0),
        gpu_temp_c: Some(51.0),
        cpu_power_draw_w: None,
        gpu_power_draw_w: None,
        fan_rpms: vec![2100],
        pl1_w: None,
    };
    telemetry.publish_sample_with_boot(sample_zero, BootTimestamp::new([0u8; 16], 100));
    assert_eq!(
        telemetry.last_boot_timestamp(),
        Some(BootTimestamp::new(valid_boot_id, 5_000_000_000)),
        "zero boot_id must not overwrite valid last_boot_timestamp"
    );
}

// ===========================================================================
// W8-03: TempFanCurves acquire/release reconciles immediately if lease expires
// during blocking hardware I/O.
// ===========================================================================
#[test]
fn w8_03_temp_fan_curves_post_io_expiry_reconciles_immediately() {
    struct ExpiringFanPort {
        clock: Arc<MockDeterministicClock>,
        ops: Mutex<Vec<String>>,
    }
    impl ActionHardwarePort for ExpiringFanPort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            Ok(())
        }
        fn execute_domain_command(
            &self,
            command: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            match command {
                CoreCommand::ApplyFanProfiles { .. } => {
                    self.ops.lock().unwrap().push("apply".to_string());
                    // Advance clock mid-I/O so the 500ms TempFanCurves lease expires.
                    self.clock.advance_awake(std::time::Duration::from_secs(2));
                    self.clock.advance_boot(std::time::Duration::from_secs(2));
                    Ok(json!({}))
                }
                CoreCommand::RevertFanProfiles => {
                    self.ops.lock().unwrap().push("revert".to_string());
                    Ok(json!({}))
                }
                _ => Ok(json!({})),
            }
        }
    }

    let store = running_store();
    let lease_mgr = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x83; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(ExpiringFanPort {
        clock: Arc::clone(&clock),
        ops: Mutex::new(Vec::new()),
    });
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

    let resp = exec.execute(make_env(
        803,
        user_auth(1000),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(500),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    ));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    let ops = port.ops.lock().unwrap().clone();
    assert_eq!(
        ops,
        vec!["apply".to_string(), "revert".to_string()],
        "post-I/O check must immediately revert expired TempFanCurves lease without waiting for reconcile_expired_leases"
    );
}

#[test]
fn w9_01_shared_ec_acpi_bus_timeout_poisons_conflicting_ec_and_fences_ownership() {
    use ucc_contracts::OwnershipState;
    use ucc_daemon_core::{
        ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
        HardwareHealth,
    };
    use Barrier;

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
    let release = Arc::new(Barrier::new(2));
    struct ReleaseGuard(Option<Arc<Barrier>>);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            if let Some(b) = self.0.take() {
                b.release_best_effort();
            }
        }
    }

    let r = Arc::clone(&release);
    let arb = Arc::clone(&arbiter);
    let t = std::thread::spawn(move || {
        arb.execute_sync(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_millis(200),
            move |_| {
                let _ = started_tx.send(());
                r.wait();
            },
        )
    });
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("HidLighting worker entered closure");
    let _guard = ReleaseGuard(Some(Arc::clone(&release)));
    assert!(matches!(
        t.join().unwrap(),
        Err(ArbiterError::TimedOut { .. })
    ));

    assert_eq!(
        arbiter.domain_health(HardwareDomain::HidLighting),
        HardwareHealth::Poisoned
    );
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Poisoned
    );
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsDevice),
        HardwareHealth::Poisoned
    );
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsCpu),
        HardwareHealth::Healthy
    );
    assert!(matches!(arbiter.ownership(), OwnershipState::Fenced(_)));
    assert!(arbiter.p0_latch_active());
}

#[test]
fn w9_02_tx_durable_with_barrier_enospc_preserves_durability_unknown_across_unrelated_tx() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};
    use ucc_daemon_core::{
        HardwareDomain, PersistOutcome, ProfileTxEngine, StateStore, StepApplyOutcome, StepError,
        TxJournal, TxRequest, TxStep,
    };

    struct OkStep(&'static str);
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey(self.0.into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::Bool(true),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("tx_w9_02.jsonl")));
    let store = Arc::new(StateStore::default());
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    let req1 = TxRequest {
        target_profile_id: "p1".into(),
        generation: 1,
        expected_resource_rev: 0,
        now_awake_ns: 1_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(OkStep("res_a"))],
    };
    let j_for_persist = Arc::clone(&journal);
    let r1 = engine.execute(req1, move || {
        j_for_persist.set_inject_enospc(true);
        PersistOutcome::Durable
    });
    assert!(r1.durability_unknown);
    assert!(store.load().applied.durability_unknown);

    journal.set_inject_enospc(false);
    let req2 = TxRequest {
        target_profile_id: "p2".into(),
        generation: 2,
        expected_resource_rev: 0,
        now_awake_ns: 2_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(OkStep("res_b"))],
    };
    let r2 = engine.execute(req2, || PersistOutcome::Durable);
    assert!(
        r2.durability_unknown && store.load().applied.durability_unknown,
        "unrelated tx must NOT clear durability_unknown while res_a Phase 4 barrier is unclosed"
    );
}

#[test]
fn w9_04_temp_profile_commit_preserves_latched_unknown() {
    use ucc_contracts::OwnershipState;
    use ucc_daemon_core::TransitionStatus;

    struct NoopPort;
    impl ActionHardwarePort for NoopPort {
        fn execute_domain_command(
            &self,
            _cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<Value, ActionError> {
            Ok(json!({}))
        }
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
    }

    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.observed.ownership = OwnershipState::Claimed(1);
        st.desired.base_profile_id = "base".into();
        st.desired.active_profile_id = "base".into();
        st.mark_unknown_outcome();
    });
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new([0x44; 16], 1_000, 1_000, 1_000));
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::default()),
        clock,
        false,
        Arc::new(NoopPort),
    );

    let res = exec.execute(make_env(
        904,
        admin_auth(),
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "temp-a".into(),
        }),
        None,
    ));
    assert!(matches!(res.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Unknown,
        "SetTempProfile must NOT overwrite latched TransitionStatus::Unknown to Converged"
    );
}

#[test]
fn w9_06_journal_transaction_guard_finish_rejects_compensation_pending() {
    use ucc_contracts::{JournalEntry, OpId, ResourceKey, ResourceValue, WriteState};
    use ucc_daemon_core::{JournalTransactionGuard, TxJournal};

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal = TxJournal::new(tmp.path().join("guard_w9_06.jsonl"));
    let intent = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey("r1".into()),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::Bool(false),
        target_value: ResourceValue::Bool(true),
        state: WriteState::NotStarted,
    };
    let guard = JournalTransactionGuard::begin(&journal, 1, vec![intent]).expect("begin");
    let err = guard
        .finish_all_with_state(WriteState::CompensationPending)
        .expect_err("CompensationPending is non-terminal and must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn w9_09_tx_journal_all_zero_boot_id_normalized_fail_closed() {
    use ucc_contracts::{JournalEntry, OpId, ResourceKey, ResourceValue, WriteState};
    use ucc_daemon_core::TxJournal;

    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("boot_zero_w9_09.jsonl");
    let j = TxJournal::new_with_boot_id(&path, [0u8; 16]);
    assert_eq!(j.boot_id(), None, "all-zero boot_id must normalize to None");

    let raw = TxJournal::new(&path);
    raw.append_durable(
        7,
        &JournalEntry {
            op_id: OpId(1),
            resource: ResourceKey("r".into()),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::Bool(false),
            target_value: ResourceValue::Bool(true),
            state: WriteState::Dispatched,
        },
    )
    .expect("append");
    let j_valid = TxJournal::new_with_boot_id(&path, [0x99; 16]);
    let rep = j_valid.replay_and_recover().expect("replay");
    assert_eq!(rep.unresolved_prior_boot_tx_ids, vec![7]);
    assert!(rep.unresolved_current_boot_tx_ids.is_empty());
}

#[test]
fn w10_04_tx_commit_does_not_mark_converged_when_domain_poisoned_or_thermal_emergency() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};
    use ucc_core::execution::TxOutcome;
    use ucc_daemon_core::{
        HardwareDomain, HardwareHealth, PersistOutcome, ProfileTxEngine, StepApplyOutcome,
        StepError, ThermalSafetyState, TransitionStatus, TxJournal, TxRequest, TxStep,
    };

    struct OkStep(&'static str, HardwareDomain);
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey(self.0.into())
        }
        fn domain(&self) -> HardwareDomain {
            self.1
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::Bool(true),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("w10_04.jsonl")));
    let store = Arc::new(StateStore::default());
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    store.commit_transition(|st| {
        st.observed
            .set_domain_health_preserving_poison("ec", HardwareHealth::Poisoned);
        *st.transition_status = TransitionStatus::PartialDegraded;
    });

    let rep = engine.execute(
        TxRequest {
            target_profile_id: "perf".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(OkStep("cpu.gov", HardwareDomain::SysfsCpu))],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep.outcome, TxOutcome::Committed);
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded,
        "Poisoned domain must block TransitionStatus::Converged in commit_persist_state"
    );

    let store2 = Arc::new(StateStore::default());
    let engine2 = ProfileTxEngine::new(Arc::clone(&store2), Arc::clone(&journal));
    store2.commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Emergency;
        *st.transition_status = TransitionStatus::InProgress;
    });
    let rep2 = engine2.execute(
        TxRequest {
            target_profile_id: "quiet".to_string(),
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(OkStep("cpu.gov", HardwareDomain::SysfsCpu))],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);
    assert_eq!(
        store2.load().transition_status,
        TransitionStatus::PartialDegraded,
        "ThermalSafetyState::Emergency must block TransitionStatus::Converged"
    );
}

#[test]
fn w10_05_p0_ec_timeout_in_pending_poisons_shared_ec_acpi_domains() {
    use ucc_daemon_core::{
        ArbiterError, ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain,
        HardwareHealth,
    };
    use Barrier;

    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    struct ReleaseGuard(Option<Arc<Barrier>>);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            if let Some(b) = self.0.take() {
                b.release_best_effort();
            }
        }
    }

    let s = Arc::clone(&started);
    let r = Arc::clone(&release);
    let arb = Arc::clone(&arbiter);
    let t = std::thread::spawn(move || {
        arb.execute_sync(
            HardwareDomain::HidLighting,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(5),
            move |_| {
                s.wait();
                r.wait();
            },
        )
    });
    started.wait();
    let _guard = ReleaseGuard(Some(Arc::clone(&release)));

    let p0_res = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P0Safety,
        None,
        Duration::from_millis(30),
        |_| {},
    );
    assert!(matches!(p0_res, Err(ArbiterError::TimedOut { .. })));

    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Poisoned
    );
    assert_eq!(
        arbiter.domain_health(HardwareDomain::HidLighting),
        HardwareHealth::Poisoned,
        "P0Safety Ec timeout in TASK_PENDING must poison conflicting HidLighting on EcAcpi"
    );
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsDevice),
        HardwareHealth::Poisoned,
        "P0Safety Ec timeout in TASK_PENDING must poison conflicting SysfsDevice on EcAcpi"
    );
    drop(_guard);
    let _ = t.join();
}

#[test]
fn w10_06_power_state_revocation_prevents_removed_snapshot_resurrection() {
    use ucc_daemon_core::LeaseQuotas;

    let lm = LeaseManager::new(LeaseQuotas::default());
    let auth = user_auth(1000);
    let boot = BootTimestamp::new([0xAA; 16], 1_000);

    let (handle, _) = lm
        .acquire_with_deadline(
            LeaseRequest {
                principal: auth.principal.clone(),
                session: None,
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                is_active_console: true,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: true,
                payload: json!({ "profile_id": "turbo" }),
            },
            1_000,
            boot,
            false,
        )
        .expect("acquire");

    let snap = lm
        .release_authorized_with_snapshot_dual(handle.lease_id, &auth, 2_000, boot)
        .expect("release with snapshot");

    let _ = lm.revoke_power_state_bound_dual(3_000, boot);

    lm.restore_removed_snapshots_at_dual(vec![snap], Some(4_000), Some(boot));

    assert!(
        lm.effective_lease_dual(&LeaseResource::TempProfile, 4_000, boot)
            .is_none(),
        "lease with revoke_on_power_state_change must NOT be resurrected after power-state revocation"
    );
}

#[test]
fn w11_01_post_lock_gates_block_read_only_preview_on_sibling_handlers() {
    use Barrier;

    struct BlockingProfilePort {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        set_active_calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl ActionHardwarePort for BlockingProfilePort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            self.entered.wait();
            self.release.wait();
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            Ok(())
        }
        fn execute_domain_command(
            &self,
            command: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_ns: u64,
        ) -> Result<Value, ActionError> {
            if matches!(command, CoreCommand::SetActiveProfile { .. }) {
                self.set_active_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(json!({}))
        }
    }

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let set_active_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let port = Arc::new(BlockingProfilePort {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        set_active_calls: Arc::clone(&set_active_calls),
    });

    let store = running_store();
    let lease_mgr = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new([0x11; 16], 10_000, 10_000, 0));
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lease_mgr),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        clock as Arc<dyn DeterministicClock>,
        false,
        port as Arc<dyn ActionHardwarePort>,
    ));

    // Thread 1 holds profile_io_lock inside apply_temp_profile.
    let e1 = Arc::clone(&exec);
    let t1 = std::thread::spawn(move || {
        e1.execute(make_env(
            1101,
            admin_auth(),
            ActionPayload::Core(CoreCommand::SetTempProfile {
                profile_id: "temp-hold".into(),
            }),
            None,
        ))
    });
    entered.wait();

    // Thread 2 passes dispatch_lock admission and blocks on profile_io_lock.
    let e2 = Arc::clone(&exec);
    let t2 = std::thread::spawn(move || {
        e2.execute(make_env(
            1102,
            admin_auth(),
            ActionPayload::Core(CoreCommand::SetActiveProfile {
                profile_id: "new-active".into(),
            }),
            None,
        ))
    });
    let wait_start = std::time::Instant::now();
    while exec.active_non_cas_count() < 2 {
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "timed out waiting for Thread 2 to pass dispatch admission"
        );
        std::thread::yield_now();
    }

    // Flip ReadOnlyPreview while Thread 2 is queued on profile_io_lock.
    exec.set_read_only_preview(true);
    release.wait();

    let _ = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    assert!(
        matches!(
            r2.outcome,
            ActionOutcome::Rejected(ref err) if err.code == ActionErrorCode::ReadOnlyPreview
        ),
        "queued SetActiveProfile must be rejected with ReadOnlyPreview after acquiring profile_io_lock, got {:?}",
        r2.outcome
    );
    assert_eq!(
        set_active_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "ReadOnlyPreview must prevent any hardware write"
    );
}

#[test]
fn w11_02_tx_superseded_degraded_journal_preserves_durability_unknown() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};
    use ucc_daemon_core::{
        HardwareDomain, PersistOutcome, ProfileTxEngine, StateStore, StepApplyOutcome, StepError,
        TxJournal, TxRequest, TxStep,
    };

    struct SkippedDegradedStep {
        journal: Arc<TxJournal>,
        engine: Arc<ProfileTxEngine>,
    }
    impl TxStep for SkippedDegradedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey("res_superseded_degraded".into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            // Fail the ConfirmedNotApplied journal append AND supersede the transaction.
            self.journal.set_inject_enospc(true);
            self.engine.advance_profile_gen(99);
            Ok(StepApplyOutcome::SkippedUnsupported)
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    struct OkOtherStep;
    impl TxStep for OkOtherStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey("res_other".into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::Bool(true),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("tx_w11_02.jsonl")));
    let store = Arc::new(StateStore::default());
    let engine = Arc::new(ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::clone(&journal),
    ));

    let req1 = TxRequest {
        target_profile_id: "p1".into(),
        generation: 1,
        expected_resource_rev: 0,
        now_awake_ns: 1_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(SkippedDegradedStep {
            journal: Arc::clone(&journal),
            engine: Arc::clone(&engine),
        })],
    };
    let r1 = engine.execute(req1, || PersistOutcome::Durable);
    assert!(r1.durability_unknown);
    assert!(store.load().applied.durability_unknown);

    // An unrelated durable transaction on a different resource must NOT clear durability_unknown.
    journal.set_inject_enospc(false);
    let req2 = TxRequest {
        target_profile_id: "p2".into(),
        generation: 100,
        expected_resource_rev: 0,
        now_awake_ns: 2_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(OkOtherStep)],
    };
    let r2 = engine.execute(req2, || PersistOutcome::Durable);
    assert!(
        r2.durability_unknown && store.load().applied.durability_unknown,
        "unrelated tx must NOT clear durability_unknown after superseded tx with degraded journal"
    );
}

#[test]
fn w11_03_lighting_arbiter_timeout_syncs_ec_conflict_poison_and_fence_to_state_store() {
    use ucc_contracts::OwnershipState;
    use ucc_daemon_core::{HardwareDomain, HardwareHealth, LightingController};
    use Barrier;

    struct ReleaseGuard(Option<Arc<Barrier>>);
    impl Drop for ReleaseGuard {
        fn drop(&mut self) {
            if let Some(b) = self.0.take() {
                b.release_best_effort();
            }
        }
    }

    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let ctrl = Arc::new(LightingController::new(
        Arc::clone(&arbiter),
        Arc::clone(&store),
    ));

    let c = Arc::clone(&ctrl);
    let s = Arc::clone(&started);
    let r = Arc::clone(&release);
    let t = std::thread::spawn(move || {
        c.apply_lightbar(
            1_000,
            || Ok(()),
            move || {
                s.wait();
                r.wait();
                Ok(())
            },
        )
    });
    started.wait();
    let _guard = ReleaseGuard(Some(Arc::clone(&release)));
    assert!(t.join().unwrap().is_err());

    let snap = store.load();
    assert_eq!(
        snap.observed
            .domain_health
            .get(HardwareDomain::HidLighting.as_str()),
        Some(&HardwareHealth::Poisoned)
    );
    assert_eq!(
        snap.observed.domain_health.get(HardwareDomain::Ec.as_str()),
        Some(&HardwareHealth::Poisoned),
        "StateStore must mirror PhysicalConflictSet EC poisoning from HidLighting timeout"
    );
    assert_eq!(
        snap.observed
            .domain_health
            .get(HardwareDomain::SysfsDevice.as_str()),
        Some(&HardwareHealth::Poisoned),
        "StateStore must mirror PhysicalConflictSet SysfsDevice poisoning from HidLighting timeout"
    );
    assert!(
        matches!(snap.observed.ownership, OwnershipState::Fenced(_)),
        "StateStore observed.ownership must reflect Fenced EC ownership, got {:?}",
        snap.observed.ownership
    );
}

#[test]
fn w12_01_unclosed_barrier_survives_restart_and_blocks_converged() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};
    use ucc_daemon_core::{
        HardwareDomain, PersistOutcome, ProfileTxEngine, StateStore, StepApplyOutcome, StepError,
        TransitionStatus, TxJournal, TxRequest, TxStep,
    };

    struct SkippedStep;
    impl TxStep for SkippedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey("res_skipped".into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::SkippedUnsupported)
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    struct AppliedStep;
    impl TxStep for AppliedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey("res_after_restart".into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::Bool(true),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal_path = tmp.path().join("tx_w12_01.jsonl");
    {
        let journal = Arc::new(TxJournal::new(journal_path.clone()));
        let store = Arc::new(StateStore::default());
        let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));
        let req1 = TxRequest {
            target_profile_id: "p1".into(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(SkippedStep)],
        };
        let r1 = engine.execute(req1, || PersistOutcome::AppliedButDurabilityUnknown {
            reason: "fsync failed".into(),
        });
        assert!(r1.durability_unknown);
    }

    // Restart: new StateStore + new ProfileTxEngine replaying the journal.
    let journal2 = Arc::new(TxJournal::new(journal_path));
    let store2 = Arc::new(StateStore::default());
    let engine2 = ProfileTxEngine::new(Arc::clone(&store2), Arc::clone(&journal2));
    assert!(store2.load().applied.durability_unknown);

    let req2 = TxRequest {
        target_profile_id: "p2".into(),
        generation: 2,
        expected_resource_rev: 0,
        now_awake_ns: 2_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(AppliedStep)],
    };
    let r2 = engine2.execute(req2, || PersistOutcome::Durable);
    assert!(
        r2.durability_unknown && store2.load().applied.durability_unknown,
        "post-restart durable tx must NOT clear durability_unknown while unclosed barrier tx_1 remains unresolved"
    );
    assert_ne!(store2.load().transition_status, TransitionStatus::Converged);
}

#[test]
fn w12_03_single_domain_poison_does_not_over_poison_healthy_ec_in_state_store() {
    use ucc_contracts::OwnershipState;
    use ucc_daemon_core::{HardwareDomain, HardwareHealth, LightingController};

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let epoch = arbiter.claim_ownership().expect("claim");
    store.commit_transition(|st| {
        st.observed.ownership = OwnershipState::Claimed(epoch);
    });
    // Poison ONLY HidLighting directly (Ec remains Healthy and Claimed).
    arbiter.mark_domain_poisoned(HardwareDomain::HidLighting);
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Healthy
    );

    let ctrl = LightingController::new(Arc::clone(&arbiter), Arc::clone(&store));
    assert!(ctrl.apply_lightbar(1_000, || Ok(()), || Ok(())).is_err());

    let snap = store.load();
    assert_eq!(
        snap.observed
            .domain_health
            .get(HardwareDomain::HidLighting.as_str()),
        Some(&HardwareHealth::Poisoned)
    );
    assert_ne!(
        snap.observed.domain_health.get(HardwareDomain::Ec.as_str()),
        Some(&HardwareHealth::Poisoned),
        "commit_arbiter_error must NOT over-poison healthy Ec in StateStore"
    );
    assert!(matches!(
        snap.observed.ownership,
        OwnershipState::Claimed(_)
    ));
}

#[test]
fn w12_05_run_compensation_clean_rollback_does_not_promote_converged_when_thermal_emergency() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome};
    use ucc_daemon_core::{
        HardwareDomain, PersistOutcome, ProfileTxEngine, StateStore, StepApplyOutcome, StepError,
        ThermalSafetyState, TransitionStatus, TxJournal, TxRequest, TxStep,
    };

    struct FailStep;
    impl TxStep for FailStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey("res_fail".into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Err(StepError::ApplyError("boom".into()))
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("tx_w12_05.jsonl")));
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.observed.thermal_safety = ThermalSafetyState::Emergency;
        *st.transition_status = TransitionStatus::InProgress;
    });
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));
    let req = TxRequest {
        target_profile_id: "p1".into(),
        generation: 1,
        expected_resource_rev: 0,
        now_awake_ns: 1_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(FailStep)],
    };
    let rep = engine.execute(req, || PersistOutcome::Durable);
    assert_eq!(rep.outcome, TxOutcome::RolledBack);
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded,
        "clean rollback must NOT promote InProgress to Converged while thermal_safety is Emergency"
    );
}

// ===========================================================================
// Wave 13 regressions (W13-01, W13-02, W13-03, W13-04)
// ===========================================================================

#[test]
fn w13_01_unbound_hardware_port_rejects_deferred_set_active_profile_fail_closed() {
    use ucc_daemon_core::UnboundHardwarePort;

    struct TempOnlyPort;
    impl ActionHardwarePort for TempOnlyPort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
    }

    let unbound = UnboundHardwarePort;
    let err = unbound
        .persist_deferred_base_profile("silent")
        .expect_err("UnboundHardwarePort must reject persist_deferred_base_profile fail-closed");
    assert_eq!(err.code, ActionErrorCode::CapabilityUnavailable);

    let store = running_store();
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let clock = Arc::new(MockDeterministicClock::new([0x13; 16], 10_000, 10_000, 0));
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::default()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::new(TempOnlyPort),
    );
    let session = SessionIdentity::new(":1.0", 1, "uid:0");
    let mut env1 = make_env(
        1,
        admin_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload: json!({"profile_id": "gaming"}),
        }),
        None,
    );
    env1.session = Some(session);
    assert!(matches!(
        exec.execute(env1).outcome,
        ActionOutcome::Applied { .. }
    ));

    let set_base = exec.execute(make_env(
        2,
        admin_auth(),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "silent".into(),
        }),
        None,
    ));
    match set_base.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::CapabilityUnavailable);
        }
        other => panic!("expected Rejected(CapabilityUnavailable), got {other:?}"),
    }
    assert_eq!(store.load().desired.base_profile_id, "default");
}

#[test]
fn w13_02_commit_persist_state_preserves_latched_unknown_status() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};
    use ucc_daemon_core::{
        HardwareDomain, PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError,
        TransitionStatus, TxJournal, TxRequest, TxStep,
    };

    struct OkStep;
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey("res_cpu".into())
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::SysfsCpu
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::Bool(false))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::Bool(true),
            })
        }
        fn verify_readback(&self, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(&self, _: &ResourceValue, _: &ResourceValue, _: u64) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(&self, _: u64, _: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("tx_w13_02.jsonl")));
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.mark_unknown_outcome();
    });
    assert_eq!(store.load().transition_status, TransitionStatus::Unknown);

    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));
    let req = TxRequest {
        target_profile_id: "p1".into(),
        generation: 1,
        expected_resource_rev: 0,
        now_awake_ns: 1_000,
        read_only_preview: false,
        software_only: false,
        steps: vec![Box::new(OkStep)],
    };
    let _ = engine.execute(req, || PersistOutcome::Durable);
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::Unknown,
        "ProfileTxEngine::commit_persist_state must NOT clear latched TransitionStatus::Unknown"
    );
}

#[test]
fn w13_03_controller_success_does_not_overwrite_arbiter_degraded_health() {
    use ucc_daemon_core::{ArbiterPriority, CpuDomainController, HardwareDomain, HardwareHealth};

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    let panic_res = arbiter.execute_sync(
        HardwareDomain::SysfsCpu,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_secs(2),
        |_| -> () { panic!("simulated cpu driver panic") },
    );
    assert!(panic_res.is_err());
    assert_eq!(
        arbiter.domain_health(HardwareDomain::SysfsCpu),
        HardwareHealth::Degraded
    );
    store.commit_transition(|st| {
        st.observed
            .set_domain_health_preserving_poison("sysfs_cpu", HardwareHealth::Degraded);
    });

    let ctrl = CpuDomainController::new(Arc::clone(&arbiter), Arc::clone(&store));
    ctrl.apply_cpu_policy(1_000, || Ok(()))
        .expect("subsequent interactive write succeeds while degraded");
    assert_eq!(
        store.load().observed.domain_health.get("sysfs_cpu"),
        Some(&HardwareHealth::Degraded),
        "controller success must NOT overwrite arbiter-latched Degraded health with Healthy"
    );
}

#[test]
fn w13_04_deferred_set_active_profile_applies_temp_profile_before_persist() {
    use std::sync::atomic::AtomicUsize;

    struct OrderedPort {
        fail_apply: AtomicBool,
        fail_persist: AtomicBool,
        persist_calls: AtomicUsize,
    }
    impl ActionHardwarePort for OrderedPort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            if self.fail_apply.load(Ordering::SeqCst) {
                Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "apply_temp_profile failed",
                ))
            } else {
                Ok(())
            }
        }
        fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            self.persist_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_persist.load(Ordering::SeqCst) {
                Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "disk write failed",
                ))
            } else {
                Ok(())
            }
        }
    }

    let store = running_store();
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let clock = Arc::new(MockDeterministicClock::new([0x14; 16], 10_000, 10_000, 0));
    let port = Arc::new(OrderedPort {
        fail_apply: AtomicBool::new(false),
        fail_persist: AtomicBool::new(false),
        persist_calls: AtomicUsize::new(0),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        Arc::clone(&arbiter),
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::default()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    let session = SessionIdentity::new(":1.0", 1, "uid:0");
    let mut env1 = make_env(
        1,
        admin_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload: json!({"profile_id": "session_p"}),
        }),
        None,
    );
    env1.session = Some(session);
    assert!(matches!(
        exec.execute(env1).outcome,
        ActionOutcome::Applied { .. }
    ));

    let env2 = make_env(
        2,
        admin_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({"profile_id": "bound_p"}),
        }),
        None,
    );
    assert!(matches!(
        exec.execute(env2).outcome,
        ActionOutcome::Applied { .. }
    ));

    // Case 1: apply_temp_profile fails -> persist_deferred_base_profile MUST NOT be called.
    port.fail_apply.store(true, Ordering::SeqCst);
    let res1 = exec.execute(make_env(
        3,
        admin_auth(),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "silent".into(),
        }),
        None,
    ));
    assert!(matches!(res1.outcome, ActionOutcome::Rejected(_)));
    assert_eq!(
        port.persist_calls.load(Ordering::SeqCst),
        0,
        "persist_deferred_base_profile must NOT run before apply_temp_profile succeeds"
    );

    // Case 2: apply_temp_profile succeeds, persist_deferred_base_profile fails -> PartiallyApplied.
    port.fail_apply.store(false, Ordering::SeqCst);
    port.fail_persist.store(true, Ordering::SeqCst);
    let res2 = exec.execute(make_env(
        4,
        admin_auth(),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "silent".into(),
        }),
        None,
    ));
    assert!(
        matches!(res2.outcome, ActionOutcome::PartiallyApplied { .. }),
        "expected PartiallyApplied when apply_temp_profile mutated hw but persist failed, got {:?}",
        res2.outcome
    );
    assert_eq!(store.load().desired.base_profile_id, "default");
    assert_eq!(store.load().desired.active_profile_id, "session_p");
}

#[test]
fn w14_01_lighting_and_lifecycle_preserve_degraded_ec_health_under_writer_lock() {
    use ucc_daemon_core::{
        ArbiterLimits, ArbiterPriority, HardwareArbiter, HardwareDomain, HardwareHealth,
        LifecycleCoordinator, LightingController, StateSnapshot, StateStore,
    };

    // Part A: LightingController::apply_lightbar must not overwrite Degraded EC health back to Healthy
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let state = Arc::new(StateStore::new(StateSnapshot::default()));
    let lc = LifecycleCoordinator::new(
        Arc::clone(&arbiter),
        Arc::clone(&state),
        Duration::from_secs(2),
    );
    lc.mark_running(false).expect("mark_running");

    // Trigger real EC degradation via an EC task panic.
    let panic_res = arbiter.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_secs(2),
        |_| -> () { panic!("simulated ec panic") },
    );
    assert!(panic_res.is_err());
    assert_eq!(
        arbiter.domain_health(HardwareDomain::Ec),
        HardwareHealth::Degraded
    );
    state.commit_transition(|st| {
        st.observed
            .set_domain_health_preserving_poison("ec", HardwareHealth::Degraded);
    });

    let lighting = LightingController::new(Arc::clone(&arbiter), Arc::clone(&state));
    lighting
        .apply_lightbar(10_000, || Ok(()), || Ok(()))
        .expect("lightbar apply succeeds while EC is degraded");

    assert_eq!(
        state.load().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Degraded),
        "LightingController must not overwrite Degraded EC health back to Healthy"
    );

    // Part B: LifecycleCoordinator::mark_running preserves Degraded EC health in StateStore
    let arbiter2 = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let state2 = Arc::new(StateStore::new(StateSnapshot::default()));
    arbiter2.claim_ownership().expect("claim");
    let _ = arbiter2.execute_sync(
        HardwareDomain::Ec,
        ArbiterPriority::P2Interactive,
        None,
        Duration::from_secs(2),
        |_| -> () { panic!("simulated ec panic before restart") },
    );
    assert_eq!(
        arbiter2.domain_health(HardwareDomain::Ec),
        HardwareHealth::Degraded
    );
    let _ = arbiter2.release_ownership(ucc_contracts::OwnershipState::Free);
    let lc2 = LifecycleCoordinator::new(
        Arc::clone(&arbiter2),
        Arc::clone(&state2),
        Duration::from_secs(2),
    );
    lc2.mark_running(false)
        .expect("mark_running with degraded EC");
    assert_eq!(
        state2.load().observed.domain_health.get("ec").copied(),
        Some(HardwareHealth::Degraded),
        "LifecycleCoordinator::mark_running must publish Degraded EC health from arbiter"
    );
}

#[test]
fn w16_01_commit_persist_state_preserves_foreign_durability_unknown() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome};
    use ucc_daemon_core::tx::{
        PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxJournal, TxRequest, TxStep,
    };
    use ucc_daemon_core::{HardwareDomain, StateSnapshot};

    struct NoopAppliedStep;
    impl TxStep for NoopAppliedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("ec.noop_hw")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _winner_value: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("journal.json")));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // Foreign subsystem (e.g., ActionExecutor / SettingsPersistence) latches durability_unknown.
    store.commit_transition(|st| {
        st.applied.durability_unknown = true;
    });

    // A clean ProfileTxEngine transaction with PersistOutcome::Durable must NOT clear
    // another subsystem's latched durability_unknown flag.
    let res = engine.execute(
        TxRequest {
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "quiet".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(res.outcome, TxOutcome::Committed));
    assert!(
        store.load().applied.durability_unknown,
        "foreign durability_unknown must remain latched after unrelated ProfileTxEngine commit"
    );

    // Conversely, when ProfileTxEngine itself latches durability_unknown (AppliedButDurabilityUnknown)
    // from a clean Converged state, a subsequent Durable commit on the same engine IS allowed to clear it.
    store.commit_transition(|st| {
        st.applied.durability_unknown = false;
        *st.transition_status = ucc_daemon_core::state::TransitionStatus::Converged;
    });
    let res_unk = engine.execute(
        TxRequest {
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "balanced".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::AppliedButDurabilityUnknown {
            reason: "simulated dir fsync failure".to_string(),
        },
    );
    assert!(matches!(res_unk.outcome, TxOutcome::Unknown));
    assert!(store.load().applied.durability_unknown);

    let res_ok = engine.execute(
        TxRequest {
            generation: 3,
            expected_resource_rev: 0,
            now_awake_ns: 3_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "performance".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(res_ok.outcome, TxOutcome::Committed));
    assert!(
        !store.load().applied.durability_unknown,
        "ProfileTxEngine must still clear durability_unknown that it latched itself"
    );
}

#[test]
fn w16_02_dispatch_set_active_profile_promotes_persist_outcome_unknown() {
    struct UnknownPersistPort {
        store: Arc<StateStore>,
    }
    impl ActionHardwarePort for UnknownPersistPort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            Ok(())
        }
        fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            self.store.commit_transition(|st| {
                st.applied.durability_unknown = true;
            });
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "simulated deferred base profile persist outcome unknown",
            ))
        }
    }

    let store = running_store();
    store.commit_transition(|st| {
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
    });
    let lease_mgr = Arc::new(LeaseManager::default());
    let clock = Arc::new(MockDeterministicClock::new(
        [0x16; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    // Hold an overriding TempProfile lease so SetActiveProfile takes the deferred-base-profile path.
    lease_mgr
        .acquire_boot(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::Safety,
                principal: core_auth().principal,
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: false,
                is_active_console: false,
                payload: json!({ "profile_id": "turbo" }),
            },
            clock.awake_now().as_nanos(),
            clock.boot_now(),
        )
        .expect("acquire temp profile lease");

    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let port = Arc::new(UnknownPersistPort {
        store: Arc::clone(&store),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&lease_mgr),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        port,
    );

    let resp = exec.execute(make_env(
        1604,
        admin_auth(),
        ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        }),
        None,
    ));
    assert!(
        matches!(resp.outcome, ActionOutcome::OutcomeUnknown { .. }),
        "SetActiveProfile must promote deferred persist outcome_unknown to ActionOutcome::OutcomeUnknown, got {:?}",
        resp.outcome
    );
}

#[test]
fn w17_01_restore_snapshot_preserves_valid_prev_lease_when_failed_upsert_expired() {
    let mgr = LeaseManager::default();
    let boot_id = [0x17; 16];
    let t0_awake = 1_000_000_000u64;
    let t0_boot = BootTimestamp {
        boot_id,
        boot_ns: 1_000_000_000,
    };

    // Acquire long-lived Lease A (60s TTL).
    let (lease_a, prev_a) = mgr
        .acquire_with_previous(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: admin_auth().principal,
                session: None,
                ttl_ms: Some(60_000),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: json!({ "profile_id": "profile_a" }),
            },
            t0_awake,
        )
        .expect("acquire lease A");
    assert!(prev_a.is_none());

    // Upsert short-TTL Lease B (10ms TTL) replacing Lease A.
    let (_lease_b, snap_a) = mgr
        .acquire_with_previous(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: admin_auth().principal,
                session: None,
                ttl_ms: Some(10),
                revoke_on_power_state_change: false,
                is_active_console: true,
                payload: json!({ "profile_id": "profile_b" }),
            },
            t0_awake + 1_000_000,
        )
        .expect("upsert lease B");
    let snap_a = snap_a.expect("upsert must return snapshot of Lease A");

    // Hardware I/O takes 25ms (> Lease B's 10ms TTL) and fails; caller rolls back Lease A.
    let t_post_io_awake = t0_awake + 26_000_000;
    let t_post_io_boot = BootTimestamp {
        boot_id,
        boot_ns: t0_boot.boot_ns + 26_000_000,
    };
    mgr.restore_snapshot_at_dual(snap_a, t_post_io_awake, t_post_io_boot);

    let eff = mgr
        .effective_lease_dual(&LeaseResource::TempProfile, t_post_io_awake, t_post_io_boot)
        .expect("valid Lease A must be restored even after short-TTL Lease B expired during I/O");
    assert_eq!(eff.lease_id, lease_a.lease_id);
    assert_eq!(eff.payload, json!({ "profile_id": "profile_a" }));
}

#[test]
fn w17_02_03_tx_owned_unknown_epoch_claims_phase2_and_never_hijacks_external_durability() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome};
    use ucc_daemon_core::tx::{
        PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxJournal, TxRequest, TxStep,
    };
    use ucc_daemon_core::{HardwareDomain, StateSnapshot};

    struct NoopAppliedStep;
    impl TxStep for NoopAppliedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("ec.w17_noop")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _winner_value: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    // W17-03: External durability_unknown=true with TransitionStatus::Converged must NOT be hijacked
    // by a subsequent ProfileTxEngine unknown-outcome path and then cleared on a durable commit.
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("tx.jsonl")));
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.applied.durability_unknown = true;
        *st.transition_status = ucc_daemon_core::state::TransitionStatus::Converged;
    });
    let engine = ProfileTxEngine::new(Arc::clone(&store), journal);

    let res_rec = engine.execute(
        TxRequest {
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "quiet".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::RecoveryRequired {
            reason: "simulated recovery required".to_string(),
        },
    );
    assert!(matches!(res_rec.outcome, TxOutcome::Unknown));

    let res_ok = engine.execute(
        TxRequest {
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "balanced".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(res_ok.outcome, TxOutcome::Committed));
    assert!(
        store.load().applied.durability_unknown,
        "ProfileTxEngine must not hijack and clear externally latched durability_unknown"
    );
}

#[test]
fn w19_01_sidecar_persist_failure_advances_unknown_epoch_when_durability_already_latched() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome};
    use ucc_daemon_core::state::TransitionStatus;
    use ucc_daemon_core::tx::{
        PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxJournal, TxRequest, TxStep,
    };
    use ucc_daemon_core::{CapabilityRegistry, HardwareDomain};

    struct NoopAppliedStep;
    impl TxStep for NoopAppliedStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("ec.w19_noop")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _winner_value: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    struct ExpiringFanCurvePort {
        clock: Arc<MockDeterministicClock>,
        sabotage_dir: std::sync::Mutex<Option<std::path::PathBuf>>,
    }
    impl ActionHardwarePort for ExpiringFanCurvePort {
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
                    if let Some(dir) = self.sabotage_dir.lock().unwrap().take() {
                        std::fs::remove_dir_all(&dir).expect("remove sidecar dir");
                        std::fs::write(&dir, b"not a dir").expect("replace sidecar dir with file");
                    }
                    self.clock.advance_awake(Duration::from_millis(25));
                    self.clock.advance_boot(Duration::from_millis(25));
                    Ok(json!({ "ok": true }))
                }
                CoreCommand::RevertFanProfiles => Err(ActionError::non_retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "simulated revert failure producing PartiallyApplied",
                )),
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("w19_01_tx.jsonl")));
    let sidecar_dir = tmp.path().join("sidecar_dir");
    std::fs::create_dir_all(&sidecar_dir).expect("create sidecar dir");
    let sidecar_path = sidecar_dir.join("idem.json");

    let clock = Arc::new(MockDeterministicClock::new(
        [0x19; 16],
        1_000_000_000,
        1_000_000_000,
        1_000_000_000,
    ));
    let store = running_store();
    let engine = ProfileTxEngine::new(Arc::clone(&store), journal);

    // Step 1: ProfileTxEngine latches durability_unknown = true and owns unknown_outcome_epoch E.
    let res_rec = engine.execute(
        TxRequest {
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "quiet".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::RecoveryRequired {
            reason: "simulated recovery required".to_string(),
        },
    );
    assert!(matches!(res_rec.outcome, TxOutcome::Unknown));
    let epoch_owned_by_engine = store.load().unknown_outcome_epoch;
    assert!(store.load().applied.durability_unknown);
    assert!(epoch_owned_by_engine > 0);

    // Step 2: Attach sidecar, then replace its parent directory with a regular file so commit_completed fails.
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::new(ExpiringFanCurvePort {
            clock: Arc::clone(&clock),
            sabotage_dir: std::sync::Mutex::new(Some(sidecar_dir.clone())),
        }),
    )
    .with_idempotency_store(&sidecar_path)
    .expect("attach sidecar store");

    let mut env = make_env(
        1901,
        admin_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    );
    env.request.idempotency_key = Some("w19-01-idem-key".to_string());
    let resp = exec.execute(env);
    assert!(
        matches!(resp.outcome, ActionOutcome::PartiallyApplied { .. }),
        "expected PartiallyApplied from post-IO reconcile failure, got {:?}",
        resp.outcome
    );

    let snap = store.load();
    assert!(snap.applied.durability_unknown);
    assert_eq!(snap.transition_status, TransitionStatus::Unknown);
    assert!(
        snap.unknown_outcome_epoch > epoch_owned_by_engine,
        "sidecar persist failure must advance unknown_outcome_epoch even when durability_unknown was already latched (before={epoch_owned_by_engine}, after={})",
        snap.unknown_outcome_epoch
    );

    // Step 3: ProfileTxEngine completing a durable commit must NOT clear the external sidecar latch.
    let res_ok = engine.execute(
        TxRequest {
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "balanced".to_string(),
            steps: vec![Box::new(NoopAppliedStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(res_ok.outcome, TxOutcome::Committed));
    assert!(
        store.load().applied.durability_unknown,
        "ProfileTxEngine must not clear external sidecar durability_unknown latch"
    );
}

#[test]
fn w20_01_phase2_journal_intent_failure_downgrades_converged_to_partial_degraded() {
    use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue, TxOutcome};
    use ucc_daemon_core::tx::{
        PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxJournal, TxRequest, TxStep,
    };
    use ucc_daemon_core::{HardwareDomain, TransitionStatus};

    struct OkStep;
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("ec.w20_01")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _winner_value: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("w20_01.jsonl")));
    let store = running_store();
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    let r1 = engine.execute(
        TxRequest {
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "quiet".to_string(),
            steps: vec![Box::new(OkStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(r1.outcome, TxOutcome::Committed));
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);

    journal.set_inject_enospc(true);
    let r2 = engine.execute(
        TxRequest {
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "balanced".to_string(),
            steps: vec![Box::new(OkStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(r2.outcome, TxOutcome::RolledBack));
    assert!(r2.durability_unknown);
    let snap = store.load();
    assert!(snap.applied.durability_unknown);
    assert_eq!(
        snap.transition_status,
        TransitionStatus::PartialDegraded,
        "Phase 2 intent-write failure must downgrade Converged to PartialDegraded when latching durability_unknown"
    );
}

#[test]
fn w20_02_sidecar_persist_failure_does_not_bump_external_unknown_epoch() {
    use ucc_daemon_core::CapabilityRegistry;
    use Barrier;

    struct DualThreadPort {
        clock: Arc<MockDeterministicClock>,
        b_entered: Arc<Barrier>,
        a_done: Arc<Barrier>,
        sabotage_dir: std::sync::Mutex<Option<std::path::PathBuf>>,
    }
    impl ActionHardwarePort for DualThreadPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            self.b_entered.wait();
            self.a_done.wait();
            Err(ActionError::non_retryable(
                ActionErrorCode::HardwareUnavailable,
                "clean pre-mutation display reject",
            ))
        }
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
                    if let Some(dir) = self.sabotage_dir.lock().unwrap().take() {
                        std::fs::remove_dir_all(&dir).expect("remove sidecar dir");
                        std::fs::write(&dir, b"not a dir").expect("replace sidecar dir with file");
                    }
                    self.clock.advance_awake(Duration::from_millis(25));
                    self.clock.advance_boot(Duration::from_millis(25));
                    Ok(json!({ "ok": true }))
                }
                CoreCommand::RevertFanProfiles => Err(ActionError::non_retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "simulated revert failure",
                )),
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let sidecar_dir = tmp.path().join("sidecar_dir");
    std::fs::create_dir_all(&sidecar_dir).expect("create dir");
    let sidecar_path = sidecar_dir.join("idem.json");

    let clock = Arc::new(MockDeterministicClock::new(
        [0x20; 16],
        1_000_000_000,
        1_000_000_000,
        1_000_000_000,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let b_entered = Arc::new(Barrier::new(2));
    let a_done = Arc::new(Barrier::new(2));
    let exec = Arc::new(
        ActionExecutor::with_hardware_port(
            Arc::clone(&store),
            Arc::new(LeaseManager::default()),
            arbiter,
            Arc::new(CapabilityRegistry::default()),
            Arc::new(EventBus::new()),
            Arc::clone(&clock) as Arc<dyn DeterministicClock>,
            false,
            Arc::new(DualThreadPort {
                clock: Arc::clone(&clock),
                b_entered: Arc::clone(&b_entered),
                a_done: Arc::clone(&a_done),
                sabotage_dir: std::sync::Mutex::new(Some(sidecar_dir.clone())),
            }),
        )
        .with_idempotency_store(&sidecar_path)
        .expect("attach sidecar"),
    );

    let snap_epoch_before = store.load().unknown_outcome_epoch;
    let exec_b = Arc::clone(&exec);
    let handle_b = std::thread::spawn(move || {
        exec_b.execute(make_env(
            2003,
            admin_auth(),
            ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 50 }),
            None,
        ))
    });

    // Wait until Thread B has snapshotted prev_unknown and entered set_display_brightness.
    b_entered.wait();

    let mut env_a = make_env(
        2002,
        admin_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(10),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    );
    env_a.request.idempotency_key = Some("w20-02-key".to_string());
    let resp_a = exec.execute(env_a);
    assert!(matches!(
        resp_a.outcome,
        ActionOutcome::PartiallyApplied { .. }
    ));
    assert!(
        store.load().unknown_outcome_epoch > snap_epoch_before,
        "snapshot unknown_outcome_epoch must still advance for ProfileTxEngine isolation"
    );

    // Release Thread B now that Thread A's sidecar persist failure has committed.
    a_done.wait();
    let resp_b = handle_b.join().expect("thread B join");
    assert!(
        matches!(resp_b.outcome, ActionOutcome::Rejected { .. }),
        "concurrent unrelated action must stay Rejected rather than being falsely promoted to OutcomeUnknown, got {:?}",
        resp_b.outcome
    );
}

#[test]
fn w20_08_p0_pending_released_before_in_flight_clear_and_claim_ownership() {
    use ucc_daemon_core::{ArbiterPriority, HardwareDomain};

    let arbiter = HardwareArbiter::new(ArbiterLimits::default());
    arbiter.claim_ownership().expect("initial claim");
    for _ in 0..32 {
        let res = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_secs(1),
            |_token| 42u32,
        );
        assert_eq!(res.expect("p0 task"), 42);
        arbiter.claim_ownership().expect(
            "claim_ownership immediately after P0Safety completion must observe p0_pending == 0",
        );
    }
}

#[test]
fn w21_01_journal_dispatched_to_superseded_is_unresolved_fail_closed() {
    use ucc_contracts::{JournalEntry, OpId, ResourceKey, ResourceValue, WriteState};
    use ucc_daemon_core::{JournalTransactionGuard, TxJournal};

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let path = tmp.path().join("w21_01_journal.jsonl");
    let journal = TxJournal::new(&path);
    let intent = JournalEntry {
        op_id: OpId(1),
        resource: ResourceKey::new("ec.w21_01"),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::U64(0),
        target_value: ResourceValue::U64(1),
        state: WriteState::NotStarted,
    };
    let mut guard = JournalTransactionGuard::begin(&journal, 1, vec![intent]).expect("begin");
    guard.mark_dispatched().expect("mark_dispatched");
    guard
        .finish_all_with_state(WriteState::Superseded)
        .expect("finish superseded");

    let report = TxJournal::new(&path).replay_and_recover().expect("replay");
    assert!(
        report.unresolved_tx_ids.contains(&1),
        "Dispatched -> Superseded must fail closed as unresolved rather than rewriting to ConfirmedNotApplied"
    );
    let store = running_store();
    let _engine = ucc_daemon_core::tx::ProfileTxEngine::new(
        Arc::clone(&store),
        Arc::new(TxJournal::new(&path)),
    );
    assert!(
        store.load().applied.durability_unknown,
        "ProfileTxEngine::new must latch durability_unknown on Dispatched -> Superseded recovery"
    );
}

#[test]
fn w22_01_tx_engine_fails_closed_after_u64_max_without_wraparound() {
    use ucc_contracts::{
        CasOutcome, JournalEntry, OpId, ResourceKey, ResourceValue, TxOutcome, WriteState,
    };
    use ucc_daemon_core::tx::{
        PersistOutcome, ProfileTxEngine, StepApplyOutcome, StepError, TxJournal, TxRequest, TxStep,
    };
    use ucc_daemon_core::HardwareDomain;

    struct OkStep;
    impl TxStep for OkStep {
        fn resource_key(&self) -> ResourceKey {
            ResourceKey::new("ec.w22_01")
        }
        fn domain(&self) -> HardwareDomain {
            HardwareDomain::Ec
        }
        fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
            Ok(ResourceValue::U64(0))
        }
        fn apply(&self) -> Result<StepApplyOutcome, StepError> {
            Ok(StepApplyOutcome::Applied {
                target_value: ResourceValue::U64(1),
            })
        }
        fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
            Ok(())
        }
        fn compensate(
            &self,
            _baseline: &ResourceValue,
            _target: &ResourceValue,
            _expected_resource_rev: u64,
        ) -> CasOutcome {
            CasOutcome::Swapped
        }
        fn reconcile_with_winner(
            &self,
            _winner_gen: u64,
            _winner_value: &ResourceValue,
        ) -> Result<(), StepError> {
            Ok(())
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let journal = Arc::new(TxJournal::new(tmp.path().join("w22_01.jsonl")));
    journal
        .append_durable(
            u64::MAX - 1,
            &JournalEntry {
                op_id: OpId(1),
                resource: ResourceKey::new("ec.w22_01"),
                expected_resource_rev: 0,
                baseline_value: ResourceValue::U64(0),
                target_value: ResourceValue::U64(1),
                state: WriteState::ConfirmedApplied,
            },
        )
        .expect("seed u64::MAX - 1");

    let store = running_store();
    let engine = ProfileTxEngine::new(Arc::clone(&store), Arc::clone(&journal));

    // ReadOnlyPreview must not consume the final u64::MAX tx_id.
    let preview = engine.execute(
        TxRequest {
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 1_000,
            read_only_preview: true,
            software_only: false,
            target_profile_id: "quiet".to_string(),
            steps: vec![Box::new(OkStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(preview.outcome, TxOutcome::RolledBack));
    assert_eq!(preview.tx_id, 0);

    // First real execution consumes u64::MAX cleanly.
    let at_max = engine.execute(
        TxRequest {
            generation: 2,
            expected_resource_rev: 0,
            now_awake_ns: 2_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "balanced".to_string(),
            steps: vec![Box::new(OkStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(at_max.outcome, TxOutcome::Committed));
    assert_eq!(at_max.tx_id, u64::MAX);

    // Next execution must fail closed instead of wrapping tx_id to 0.
    let exhausted = engine.execute(
        TxRequest {
            generation: 3,
            expected_resource_rev: 0,
            now_awake_ns: 3_000,
            read_only_preview: false,
            software_only: false,
            target_profile_id: "performance".to_string(),
            steps: vec![Box::new(OkStep)],
        },
        || PersistOutcome::Durable,
    );
    assert!(matches!(exhausted.outcome, TxOutcome::Unknown));
    assert_eq!(exhausted.tx_id, 0);
    assert!(exhausted.durability_unknown);
    assert!(exhausted.mode_reapply_pending);
    assert!(store.load().applied.durability_unknown);

    let replay = journal.replay_and_recover().expect("replay");
    assert_eq!(replay.max_tx_id, u64::MAX);
    assert!(replay.unresolved_tx_ids.is_empty());
}

#[test]
fn w22_02_temp_fan_release_uses_internal_reconciler_auth_for_privileged_fallback() {
    use ucc_daemon_core::CapabilityRegistry;

    #[derive(Default)]
    struct AuthCheckingFanPort {
        calls: Mutex<Vec<(String, CallerPrincipal, PrivilegeLevel, bool)>>,
    }

    impl ActionHardwarePort for AuthCheckingFanPort {
        fn execute_domain_command(
            &self,
            cmd: &CoreCommand,
            auth: &AuthContext,
            session: Option<&SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            let required = ActionPayload::Core(cmd.clone()).required_privilege();
            if auth.granted < required {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::AuthDenied,
                    format!("requires {:?}, got {:?}", required, auth.granted),
                ));
            }
            let kind = match cmd {
                CoreCommand::ApplyFanProfiles { .. } => "apply_fan_profiles",
                CoreCommand::RevertFanProfiles => "revert_fan_profiles",
                _ => "other",
            };
            self.calls.lock().unwrap().push((
                kind.to_string(),
                auth.principal.clone(),
                auth.granted,
                session.is_some(),
            ));
            Ok(json!({ "ok": true }))
        }
    }

    let clock = Arc::new(MockDeterministicClock::new(
        [0x22; 16],
        10_000_000_000,
        10_000_000_000,
        10_000_000_000,
    ));
    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let port = Arc::new(AuthCheckingFanPort::default());
    let exec = ActionExecutor::with_hardware_port(
        store,
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        clock,
        false,
        port.clone(),
    );

    let user_auth = AuthContext {
        principal: CallerPrincipal::unix_uid(1000, Some(":1.1000".to_string())),
        granted: PrivilegeLevel::Control,
        trust_zone: TrustZone::Zone3UserSession,
    };
    let user_session = SessionIdentity {
        connection_id: ":1.1000".to_string(),
        generation: 1,
        principal: "uid:1000".to_string(),
    };

    // 1. Principal A (ManageHardware) acquires a TempFanCurves lease requiring ManageHardware
    //    (contains a custom pump curve).
    let priv_payload = json!({
        "tableCPU": [{"temp": 50, "speed": 40}, {"temp": 90, "speed": 100}],
        "tablePump": [{"temp": 50, "speed": 2}, {"temp": 80, "speed": 3}]
    });
    assert_eq!(
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: priv_payload.clone(),
        })
        .required_privilege(),
        PrivilegeLevel::ManageHardware
    );
    let r1 = exec.execute(make_env(
        2201,
        admin_auth(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: priv_payload,
        }),
        None,
    ));
    assert!(
        matches!(r1.outcome, ActionOutcome::Applied { .. }),
        "{r1:?}"
    );

    // 2. Principal B (Control) acquires a newer Control-level TempFanCurves lease.
    let mut env2 = make_env(
        2202,
        user_auth.clone(),
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": VALID_FAN_CURVE_A }),
        }),
        None,
    );
    env2.session = Some(user_session.clone());
    let r2 = exec.execute(env2);
    let l2_id = match r2.outcome {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().expect("lease_id"),
        other => panic!("expected Applied for L2, got {other:?}"),
    };

    // 3. Principal B (Control) releases L2 -> fallback to L1 (ManageHardware) must succeed
    //    via lease_reconciler internal_auth rather than failing with AuthDenied.
    let mut env3 = make_env(
        2203,
        user_auth,
        ActionPayload::Core(CoreCommand::ReleaseLease { lease_id: l2_id }),
        None,
    );
    env3.session = Some(user_session);
    let r3 = exec.execute(env3);
    assert!(
        matches!(r3.outcome, ActionOutcome::Applied { .. }),
        "ReleaseLease fallback to privileged TempFanCurves must use lease_reconciler auth, got {r3:?}"
    );

    let calls = port.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].0, "apply_fan_profiles");
    assert_eq!(calls[2].1, CallerPrincipal::internal("lease_reconciler"));
    assert_eq!(calls[2].2, PrivilegeLevel::ManageHardware);
    assert!(
        !calls[2].3,
        "reconciler fallback must not attach releasing caller's session"
    );
}
