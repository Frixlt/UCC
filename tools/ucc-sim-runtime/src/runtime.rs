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
                reasons.extend(new_reasons.iter().cloned());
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
                    *current = incoming.clone();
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
        let next = match self.scheduler.pop_next(&mut self.clock) {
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
                let noise = self
                    .session
                    .rng_streams
                    .get_mut("plant")
                    .map(|r| (r.next_unit_f64() - 0.5) * 0.1)
                    .unwrap_or(0.0);
                // Stage updates on a clone so any solver failure leaves self.plant uncorrupted (R2-P1).
                let mut next_plant = self.plant.clone();
                next_plant.params.r_sink_to_amb_base_k_per_w =
                    canonicalize_f64(self.ports.hardware.r_th_base);
                next_plant.params.c_cpu_j_per_k = canonicalize_f64(self.ports.hardware.c_th);
                next_plant.fan_duty_pct = self.ports.current_fan_duty_pct();
                if !next_plant
                    .active_profiles
                    .contains_key("worst_case_ambient")
                {
                    next_plant.ambient_temp_c =
                        canonicalize_f64(self.ports.hardware.ambient_temp_c);
                }
                next_plant.cpu_temp_c = canonicalize_f64(self.ports.hardware.cpu_temp_c);
                next_plant.cpu_power_w = canonicalize_f64((*power_w + noise).max(0.0));
                let out = next_plant.step_dt(&self.solver, dt_s).map_err(|err| {
                    let v = Verdict::from(err);
                    self.record_non_pass_verdict(&v);
                    v
                })?;
                next_plant.last_boot_ns = self.clock.boot_now().boot_ns;
                self.plant = next_plant;
                self.ports.set_cpu_temp(out.cpu_temp_c);
                if self
                    .plant
                    .active_profiles
                    .contains_key("worst_case_ambient")
                {
                    self.ports.hardware.ambient_temp_c =
                        canonicalize_f64(self.plant.ambient_temp_c);
                }
            }
            SimEventPayload::SensorSample => {
                let t = canonicalize_f64(self.ports.hardware.cpu_temp_c);
                if t > self.oracle.observed_max_temp_c {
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
                        Verdict::Violation { reasons } => reasons.push(msg),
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
                    if matches!(
                        &self.oracle.verdict,
                        Verdict::Inconclusive { reason } if reason == "no oracle audits performed"
                    ) {
                        self.oracle.verdict = Verdict::Pass;
                    }
                    if prev_status != Some("violation") && prev_status != Some("pass") {
                        if let Some(slot) = self
                            .oracle
                            .invariant_outcomes
                            .get_mut("thermal_ceiling_105c")
                        {
                            slot.clear();
                            slot.push_str("pass");
                        } else {
                            self.oracle
                                .invariant_outcomes
                                .insert("thermal_ceiling_105c".to_owned(), "pass".to_owned());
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
    pub fn run_until(&mut self, end_t_ns: u64) -> Verdict {
        while self
            .scheduler
            .peek_next_time()
            .is_some_and(|next_t| next_t <= end_t_ns)
        {
            if let Err(verdict) = self.step_next() {
                self.record_non_pass_verdict(&verdict);
                return self.oracle.verdict.clone();
            }
        }
        self.oracle.verdict.clone()
    }

    /// Captures a canonical `WorldSnapshot` containing all 8 mandatory sections,
    /// including full serialized `AdversarialPlantEnvelope` state inside `hardware_state` (`C09`).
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
            .expect("validate_complete guarantees plant_state is Some")
            .canonicalized();
        let black_box = snapshot
            .replay_state
            .as_ref()
            .expect("validate_complete guarantees replay_state is Some")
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
    /// If the embedded plant payload is corrupted, fails closed by latching
    /// `Verdict::InfrastructureError` in `oracle.verdict` rather than silently succeeding.
    pub fn restore(snapshot: &WorldSnapshot) -> Self {
        match Self::try_restore(snapshot) {
            Ok(rt) => rt,
            Err(reason) => {
                let (scheduler, clock) =
                    DeterministicScheduler::from_state(&snapshot.scheduler_state);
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
            assert_eq!(verdict, Verdict::Pass);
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
}
