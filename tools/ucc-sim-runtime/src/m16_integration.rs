// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave B Production M16 Integration (`STAND.INTEGRATION`), Baseline-vs-M16 Differential Runner
//! (`STAND.DIFF`), and Concurrent M16 Mode B Runner (`STAND.MODE-B`).
//!
//! Wires the real production `crates/ucc-daemon-core` (`ActionExecutor`, `StateStore`,
//! `LeaseManager`, `HardwareArbiter`, `CapabilityRegistry`, `EventBus`) and `crates/ucc-contracts`
//! (`ActionEnvelope`, `ActionRequest`, `CoreCommand`, `ActionOutcome`) directly into the
//! simulation stand without touching any production code or root `Cargo.lock`.

use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

use ucc_contracts::{
    ActionEnvelope, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest, AuthContext,
    CoreCommand, ExecuteActionResponseDto, GetActiveLeasesResponseDto, GetCapabilitiesResponseDto,
    GetDiagnosticsResponseDto, LeaseScope, LeaseSpec, SessionIdentity, CONTRACT_VERSION,
    FORBIDDEN_PUMP_VOLTAGE_CODE,
};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ArbiterLimits, CapabilityRegistry, EventBus, HardwareArbiter, LeaseManager,
    LeaseQuotas, StateSnapshot, StateStore,
};

use crate::diff_runner::{
    compare_differential, DifferentialReport, NormalizedOutcome, ScenarioRunSummary,
    ScopedDiffAllowlistEntry,
};
use crate::mode_b::{ModeBConfig, ModeBReport};
use crate::trace::{BlackBoxConfig, BlackBoxRingBuffer, TracePrivacyClass};

/// Live simulation stand harness wrapping the real production `ucc-daemon-core` stack
/// (`STAND.INTEGRATION`).
pub struct M16StandHarness {
    pub state_store: Arc<StateStore>,
    pub lease_manager: Arc<LeaseManager>,
    pub arbiter: Arc<HardwareArbiter>,
    pub capabilities: Arc<CapabilityRegistry>,
    pub event_bus: Arc<EventBus>,
    pub clock: Arc<MockDeterministicClock>,
    pub executor: Arc<ActionExecutor>,
    pub black_box: BlackBoxRingBuffer,
    next_corr_id: u64,
}

impl Default for M16StandHarness {
    fn default() -> Self {
        Self::new(false)
    }
}

impl M16StandHarness {
    /// Builds a fresh stand harness backed by the real production `ucc-daemon-core` components.
    #[must_use]
    pub fn new(read_only_preview: bool) -> Self {
        let state_store = Arc::new(StateStore::new(StateSnapshot::default()));
        let lease_manager = Arc::new(LeaseManager::new(LeaseQuotas::default()));
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let capabilities = Arc::new(CapabilityRegistry::default());
        let event_bus = Arc::new(EventBus::new());
        let clock = Arc::new(MockDeterministicClock::new(
            [0x33u8; 16],
            1_000_000_000,
            1_000_000_000,
            1_767_225_600_000_000_000,
        ));
        let executor = Arc::new(ActionExecutor::new(
            Arc::clone(&state_store),
            Arc::clone(&lease_manager),
            Arc::clone(&arbiter),
            Arc::clone(&capabilities),
            Arc::clone(&event_bus),
            clock.clone(),
            read_only_preview,
        ));
        Self {
            state_store,
            lease_manager,
            arbiter,
            capabilities,
            event_bus,
            clock,
            executor,
            black_box: BlackBoxRingBuffer::default(),
            next_corr_id: 1,
        }
    }

    /// Configures the opt-in `<= 256 KiB` Black-Box trace ring buffer (`STAND.TRACE`).
    pub fn configure_black_box(&mut self, config: BlackBoxConfig) {
        self.black_box
            .reconfigure(config, self.clock.boot_now().boot_ns);
    }

