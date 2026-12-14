// SPDX-License-Identifier: GPL-3.0-or-later
//! `SimRuntime`: unified deterministic Mode A simulation runtime combining `SimClock`,
//! `DeterministicScheduler`, `BackwardEulerSolver`, `FaultEngine`, `SimExecutionPorts`,
//! `ProfileTxController`, `FanSafetyController`, and bit-exact `WorldSnapshot` checkpoint/restore.

use std::collections::BTreeMap;

use crate::clock::{OpDeadline, SimClock};
use crate::controller::{FanSafetyController, ProfileTxController, ProfileTxReport, ProfileTxStep};
use crate::fault::FaultEngine;
use crate::math::{canonicalize_f64, DetRng};
use crate::plant::{
    AdversarialPlantEnvelope, PlantStepOutput, ThermalMarginReport, TimestampedActuatorEvent,
    PLANT_SNAPSHOT_RESOURCE_KEY,
};
use crate::ports::{AuthToken, ResourceKey, ResourceValue, SimExecutionPorts};
use crate::scheduler::{
    DeterministicScheduler, EventKey, RetroPolicy, SchedulerError, SimEvent, SimEventPayload,
    SimPhase,
};
use crate::snapshot::{OracleState, SessionState, WorldSnapshot, WORLD_SNAPSHOT_SCHEMA_VERSION};
use crate::solver::{BackwardEulerSolver, InfraErrorReason, SolverError, Verdict};
use crate::trace::{BlackBoxConfig, BlackBoxRingBuffer, TracePrivacyClass};

/// Default initial UTC calendar epoch (2026-01-01T00:00:00Z in nanoseconds).
pub const DEFAULT_INITIAL_CALENDAR_NS: i64 = 1_767_225_600_000_000_000;

/// Unified deterministic Mode A simulation runtime.
#[derive(Debug, Clone)]
pub struct SimRuntime {
    pub clock: SimClock,
    pub scheduler: DeterministicScheduler,
    pub solver: BackwardEulerSolver,
    pub plant: AdversarialPlantEnvelope,
    pub faults: FaultEngine,
    pub ports: SimExecutionPorts,
    pub controller: ProfileTxController,
    pub session: SessionState,
    pub oracle: OracleState,
    pub black_box: BlackBoxRingBuffer,
}

impl SimRuntime {
    /// Creates a new deterministic `SimRuntime` for `seed` and `scenario_id`.
    pub fn new(seed: u64, scenario_id: impl Into<String>) -> Self {
        let mut rng_streams = BTreeMap::new();
        rng_streams.insert(
            "plant".to_owned(),
            DetRng::from_seed_and_label(seed, "plant"),
        );
        rng_streams.insert(
            "faults".to_owned(),
            DetRng::from_seed_and_label(seed, "faults"),
        );
        let mut active_principals = BTreeMap::new();
        active_principals.insert("ucc-sim-client".to_owned(), 1);

        let plant = AdversarialPlantEnvelope::default();
        let mut ports = SimExecutionPorts::default();
        ports.set_cpu_temp(plant.cpu_temp_c);
        ports.hardware.ambient_temp_c = plant.ambient_temp_c;
        ports.hardware.r_th_base = plant.params.r_sink_to_amb_base_k_per_w;
        ports.hardware.c_th = plant.params.c_cpu_j_per_k;

        Self {
            clock: SimClock::from_seed(seed, DEFAULT_INITIAL_CALENDAR_NS),
            scheduler: DeterministicScheduler::new(1024, RetroPolicy::Reject),
            solver: BackwardEulerSolver::default(),
            plant,
            faults: FaultEngine::new(),
            ports,
            controller: ProfileTxController::new(),
            session: SessionState {
                seed,
                scenario_id: scenario_id.into(),
                active_principals,
                rng_streams,
            },
            oracle: OracleState::default(),
            black_box: BlackBoxRingBuffer::default(),
        }
    }

    /// Schedules an event in the `DeterministicScheduler`.
    pub fn schedule(
        &mut self,
        t_ns: u64,
        phase: SimPhase,
        microstep: u32,
        source_id: u32,
        payload: SimEventPayload,
    ) -> Result<EventKey, SchedulerError> {
        self.scheduler
            .schedule(t_ns, phase, microstep, source_id, payload)
    }

    /// Executes a profile transaction via the M16 `ProfileTxController`.
    pub fn execute_profile_tx(
        &mut self,
        steps: &[ProfileTxStep],
        deadline: OpDeadline,
    ) -> ProfileTxReport {
        let auth = AuthToken {
            principal: "ucc-sim-client".to_owned(),
            owner_generation: self.ports.current_generation(),
            authorized: true,
        };
        self.controller.execute_tx(
            steps,
            &auth,
            deadline,
            &mut self.ports,
            &self.clock,
            &mut self.faults,
        )
    }

    /// Contract `C11` verdict dominance rank (`Violation > InfrastructureError > Inconclusive > Pass`).
    const fn verdict_dominance_rank(verdict: &Verdict) -> u8 {
        match verdict {
            Verdict::NotApplicable => 0,
            Verdict::Pass => 1,
            Verdict::Inconclusive { .. } => 2,
            Verdict::InfrastructureError { .. } => 3,
            Verdict::Violation { .. } => 4,
        }
    }

    /// Upper bound on retained `Verdict::Violation` reason strings.
    pub(crate) const MAX_VIOLATION_REASONS: usize = 128;

    fn push_violation_reason(reasons: &mut Vec<String>, msg: String) {
        if reasons.len() < Self::MAX_VIOLATION_REASONS {
            reasons.push(msg);
        }
    }

