// SPDX-License-Identifier: GPL-3.0-or-later
//! Contract tests for `ActionHardwarePort` dispatch in `ActionExecutor` (issues #34 and #35).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, LeaseResource, LeaseScope, LeaseSpec,
    PrivilegeLevel, SessionIdentity, TrustZone, CONTRACT_VERSION,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, LeaseManager, StateStore, TransitionStatus,
};

#[derive(Default)]
struct RecordingHardwarePort {
    calls: Mutex<Vec<String>>,
    fail_hardware: AtomicBool,
}

impl RecordingHardwarePort {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ActionHardwarePort for RecordingHardwarePort {
    fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("brightness:{percent}"));
        if self.fail_hardware.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected display brightness I/O failure",
            ));
        }
        Ok(())
    }

    fn set_webcam(&self, enabled: bool) -> Result<(), ActionError> {
        self.calls.lock().unwrap().push(format!("webcam:{enabled}"));
        if self.fail_hardware.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected webcam I/O failure",
            ));
        }
        Ok(())
    }

    fn set_fn_lock_status(&self, enabled: bool) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("fn_lock:{enabled}"));
        if self.fail_hardware.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected fn_lock I/O failure",
            ));
        }
        Ok(())
    }

    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("temp_profile:{profile_id}"));
        if self.fail_hardware.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected temp profile hardware failure",
            ));
        }
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push("clear_temp_profile".to_string());
        if self.fail_hardware.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected clear temp profile hardware failure",
            ));
        }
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
        let action_id = ActionPayload::Core(cmd.clone()).action_id_str();
        self.calls
            .lock()
            .unwrap()
            .push(format!("domain:{action_id}"));
        if self.fail_hardware.load(Ordering::Acquire) {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                format!("injected domain failure for {action_id}"),
            ));
        }
        Ok(json!({ "dispatched": action_id }))
    }
}

fn make_env(corr: u64, cmd: CoreCommand, granted: PrivilegeLevel) -> ActionEnvelope {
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
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.42".to_string(),
            uid: 1000,
        },
        auth: AuthContext {
            principal: CallerPrincipal::unix_uid(1000, Some(":1.42".to_string())),
            granted,
            trust_zone: TrustZone::Zone3UserSession,
        },
        session: Some(SessionIdentity::new(":1.42", 1, "uid:1000")),
    }
}

#[test]
fn issue_34_unbound_executor_never_reports_fake_applied_for_hardware_actions() {
    let store = Arc::new(StateStore::default());
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().unwrap();
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new([0x22; 16], 1_000, 1_000, 1_000));

    let exec = ActionExecutor::new(
        Arc::clone(&store),
        leases,
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
    );

    // Issue #34 repro: SetWebcam(false), SetDisplayBrightness, SetFnLockStatus must reject with
    // CapabilityUnavailable (never fake Applied or synthetic write_through observation).
    for (corr, cmd) in [
        (1, CoreCommand::SetWebcam { enabled: false }),
        (2, CoreCommand::SetDisplayBrightness { percent: 55 }),
        (3, CoreCommand::SetFnLockStatus { enabled: true }),
    ] {
        let resp = exec.execute(make_env(corr, cmd, PrivilegeLevel::Control));
        assert!(
            matches!(
                resp.outcome,
                ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::CapabilityUnavailable
            ),
            "expected CapabilityUnavailable, got {:?}",
            resp.outcome
        );
    }

    let snap = store.load();
    assert_eq!(snap.desired.webcam_overlay, None);
    assert_eq!(snap.desired.display_brightness_overlay, None);
    assert_eq!(snap.desired.fn_lock_overlay, None);
    assert_eq!(snap.observed.ec_live.webcam_enabled.value().copied(), None);
    assert_eq!(
        snap.observed.ec_live.display_brightness.value().copied(),
        None
    );
    assert_eq!(snap.observed.ec_live.fn_lock_enabled.value().copied(), None);
}

