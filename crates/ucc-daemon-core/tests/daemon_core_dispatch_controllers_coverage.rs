// SPDX-License-Identifier: GPL-3.0-or-later
//! Targeted coverage tests for `executor_dispatch`, `executor_leases`, and `controllers`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CapabilitySnapshot, CoreCommand, LeaseResource,
    LeaseScope, LeaseSpec, PrivilegeLevel, SessionIdentity, TrustZone, CONTRACT_VERSION,
    MAX_ACTION_REQUEST_BYTES,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, CoolingController,
    CpuDomainController, DisplayDeviceController, EventBus, HardwareArbiter, HardwareDomain,
    HardwareHealth, LeaseManager, LeaseQuotas, LightingController, StateSnapshot, StateStore,
    TransitionStatus,
};

struct FaultPort {
    state_store: Arc<StateStore>,
    calls: Mutex<Vec<String>>,
    fail: AtomicBool,
    bump_unknown: AtomicBool,
    set_reapply_pending: AtomicBool,
}

impl FaultPort {
    fn new(state_store: Arc<StateStore>) -> Self {
        Self {
            state_store,
            calls: Mutex::new(Vec::new()),
            fail: AtomicBool::new(false),
            bump_unknown: AtomicBool::new(false),
            set_reapply_pending: AtomicBool::new(false),
        }
    }

    fn maybe_fail(&self, op: &str) -> Result<(), ActionError> {
        self.calls.lock().unwrap().push(op.to_string());
        if self.fail.load(Ordering::Acquire) {
            if self.bump_unknown.load(Ordering::Acquire) {
                self.state_store.commit_transition(|st| {
                    st.mark_unknown_outcome();
                });
            }
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                format!("injected failure on {op}"),
            ));
        }
        if self.set_reapply_pending.load(Ordering::Acquire) {
            self.state_store.commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
            });
        }
        Ok(())
    }
}

impl ActionHardwarePort for FaultPort {
    fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
        self.maybe_fail(&format!("brightness:{percent}"))
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), ActionError> {
        self.maybe_fail(&format!("webcam:{enabled}"))
    }

    fn set_fn_lock_status(&self, enabled: bool) -> Result<(), ActionError> {
        self.maybe_fail(&format!("fn_lock:{enabled}"))
    }

    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.maybe_fail(&format!("apply_temp:{profile_id}"))
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        self.maybe_fail("clear_temp")
    }

    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        let id = ActionPayload::Core(cmd.clone()).action_id_str();
        self.maybe_fail(&format!("domain:{id}"))?;
        Ok(json!({ "ok": id }))
    }
}