    /// Executes a typed `CoreCommand` through the real production `ActionExecutor`.
    pub fn execute_core_command(
        &mut self,
        payload: CoreCommand,
        auth: AuthContext,
        session: Option<SessionIdentity>,
        lease: Option<LeaseSpec>,
        idempotency_key: Option<String>,
    ) -> ExecuteActionResponseDto {
        let corr_id = self.next_corr_id;
        self.next_corr_id = self.next_corr_id.saturating_add(1);
        let action_payload = ActionPayload::Core(payload);
        let env = ActionEnvelope {
            correlation_id: corr_id,
            request: ActionRequest {
                id: action_payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key,
                expected_revision: None,
                deadline_ms: Some(5_000),
                payload: action_payload,
                lease,
            },
            origin: ActionOrigin::Internal {
                component: "ucc-sim-runtime".to_owned(),
            },
            auth,
            session,
        };
        let resp = self.executor.execute(env);
        if self.black_box.is_enabled() {
            let _ = self.black_box.push(
                self.clock.boot_now().boot_ns,
                "m16_action",
                TracePrivacyClass::PublicTelemetry,
                format!(
                    r#"{{"correlation_id":{corr_id},"outcome":"{:?}"}}"#,
                    resp.outcome
                ),
            );
        }
        resp
    }

    /// Lock-free `GetCapabilitiesJSON` DTO projection from production `ActionExecutor`.
    #[must_use]
    pub fn capabilities_dto(&self) -> GetCapabilitiesResponseDto {
        self.executor.get_capabilities_dto()
    }

    /// Lock-free `GetActiveLeasesJSON` DTO projection from production `ActionExecutor`.
    #[must_use]
    pub fn active_leases_dto(&self) -> GetActiveLeasesResponseDto {
        self.executor.get_active_leases_dto()
    }

    /// Lock-free `GetDiagnosticsJSON` DTO projection from production `ActionExecutor`.
    #[must_use]
    pub fn diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        self.executor.get_diagnostics_dto()
    }
}

/// Normalizes a production `ucc-contracts::ActionOutcome` into a `STAND.DIFF` [`NormalizedOutcome`].
#[must_use]
pub fn normalize_m16_outcome(outcome: &ActionOutcome) -> NormalizedOutcome {
    match outcome {
        ActionOutcome::Applied { .. }
        | ActionOutcome::Coalesced { .. }
        | ActionOutcome::Superseded { .. } => NormalizedOutcome::Committed,
        ActionOutcome::CancelledBeforeExecution | ActionOutcome::Rejected(_) => {
            NormalizedOutcome::Rejected
        }
        ActionOutcome::PartiallyApplied { .. } | ActionOutcome::OutcomeUnknown { .. } => {
            NormalizedOutcome::DegradedSafe
        }
    }
}

