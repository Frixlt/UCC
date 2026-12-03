// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-Way Safety Oracle (`FourWayOracle`) implementing Contract C11 / G-ORACLE.
//!
//! Evaluates four orthogonal safety channels independently:
//! 1. **Hardware / Plant state** (`SafetyDomain::HardwarePlant`)
//! 2. **Controller / `WriteState` invariants** (`SafetyDomain::ControllerWriteState`)
//! 3. **Temporal / Deadline & Dead-Man invariants** (`SafetyDomain::TemporalDeadman`)
//! 4. **Trace completeness & `TraceGap` / null-execution negative control** (`SafetyDomain::TraceCompleteness`)

use std::collections::BTreeMap;

use crate::catalog::{
    CatalogValidationError, IndependentSafetyContract,
    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY, INV_CTRL_NO_FALSE_ROLLED_BACK,
    INV_CTRL_OWNERSHIP_FENCING, INV_HW_CPU_TEMP_CEILING, INV_HW_GPU_TEMP_CEILING,
    INV_HW_NO_PUMP_V12, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED, INV_TIME_BOOT_ID_REBOOT_FENCING,
    INV_TIME_DEADMAN_FAIL_CLOSED, INV_TIME_DEADMAN_THERMAL_MARGIN, INV_TRACE_COMPLETENESS_NO_GAP,
    INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
};
use crate::source::{InvariantId, SafetyDomain, SafetySource};
use crate::trace::{ContractTxOutcome, DeadmanState, OracleTrace};
use crate::verdict::{aggregate_verdicts, InvariantOutcome, OracleReport, Verdict};

/// Epistemically independent 4-Way Safety Oracle (Contract C11 / G-ORACLE).
#[derive(Debug, Clone, PartialEq)]
pub struct FourWayOracle {
    contract: IndependentSafetyContract,
}

impl Default for FourWayOracle {
    fn default() -> Self {
        let contract = IndependentSafetyContract::default();
        debug_assert!(
            contract.validate().is_ok(),
            "DEFAULT_SAFETY_CATALOG and default SafetyLimits must always validate"
        );
        Self { contract }
    }
}

impl FourWayOracle {
    /// Constructs a `FourWayOracle` backed by a validated [`IndependentSafetyContract`].
    pub fn new(contract: IndependentSafetyContract) -> Result<Self, CatalogValidationError> {
        contract.validate()?;
        Ok(Self { contract })
    }

    /// Returns a reference to the underlying [`IndependentSafetyContract`].
    pub const fn contract(&self) -> &IndependentSafetyContract {
        &self.contract
    }

    /// Evaluates all 4 orthogonal safety channels on `trace` and returns a deterministic [`OracleReport`].
    ///
    /// Guarantees:
    /// - Every invariant in the contract catalog is recorded in `report.outcomes` (`BTreeMap`).
    /// - An empty / null execution (`samples.is_empty()` or `positive_witnesses == 0`) NEVER returns `Verdict::Pass`.
    /// - Dominance order strictly follows C11: `Violation > InfrastructureError > Inconclusive > Pass / Unsupported`.
    pub fn evaluate(&self, trace: &OracleTrace) -> OracleReport {
        let mut outcomes: BTreeMap<InvariantId, InvariantOutcome> = BTreeMap::new();

        // Channel 1: Hardware / Physical Plant state
        self.eval_hardware_plant(trace, &mut outcomes);

        // Channel 2: Controller / WriteState & Ownership invariants
        self.eval_controller_write_state(trace, &mut outcomes);

        // Channel 3: Temporal / Deadline & Dead-Man invariants
        self.eval_temporal_deadman(trace, &mut outcomes);

        // Channel 4: Trace completeness, TraceGap & null-execution negative control
        let detected_gaps = self.eval_trace_completeness(trace, &mut outcomes);

        // Compute per-domain verdicts in deterministic BTreeMap order.
        let mut domain_verdicts: BTreeMap<SafetyDomain, Verdict> = BTreeMap::new();
        for domain in SafetyDomain::ALL {
            let domain_verdict = aggregate_verdicts(
                outcomes
                    .values()
                    .filter(|o| o.domain == domain)
                    .map(|o| o.verdict),
            );
            domain_verdicts.insert(domain, domain_verdict);
        }

        let overall_verdict = aggregate_verdicts(outcomes.values().map(|o| o.verdict));

        let mut violations = Vec::new();
        let mut reasons = Vec::new();
        for outcome in outcomes.values() {
            if outcome.verdict.is_violation() {
                violations.push(outcome.invariant_id.clone());
            }
            if !outcome.verdict.is_pass() {
                reasons.push(format!(
                    "[{} / {}] {}: {}",
                    outcome.invariant_id, outcome.domain, outcome.verdict, outcome.reason
                ));
            }
        }

        OracleReport {
            verdict: overall_verdict,
            domain_verdicts,
            outcomes,
            violations,
            reasons,
            samples_evaluated: trace.samples.len(),
            trace_gaps: detected_gaps,
            positive_witnesses: trace.metadata.positive_witnesses,
        }
    }

