// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for Wave 6 F2 defects: W6-09, W6-10, and W6-11.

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
    let ops = port.ops.lock().unwrap();
    assert_eq!(
        ops.iter().filter(|op| op.as_str() == "revert").count(),
        1,
        "reconcile must not issue duplicate RevertFanProfiles after direct RevertFanProfiles: {ops:?}"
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
