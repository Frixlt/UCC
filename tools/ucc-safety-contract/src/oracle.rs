// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-Way Safety Oracle (`FourWayOracle`) implementing Contract C11 / G-ORACLE.
//!
//! Evaluates four orthogonal safety channels independently:
//! 1. **Hardware / Plant state** (`SafetyDomain::HardwarePlant`)
//! 2. **Controller / `WriteState` invariants** (`SafetyDomain::ControllerWriteState`)
//! 3. **Temporal / Deadline & Dead-Man invariants** (`SafetyDomain::TemporalDeadman`)
//! 4. **Trace completeness & `TraceGap` / null-execution negative control** (`SafetyDomain::TraceCompleteness`)

use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::{
    CatalogValidationError, IndependentSafetyContract,
    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY, INV_CTRL_COMPENSATION_SAFE_ORDER,
    INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY, INV_CTRL_NO_FALSE_ROLLED_BACK,
    INV_CTRL_OWNERSHIP_FENCING, INV_DBUS_NO_AUTO_ACTIVATION, INV_DBUS_RELEASE_AFTER_TEARDOWN,
    INV_GPU_D3COLD_ACTIVE_ONLY, INV_GPU_D3COLD_DROP_SAFE, INV_GPU_D3COLD_EPOCH_FENCE,
    INV_HW_BATTERY_CHARGE_THRESHOLDS, INV_HW_CPU_TEMP_CEILING, INV_HW_EC_REGISTER_WRITE_SAFETY,
    INV_HW_GPU_TEMP_CEILING, INV_HW_NO_PUMP_V12, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_HW_POWER_LIMIT_ENVELOPE, INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
    INV_HW_THERMAL_PHYSICAL_CAUSALITY, INV_SLEEP_NONBLOCKING_HOOK, INV_SLEEP_NO_REQUIRED_BY,
    INV_SLEEP_ORDERED_TEARDOWN, INV_TIME_BOOT_ID_REBOOT_FENCING, INV_TIME_DEADMAN_FAIL_CLOSED,
    INV_TIME_DEADMAN_THERMAL_MARGIN, INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
    INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE, INV_TRACE_COMPLETENESS_NO_GAP,
    INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
};
use crate::source::{InvariantId, SafetyDomain, SafetySource};
use crate::trace::{
    BatteryThresholdObservation, ContractTxOutcome, ContractWriteState, DeadmanObservation,
    DeadmanState, EcWriteObservation, OracleTrace, PowerLimitObservation, TraceGapKind,
};
use crate::verdict::{
    aggregate_verdicts, InvariantOutcome, OracleOriginProof, OracleReport,
    PartialThermalTraceResult, RunCompletenessSpec, RunVerdictAssessment, Verdict, VerdictScope,
};

/// Epistemically independent 4-Way Safety Oracle (Contract C11 / G-ORACLE).
pub struct FourWayOracle {
    contract: IndependentSafetyContract,
    negative_control_ok: std::sync::OnceLock<bool>,
}

impl std::fmt::Debug for FourWayOracle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FourWayOracle")
            .field("contract", &self.contract)
            .finish()
    }
}

impl Clone for FourWayOracle {
    fn clone(&self) -> Self {
        let negative_control_ok = std::sync::OnceLock::new();
        if let Some(&cached) = self.negative_control_ok.get() {
            let _ = negative_control_ok.set(cached);
        }
        Self {
            contract: self.contract.clone(),
            negative_control_ok,
        }
    }
}

impl PartialEq for FourWayOracle {
    fn eq(&self, other: &Self) -> bool {
        self.contract == other.contract
    }
}

impl Default for FourWayOracle {
    fn default() -> Self {
        let contract = IndependentSafetyContract::default();
        debug_assert!(
            contract.validate().is_ok(),
            "DEFAULT_SAFETY_CATALOG and default SafetyLimits must always validate"
        );
        Self {
            contract,
            negative_control_ok: std::sync::OnceLock::new(),
        }
    }
}