#[test]
fn issue_34_and_35_bound_hardware_port_confirms_applied_and_propagates_failures() {
    let store = Arc::new(StateStore::default());
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().unwrap();
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new([0x33; 16], 5_000, 5_000, 5_000));
    let port = Arc::new(RecordingHardwarePort::default());

    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // 1. Hardware I/O failure rejects cleanly with ZERO state mutation and ZERO leaked lease.
    port.fail_hardware.store(true, Ordering::Release);
    let cam_fail = exec.execute(make_env(
        1,
        CoreCommand::SetWebcam { enabled: false },
        PrivilegeLevel::Control,
    ));
    assert!(matches!(
        cam_fail.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert_eq!(store.load().desired.webcam_overlay, None);
    assert_eq!(
        store
            .load()
            .observed
            .ec_live
            .webcam_enabled
            .value()
            .copied(),
        None
    );

    let temp_fail = exec.execute(make_env(
        2,
        CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        },
        PrivilegeLevel::Control,
    ));
    assert!(matches!(
        temp_fail.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert_eq!(
        leases.effective_lease(&LeaseResource::TempProfile, 5_000),
        None
    );
    assert_ne!(store.load().transition_status, TransitionStatus::Converged);

    // 2. When hardware port confirms Ok, state and observations update honestly.
    port.fail_hardware.store(false, Ordering::Release);
    let cam_ok = exec.execute(make_env(
        3,
        CoreCommand::SetWebcam { enabled: false },
        PrivilegeLevel::Control,
    ));
    assert!(matches!(cam_ok.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(store.load().desired.webcam_overlay, Some(false));
    assert_eq!(
        store
            .load()
            .observed
            .ec_live
            .webcam_enabled
            .value()
            .copied(),
        Some(false)
    );

    let temp_ok = exec.execute(make_env(
        4,
        CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        },
        PrivilegeLevel::Control,
    ));
    assert!(matches!(temp_ok.outcome, ActionOutcome::Applied { .. }));
    assert!(leases
        .effective_lease(&LeaseResource::TempProfile, 5_000)
        .is_some());

    // 3. Issue #35: representative domain commands route through ActionHardwarePort with auth checks.
    let denied = exec.execute(make_env(
        5,
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        PrivilegeLevel::Control,
    ));
    assert!(matches!(
        denied.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::AuthDenied
    ));

    let allowed = exec.execute(make_env(
        6,
        CoreCommand::SetChargeThresholds {
            start_percent: 40,
            end_percent: 80,
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(allowed.outcome, ActionOutcome::Applied { .. }));

    let active_prof = exec.execute(make_env(
        7,
        CoreCommand::SetActiveProfile {
            profile_id: "balanced".to_string(),
        },
        PrivilegeLevel::Control,
    ));
    assert!(matches!(active_prof.outcome, ActionOutcome::Applied { .. }));

    let calls = port.calls();
    assert!(calls.contains(&"webcam:false".to_string()));
    assert!(calls.contains(&"temp_profile:gaming".to_string()));
    assert!(calls.contains(&"domain:core.power.set_charge_thresholds".to_string()));
    assert!(calls.contains(&"domain:core.profile.set_active".to_string()));
    // AuthDenied command must never reach the hardware port before authorization!
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.as_str() == "domain:core.power.set_charge_thresholds")
            .count(),
        1
    );
}

struct HookedTempFanPort {
    calls: Mutex<Vec<String>>,
    on_apply_hook: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl HookedTempFanPort {
    fn new(hook: impl FnMut() + Send + 'static) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            on_apply_hook: Mutex::new(Some(Box::new(hook))),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ActionHardwarePort for HookedTempFanPort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        Ok(())
    }
    fn set_webcam(&self, _enabled: bool) -> Result<(), ActionError> {
        Ok(())
    }
    fn set_fn_lock_status(&self, _enabled: bool) -> Result<(), ActionError> {
        Ok(())
    }
    fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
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
        let action_id = ActionPayload::Core(cmd.clone()).action_id_str();
        self.calls
            .lock()
            .unwrap()
            .push(format!("domain:{action_id}"));
        if matches!(cmd, CoreCommand::ApplyFanProfiles { .. }) {
            let hook = self.on_apply_hook.lock().unwrap().take();
            if let Some(mut f) = hook {
                f();
            }
        }
        Ok(json!({ "dispatched": action_id }))
    }
}

fn make_temp_fan_lease_env(corr: u64, ttl_ms: u64) -> ActionEnvelope {
    let payload = ActionPayload::Core(CoreCommand::AcquireLease {
        resource: LeaseResource::TempFanCurves,
        scope: LeaseScope::ExplicitOrProfileBound,
        ttl_ms: Some(ttl_ms),
        payload: json!({ "fan_profiles_json": "{\"name\":\"boost\",\"tableCPU\":[{\"temp\":40,\"speed\":50}]}" }),
    });
    ActionEnvelope {
        correlation_id: corr,
        request: ActionRequest {
            id: payload.action_id(),
            schema_version: CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload,
            lease: None,
        },
        origin: ActionOrigin::Dbus {
            sender: ":1.77".to_string(),
            uid: 1000,
        },
        auth: AuthContext {
            principal: CallerPrincipal::unix_uid(1000, Some(":1.77".to_string())),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone3UserSession,
        },
        session: Some(SessionIdentity::new(":1.77", 1, "uid:1000")),
    }
}

#[test]
fn temp_fan_clear_epoch_reapplies_active_lease_after_concurrent_clear() {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| st.observed.lifecycle = ucc_contracts::LifecycleState::Running);
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().unwrap();
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [0x44; 16], 10_000, 10_000, 10_000,
    ));

    let exec_slot: Arc<Mutex<Option<Arc<ActionExecutor>>>> = Arc::new(Mutex::new(None));
    let exec_slot_hook = Arc::clone(&exec_slot);
    let port = Arc::new(HookedTempFanPort::new(move || {
        // Simulate an external HardwareArbiter(Ec) path (profile_tx / suspend) clearing
        // applied_temp_fan_lease while ApplyFanProfiles is in flight.
        if let Some(ex) = exec_slot_hook.lock().unwrap().as_ref() {
            ex.clear_applied_temp_fan_lease();
        }
    }));

    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));
    *exec_slot.lock().unwrap() = Some(Arc::clone(&exec));

    let resp = exec.execute(make_temp_fan_lease_env(100, 60_000));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    // Epoch mismatch forces a second ApplyFanProfiles so hardware converges to the active lease.
    assert_eq!(
        port.calls(),
        vec![
            "domain:core.cooling.apply_fan_profiles".to_string(),
            "domain:core.cooling.apply_fan_profiles".to_string(),
        ]
    );
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);
}