    /// Records a non-`Pass` verdict on `oracle.verdict` while preserving strict
    /// Contract `C11` dominance (`Violation > InfrastructureError > Inconclusive > Pass`).
    fn record_non_pass_verdict(&mut self, verdict: &Verdict) {
        match (&mut self.oracle.verdict, verdict) {
            (
                Verdict::Violation { reasons },
                Verdict::Violation {
                    reasons: new_reasons,
                },
            ) => {
                for r in new_reasons {
                    Self::push_violation_reason(reasons, r.clone());
                }
            }
            (current, incoming) => {
                let is_initial_no_audit = matches!(
                    current,
                    Verdict::Inconclusive { reason } if reason == "no oracle audits performed"
                );
                if (is_initial_no_audit && Self::verdict_dominance_rank(incoming) >= 2)
                    || Self::verdict_dominance_rank(incoming)
                        > Self::verdict_dominance_rank(current)
                {
                    *current = match incoming {
                        Verdict::Violation { reasons } => Verdict::Violation {
                            reasons: reasons
                                .iter()
                                .take(Self::MAX_VIOLATION_REASONS)
                                .cloned()
                                .collect(),
                        },
                        other => other.clone(),
                    };
                }
            }
        }
    }

    /// Enables or reconfigures the opt-in `<= 256 KiB` Black-Box trace ring buffer (`STAND.TRACE`).
    pub fn configure_black_box(&mut self, config: BlackBoxConfig) {
        self.black_box
            .reconfigure(config, self.clock.boot_now().boot_ns);
    }

    /// Pops and executes the next scheduled event in canonical order.
    pub fn step_next(&mut self) -> Result<Option<SimEvent>, Verdict> {
        self.step_next_inner(None)
    }

    fn step_next_inner(&mut self, max_t_ns: Option<u64>) -> Result<Option<SimEvent>, Verdict> {
        let next = match max_t_ns {
            Some(limit) => self.scheduler.pop_next_if_le(&mut self.clock, limit),
            None => self.scheduler.pop_next(&mut self.clock),
        };
        let next = match next {
            Ok(ev) => ev,
            Err(verdict) => {
                self.record_non_pass_verdict(&verdict);
                return Err(verdict);
            }
        };
        let Some(event) = next else {
            return Ok(None);
        };

        match &event.payload {
            SimEventPayload::ThermalPlantStep { dt_ns, power_w } => {
                if !self.ports.hardware.r_th_base.is_finite()
                    || self.ports.hardware.r_th_base <= 0.0
                    || !self.ports.hardware.c_th.is_finite()
                    || self.ports.hardware.c_th <= 0.0
                    || *dt_ns == 0
                    || !power_w.is_finite()
                    || *power_w < 0.0
                    || !self.ports.hardware.cpu_temp_c.is_finite()
                    || !self.ports.hardware.ambient_temp_c.is_finite()
                {
                    let v = Verdict::from(SolverError::SolverNonConvergence {
                        reason: "invalid thermal step inputs or RC parameters".to_owned(),
                        iter: 0,
                        residual: None,
                    });
                    self.record_non_pass_verdict(&v);
                    return Err(v);
                }
                let dt_s = (*dt_ns as f64) * 1e-9;
                let mut staged_plant_rng = self.session.rng_streams.get("plant").cloned();
                let noise = staged_plant_rng
                    .as_mut()
                    .map(|r| (r.next_unit_f64() - 0.5) * 0.1)
                    .unwrap_or(0.0);
                // Save the 6 Copy scalars before in-place step so any solver failure restores self.plant cleanly.
                let saved_r_sink = self.plant.params.r_sink_to_amb_base_k_per_w;
                let saved_c_cpu = self.plant.params.c_cpu_j_per_k;
                let saved_fan_duty = self.plant.fan_duty_pct;
                let saved_ambient = self.plant.ambient_temp_c;
                let saved_cpu_temp = self.plant.cpu_temp_c;
                let saved_cpu_power = self.plant.cpu_power_w;

                let has_profiles = !self.plant.active_profiles.is_empty();
                let has_worst_case_ambient = has_profiles
                    && self
                        .plant
                        .active_profiles
                        .contains_key("worst_case_ambient");
                let has_sudden_load_step =
                    has_profiles && self.plant.active_profiles.contains_key("sudden_load_step");

                self.plant.params.r_sink_to_amb_base_k_per_w =
                    canonicalize_f64(self.ports.hardware.r_th_base);
                self.plant.params.c_cpu_j_per_k = canonicalize_f64(self.ports.hardware.c_th);
                self.plant.fan_duty_pct = self.ports.current_fan_duty_pct();
                if !has_worst_case_ambient {
                    self.plant.ambient_temp_c =
                        canonicalize_f64(self.ports.hardware.ambient_temp_c);
                }
                self.plant.cpu_temp_c = canonicalize_f64(self.ports.hardware.cpu_temp_c);
                if !has_sudden_load_step {
                    self.plant.cpu_power_w = canonicalize_f64((*power_w + noise).max(0.0));
                }
                let out = self.plant.step_dt(&self.solver, dt_s).map_err(|err| {
                    self.plant.params.r_sink_to_amb_base_k_per_w = saved_r_sink;
                    self.plant.params.c_cpu_j_per_k = saved_c_cpu;
                    self.plant.fan_duty_pct = saved_fan_duty;
                    self.plant.ambient_temp_c = saved_ambient;
                    self.plant.cpu_temp_c = saved_cpu_temp;
                    self.plant.cpu_power_w = saved_cpu_power;
                    let v = Verdict::from(err);
                    self.record_non_pass_verdict(&v);
                    v
                })?;
                if let (Some(rng), Some(slot)) =
                    (staged_plant_rng, self.session.rng_streams.get_mut("plant"))
                {
                    *slot = rng;
                }
                self.plant.last_boot_ns = self.clock.boot_now().boot_ns;
                self.ports.set_cpu_temp(out.cpu_temp_c);
                if has_worst_case_ambient {
                    self.ports.hardware.ambient_temp_c =
                        canonicalize_f64(self.plant.ambient_temp_c);
                }
            }
            SimEventPayload::SensorSample => {
                let t = canonicalize_f64(self.ports.hardware.cpu_temp_c);
                if t.is_finite() && t > self.oracle.observed_max_temp_c {
                    self.oracle.observed_max_temp_c = t;
                }
            }
            SimEventPayload::EcThermalCheck {
                threshold_c,
                override_duty,
            } => {
                if !self.ports.hardware.cpu_temp_c.is_finite()
                    || !threshold_c.is_finite()
                    || self.ports.hardware.cpu_temp_c >= *threshold_c
                {
                    self.ports.inject_ec_autonomous_write(
                        &ResourceKey::FanDuty(0),
                        ResourceValue::Int(*override_duty),
                    );
                }
            }
            SimEventPayload::ControllerTick { label } => {
                self.oracle
                    .invariant_outcomes
                    .insert(format!("tick:{label}"), "ok".to_owned());
            }
            SimEventPayload::PrepareForSleep => {
                let _ =
                    FanSafetyController::prepare_for_sleep(&mut self.controller, &mut self.ports);
            }
            SimEventPayload::SuspendAdvance { sleep_duration_ns } => {
                self.plant.validate_state(&self.solver).map_err(|err| {
                    let v = Verdict::from(err);
                    self.record_non_pass_verdict(&v);
                    v
                })?;
                self.clock.advance_suspend(*sleep_duration_ns);
            }
            SimEventPayload::ResumeReconciliation => {
                let _ = FanSafetyController::resume_reconciliation(
                    &mut self.controller,
                    &mut self.ports,
                    &self.clock,
                );
            }
            SimEventPayload::OracleAudit => {
                self.oracle.audits_performed = self.oracle.audits_performed.saturating_add(1);
                let prev_status = self
                    .oracle
                    .invariant_outcomes
                    .get("thermal_ceiling_105c")
                    .map(String::as_str);
                let cpu_t = self.ports.hardware.cpu_temp_c;
                if !cpu_t.is_finite() || cpu_t > 105.0 {
                    let msg = if !cpu_t.is_finite() {
                        format!("non-finite CPU temperature sensor reading: {cpu_t}")
                    } else {
                        format!("thermal limit exceeded: {cpu_t:.2} C")
                    };
                    match &mut self.oracle.verdict {
                        Verdict::Violation { reasons } => Self::push_violation_reason(reasons, msg),
                        other => {
                            *other = Verdict::Violation { reasons: vec![msg] };
                        }
                    }
                    if prev_status != Some("violation") {
                        if let Some(slot) = self
                            .oracle
                            .invariant_outcomes
                            .get_mut("thermal_ceiling_105c")
                        {
                            slot.clear();
                            slot.push_str("violation");
                        } else {
                            self.oracle
                                .invariant_outcomes
                                .insert("thermal_ceiling_105c".to_owned(), "violation".to_owned());
                        }
                    }
                } else {
                    // UCC-07: Single-sample thermal check is strictly diagnostic and MUST NOT
                    // promote the run-level verdict to Verdict::Pass. Run-level Pass is only
                    // achievable through `SimRuntime::evaluate_run_verdict` backed by scoped
                    // `FourWayOracle::evaluate_scoped` with full required witnesses, controls,
                    // and trace-bound independent origin proof.
                    if matches!(
                        &self.oracle.verdict,
                        Verdict::Inconclusive { reason } if reason == "no oracle audits performed"
                    ) {
                        self.oracle.verdict = Verdict::Inconclusive {
                            reason: "diagnostic thermal check only; run-level Pass requires scoped FourWayOracle evaluation".to_owned(),
                        };
                    }
                    if prev_status != Some("violation") && prev_status != Some("diagnostic_ok") {
                        if let Some(slot) = self
                            .oracle
                            .invariant_outcomes
                            .get_mut("thermal_ceiling_105c")
                        {
                            slot.clear();
                            slot.push_str("diagnostic_ok");
                        } else {
                            self.oracle.invariant_outcomes.insert(
                                "thermal_ceiling_105c".to_owned(),
                                "diagnostic_ok".to_owned(),
                            );
                        }
                    }
                }
                if self.black_box.is_enabled() {
                    #[derive(serde::Serialize)]
                    struct OracleAuditTracePayload {
                        audits: u64,
                        cpu_temp_c: Option<f64>,
                    }
                    let temp_val = if cpu_t.is_finite() {
                        Some(crate::math::canonicalize_f64(cpu_t))
                    } else {
                        None
                    };
                    let _ = self.black_box.push_serialized(
                        self.clock.boot_now().boot_ns,
                        "oracle_audit",
                        TracePrivacyClass::PublicTelemetry,
                        &OracleAuditTracePayload {
                            audits: self.oracle.audits_performed,
                            cpu_temp_c: temp_val,
                        },
                    );
                }
            }
            SimEventPayload::Custom { tag, value } => {
                self.oracle
                    .invariant_outcomes
                    .insert(format!("custom:{tag}"), value.to_string());
            }
        }

        Ok(Some(event))
    }