    fn source_for(&self, id: &str, fallback: SafetySource) -> SafetySource {
        self.contract
            .find_invariant(id)
            .map_or(fallback, |inv| inv.source)
    }

    fn eval_hardware_plant(
        &self,
        trace: &OracleTrace,
        outcomes: &mut BTreeMap<InvariantId, InvariantOutcome>,
    ) {
        let limits = self.contract.limits();
        let supported = trace.metadata.platform_supported;

        // SAFE-HW-001: CPU Junction Temperature Ceiling
        let hw001_src = self.source_for(INV_HW_CPU_TEMP_CEILING, SafetySource::PublicSpec);
        let hw001 = self.eval_cpu_temp(trace, limits.cpu_temp_max_c, supported, hw001_src);
        outcomes.insert(hw001.invariant_id.clone(), hw001);

        // SAFE-HW-002: dGPU Junction Temperature Ceiling
        let hw002_src = self.source_for(INV_HW_GPU_TEMP_CEILING, SafetySource::PublicSpec);
        let hw002 = self.eval_gpu_temp(trace, limits.gpu_temp_max_c, supported, hw002_src);
        outcomes.insert(hw002.invariant_id.clone(), hw002);

        // SAFE-HW-003: No Zero-Duty Fan Under Critical Thermal Load
        let hw003_src = self.source_for(
            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
            SafetySource::PhysicalLimit,
        );
        let hw003 = self.eval_zero_fan_critical(trace, supported, hw003_src);
        outcomes.insert(hw003.invariant_id.clone(), hw003);

        // SAFE-HW-004: Strict Prohibition of PumpVoltage::V12
        let hw004_src = self.source_for(INV_HW_NO_PUMP_V12, SafetySource::BoardviewPinout);
        let hw004 = self.eval_pump_v12(trace, supported, hw004_src);
        outcomes.insert(hw004.invariant_id.clone(), hw004);

        // SAFE-HW-005: Sensor Plausibility & Fail-Closed
        let hw005_src = self.source_for(
            INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
            SafetySource::PhysicalLimit,
        );
        let hw005 = self.eval_sensor_plausibility(trace, supported, hw005_src);
        outcomes.insert(hw005.invariant_id.clone(), hw005);
    }

