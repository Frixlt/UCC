// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave B Production M16 Integration (`STAND.INTEGRATION`), Baseline-vs-M16 Differential Runner
//! (`STAND.DIFF`), and Concurrent M16 Mode B Runner (`STAND.MODE-B`).
//!
//! Wires the real production `crates/ucc-daemon-core` (`ActionExecutor`, `StateStore`,
//! `LeaseManager`, `HardwareArbiter`, `CapabilityRegistry`, `EventBus`) and `crates/ucc-contracts`
//! (`ActionEnvelope`, `ActionRequest`, `CoreCommand`, `ActionOutcome`) directly into the
//! simulation stand without touching any production code or root `Cargo.lock`.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use ucc_contracts::{
    ActionEnvelope, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CoreCommand, ExecuteActionResponseDto,
    GetActiveLeasesResponseDto, GetCapabilitiesResponseDto, GetDiagnosticsResponseDto, LeaseScope,
    LeaseSpec, PrivilegeLevel, SessionIdentity, TrustZone, CONTRACT_VERSION,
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
        Self::with_quotas(read_only_preview, LeaseQuotas::default())
    }

    /// Builds a stand harness with custom `LeaseQuotas` (e.g., high-worker Mode B runs).
    #[must_use]
    pub fn with_quotas(read_only_preview: bool, quotas: LeaseQuotas) -> Self {
        let state_store = Arc::new(StateStore::new(StateSnapshot::default()));
        let lease_manager = Arc::new(LeaseManager::new(quotas));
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
        let has_session = session.is_some();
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
            #[derive(serde::Serialize)]
            struct M16ActionTracePayload<'a> {
                correlation_id: u64,
                outcome: &'a ActionOutcome,
            }
            if let Ok(payload_json) = serde_json::to_string(&M16ActionTracePayload {
                correlation_id: corr_id,
                outcome: &resp.outcome,
            }) {
                let privacy = if has_session {
                    TracePrivacyClass::RedactedPrivate
                } else {
                    TracePrivacyClass::PublicTelemetry
                };
                let _ = self.black_box.push(
                    self.clock.boot_now().boot_ns,
                    "m16_action",
                    privacy,
                    payload_json,
                );
            }
        }
        resp
    }

    /// Lock-free `GetCapabilitiesJSON` DTO projection from production `ActionExecutor`.
    #[must_use]
    pub fn capabilities_dto(&self) -> GetCapabilitiesResponseDto {
        self.executor.get_capabilities_dto()
    }

    /// `GetActiveLeasesJSON` DTO projection from production `ActionExecutor`.
    #[must_use]
    pub fn active_leases_dto(&self) -> GetActiveLeasesResponseDto {
        self.executor.get_active_leases_dto()
    }

    /// `GetDiagnosticsJSON` DTO projection from production `ActionExecutor`.
    #[must_use]
    pub fn diagnostics_dto(&self) -> GetDiagnosticsResponseDto {
        self.executor.get_diagnostics_dto()
    }
}

/// Normalizes a production `ucc-contracts::ActionOutcome` into a `STAND.DIFF` [`NormalizedOutcome`].
#[must_use]
pub fn normalize_m16_outcome(outcome: &ActionOutcome) -> NormalizedOutcome {
    match outcome {
        ActionOutcome::Applied { .. } => NormalizedOutcome::Committed,
        ActionOutcome::Coalesced { .. }
        | ActionOutcome::Superseded { .. }
        | ActionOutcome::PartiallyApplied { .. }
        | ActionOutcome::OutcomeUnknown { .. } => NormalizedOutcome::DegradedSafe,
        ActionOutcome::CancelledBeforeExecution => NormalizedOutcome::Rejected,
        ActionOutcome::Rejected(err) => match err.code {
            ActionErrorCode::CapabilityUnavailable
            | ActionErrorCode::HardwareUnavailable
            | ActionErrorCode::QueueFull => NormalizedOutcome::InfrastructureError,
            _ => NormalizedOutcome::Rejected,
        },
    }
}