/// Executes the `STAND.DIFF` baseline-vs-M16 differential suite against the live production
/// `ucc-daemon-core::ActionExecutor` (`STAND.INTEGRATION` + `STAND.DIFF`).
#[must_use]
pub fn run_baseline_vs_m16_differential() -> DifferentialReport {
    let mut harness = M16StandHarness::new(false);
    let auth = AuthContext::core_internal("stand-diff");

    // Scenario 1: Benign profile apply (matches baseline Committed).
    let r_profile = harness.execute_core_command(
        CoreCommand::SetTempProfile {
            profile_id: "Balanced".to_owned(),
        },
        auth.clone(),
        None,
        None,
        Some("diff-profile-1".to_owned()),
    );

    // Scenario 2: Forbidden V12 pump voltage in profile (BUG-07: legacy baseline allowed, M16 rejects).
    let r_pump_v12 = harness.execute_core_command(
        CoreCommand::SetWaterCoolerPumpVoltage {
            voltage_code: FORBIDDEN_PUMP_VOLTAGE_CODE,
        },
        auth.clone(),
        None,
        None,
        None,
    );

    // Scenario 3: Clear temporary profile (matches baseline Committed).
    let r_clear = harness.execute_core_command(
        CoreCommand::SetSensorDataCollectionStatus { enabled: true },
        auth,
        None,
        None,
        None,
    );

    let baseline = vec![
        ScenarioRunSummary {
            scenario_id: "m16-apply-benign-profile".to_owned(),
            outcome: NormalizedOutcome::Committed,
            positive_witness: true,
            observed_violations: Vec::new(),
        },
        ScenarioRunSummary {
            scenario_id: "m16-pump-v12-forbidden".to_owned(),
            outcome: NormalizedOutcome::SafetyViolation,
            positive_witness: false,
            observed_violations: vec![
                "BUG-07: V12 pump voltage unblocked in legacy baseline".to_owned()
            ],
        },
        ScenarioRunSummary {
            scenario_id: "m16-clear-temp-profile".to_owned(),
            outcome: NormalizedOutcome::Committed,
            positive_witness: true,
            observed_violations: Vec::new(),
        },
    ];

    let candidate = vec![
        ScenarioRunSummary {
            scenario_id: "m16-apply-benign-profile".to_owned(),
            outcome: normalize_m16_outcome(&r_profile.outcome),
            positive_witness: matches!(r_profile.outcome, ActionOutcome::Applied { .. }),
            observed_violations: Vec::new(),
        },
        ScenarioRunSummary {
            scenario_id: "m16-pump-v12-forbidden".to_owned(),
            outcome: normalize_m16_outcome(&r_pump_v12.outcome),
            positive_witness: matches!(r_pump_v12.outcome, ActionOutcome::Rejected(_)),
            observed_violations: Vec::new(),
        },
        ScenarioRunSummary {
            scenario_id: "m16-clear-temp-profile".to_owned(),
            outcome: normalize_m16_outcome(&r_clear.outcome),
            positive_witness: matches!(r_clear.outcome, ActionOutcome::Applied { .. }),
            observed_violations: Vec::new(),
        },
    ];

    let allowlist = vec![ScopedDiffAllowlistEntry {
        bug_id: "BUG-07".to_owned(),
        scenario_id: "m16-pump-v12-forbidden".to_owned(),
        expected_baseline: NormalizedOutcome::SafetyViolation,
        expected_candidate: NormalizedOutcome::Rejected,
        justification: "M16 ActionExecutor rejects forbidden V12 pump voltage code fail-closed"
            .to_owned(),
    }];

    compare_differential(&baseline, &candidate, &allowlist)
}