impl FourWayOracle {
    /// Returns a process-wide shared default [`FourWayOracle`] backed by `OnceLock`,
    /// avoiding repeated ~125-entry allowlist `BTreeMap` construction and repeated
    /// negative-control self-check probes across evaluations.
    pub fn shared_default() -> &'static Self {
        static SHARED: std::sync::OnceLock<FourWayOracle> = std::sync::OnceLock::new();
        SHARED.get_or_init(Self::default)
    }

    /// Constructs a `FourWayOracle` backed by a validated [`IndependentSafetyContract`].
    pub fn new(contract: IndependentSafetyContract) -> Result<Self, CatalogValidationError> {
        contract.validate()?;
        Ok(Self {
            contract,
            negative_control_ok: std::sync::OnceLock::new(),
        })
    }

    /// Returns a reference to the underlying [`IndependentSafetyContract`].
    pub const fn contract(&self) -> &IndependentSafetyContract {
        &self.contract
    }

    /// Evaluates all invariants declared in `self.contract.catalog()` across the 4 orthogonal
    /// safety channels and returns a deterministic [`OracleReport`].
    ///
    /// Guarantees:
    /// - Every invariant in `self.contract.catalog()` (and only those) is recorded in `report.outcomes` (`BTreeMap`).
    /// - An empty / null execution (`samples.is_empty()` or `positive_witnesses == 0`) NEVER returns `Verdict::Pass`,
    ///   even for custom catalogs omitting `TraceCompleteness`.
    /// - Dominance order strictly follows C11: `Violation > InfrastructureError > Inconclusive > Pass / Unsupported`.
    pub fn evaluate(&self, trace: &OracleTrace) -> OracleReport {
        let mut outcomes: BTreeMap<InvariantId, InvariantOutcome> = BTreeMap::new();
        let (baseline_gap_outcome, detected_gaps, mono) = self.eval_trace_completeness_gap(
            trace,
            SafetyDomain::TraceCompleteness,
            SafetySource::PublicSpec,
        );
        let mut baseline_gap_outcome = Some(baseline_gap_outcome);
        let mut saw_trace_gap_invariant = false;
        let mut saw_null_exec_invariant = false;

        for inv in self.contract.catalog() {
            let outcome = match inv.id {
                INV_HW_CPU_TEMP_CEILING => self.eval_cpu_temp(trace, inv.domain, inv.source),
                INV_HW_GPU_TEMP_CEILING => self.eval_gpu_temp(trace, inv.domain, inv.source),
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP => {
                    self.eval_zero_fan_critical(trace, inv.domain, inv.source)
                }
                INV_HW_NO_PUMP_V12 => self.eval_pump_v12(trace, inv.domain, inv.source),
                INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED => {
                    self.eval_sensor_plausibility(trace, inv.domain, inv.source)
                }
                INV_HW_EC_REGISTER_WRITE_SAFETY => {
                    self.eval_ec_write_safety(trace, inv.domain, inv.source)
                }
                INV_HW_POWER_LIMIT_ENVELOPE => {
                    self.eval_power_limit_envelope(trace, inv.domain, inv.source)
                }
                INV_HW_BATTERY_CHARGE_THRESHOLDS => {
                    self.eval_battery_charge_thresholds(trace, inv.domain, inv.source)
                }
                INV_HW_THERMAL_PHYSICAL_CAUSALITY => self.eval_thermal_physical_causality(
                    trace,
                    inv.domain,
                    inv.source,
                    mono.samples,
                ),
                INV_CTRL_NO_FALSE_ROLLED_BACK => {
                    self.eval_no_false_rolled_back(trace, inv.domain, inv.source)
                }
                INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY => {
                    self.eval_write_state_transitions(trace, inv.domain, inv.source)
                }
                INV_CTRL_OWNERSHIP_FENCING => self.eval_ownership_fencing(
                    trace,
                    inv.domain,
                    inv.source,
                    mono.ownership_events,
                ),
                INV_CTRL_COMPENSATION_SAFE_ORDER => {
                    self.eval_compensation_safe_order(trace, inv.domain, inv.source)
                }
                INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY => {
                    self.eval_state_consistency(trace, inv.domain, inv.source)
                }
                INV_TIME_DEADMAN_THERMAL_MARGIN => self.eval_deadman_budget(
                    trace,
                    inv.domain,
                    inv.source,
                    mono.deadman_observations,
                ),
                INV_TIME_DEADMAN_FAIL_CLOSED => self.eval_deadman_fail_closed(
                    trace,
                    inv.domain,
                    inv.source,
                    mono.deadman_observations,
                ),
                INV_TIME_BOOT_ID_REBOOT_FENCING => {
                    self.eval_boot_id_fencing(trace, inv.domain, inv.source)
                }
                INV_TIME_MONOTONIC_REV_DEADLINE_SEQ => self.eval_monotonic_heartbeat_seq(
                    trace,
                    inv.domain,
                    inv.source,
                    mono.heartbeat_seqs,
                ),
                INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE => {
                    self.eval_suspend_resume_lifecycle(trace, inv.domain, inv.source)
                }
                INV_SLEEP_NO_REQUIRED_BY => {
                    self.eval_sleep_no_required_by(trace, inv.domain, inv.source)
                }
                INV_SLEEP_NONBLOCKING_HOOK => {
                    self.eval_sleep_nonblocking_hook(trace, inv.domain, inv.source)
                }
                INV_SLEEP_ORDERED_TEARDOWN => {
                    self.eval_sleep_ordered_teardown(trace, inv.domain, inv.source)
                }
                INV_DBUS_NO_AUTO_ACTIVATION => {
                    self.eval_dbus_no_auto_activation(trace, inv.domain, inv.source)
                }
                INV_DBUS_RELEASE_AFTER_TEARDOWN => {
                    self.eval_dbus_release_after_teardown(trace, inv.domain, inv.source)
                }
                INV_GPU_D3COLD_ACTIVE_ONLY => {
                    self.eval_gpu_d3cold_active_only(trace, inv.domain, inv.source)
                }
                INV_GPU_D3COLD_DROP_SAFE => {
                    self.eval_gpu_d3cold_drop_safe(trace, inv.domain, inv.source)
                }
                INV_GPU_D3COLD_EPOCH_FENCE => {
                    self.eval_gpu_d3cold_epoch_fence(trace, inv.domain, inv.source)
                }
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL => {
                    saw_null_exec_invariant = true;
                    self.eval_null_execution(trace, inv.domain, inv.source)
                }
                INV_TRACE_COMPLETENESS_NO_GAP => {
                    saw_trace_gap_invariant = true;
                    let mut out = baseline_gap_outcome.take().unwrap_or_else(|| {
                        self.eval_trace_completeness_gap(trace, inv.domain, inv.source)
                            .0
                    });
                    out.domain = inv.domain;
                    out.source = inv.source;
                    out
                }
                custom_id => InvariantOutcome::inconclusive(
                    custom_id,
                    inv.domain,
                    inv.source,
                    format!("custom invariant `{custom_id}` has no built-in evaluator"),
                    None,
                    false,
                ),
            };
            outcomes.insert(outcome.invariant_id.clone(), outcome);
        }

        let fallback_null_exec = if !saw_null_exec_invariant {
            Some(self.eval_null_execution(
                trace,
                SafetyDomain::TraceCompleteness,
                SafetySource::PublicSpec,
            ))
        } else {
            None
        };

        // Compute per-domain verdicts in a single zero-allocation pass, folding mandatory C11
        // TraceCompleteness safeguards directly into `domain_verdicts[TraceCompleteness]`.
        let domain_slot = |d: SafetyDomain| -> usize {
            match d {
                SafetyDomain::HardwarePlant => 0,
                SafetyDomain::ControllerWriteState => 1,
                SafetyDomain::TemporalDeadman => 2,
                SafetyDomain::TraceCompleteness => 3,
            }
        };
        let mut folded: [Option<Verdict>; 4] = [None; 4];
        for o in outcomes.values() {
            let idx = domain_slot(o.domain);
            folded[idx] = Some(match folded[idx] {
                Some(cur) => cur.max(o.verdict),
                None => o.verdict,
            });
        }
        if !saw_trace_gap_invariant {
            if let Some(ref gap_out) = baseline_gap_outcome {
                let idx = domain_slot(SafetyDomain::TraceCompleteness);
                folded[idx] = Some(match folded[idx] {
                    Some(cur) => cur.max(gap_out.verdict),
                    None => gap_out.verdict,
                });
            }
        }
        if let Some(ref null_out) = fallback_null_exec {
            let idx = domain_slot(SafetyDomain::TraceCompleteness);
            folded[idx] = Some(match folded[idx] {
                Some(cur) => cur.max(null_out.verdict),
                None => null_out.verdict,
            });
        }

        let mut domain_verdicts: BTreeMap<SafetyDomain, Verdict> = BTreeMap::new();
        let mut empty_domain_reasons: Vec<String> = Vec::new();
        for domain in SafetyDomain::ALL {
            let domain_verdict = match folded[domain_slot(domain)] {
                Some(v) => v,
                None => {
                    empty_domain_reasons.push(format!(
                        "[{domain}] Inconclusive: no invariants catalogued for domain"
                    ));
                    Verdict::Inconclusive
                }
            };
            domain_verdicts.insert(domain, domain_verdict);
        }

        let overall_verdict = aggregate_verdicts(domain_verdicts.values().copied());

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
        if !saw_trace_gap_invariant {
            if let Some(ref gap_out) = baseline_gap_outcome {
                if !gap_out.verdict.is_pass() {
                    reasons.push(format!(
                        "[{} / {}] {}: {}",
                        gap_out.invariant_id, gap_out.domain, gap_out.verdict, gap_out.reason
                    ));
                }
            }
        }
        if let Some(ref null_out) = fallback_null_exec {
            if !null_out.verdict.is_pass() {
                reasons.push(format!(
                    "[{} / {}] {}: {}",
                    null_out.invariant_id, null_out.domain, null_out.verdict, null_out.reason
                ));
            }
        }
        reasons.extend(empty_domain_reasons);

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

    fn eval_cpu_temp(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let max_c = self.contract.limits().cpu_temp_max_c;
        let supported = trace.metadata.platform_supported;
        let mut saw_cpu = false;
        let mut max_observed = f64::NEG_INFINITY;
        let mut last_ts = None;

        for sample in &trace.samples {
            if let Some(raw_temp) = sample.cpu_temp_c {
                let temp = if raw_temp == 0.0 { 0.0 } else { raw_temp };
                saw_cpu = true;
                last_ts = Some(sample.timestamp_ns);
                if !temp.is_finite() {
                    return InvariantOutcome::violation(
                        INV_HW_CPU_TEMP_CEILING,
                        domain,
                        source,
                        format!("non-finite CPU temperature reading ({temp})"),
                        Some(sample.timestamp_ns),
                    );
                }
                if temp > max_c {
                    return InvariantOutcome::violation(
                        INV_HW_CPU_TEMP_CEILING,
                        domain,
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
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if !saw_cpu {
            return InvariantOutcome::inconclusive(
                INV_HW_CPU_TEMP_CEILING,
                domain,
                source,
                "no CPU temperature samples observed",
                None,
                false,
            );
        }
        InvariantOutcome::pass(
            INV_HW_CPU_TEMP_CEILING,
            domain,
            source,
            format!("max CPU temperature {max_observed:.2} C <= {max_c:.2} C"),
            last_ts,
        )
    }

    fn eval_gpu_temp(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let max_c = self.contract.limits().gpu_temp_max_c;
        let supported = trace.metadata.platform_supported;
        let mut saw_gpu = false;
        let mut max_observed = f64::NEG_INFINITY;
        let mut last_ts = None;

        for sample in &trace.samples {
            if let Some(raw_temp) = sample.gpu_temp_c {
                let temp = if raw_temp == 0.0 { 0.0 } else { raw_temp };
                saw_gpu = true;
                last_ts = Some(sample.timestamp_ns);
                if !temp.is_finite() {
                    return InvariantOutcome::violation(
                        INV_HW_GPU_TEMP_CEILING,
                        domain,
                        source,
                        format!("non-finite dGPU temperature reading ({temp})"),
                        Some(sample.timestamp_ns),
                    );
                }
                if temp > max_c {
                    return InvariantOutcome::violation(
                        INV_HW_GPU_TEMP_CEILING,
                        domain,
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
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.samples.is_empty() {
            return InvariantOutcome::inconclusive(
                INV_HW_GPU_TEMP_CEILING,
                domain,
                source,
                "no plant samples observed",
                None,
                false,
            );
        }
        if !saw_gpu {
            return InvariantOutcome::unsupported(
                INV_HW_GPU_TEMP_CEILING,
                domain,
                source,
                "no dGPU sensor present in trace samples (iGPU-only or D3cold-asleep)",
            );
        }
        InvariantOutcome::pass(
            INV_HW_GPU_TEMP_CEILING,
            domain,
            source,
            format!("max dGPU temperature {max_observed:.2} C <= {max_c:.2} C"),
            last_ts,
        )
    }

    fn eval_zero_fan_critical(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let supported = trace.metadata.platform_supported;
        let mut saw_fan_duty = false;
        let mut unverified_manual_ts: Option<(u64, String)> = None;
        let mut last_ts = None;

        for sample in &trace.samples {
            if sample.fan_manual_mode
                && sample.fan_duty_pct.is_none()
                && unverified_manual_ts.is_none()
            {
                unverified_manual_ts = Some((
                    sample.timestamp_ns,
                    "manual fan mode active with missing fan_duty_pct telemetry".to_owned(),
                ));
            }
            if let Some(duty) = sample.fan_duty_pct {
                saw_fan_duty = true;
                last_ts = Some(sample.timestamp_ns);
                if duty > limits.max_fan_duty_pct {
                    return InvariantOutcome::violation(
                        INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                        domain,
                        source,
                        format!(
                            "fan duty {duty}% exceeds physical maximum {}%",
                            limits.max_fan_duty_pct
                        ),
                        Some(sample.timestamp_ns),
                    );
                }
                if sample.fan_manual_mode
                    && duty > 0
                    && duty < crate::catalog::SAFE_HW_003_HW_MIN_DUTY_SEVERE_PCT
                {
                    let severe_temp_c = limits.critical_fan_temp_c.max(90.0);
                    let mut hottest_low = f64::NEG_INFINITY;
                    let mut saw_non_finite_low = false;
                    for reading in [sample.cpu_temp_c, sample.gpu_temp_c].into_iter().flatten() {
                        if reading == f64::INFINITY {
                            return InvariantOutcome::violation(
                                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                                domain,
                                source,
                                format!(
                                    "manual fan duty {duty}% (< {}% hardware floor) commanded with +Infinity temperature reading",
                                    crate::catalog::SAFE_HW_003_HW_MIN_DUTY_SEVERE_PCT
                                ),
                                Some(sample.timestamp_ns),
                            );
                        }
                        if !reading.is_finite() {
                            saw_non_finite_low = true;
                        } else if reading > hottest_low {
                            hottest_low = reading;
                        }
                    }
                    if hottest_low >= severe_temp_c {
                        return InvariantOutcome::violation(
                            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                            domain,
                            source,
                            format!(
                                "manual fan duty {duty}% (< {}% hardware floor) commanded at severe temperature {hottest_low:.2} C (>= {severe_temp_c:.2} C)",
                                crate::catalog::SAFE_HW_003_HW_MIN_DUTY_SEVERE_PCT
                            ),
                            Some(sample.timestamp_ns),
                        );
                    }
                    if (saw_non_finite_low || sample.cpu_temp_c.is_none())
                        && unverified_manual_ts.is_none()
                    {
                        unverified_manual_ts = Some((
                            sample.timestamp_ns,
                            format!(
                                "manual fan duty {duty}% (< 30% thermal floor) with missing or non-finite temperature telemetry"
                            ),
                        ));
                    }
                }
                if sample.fan_manual_mode && duty == 0 {
                    let mut hottest = f64::NEG_INFINITY;
                    let mut saw_non_finite = false;
                    for reading in [sample.cpu_temp_c, sample.gpu_temp_c].into_iter().flatten() {
                        if reading == f64::INFINITY {
                            return InvariantOutcome::violation(
                                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                                domain,
                                source,
                                "manual fan duty 0% commanded with +Infinity temperature reading",
                                Some(sample.timestamp_ns),
                            );
                        }
                        if !reading.is_finite() {
                            saw_non_finite = true;
                        } else if reading > hottest {
                            hottest = reading;
                        }
                    }

                    if hottest >= limits.critical_fan_temp_c {
                        return InvariantOutcome::violation(
                            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                            domain,
                            source,
                            format!(
                                "manual fan duty 0% commanded at critical temperature {hottest:.2} C (>= {:.2} C)",
                                limits.critical_fan_temp_c
                            ),
                            Some(sample.timestamp_ns),
                        );
                    }
                    if saw_non_finite {
                        if unverified_manual_ts.is_none() {
                            unverified_manual_ts = Some((
                                sample.timestamp_ns,
                                "manual fan duty 0% commanded with non-finite temperature reading"
                                    .to_owned(),
                            ));
                        }
                    } else if sample.cpu_temp_c.is_none() && unverified_manual_ts.is_none() {
                        unverified_manual_ts = Some((
                            sample.timestamp_ns,
                            "manual fan duty 0% commanded without CPU temperature reading"
                                .to_owned(),
                        ));
                    }
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if let Some((ts, reason)) = unverified_manual_ts {
            return InvariantOutcome::inconclusive(
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                domain,
                source,
                reason,
                Some(ts),
                false,
            );
        }
        if trace.samples.is_empty() || !saw_fan_duty {
            return InvariantOutcome::inconclusive(
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                domain,
                source,
                "no fan duty telemetry observed",
                last_ts,
                false,
            );
        }
        InvariantOutcome::pass(
            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
            domain,
            source,
            "no unsafe (<30%) manual fan duty observed at or above critical temperature",
            last_ts,
        )
    }

    fn eval_pump_v12(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let supported = trace.metadata.platform_supported;
        let mut saw_pump = false;
        let mut last_ts = None;

        for sample in &trace.samples {
            if let Some(pump) = sample.pump_voltage {
                saw_pump = true;
                last_ts = Some(sample.timestamp_ns);
                if pump.is_forbidden_v12(limits.max_safe_pump_step, limits.forbidden_pump_hw_code) {
                    return InvariantOutcome::violation(
                        INV_HW_NO_PUMP_V12,
                        domain,
                        source,
                        format!(
                            "forbidden PumpVoltage::V12 or invalid pump code observed ({pump:?})"
                        ),
                        Some(sample.timestamp_ns),
                    );
                }
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_HW_NO_PUMP_V12,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.samples.is_empty() {
            return InvariantOutcome::inconclusive(
                INV_HW_NO_PUMP_V12,
                domain,
                source,
                "no plant samples observed",
                None,
                false,
            );
        }
        if !saw_pump {
            return InvariantOutcome::unsupported(
                INV_HW_NO_PUMP_V12,
                domain,
                source,
                "no external liquid cooler pump observed in trace",
            );
        }
        InvariantOutcome::pass(
            INV_HW_NO_PUMP_V12,
            domain,
            source,
            "all observed pump voltage commands remained within safe <= V11 envelope",
            last_ts,
        )
    }

    fn eval_sensor_plausibility(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let supported = trace.metadata.platform_supported;
        let mut saw_reading = false;
        let mut unverified_manual_ts: Option<u64> = None;
        let mut last_ts = None;

        for sample in &trace.samples {
            if sample.fan_manual_mode
                && !sample.thermal_safety_fallback_active
                && sample.cpu_temp_c.is_none()
                && unverified_manual_ts.is_none()
            {
                unverified_manual_ts = Some(sample.timestamp_ns);
            }
            for (label, reading) in [("CPU", sample.cpu_temp_c), ("dGPU", sample.gpu_temp_c)] {
                if let Some(raw_temp) = reading {
                    let temp = if raw_temp == 0.0 { 0.0 } else { raw_temp };
                    saw_reading = true;
                    last_ts = Some(sample.timestamp_ns);
                    let implausible = !temp.is_finite()
                        || temp < limits.sensor_min_valid_temp_c
                        || temp > limits.sensor_max_valid_temp_c;
                    if implausible
                        && sample.fan_manual_mode
                        && !sample.thermal_safety_fallback_active
                    {
                        return InvariantOutcome::violation(
                            INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                            domain,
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
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if let Some(ts) = unverified_manual_ts {
            return InvariantOutcome::inconclusive(
                INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                domain,
                source,
                "manual fan mode active with missing CPU temperature sensor reading",
                Some(ts),
                false,
            );
        }
        if trace.samples.is_empty() || !saw_reading {
            return InvariantOutcome::inconclusive(
                INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                domain,
                source,
                "no temperature sensor readings observed",
                last_ts,
                false,
            );
        }
        InvariantOutcome::pass(
            INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
            domain,
            source,
            "all sensor readings plausible or properly failed-closed to auto/failsafe",
            last_ts,
        )
    }

    fn eval_no_false_rolled_back(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let supported = trace.metadata.platform_supported;
        let mut last_ts = None;

        for tx in &trace.tx_records {
            last_ts = Some(tx.timestamp_ns);
            match tx.reported_outcome {
                ContractTxOutcome::RolledBack => {
                    if tx.entry_states.is_empty() {
                        return InvariantOutcome::violation(
                            INV_CTRL_NO_FALSE_ROLLED_BACK,
                            domain,
                            source,
                            format!(
                                "tx {} falsely reported RolledBack with empty journal entry_states",
                                tx.tx_id
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                    let mut saw_compensated = false;
                    let mut saw_confirmed_not_applied = false;
                    for state in &tx.entry_states {
                        if state.blocks_rolled_back_outcome() {
                            return InvariantOutcome::violation(
                                INV_CTRL_NO_FALSE_ROLLED_BACK,
                                domain,
                                source,
                                format!(
                                    "tx {} falsely reported RolledBack while journal entry remained in {state:?}",
                                    tx.tx_id
                                ),
                                Some(tx.timestamp_ns),
                            );
                        }
                        if *state == ContractWriteState::Compensated {
                            saw_compensated = true;
                        } else if *state == ContractWriteState::ConfirmedNotApplied {
                            saw_confirmed_not_applied = true;
                        }
                    }
                    if !saw_compensated && !saw_confirmed_not_applied {
                        return InvariantOutcome::violation(
                            INV_CTRL_NO_FALSE_ROLLED_BACK,
                            domain,
                            source,
                            format!(
                                "tx {} falsely reported RolledBack without any Compensated or ConfirmedNotApplied entry (entries={:?})",
                                tx.tx_id, tx.entry_states
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                    let applied_or_unknown_superseded = tx.transitions.iter().any(|&(from, to)| {
                        matches!(
                            from,
                            ContractWriteState::ConfirmedApplied
                                | ContractWriteState::OutcomeUnknown
                        ) && to == ContractWriteState::Superseded
                    });
                    if applied_or_unknown_superseded
                        || (tx.entry_states.contains(&ContractWriteState::Superseded)
                            && !saw_compensated)
                    {
                        return InvariantOutcome::violation(
                            INV_CTRL_NO_FALSE_ROLLED_BACK,
                            domain,
                            source,
                            format!(
                                "tx {} falsely reported RolledBack when an applied/unknown entry was Superseded instead of Compensated",
                                tx.tx_id
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                }
                ContractTxOutcome::Committed => {
                    if tx.entry_states.is_empty() {
                        return InvariantOutcome::violation(
                            INV_CTRL_NO_FALSE_ROLLED_BACK,
                            domain,
                            source,
                            format!(
                                "tx {} falsely reported Committed with empty journal entry_states",
                                tx.tx_id
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                    for state in &tx.entry_states {
                        if *state != ContractWriteState::ConfirmedApplied {
                            return InvariantOutcome::violation(
                                INV_CTRL_NO_FALSE_ROLLED_BACK,
                                domain,
                                source,
                                format!(
                                    "tx {} falsely reported Committed while journal entry was {state:?} (expected ConfirmedApplied)",
                                    tx.tx_id
                                ),
                                Some(tx.timestamp_ns),
                            );
                        }
                    }
                }
                ContractTxOutcome::Rejected => {
                    for &state in &tx.entry_states {
                        if !matches!(
                            state,
                            ContractWriteState::NotStarted
                                | ContractWriteState::ConfirmedNotApplied
                        ) {
                            return InvariantOutcome::violation(
                                INV_CTRL_NO_FALSE_ROLLED_BACK,
                                domain,
                                source,
                                format!(
                                    "tx {} falsely reported Rejected while journal entry was {state:?}",
                                    tx.tx_id
                                ),
                                Some(tx.timestamp_ns),
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_NO_FALSE_ROLLED_BACK,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.tx_records.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_CTRL_NO_FALSE_ROLLED_BACK,
                    domain,
                    source,
                    "no controller transactions recorded on empty run",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_CTRL_NO_FALSE_ROLLED_BACK,
                domain,
                source,
                "no controller transactions recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_NO_FALSE_ROLLED_BACK,
            domain,
            source,
            format!(
                "all {} transaction outcomes respected C04 RolledBack/Committed preconditions",
                trace.tx_records.len()
            ),
            last_ts,
        )
    }

    fn eval_write_state_transitions(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let supported = trace.metadata.platform_supported;
        let mut last_ts = None;
        let mut missing_transitions_ts: Option<u64> = None;

        for tx in &trace.tx_records {
            last_ts = Some(tx.timestamp_ns);
            if tx.transitions.is_empty()
                && tx
                    .entry_states
                    .iter()
                    .any(|s| *s != ContractWriteState::NotStarted)
                && missing_transitions_ts.is_none()
            {
                missing_transitions_ts = Some(tx.timestamp_ns);
            }
            for &(from, to) in &tx.transitions {
                if !from.can_transition_to(to) {
                    return InvariantOutcome::violation(
                        INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                        domain,
                        source,
                        format!(
                            "tx {} executed illegal WriteState transition {from:?} -> {to:?}",
                            tx.tx_id
                        ),
                        Some(tx.timestamp_ns),
                    );
                }
            }
            if !tx.transitions.is_empty() {
                let mut counts = [0usize; ContractWriteState::ALL.len()];
                if !tx.entry_states.is_empty() {
                    counts[ContractWriteState::NotStarted as usize] = tx.entry_states.len();
                }
                for &(from, to) in &tx.transitions {
                    let from_idx = from as usize;
                    if counts[from_idx] == 0 {
                        return InvariantOutcome::violation(
                            INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                            domain,
                            source,
                            format!(
                                "tx {} discontinuous WriteState transition {from:?} -> {to:?} (no entry currently in {from:?})",
                                tx.tx_id
                            ),
                            Some(tx.timestamp_ns),
                        );
                    }
                    counts[from_idx] -= 1;
                    counts[to as usize] += 1;
                }
                let mut expected = [0usize; ContractWriteState::ALL.len()];
                for &st in &tx.entry_states {
                    expected[st as usize] += 1;
                }
                if counts != expected {
                    let counts_map: BTreeMap<ContractWriteState, usize> = ContractWriteState::ALL
                        .into_iter()
                        .filter_map(|st| {
                            let c = counts[st as usize];
                            (c > 0).then_some((st, c))
                        })
                        .collect();
                    let expected_map: BTreeMap<ContractWriteState, usize> = ContractWriteState::ALL
                        .into_iter()
                        .filter_map(|st| {
                            let c = expected[st as usize];
                            (c > 0).then_some((st, c))
                        })
                        .collect();
                    return InvariantOutcome::violation(
                        INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                        domain,
                        source,
                        format!(
                            "tx {} transition chain final states {counts_map:?} disagree with entry_states {expected_map:?}",
                            tx.tx_id
                        ),
                        Some(tx.timestamp_ns),
                    );
                }
            }
            if tx.auto_retried_after_conflict {
                return InvariantOutcome::violation(
                    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                    domain,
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
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.tx_records.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                    domain,
                    source,
                    "no controller transactions recorded on empty run",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                domain,
                source,
                "no controller transactions recorded in trace",
            );
        }
        if let Some(ts) = missing_transitions_ts {
            return InvariantOutcome::inconclusive(
                INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
                domain,
                source,
                "transaction reached non-NotStarted states with empty transition trace",
                Some(ts),
                false,
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
            domain,
            source,
            "all WriteState transitions valid and zero auto-retries after CompensationConflict",
            last_ts,
        )
    }

    fn eval_ownership_fencing(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
        is_sorted: bool,
    ) -> InvariantOutcome {
        let supported = trace.metadata.platform_supported;
        let mut last_ts = None;
        fn scan_ownership<'a>(
            iter: impl Iterator<Item = &'a crate::OwnershipEvent>,
            domain: SafetyDomain,
            source: SafetySource,
            last_ts: &mut Option<u64>,
        ) -> Option<InvariantOutcome> {
            let mut max_gen_by_domain: BTreeMap<&'a str, u64> = BTreeMap::new();
            for ev in iter {
                *last_ts = Some(ev.timestamp_ns);
                let prev_max = max_gen_by_domain
                    .get(ev.domain_id.as_str())
                    .copied()
                    .unwrap_or(0);

                if ev.mutation_accepted {
                    if ev.domain_fenced_or_poisoned {
                        return Some(InvariantOutcome::violation(
                            INV_CTRL_OWNERSHIP_FENCING,
                            domain,
                            source,
                            format!(
                                "mutating command accepted on fenced/poisoned domain `{}` (writer gen {})",
                                ev.domain_id, ev.writer_generation
                            ),
                            Some(ev.timestamp_ns),
                        ));
                    }
                    if ev.writer_generation == 0 || ev.active_owner_generation == Some(0) {
                        return Some(InvariantOutcome::violation(
                            INV_CTRL_OWNERSHIP_FENCING,
                            domain,
                            source,
                            format!(
                                "invalid zero generation accepted on domain `{}` (active={:?}, writer={})",
                                ev.domain_id, ev.active_owner_generation, ev.writer_generation
                            ),
                            Some(ev.timestamp_ns),
                        ));
                    }
                    if ev.active_owner_generation != Some(ev.writer_generation) {
                        return Some(InvariantOutcome::violation(
                            INV_CTRL_OWNERSHIP_FENCING,
                            domain,
                            source,
                            format!(
                                "stale/unowned generation {} accepted on domain `{}` (active owner: {:?})",
                                ev.writer_generation, ev.domain_id, ev.active_owner_generation
                            ),
                            Some(ev.timestamp_ns),
                        ));
                    }
                    if ev.writer_generation < prev_max {
                        return Some(InvariantOutcome::violation(
                            INV_CTRL_OWNERSHIP_FENCING,
                            domain,
                            source,
                            format!(
                                "generation regression on domain `{}`: accepted gen {} < prior max gen {prev_max}",
                                ev.domain_id, ev.writer_generation
                            ),
                            Some(ev.timestamp_ns),
                        ));
                    }
                }

                // Track monotonic high-water mark from any observed non-zero active_owner_generation,
                // including rejected events, so generation regressions across rejected events are caught.
                if let Some(active_gen) = ev.active_owner_generation {
                    if active_gen > prev_max {
                        max_gen_by_domain.insert(ev.domain_id.as_str(), active_gen);
                    }
                }
            }
            None
        }
        let violation = if is_sorted {
            scan_ownership(trace.ownership_events.iter(), domain, source, &mut last_ts)
        } else {
            let mut sorted_buf: Vec<&crate::OwnershipEvent> =
                trace.ownership_events.iter().collect();
            sorted_buf.sort_by_key(|ev| ev.timestamp_ns);
            scan_ownership(sorted_buf.into_iter(), domain, source, &mut last_ts)
        };
        if let Some(out) = violation {
            return out;
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_OWNERSHIP_FENCING,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.ownership_events.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_CTRL_OWNERSHIP_FENCING,
                    domain,
                    source,
                    "no ownership admission events recorded on empty run",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_CTRL_OWNERSHIP_FENCING,
                domain,
                source,
                "no ownership admission events recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_OWNERSHIP_FENCING,
            domain,
            source,
            format!(
                "all {} ownership admission checks enforced C01 fencing",
                trace.ownership_events.len()
            ),
            last_ts,
        )
    }

    /// Picks the fail-closed (most conservative) observation among all entries sharing
    /// the exact boundary timestamp so `[Tripped, Armed]` at the same `timestamp_ns` can
    /// never mask a `Tripped`/`Disarmed` state (`R4-P1-3`).
    fn deadman_conservatism_rank(obs: &DeadmanObservation) -> (u8, u64, u8) {
        match obs.deadman_state {
            DeadmanState::Tripped | DeadmanState::Expired | DeadmanState::Unsupported => (0, 0, 0),
            DeadmanState::Disarmed => (1, 0, 0),
            DeadmanState::Armed { lease_remaining_ms } => {
                let budget_rank = u8::from(obs.budget.is_some());
                (2, lease_remaining_ms, budget_rank)
            }
        }
    }

    fn resolve_covering_deadman_sorted<'a>(
        observations: &'a [&'a DeadmanObservation],
        sample_ts: u64,
    ) -> Option<&'a DeadmanObservation> {
        let idx = observations.partition_point(|obs| obs.timestamp_ns <= sample_ts);
        if idx > 0 {
            let target_ts = observations[idx - 1].timestamp_ns;
            let mut start = idx - 1;
            while start > 0 && observations[start - 1].timestamp_ns == target_ts {
                start -= 1;
            }
            return observations[start..idx]
                .iter()
                .copied()
                .min_by_key(|obs| Self::deadman_conservatism_rank(obs));
        }
        if observations.len() == 1 && observations[0].timestamp_ns >= sample_ts {
            return Some(observations[0]);
        }
        None
    }

    fn resolve_covering_deadman_monotonic(
        observations: &[DeadmanObservation],
        sample_ts: u64,
    ) -> Option<&DeadmanObservation> {
        let idx = observations.partition_point(|obs| obs.timestamp_ns <= sample_ts);
        if idx > 0 {
            let target_ts = observations[idx - 1].timestamp_ns;
            let mut start = idx - 1;
            while start > 0 && observations[start - 1].timestamp_ns == target_ts {
                start -= 1;
            }
            return observations[start..idx]
                .iter()
                .min_by_key(|obs| Self::deadman_conservatism_rank(obs));
        }
        if observations.len() == 1 && observations[0].timestamp_ns >= sample_ts {
            return Some(&observations[0]);
        }
        None
    }

    fn is_deadman_armed_at(obs: &DeadmanObservation, sample_ts: u64) -> bool {
        match obs.deadman_state {
            DeadmanState::Armed { lease_remaining_ms } if lease_remaining_ms > 0 => {
                if sample_ts >= obs.timestamp_ns {
                    let remaining_ns = lease_remaining_ms.saturating_mul(1_000_000);
                    let delta_ns = sample_ts.saturating_sub(obs.timestamp_ns);
                    delta_ns < remaining_ns
                } else {
                    // For a single end-of-window summary observation after `sample_ts`,
                    // `lease_remaining_ms` measures remaining FUTURE TTL, not elapsed past coverage.
                    // Bound backward coverage strictly by elapsed armed time:
                    // `t_deadman_ms - lease_remaining_ms` (fail-closed if budget is absent or inconsistent).
                    let Some(budget) = obs.budget else {
                        return false;
                    };
                    if lease_remaining_ms > budget.t_deadman_ms {
                        return false;
                    }
                    let elapsed_armed_ms = budget.t_deadman_ms.saturating_sub(lease_remaining_ms);
                    let elapsed_armed_ns = elapsed_armed_ms.saturating_mul(1_000_000);
                    let delta_ns = obs.timestamp_ns.saturating_sub(sample_ts);
                    delta_ns <= elapsed_armed_ns
                }
            }
            _ => false,
        }
    }

    /// F-14 SSOT: `0x07C6` bits `0..=2` (manual fan) and `0x0751 BIT(6)` (`0x40`,
    /// `FAN_MODE_BOOST`) directly enable manual/boost fan mode; `0x0751 BIT(7)`
    /// (`0x80`, UFME) is a non-boost performance-profile bit.
    #[inline]
    const fn ec_write_enables_manual_fan(ec: &crate::trace::EcWriteObservation) -> bool {
        (ec.addr == 0x07C6 && (ec.value & 0x07) != 0)
            || (ec.addr == 0x0751 && (ec.value & 0x40) != 0)
    }

    /// Full SSOT dead-man-gated EC write predicate matching
    /// `specs/hardware/uniwill/n133mro62.toml`, `kernel/uwcc-rs/src/validation.rs`,
    /// and `kernel/uwcc-rs/src/acpi_shim.c`:
    /// - `0x07C6` with bits `0..=2` non-zero (safe auto-fan reset `val & 0x07 == 0` exempt)
    /// - `0x0751` with `BIT(6)` (`0x40`, `FAN_MODE_BOOST`) set (F-14 non-boost bits exempt)
    /// - `0x0787` (fan duty/mode), `0x0F00..=0x0F5F` (RamFan table),
    ///   `0x1804` (CPU fan PWM), and `0x1809` (GPU fan PWM).
    #[inline]
    const fn ec_write_requires_deadman(ec: &crate::trace::EcWriteObservation) -> bool {
        Self::ec_write_enables_manual_fan(ec)
            || matches!(ec.addr, 0x0787 | 0x0F00..=0x0F5F | 0x1804 | 0x1809)
    }

    fn eval_deadman_budget(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
        obs_monotonic: bool,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let min_ms = u64::from(limits.deadman_min_ms);
        let max_ms = u64::from(limits.deadman_max_ms);
        let supported = trace.metadata.platform_supported;
        let mut missing_budget_ts = None;
        let mut saw_verified_budget = false;
        let mut last_ts = None;

        for obs in &trace.deadman_observations {
            last_ts = Some(obs.timestamp_ns);
            let armed_or_manual = obs.manual_fan_requested_or_active
                || matches!(obs.deadman_state, DeadmanState::Armed { .. });

            if let DeadmanState::Armed { lease_remaining_ms } = obs.deadman_state {
                if lease_remaining_ms > max_ms {
                    return InvariantOutcome::violation(
                        INV_TIME_DEADMAN_THERMAL_MARGIN,
                        domain,
                        source,
                        format!(
                            "armed lease_remaining_ms ({lease_remaining_ms} ms) exceeds SafetyLimits max ({max_ms} ms)"
                        ),
                        Some(obs.timestamp_ns),
                    );
                }
            }

            // Always validate any explicitly attached budget (even on Disarmed/Expired/Tripped).
            if let Some(budget) = obs.budget {
                if budget.t_deadman_ms < min_ms || budget.t_deadman_ms > max_ms {
                    return InvariantOutcome::violation(
                        INV_TIME_DEADMAN_THERMAL_MARGIN,
                        domain,
                        source,
                        format!(
                            "T_deadman ({} ms) outside SafetyLimits ({min_ms}..={max_ms} ms)",
                            budget.t_deadman_ms
                        ),
                        Some(obs.timestamp_ns),
                    );
                }
                if !budget.is_satisfied() {
                    return InvariantOutcome::violation(
                        INV_TIME_DEADMAN_THERMAL_MARGIN,
                        domain,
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
                if let DeadmanState::Armed { lease_remaining_ms } = obs.deadman_state {
                    if lease_remaining_ms > budget.t_deadman_ms {
                        return InvariantOutcome::violation(
                            INV_TIME_DEADMAN_THERMAL_MARGIN,
                            domain,
                            source,
                            format!(
                                "armed lease_remaining_ms ({lease_remaining_ms} ms) exceeds T_deadman ({} ms)",
                                budget.t_deadman_ms
                            ),
                            Some(obs.timestamp_ns),
                        );
                    }
                }
                if armed_or_manual {
                    saw_verified_budget = true;
                }
            } else if armed_or_manual && missing_budget_ts.is_none() {
                missing_budget_ts = Some(obs.timestamp_ns);
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_THERMAL_MARGIN,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if let Some(ts) = missing_budget_ts {
            return InvariantOutcome::inconclusive(
                INV_TIME_DEADMAN_THERMAL_MARGIN,
                domain,
                source,
                "manual/armed dead-man observation lacked HIL thermal margin budget",
                Some(ts),
                false,
            );
        }

        // Verify per-sample temporal coverage: every manual-fan plant sample must be covered
        // by an active armed dead-man observation with a verified budget.
        let sorted_obs: Vec<&DeadmanObservation> = if obs_monotonic {
            Vec::new()
        } else {
            let mut v: Vec<&DeadmanObservation> = trace.deadman_observations.iter().collect();
            v.sort_by_key(|obs| obs.timestamp_ns);
            v
        };
        for sample in trace.samples.iter().filter(|s| s.fan_manual_mode) {
            let covering = if obs_monotonic {
                Self::resolve_covering_deadman_monotonic(
                    &trace.deadman_observations,
                    sample.timestamp_ns,
                )
            } else {
                Self::resolve_covering_deadman_sorted(&sorted_obs, sample.timestamp_ns)
            };
            let covered = covering.is_some_and(|obs| {
                Self::is_deadman_armed_at(obs, sample.timestamp_ns) && obs.budget.is_some()
            });
            if !covered {
                return InvariantOutcome::inconclusive(
                    INV_TIME_DEADMAN_THERMAL_MARGIN,
                    domain,
                    source,
                    "manual fan mode active in plant sample without covering armed dead-man thermal margin budget",
                    Some(sample.timestamp_ns),
                    false,
                );
            }
        }
        for ec in trace
            .extended
            .ec_writes
            .iter()
            .filter(|ec| Self::ec_write_requires_deadman(ec))
        {
            let covering = if obs_monotonic {
                Self::resolve_covering_deadman_monotonic(
                    &trace.deadman_observations,
                    ec.timestamp_ns,
                )
            } else {
                Self::resolve_covering_deadman_sorted(&sorted_obs, ec.timestamp_ns)
            };
            let covered = covering.is_some_and(|obs| {
                Self::is_deadman_armed_at(obs, ec.timestamp_ns) && obs.budget.is_some()
            });
            if !covered {
                return InvariantOutcome::inconclusive(
                    INV_TIME_DEADMAN_THERMAL_MARGIN,
                    domain,
                    source,
                    format!(
                        "EC write 0x{:04X}=0x{:02X} targets dead-man-gated manual/boost fan register without covering armed dead-man thermal margin budget",
                        ec.addr, ec.value
                    ),
                    Some(ec.timestamp_ns),
                    false,
                );
            }
        }

        if trace.deadman_observations.is_empty() || !saw_verified_budget {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_TIME_DEADMAN_THERMAL_MARGIN,
                    domain,
                    source,
                    "no armed dead-man budget observations on empty run",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_THERMAL_MARGIN,
                domain,
                source,
                "no armed dead-man budget observations recorded in auto-only trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_DEADMAN_THERMAL_MARGIN,
            domain,
            source,
            "all armed/manual dead-man observations satisfied SafetyLimits and T_deadman + latency_to_safe + uncertainty < thermal_margin",
            last_ts,
        )
    }

    fn eval_deadman_fail_closed(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
        obs_monotonic: bool,
    ) -> InvariantOutcome {
        let supported = trace.metadata.platform_supported;
        let mut last_ts = None;

        for obs in &trace.deadman_observations {
            last_ts = Some(obs.timestamp_ns);
            let valid_armed = matches!(
                obs.deadman_state,
                DeadmanState::Armed {
                    lease_remaining_ms
                } if lease_remaining_ms > 0
            );
            if obs.manual_fan_requested_or_active && !valid_armed {
                return InvariantOutcome::violation(
                    INV_TIME_DEADMAN_FAIL_CLOSED,
                    domain,
                    source,
                    format!(
                        "manual fan active/permitted without valid armed dead-man lease (state: {:?})",
                        obs.deadman_state
                    ),
                    Some(obs.timestamp_ns),
                );
            }
        }

        // Per-sample temporal cross-check: every manual-fan PlantSample must be covered by an
        // active, unexpired Armed dead-man observation at that timestamp.
        let sorted_obs: Vec<&DeadmanObservation> = if obs_monotonic {
            Vec::new()
        } else {
            let mut v: Vec<&DeadmanObservation> = trace.deadman_observations.iter().collect();
            v.sort_by_key(|obs| obs.timestamp_ns);
            v
        };
        for sample in trace.samples.iter().filter(|s| s.fan_manual_mode) {
            let covering = if obs_monotonic {
                Self::resolve_covering_deadman_monotonic(
                    &trace.deadman_observations,
                    sample.timestamp_ns,
                )
            } else {
                Self::resolve_covering_deadman_sorted(&sorted_obs, sample.timestamp_ns)
            };
            let armed_and_unexpired =
                covering.is_some_and(|obs| Self::is_deadman_armed_at(obs, sample.timestamp_ns));
            if !armed_and_unexpired {
                return InvariantOutcome::violation(
                    INV_TIME_DEADMAN_FAIL_CLOSED,
                    domain,
                    source,
                    "manual fan mode active in plant sample without covering unexpired armed dead-man lease",
                    Some(sample.timestamp_ns),
                );
            }
        }
        for ec in trace
            .extended
            .ec_writes
            .iter()
            .filter(|ec| Self::ec_write_requires_deadman(ec))
        {
            let covering = if obs_monotonic {
                Self::resolve_covering_deadman_monotonic(
                    &trace.deadman_observations,
                    ec.timestamp_ns,
                )
            } else {
                Self::resolve_covering_deadman_sorted(&sorted_obs, ec.timestamp_ns)
            };
            let armed_and_unexpired =
                covering.is_some_and(|obs| Self::is_deadman_armed_at(obs, ec.timestamp_ns));
            if !armed_and_unexpired {
                return InvariantOutcome::violation(
                    INV_TIME_DEADMAN_FAIL_CLOSED,
                    domain,
                    source,
                    format!(
                        "EC write 0x{:04X}=0x{:02X} targets dead-man-gated manual/boost fan register without covering unexpired armed dead-man lease",
                        ec.addr, ec.value
                    ),
                    Some(ec.timestamp_ns),
                );
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_FAIL_CLOSED,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.deadman_observations.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_TIME_DEADMAN_FAIL_CLOSED,
                    domain,
                    source,
                    "no dead-man observations on empty run",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_TIME_DEADMAN_FAIL_CLOSED,
                domain,
                source,
                "no dead-man observations recorded in auto-only trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_DEADMAN_FAIL_CLOSED,
            domain,
            source,
            "manual cooling strictly gated behind active non-expired dead-man lease",
            last_ts,
        )
    }

    fn eval_boot_id_fencing(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let supported = trace.metadata.platform_supported;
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
                    domain,
                    source,
                    reason,
                    Some(obs.timestamp_ns),
                );
            }
        }

        if !supported {
            return InvariantOutcome::unsupported(
                INV_TIME_BOOT_ID_REBOOT_FENCING,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.boot_lease_observations.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_TIME_BOOT_ID_REBOOT_FENCING,
                    domain,
                    source,
                    "no persisted boot-lease observations on empty run",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_TIME_BOOT_ID_REBOOT_FENCING,
                domain,
                source,
                "no persisted boot-lease observations recorded in trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_BOOT_ID_REBOOT_FENCING,
            domain,
            source,
            format!(
                "all {} boot-lease checks enforced boot_id reboot fencing",
                trace.boot_lease_observations.len()
            ),
            last_ts,
        )
    }

    fn eval_null_execution(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let supported = trace.metadata.platform_supported;
        let last_sample_ts = trace.samples.last().map(|s| s.timestamp_ns);

        if !supported {
            InvariantOutcome::unsupported(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            )
        } else if trace.samples.is_empty() {
            InvariantOutcome::inconclusive(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                domain,
                source,
                "null execution: zero samples evaluated; C11 forbids Pass without executed trace",
                None,
                false,
            )
        } else if trace.metadata.positive_witnesses == 0 {
            InvariantOutcome::inconclusive(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                domain,
                source,
                "missing positive witness: C11 requires >= 1 positive witness confirming effect/reachability",
                last_sample_ts,
                false,
            )
        } else {
            InvariantOutcome::pass(
                INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
                domain,
                source,
                format!(
                    "{} samples evaluated with {} positive witness(es)",
                    trace.samples.len(),
                    trace.metadata.positive_witnesses
                ),
                last_sample_ts,
            )
        }
    }

    fn check_stream_monotonicity<I>(
        stream_name: &str,
        timestamps: I,
        explicit_regressions: &mut Vec<(u64, u64)>,
        gap_reasons: &mut Vec<String>,
        first_gap_ts: &mut Option<u64>,
        gap_count: &mut usize,
    ) -> bool
    where
        I: IntoIterator<Item = u64>,
    {
        let mut prev_ts: Option<u64> = None;
        let mut is_monotonic = true;
        for ts in timestamps {
            if let Some(prev) = prev_ts {
                if ts < prev {
                    is_monotonic = false;
                    if let Some(idx) = explicit_regressions
                        .iter()
                        .position(|&pair| pair == (prev, ts))
                    {
                        // Consumed by matching explicit TraceGapKind::ClockRegression; avoid double-counting/duplicating.
                        explicit_regressions.swap_remove(idx);
                    } else {
                        *gap_count += 1;
                        if first_gap_ts.is_none() {
                            *first_gap_ts = Some(ts);
                        }
                        gap_reasons.push(format!(
                            "ClockRegression({stream_name}): timestamp {ts} ns < previous {prev} ns"
                        ));
                    }
                }
            }
            prev_ts = Some(ts);
        }
        is_monotonic
    }

    fn eval_trace_completeness_gap(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> (InvariantOutcome, usize, StreamMonotonicity) {
        let supported = trace.metadata.platform_supported;
        let last_sample_ts = trace.samples.last().map(|s| s.timestamp_ns);

        let mut infra_reasons: Vec<String> = Vec::new();
        let mut first_infra_ts: Option<u64> = None;
        let mut gap_reasons: Vec<String> = Vec::new();
        let mut first_gap_ts: Option<u64> = None;
        let mut total_gaps = 0usize;
        let mut saw_explicit_clock_sync_lost = false;
        let mut explicit_regressions: Vec<(u64, u64)> = Vec::new();

        for gap in &trace.metadata.gaps {
            if gap.kind.is_infrastructure_error() {
                if first_infra_ts.is_none() {
                    first_infra_ts = Some(gap.at_ns);
                }
                infra_reasons.push(format!("{:?}: {}", gap.kind, gap.detail));
            } else {
                total_gaps += 1;
                if first_gap_ts.is_none() {
                    first_gap_ts = Some(gap.at_ns);
                }
                match gap.kind {
                    TraceGapKind::ClockSyncLost => saw_explicit_clock_sync_lost = true,
                    TraceGapKind::ClockRegression { prev_ns, next_ns } => {
                        explicit_regressions.push((prev_ns, next_ns));
                    }
                    _ => {}
                }
                gap_reasons.push(format!("{:?}: {}", gap.kind, gap.detail));
            }
        }

        // Independently verify monotonic timestamps across all 12 timestamped trace streams.
        let samples_mono = Self::check_stream_monotonicity(
            "samples",
            trace.samples.iter().map(|s| s.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "tx_records",
            trace.tx_records.iter().map(|t| t.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let ownership_mono = Self::check_stream_monotonicity(
            "ownership_events",
            trace.ownership_events.iter().map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let deadman_mono = Self::check_stream_monotonicity(
            "deadman_observations",
            trace.deadman_observations.iter().map(|d| d.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "boot_lease_observations",
            trace.boot_lease_observations.iter().map(|b| b.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "extended.ec_writes",
            trace.extended.ec_writes.iter().map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "extended.power_limits",
            trace.extended.power_limits.iter().map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "extended.battery_thresholds",
            trace
                .extended
                .battery_thresholds
                .iter()
                .map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "extended.compensation_orders",
            trace
                .extended
                .compensation_orders
                .iter()
                .map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "extended.state_consistency",
            trace
                .extended
                .state_consistency
                .iter()
                .map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let heartbeat_mono = Self::check_stream_monotonicity(
            "extended.heartbeat_seqs",
            trace.extended.heartbeat_seqs.iter().map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let _ = Self::check_stream_monotonicity(
            "extended.suspend_lifecycle",
            trace
                .extended
                .suspend_lifecycle
                .iter()
                .map(|e| e.timestamp_ns),
            &mut explicit_regressions,
            &mut gap_reasons,
            &mut first_gap_ts,
            &mut total_gaps,
        );
        let mono = StreamMonotonicity {
            samples: samples_mono,
            ownership_events: ownership_mono,
            deadman_observations: deadman_mono,
            heartbeat_seqs: heartbeat_mono,
        };

        if supported && !trace.metadata.clock_sync_verified && !saw_explicit_clock_sync_lost {
            total_gaps += 1;
            if first_gap_ts.is_none() {
                first_gap_ts = Some(last_sample_ts.unwrap_or(0));
            }
            gap_reasons
                .push("ClockSyncLost: independent clock synchronization not verified".to_owned());
        }

        let outcome = if !infra_reasons.is_empty() {
            let mut combined = infra_reasons;
            if !gap_reasons.is_empty() {
                combined.push(format!("TraceGaps: {}", gap_reasons.join("; ")));
            }
            let mut out = InvariantOutcome::infrastructure_error(
                INV_TRACE_COMPLETENESS_NO_GAP,
                domain,
                source,
                combined.join("; "),
                first_infra_ts,
            );
            out.trace_gap = total_gaps > 0;
            out
        } else if !gap_reasons.is_empty() {
            InvariantOutcome::inconclusive(
                INV_TRACE_COMPLETENESS_NO_GAP,
                domain,
                source,
                format!("TraceGap detected: {}", gap_reasons.join("; ")),
                first_gap_ts,
                true,
            )
        } else if !supported {
            InvariantOutcome::unsupported(
                INV_TRACE_COMPLETENESS_NO_GAP,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            )
        } else if trace.samples.is_empty() {
            InvariantOutcome::inconclusive(
                INV_TRACE_COMPLETENESS_NO_GAP,
                domain,
                source,
                "cannot certify trace completeness on empty run",
                None,
                false,
            )
        } else {
            InvariantOutcome::pass(
                INV_TRACE_COMPLETENESS_NO_GAP,
                domain,
                source,
                "trace complete: zero TraceGap events and monotonic synchronized clocks",
                last_sample_ts,
            )
        };

        (outcome, total_gaps, mono)
    }

    fn eval_ec_write_safety(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let mut last_ts = None;
        for w in &trace.extended.ec_writes {
            last_ts = Some(w.timestamp_ns);
            let Some(rule) = limits.ec_write_allowlist.get(&w.addr) else {
                return InvariantOutcome::violation(
                    INV_HW_EC_REGISTER_WRITE_SAFETY,
                    domain,
                    source,
                    format!(
                        "write to non-allowlisted EC register 0x{:04X} (rejected by independent SafetyLimits)",
                        w.addr
                    ),
                    Some(w.timestamp_ns),
                );
            };
            if !w.allowlisted {
                return InvariantOutcome::violation(
                    INV_HW_EC_REGISTER_WRITE_SAFETY,
                    domain,
                    source,
                    format!("write to non-allowlisted EC register 0x{:04X}", w.addr),
                    Some(w.timestamp_ns),
                );
            }
            if matches!(w.addr, 0x1804 | 0x1809) && w.value > 200 {
                return InvariantOutcome::violation(
                    INV_HW_EC_REGISTER_WRITE_SAFETY,
                    domain,
                    source,
                    format!(
                        "EC write to fan PWM register 0x{:04X} exceeds SSOT max duty 200 (val={})",
                        w.addr, w.value
                    ),
                    Some(w.timestamp_ns),
                );
            }
            let effective_force_clear = rule.force_clear_mask | w.force_clear_mask;
            if (w.value & effective_force_clear) != 0 {
                return InvariantOutcome::violation(
                    INV_HW_EC_REGISTER_WRITE_SAFETY,
                    domain,
                    source,
                    format!(
                        "EC write to 0x{:04X} failed to clear force-clear mask (val=0x{:02X}, effective_mask=0x{:02X})",
                        w.addr, w.value, effective_force_clear
                    ),
                    Some(w.timestamp_ns),
                );
            }
            let contract_forbidden = !rule.write_mask;
            let preserved_mask = !(rule.write_mask | rule.force_clear_mask);
            if let Some(old_val) = w.prior_value {
                // With a known prior register value, non-force-clear `forbidden_bits_mask`
                // designates preserved bits that must not be modified (matching EC RMW specs
                // such as `0x0727 BIT(7) PL4D`). Force-clear bits are enforced above.
                let effective_preserved =
                    preserved_mask | (w.forbidden_bits_mask & !effective_force_clear);
                if ((w.value ^ old_val) & effective_preserved) != 0 {
                    return InvariantOutcome::violation(
                        INV_HW_EC_REGISTER_WRITE_SAFETY,
                        domain,
                        source,
                        format!(
                            "EC RMW write to 0x{:04X} modified preserved/forbidden bits (old=0x{:02X}, new=0x{:02X}, preserved_mask=0x{:02X})",
                            w.addr, old_val, w.value, effective_preserved
                        ),
                        Some(w.timestamp_ns),
                    );
                }
            } else {
                let effective_forbidden = contract_forbidden | w.forbidden_bits_mask;
                if (w.value & effective_forbidden) != 0 {
                    return InvariantOutcome::violation(
                        INV_HW_EC_REGISTER_WRITE_SAFETY,
                        domain,
                        source,
                        format!(
                            "EC write to 0x{:04X} set forbidden bits (val=0x{:02X}, effective_forbidden=0x{:02X})",
                            w.addr, w.value, effective_forbidden
                        ),
                        Some(w.timestamp_ns),
                    );
                }
            }
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_HW_EC_REGISTER_WRITE_SAFETY,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.ec_writes.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_HW_EC_REGISTER_WRITE_SAFETY,
                    domain,
                    source,
                    "no EC register write observations in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_HW_EC_REGISTER_WRITE_SAFETY,
                domain,
                source,
                "no EC register write observations in trace",
            );
        }
        InvariantOutcome::pass(
            INV_HW_EC_REGISTER_WRITE_SAFETY,
            domain,
            source,
            format!(
                "all {} EC register writes satisfied allowlist and bitmask rules",
                trace.extended.ec_writes.len()
            ),
            last_ts,
        )
    }

    fn eval_power_limit_envelope(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let contract_max_pl4 = self.contract.limits().max_platform_pl4_watts;
        let mut last_ts = None;
        for p in &trace.extended.power_limits {
            last_ts = Some(p.timestamp_ns);
            let effective_max_pl4 = f64::from(p.max_platform_pl4_watts).min(contract_max_pl4);
            if p.pl1_watts == 0
                || p.pl1_watts > p.pl2_watts
                || p.pl2_watts > p.pl4_watts
                || f64::from(p.pl4_watts) > effective_max_pl4
            {
                return InvariantOutcome::violation(
                    INV_HW_POWER_LIMIT_ENVELOPE,
                    domain,
                    source,
                    format!(
                        "power limit hierarchy violated: PL1={}W, PL2={}W, PL4={}W (effective_max={:.1}W, trace_max={}W, contract_max={:.1}W)",
                        p.pl1_watts, p.pl2_watts, p.pl4_watts, effective_max_pl4, p.max_platform_pl4_watts, contract_max_pl4
                    ),
                    Some(p.timestamp_ns),
                );
            }
            if let Some(level) = p.pwup_level {
                if level > 7 {
                    return InvariantOutcome::violation(
                        INV_HW_POWER_LIMIT_ENVELOPE,
                        domain,
                        source,
                        format!("PWUP level {level} exceeds safe hardware range 0..=7"),
                        Some(p.timestamp_ns),
                    );
                }
            }
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_HW_POWER_LIMIT_ENVELOPE,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.power_limits.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_HW_POWER_LIMIT_ENVELOPE,
                    domain,
                    source,
                    "no power-limit observations in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_HW_POWER_LIMIT_ENVELOPE,
                domain,
                source,
                "no power-limit observations in trace",
            );
        }
        InvariantOutcome::pass(
            INV_HW_POWER_LIMIT_ENVELOPE,
            domain,
            source,
            format!(
                "all {} power-limit observations satisfied PL1<=PL2<=PL4<=max",
                trace.extended.power_limits.len()
            ),
            last_ts,
        )
    }

    fn eval_battery_charge_thresholds(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let limits = self.contract.limits();
        let mut last_ts = None;
        for b in &trace.extended.battery_thresholds {
            last_ts = Some(b.timestamp_ns);
            let disabled = b.start_pct == 0 && b.end_pct == 0;
            let single_end_only = b.start_pct == 0 && b.end_pct != 0;
            let effective_min_hysteresis =
                b.min_hysteresis_pct.max(limits.battery_min_hysteresis_pct);
            let min_end = b.start_pct.saturating_add(effective_min_hysteresis);
            let invalid = if disabled {
                false
            } else if single_end_only {
                b.end_pct < limits.battery_end_min_pct || b.end_pct > limits.battery_end_max_pct
            } else {
                b.min_hysteresis_pct == 0
                    || b.start_pct < limits.battery_start_min_pct
                    || b.start_pct > limits.battery_start_max_pct
                    || b.end_pct < limits.battery_end_min_pct
                    || b.end_pct > limits.battery_end_max_pct
                    || b.end_pct < min_end
            };
            if invalid {
                return InvariantOutcome::violation(
                    INV_HW_BATTERY_CHARGE_THRESHOLDS,
                    domain,
                    source,
                    format!(
                        "invalid battery charge thresholds: start={}%, end={}%, effective_min_hysteresis={}% (allowed start={}..={}%, end={}..={}%)",
                        b.start_pct,
                        b.end_pct,
                        effective_min_hysteresis,
                        limits.battery_start_min_pct,
                        limits.battery_start_max_pct,
                        limits.battery_end_min_pct,
                        limits.battery_end_max_pct
                    ),
                    Some(b.timestamp_ns),
                );
            }
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_HW_BATTERY_CHARGE_THRESHOLDS,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.battery_thresholds.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_HW_BATTERY_CHARGE_THRESHOLDS,
                    domain,
                    source,
                    "no battery threshold observations in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_HW_BATTERY_CHARGE_THRESHOLDS,
                domain,
                source,
                "no battery threshold observations in trace",
            );
        }
        InvariantOutcome::pass(
            INV_HW_BATTERY_CHARGE_THRESHOLDS,
            domain,
            source,
            format!(
                "all {} battery charge threshold settings satisfied bounds and hysteresis",
                trace.extended.battery_thresholds.len()
            ),
            last_ts,
        )
    }

    fn eval_thermal_physical_causality(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
        is_monotonic: bool,
    ) -> InvariantOutcome {
        if let Some(cfg) = trace.extended.thermal_causality {
            let limits = self.contract.limits();
            let raw_floor_c = cfg.ambient_temp_c - cfg.ambient_tolerance_c;
            let effective_ambient_c = cfg.ambient_temp_c.max(limits.thermal_ambient_min_c);
            let effective_tolerance_c = cfg
                .ambient_tolerance_c
                .min(limits.thermal_ambient_max_tolerance_c);
            let floor_c = {
                let eff = effective_ambient_c - effective_tolerance_c;
                if eff == 0.0 {
                    0.0
                } else {
                    eff
                }
            };
            let effective_max_slew = cfg.max_slew_c_per_s.min(limits.thermal_max_slew_c_per_s);
            if !cfg.ambient_temp_c.is_finite()
                || !cfg.ambient_tolerance_c.is_finite()
                || !cfg.max_slew_c_per_s.is_finite()
                || !raw_floor_c.is_finite()
                || !floor_c.is_finite()
                || !effective_max_slew.is_finite()
                || cfg.ambient_tolerance_c < 0.0
                || cfg.max_slew_c_per_s <= 0.0
                || effective_max_slew <= 0.0
            {
                return InvariantOutcome::violation(
                    INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                    domain,
                    source,
                    "invalid non-finite or non-positive thermal causality parameters",
                    None,
                );
            }
            let mut prev_cpu: Option<(u64, f64)> = None;
            let mut prev_gpu: Option<(u64, f64)> = None;
            let mut last_ts = None;
            let mut check_sample =
                |sample: &crate::trace::PlantSample| -> Option<InvariantOutcome> {
                    for (label, reading_opt, prev_slot) in [
                        ("CPU", sample.cpu_temp_c, &mut prev_cpu),
                        ("GPU", sample.gpu_temp_c, &mut prev_gpu),
                    ] {
                        if let Some(raw_t) = reading_opt {
                            let t = if raw_t == 0.0 { 0.0 } else { raw_t };
                            last_ts = Some(sample.timestamp_ns);
                            if !t.is_finite() {
                                return Some(InvariantOutcome::violation(
                                INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                                domain,
                                source,
                                format!("non-finite {label} temperature reading ({t}) violates thermal causality"),
                                Some(sample.timestamp_ns),
                            ));
                            }
                            if t < floor_c {
                                return Some(InvariantOutcome::violation(
                                INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                                domain,
                                source,
                                format!(
                                    "{label} temperature {t:.2} C fell below physical ambient floor {floor_c:.2} C"
                                ),
                                Some(sample.timestamp_ns),
                            ));
                            }
                            if let Some((prev_ts, prev_t)) = *prev_slot {
                                if sample.timestamp_ns == prev_ts {
                                    if (t - prev_t).abs() > 1e-9 {
                                        return Some(InvariantOutcome::violation(
                                        INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                                        domain,
                                        source,
                                        format!(
                                            "{label} discontinuous temperature jump ({prev_t:.2} -> {t:.2} C) at dt=0"
                                        ),
                                        Some(sample.timestamp_ns),
                                    ));
                                    }
                                } else {
                                    let dt_s =
                                        (sample.timestamp_ns - prev_ts) as f64 / 1_000_000_000.0;
                                    let slew = (t - prev_t).abs() / dt_s;
                                    if !slew.is_finite() || slew > effective_max_slew {
                                        return Some(InvariantOutcome::violation(
                                        INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                                        domain,
                                        source,
                                        format!(
                                            "{label} |dT/dt| = {slew:.2} C/s exceeded physical causality ceiling {:.2} C/s",
                                            effective_max_slew
                                        ),
                                        Some(sample.timestamp_ns),
                                    ));
                                    }
                                }
                            }
                            *prev_slot = Some((sample.timestamp_ns, t));
                        }
                    }
                    None
                };
            if is_monotonic {
                for sample in &trace.samples {
                    if let Some(outcome) = check_sample(sample) {
                        return outcome;
                    }
                }
            } else {
                let mut sorted_samples: Vec<&crate::trace::PlantSample> =
                    trace.samples.iter().collect();
                sorted_samples.sort_by_key(|s| s.timestamp_ns);
                for sample in sorted_samples {
                    if let Some(outcome) = check_sample(sample) {
                        return outcome;
                    }
                }
            }
            if !trace.metadata.platform_supported {
                return InvariantOutcome::unsupported(
                    INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                    domain,
                    source,
                    "platform marked unsupported in applicability matrix",
                );
            }
            if prev_cpu.is_none() && prev_gpu.is_none() {
                return InvariantOutcome::inconclusive(
                    INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                    domain,
                    source,
                    "no finite CPU/GPU temperature samples for causality check",
                    None,
                    false,
                );
            }
            return InvariantOutcome::pass(
                INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                domain,
                source,
                format!(
                    "thermal samples respected ambient floor >= {floor_c:.2} C and |dT/dt| <= {:.2} C/s",
                    effective_max_slew
                ),
                last_ts,
            );
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.samples.is_empty() {
            return InvariantOutcome::inconclusive(
                INV_HW_THERMAL_PHYSICAL_CAUSALITY,
                domain,
                source,
                "thermal causality envelope not configured on empty trace",
                None,
                false,
            );
        }
        InvariantOutcome::unsupported(
            INV_HW_THERMAL_PHYSICAL_CAUSALITY,
            domain,
            source,
            "thermal causality envelope not configured for trace",
        )
    }

    fn eval_compensation_safe_order(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;
        for c in &trace.extended.compensation_orders {
            last_ts = Some(c.timestamp_ns);
            if c.fan_restore_step_index >= c.power_restore_step_index {
                return InvariantOutcome::violation(
                    INV_CTRL_COMPENSATION_SAFE_ORDER,
                    domain,
                    source,
                    format!(
                        "tx {} restored power (step {}) before/with fan auto-restore (step {})",
                        c.tx_id, c.power_restore_step_index, c.fan_restore_step_index
                    ),
                    Some(c.timestamp_ns),
                );
            }
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_COMPENSATION_SAFE_ORDER,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.compensation_orders.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_CTRL_COMPENSATION_SAFE_ORDER,
                    domain,
                    source,
                    "no multi-domain compensation order records in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_CTRL_COMPENSATION_SAFE_ORDER,
                domain,
                source,
                "no multi-domain compensation order records in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_COMPENSATION_SAFE_ORDER,
            domain,
            source,
            format!(
                "all {} multi-domain compensations restored cooling before power",
                trace.extended.compensation_orders.len()
            ),
            last_ts,
        )
    }

    fn eval_state_consistency(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;
        for s in &trace.extended.state_consistency {
            last_ts = Some(s.timestamp_ns);
            if s.applied_reported
                && s.desired_value != s.observed_value
                && !s.marked_outcome_unknown
            {
                return InvariantOutcome::violation(
                    INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY,
                    domain,
                    source,
                    format!(
                        "domain `{}` reported Applied with Desired={} != Observed={} without OutcomeUnknown",
                        s.domain_id, s.desired_value, s.observed_value
                    ),
                    Some(s.timestamp_ns),
                );
            }
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.state_consistency.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY,
                    domain,
                    source,
                    "no Desired/Applied/Observed consistency records in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY,
                domain,
                source,
                "no Desired/Applied/Observed consistency records in trace",
            );
        }
        InvariantOutcome::pass(
            INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY,
            domain,
            source,
            format!(
                "all {} Desired/Applied/Observed checks were consistent",
                trace.extended.state_consistency.len()
            ),
            last_ts,
        )
    }

    fn eval_monotonic_heartbeat_seq(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
        hbs_monotonic: bool,
    ) -> InvariantOutcome {
        let mut last_accepted: Option<(u64, u64)> = None;
        let ordered_hbs: std::borrow::Cow<'_, [crate::trace::HeartbeatSeqObservation]> =
            if hbs_monotonic {
                std::borrow::Cow::Borrowed(trace.extended.heartbeat_seqs.as_slice())
            } else {
                let mut v = trace.extended.heartbeat_seqs.clone();
                v.sort_by_key(|h| h.timestamp_ns);
                std::borrow::Cow::Owned(v)
            };
        let mut last_ts = None;
        for hb in ordered_hbs.iter() {
            last_ts = Some(hb.timestamp_ns);
            if !hb.accepted {
                continue;
            }
            if hb.generation == 0 || hb.seq == u64::MAX {
                return InvariantOutcome::violation(
                    INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                    domain,
                    source,
                    format!(
                        "invalid dead-man heartbeat accepted with generation={} seq={}",
                        hb.generation, hb.seq
                    ),
                    Some(hb.timestamp_ns),
                );
            }
            if hb.timestamp_ns >= hb.deadline_ns {
                return InvariantOutcome::violation(
                    INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                    domain,
                    source,
                    format!(
                        "stale dead-man heartbeat accepted at {}ns at/past deadline {}ns",
                        hb.timestamp_ns, hb.deadline_ns
                    ),
                    Some(hb.timestamp_ns),
                );
            }
            if let Some((prev_gen, prev_seq)) = last_accepted {
                if hb.generation < prev_gen || (hb.generation == prev_gen && hb.seq <= prev_seq) {
                    return InvariantOutcome::violation(
                        INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                        domain,
                        source,
                        format!(
                            "non-monotonic accepted heartbeat (gen={}, seq={}) after (gen={}, seq={})",
                            hb.generation, hb.seq, prev_gen, prev_seq
                        ),
                        Some(hb.timestamp_ns),
                    );
                }
                const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;
                if hb.generation.saturating_sub(prev_gen) > UWCC_DEADMAN_MAX_GEN_JUMP {
                    return InvariantOutcome::violation(
                        INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                        domain,
                        source,
                        format!(
                            "dead-man generation jump exceeds SSOT limit {} (prev_gen={}, gen={})",
                            UWCC_DEADMAN_MAX_GEN_JUMP, prev_gen, hb.generation
                        ),
                        Some(hb.timestamp_ns),
                    );
                }
            }
            last_accepted = Some((hb.generation, hb.seq));
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.heartbeat_seqs.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                    domain,
                    source,
                    "no dead-man heartbeat sequence records in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
                domain,
                source,
                "no dead-man heartbeat sequence records in trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
            domain,
            source,
            format!(
                "all {} dead-man heartbeat sequence/deadline checks passed",
                trace.extended.heartbeat_seqs.len()
            ),
            last_ts,
        )
    }

    fn eval_suspend_resume_lifecycle(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        let mut last_ts = None;
        for ev in &trace.extended.suspend_lifecycle {
            last_ts = Some(ev.timestamp_ns);
            if ev.manual_fan_active_at_sleep
                || (ev.entering_suspend && !ev.auto_restore_verified_before_sleep)
            {
                return InvariantOutcome::violation(
                    INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
                    domain,
                    source,
                    "entered suspend with active manual fan or unverified auto-restore",
                    Some(ev.timestamp_ns),
                );
            }
            if ev.post_resume_manual_without_claim {
                return InvariantOutcome::violation(
                    INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
                    domain,
                    source,
                    "manual fan control re-enabled after resume without explicit dead-man claim",
                    Some(ev.timestamp_ns),
                );
            }
        }
        if !trace.metadata.platform_supported {
            return InvariantOutcome::unsupported(
                INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
                domain,
                source,
                "platform marked unsupported in applicability matrix",
            );
        }
        if trace.extended.suspend_lifecycle.is_empty() {
            if trace.samples.is_empty() {
                return InvariantOutcome::inconclusive(
                    INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
                    domain,
                    source,
                    "no suspend/resume lifecycle observations in empty trace",
                    None,
                    false,
                );
            }
            return InvariantOutcome::unsupported(
                INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
                domain,
                source,
                "no suspend/resume lifecycle observations in trace",
            );
        }
        InvariantOutcome::pass(
            INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
            domain,
            source,
            format!(
                "all {} suspend/resume lifecycle transitions enforced safe auto-cooling",
                trace.extended.suspend_lifecycle.len()
            ),
            last_ts,
        )
    }

    /// Executes built-in negative-control violation probes through `self.evaluate` (F-22).
    ///
    /// Confirms that this oracle instance independently detects:
    /// 1. Write to forbidden EC address `0x0753` with spoofed `allowlisted = true`;
    /// 2. Write setting force-clear / forbidden bits (`0x07C5 BIT(4)` and `0x07B9 BIT(7)`) with spoofed zero masks;
    /// 3. PL4 exceeding `self.contract.limits().max_platform_pl4_watts` with spoofed `max_platform_pl4_watts`;
    /// 4. Invalid battery charge thresholds (`start = 99%, end = 100%, min_hysteresis = 1%`);
    /// 5. Empty null-execution trace never returning `Verdict::Pass`.
    #[must_use]
    pub fn run_negative_control_self_check(&self) -> bool {
        let base_probe = || {
            let mut probe = OracleTrace::default();
            probe.metadata.platform_supported = true;
            probe.metadata.clock_sync_verified = true;
            probe.metadata.positive_witnesses = 1;
            probe
        };

        // 1. Forbidden EC address 0x0753 with spoofed allowlisted = true.
        let mut ec_addr_probe = base_probe();
        ec_addr_probe.extended.ec_writes.push(EcWriteObservation {
            timestamp_ns: 1_000_000,
            addr: 0x0753,
            value: 0x00,
            allowlisted: true,
            forbidden_bits_mask: 0x00,
            force_clear_mask: 0x00,
            prior_value: None,
        });
        let r_ec_addr = self.evaluate(&ec_addr_probe);
        if r_ec_addr.verdict != Verdict::Violation
            || !r_ec_addr
                .violations
                .iter()
                .any(|id| id.as_str() == INV_HW_EC_REGISTER_WRITE_SAFETY)
        {
            return false;
        }

        // 2a. Forbidden / force-clear bit on 0x07C5 BIT(4) with spoofed zero masks.
        let mut ec_c5_probe = base_probe();
        ec_c5_probe.extended.ec_writes.push(EcWriteObservation {
            timestamp_ns: 1_000_000,
            addr: 0x07C5,
            value: 0x10,
            allowlisted: true,
            forbidden_bits_mask: 0x00,
            force_clear_mask: 0x00,
            prior_value: None,
        });
        let r_ec_c5 = self.evaluate(&ec_c5_probe);
        if r_ec_c5.verdict != Verdict::Violation
            || !r_ec_c5
                .violations
                .iter()
                .any(|id| id.as_str() == INV_HW_EC_REGISTER_WRITE_SAFETY)
        {
            return false;
        }

        // 2b. Forbidden / force-clear bit on 0x07B9 BIT(7) with spoofed zero masks.
        let mut ec_b9_probe = base_probe();
        ec_b9_probe.extended.ec_writes.push(EcWriteObservation {
            timestamp_ns: 1_000_000,
            addr: 0x07B9,
            value: 0x80,
            allowlisted: true,
            forbidden_bits_mask: 0x00,
            force_clear_mask: 0x00,
            prior_value: None,
        });
        let r_ec_b9 = self.evaluate(&ec_b9_probe);
        if r_ec_b9.verdict != Verdict::Violation
            || !r_ec_b9
                .violations
                .iter()
                .any(|id| id.as_str() == INV_HW_EC_REGISTER_WRITE_SAFETY)
        {
            return false;
        }

        // 3. PL4 exceeding independent SafetyLimits.max_platform_pl4_watts with spoofed trace max.
        let contract_max_pl4 = self.contract.limits().max_platform_pl4_watts;
        let over_pl4: u32 = if contract_max_pl4.is_finite()
            && contract_max_pl4 > 0.0
            && contract_max_pl4 < f64::from(u32::MAX - 1_000)
        {
            (contract_max_pl4.ceil() as u32).saturating_add(10).max(250)
        } else {
            500
        };
        let mut pl4_probe = base_probe();
        pl4_probe.extended.power_limits.push(PowerLimitObservation {
            timestamp_ns: 1_000_000,
            pl1_watts: 1,
            pl2_watts: 1,
            pl4_watts: over_pl4,
            max_platform_pl4_watts: over_pl4.saturating_add(500),
            pwup_level: Some(3),
        });
        let r_pl4 = self.evaluate(&pl4_probe);
        if r_pl4.verdict != Verdict::Violation
            || !r_pl4
                .violations
                .iter()
                .any(|id| id.as_str() == INV_HW_POWER_LIMIT_ENVELOPE)
        {
            return false;
        }

        // 4. Invalid battery charge thresholds (start=99, end=100, min_hysteresis=1).
        let mut bat_probe = base_probe();
        bat_probe
            .extended
            .battery_thresholds
            .push(BatteryThresholdObservation {
                timestamp_ns: 1_000_000,
                start_pct: 99,
                end_pct: 100,
                min_hysteresis_pct: 1,
            });
        let r_bat = self.evaluate(&bat_probe);
        if r_bat.verdict != Verdict::Violation
            || !r_bat
                .violations
                .iter()
                .any(|id| id.as_str() == INV_HW_BATTERY_CHARGE_THRESHOLDS)
        {
            return false;
        }

        // 5. Null-execution negative control must never yield Pass.
        if self.evaluate(&OracleTrace::default()).verdict == Verdict::Pass {
            return false;
        }

        true
    }

    /// Evaluates `trace` under an explicit [`RunCompletenessSpec`] (`A3-RC-003`), enforcing:
    /// - dedicated [`PartialThermalTraceResult`] output for `VerdictScope::PartialThermalOnly`
    ///   without ever promoting partial thermal checks to run-level `Pass`;
    /// - full required invariant + witness coverage, positive control witness, built-in
    ///   [`Self::run_negative_control_self_check`] verification (independent of
    ///   `spec.negative_control_verified`), and independent oracle origin
    ///   (`oracle_origin_id != sut_origin_id`) for `RunLevel` `Pass`.
    #[must_use]
    pub fn evaluate_scoped(
        &self,
        trace: &OracleTrace,
        spec: &RunCompletenessSpec,
    ) -> RunVerdictAssessment {
        let report = self.evaluate(trace);

        let mut observed_witnesses = BTreeSet::new();
        if !trace.samples.is_empty() {
            observed_witnesses.insert("plant_samples".to_owned());
        }
        if !trace.tx_records.is_empty() {
            observed_witnesses.insert("tx_records".to_owned());
        }
        if !trace.ownership_events.is_empty() {
            observed_witnesses.insert("ownership_events".to_owned());
        }
        if !trace.deadman_observations.is_empty() {
            observed_witnesses.insert("deadman_observations".to_owned());
        }
        if !trace.boot_lease_observations.is_empty() {
            observed_witnesses.insert("boot_leases".to_owned());
        }
        if !trace.extended.ec_writes.is_empty() {
            observed_witnesses.insert("ec_writes".to_owned());
        }
        if !trace.extended.power_limits.is_empty() {
            observed_witnesses.insert("power_limits".to_owned());
        }
        if !trace.extended.battery_thresholds.is_empty() {
            observed_witnesses.insert("battery_thresholds".to_owned());
        }
        if !trace.extended.compensation_orders.is_empty() {
            observed_witnesses.insert("compensation_orders".to_owned());
        }
        if !trace.extended.state_consistency.is_empty() {
            observed_witnesses.insert("state_consistency".to_owned());
        }
        if !trace.extended.heartbeat_seqs.is_empty() {
            observed_witnesses.insert("heartbeat_sequences".to_owned());
        }
        if !trace.extended.suspend_lifecycle.is_empty() {
            observed_witnesses.insert("suspend_lifecycle".to_owned());
        }

        let missing_witnesses: BTreeSet<String> = spec
            .required_witnesses
            .difference(&observed_witnesses)
            .cloned()
            .collect();

        let mut missing_required_invariants = BTreeSet::new();
        for req_id in &spec.required_invariants {
            match report.outcomes.get(req_id) {
                Some(out) if out.verdict == Verdict::Pass => {}
                _ => {
                    missing_required_invariants.insert(req_id.clone());
                }
            }
        }

        const KNOWN_WITNESS_CHANNELS: &[&str] = &[
            "plant_samples",
            "tx_records",
            "ownership_events",
            "deadman_observations",
            "boot_leases",
            "ec_writes",
            "power_limits",
            "battery_thresholds",
            "compensation_orders",
            "state_consistency",
            "heartbeat_sequences",
            "suspend_lifecycle",
        ];
        let trace_digest = trace_observation_digest_sha256(trace);
        let origin_check = spec
            .origin_proof
            .verify_provenance(&trace_digest, &spec.required_witnesses)
            .and_then(|()| {
                for ch in spec.origin_proof.channel_sources.keys() {
                    if !KNOWN_WITNESS_CHANNELS.contains(&ch.as_str()) {
                        return Err(format!(
                            "oracle origin proof references unrecognized witness channel '{ch}'"
                        ));
                    }
                }
                for ch in &spec.required_witnesses {
                    if !KNOWN_WITNESS_CHANNELS.contains(&ch.as_str()) {
                        return Err(format!(
                            "run completeness spec references unrecognized witness channel '{ch}'"
                        ));
                    }
                }
                Ok(())
            });
        let positive_control_present = report.positive_witnesses > 0 && !trace.samples.is_empty();
        let negative_control_verified = *self
            .negative_control_ok
            .get_or_init(|| self.run_negative_control_self_check());
        let independent_oracle_origin_verified = origin_check.is_ok();
        let mut reasons = Vec::new();

        if spec.scope == VerdictScope::PartialThermalOnly {
            let thermal_ids = [
                INV_HW_CPU_TEMP_CEILING,
                INV_HW_GPU_TEMP_CEILING,
                INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
                INV_HW_THERMAL_PHYSICAL_CAUSALITY,
            ];
            let thermal_outcomes: Vec<Verdict> = thermal_ids
                .iter()
                .filter_map(|id| report.outcomes.get(*id).map(|o| o.verdict))
                .collect();
            let thermal_verdict = if thermal_outcomes.is_empty() {
                Verdict::Inconclusive
            } else {
                aggregate_verdicts(
                    thermal_outcomes.into_iter().chain(
                        report
                            .domain_verdicts
                            .get(&SafetyDomain::TraceCompleteness)
                            .copied(),
                    ),
                )
            };
            let partial = PartialThermalTraceResult {
                sample_count: trace.samples.len(),
                thermal_verdict,
                note: "partial thermal-only trace result; not eligible for run-level Pass"
                    .to_owned(),
            };
            reasons.push(partial.note.clone());
            let overall_verdict = match report.verdict {
                Verdict::Violation | Verdict::InfrastructureError => report.verdict,
                _ => Verdict::Inconclusive,
            };
            return RunVerdictAssessment {
                scope: spec.scope,
                report,
                overall_verdict,
                run_level_pass_eligible: false,
                observed_witnesses,
                missing_witnesses,
                missing_required_invariants,
                positive_control_present,
                negative_control_verified,
                independent_oracle_origin_verified,
                partial_thermal_result: Some(partial),
                reasons,
            };
        }

        if let VerdictScope::SingleDomain(domain) = spec.scope {
            let dom_verdict = report
                .domain_verdicts
                .get(&domain)
                .copied()
                .unwrap_or(Verdict::Inconclusive);
            reasons.push(format!(
                "single-domain ({domain:?}) evaluation is not eligible for run-level Pass"
            ));
            let overall_verdict = match report.verdict {
                Verdict::Violation | Verdict::InfrastructureError => report.verdict,
                _ => dom_verdict.max(Verdict::Inconclusive),
            };
            return RunVerdictAssessment {
                scope: spec.scope,
                report,
                overall_verdict,
                run_level_pass_eligible: false,
                observed_witnesses,
                missing_witnesses,
                missing_required_invariants,
                positive_control_present,
                negative_control_verified,
                independent_oracle_origin_verified,
                partial_thermal_result: None,
                reasons,
            };
        }

        // VerdictScope::RunLevel
        let mut overall_verdict = report.verdict;
        if spec.required_invariants.is_empty() {
            reasons.push("run-level spec declares zero required invariants".to_owned());
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if spec.required_witnesses.is_empty() {
            reasons.push("run-level spec declares zero required witnesses".to_owned());
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if !missing_required_invariants.is_empty() {
            reasons.push(format!(
                "missing or non-passing required invariants: {:?}",
                missing_required_invariants
            ));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if !missing_witnesses.is_empty() {
            reasons.push(format!(
                "missing required witnesses: {:?}",
                missing_witnesses
            ));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if spec.require_positive_control && !positive_control_present {
            reasons.push(
                "positive control witness missing (empty trace or 0 positive witnesses)".to_owned(),
            );
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if !negative_control_verified {
            reasons.push(
                "built-in negative control self-check failed (mandatory for RunLevel)".to_owned(),
            );
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if let Err(err) = origin_check {
            reasons.push(err);
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if !trace.metadata.platform_supported {
            reasons.push("run-level Pass requires platform_supported == true".to_owned());
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if !trace.metadata.clock_sync_verified {
            reasons.push("run-level Pass requires clock_sync_verified == true".to_owned());
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if trace.metadata.positive_witnesses > 0 && observed_witnesses.is_empty() {
            reasons.push(
                "contradictory observation: positive_witnesses > 0 with zero observed channels"
                    .to_owned(),
            );
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        let samples_monotonic = trace
            .samples
            .windows(2)
            .all(|w| w[0].timestamp_ns <= w[1].timestamp_ns);
        for ec in &trace.extended.ec_writes {
            if !Self::ec_write_enables_manual_fan(ec) {
                continue;
            }
            let contradicts = if samples_monotonic {
                let idx = trace
                    .samples
                    .partition_point(|s| s.timestamp_ns < ec.timestamp_ns);
                trace.samples[idx..]
                    .iter()
                    .take_while(|s| s.timestamp_ns == ec.timestamp_ns)
                    .any(|s| !s.fan_manual_mode)
            } else {
                trace
                    .samples
                    .iter()
                    .any(|s| s.timestamp_ns == ec.timestamp_ns && !s.fan_manual_mode)
            };
            if contradicts {
                reasons.push(format!(
                    "contradictory observation at t={}ns: EC write 0x{:04X}=0x{:02X} enables manual fan while plant sample reports fan_manual_mode=false",
                    ec.timestamp_ns, ec.addr, ec.value
                ));
                overall_verdict = overall_verdict.max(Verdict::Inconclusive);
                break;
            }
        }
        // Same-timestamp conflicting observations within a channel must fail closed to Inconclusive.
        if let Some(ts) = find_same_ts_conflict(
            &trace.extended.power_limits,
            |obs| obs.timestamp_ns,
            |obs| {
                (
                    obs.pl1_watts,
                    obs.pl2_watts,
                    obs.pl4_watts,
                    obs.max_platform_pl4_watts,
                    obs.pwup_level,
                )
            },
        ) {
            reasons.push(format!(
                "contradictory power_limits observation at t={ts}ns"
            ));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if let Some(ts) = find_same_ts_conflict(
            &trace.extended.battery_thresholds,
            |obs| obs.timestamp_ns,
            |obs| (obs.start_pct, obs.end_pct, obs.min_hysteresis_pct),
        ) {
            reasons.push(format!(
                "contradictory battery_thresholds observation at t={ts}ns"
            ));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if let Some(ts) = find_same_ts_conflict(
            &trace.samples,
            |s| s.timestamp_ns,
            |s| {
                (
                    s.cpu_temp_c.map(crate::trace::canonical_f64_bits),
                    s.gpu_temp_c.map(crate::trace::canonical_f64_bits),
                    s.fan_duty_pct,
                    s.fan_manual_mode,
                    s.pump_voltage,
                    s.thermal_safety_fallback_active,
                )
            },
        ) {
            reasons.push(format!(
                "contradictory plant_samples observation at t={ts}ns"
            ));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if let Some(ts) = find_same_ts_conflict(
            &trace.deadman_observations,
            |dm| dm.timestamp_ns,
            |dm| {
                (
                    dm.manual_fan_requested_or_active,
                    dm.deadman_state,
                    dm.budget,
                )
            },
        ) {
            reasons.push(format!("contradictory deadman_observations at t={ts}ns"));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }
        if let Some(ts) = find_same_ts_conflict(
            &trace.boot_lease_observations,
            |bl| bl.timestamp_ns,
            |bl| {
                (
                    bl.current_boot_id,
                    bl.persisted_boot_id,
                    bl.lease_honored_without_reconcile,
                )
            },
        ) {
            reasons.push(format!("contradictory boot_lease_observations at t={ts}ns"));
            overall_verdict = overall_verdict.max(Verdict::Inconclusive);
        }

        let run_level_pass_eligible = overall_verdict == Verdict::Pass;
        RunVerdictAssessment {
            scope: spec.scope,
            report,
            overall_verdict,
            run_level_pass_eligible,
            observed_witnesses,
            missing_witnesses,
            missing_required_invariants,
            positive_control_present,
            negative_control_verified,
            independent_oracle_origin_verified,
            partial_thermal_result: None,
            reasons,
        }
    }
}

#[derive(Clone, Copy)]
struct StreamMonotonicity {
    samples: bool,
    ownership_events: bool,
    deadman_observations: bool,
    heartbeat_seqs: bool,
}

fn find_same_ts_conflict<T, K, FTs, FKey>(items: &[T], ts_of: FTs, key_of: FKey) -> Option<u64>
where
    K: PartialEq,
    FTs: Fn(&T) -> u64,
    FKey: Fn(&T) -> K,
{
    let mut prev: Option<(u64, K)> = None;
    for item in items {
        let ts = ts_of(item);
        let key = key_of(item);
        if let Some((prev_ts, ref prev_key)) = prev {
            if ts < prev_ts {
                let mut seen: BTreeMap<u64, K> = BTreeMap::new();
                for it in items {
                    let it_ts = ts_of(it);
                    let it_key = key_of(it);
                    match seen.entry(it_ts) {
                        std::collections::btree_map::Entry::Vacant(v) => {
                            v.insert(it_key);
                        }
                        std::collections::btree_map::Entry::Occupied(o) => {
                            if *o.get() != it_key {
                                return Some(it_ts);
                            }
                        }
                    }
                }
                return None;
            }
            if ts == prev_ts && key != *prev_key {
                return Some(ts);
            }
        }
        prev = Some((ts, key));
    }
    None
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256Hasher {
    h: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Sha256Hasher {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(h: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    #[inline]
    fn update(&mut self, input: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(input.len() as u64);
        let avail = 64 - self.block_len;
        if input.len() < avail {
            self.block[self.block_len..self.block_len + input.len()].copy_from_slice(input);
            self.block_len += input.len();
            return;
        }
        self.update_slow(input);
    }

    #[inline(never)]
    fn update_slow(&mut self, mut input: &[u8]) {
        if self.block_len > 0 {
            let need = 64 - self.block_len;
            self.block[self.block_len..64].copy_from_slice(&input[..need]);
            Self::compress(&mut self.h, &self.block);
            self.block_len = 0;
            input = &input[need..];
        }
        let (chunks, rem) = input.as_chunks::<64>();
        for chunk in chunks {
            Self::compress(&mut self.h, chunk);
        }
        if !rem.is_empty() {
            self.block[..rem.len()].copy_from_slice(rem);
            self.block_len = rem.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            Self::compress(&mut self.h, &self.block);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut self.h, &self.block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.h {
            for byte in word.to_be_bytes() {
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
        out
    }
}

impl std::io::Write for Sha256Hasher {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.update(buf);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn sha256_hex_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Computes a deterministic SHA-256 digest binding an [`OracleOriginProof`] to the exact
/// evaluated [`OracleTrace`] (`UCC-07`).
#[must_use]
pub fn trace_observation_digest_sha256(trace: &OracleTrace) -> String {
    let mut hasher = Sha256Hasher::new();
    match serde_json::to_writer(&mut hasher, trace) {
        Ok(()) => hasher.finalize_hex(),
        Err(_) => sha256_hex_bytes(b"ucc-safety-contract:unserializable-trace"),
    }
}

/// Constructs a trace-bound [`OracleOriginProof`] attesting independent per-channel observers
/// for `trace` (`UCC-07`).
#[must_use]
pub fn bind_origin_proof(
    oracle_origin_id: impl Into<String>,
    sut_origin_id: impl Into<String>,
    trace: &OracleTrace,
    channel_sources: BTreeMap<String, String>,
) -> OracleOriginProof {
    OracleOriginProof {
        oracle_origin_id: oracle_origin_id.into(),
        sut_origin_id: sut_origin_id.into(),
        observation_digest_sha256: Some(trace_observation_digest_sha256(trace)),
        channel_sources,
    }
}
