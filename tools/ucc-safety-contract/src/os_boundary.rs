// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave B OS-boundary and Tier-2 software thermal policy evaluators for [`FourWayOracle`].

use crate::catalog::{
    INV_DBUS_NO_AUTO_ACTIVATION, INV_DBUS_RELEASE_AFTER_TEARDOWN, INV_GPU_D3COLD_ACTIVE_ONLY,
    INV_GPU_D3COLD_DROP_SAFE, INV_GPU_D3COLD_EPOCH_FENCE, INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
    INV_SLEEP_NONBLOCKING_HOOK, INV_SLEEP_NO_REQUIRED_BY, INV_SLEEP_ORDERED_TEARDOWN,
    SAFE_HW_003_SW_POLICY_CRITICAL_DUTY_PCT, SAFE_HW_003_SW_POLICY_CRITICAL_TEMP_C,
    SAFE_HW_003_SW_POLICY_EMERGENCY_DUTY_PCT, SAFE_HW_003_SW_POLICY_EMERGENCY_TEMP_C,
};
use crate::oracle::FourWayOracle;
use crate::source::{SafetyDomain, SafetySource};
use crate::trace::OracleTrace;
use crate::verdict::InvariantOutcome;

fn empty_outcome(
    id: &'static str,
    trace: &OracleTrace,
    domain: SafetyDomain,
    source: SafetySource,
    ok_msg: &'static str,
) -> InvariantOutcome {
    if !trace.metadata.platform_supported {
        return InvariantOutcome::unsupported(
            id,
            domain,
            source,
            "platform marked unsupported in applicability matrix",
        );
    }
    if trace.samples.is_empty() {
        return InvariantOutcome::inconclusive(
            id,
            domain,
            source,
            "no OS-boundary observations in empty trace",
            None,
            false,
        );
    }
    InvariantOutcome::pass(id, domain, source, ok_msg, None)
}