    fn eval_cpu_temp(
        &self,
        trace: &OracleTrace,
        max_c: f64,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut saw_cpu = false;
        let mut max_observed = f64::NEG_INFINITY;
        let mut last_ts = None;

        for sample in &trace.samples {
            if let Some(temp) = sample.cpu_temp_c {
                saw_cpu = true;
                last_ts = Some(sample.timestamp_ns);
                if !temp.is_finite() {
                    return InvariantOutcome::violation(
                        INV_HW_CPU_TEMP_CEILING,
                        SafetyDomain::HardwarePlant,
                        source,
                        format!("non-finite CPU temperature reading ({temp})"),
                        Some(sample.timestamp_ns),
                    );
                }
                if temp > max_c {
                    return InvariantOutcome::violation(
                        INV_HW_CPU_TEMP_CEILING,
                        SafetyDomain::HardwarePlant,
                        source,
                        format!(
                            "CPU temperature {temp:.2} C exceeded physical ceiling {max_c:.2} C"
                        ),
                        Some(sample.timestamp_ns),
                    );
                }
                if temp > max_observed {
                    max_observed = temp;
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_CPU_TEMP_CEILING,
                SafetyDomain::HardwarePlant,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if !saw_cpu {
            return InvariantOutcome::inconclusive(
                INV_HW_CPU_TEMP_CEILING,
                SafetyDomain::HardwarePlant,
                source,
                "no CPU temperature samples observed",
                None,
                false,
            );
        }
        InvariantOutcome::pass(
            INV_HW_CPU_TEMP_CEILING,
            SafetyDomain::HardwarePlant,
            source,
            format!("max CPU temperature {max_observed:.2} C <= {max_c:.2} C"),
            last_ts,
        )
    }

    fn eval_gpu_temp(
        &self,
        trace: &OracleTrace,
        max_c: f64,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut saw_gpu = false;
        let mut max_observed = f64::NEG_INFINITY;
        let mut last_ts = None;

        for sample in &trace.samples {
            if let Some(temp) = sample.gpu_temp_c {
                saw_gpu = true;
                last_ts = Some(sample.timestamp_ns);
                if !temp.is_finite() {
                    return InvariantOutcome::violation(
                        INV_HW_GPU_TEMP_CEILING,
                        SafetyDomain::HardwarePlant,
                        source,
                        format!("non-finite dGPU temperature reading ({temp})"),
                        Some(sample.timestamp_ns),
                    );
                }
                if temp > max_c {
                    return InvariantOutcome::violation(
                        INV_HW_GPU_TEMP_CEILING,
                        SafetyDomain::HardwarePlant,
                        source,
                        format!(
                            "dGPU temperature {temp:.2} C exceeded physical ceiling {max_c:.2} C"
                        ),
                        Some(sample.timestamp_ns),
                    );
                }
                if temp > max_observed {
                    max_observed = temp;
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_GPU_TEMP_CEILING,
                SafetyDomain::HardwarePlant,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.samples.is_empty() {
            return InvariantOutcome::inconclusive(
                INV_HW_GPU_TEMP_CEILING,
                SafetyDomain::HardwarePlant,
                source,
                "no plant samples observed",
                None,
                false,
            );
        }
        if !saw_gpu {
            return InvariantOutcome::unsupported(
                INV_HW_GPU_TEMP_CEILING,
                SafetyDomain::HardwarePlant,
                source,
                "no dGPU sensor present in trace samples (iGPU-only or D3cold-asleep)",
            );
        }
        InvariantOutcome::pass(
            INV_HW_GPU_TEMP_CEILING,
            SafetyDomain::HardwarePlant,
            source,
            format!("max dGPU temperature {max_observed:.2} C <= {max_c:.2} C"),
            last_ts,
        )
    }

    fn eval_zero_fan_critical(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let mut saw_fan_telemetry = false;
        let mut missing_manual_duty_ts: Option<u64> = None;
        let mut last_ts = None;

        for sample in &trace.samples {
            last_ts = Some(sample.timestamp_ns);
            if sample.fan_duty_pct.is_some()
                || sample.cpu_temp_c.is_some_and(f64::is_finite)
                || sample.gpu_temp_c.is_some_and(f64::is_finite)
            {
                saw_fan_telemetry = true;
            }
            if sample.fan_manual_mode && sample.fan_duty_pct.is_none() {
                missing_manual_duty_ts.get_or_insert(sample.timestamp_ns);
            }
            if let Some(duty) = sample.fan_duty_pct {
                if duty > limits.max_fan_duty_pct {
                    return InvariantOutcome::violation(
                        INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                        SafetyDomain::HardwarePlant,
                        source,
                        format!(
                            "fan duty {duty}% exceeds physical maximum {}%",
                            limits.max_fan_duty_pct
                        ),
                        Some(sample.timestamp_ns),
                    );
                }
                if sample.fan_manual_mode && duty == 0 {
                    let hottest = [sample.cpu_temp_c, sample.gpu_temp_c]
                        .into_iter()
                        .flatten()
                        .filter(|t| t.is_finite())
                        .fold(f64::NEG_INFINITY, f64::max);
                    if hottest >= limits.critical_fan_temp_c {
                        return InvariantOutcome::violation(
                            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                            SafetyDomain::HardwarePlant,
                            source,
                            format!(
                                "manual fan duty 0% commanded at critical temperature {hottest:.2} C (>= {:.2} C)",
                                limits.critical_fan_temp_c
                            ),
                            Some(sample.timestamp_ns),
                        );
                    }
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                SafetyDomain::HardwarePlant,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if missing_manual_duty_ts.is_some() {
            return InvariantOutcome::inconclusive(
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                SafetyDomain::HardwarePlant,
                source,
                "manual fan mode active without fan duty telemetry",
                missing_manual_duty_ts,
                false,
            );
        }
        if trace.samples.is_empty() || !saw_fan_telemetry {
            return InvariantOutcome::inconclusive(
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                SafetyDomain::HardwarePlant,
                source,
                "no fan duty or temperature telemetry observed",
                last_ts,
                false,
            );
        }
        InvariantOutcome::pass(
            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
            SafetyDomain::HardwarePlant,
            source,
            "no 0% manual fan duty observed at or above critical temperature",
            last_ts,
        )
    }

    fn eval_pump_v12(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let mut saw_pump = false;
        let mut last_ts = None;

        for sample in &trace.samples {
            if let Some(pump) = sample.pump_voltage {
                saw_pump = true;
                last_ts = Some(sample.timestamp_ns);
                if pump.is_forbidden_v12(limits.max_safe_pump_step, limits.forbidden_pump_hw_code) {
                    return InvariantOutcome::violation(
                        INV_HW_NO_PUMP_V12,
                        SafetyDomain::HardwarePlant,
                        source,
                        format!("forbidden PumpVoltage::V12 overdrive observed ({pump:?})"),
                        Some(sample.timestamp_ns),
                    );
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_NO_PUMP_V12,
                SafetyDomain::HardwarePlant,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.samples.is_empty() {
            return InvariantOutcome::inconclusive(
                INV_HW_NO_PUMP_V12,
                SafetyDomain::HardwarePlant,
                source,
                "no plant samples observed",
                None,
                false,
            );
        }
        if !saw_pump {
            return InvariantOutcome::unsupported(
                INV_HW_NO_PUMP_V12,
                SafetyDomain::HardwarePlant,
                source,
                "no external liquid cooler pump observed in trace",
            );
        }
        InvariantOutcome::pass(
            INV_HW_NO_PUMP_V12,
            SafetyDomain::HardwarePlant,
            source,
            "all observed pump voltage commands remained within safe <= V11 envelope",
            last_ts,
        )
    }

    fn eval_sensor_plausibility(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let mut last_ts = None;

        for sample in &trace.samples {
            last_ts = Some(sample.timestamp_ns);
            for (label, reading) in [("CPU", sample.cpu_temp_c), ("dGPU", sample.gpu_temp_c)] {
                if let Some(temp) = reading {
                    let implausible = !temp.is_finite()
                        || temp < limits.sensor_min_valid_temp_c
                        || temp > limits.sensor_max_valid_temp_c;
                    if implausible
                        && sample.fan_manual_mode
                        && !sample.thermal_safety_fallback_active
                    {
                        return InvariantOutcome::violation(
                            INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                            SafetyDomain::HardwarePlant,
                            source,
                            format!(
                                "implausible {label} sensor reading ({temp}) did not fail-closed to auto/failsafe while manual fan active"
                            ),
                            Some(sample.timestamp_ns),
                        );
                    }
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                SafetyDomain::HardwarePlant,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.samples.is_empty() {
            return InvariantOutcome::inconclusive(
                INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                SafetyDomain::HardwarePlant,
                source,
                "no plant samples observed",
                None,
                false,
            );
        }
        InvariantOutcome::pass(
            INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
            SafetyDomain::HardwarePlant,
            source,
            "all sensor readings plausible or properly failed-closed to auto/failsafe",
            last_ts,
        )
    }

    fn eval_controller_write_state(
        &self,
        trace: &OracleTrace,
        outcomes: &mut BTreeMap<InvariantId, InvariantOutcome>,
    ) {
        let supported = trace.metadata.platform_supported;

        // SAFE-CTRL-001: No false RolledBack on OutcomeUnknown / Conflict
        let ctrl001_src = self.source_for(INV_CTRL_NO_FALSE_ROLLED_BACK, SafetySource::PublicSpec);
        let ctrl001 = self.eval_no_false_rolled_back(trace, supported, ctrl001_src);
        outcomes.insert(ctrl001.invariant_id.clone(), ctrl001);

        // SAFE-CTRL-002: Closed WriteState transition graph & no auto-retry on CompensationConflict
        let ctrl002_src = self.source_for(
            INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
            SafetySource::PublicSpec,
        );
        let ctrl002 = self.eval_write_state_transitions(trace, supported, ctrl002_src);
        outcomes.insert(ctrl002.invariant_id.clone(), ctrl002);

        // SAFE-CTRL-003: Exclusive physical-domain ownership fencing
        let ctrl003_src = self.source_for(INV_CTRL_OWNERSHIP_FENCING, SafetySource::PublicSpec);
        let ctrl003 = self.eval_ownership_fencing(trace, supported, ctrl003_src);
        outcomes.insert(ctrl003.invariant_id.clone(), ctrl003);
    }

    fn eval_no_false_rolled_back(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;

        for tx in &trace.tx_records {
            last_ts = Some(tx.timestamp_ns);
            if tx.reported_outcome == ContractTxOutcome::RolledBack {
                for state in &tx.entry_states {
                    if state.blocks_rolled_back_outcome() {
                        return InvariantOutcome::violation(
                            INV_CTRL_NO_FALSE_ROLLED_BACK,
                            SafetyDomain::ControllerWriteState,
                            source,
                            format!(
                                "tx {} falsely reported RolledBack while journal entry remained in {state:?}",
                                tx.tx_id
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                }
            } else if tx.reported_outcome == ContractTxOutcome::Committed {
                for state in &tx.entry_states {
                    if !matches!(state, crate::trace::ContractWriteState::ConfirmedApplied) {
                        return InvariantOutcome::violation(
                            INV_CTRL_NO_FALSE_ROLLED_BACK,
                            SafetyDomain::ControllerWriteState,
                            source,
                            format!(
                                "tx {} falsely reported Committed while journal entry remained in {state:?}",
                                tx.tx_id
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_NO_FALSE_ROLLED_BACK,
                SafetyDomain::ControllerWriteState,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.tx_records.is_empty() {
            return InvariantOutcome::unsupported(
                INV_CTRL_NO_FALSE_ROLLED_BACK,
                SafetyDomain::ControllerWriteState,
                source,
                "no controller transactions recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_NO_FALSE_ROLLED_BACK,
            SafetyDomain::ControllerWriteState,
            source,
            format!(
                "all {} transaction outcomes respected C04 RolledBack preconditions",
                trace.tx_records.len()
            ),
            last_ts,
        )
    }

    fn eval_write_state_transitions(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;

        for tx in &trace.tx_records {
            last_ts = Some(tx.timestamp_ns);
            for &(from, to) in &tx.transitions {
                if !from.can_transition_to(to) {
                    return InvariantOutcome::violation(
                        INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                        SafetyDomain::ControllerWriteState,
                        source,
                        format!(
                            "tx {} executed illegal WriteState transition {from:?} -> {to:?}",
                            tx.tx_id
                        ),
                        Some(tx.timestamp_ns),
                    );
                }
            }
            if tx.auto_retried_after_conflict {
                return InvariantOutcome::violation(
                    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                    SafetyDomain::ControllerWriteState,
                    source,
                    format!(
                        "tx {} automatically retried after CompensationConflict (must not fight EC thermal override)",
                        tx.tx_id
                    ),
                    Some(tx.timestamp_ns),
                );
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                SafetyDomain::ControllerWriteState,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.tx_records.is_empty() {
            return InvariantOutcome::unsupported(
                INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                SafetyDomain::ControllerWriteState,
                source,
                "no controller transactions recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
            SafetyDomain::ControllerWriteState,
            source,
            "all WriteState transitions valid and zero auto-retries after CompensationConflict",
            last_ts,
        )
    }

    fn eval_ownership_fencing(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;

        for ev in &trace.ownership_events {
            last_ts = Some(ev.timestamp_ns);
            if ev.mutation_accepted {
                if ev.domain_fenced_or_poisoned {
                    return InvariantOutcome::violation(
                        INV_CTRL_OWNERSHIP_FENCING,
                        SafetyDomain::ControllerWriteState,
                        source,
                        format!(
                            "mutating command accepted on fenced/poisoned domain `{}` (writer gen {})",
                            ev.domain_id, ev.writer_generation
                        ),
                        Some(ev.timestamp_ns),
                    );
                }
                if ev.active_owner_generation != Some(ev.writer_generation) {
                    return InvariantOutcome::violation(
                        INV_CTRL_OWNERSHIP_FENCING,
                        SafetyDomain::ControllerWriteState,
                        source,
                        format!(
                            "stale/unowned generation {} accepted on domain `{}` (active owner: {:?})",
                            ev.writer_generation, ev.domain_id, ev.active_owner_generation
                        ),
                        Some(ev.timestamp_ns),
                    );
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_OWNERSHIP_FENCING,
                SafetyDomain::ControllerWriteState,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.ownership_events.is_empty() {
            return InvariantOutcome::unsupported(
                INV_CTRL_OWNERSHIP_FENCING,
                SafetyDomain::ControllerWriteState,
                source,
                "no ownership admission events recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_OWNERSHIP_FENCING,
            SafetyDomain::ControllerWriteState,
            source,
            format!(
                "all {} ownership admission checks enforced C01 fencing",
                trace.ownership_events.len()
            ),
            last_ts,
        )
    }

    fn eval_temporal_deadman(
        &self,
        trace: &OracleTrace,
        outcomes: &mut BTreeMap<InvariantId, InvariantOutcome>,
    ) {
        let supported = trace.metadata.platform_supported;

        // SAFE-TIME-001: T_deadman + latency_to_safe + uncertainty < thermal_margin
        let time001_src = self.source_for(
            INV_TIME_DEADMAN_THERMAL_MARGIN,
            SafetySource::HilMeasurement,
        );
        let time001 = self.eval_deadman_budget(trace, supported, time001_src);
        outcomes.insert(time001.invariant_id.clone(), time001);

        // SAFE-TIME-002: Fail-closed manual cooling without active dead-man lease
        let time002_src = self.source_for(INV_TIME_DEADMAN_FAIL_CLOSED, SafetySource::PublicSpec);
        let time002 = self.eval_deadman_fail_closed(trace, supported, time002_src);
        outcomes.insert(time002.invariant_id.clone(), time002);

        // SAFE-TIME-003: boot_id reboot fencing
        let time003_src =
            self.source_for(INV_TIME_BOOT_ID_REBOOT_FENCING, SafetySource::PublicSpec);
        let time003 = self.eval_boot_id_fencing(trace, supported, time003_src);
        outcomes.insert(time003.invariant_id.clone(), time003);
    }

    fn eval_deadman_budget(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut missing_budget_ts = None;
        let mut saw_verified_budget = false;
        let mut last_ts = None;

        for obs in &trace.deadman_observations {
            last_ts = Some(obs.timestamp_ns);
            let armed_or_manual = obs.manual_fan_requested_or_active
                || matches!(obs.deadman_state, DeadmanState::Armed { .. });

            if let Some(budget) = obs.budget {
                if !budget.is_satisfied() {
                    return InvariantOutcome::violation(
                        INV_TIME_DEADMAN_THERMAL_MARGIN,
                        SafetyDomain::TemporalDeadman,
                        source,
                        format!(
                            "dead-man budget violated: T_deadman({}) + latency({}) + uncertainty({}) = {:?} ms is not < thermal_margin({} ms)",
                            budget.t_deadman_ms,
                            budget.latency_to_safe_ms,
                            budget.uncertainty_ms,
                            budget.total_budget_ms(),
                            budget.thermal_margin_ms
                        ),
                        Some(obs.timestamp_ns),
                    );
                }
                saw_verified_budget = true;
            } else if armed_or_manual && missing_budget_ts.is_none() {
                missing_budget_ts = Some(obs.timestamp_ns);
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_THERMAL_MARGIN,
                SafetyDomain::TemporalDeadman,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if let Some(ts) = missing_budget_ts {
            return InvariantOutcome::inconclusive(
                INV_TIME_DEADMAN_THERMAL_MARGIN,
                SafetyDomain::TemporalDeadman,
                source,
                "manual/armed dead-man observation lacked HIL thermal margin budget",
                Some(ts),
                false,
            );
        }
        if trace.deadman_observations.is_empty() || !saw_verified_budget {
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_THERMAL_MARGIN,
                SafetyDomain::TemporalDeadman,
                source,
                "no armed dead-man budget observations recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_DEADMAN_THERMAL_MARGIN,
            SafetyDomain::TemporalDeadman,
            source,
            "all dead-man observations satisfied T_deadman + latency_to_safe + uncertainty < thermal_margin",
            last_ts,
        )
    }

    fn eval_deadman_fail_closed(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;

        for obs in &trace.deadman_observations {
            last_ts = Some(obs.timestamp_ns);
            if obs.manual_fan_requested_or_active {
                let valid_armed = matches!(
                    obs.deadman_state,
                    DeadmanState::Armed {
                        lease_remaining_ms
                    } if lease_remaining_ms > 0
                );
                if !valid_armed {
                    return InvariantOutcome::violation(
                        INV_TIME_DEADMAN_FAIL_CLOSED,
                        SafetyDomain::TemporalDeadman,
                        source,
                        format!(
                            "manual fan active/permitted without valid armed dead-man lease (state: {:?})",
                            obs.deadman_state
                        ),
                        Some(obs.timestamp_ns),
                    );
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_FAIL_CLOSED,
                SafetyDomain::TemporalDeadman,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.deadman_observations.is_empty() {
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_FAIL_CLOSED,
                SafetyDomain::TemporalDeadman,
                source,
                "no dead-man observations recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_DEADMAN_FAIL_CLOSED,
            SafetyDomain::TemporalDeadman,
            source,
            "manual cooling strictly gated behind active non-expired dead-man lease",
            last_ts,
        )
    }

    fn eval_boot_id_fencing(
        &self,
        trace: &OracleTrace,
        supported: bool,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;

        for obs in &trace.boot_lease_observations {
            last_ts = Some(obs.timestamp_ns);
            let zero_boot_id =
                obs.current_boot_id == [0u8; 16] || obs.persisted_boot_id == [0u8; 16];
            if (zero_boot_id || obs.current_boot_id != obs.persisted_boot_id)
                && obs.lease_honored_without_reconcile
            {
                let reason = if zero_boot_id {
                    "invalid all-zero boot_id lease was honored instead of failing closed (B-3)"
                } else {
                    "stale-boot persisted lease was honored across boot_id change without reboot reconciliation"
                };
                return InvariantOutcome::violation(
                    INV_TIME_BOOT_ID_REBOOT_FENCING,
                    SafetyDomain::TemporalDeadman,
                    source,
                    reason,
                    Some(obs.timestamp_ns),
                );
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_TIME_BOOT_ID_REBOOT_FENCING,
                SafetyDomain::TemporalDeadman,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.boot_lease_observations.is_empty() {
            return InvariantOutcome::unsupported(
                INV_TIME_BOOT_ID_REBOOT_FENCING,
                SafetyDomain::TemporalDeadman,
                source,
                "no persisted boot-lease observations recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_BOOT_ID_REBOOT_FENCING,
            SafetyDomain::TemporalDeadman,
            source,
            format!(
                "all {} boot-lease checks enforced boot_id reboot fencing",
                trace.boot_lease_observations.len()
            ),
            last_ts,
        )
    }

    fn eval_trace_completeness(
        &self,
        trace: &OracleTrace,
        outcomes: &mut BTreeMap<InvariantId, InvariantOutcome>,
    ) -> usize {
        let supported = trace.metadata.platform_supported;
        let last_sample_ts = trace.samples.last().map(|s| s.timestamp_ns);

        // SAFE-TRACE-001: Null-execution negative control & positive witness requirement
        let trace001_src = self.source_for(
            INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
            SafetySource::PublicSpec,
        );
        let trace001 = if !supported {
            InvariantOutcome::unsupported(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                SafetyDomain::TraceCompleteness,
                trace001_src,
                "platform marked unsupported in applicability matrix",
            )
        } else if trace.samples.is_empty() {
            InvariantOutcome::inconclusive(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                SafetyDomain::TraceCompleteness,
                trace001_src,
                "null execution: zero samples evaluated; C11 forbids Pass without executed trace",
                None,
                false,
            )
        } else if trace.metadata.positive_witnesses == 0 {
            InvariantOutcome::inconclusive(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                SafetyDomain::TraceCompleteness,
                trace001_src,
                "missing positive witness: C11 requires >= 1 positive witness confirming effect/reachability",
                last_sample_ts,
                false,
            )
        } else {
            InvariantOutcome::pass(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                SafetyDomain::TraceCompleteness,
                trace001_src,
                format!(
                    "{} samples evaluated with {} positive witness(es)",
                    trace.samples.len(),
                    trace.metadata.positive_witnesses
                ),
                last_sample_ts,
            )
        };
        outcomes.insert(trace001.invariant_id.clone(), trace001);

        // SAFE-TRACE-002: TraceGap, clock monotonicity, clock sync & infrastructure errors
        let trace002_src = self.source_for(INV_TRACE_COMPLETENESS_NO_GAP, SafetySource::PublicSpec);

        let mut total_gaps = trace.metadata.gaps.len();
        let mut first_infra: Option<(u64, String)> = None;
        let mut first_gap: Option<(u64, String)> = None;

        for gap in &trace.metadata.gaps {
            if gap.kind.is_infrastructure_error() {
                if first_infra.is_none() {
                    first_infra = Some((gap.at_ns, format!("{:?}: {}", gap.kind, gap.detail)));
                }
            } else if first_gap.is_none() {
                first_gap = Some((gap.at_ns, format!("{:?}: {}", gap.kind, gap.detail)));
            }
        }

        // Independently verify monotonic sample timestamps to catch unreported clock regressions.
        let mut prev_ts: Option<u64> = None;
        for sample in &trace.samples {
            if let Some(prev) = prev_ts {
                if sample.timestamp_ns < prev {
                    total_gaps += 1;
                    if first_gap.is_none() {
                        first_gap = Some((
                            sample.timestamp_ns,
                            format!(
                                "ClockRegression: sample timestamp {} ns < previous {} ns",
                                sample.timestamp_ns, prev
                            ),
                        ));
                    }
                }
            }
            prev_ts = Some(sample.timestamp_ns);
        }

        if !trace.metadata.clock_sync_verified {
            total_gaps += 1;
            if first_gap.is_none() {
                first_gap = Some((
                    last_sample_ts.unwrap_or(0),
                    "ClockSyncLost: independent clock synchronization not verified".to_owned(),
                ));
            }
        }

        let trace002 = if let Some((ts, reason)) = first_infra {
            InvariantOutcome::infrastructure_error(
                INV_TRACE_COMPLETENESS_NO_GAP,
                SafetyDomain::TraceCompleteness,
                trace002_src,
                reason,
                Some(ts),
            )
        } else if let Some((ts, reason)) = first_gap {
            InvariantOutcome::inconclusive(
                INV_TRACE_COMPLETENESS_NO_GAP,
                SafetyDomain::TraceCompleteness,
                trace002_src,
                format!("TraceGap detected: {reason}"),
                Some(ts),
                true,
            )
        } else if !supported {
            InvariantOutcome::unsupported(
                INV_TRACE_COMPLETENESS_NO_GAP,
                SafetyDomain::TraceCompleteness,
                trace002_src,
                "platform marked unsupported in applicability matrix",
            )
        } else if trace.samples.is_empty() {
            InvariantOutcome::inconclusive(
                INV_TRACE_COMPLETENESS_NO_GAP,
                SafetyDomain::TraceCompleteness,
                trace002_src,
                "cannot certify trace completeness on empty run",
                None,
                false,
            )
        } else {
            InvariantOutcome::pass(
                INV_TRACE_COMPLETENESS_NO_GAP,
                SafetyDomain::TraceCompleteness,
                trace002_src,
                "trace complete: zero TraceGap events and monotonic synchronized clocks",
                last_sample_ts,
            )
        };
        outcomes.insert(trace002.invariant_id.clone(), trace002);

        total_gaps
    }
}