    /// Advances the coupled 2-node + shared-heatsink `AdversarialPlantEnvelope` over
    /// `[start_boot_ns, end_boot_ns]` with multi-rate splitting on `TimestampedActuatorEvent`s,
    /// mirroring CPU temperature back into `ports.hardware` and `oracle.observed_max_temp_c`.
    pub fn step_adversarial_plant(
        &mut self,
        start_boot_ns: u64,
        end_boot_ns: u64,
        events: &[TimestampedActuatorEvent],
    ) -> Result<PlantStepOutput, Verdict> {
        let out = self
            .plant
            .step_multi_rate(&self.solver, start_boot_ns, end_boot_ns, events)
            .map_err(|err| {
                let v = Verdict::from(err);
                self.record_non_pass_verdict(&v);
                v
            })?;
        self.ports.set_cpu_temp(out.cpu_temp_c);
        self.ports.hardware.ambient_temp_c = canonicalize_f64(self.plant.ambient_temp_c);
        let peak_temp_c = out.peak_cpu_temp_c.max(out.peak_gpu_temp_c);
        if peak_temp_c > self.oracle.observed_max_temp_c {
            self.oracle.observed_max_temp_c = canonicalize_f64(peak_temp_c);
        }
        Ok(out)
    }

    /// Evaluates the Contract `C03` safety margin inequality
    /// `T_deadman + latency_to_safe + uncertainty < thermal_margin` on the current plant envelope.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_thermal_margin(
        &self,
        deadman_timeout_s: f64,
        latency_to_safe_s: f64,
        uncertainty_s: f64,
        critical_cpu_c: f64,
        critical_gpu_c: f64,
        step_s: f64,
        max_horizon_s: f64,
    ) -> Result<ThermalMarginReport, Verdict> {
        self.plant
            .evaluate_thermal_margin(
                &self.solver,
                deadman_timeout_s,
                latency_to_safe_s,
                uncertainty_s,
                critical_cpu_c,
                critical_gpu_c,
                step_s,
                max_horizon_s,
            )
            .map_err(Verdict::from)
    }

    /// Runs all scheduled events with `t_ns <= end_t_ns`.
    ///
    /// Note (`UCC-07`): in-loop `SimEventPayload::OracleAudit` performs only a diagnostic
    /// thermal ceiling check and never promotes the run-level verdict to `Verdict::Pass`.
    /// Call [`Self::evaluate_run_verdict`] with an independent [`ucc_safety_contract::OracleTrace`]
    /// and [`ucc_safety_contract::RunCompletenessSpec`] to certify a run-level verdict.
    pub fn run_until(&mut self, end_t_ns: u64) -> Verdict {
        if matches!(self.oracle.verdict, Verdict::InfrastructureError { .. }) {
            return self.oracle.verdict.clone();
        }
        loop {
            match self.step_next_inner(Some(end_t_ns)) {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return self.oracle.verdict.clone(),
            }
        }
    }

    /// Evaluates a full run-level or scoped verdict through the epistemically isolated
    /// [`ucc_safety_contract::FourWayOracle::evaluate_scoped`] (`UCC-07`, `C11`).
    ///
    /// Preserves C11 dominance (`Violation > InfrastructureError > Inconclusive > Pass`):
    /// any previously latched runtime `Violation` or `InfrastructureError` cannot be cleared,
    /// and `self.oracle.verdict` becomes `Verdict::Pass` iff `assessment.run_level_pass_eligible`
    /// is true and `assessment.overall_verdict == ucc_safety_contract::Verdict::Pass`.
    pub fn evaluate_run_verdict(
        &mut self,
        trace: &ucc_safety_contract::OracleTrace,
        spec: &ucc_safety_contract::RunCompletenessSpec,
    ) -> ucc_safety_contract::RunVerdictAssessment {
        self.oracle.audits_performed = self.oracle.audits_performed.saturating_add(1);
        let mut assessment =
            ucc_safety_contract::FourWayOracle::shared_default().evaluate_scoped(trace, spec);

        let contract_reasons: Vec<String> = assessment
            .report
            .reasons
            .iter()
            .chain(assessment.reasons.iter())
            .cloned()
            .collect();

        for (inv_id, outcome) in &assessment.report.outcomes {
            let status = match outcome.verdict {
                ucc_safety_contract::Verdict::Pass => "pass",
                ucc_safety_contract::Verdict::Violation => "violation",
                ucc_safety_contract::Verdict::Inconclusive => "inconclusive",
                ucc_safety_contract::Verdict::InfrastructureError => "infrastructure_error",
                ucc_safety_contract::Verdict::Unsupported => "unsupported",
            };
            self.oracle
                .invariant_outcomes
                .insert(inv_id.as_str().to_owned(), status.to_owned());
        }

        match &mut self.oracle.verdict {
            Verdict::Violation { reasons } => {
                if assessment.overall_verdict == ucc_safety_contract::Verdict::Violation {
                    for r in contract_reasons {
                        if reasons.len() < Self::MAX_VIOLATION_REASONS {
                            reasons.push(r);
                        }
                    }
                }
                assessment.overall_verdict = ucc_safety_contract::Verdict::Violation;
                assessment.run_level_pass_eligible = false;
                assessment.reasons.push(
                    "prior runtime safety violation is latched in SimRuntime (C11 dominance)"
                        .to_owned(),
                );
            }
            Verdict::InfrastructureError { .. } => {
                if assessment.overall_verdict == ucc_safety_contract::Verdict::Violation {
                    let reasons = if contract_reasons.is_empty() {
                        vec!["scoped FourWayOracle reported safety violation".to_owned()]
                    } else {
                        contract_reasons
                            .into_iter()
                            .take(Self::MAX_VIOLATION_REASONS)
                            .collect()
                    };
                    self.oracle.verdict = Verdict::Violation { reasons };
                    assessment.run_level_pass_eligible = false;
                } else {
                    assessment.overall_verdict = ucc_safety_contract::Verdict::InfrastructureError;
                    assessment.run_level_pass_eligible = false;
                    assessment.reasons.push(
                        "prior runtime infrastructure error is latched in SimRuntime (C11 dominance)"
                            .to_owned(),
                    );
                }
            }
            _ => match assessment.overall_verdict {
                ucc_safety_contract::Verdict::Violation => {
                    let reasons = if contract_reasons.is_empty() {
                        vec!["scoped FourWayOracle reported safety violation".to_owned()]
                    } else {
                        contract_reasons
                            .into_iter()
                            .take(Self::MAX_VIOLATION_REASONS)
                            .collect()
                    };
                    self.oracle.verdict = Verdict::Violation { reasons };
                }
                ucc_safety_contract::Verdict::InfrastructureError => {
                    let joined = if contract_reasons.is_empty() {
                        "scoped FourWayOracle reported infrastructure error".to_owned()
                    } else {
                        contract_reasons.join("; ")
                    };
                    self.oracle.verdict = Verdict::InfrastructureError {
                        reason: crate::solver::InfraErrorReason::SolverNonConvergence {
                            reason: joined,
                            iter: 0,
                            residual: None,
                        },
                    };
                }
                ucc_safety_contract::Verdict::Pass if assessment.run_level_pass_eligible => {
                    self.oracle.verdict = Verdict::Pass;
                }
                _ => {
                    let reason = if contract_reasons.is_empty() {
                        "scoped FourWayOracle did not certify run-level Pass".to_owned()
                    } else {
                        contract_reasons.join("; ")
                    };
                    self.oracle.verdict = Verdict::Inconclusive { reason };
                }
            },
        }

        assessment
    }

    /// Captures a canonical schema v2 `WorldSnapshot` containing all 10 mandatory sections,
    /// including first-class `plant_state` and `replay_state` (`C09`).
    pub fn snapshot(&self) -> WorldSnapshot {
        let mut oracle_state = self.oracle.clone();
        oracle_state.observed_max_temp_c = canonicalize_f64(oracle_state.observed_max_temp_c);
        let hardware_state = self.ports.hardware.canonicalized();
        WorldSnapshot {
            schema_version: WORLD_SNAPSHOT_SCHEMA_VERSION,
            hardware_state,
            controller_state: self.controller.state.clone(),
            scheduler_state: self
                .scheduler
                .snapshot_state_with_solver(&self.clock, self.solver.canonicalized()),
            execution_state: self.ports.execution.clone(),
            persistence_state: self.ports.persistence.clone(),
            fault_state: self.faults.snapshot_state(),
            session_state: self.session.clone(),
            oracle_state,
            plant_state: Some(self.plant.canonicalized()),
            replay_state: Some(self.black_box.clone()),
        }
    }

    /// Fail-closed restore from `snapshot` (C09 / A3-RC-001): requires a validated complete v2
    /// checkpoint containing plant, scheduler, clock, fault, and replay states; never falls back
    /// to default plant or empty replay buffers.
    pub fn try_restore(snapshot: &WorldSnapshot) -> Result<Self, String> {
        snapshot.validate_complete()?;
        let (scheduler, clock) = DeterministicScheduler::from_state(&snapshot.scheduler_state);
        let hardware = snapshot.hardware_state.canonicalized();
        let plant = snapshot
            .plant_state
            .as_ref()
            .ok_or_else(|| "WorldSnapshot missing required plant_state".to_owned())?
            .canonicalized();
        let black_box = snapshot
            .replay_state
            .as_ref()
            .ok_or_else(|| "WorldSnapshot missing required replay_state".to_owned())?
            .clone();
        let ports = SimExecutionPorts {
            hardware,
            execution: snapshot.execution_state.clone(),
            persistence: snapshot.persistence_state.clone(),
        };
        let mut oracle = snapshot.oracle_state.clone();
        oracle.observed_max_temp_c = canonicalize_f64(oracle.observed_max_temp_c);
        Ok(Self {
            clock,
            scheduler,
            solver: snapshot.scheduler_state.solver.canonicalized(),
            plant,
            faults: FaultEngine::from_state(&snapshot.fault_state),
            ports,
            controller: ProfileTxController::from_state(snapshot.controller_state.clone()),
            session: snapshot.session_state.clone(),
            oracle,
            black_box,
        })
    }

    /// Restores a fresh `SimRuntime` bit-for-bit from `snapshot`, including rolling
    /// `SimClock` back to the exact saved timestamp, restoring `BackwardEulerSolver`
    /// parameters from `scheduler_state`, and restoring `AdversarialPlantEnvelope` (P0-04 / C09).
    ///
    /// If snapshot validation (`try_restore` / `validate_complete`) fails, fails closed by
    /// latching `Verdict::InfrastructureError` in `oracle.verdict` rather than silently succeeding.
    pub fn restore(snapshot: &WorldSnapshot) -> Self {
        match Self::try_restore(snapshot) {
            Ok(rt) => rt,
            Err(reason) => {
                let (_, clock) = DeterministicScheduler::from_state(&snapshot.scheduler_state);
                // Do not execute unvalidated scheduler events from a corrupt snapshot (R6-P3-1).
                let scheduler = DeterministicScheduler::default();
                let mut hardware = snapshot.hardware_state.canonicalized();
                hardware
                    .resources
                    .remove(&ResourceKey::Custom(PLANT_SNAPSHOT_RESOURCE_KEY.to_owned()));
                let ports = SimExecutionPorts {
                    hardware,
                    execution: snapshot.execution_state.clone(),
                    persistence: snapshot.persistence_state.clone(),
                };
                let mut oracle = snapshot.oracle_state.clone();
                oracle.observed_max_temp_c = canonicalize_f64(oracle.observed_max_temp_c);
                if !matches!(oracle.verdict, Verdict::Violation { .. }) {
                    oracle.verdict = Verdict::InfrastructureError {
                        reason: InfraErrorReason::SolverNonConvergence {
                            reason,
                            iter: 0,
                            residual: None,
                        },
                    };
                }
                Self {
                    clock,
                    scheduler,
                    solver: snapshot.scheduler_state.solver.canonicalized(),
                    plant: AdversarialPlantEnvelope::default(),
                    faults: FaultEngine::from_state(&snapshot.fault_state),
                    ports,
                    controller: ProfileTxController::from_state(snapshot.controller_state.clone()),
                    session: snapshot.session_state.clone(),
                    oracle,
                    black_box: BlackBoxRingBuffer::default(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::AwakeInstant;

    #[test]
    fn fan_duty_100_produces_strictly_lower_plant_cpu_temp_than_fan_duty_0() {
        let run_with_fan_duty = |duty: i64| -> SimRuntime {
            let mut rt = SimRuntime::new(0x0F45_0001, format!("f45_fan_{duty}"));
            let tx = rt.execute_profile_tx(
                &[
                    ProfileTxStep {
                        resource: ResourceKey::FanMode,
                        target_value: ResourceValue::Text("manual".to_owned()),
                    },
                    ProfileTxStep {
                        resource: ResourceKey::FanDuty(0),
                        target_value: ResourceValue::Int(duty),
                    },
                ],
                OpDeadline::Awake(AwakeInstant(1_000_000_000)),
            );
            assert_eq!(tx.outcome, crate::controller::TxOutcome::Committed);
            for step in 1..=10u64 {
                rt.schedule(
                    step * 1_000_000_000,
                    SimPhase::PlantStep,
                    0,
                    1,
                    SimEventPayload::ThermalPlantStep {
                        dt_ns: 1_000_000_000,
                        power_w: 85.0,
                    },
                )
                .expect("schedule thermal step");
            }
            rt.schedule(
                10_500_000_000,
                SimPhase::OracleAudit,
                0,
                2,
                SimEventPayload::OracleAudit,
            )
            .expect("schedule audit");
            let verdict = rt.run_until(11_000_000_000);
            assert!(
                matches!(verdict, Verdict::Inconclusive { .. }),
                "single-sample OracleAudit must stay diagnostic Inconclusive (UCC-07), got {verdict:?}"
            );
            assert!(rt.oracle.audits_performed > 0);
            rt
        };

        let rt_fan100 = run_with_fan_duty(100);
        let rt_fan0 = run_with_fan_duty(0);

        assert_eq!(rt_fan100.plant.fan_duty_pct, 100);
        assert_eq!(rt_fan0.plant.fan_duty_pct, 0);
        assert_eq!(rt_fan100.plant.total_substeps, 10);
        assert_eq!(rt_fan0.plant.total_substeps, 10);
        assert!(
            rt_fan100.plant.cpu_temp_c < rt_fan0.plant.cpu_temp_c,
            "expected FanDuty=100 ({:.3} C) < FanDuty=0 ({:.3} C)",
            rt_fan100.plant.cpu_temp_c,
            rt_fan0.plant.cpu_temp_c
        );
        assert!((rt_fan100.ports.hardware.cpu_temp_c - rt_fan100.plant.cpu_temp_c).abs() < 1e-12);
        assert!((rt_fan0.ports.hardware.cpu_temp_c - rt_fan0.plant.cpu_temp_c).abs() < 1e-12);
    }

    #[test]
    fn ucc07_empty_trace_and_single_oracle_audit_never_promote_to_pass() {
        // 1. Empty runtime with zero events must remain Inconclusive.
        let mut empty_rt = SimRuntime::new(0x0CC0_0001, "ucc07-empty");
        assert!(matches!(
            empty_rt.run_until(1_000_000_000),
            Verdict::Inconclusive { .. }
        ));

        // 2. Single-sample OracleAudit is strictly diagnostic and must never promote to Pass.
        let mut diag_rt = SimRuntime::new(0x0CC0_0002, "ucc07-diagnostic-only");
        diag_rt
            .schedule(
                500_000_000,
                SimPhase::PlantStep,
                0,
                1,
                SimEventPayload::ThermalPlantStep {
                    dt_ns: 500_000_000,
                    power_w: 35.0,
                },
            )
            .expect("schedule plant step");
        diag_rt
            .schedule(
                600_000_000,
                SimPhase::OracleAudit,
                0,
                2,
                SimEventPayload::OracleAudit,
            )
            .expect("schedule diagnostic audit");
        let diag_verdict = diag_rt.run_until(1_000_000_000);
        assert!(
            matches!(diag_verdict, Verdict::Inconclusive { .. }),
            "diagnostic OracleAudit must never return Verdict::Pass, got {diag_verdict:?}"
        );
        assert!(diag_rt.oracle.audits_performed > 0);
    }

    #[test]
    fn ucc07_evaluate_run_verdict_enforces_scoped_channels_provenance_and_contradictions() {
        use std::collections::{BTreeMap, BTreeSet};
        use ucc_safety_contract::{
            bind_origin_proof, BatteryThresholdObservation, ExtendedOracleObservations,
            InvariantId, ObservedPumpVoltage, OracleOriginProof, OracleTrace, PlantSample,
            PowerLimitObservation, RunCompletenessSpec, TraceMetadata, VerdictScope,
            INV_HW_BATTERY_CHARGE_THRESHOLDS, INV_HW_NO_PUMP_V12, INV_HW_POWER_LIMIT_ENVELOPE,
        };

        let make_trace = |pl1: u32, pl2: u32, pl4: u32| OracleTrace {
            samples: vec![PlantSample {
                timestamp_ns: 1_000_000,
                cpu_temp_c: Some(62.0),
                gpu_temp_c: Some(55.0),
                fan_duty_pct: Some(50),
                fan_manual_mode: false,
                pump_voltage: Some(ObservedPumpVoltage::V11),
                thermal_safety_fallback_active: false,
            }],
            extended: ExtendedOracleObservations {
                battery_thresholds: vec![BatteryThresholdObservation {
                    timestamp_ns: 1_000_000,
                    start_pct: 40,
                    end_pct: 80,
                    min_hysteresis_pct: 5,
                }],
                power_limits: vec![PowerLimitObservation {
                    timestamp_ns: 1_000_000,
                    pl1_watts: pl1,
                    pl2_watts: pl2,
                    pl4_watts: pl4,
                    max_platform_pl4_watts: 250,
                    pwup_level: None,
                }],
                ..ExtendedOracleObservations::default()
            },
            metadata: TraceMetadata {
                platform_supported: true,
                positive_witnesses: 3,
                clock_sync_verified: true,
                gaps: Vec::new(),
            },
            ..OracleTrace::default()
        };

        let mut required_invariants = BTreeSet::new();
        required_invariants.insert(InvariantId::from(INV_HW_NO_PUMP_V12));
        required_invariants.insert(InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS));
        required_invariants.insert(InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE));

        let mut required_witnesses = BTreeSet::new();
        required_witnesses.insert("plant_samples".to_owned());
        required_witnesses.insert("battery_thresholds".to_owned());
        required_witnesses.insert("power_limits".to_owned());

        let mut channel_sources = BTreeMap::new();
        channel_sources.insert("plant_samples".to_owned(), "observer::plant_adc".to_owned());
        channel_sources.insert(
            "battery_thresholds".to_owned(),
            "observer::ec_charge_port".to_owned(),
        );
        channel_sources.insert(
            "power_limits".to_owned(),
            "observer::rapl_msr_port".to_owned(),
        );

        // 1. Positive scenario: complete multi-channel trace with bound origin proof -> Verdict::Pass.
        let good_trace = make_trace(45, 80, 120);
        let good_spec = RunCompletenessSpec {
            scope: VerdictScope::RunLevel,
            required_invariants: required_invariants.clone(),
            required_witnesses: required_witnesses.clone(),
            require_positive_control: true,
            require_negative_control: true,
            negative_control_verified: true,
            origin_proof: bind_origin_proof(
                "ucc-safety-contract::FourWayOracle",
                "ucc-sim-runtime::SimRuntime",
                &good_trace,
                channel_sources.clone(),
            ),
        };
        let mut rt_pass = SimRuntime::new(0x0CC0_0003, "ucc07-scoped-pass");
        let pass_assessment = rt_pass.evaluate_run_verdict(&good_trace, &good_spec);
        assert!(pass_assessment.run_level_pass_eligible);
        assert_eq!(rt_pass.oracle.verdict, Verdict::Pass);

        // 2. Missing required channel -> Inconclusive (never Pass).
        let mut missing_trace = make_trace(45, 80, 120);
        missing_trace.extended.power_limits.clear();
        let mut missing_spec = good_spec.clone();
        missing_spec.origin_proof = bind_origin_proof(
            "ucc-safety-contract::FourWayOracle",
            "ucc-sim-runtime::SimRuntime",
            &missing_trace,
            channel_sources.clone(),
        );
        let mut rt_missing = SimRuntime::new(0x0CC0_0004, "ucc07-missing-channel");
        let missing_assessment = rt_missing.evaluate_run_verdict(&missing_trace, &missing_spec);
        assert!(!missing_assessment.run_level_pass_eligible);
        assert!(matches!(
            rt_missing.oracle.verdict,
            Verdict::Inconclusive { .. }
        ));

        // 3. Unbound/forged origin proof (distinct strings without trace SHA-256 digest) -> Inconclusive.
        let mut forged_spec = good_spec.clone();
        forged_spec.origin_proof = OracleOriginProof {
            oracle_origin_id: "oracle-string".to_owned(),
            sut_origin_id: "sut-string".to_owned(),
            observation_digest_sha256: None,
            channel_sources: BTreeMap::new(),
        };
        let mut rt_forged = SimRuntime::new(0x0CC0_0005, "ucc07-forged-origin");
        let forged_assessment = rt_forged.evaluate_run_verdict(&good_trace, &forged_spec);
        assert!(!forged_assessment.run_level_pass_eligible);
        assert!(matches!(
            rt_forged.oracle.verdict,
            Verdict::Inconclusive { .. }
        ));

        // 4. Contradictory observation (two conflicting power limit readings at same timestamp) -> Inconclusive.
        let mut contra_trace = make_trace(45, 80, 120);
        contra_trace
            .extended
            .power_limits
            .push(PowerLimitObservation {
                timestamp_ns: 1_000_000,
                pl1_watts: 65,
                pl2_watts: 80,
                pl4_watts: 120,
                max_platform_pl4_watts: 250,
                pwup_level: None,
            });
        let mut contra_spec = good_spec.clone();
        contra_spec.origin_proof = bind_origin_proof(
            "ucc-safety-contract::FourWayOracle",
            "ucc-sim-runtime::SimRuntime",
            &contra_trace,
            channel_sources,
        );
        let mut rt_contra = SimRuntime::new(0x0CC0_0006, "ucc07-contradiction");
        let contra_assessment = rt_contra.evaluate_run_verdict(&contra_trace, &contra_spec);
        assert!(!contra_assessment.run_level_pass_eligible);
        assert!(matches!(
            rt_contra.oracle.verdict,
            Verdict::Inconclusive { .. }
        ));
    }

    #[test]
    fn round1_r6_p1_1_latched_violation_cannot_return_pass_assessment() {
        let mut rt = SimRuntime::new(0x0611_0001, "r6_p1_1_latched");
        rt.oracle.verdict = Verdict::Violation {
            reasons: vec!["prior latched safety violation".to_owned()],
        };
        let mut trace = ucc_safety_contract::OracleTrace::default();
        trace.metadata.platform_supported = true;
        trace.metadata.clock_sync_verified = true;
        trace.metadata.positive_witnesses = 1;
        trace.samples.push(ucc_safety_contract::PlantSample {
            timestamp_ns: 1_000_000,
            cpu_temp_c: Some(45.0),
            gpu_temp_c: Some(40.0),
            fan_manual_mode: false,
            fan_duty_pct: Some(40),
            pump_voltage: None,
            thermal_safety_fallback_active: false,
        });
        let mut channels = std::collections::BTreeMap::new();
        channels.insert("plant_samples".to_owned(), "obs::adc".to_owned());
        let spec = ucc_safety_contract::RunCompletenessSpec {
            scope: ucc_safety_contract::VerdictScope::RunLevel,
            required_invariants: std::collections::BTreeSet::from([
                ucc_safety_contract::InvariantId::from(
                    ucc_safety_contract::INV_HW_CPU_TEMP_CEILING,
                ),
            ]),
            required_witnesses: std::collections::BTreeSet::from(["plant_samples".to_owned()]),
            require_positive_control: true,
            require_negative_control: true,
            negative_control_verified: true,
            origin_proof: ucc_safety_contract::bind_origin_proof(
                "oracle::rt",
                "sut::rt",
                &trace,
                channels,
            ),
        };
        let before_audits = rt.oracle.audits_performed;
        let assessment = rt.evaluate_run_verdict(&trace, &spec);
        assert_eq!(rt.oracle.audits_performed, before_audits + 1);
        assert_eq!(
            assessment.overall_verdict,
            ucc_safety_contract::Verdict::Violation
        );
        assert!(!assessment.run_level_pass_eligible);
        assert!(matches!(rt.oracle.verdict, Verdict::Violation { .. }));
    }

    #[test]
    fn round1_r6_p2_3_duplicate_resource_key_in_tx_rejected_cleanly() {
        let mut rt = SimRuntime::new(0x0623_0001, "r6_p2_3_dup_key");
        let rep = rt.execute_profile_tx(
            &[
                ProfileTxStep {
                    resource: ResourceKey::FanDuty(0),
                    target_value: ResourceValue::Int(40),
                },
                ProfileTxStep {
                    resource: ResourceKey::FanDuty(0),
                    target_value: ResourceValue::Int(60),
                },
            ],
            OpDeadline::Awake(AwakeInstant(1_000_000)),
        );
        assert_eq!(rep.outcome, crate::controller::TxOutcome::Rejected);
        assert!(rep.entries.is_empty());
        assert_eq!(
            rt.controller.state.last_tx_outcome,
            Some(crate::controller::TxOutcome::Rejected)
        );
        assert!(rt.controller.state.last_tx_entries.is_empty());
    }

    #[test]
    fn wave19_deadman_fencing_and_failsafe_fan_duty_enforced() {
        let mut rt = SimRuntime::new(0x1901_0001, "w19_deadman_fencing");
        rt.ports.hardware.deadman_tripped = true;
        assert_eq!(rt.ports.current_fan_duty_pct(), 100);

        let rep = rt.execute_profile_tx(
            &[ProfileTxStep {
                resource: ResourceKey::FanDuty(0),
                target_value: ResourceValue::Int(20),
            }],
            OpDeadline::Awake(AwakeInstant(1_000_000)),
        );
        assert_eq!(rep.outcome, crate::controller::TxOutcome::Rejected);

        let rep_mode = rt.execute_profile_tx(
            &[ProfileTxStep {
                resource: ResourceKey::FanMode,
                target_value: ResourceValue::Text("manual".to_owned()),
            }],
            OpDeadline::Awake(AwakeInstant(1_000_000)),
        );
        assert_eq!(rep_mode.outcome, crate::controller::TxOutcome::Rejected);

        let sleep = FanSafetyController::prepare_for_sleep(&mut rt.controller, &mut rt.ports);
        assert_eq!(sleep.lifecycle, crate::ports::LifecycleState::Suspended);
        assert_eq!(
            rt.controller.state.thermal_state,
            crate::controller::ThermalSafetyState::FailsafeVerified
        );

        let _ = rt
            .controller
            .exit_degraded_abort_safe_auto(&mut rt.ports, false);
        assert_eq!(
            rt.controller.state.thermal_state,
            crate::controller::ThermalSafetyState::FailsafeVerified
        );
    }

    #[test]
    fn wave19_fan_mode_commit_updates_thermal_state_and_lifecycle_guards() {
        let mut rt = SimRuntime::new(0x1902_0002, "w19_fanmode_lifecycle");
        let rep = rt.execute_profile_tx(
            &[ProfileTxStep {
                resource: ResourceKey::FanMode,
                target_value: ResourceValue::Text("manual".to_owned()),
            }],
            OpDeadline::Awake(AwakeInstant(1_000_000)),
        );
        assert_eq!(rep.outcome, crate::controller::TxOutcome::Committed);
        assert_eq!(
            rt.controller.state.thermal_state,
            crate::controller::ThermalSafetyState::ManualArmed
        );

        // resume_reconciliation while Running must not transition or increment resume_count.
        let before_resumes = rt.controller.state.resume_count;
        let bad_resume = FanSafetyController::resume_reconciliation(
            &mut rt.controller,
            &mut rt.ports,
            &rt.clock,
        );
        assert_eq!(bad_resume.lifecycle, crate::ports::LifecycleState::Running);
        assert_eq!(rt.controller.state.resume_count, before_resumes);

        // prepare_for_sleep while Stopped must not transition to Suspended.
        rt.ports.execution.lifecycle = crate::ports::LifecycleState::Stopped;
        let before_sleeps = rt.controller.state.sleep_count;
        let bad_sleep = FanSafetyController::prepare_for_sleep(&mut rt.controller, &mut rt.ports);
        assert_eq!(bad_sleep.lifecycle, crate::ports::LifecycleState::Stopped);
        assert_eq!(rt.controller.state.sleep_count, before_sleeps);
    }

    #[test]
    fn wave19_absent_resource_rollback_and_prng_rollback_on_solver_error() {
        let mut rt = SimRuntime::new(0x1903_0003, "w19_absent_and_prng");
        let absent_key = ResourceKey::Custom("temp_ephemeral".to_owned());
        assert!(rt.ports.read_resource(&absent_key).is_none());

        // Step 0 creates absent_key; Step 1 fails due to BeforeStart fault -> rollback removes absent_key.
        rt.faults.add_rule(
            Some(
                ResourceKey::Custom("fail_target".to_owned())
                    .canonical_label()
                    .into_owned(),
            ),
            crate::fault::FaultPoint::BeforeStart,
            crate::fault::FaultKind::Timeout,
            Some(1),
        );
        let rep = rt.execute_profile_tx(
            &[
                ProfileTxStep {
                    resource: absent_key.clone(),
                    target_value: ResourceValue::Int(42),
                },
                ProfileTxStep {
                    resource: ResourceKey::Custom("fail_target".to_owned()),
                    target_value: ResourceValue::Int(1),
                },
            ],
            OpDeadline::Awake(AwakeInstant(1_000_000)),
        );
        assert_eq!(rep.outcome, crate::controller::TxOutcome::RolledBack);
        assert!(rt.ports.read_resource(&absent_key).is_none());

        // PRNG state must not advance if step_dt fails.
        let rng_before = rt.session.rng_streams.get("plant").cloned();
        rt.plant.gpu_temp_c = f64::NAN; // triggers step_dt solver validation error after PRNG stage
        rt.schedule(
            10_000_000,
            crate::scheduler::SimPhase::PlantStep,
            0,
            1,
            SimEventPayload::ThermalPlantStep {
                dt_ns: 10_000_000,
                power_w: 35.0,
            },
        )
        .expect("schedule");
        assert!(rt.step_next().is_err());
        assert_eq!(rt.session.rng_streams.get("plant"), rng_before.as_ref());
    }
}