#[test]
fn temp_fan_clear_epoch_forces_revert_when_lease_expires_during_apply() {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| st.observed.lifecycle = ucc_contracts::LifecycleState::Running);
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().unwrap();
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [0x55; 16], 10_000, 10_000, 10_000,
    ));

    let exec_slot: Arc<Mutex<Option<Arc<ActionExecutor>>>> = Arc::new(Mutex::new(None));
    let exec_slot_hook = Arc::clone(&exec_slot);
    let clock_hook = Arc::clone(&clock);
    let port = Arc::new(HookedTempFanPort::new(move || {
        // Simulate external clear BEFORE ApplyFanProfiles completes on EC, combined with
        // the lease expiring before post-I/O reconciliation runs (W4-R1 P2 race).
        if let Some(ex) = exec_slot_hook.lock().unwrap().as_ref() {
            ex.clear_applied_temp_fan_lease();
        }
        clock_hook.advance_awake(std::time::Duration::from_secs(120));
    }));

    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::clone(&leases),
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));
    *exec_slot.lock().unwrap() = Some(Arc::clone(&exec));

    let resp = exec.execute(make_temp_fan_lease_env(101, 30_000));
    assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
    // Must NOT short-circuit None == None; must issue idempotent RevertFanProfiles!
    assert_eq!(
        port.calls(),
        vec![
            "domain:core.cooling.apply_fan_profiles".to_string(),
            "domain:core.cooling.revert_fan_profiles".to_string(),
        ]
    );
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(store.load().transition_status, TransitionStatus::Converged);
}

