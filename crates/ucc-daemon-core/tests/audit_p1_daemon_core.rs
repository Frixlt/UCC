// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for P1-16..P1-19 in `ucc-daemon-core`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CasOutcome, CoreCommand, LeaseSpec,
    LifecycleState, PrivilegeLevel, ResourceKey, ResourceValue, SessionIdentity, TrustZone,
    TxOutcome, WriteState, CONTRACT_VERSION, FORBIDDEN_PUMP_VOLTAGE_CODE,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, HardwareDomain, HardwareHealth, LeaseManager, PersistOutcome, ProfileTxEngine,
    StateSnapshot, StateStore, StepApplyOutcome, StepError, ThermalSafetyState, TransitionStatus,
    TxJournal, TxRequest, TxStep,
};

struct RecordingTxStep {
    key: &'static str,
    domain: HardwareDomain,
    fail_apply_mismatch: bool,
    fail_verify_mismatch: bool,
    compensated: Arc<AtomicUsize>,
}

impl RecordingTxStep {
    fn ok(key: &'static str, domain: HardwareDomain) -> Self {
        Self {
            key,
            domain,
            fail_apply_mismatch: false,
            fail_verify_mismatch: false,
            compensated: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn verify_mismatch(key: &'static str, domain: HardwareDomain) -> Self {
        Self {
            key,
            domain,
            fail_apply_mismatch: false,
            fail_verify_mismatch: true,
            compensated: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn apply_mismatch(key: &'static str, domain: HardwareDomain) -> Self {
        Self {
            key,
            domain,
            fail_apply_mismatch: true,
            fail_verify_mismatch: false,
            compensated: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl TxStep for RecordingTxStep {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new(self.key)
    }

    fn domain(&self) -> HardwareDomain {
        self.domain
    }

    fn planned_target(&self) -> ResourceValue {
        ResourceValue::U64(42)
    }

    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        Ok(ResourceValue::U64(10))
    }

    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        if self.fail_apply_mismatch {
            return Err(StepError::ReadbackMismatch {
                expected: ResourceValue::U64(42),
                observed: ResourceValue::U64(17),
            });
        }
        Ok(StepApplyOutcome::Applied {
            target_value: ResourceValue::U64(42),
        })
    }

    fn verify_readback(&self, _expected: &ResourceValue) -> Result<(), StepError> {
        if self.fail_verify_mismatch {
            return Err(StepError::ReadbackMismatch {
                expected: ResourceValue::U64(42),
                observed: ResourceValue::U64(99),
            });
        }
        Ok(())
    }

    fn compensate(
        &self,
        _baseline: &ResourceValue,
        _target: &ResourceValue,
        _expected_resource_rev: u64,
    ) -> CasOutcome {
        self.compensated.fetch_add(1, Ordering::SeqCst);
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

fn new_engine(name: &str) -> (tempfile::TempDir, Arc<StateStore>, ProfileTxEngine) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        *st.transition_status = TransitionStatus::Converged;
    });
    let journal = Arc::new(TxJournal::new(dir.path().join(name)));
    let engine = ProfileTxEngine::new(Arc::clone(&store), journal);
    (dir, store, engine)
}

#[test]
fn p1_16_readback_mismatch_in_verify_sets_unknown_without_compensation() {
    let (_dir, store, engine) = new_engine("p1_16_verify.jsonl");
    let s0 = RecordingTxStep::ok("ec.s0", HardwareDomain::Ec);
    let s0_comp = Arc::clone(&s0.compensated);
    let s1 = RecordingTxStep::verify_mismatch("gpu.s1", HardwareDomain::Nvml);
    let s1_comp = Arc::clone(&s1.compensated);

    let rep = engine.execute(
        TxRequest {
            target_profile_id: "perf".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s0), Box::new(s1)],
        },
        || PersistOutcome::Durable,
    );

    assert_eq!(rep.outcome, TxOutcome::Unknown);
    assert!(rep.mode_reapply_pending);
    assert_eq!(rep.entries[1].state, WriteState::OutcomeUnknown);
    assert_eq!(
        s0_comp.load(Ordering::SeqCst),
        0,
        "C04: must not auto-compensate prior steps on ReadbackMismatch"
    );
    assert_eq!(
        s1_comp.load(Ordering::SeqCst),
        0,
        "C04: must not auto-compensate mismatched step"
    );

    let snap = store.load();
    assert_eq!(snap.transition_status, TransitionStatus::Unknown);
    assert_eq!(
        snap.observed
            .domain_health
            .get(HardwareDomain::Nvml.as_str()),
        Some(&HardwareHealth::Unknown)
    );
}

#[test]
fn p1_16_readback_mismatch_in_apply_sets_unknown_without_compensation() {
    let (_dir, store, engine) = new_engine("p1_16_apply.jsonl");
    let s0 = RecordingTxStep::ok("ec.s0", HardwareDomain::Ec);
    let s0_comp = Arc::clone(&s0.compensated);
    let s1 = RecordingTxStep::apply_mismatch("ec.s1", HardwareDomain::Ec);
    let s1_comp = Arc::clone(&s1.compensated);

    let rep = engine.execute(
        TxRequest {
            target_profile_id: "perf".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(s0), Box::new(s1)],
        },
        || PersistOutcome::Durable,
    );