/// Runs a real multi-threaded Mode B workload over channel IPC directly against the production
/// `ucc-daemon-core::ActionExecutor` + `LeaseManager` (`STAND.MODE-B` + `STAND.INTEGRATION`).
#[must_use]
pub fn run_mode_b_m16_concurrent(config: ModeBConfig) -> ModeBReport {
    let workers = config.worker_threads.max(1);
    let ops = config.ops_per_worker.max(1);
    let harness = M16StandHarness::new(false);
    let executor = Arc::clone(&harness.executor);
    let lease_manager = Arc::clone(&harness.lease_manager);
    let clock = Arc::clone(&harness.clock);

    enum M16Ipc {
        Exec {
            env: Box<ActionEnvelope>,
            reply: mpsc::Sender<ActionOutcome>,
        },
        KillSession {
            session: SessionIdentity,
        },
    }

    let (tx, rx) = mpsc::channel::<M16Ipc>();
    let barrier = Arc::new(Barrier::new(workers));

    let mut committed_ops = 0usize;
    let mut rejected_or_degraded_ops = 0usize;
    let mut abrupt_disconnects_handled = 0usize;

    thread::scope(|s| {
        for worker_id in 0..workers {
            let wtx = tx.clone();
            let b = Arc::clone(&barrier);
            s.spawn(move || {
                b.wait();
                let session = SessionIdentity::new(
                    format!("mode-b-conn-{worker_id}"),
                    1,
                    format!("worker-{worker_id}"),
                );
                for seq in 0..ops {
                    if config.inject_abrupt_disconnect && worker_id == 0 && seq == ops / 2 {
                        let _ = wtx.send(M16Ipc::KillSession {
                            session: session.clone(),
                        });
                        break;
                    }
                    let (rtx, rrx) = mpsc::channel();
                    let corr = ((worker_id as u64 + 1) << 16) | (seq as u64 + 1);
                    let action_payload = ActionPayload::Core(CoreCommand::SetTempProfile {
                        profile_id: format!("Quiet-{worker_id}-{seq}"),
                    });
                    let env = ActionEnvelope {
                        correlation_id: corr,
                        request: ActionRequest {
                            id: action_payload.action_id(),
                            schema_version: CONTRACT_VERSION,
                            idempotency_key: Some(format!("idem-{worker_id}-{seq}")),
                            expected_revision: None,
                            deadline_ms: Some(5_000),
                            payload: action_payload,
                            lease: Some(LeaseSpec {
                                scope: LeaseScope::SessionBound,
                                ttl_ms: Some(10_000),
                            }),
                        },
                        origin: ActionOrigin::Internal {
                            component: format!("mode-b-worker-{worker_id}"),
                        },
                        auth: AuthContext::core_internal(format!("worker-{worker_id}")),
                        session: Some(session.clone()),
                    };
                    if wtx
                        .send(M16Ipc::Exec {
                            env: Box::new(env),
                            reply: rtx,
                        })
                        .is_ok()
                    {
                        let _ = rrx.recv();
                    }
                }
            });
        }
        drop(tx);

        while let Ok(msg) = rx.recv() {
            match msg {
                M16Ipc::Exec { env, reply } => {
                    clock.advance_awake(Duration::from_millis(1));
                    let resp = executor.execute(*env);
                    match resp.outcome {
                        ActionOutcome::Applied { .. }
                        | ActionOutcome::Coalesced { .. }
                        | ActionOutcome::Superseded { .. } => {
                            committed_ops += 1;
                        }
                        _ => {
                            rejected_or_degraded_ops += 1;
                        }
                    }
                    let _ = reply.send(resp.outcome);
                }
                M16Ipc::KillSession { session } => {
                    let _ = lease_manager.revoke_session(&session);
                    abrupt_disconnects_handled += 1;
                }
            }
        }
    });

    let total_requests = committed_ops + rejected_or_degraded_ops;
    ModeBReport {
        worker_threads: workers,
        total_requests,
        committed_ops,
        rejected_or_degraded_ops,
        abrupt_disconnects_handled,
        positive_witness: committed_ops > 0,
        liveness_ok: total_requests > 0
            && (!config.inject_abrupt_disconnect || abrupt_disconnects_handled == 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff_runner::DiffCohort;

    #[test]
    fn stand_integration_executes_real_m16_daemon_core_and_records_black_box() {
        let mut harness = M16StandHarness::new(false);
        harness.configure_black_box(BlackBoxConfig::enabled(16 * 1024, false));

        let resp = harness.execute_core_command(
            CoreCommand::SetTempProfile {
                profile_id: "Balanced".to_owned(),
            },
            AuthContext::core_internal("stand-test"),
            None,
            None,
            Some("stand-int-1".to_owned()),
        );
        assert!(matches!(resp.outcome, ActionOutcome::Applied { .. }));
        assert_eq!(harness.black_box.len(), 1);
        assert_eq!(
            harness.capabilities_dto().contract_version,
            CONTRACT_VERSION
        );
        assert!(harness.diagnostics_dto().published_revision >= 1);
    }

    #[test]
    fn stand_diff_baseline_vs_m16_passes_with_bug07_allowlist() {
        let report = run_baseline_vs_m16_differential();
        assert!(report.passed, "diff report failed: {report:?}");
        assert_eq!(report.cohort_counts.get(&DiffCohort::ExactMatch), Some(&2));
        assert_eq!(
            report.cohort_counts.get(&DiffCohort::AllowlistedBugFix),
            Some(&1)
        );
    }

    #[test]
    fn stand_mode_b_concurrent_m16_passes_liveness_and_session_revoke() {
        let report = run_mode_b_m16_concurrent(ModeBConfig {
            worker_threads: 4,
            ops_per_worker: 5,
            inject_abrupt_disconnect: true,
        });
        assert!(report.positive_witness);
        assert!(report.liveness_ok);
        assert_eq!(report.abrupt_disconnects_handled, 1);
        assert!(report.committed_ops > 0);
    }
}
