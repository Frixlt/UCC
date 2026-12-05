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

    let _ = LeaseScope::SessionBound;
}