    assert_eq!(rep.outcome, TxOutcome::Unknown);
    assert!(rep.mode_reapply_pending);
    assert_eq!(rep.entries[1].state, WriteState::OutcomeUnknown);
    assert_eq!(s0_comp.load(Ordering::SeqCst), 0);
    assert_eq!(s1_comp.load(Ordering::SeqCst), 0);

    let snap = store.load();
    assert_eq!(snap.transition_status, TransitionStatus::Unknown);
    assert_eq!(
        snap.observed.domain_health.get(HardwareDomain::Ec.as_str()),
        Some(&HardwareHealth::Unknown)
    );
}

#[test]
fn p1_17_update_base_profile_false_preserves_base_profile_id() {
    let (_dir, store, engine) = new_engine("p1_17.jsonl");

    // Initial base profile commit.
    let rep1 = engine.execute(
        TxRequest {
            target_profile_id: "base-quiet".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(RecordingTxStep::ok("ec.base", HardwareDomain::Ec))],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep1.outcome, TxOutcome::Committed);
    let snap1 = store.load();
    assert_eq!(snap1.desired.base_profile_id, "base-quiet");
    assert_eq!(snap1.desired.active_profile_id, "base-quiet");

    // Non-base commit must update active_profile_id but preserve base_profile_id.
    let rep2 = engine.execute_with_base_profile(
        TxRequest {
            target_profile_id: "temp-turbo".to_string(),
            generation: 2,
            expected_resource_rev: 1,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(RecordingTxStep::ok("ec.temp", HardwareDomain::Ec))],
        },
        false,
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);
    let snap2 = store.load();
    assert_eq!(snap2.desired.base_profile_id, "base-quiet");
    assert_eq!(snap2.desired.active_profile_id, "temp-turbo");
    assert_eq!(
        snap2.applied.committed_profile_id.as_deref(),
        Some("temp-turbo")
    );
    assert_eq!(snap2.applied.committed_profile_gen, 2);
}

#[test]
fn p1_18_software_only_does_not_overwrite_committed_profile_id_or_gen() {
    let (_dir, store, engine) = new_engine("p1_18.jsonl");

    // Commit hardware-applied profile at gen 1.
    let rep1 = engine.execute(
        TxRequest {
            target_profile_id: "hw-profile".to_string(),
            generation: 1,
            expected_resource_rev: 0,
            now_awake_ns: 100,
            read_only_preview: false,
            software_only: false,
            steps: vec![Box::new(RecordingTxStep::ok("ec.hw", HardwareDomain::Ec))],
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep1.outcome, TxOutcome::Committed);

    // Commit software-only profile at gen 2.
    let rep2 = engine.execute(
        TxRequest {
            target_profile_id: "sw-only-profile".to_string(),
            generation: 2,
            expected_resource_rev: 1,
            now_awake_ns: 200,
            read_only_preview: false,
            software_only: true,
            steps: Vec::new(),
        },
        || PersistOutcome::Durable,
    );
    assert_eq!(rep2.outcome, TxOutcome::Committed);

    let snap = store.load();
    assert_eq!(snap.desired.active_profile_id, "sw-only-profile");
    assert_eq!(snap.desired.revisions.profile_gen, 2);
    assert_eq!(
        snap.applied.committed_profile_id.as_deref(),
        Some("hw-profile"),
        "software_only commit must not overwrite applied.committed_profile_id"
    );
    assert_eq!(
        snap.applied.committed_profile_gen, 1,
        "software_only commit must not advance applied.committed_profile_gen"
    );
}

#[derive(Default)]
struct RecordingWcPort {
    calls: Mutex<Vec<String>>,
    _unused: AtomicBool,
}

impl RecordingWcPort {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ActionHardwarePort for RecordingWcPort {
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
        self.calls.lock().unwrap().push(action_id.to_string());
        Ok(json!({ "dispatched": action_id }))
    }
}

fn make_admin_env(corr: u64, cmd: CoreCommand) -> ActionEnvelope {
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
            sender: ":1.99".to_string(),
            uid: 0,
        },
        auth: AuthContext {
            principal: CallerPrincipal::unix_uid(0, Some(":1.99".to_string())),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone3UserSession,
        },
        session: Some(SessionIdentity::new(":1.99", 1, "uid:0")),
    }
}

