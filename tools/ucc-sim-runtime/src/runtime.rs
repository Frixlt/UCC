// SPDX-License-Identifier: GPL-3.0-or-later
//! `SimRuntime`: unified deterministic Mode A simulation runtime combining `SimClock`,
//! `DeterministicScheduler`, `BackwardEulerSolver`, `FaultEngine`, `SimExecutionPorts`,
//! `ProfileTxController`, `FanSafetyController`, and bit-exact `WorldSnapshot` checkpoint/restore.

use std::collections::BTreeMap;

use crate::clock::{OpDeadline, SimClock};
use crate::controller::{
    FanSafetyController, ProfileTxController, ProfileTxReport, ProfileTxStep,
};
use crate::fault::FaultEngine;
use crate::math::{canonicalize_f64, DetRng};
use crate::ports::{AuthToken, ResourceKey, ResourceValue, SimExecutionPorts};
use crate::scheduler::{
    DeterministicScheduler, EventKey, RetroPolicy, SchedulerError, SimEvent, SimEventPayload,
    SimPhase,
};
use crate::snapshot::{OracleState, SessionState, WorldSnapshot, WORLD_SNAPSHOT_SCHEMA_VERSION};
use crate::solver::{BackwardEulerSolver, Verdict};

/// Default initial UTC calendar epoch (2026-01-01T00:00:00Z in nanoseconds).
pub const DEFAULT_INITIAL_CALENDAR_NS: i64 = 1_767_225_600_000_000_000;

/// Unified deterministic Mode A simulation runtime.
#[derive(Debug, Clone)]
pub struct SimRuntime {
    pub clock: SimClock,
    pub scheduler: DeterministicScheduler,
    pub solver: BackwardEulerSolver,
    pub faults: FaultEngine,
    pub ports: SimExecutionPorts,
    pub controller: ProfileTxController,
    pub session: SessionState,
    pub oracle: OracleState,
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

        Self {
            clock: SimClock::from_seed(seed, DEFAULT_INITIAL_CALENDAR_NS),
            scheduler: DeterministicScheduler::new(1024, RetroPolicy::Reject),
            solver: BackwardEulerSolver::default(),
            faults: FaultEngine::new(),
            ports: SimExecutionPorts::default(),
            controller: ProfileTxController::new(),
            session: SessionState {
                seed,
                scenario_id: scenario_id.into(),
                active_principals,
                rng_streams,
            },
            oracle: OracleState::default(),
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

    /// Pops and executes the next scheduled event in canonical order.
    pub fn step_next(&mut self) -> Result<Option<SimEvent>, Verdict> {
        let next = match self.scheduler.pop_next(&mut self.clock) {
            Ok(ev) => ev,
            Err(verdict) => {
                self.oracle.verdict = verdict.clone();
                return Err(verdict);
            }
        };
        let Some(event) = next else {
            return Ok(None);
        };

        match &event.payload {
            SimEventPayload::ThermalPlantStep { dt_ns, power_w } => {
                let dt_s = (*dt_ns as f64) * 1e-9;
                let t_next_s = (self.clock.awake_now().as_nanos() as f64) * 1e-9;
                let noise = self
                    .session
                    .rng_streams
                    .get_mut("plant")
                    .map(|r| (r.next_unit_f64() - 0.5) * 0.1)
                    .unwrap_or(0.0);
                let fan_duty = self.ports.current_fan_duty_pct();
                let next_temp = self
                    .solver
                    .step_thermal_plant(
                        t_next_s,
                        self.ports.hardware.cpu_temp_c,
                        self.ports.hardware.ambient_temp_c,
                        *power_w + noise,
                        self.ports.hardware.r_th_base,
                        self.ports.hardware.c_th,
                        fan_duty,
                        dt_s,
                    )
                    .map_err(|err| {
                        let v = Verdict::from(err);
                        self.oracle.verdict = v.clone();
                        v
                    })?;
                self.ports.set_cpu_temp(next_temp);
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
                if self.ports.hardware.cpu_temp_c >= *threshold_c {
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
            SimEventPayload::PrepareForSleep { .. } => {
                let _ = FanSafetyController::prepare_for_sleep(&mut self.controller, &mut self.ports);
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
                let prev_violated = self
                    .oracle
                    .invariant_outcomes
                    .get("thermal_ceiling_105c")
                    .map(|s| s == "violation")
                    .unwrap_or(false);
                if self.ports.hardware.cpu_temp_c >= 105.0 {
                    let msg = format!(
                        "thermal limit exceeded: {:.2} C",
                        self.ports.hardware.cpu_temp_c
                    );
                    match &mut self.oracle.verdict {
                        Verdict::Violation { reasons } => reasons.push(msg),
                        other => {
                            *other = Verdict::Violation { reasons: vec![msg] };
                        }
                    }
                    self.oracle
                        .invariant_outcomes
                        .insert("thermal_ceiling_105c".to_owned(), "violation".to_owned());
                } else if !prev_violated {
                    self.oracle
                        .invariant_outcomes
                        .insert("thermal_ceiling_105c".to_owned(), "pass".to_owned());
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

    /// Runs all scheduled events with `t_ns <= end_t_ns`.
    pub fn run_until(&mut self, end_t_ns: u64) -> Verdict {
        while let Some(next_t) = self.scheduler.peek_next_time() {
            if next_t > end_t_ns {
                break;
            }
            if let Err(verdict) = self.step_next() {
                self.oracle.verdict = verdict.clone();
                return verdict;
            }
        }
        self.oracle.verdict.clone()
    }

    /// Captures a canonical `WorldSnapshot` containing all 8 mandatory sections.
    pub fn snapshot(&self) -> WorldSnapshot {
        let mut oracle_state = self.oracle.clone();
        oracle_state.observed_max_temp_c = canonicalize_f64(oracle_state.observed_max_temp_c);
        WorldSnapshot {
            schema_version: WORLD_SNAPSHOT_SCHEMA_VERSION,
            hardware_state: self.ports.hardware.canonicalized(),
            controller_state: self.controller.state.clone(),
            scheduler_state: self
                .scheduler
                .snapshot_state_with_solver(&self.clock, self.solver.canonicalized()),
            execution_state: self.ports.execution.clone(),
            persistence_state: self.ports.persistence.clone(),
            fault_state: self.faults.snapshot_state(),
            session_state: self.session.clone(),
            oracle_state,
        }
    }

    /// Restores a fresh `SimRuntime` bit-for-bit from `snapshot`, including rolling
    /// `SimClock` back to the exact saved timestamp and restoring `BackwardEulerSolver`
    /// parameters from `scheduler_state` (P0-04 / C09).
    pub fn restore(snapshot: &WorldSnapshot) -> Self {
        let (scheduler, clock) = DeterministicScheduler::from_state(&snapshot.scheduler_state);
        let ports = SimExecutionPorts {
            hardware: snapshot.hardware_state.canonicalized(),
            execution: snapshot.execution_state.clone(),
            persistence: snapshot.persistence_state.clone(),
        };
        let mut oracle = snapshot.oracle_state.clone();
        oracle.observed_max_temp_c = canonicalize_f64(oracle.observed_max_temp_c);
        Self {
            clock,
            scheduler,
            solver: snapshot.scheduler_state.solver.canonicalized(),
            faults: FaultEngine::from_state(&snapshot.fault_state),
            ports,
            controller: ProfileTxController::from_state(snapshot.controller_state.clone()),
            session: snapshot.session_state.clone(),
            oracle,
        }
    }
}