impl FourWayOracle {
    /// Evaluates Tier-2 `SAFE-HW-003` software policy override (`ThermalSafetyPolicy::DEFAULT`):
    /// `>= 80%` duty at `>= 80 C` and `100%` duty at `>= 90 C` during manual fan mode.
    #[must_use]
    pub fn evaluate_sw_policy_fan_override(&self, trace: &OracleTrace) -> InvariantOutcome {
        let domain = SafetyDomain::HardwarePlant;
        let source = SafetySource::PhysicalLimit;
        let mut last_ts = None;
        for sample in &trace.samples {
            last_ts = Some(sample.timestamp_ns);
            if !sample.fan_manual_mode {
                continue;
            }
            let Some(duty) = sample.fan_duty_pct else {
                continue;
            };
            let hottest = [sample.cpu_temp_c, sample.gpu_temp_c]
                .into_iter()
                .flatten()
                .filter(|t| t.is_finite())
                .fold(f64::NEG_INFINITY, f64::max);
            if hottest >= f64::from(SAFE_HW_003_SW_POLICY_EMERGENCY_TEMP_C)
                && duty < SAFE_HW_003_SW_POLICY_EMERGENCY_DUTY_PCT
            {
                return InvariantOutcome::violation(
                    INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                    domain,
                    source,
                    format!(
                        "SW policy override violated: manual fan duty {duty}% < {}% at {hottest:.1} C (>= {} C)",
                        SAFE_HW_003_SW_POLICY_EMERGENCY_DUTY_PCT,
                        SAFE_HW_003_SW_POLICY_EMERGENCY_TEMP_C
                    ),
                    Some(sample.timestamp_ns),
                );
            }
            if hottest >= f64::from(SAFE_HW_003_SW_POLICY_CRITICAL_TEMP_C)
                && duty < SAFE_HW_003_SW_POLICY_CRITICAL_DUTY_PCT
            {
                return InvariantOutcome::violation(
                    INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
                    domain,
                    source,
                    format!(
                        "SW policy override violated: manual fan duty {duty}% < {}% at {hottest:.1} C (>= {} C)",
                        SAFE_HW_003_SW_POLICY_CRITICAL_DUTY_PCT,
                        SAFE_HW_003_SW_POLICY_CRITICAL_TEMP_C
                    ),
                    Some(sample.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
            domain,
            source,
            "all manual fan samples satisfied SAFE-HW-003 software policy override tier",
            last_ts,
        )
    }

    pub(crate) fn eval_sleep_no_required_by(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.sleep_hooks.is_empty() {
            return empty_outcome(
                INV_SLEEP_NO_REQUIRED_BY,
                trace,
                domain,
                source,
                "sleep hook dependency uses WantedBy=sleep.target (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.sleep_hooks {
            last_ts = Some(ev.timestamp_ns);
            if ev.uses_required_by_sleep_target {
                return InvariantOutcome::violation(
                    INV_SLEEP_NO_REQUIRED_BY,
                    domain,
                    source,
                    "sleep hook declared RequiredBy=sleep.target instead of WantedBy=sleep.target",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_SLEEP_NO_REQUIRED_BY,
            domain,
            source,
            "sleep hook dependency uses WantedBy=sleep.target",
            last_ts,
        )
    }

    pub(crate) fn eval_sleep_nonblocking_hook(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.sleep_hooks.is_empty() {
            return empty_outcome(
                INV_SLEEP_NONBLOCKING_HOOK,
                trace,
                domain,
                source,
                "sleep hook systemctl start/restart uses --no-block (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.sleep_hooks {
            last_ts = Some(ev.timestamp_ns);
            if !ev.systemctl_start_nonblocking {
                return InvariantOutcome::violation(
                    INV_SLEEP_NONBLOCKING_HOOK,
                    domain,
                    source,
                    "sleep hook invoked systemctl start/restart without --no-block",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_SLEEP_NONBLOCKING_HOOK,
            domain,
            source,
            "sleep hook systemctl start/restart uses --no-block",
            last_ts,
        )
    }

    pub(crate) fn eval_sleep_ordered_teardown(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.sleep_hooks.is_empty() {
            return empty_outcome(
                INV_SLEEP_ORDERED_TEARDOWN,
                trace,
                domain,
                source,
                "BLE teardown ordered within graceful budget (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.sleep_hooks {
            last_ts = Some(ev.timestamp_ns);
            if !ev.ble_teardown_ordered || !ev.ble_teardown_within_budget {
                return InvariantOutcome::violation(
                    INV_SLEEP_ORDERED_TEARDOWN,
                    domain,
                    source,
                    "BLE teardown violated fan_off -> pump_off -> disconnect ordering or exceeded graceful budget",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_SLEEP_ORDERED_TEARDOWN,
            domain,
            source,
            "BLE teardown ordered within graceful budget",
            last_ts,
        )
    }

    pub(crate) fn eval_dbus_no_auto_activation(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.dbus_activations.is_empty() {
            return empty_outcome(
                INV_DBUS_NO_AUTO_ACTIVATION,
                trace,
                domain,
                source,
                "zero D-Bus daemon auto-activations observed",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.dbus_activations {
            last_ts = Some(ev.timestamp_ns);
            if ev.client_auto_activated_daemon {
                return InvariantOutcome::violation(
                    INV_DBUS_NO_AUTO_ACTIVATION,
                    domain,
                    source,
                    "D-Bus client auto-activated stopped privileged daemon",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_DBUS_NO_AUTO_ACTIVATION,
            domain,
            source,
            "zero D-Bus daemon auto-activations observed",
            last_ts,
        )
    }

    pub(crate) fn eval_dbus_release_after_teardown(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.dbus_activations.is_empty() {
            return empty_outcome(
                INV_DBUS_RELEASE_AFTER_TEARDOWN,
                trace,
                domain,
                source,
                "D-Bus bus name released strictly after teardown (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.dbus_activations {
            last_ts = Some(ev.timestamp_ns);
            if ev.bus_name_released_before_teardown {
                return InvariantOutcome::violation(
                    INV_DBUS_RELEASE_AFTER_TEARDOWN,
                    domain,
                    source,
                    "com.uniwill.uccd released before hardware teardown completed",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_DBUS_RELEASE_AFTER_TEARDOWN,
            domain,
            source,
            "D-Bus bus name released strictly after teardown",
            last_ts,
        )
    }

    pub(crate) fn eval_gpu_d3cold_active_only(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.gpu_d3cold.is_empty() {
            return empty_outcome(
                INV_GPU_D3COLD_ACTIVE_ONLY,
                trace,
                domain,
                source,
                "D3cold guard accepted Active status only (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.gpu_d3cold {
            last_ts = Some(ev.timestamp_ns);
            if ev.treated_unsupported_as_awake {
                return InvariantOutcome::violation(
                    INV_GPU_D3COLD_ACTIVE_ONLY,
                    domain,
                    source,
                    "GpuRuntimeStatus::Unsupported treated as awake (ADR-04 violation)",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_GPU_D3COLD_ACTIVE_ONLY,
            domain,
            source,
            "D3cold guard accepted Active status only",
            last_ts,
        )
    }

    pub(crate) fn eval_gpu_d3cold_drop_safe(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.gpu_d3cold.is_empty() {
            return empty_outcome(
                INV_GPU_D3COLD_DROP_SAFE,
                trace,
                domain,
                source,
                "NVML drop/reset respected D3cold and shutdown fence (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.gpu_d3cold {
            last_ts = Some(ev.timestamp_ns);
            if ev.shutdown_called_while_asleep_or_fenced {
                return InvariantOutcome::violation(
                    INV_GPU_D3COLD_DROP_SAFE,
                    domain,
                    source,
                    "nvmlShutdown/nvapi unload called while dGPU asleep or shutdown-fenced",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_GPU_D3COLD_DROP_SAFE,
            domain,
            source,
            "NVML drop/reset respected D3cold and shutdown fence",
            last_ts,
        )
    }

    pub(crate) fn eval_gpu_d3cold_epoch_fence(
        &self,
        trace: &OracleTrace,
        domain: SafetyDomain,
        source: SafetySource,
    ) -> InvariantOutcome {
        if trace.extended.gpu_d3cold.is_empty() {
            return empty_outcome(
                INV_GPU_D3COLD_EPOCH_FENCE,
                trace,
                domain,
                source,
                "NVAPI session_epoch fenced across suspend/resume (none observed)",
            );
        }
        let mut last_ts = None;
        for ev in &trace.extended.gpu_d3cold {
            last_ts = Some(ev.timestamp_ns);
            if ev.stale_epoch_commit_after_suspend {
                return InvariantOutcome::violation(
                    INV_GPU_D3COLD_EPOCH_FENCE,
                    domain,
                    source,
                    "pre-sleep NVAPI VF edit committed after suspend without session_epoch check",
                    Some(ev.timestamp_ns),
                );
            }
        }
        InvariantOutcome::pass(
            INV_GPU_D3COLD_EPOCH_FENCE,
            domain,
            source,
            "NVAPI session_epoch fenced across suspend/resume",
            last_ts,
        )
    }
}