#[allow(clippy::type_complexity)]
fn make_exec(
    bind_port: bool,
) -> (
    ActionExecutor,
    Arc<StateStore>,
    Arc<LeaseManager>,
    Arc<MockDeterministicClock>,
    Option<Arc<FaultPort>>,
) {
    let ss = Arc::new(StateStore::new(StateSnapshot::default()));
    let lm = Arc::new(LeaseManager::new(LeaseQuotas::default()));
    let caps = Arc::new(CapabilityRegistry::new(CapabilitySnapshot::default()));
    let bus = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [1u8; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let (exec, port) = if bind_port {
        let p = Arc::new(FaultPort::new(Arc::clone(&ss)));
        let e = ActionExecutor::with_hardware_port(
            Arc::clone(&ss),
            Arc::clone(&lm),
            arb,
            caps,
            bus,
            clock.clone() as Arc<dyn DeterministicClock>,
            false,
            p.clone(),
        );
        (e, Some(p))
    } else {
        let e = ActionExecutor::new(
            Arc::clone(&ss),
            Arc::clone(&lm),
            arb,
            caps,
            bus,
            clock.clone() as Arc<dyn DeterministicClock>,
            false,
        );
        (e, None)
    };
    (exec, ss, lm, clock, port)
}

fn run_cmd(exec: &ActionExecutor, env: ActionEnvelope) -> ActionOutcome {
    exec.execute(env).outcome
}

fn make_env(
    corr: u64,
    cmd: CoreCommand,
    principal: CallerPrincipal,
    session: Option<SessionIdentity>,
    lease: Option<LeaseSpec>,
) -> ActionEnvelope {
    let payload = ActionPayload::Core(cmd);
    ActionEnvelope {
        correlation_id: corr,
        request: ActionRequest {
            id: payload.action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload,
            lease,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.10".to_string(),
            uid: principal.uid.unwrap_or(1000),
        },
        auth: AuthContext {
            principal,
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone3UserSession,
        },
        session,
    }
}

#[test]
fn dispatch_command_covers_unbound_unknown_and_reapply_pending_paths() {
    let admin = CallerPrincipal::unix_uid(0, Some(":1.1".to_string()));

    // 1. Unbound hardware port rejects all hardware commands cleanly
    let (unbound_exec, _, _, _, _) = make_exec(false);
    for (i, cmd) in [
        CoreCommand::SetSensorDataCollectionStatus { enabled: true },
        CoreCommand::SetModeButtonAction {
            action: "firmware".to_string(),
        },
        CoreCommand::SetFnLockStatus { enabled: true },
        CoreCommand::ApplyProfile {
            profile_json: r#"{"id":"p1"}"#.to_string(),
        },
        CoreCommand::SetActiveProfile {
            profile_id: "balanced".to_string(),
        },
        CoreCommand::SetTempProfile {
            profile_id: "perf".to_string(),
        },
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(5_000),
            payload: json!({"tableCPU": [{"temp": 50, "speed": 50}]}),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let out = run_cmd(
            &unbound_exec,
            make_env(
                i as u64 + 1,
                cmd,
                admin.clone(),
                Some(SessionIdentity::new(":1.1", 1, "uid:0")),
                None,
            ),
        );
        assert!(
            matches!(
                out,
                ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::CapabilityUnavailable
            ),
            "expected CapabilityUnavailable for unbound port, got {out:?}"
        );
    }

    // 2. Bound port: happy paths, deterministic errors, OutcomeUnknown, PartiallyApplied
    let (exec, ss, _lm, _clock, port) = make_exec(true);
    let port = port.unwrap();

    // SetSensorDataCollectionStatus, SetModeButtonAction, SetFnLockStatus happy paths
    for (corr, cmd) in [
        (
            10,
            CoreCommand::SetSensorDataCollectionStatus { enabled: false },
        ),
        (
            11,
            CoreCommand::SetModeButtonAction {
                action: "cycle_profiles".to_string(),
            },
        ),
        (12, CoreCommand::SetFnLockStatus { enabled: true }),
        (
            13,
            CoreCommand::ApplyFanProfiles {
                fan_profiles_json: r#"{"tableCPU":[{"temp":50,"speed":50}]}"#.to_string(),
            },
        ),
        (14, CoreCommand::RevertFanProfiles),
    ] {
        let out = run_cmd(&exec, make_env(corr, cmd, admin.clone(), None, None));
        assert!(matches!(out, ActionOutcome::Applied { .. }), "{out:?}");
    }
    assert!(!ss.load().desired.sensor_data_collection);
    assert_eq!(ss.load().desired.mode_button_action, "cycle_profiles");
    assert_eq!(ss.load().desired.fn_lock_overlay, Some(true));

    // Deterministic errors vs OutcomeUnknown across SetSensorDataCollectionStatus, SetModeButtonAction, SetWebcam, SetFnLockStatus, ApplyProfile
    port.fail.store(true, Ordering::Release);
    for (corr, cmd) in [
        (
            20,
            CoreCommand::SetSensorDataCollectionStatus { enabled: true },
        ),
        (
            21,
            CoreCommand::SetModeButtonAction {
                action: "firmware".to_string(),
            },
        ),
        (22, CoreCommand::SetWebcam { enabled: false }),
        (23, CoreCommand::SetFnLockStatus { enabled: false }),
        (
            24,
            CoreCommand::ApplyProfile {
                profile_json: r#"{"id":"p1"}"#.to_string(),
            },
        ),
    ] {
        port.bump_unknown.store(false, Ordering::Release);
        let rej = run_cmd(
            &exec,
            make_env(corr, cmd.clone(), admin.clone(), None, None),
        );
        assert!(matches!(rej, ActionOutcome::Rejected(_)), "{rej:?}");

        port.bump_unknown.store(true, Ordering::Release);
        let unk = run_cmd(&exec, make_env(corr + 100, cmd, admin.clone(), None, None));
        assert!(
            matches!(unk, ActionOutcome::OutcomeUnknown { .. }),
            "{unk:?}"
        );
    }

    // Reset state & test ApplyProfile PartiallyApplied when mode_reapply_pending=true
    port.fail.store(false, Ordering::Release);
    port.bump_unknown.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
    });
    port.set_reapply_pending.store(true, Ordering::Release);
    let partial = run_cmd(
        &exec,
        make_env(
            200,
            CoreCommand::ApplyProfile {
                profile_json: r#"{"id":"p1"}"#.to_string(),
            },
            admin.clone(),
            None,
            None,
        ),
    );
    assert!(
        matches!(partial, ActionOutcome::PartiallyApplied { .. }),
        "{partial:?}"
    );
    port.set_reapply_pending.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        st.applied.mode_reapply_pending = false;
    });

    // ManagePluginReserved rejected in pre-auth
    let mp = run_cmd(
        &exec,
        make_env(
            201,
            CoreCommand::ManagePluginReserved {
                plugin_id: "p".to_string(),
            },
            admin,
            None,
            None,
        ),
    );
    assert!(matches!(
        mp,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::UnsupportedInVersion
    ));
}