#[derive(Default)]
struct SelectiveFanHardwarePort {
    calls: Mutex<Vec<String>>,
    fail_set_active_profile: AtomicBool,
    fail_apply_fan_profiles: AtomicBool,
    fail_revert_fan_profiles: AtomicBool,
    on_set_active_profile: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl SelectiveFanHardwarePort {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
}

impl ActionHardwarePort for SelectiveFanHardwarePort {
    fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
        Ok(())
    }

    fn set_webcam(&self, _enabled: bool) -> Result<(), ActionError> {
        Ok(())
    }

    fn set_fn_lock_status(&self, _enabled: bool) -> Result<(), ActionError> {
        Ok(())
    }

    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("temp_profile:{profile_id}"));
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push("clear_temp_profile".to_string());
        Ok(())
    }

    fn persist_deferred_base_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("persist_base:{profile_id}"));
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
        let action_id = ActionPayload::Core(cmd.clone()).action_id_str();
        self.calls
            .lock()
            .unwrap()
            .push(format!("domain:{action_id}"));
        if matches!(cmd, CoreCommand::SetActiveProfile { .. }) {
            if let Some(hook) = self.on_set_active_profile.lock().unwrap().as_ref() {
                hook();
            }
            if self.fail_set_active_profile.load(Ordering::Acquire) {
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "injected SetActiveProfile failure",
                ));
            }
        }
        if matches!(cmd, CoreCommand::ApplyFanProfiles { .. })
            && self.fail_apply_fan_profiles.load(Ordering::Acquire)
        {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected ApplyFanProfiles failure",
            ));
        }
        if matches!(cmd, CoreCommand::RevertFanProfiles)
            && self.fail_revert_fan_profiles.load(Ordering::Acquire)
        {
            return Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "injected RevertFanProfiles failure",
            ));
        }
        Ok(json!({ "dispatched": action_id }))
    }
}

fn build_selective_executor() -> (
    Arc<StateStore>,
    Arc<ActionExecutor>,
    Arc<SelectiveFanHardwarePort>,
) {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| st.observed.lifecycle = ucc_contracts::LifecycleState::Running);
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().unwrap();
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new(
        [0x55; 16], 10_000, 10_000, 10_000,
    ));
    let port = Arc::new(SelectiveFanHardwarePort::default());
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        leases,
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));
    exec.set_base_profile_id("balanced");
    (store, exec, port)
}