fn new_executor(store: Arc<StateStore>, port: Arc<RecordingWcPort>) -> ActionExecutor {
    let leases = Arc::new(LeaseManager::default());
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim ownership");
    let caps = Arc::new(CapabilityRegistry::default());
    let events = Arc::new(EventBus::new());
    let clock = Arc::new(MockDeterministicClock::new([0x44; 16], 1_000, 1_000, 1_000));
    ActionExecutor::with_hardware_port(
        store,
        leases,
        arbiter,
        caps,
        events,
        clock as Arc<dyn DeterministicClock>,
        false,
        port,
    )
}

#[test]
fn p1_19_dispatch_domain_command_blocks_invalid_pump_voltage_and_thermal_safety() {
    let store = Arc::new(StateStore::new(StateSnapshot::default()));
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        *st.transition_status = TransitionStatus::Converged;
    });
    let port = Arc::new(RecordingWcPort::default());
    let exec = new_executor(Arc::clone(&store), Arc::clone(&port));

    // Forbidden pump voltage code (1 / V12) and out-of-range code (5) rejected before port dispatch.
    for bad_code in [FORBIDDEN_PUMP_VOLTAGE_CODE, 5] {
        let out = exec.execute(make_admin_env(
            1,
            CoreCommand::SetWaterCoolerPumpVoltage {
                voltage_code: bad_code,
            },
        ));
        match out.outcome {
            ActionOutcome::Rejected(err) => {
                assert!(
                    matches!(
                        err.code,
                        ActionErrorCode::SafetyRejected | ActionErrorCode::ValidationError
                    ),
                    "unexpected error code {:?} for pump code {bad_code}",
                    err.code
                );
            }
            other => panic!("expected ValidationError for pump code {bad_code}, got {other:?}"),
        }
    }
    assert!(port.calls().is_empty());

    // Valid code allowed when thermal safety is Normal.
    let ok_out = exec.execute(make_admin_env(
        2,
        CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 2 },
    ));
    assert!(
        matches!(ok_out.outcome, ActionOutcome::Applied { .. }),
        "got {ok_out:?}"
    );
    assert_eq!(port.calls().len(), 1);

    // Block all 4 manual WC commands during Emergency and SensorInvalid.
    for state in [
        ThermalSafetyState::Emergency,
        ThermalSafetyState::SensorInvalid,
    ] {
        store.commit_transition(|st| {
            st.observed.thermal_safety = state;
        });
        let cmds = [
            CoreCommand::SetWaterCoolerPumpVoltage { voltage_code: 2 },
            CoreCommand::SetWaterCoolerFanSpeed { percent: 50 },
            CoreCommand::SetWaterCoolerAutoControl { enabled: false },
            CoreCommand::EnableWaterCooler { enabled: true },
        ];
        for (idx, cmd) in cmds.into_iter().enumerate() {
            let out = exec.execute(make_admin_env(10 + idx as u64, cmd));
            match out.outcome {
                ActionOutcome::Rejected(err) => {
                    assert_eq!(err.code, ActionErrorCode::HardwareUnavailable);
                }
                other => {
                    panic!("expected HardwareUnavailable in {state:?}, got {other:?}");
                }
            }
        }
    }
    assert_eq!(
        port.calls().len(),
        1,
        "no manual WC command may reach hardware port during Emergency or SensorInvalid"
    );
}