#[test]
fn executor_leases_temp_profile_fan_curves_and_reconcile_edge_cases() {
    let user_a = CallerPrincipal::unix_uid(1000, Some(":1.10".to_string()));
    let user_b = CallerPrincipal::unix_uid(1001, Some(":1.11".to_string()));
    let sess_a = Some(SessionIdentity::new(":1.10", 1, "uid:1000"));
    let sess_b = Some(SessionIdentity::new(":1.11", 1, "uid:1001"));

    let (exec, ss, _lm, clock, port) = make_exec(true);
    let port = port.unwrap();
    ss.commit_transition(|st| {
        st.desired.active_profile_id = "balanced".to_string();
        st.desired.base_profile_id = String::new();
    });

    // 1. SetTempProfile with OutcomeUnknown preserves base_profile_id
    port.fail.store(true, Ordering::Release);
    port.bump_unknown.store(true, Ordering::Release);
    let out = run_cmd(
        &exec,
        make_env(
            1,
            CoreCommand::SetTempProfile {
                profile_id: "perf".to_string(),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(out, ActionOutcome::OutcomeUnknown { .. }));
    assert_eq!(ss.load().desired.base_profile_id, "balanced");

    // Reset state
    port.fail.store(false, Ordering::Release);
    port.bump_unknown.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
        st.desired.active_profile_id = "balanced".to_string();
        st.desired.base_profile_id = "balanced".to_string();
    });

    // 2. ClearTempProfile with no active lease commits cleanly (revoked_count=0)
    let _ = run_cmd(
        &exec,
        make_env(
            2,
            CoreCommand::ClearTempProfile,
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    let clr0 = run_cmd(
        &exec,
        make_env(
            3,
            CoreCommand::ClearTempProfile,
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(clr0, ActionOutcome::Applied { .. }), "{clr0:?}");

    // 3. SetTempProfile with mode_reapply_pending -> PartiallyApplied, then ClearTempProfile failure (deterministic + unknown) & PartiallyApplied
    port.set_reapply_pending.store(true, Ordering::Release);
    let set_partial = run_cmd(
        &exec,
        make_env(
            4,
            CoreCommand::SetTempProfile {
                profile_id: "gaming".to_string(),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(
        set_partial,
        ActionOutcome::PartiallyApplied { .. }
    ));

    // ClearTempProfile deterministic failure rolls back lease
    port.set_reapply_pending.store(false, Ordering::Release);
    port.fail.store(true, Ordering::Release);
    let clr_fail = run_cmd(
        &exec,
        make_env(
            5,
            CoreCommand::ClearTempProfile,
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(clr_fail, ActionOutcome::Rejected(_)));

    // ClearTempProfile OutcomeUnknown
    port.bump_unknown.store(true, Ordering::Release);
    let clr_unk = run_cmd(
        &exec,
        make_env(
            6,
            CoreCommand::ClearTempProfile,
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(clr_unk, ActionOutcome::OutcomeUnknown { .. }));

    // ClearTempProfile succeeds with mode_reapply_pending -> PartiallyApplied
    port.fail.store(false, Ordering::Release);
    port.bump_unknown.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
        st.applied.mode_reapply_pending = true;
    });
    // Re-acquire temp profile first
    let _ = run_cmd(
        &exec,
        make_env(
            7,
            CoreCommand::SetTempProfile {
                profile_id: "gaming2".to_string(),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    let clr_partial = run_cmd(
        &exec,
        make_env(
            8,
            CoreCommand::ClearTempProfile,
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(
        clr_partial,
        ActionOutcome::PartiallyApplied { .. }
    ));
    ss.commit_transition(|st| {
        st.applied.mode_reapply_pending = false;
    });

    // 4. AcquireLease(TempProfile) missing profile_id -> ValidationError
    let bad_tp = run_cmd(
        &exec,
        make_env(
            9,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
                payload: json!({"other": 1}),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(
        bad_tp,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::ValidationError
    ));

    // 5. AcquireLease(TempProfile) valid + ReleaseLease with durability_unknown (non-owner NotOwner, owner Blocked)
    let tp_acq = run_cmd(
        &exec,
        make_env(
            10,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(60_000),
                payload: json!({"profile_id": "turbo"}),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    let tp_lease_id = match tp_acq {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("expected Applied, got {other:?}"),
    };

    // Set durability_unknown: SetTempProfile, ClearTempProfile, AcquireLease(TempProfile), SetActiveProfile, ReleaseLease(TempProfile) all blocked
    ss.commit_transition(|st| {
        st.applied.durability_unknown = true;
    });
    assert!(matches!(
        run_cmd(&exec, make_env(
            11,
            CoreCommand::ReleaseLease {
                lease_id: tp_lease_id
            },
            user_b.clone(),
            sess_b.clone(),
            None,
        )),
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::AuthDenied
    ));
    assert!(matches!(
        run_cmd(&exec, make_env(
            12,
            CoreCommand::ReleaseLease {
                lease_id: tp_lease_id
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        )),
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert!(matches!(
        run_cmd(&exec, make_env(
            13,
            CoreCommand::SetTempProfile {
                profile_id: "x".to_string()
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        )),
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert!(matches!(
        run_cmd(&exec, make_env(
            14,
            CoreCommand::ClearTempProfile,
            user_a.clone(),
            sess_a.clone(),
            None,
        )),
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert!(matches!(
        run_cmd(&exec, make_env(
            15,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({"profile_id": "x"}),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        )),
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert!(matches!(
        run_cmd(&exec, make_env(
            16,
            CoreCommand::SetActiveProfile {
                profile_id: "x".to_string()
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        )),
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    ss.commit_transition(|st| {
        st.applied.durability_unknown = false;
    });

    // Release TempProfile lease: deterministic fail (rolls back), unknown fail, PartiallyApplied
    port.fail.store(true, Ordering::Release);
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                17,
                CoreCommand::ReleaseLease {
                    lease_id: tp_lease_id
                },
                user_a.clone(),
                sess_a.clone(),
                None,
            )
        ),
        ActionOutcome::Rejected(_)
    ));
    port.bump_unknown.store(true, Ordering::Release);
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                18,
                CoreCommand::ReleaseLease {
                    lease_id: tp_lease_id
                },
                user_a.clone(),
                sess_a.clone(),
                None,
            )
        ),
        ActionOutcome::OutcomeUnknown { .. }
    ));
    port.fail.store(false, Ordering::Release);
    port.bump_unknown.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
        st.applied.mode_reapply_pending = true;
    });
    // Re-acquire and release with mode_reapply_pending
    let tp_acq2 = run_cmd(
        &exec,
        make_env(
            19,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(60_000),
                payload: json!({"profile_id": "turbo2"}),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    let tp_lease_id2 = match tp_acq2 {
        ActionOutcome::PartiallyApplied { details } => {
            details["data"]["lease_id"].as_u64().unwrap()
        }
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("unexpected {other:?}"),
    };
    let rel_partial = run_cmd(
        &exec,
        make_env(
            20,
            CoreCommand::ReleaseLease {
                lease_id: tp_lease_id2,
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    assert!(matches!(
        rel_partial,
        ActionOutcome::PartiallyApplied { .. }
    ));
    ss.commit_transition(|st| {
        st.applied.mode_reapply_pending = false;
    });

    // Release unknown lease id -> Rejected
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                21,
                CoreCommand::ReleaseLease { lease_id: 999_999 },
                user_a.clone(),
                sess_a.clone(),
                None,
            )
        ),
        ActionOutcome::Rejected(_)
    ));

    // 6. TempFanCurves: AcquireLease deterministic fail + OutcomeUnknown, two leases + release falls back to first, release fail + unknown
    port.fail.store(true, Ordering::Release);
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                22,
                CoreCommand::AcquireLease {
                    resource: LeaseResource::TempFanCurves,
                    scope: LeaseScope::SessionBound,
                    ttl_ms: Some(10_000),
                    payload: json!({"tableCPU": [{"temp": 50, "speed": 60}]}),
                },
                user_a.clone(),
                sess_a.clone(),
                None,
            )
        ),
        ActionOutcome::Rejected(_)
    ));
    port.bump_unknown.store(true, Ordering::Release);
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                23,
                CoreCommand::AcquireLease {
                    resource: LeaseResource::TempFanCurves,
                    scope: LeaseScope::SessionBound,
                    ttl_ms: Some(10_000),
                    payload: json!({"tableCPU": [{"temp": 50, "speed": 60}]}),
                },
                user_a.clone(),
                sess_a.clone(),
                None,
            )
        ),
        ActionOutcome::OutcomeUnknown { .. }
    ));
    port.fail.store(false, Ordering::Release);
    port.bump_unknown.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
    });

    // Acquire 2 TempFanCurves leases (user_a and user_b) so releasing user_b falls back to user_a
    let fan_a = run_cmd(
        &exec,
        make_env(
            24,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(10_000),
                payload: json!({"tableCPU": [{"temp": 50, "speed": 55}]}),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    let fan_a_id = match fan_a {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("{other:?}"),
    };
    let fan_b = run_cmd(
        &exec,
        make_env(
            25,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(10_000),
                payload: json!({"tableCPU": [{"temp": 50, "speed": 75}]}),
            },
            user_b.clone(),
            sess_b.clone(),
            None,
        ),
    );
    let fan_b_id = match fan_b {
        ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
        other => panic!("{other:?}"),
    };

    // Release fan_b with deterministic error (rolls back) and OutcomeUnknown, then succeed (applies fan_a)
    port.fail.store(true, Ordering::Release);
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                26,
                CoreCommand::ReleaseLease { lease_id: fan_b_id },
                user_b.clone(),
                sess_b.clone(),
                None,
            )
        ),
        ActionOutcome::Rejected(_)
    ));
    port.bump_unknown.store(true, Ordering::Release);
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                27,
                CoreCommand::ReleaseLease { lease_id: fan_b_id },
                user_b.clone(),
                sess_b.clone(),
                None,
            )
        ),
        ActionOutcome::OutcomeUnknown { .. }
    ));
    port.fail.store(false, Ordering::Release);
    port.bump_unknown.store(false, Ordering::Release);
    ss.commit_transition(|st| {
        *st.transition_status = TransitionStatus::Converged;
    });
    // Release fan_a cleanly
    assert!(matches!(
        run_cmd(
            &exec,
            make_env(
                28,
                CoreCommand::ReleaseLease { lease_id: fan_a_id },
                user_a.clone(),
                sess_a.clone(),
                None,
            )
        ),
        ActionOutcome::Applied { .. }
    ));

    // 7. PowerInhibit & Custom lease acquire + release
    for (corr, res) in [
        (29, LeaseResource::PowerInhibit),
        (30, LeaseResource::Custom("custom_slot".to_string())),
    ] {
        let acq = run_cmd(
            &exec,
            make_env(
                corr,
                CoreCommand::AcquireLease {
                    resource: res,
                    scope: LeaseScope::SessionBound,
                    ttl_ms: Some(10_000),
                    payload: json!({}),
                },
                user_a.clone(),
                sess_a.clone(),
                None,
            ),
        );
        let lid = match acq {
            ActionOutcome::Applied { data, .. } => data["lease_id"].as_u64().unwrap(),
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            run_cmd(
                &exec,
                make_env(
                    corr + 10,
                    CoreCommand::ReleaseLease { lease_id: lid },
                    user_a.clone(),
                    sess_a.clone(),
                    None,
                )
            ),
            ActionOutcome::Applied { .. }
        ));
    }

    // 8. Reconcile in ReadOnlyPreview & with hardware error (PartialDegraded)
    let _ = run_cmd(
        &exec,
        make_env(
            41,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(500),
                payload: json!({"tableCPU": [{"temp": 50, "speed": 65}]}),
            },
            user_a.clone(),
            sess_a.clone(),
            None,
        ),
    );
    clock.advance_awake(std::time::Duration::from_millis(1_000));
    exec.set_read_only_preview(true);
    let _ = exec.reconcile_expired_leases();
    exec.set_read_only_preview(false);

    // Trigger reconcile failure with degrade_on_error=true -> PartialDegraded
    let _ = run_cmd(
        &exec,
        make_env(
            42,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(500),
                payload: json!({"tableCPU": [{"temp": 50, "speed": 70}]}),
            },
            user_a,
            sess_a,
            None,
        ),
    );
    clock.advance_awake(std::time::Duration::from_millis(1_000));
    port.fail.store(true, Ordering::Release);
    let _ = exec.reconcile_expired_leases();
    assert_eq!(
        ss.load().transition_status,
        TransitionStatus::PartialDegraded
    );
}