#[test]
fn w13_set_active_profile_revokes_profile_bound_temp_fan_curves_and_clears_applied_state() {
    let (store, exec, port) = build_selective_executor();

    let acq = exec.execute(make_env(
        1,
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "[{\"name\":\"quiet\"}]" }),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    assert_eq!(exec.get_active_leases_dto().leases.len(), 1);
    assert!(!exec.needs_temp_fan_curves_reconcile());
    port.clear_calls();

    let rev_before = store.load().published_revision;
    let sw = exec.execute(make_env(
        2,
        CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(
        matches!(sw.outcome, ActionOutcome::Applied { .. }),
        "expected Applied, got {:?}",
        sw.outcome
    );
    assert!(store.load().published_revision > rev_before);
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "ProfileBound TempFanCurves lease must be revoked after SetActiveProfile"
    );
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(port.calls(), vec!["domain:core.profile.set_active"]);
}

#[test]
fn w13_set_active_profile_preserves_and_reapplies_session_bound_temp_fan_curves() {
    let (store, exec, port) = build_selective_executor();

    let acq = exec.execute(make_env(
        1,
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "[{\"name\":\"session_custom\"}]" }),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    port.clear_calls();

    // Switching profile resets hardware fan curves, so SessionBound TempFanCurves must be
    // preserved AND immediately re-applied to hardware.
    let sw = exec.execute(make_env(
        2,
        CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(
        matches!(sw.outcome, ActionOutcome::Applied { .. }),
        "expected Applied, got {:?}",
        sw.outcome
    );
    assert_eq!(exec.get_active_leases_dto().leases.len(), 1);
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(
        port.calls(),
        vec![
            "domain:core.profile.set_active",
            "domain:core.cooling.apply_fan_profiles",
        ]
    );

    // If re-applying the preserved SessionBound TempFanCurves fails, SetActiveProfile must
    // surface PartiallyApplied + TransitionStatus::PartialDegraded.
    port.clear_calls();
    port.fail_apply_fan_profiles.store(true, Ordering::Release);
    let sw_degraded = exec.execute(make_env(
        3,
        CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(
        matches!(sw_degraded.outcome, ActionOutcome::PartiallyApplied { .. }),
        "expected PartiallyApplied when post-switch fan reconcile fails, got {:?}",
        sw_degraded.outcome
    );
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );
    assert_eq!(exec.get_active_leases_dto().leases.len(), 1);
    assert!(exec.needs_temp_fan_curves_reconcile());
}

#[test]
fn w13_set_active_profile_deferred_by_temp_profile_preserves_profile_bound_temp_fan_curves() {
    let (_store, exec, port) = build_selective_executor();

    let temp_prof = exec.execute(make_env(
        1,
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::SessionBound,
            ttl_ms: Some(60_000),
            payload: json!({ "profile_id": "gaming_temp" }),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(temp_prof.outcome, ActionOutcome::Applied { .. }));

    let fan_lease = exec.execute(make_env(
        2,
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "[{\"name\":\"boost\"}]" }),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(fan_lease.outcome, ActionOutcome::Applied { .. }));
    port.clear_calls();

    let sw = exec.execute(make_env(
        3,
        CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(sw.outcome, ActionOutcome::Applied { .. }));
    let leases = exec.get_active_leases_dto().leases;
    assert_eq!(
        leases.len(),
        2,
        "deferred SetActiveProfile must preserve ProfileBound TempFanCurves"
    );
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(port.calls(), vec!["persist_base:quiet"]);
}

#[test]
fn w13_set_active_profile_error_preserves_profile_bound_temp_fan_curves_without_drift() {
    let (_store, exec, port) = build_selective_executor();

    let acq = exec.execute(make_env(
        1,
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "[{\"name\":\"quiet\"}]" }),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    port.clear_calls();

    port.fail_set_active_profile.store(true, Ordering::Release);
    let sw = exec.execute(make_env(
        2,
        CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(
        sw.outcome,
        ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
    ));
    assert_eq!(exec.get_active_leases_dto().leases.len(), 1);
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert_eq!(port.calls(), vec!["domain:core.profile.set_active"]);
}

#[test]
fn w13_set_active_profile_keeps_profile_bound_temp_fan_curves_intact_during_io() {
    let (_store, exec, port) = build_selective_executor();

    let acq = exec.execute(make_env(
        1,
        CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(60_000),
            payload: json!({ "fan_profiles_json": "[{\"name\":\"quiet\"}]" }),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    port.clear_calls();

    let observed_during_io = Arc::new(Mutex::new(None::<(usize, bool, bool)>));
    let exec_hook = Arc::clone(&exec);
    let obs_hook = Arc::clone(&observed_during_io);
    *port.on_set_active_profile.lock().unwrap() = Some(Box::new(move || {
        let active_count = exec_hook.get_active_leases_dto().leases.len();
        let needs_fan = exec_hook.needs_temp_fan_curves_reconcile();
        let direct_revert = exec_hook.execute(make_env(
            99,
            CoreCommand::RevertFanProfiles,
            PrivilegeLevel::ManageHardware,
        ));
        let revert_rejected = matches!(
            direct_revert.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::SafetyRejected
        );
        *obs_hook.lock().unwrap() = Some((active_count, needs_fan, revert_rejected));
    }));

    let sw = exec.execute(make_env(
        2,
        CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(matches!(sw.outcome, ActionOutcome::Applied { .. }));

    let (active_count, needs_fan, revert_rejected) = observed_during_io
        .lock()
        .unwrap()
        .expect("hook must run during SetActiveProfile I/O");
    assert_eq!(
        active_count, 1,
        "ProfileBound TempFanCurves must remain active while SetActiveProfile I/O is in flight"
    );
    assert!(
        !needs_fan,
        "reconcile must not observe false drift while SetActiveProfile I/O is in flight"
    );
    assert!(
        revert_rejected,
        "direct RevertFanProfiles must remain SafetyRejected while SetActiveProfile I/O is in flight"
    );
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "ProfileBound TempFanCurves must be revoked after SetActiveProfile succeeds"
    );
    *port.on_set_active_profile.lock().unwrap() = None;
}

#[test]
fn w14_set_active_profile_reverts_concurrent_profile_bound_temp_fan_lease_acquired_during_io() {
    let (store, exec, port) = build_selective_executor();

    // During SetActiveProfile I/O, a concurrent client acquires a ProfileBound TempFanCurves lease
    // and writes its curves to hardware after SetActiveProfile. Post-switch reconciliation must
    // detect the concurrent fan write and issue RevertFanProfiles instead of silently clearing the key.
    let exec_hook = Arc::clone(&exec);
    *port.on_set_active_profile.lock().unwrap() = Some(Box::new(move || {
        let acq = exec_hook.execute(make_env(
            77,
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempFanCurves,
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: Some(60_000),
                payload: json!({ "fan_profiles_json": "[{\"name\":\"quiet\"}]" }),
            },
            PrivilegeLevel::ManageHardware,
        ));
        assert!(matches!(acq.outcome, ActionOutcome::Applied { .. }));
    }));

    let cooling_before = store.load().desired.revisions.cooling_gen;
    let sw = exec.execute(make_env(
        2,
        CoreCommand::SetActiveProfile {
            profile_id: "performance".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(
        matches!(sw.outcome, ActionOutcome::Applied { .. }),
        "expected Applied after reverting concurrent ProfileBound fan lease, got {:?}",
        sw.outcome
    );
    assert!(exec.get_active_leases_dto().leases.is_empty());
    assert!(!exec.needs_temp_fan_curves_reconcile());
    assert!(store.load().desired.revisions.cooling_gen > cooling_before);
    assert_eq!(
        port.calls(),
        vec![
            "domain:core.profile.set_active",
            "domain:core.cooling.apply_fan_profiles",
            "domain:core.cooling.revert_fan_profiles",
        ]
    );

    // If RevertFanProfiles fails, SetActiveProfile must return PartiallyApplied + PartialDegraded
    // and preserve needs_temp_fan_curves_reconcile() == true so background reconcile can recover.
    port.clear_calls();
    port.fail_revert_fan_profiles.store(true, Ordering::Release);
    let sw_fail = exec.execute(make_env(
        3,
        CoreCommand::SetActiveProfile {
            profile_id: "quiet".to_string(),
        },
        PrivilegeLevel::ManageHardware,
    ));
    assert!(
        matches!(sw_fail.outcome, ActionOutcome::PartiallyApplied { .. }),
        "expected PartiallyApplied when concurrent-write RevertFanProfiles fails, got {:?}",
        sw_fail.outcome
    );
    assert_eq!(
        store.load().transition_status,
        TransitionStatus::PartialDegraded
    );
    assert!(exec.get_active_leases_dto().leases.is_empty());
    assert!(
        exec.needs_temp_fan_curves_reconcile(),
        "failed RevertFanProfiles must keep applied key dirty for recovery"
    );
    *port.on_set_active_profile.lock().unwrap() = None;
}