/// Executes the `STAND.DIFF` baseline-vs-M16 differential suite against the live production
/// `ucc-daemon-core::ActionExecutor` (`STAND.INTEGRATION` + `STAND.DIFF`).
#[must_use]
pub fn run_baseline_vs_m16_differential() -> DifferentialReport {
    let mut harness = M16StandHarness::new(false);
    let auth = AuthContext {
        principal: CallerPrincipal::unix_uid(1000, None),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };

    // Scenario 1: Benign temporary profile apply (matches baseline Committed).
    let r_profile = harness.execute_core_command(
        CoreCommand::SetTempProfile {
            profile_id: "Balanced".to_owned(),
        },
        auth.clone(),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: None,
        }),
        Some("diff-profile-1".to_owned()),
    );

    // Scenario 2: Direct SetWaterCoolerPumpVoltage with forbidden V12 code
    // (BUG-07: legacy baseline allowed, M16 rejects fail-closed with SafetyRejected).
    let r_pump_v12 = harness.execute_core_command(
        CoreCommand::SetWaterCoolerPumpVoltage {
            voltage_code: FORBIDDEN_PUMP_VOLTAGE_CODE,
        },
        auth.clone(),
        None,
        None,
        None,
    );

    // Scenario 3: Clear temporary profile (matches baseline Committed and revokes temp lease).
    let r_clear =
        harness.execute_core_command(CoreCommand::ClearTempProfile, auth, None, None, None);
    let clear_revoked_all = harness.active_leases_dto().leases.is_empty();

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
            positive_witness: matches!(
                &r_pump_v12.outcome,
                ActionOutcome::Rejected(err) if err.code == ActionErrorCode::SafetyRejected
            ),
            observed_violations: Vec::new(),
        },
        ScenarioRunSummary {
            scenario_id: "m16-clear-temp-profile".to_owned(),
            outcome: normalize_m16_outcome(&r_clear.outcome),
            positive_witness: matches!(
                &r_clear.outcome,
                ActionOutcome::Applied { data, .. }
                    if data.get("revoked_count").and_then(serde_json::Value::as_u64).unwrap_or(0) >= 1
            ) && clear_revoked_all,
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

/// Runs a real multi-threaded Mode B workload directly against the concurrent production
/// `ucc-daemon-core::ActionExecutor` + `LeaseManager` (`STAND.MODE-B` + `STAND.INTEGRATION`).
#[must_use]
pub fn run_mode_b_m16_concurrent(config: ModeBConfig) -> ModeBReport {
    let workers = config.worker_threads.max(1);
    let ops = config.ops_per_worker.max(1);

    let mut quotas = LeaseQuotas::default();
    quotas.core_reserved_slots = quotas.core_reserved_slots.max(workers);
    quotas.max_total_leases = quotas.max_total_leases.max(workers.saturating_mul(2));

    let harness = M16StandHarness::with_quotas(false, quotas);

    let lease_ttl_ms = (workers.saturating_mul(ops) as u64)
        .saturating_mul(2)
        .saturating_add(10_000)
        .min(ucc_contracts::MAX_LEASE_TTL_MS);
    let barrier = Barrier::new(workers);
    let committed_ops = AtomicUsize::new(0);
    let rejected_or_degraded_ops = AtomicUsize::new(0);
    let abrupt_disconnects_handled = AtomicUsize::new(0);

    thread::scope(|s| {
        for worker_id in 0..workers {
            let exec = &*harness.executor;
            let lm = &*harness.lease_manager;
            let clk = &*harness.clock;
            let b = &barrier;
            let committed = &committed_ops;
            let rejected = &rejected_or_degraded_ops;
            let disconnects = &abrupt_disconnects_handled;
            s.spawn(move || {
                b.wait();
                let conn_id = format!("mode-b-conn-{worker_id}");
                let auth = AuthContext {
                    principal: CallerPrincipal::unix_uid(
                        1000u32.saturating_add(worker_id as u32),
                        Some(conn_id.clone()),
                    ),
                    granted: PrivilegeLevel::ManageHardware,
                    trust_zone: TrustZone::Zone3UserSession,
                };
                let session = SessionIdentity::new(conn_id, 1, auth.principal.quota_key.clone());
                let worker_origin = ActionOrigin::Internal {
                    component: format!("mode-b-worker-{worker_id}"),
                };
                let profile_prefix = format!("Quiet-{worker_id}-");
                let idem_prefix = format!("idem-{worker_id}-");
                let disconnect_after_seq = if ops >= 2 { ops / 2 } else { 1 };
                let mut local_committed = 0usize;
                let mut local_rejected = 0usize;

                for seq in 0..ops {
                    clk.advance_awake(Duration::from_millis(1));
                    let corr = ((worker_id as u64 + 1) << 32) | (seq as u64 + 1);
                    let mut profile_id = String::with_capacity(profile_prefix.len() + 20);
                    profile_id.push_str(&profile_prefix);
                    let _ = write!(&mut profile_id, "{seq}");
                    let mut idem_key = String::with_capacity(idem_prefix.len() + 20);
                    idem_key.push_str(&idem_prefix);
                    let _ = write!(&mut idem_key, "{seq}");
                    let action_payload =
                        ActionPayload::Core(CoreCommand::SetTempProfile { profile_id });
                    let env = ActionEnvelope {
                        correlation_id: corr,
                        request: ActionRequest {
                            id: action_payload.action_id(),
                            schema_version: CONTRACT_VERSION,
                            idempotency_key: Some(idem_key),
                            expected_revision: None,
                            deadline_ms: Some(5_000),
                            payload: action_payload,
                            lease: Some(LeaseSpec {
                                scope: LeaseScope::SessionBound,
                                ttl_ms: Some(lease_ttl_ms),
                            }),
                        },
                        origin: worker_origin.clone(),
                        auth: auth.clone(),
                        session: Some(session.clone()),
                    };
                    let resp = exec.execute(env);
                    match resp.outcome {
                        ActionOutcome::Applied { .. } => {
                            local_committed += 1;
                        }
                        _ => {
                            local_rejected += 1;
                        }
                    }

                    if config.inject_abrupt_disconnect
                        && worker_id == 0
                        && seq + 1 == disconnect_after_seq
                    {
                        let revoked = lm.revoke_session(&session);
                        let none_remaining = if revoked.is_empty() {
                            false
                        } else {
                            let active = exec.get_active_leases_dto();
                            revoked
                                .iter()
                                .all(|h| !active.leases.iter().any(|l| l.lease_id == h.lease_id))
                        };

                        // ADR-11: verify post-revoke resurrection attempt on same session fails closed.
                        let post_payload = ActionPayload::Core(CoreCommand::SetTempProfile {
                            profile_id: "ResurrectionAttempt".to_owned(),
                        });
                        let post_env = ActionEnvelope {
                            correlation_id: ((worker_id as u64 + 1) << 32) | 0xFFFF_FFFF,
                            request: ActionRequest {
                                id: post_payload.action_id(),
                                schema_version: CONTRACT_VERSION,
                                idempotency_key: Some("idem-post-revoke".to_owned()),
                                expected_revision: None,
                                deadline_ms: Some(5_000),
                                payload: post_payload,
                                lease: Some(LeaseSpec {
                                    scope: LeaseScope::SessionBound,
                                    ttl_ms: Some(lease_ttl_ms),
                                }),
                            },
                            origin: worker_origin.clone(),
                            auth: auth.clone(),
                            session: Some(session.clone()),
                        };
                        let post_resp = exec.execute(post_env);
                        let fenced = matches!(
                            &post_resp.outcome,
                            ActionOutcome::Rejected(err)
                                if err.code == ActionErrorCode::ValidationError
                                    && err.message.contains("already revoked")
                        );
                        if matches!(post_resp.outcome, ActionOutcome::Applied { .. }) {
                            local_committed += 1;
                        } else {
                            local_rejected += 1;
                        }
                        if !revoked.is_empty() && none_remaining && fenced {
                            disconnects.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                }
                if local_committed > 0 {
                    committed.fetch_add(local_committed, Ordering::Relaxed);
                }
                if local_rejected > 0 {
                    rejected.fetch_add(local_rejected, Ordering::Relaxed);
                }
            });
        }
    });

    let committed = committed_ops.load(Ordering::Relaxed);
    let rejected = rejected_or_degraded_ops.load(Ordering::Relaxed);
    let disconnects = abrupt_disconnects_handled.load(Ordering::Relaxed);
    let total_requests = committed + rejected;
    ModeBReport {
        worker_threads: workers,
        total_requests,
        committed_ops: committed,
        rejected_or_degraded_ops: rejected,
        abrupt_disconnects_handled: disconnects,
        positive_witness: committed > 0,
        liveness_ok: total_requests > 0 && (!config.inject_abrupt_disconnect || disconnects == 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff_runner::DiffCohort;
    use ucc_contracts::ActionError;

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
        let trace = harness.black_box.export_trace("stand-int");
        assert!(serde_json::from_str::<serde_json::Value>(&trace.records[0].payload_json).is_ok());
        assert_eq!(
            harness.capabilities_dto().contract_version,
            CONTRACT_VERSION
        );
        assert!(!harness.active_leases_dto().leases.is_empty());
        assert!(harness.diagnostics_dto().published_revision >= 1);

        // Verify read_only_preview=true rejects mutations fail-closed.
        let mut ro = M16StandHarness::new(true);
        let ro_resp = ro.execute_core_command(
            CoreCommand::SetTempProfile {
                profile_id: "Balanced".to_owned(),
            },
            AuthContext::core_internal("stand-ro"),
            None,
            None,
            None,
        );
        assert!(matches!(
            ro_resp.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ReadOnlyPreview
        ));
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
        let bug07 = report
            .results
            .iter()
            .find(|r| r.scenario_id == "m16-pump-v12-forbidden")
            .expect("BUG-07 scenario present");
        assert_eq!(bug07.matched_bug_id.as_deref(), Some("BUG-07"));

        assert_eq!(
            normalize_m16_outcome(&ActionOutcome::Superseded { superseded_by: 99 }),
            NormalizedOutcome::DegradedSafe
        );
        assert_eq!(
            normalize_m16_outcome(&ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::CapabilityUnavailable,
                "unwired",
            ))),
            NormalizedOutcome::InfrastructureError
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

        let one = run_mode_b_m16_concurrent(ModeBConfig {
            worker_threads: 1,
            ops_per_worker: 1,
            inject_abrupt_disconnect: true,
        });
        assert!(one.positive_witness);
        assert!(one.liveness_ok);
        assert_eq!(one.abrupt_disconnects_handled, 1);

        let ten = run_mode_b_m16_concurrent(ModeBConfig {
            worker_threads: 10,
            ops_per_worker: 2,
            inject_abrupt_disconnect: false,
        });
        assert!(ten.positive_witness);
        assert!(ten.liveness_ok);
        assert_eq!(ten.abrupt_disconnects_handled, 0);
        assert_eq!(ten.committed_ops, 20);
    }
}