#[test]
fn controllers_cover_error_poison_and_lid_state_paths() {
    let ss = Arc::new(StateStore::new(StateSnapshot::default()));
    let arb = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arb.claim_ownership().expect("claim");

    // LightingController: custom_profile, save_custom_profile bounds, on_lid_state_changed, EC/HID errors
    let lighting = LightingController::new(Arc::clone(&arb), Arc::clone(&ss));
    assert!(lighting.custom_profile("missing").is_none());
    assert!(lighting
        .save_custom_profile(String::new(), "{}".to_string())
        .is_err());
    assert!(lighting
        .save_custom_profile("x".repeat(257), "{}".to_string())
        .is_err());
    assert!(lighting
        .save_custom_profile("big".to_string(), "a".repeat(MAX_ACTION_REQUEST_BYTES + 1))
        .is_err());
    assert!(lighting
        .save_custom_profile("ok".to_string(), "{}".to_string())
        .is_ok());
    assert_eq!(lighting.custom_profile("ok").as_deref(), Some("{}"));

    // Lid close/open state preservation
    assert!(lighting
        .on_lid_state_changed(true, Some("state1".to_string()))
        .is_none());
    assert!(lighting
        .on_lid_state_changed(true, Some("state2".to_string()))
        .is_none());
    assert_eq!(
        lighting.on_lid_state_changed(false, None).as_deref(),
        Some("state1")
    );
    assert!(lighting.on_lid_state_changed(false, None).is_none());

    // EC failure and HID failure in apply_lightbar
    assert!(lighting
        .apply_lightbar(100, || Err("ec err".to_string()), || Ok(()))
        .is_err());
    assert!(lighting
        .apply_lightbar(200, || Ok(()), || Err("hid err".to_string()))
        .is_err());

    // DisplayDeviceController: hw error & lid no-op
    let display = DisplayDeviceController::new(Arc::clone(&arb), Arc::clone(&ss));
    assert!(display.set_brightness(101, 100, |_| Ok(())).is_err());
    assert!(display
        .set_brightness(50, 100, |_| Err("disp err".to_string()))
        .is_err());
    let rev1 = display.set_lid_closed(true);
    let rev2 = display.set_lid_closed(true);
    assert_eq!(rev1, rev2);

    // CoolingController: hw error
    let cooling = CoolingController::new(Arc::clone(&arb), Arc::clone(&ss));
    assert!(cooling
        .set_water_cooler_pump_voltage(0, 100, |_| Err("ble err".to_string()))
        .is_err());

    // Shutdown arbiter so all domains reject with Shutdown -> covers arbiter error paths in all 4 controllers
    arb.shutdown_workers();
    assert!(lighting.apply_lightbar(300, || Ok(()), || Ok(())).is_err());
    let cpu = CpuDomainController::new(Arc::clone(&arb), Arc::clone(&ss));
    assert!(cpu.apply_cpu_policy(300, || Ok(())).is_err());
    assert!(display.set_brightness(50, 300, |_| Ok(())).is_err());
    assert!(cooling
        .set_water_cooler_pump_voltage(0, 300, |_| Ok(()))
        .is_err());
    assert_eq!(
        arb.domain_health(HardwareDomain::HidLighting),
        HardwareHealth::Healthy
    );
}
