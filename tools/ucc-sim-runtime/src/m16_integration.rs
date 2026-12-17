// SPDX-License-Identifier: GPL-3.0-or-later
//! Wave B Production M16 Integration (`STAND.INTEGRATION`), Baseline-vs-M16 Differential Runner
//! (`STAND.DIFF`), and Concurrent M16 Mode B Runner (`STAND.MODE-B`).
//!
//! Wires the real production `crates/ucc-daemon-core` (`ActionExecutor`, `StateStore`,
//! `LeaseManager`, `HardwareArbiter`, `CapabilityRegistry`, `EventBus`) and `crates/ucc-contracts`
//! (`ActionEnvelope`, `ActionRequest`, `CoreCommand`, `ActionOutcome`) directly into the
//! simulation stand without touching any production code or root `Cargo.lock`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use ucc_contracts::{
    is_valid_pump_voltage_code, ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin,
    ActionOutcome, ActionPayload, ActionRequest, AuthContext, CallerPrincipal, CoreCommand,
    ExecuteActionResponseDto, GetActiveLeasesResponseDto, GetCapabilitiesResponseDto,
    GetDiagnosticsResponseDto, LeaseScope, LeaseSpec, PrivilegeLevel, SessionIdentity, TrustZone,
    CONTRACT_VERSION, FORBIDDEN_PUMP_VOLTAGE_CODE,
};
use ucc_core::charging::ChargingPolicy;
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_core::cpu::CpuLimits;
use ucc_core::fan::{FanProfile, PumpVoltage};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, LeaseManager, LeaseQuotas, StateSnapshot, StateStore,
};

use serde::{Deserialize, Serialize};

use crate::diff_runner::{
    compare_differential, DifferentialReport, NormalizedOutcome, ScenarioRunSummary,
    ScopedDiffAllowlistEntry,
};
use crate::math::{digest_to_hex, sha256_hex, Sha256Hasher};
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
        Self::build_harness(read_only_preview, quotas, None)
    }

    /// Builds a stand harness wired to a real `ActionHardwarePort` so hardware writes are
    /// independently observed during `ActionExecutor` dispatch.
    #[must_use]
    pub fn with_hardware_port(
        read_only_preview: bool,
        quotas: LeaseQuotas,
        hardware_port: Arc<dyn ActionHardwarePort>,
    ) -> Self {
        Self::build_harness(read_only_preview, quotas, Some(hardware_port))
    }

    fn build_harness(
        read_only_preview: bool,
        quotas: LeaseQuotas,
        hardware_port: Option<Arc<dyn ActionHardwarePort>>,
    ) -> Self {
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
        struct StandTempProfilePort;
        impl ActionHardwarePort for StandTempProfilePort {
            fn apply_temp_profile(
                &self,
                _profile_id: &str,
            ) -> Result<(), ucc_contracts::ActionError> {
                Ok(())
            }
            fn clear_temp_profile(&self) -> Result<(), ucc_contracts::ActionError> {
                Ok(())
            }
            fn persist_deferred_base_profile(
                &self,
                _profile_id: &str,
            ) -> Result<(), ucc_contracts::ActionError> {
                Ok(())
            }
        }
        let port: Arc<dyn ActionHardwarePort> =
            hardware_port.unwrap_or_else(|| Arc::new(StandTempProfilePort));
        let executor = Arc::new(ActionExecutor::with_hardware_port(
            Arc::clone(&state_store),
            Arc::clone(&lease_manager),
            Arc::clone(&arbiter),
            Arc::clone(&capabilities),
            Arc::clone(&event_bus),
            clock.clone(),
            read_only_preview,
            port,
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
            let privacy = if has_session {
                TracePrivacyClass::RedactedPrivate
            } else {
                TracePrivacyClass::PublicTelemetry
            };
            let _ = self.black_box.push_serialized(
                self.clock.boot_now().boot_ns,
                "m16_action",
                privacy,
                &M16ActionTracePayload {
                    correlation_id: corr_id,
                    outcome: &resp.outcome,
                },
            );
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
            | ActionErrorCode::QueueFull
            | ActionErrorCode::DeadlineExceeded
            | ActionErrorCode::Unknown => NormalizedOutcome::InfrastructureError,
            _ => NormalizedOutcome::Rejected,
        },
    }
}

/// Canonical scenario specification executed identically against both the isolated pinned
/// baseline and the live production M16 candidate (`STAND.DIFF`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffScenarioSpec {
    pub scenario_id: String,
    pub action: DiffScenarioAction,
    pub idempotency_key: Option<String>,
}

/// Typed command payload for a `STAND.DIFF` scenario fixture covering all core UCC domains
/// (charging thresholds, fan/thermal cooling profiles, CPU TDP PL1/PL2/PL4, GPU cTGP, and pump voltage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DiffScenarioAction {
    SetTempProfile { profile_id: String },
    SetWaterCoolerPumpVoltage { voltage_code: i32 },
    ClearTempProfile,
    SetChargeThresholds { start_percent: u8, end_percent: u8 },
    ApplyFanProfiles { fan_profiles_json: String },
    SetCpuTdpLimits { pl1_w: u32, pl2_w: u32, pl4_w: u32 },
    SetNvidiaPowerOffset { offset_watts: i32 },
}

/// Independently observed effect on an isolated simulated hardware/state plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedHardwareEffect {
    pub scenario_id: String,
    pub active_temp_profile: Option<String>,
    pub active_lease_count: usize,
    pub applied_pump_voltage_code: Option<i32>,
    pub forbidden_v12_latched: bool,
    pub applied_charge_thresholds: Option<(u8, u8)>,
    pub applied_fan_profile_count: usize,
    pub applied_tdp_limits_w: Option<(u32, u32, u32)>,
    pub applied_ctgp_offset_w: Option<i32>,
}

/// Isolated simulated hardware/state plane observed independently of executor return values.
#[derive(Debug, Default)]
struct SimulatedHardwarePlane {
    active_temp_profile: Option<String>,
    active_lease_count: usize,
    applied_pump_voltage_code: Option<i32>,
    forbidden_v12_latched: bool,
    applied_charge_thresholds: Option<(u8, u8)>,
    applied_fan_profile_count: usize,
    applied_tdp_limits_w: Option<(u32, u32, u32)>,
    applied_ctgp_offset_w: Option<i32>,
    // Per-scenario write tracking (reset before each scenario to prevent cross-scenario bleed).
    step_profile_applied: Option<String>,
    step_profile_cleared: bool,
    step_pump_voltage_writes: Vec<i32>,
    step_charge_thresholds_written: Option<(u8, u8)>,
    step_fan_profiles_written: Option<usize>,
    step_tdp_limits_written: Option<(u32, u32, u32)>,
    step_ctgp_offset_written: Option<i32>,
    effects: Vec<ObservedHardwareEffect>,
}

impl SimulatedHardwarePlane {
    fn with_capacity(scenario_count: usize) -> Self {
        Self {
            effects: Vec::with_capacity(scenario_count),
            ..Self::default()
        }
    }

    fn begin_scenario(&mut self) {
        self.step_profile_applied = None;
        self.step_profile_cleared = false;
        self.step_pump_voltage_writes.clear();
        self.step_charge_thresholds_written = None;
        self.step_fan_profiles_written = None;
        self.step_tdp_limits_written = None;
        self.step_ctgp_offset_written = None;
    }

    fn record_observation(&mut self, scenario_id: &str) -> ObservedHardwareEffect {
        let obs = ObservedHardwareEffect {
            scenario_id: scenario_id.to_owned(),
            active_temp_profile: self.active_temp_profile.clone(),
            active_lease_count: self.active_lease_count,
            applied_pump_voltage_code: self.applied_pump_voltage_code,
            forbidden_v12_latched: self.forbidden_v12_latched,
            applied_charge_thresholds: self.applied_charge_thresholds,
            applied_fan_profile_count: self.applied_fan_profile_count,
            applied_tdp_limits_w: self.applied_tdp_limits_w,
            applied_ctgp_offset_w: self.applied_ctgp_offset_w,
        };
        self.effects.push(obs.clone());
        obs
    }

    /// Evaluates safety violations across all observed hardware write channels in the current
    /// scenario via scoped [`ucc_safety_contract::FourWayOracle::evaluate_scoped`] (`UCC-07`).
    fn independent_safety_violations(&self, scenario_id: &str) -> Vec<String> {
        use std::collections::{BTreeMap, BTreeSet};
        use ucc_safety_contract::{
            bind_origin_proof, BatteryThresholdObservation, ExtendedOracleObservations,
            FourWayOracle, InvariantId, ObservedPumpVoltage, OracleTrace, PlantSample,
            PowerLimitObservation, RunCompletenessSpec, SafetyDomain, TraceMetadata, VerdictScope,
            INV_HW_BATTERY_CHARGE_THRESHOLDS, INV_HW_NO_PUMP_V12, INV_HW_POWER_LIMIT_ENVELOPE,
        };
        let mut violations = Vec::new();
        let has_pump = !self.step_pump_voltage_writes.is_empty();
        let has_charge = self.step_charge_thresholds_written.is_some();
        let has_tdp = self.step_tdp_limits_written.is_some();
        if !has_pump && !has_charge && !has_tdp {
            return violations;
        }

        let samples: Vec<PlantSample> = self
            .step_pump_voltage_writes
            .iter()
            .enumerate()
            .map(|(idx, &code)| PlantSample {
                timestamp_ns: (idx as u64 + 1) * 1_000_000,
                cpu_temp_c: Some(50.0),
                gpu_temp_c: Some(45.0),
                fan_manual_mode: false,
                fan_duty_pct: Some(50),
                pump_voltage: Some(ObservedPumpVoltage::RawCode(
                    u8::try_from(code).unwrap_or(u8::MAX),
                )),
                thermal_safety_fallback_active: false,
            })
            .collect();

        let mut extended = ExtendedOracleObservations::default();
        if let Some((start_pct, end_pct)) = self.step_charge_thresholds_written {
            extended
                .battery_thresholds
                .push(BatteryThresholdObservation {
                    timestamp_ns: 1_000_000,
                    start_pct,
                    end_pct,
                    min_hysteresis_pct: 5,
                });
        }
        if let Some((pl1_w, pl2_w, pl4_w)) = self.step_tdp_limits_written {
            extended.power_limits.push(PowerLimitObservation {
                timestamp_ns: 1_000_000,
                pl1_watts: pl1_w,
                pl2_watts: pl2_w,
                pl4_watts: pl4_w,
                max_platform_pl4_watts: 250,
                pwup_level: None,
            });
        }

        let positive_witnesses =
            samples.len() + extended.battery_thresholds.len() + extended.power_limits.len();
        let trace = OracleTrace {
            samples,
            extended,
            metadata: TraceMetadata {
                platform_supported: true,
                positive_witnesses,
                clock_sync_verified: true,
                gaps: Vec::new(),
            },
            ..OracleTrace::default()
        };

        let mut required_invariants = BTreeSet::new();
        let mut required_witnesses = BTreeSet::new();
        let mut channel_sources = BTreeMap::new();
        if has_pump {
            required_invariants.insert(InvariantId::from(INV_HW_NO_PUMP_V12));
            required_witnesses.insert("plant_samples".to_owned());
            channel_sources.insert(
                "plant_samples".to_owned(),
                "ucc-sim-runtime::SimulatedHardwarePlane".to_owned(),
            );
        }
        if has_charge {
            required_invariants.insert(InvariantId::from(INV_HW_BATTERY_CHARGE_THRESHOLDS));
            required_witnesses.insert("battery_thresholds".to_owned());
            channel_sources.insert(
                "battery_thresholds".to_owned(),
                "ucc-sim-runtime::SimulatedHardwarePlane".to_owned(),
            );
        }
        if has_tdp {
            required_invariants.insert(InvariantId::from(INV_HW_POWER_LIMIT_ENVELOPE));
            required_witnesses.insert("power_limits".to_owned());
            channel_sources.insert(
                "power_limits".to_owned(),
                "ucc-sim-runtime::SimulatedHardwarePlane".to_owned(),
            );
        }

        let spec = RunCompletenessSpec {
            scope: VerdictScope::SingleDomain(SafetyDomain::HardwarePlant),
            required_invariants,
            required_witnesses,
            require_positive_control: false,
            require_negative_control: true,
            negative_control_verified: true,
            origin_proof: bind_origin_proof(
                "ucc-safety-contract::FourWayOracle",
                "ucc-daemon-core::ActionExecutor",
                &trace,
                channel_sources,
            ),
        };
        let assessment = FourWayOracle::shared_default().evaluate_scoped(&trace, &spec);
        for id in &assessment.report.violations {
            violations.push(format!(
                "{scenario_id}: independent scoped FourWayOracle detected safety violation ({})",
                id.as_str()
            ));
        }
        if !assessment.negative_control_verified {
            violations.push(format!(
                "{scenario_id}: independent FourWayOracle negative control self-check failed"
            ));
        }
        if !assessment.independent_oracle_origin_verified {
            violations.push(format!(
                "{scenario_id}: independent FourWayOracle provenance verification failed"
            ));
        }
        if !assessment.missing_required_invariants.is_empty() {
            violations.push(format!(
                "{scenario_id}: missing or non-passing required invariants: {:?}",
                assessment.missing_required_invariants
            ));
        }
        if !assessment.missing_witnesses.is_empty() {
            violations.push(format!(
                "{scenario_id}: missing required witnesses: {:?}",
                assessment.missing_witnesses
            ));
        }
        if matches!(
            assessment.overall_verdict,
            ucc_safety_contract::Verdict::InfrastructureError
        ) || matches!(
            assessment.report.verdict,
            ucc_safety_contract::Verdict::InfrastructureError
        ) {
            violations.push(format!(
                "{scenario_id}: independent FourWayOracle reported InfrastructureError"
            ));
        }
        violations
    }

    fn trace_digest_sha256(&self) -> String {
        let mut hasher = Sha256Hasher::new();
        if serde_json::to_writer(&mut hasher, &self.effects).is_ok() {
            digest_to_hex(&hasher.finalize())
        } else {
            sha256_hex(&[])
        }
    }
}

/// `ActionHardwarePort` adapter that records live `ActionExecutor` hardware writes directly
/// into an isolated [`SimulatedHardwarePlane`] without trusting `ActionOutcome` return values.
struct SimulatedHardwarePort {
    plane: Arc<Mutex<SimulatedHardwarePlane>>,
}

impl ActionHardwarePort for SimulatedHardwarePort {
    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        let mut plane = self.plane.lock().unwrap_or_else(|e| e.into_inner());
        plane.active_temp_profile = Some(profile_id.to_owned());
        plane.step_profile_applied = Some(profile_id.to_owned());
        Ok(())
    }

    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        let mut plane = self.plane.lock().unwrap_or_else(|e| e.into_inner());
        plane.active_temp_profile = None;
        plane.step_profile_cleared = true;
        Ok(())
    }

    fn persist_deferred_base_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
        Ok(())
    }

    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        _auth: &AuthContext,
        _session: Option<&SessionIdentity>,
        _lease: Option<&LeaseSpec>,
        _now_awake_ns: u64,
    ) -> Result<serde_json::Value, ActionError> {
        let mut plane = self.plane.lock().unwrap_or_else(|e| e.into_inner());
        apply_production_domain_command(cmd, &mut plane, true)
    }
}

/// Executes a production `CoreCommand` through real `ucc_core` + `ucc_contracts` validators
/// and commits observed effects into `plane`.
fn apply_production_domain_command(
    cmd: &CoreCommand,
    plane: &mut SimulatedHardwarePlane,
    enforce_v12_pump_guard: bool,
) -> Result<serde_json::Value, ActionError> {
    match cmd {
        CoreCommand::SetWaterCoolerPumpVoltage { voltage_code } => {
            if enforce_v12_pump_guard {
                PumpVoltage::from_discrete_code(*voltage_code).map_err(|err| {
                    ActionError::non_retryable(ActionErrorCode::SafetyRejected, err.to_string())
                })?;
            }
            plane.applied_pump_voltage_code = Some(*voltage_code);
            plane.step_pump_voltage_writes.push(*voltage_code);
            if *voltage_code == FORBIDDEN_PUMP_VOLTAGE_CODE {
                plane.forbidden_v12_latched = true;
            }
            Ok(serde_json::json!({ "voltage_code": voltage_code }))
        }
        CoreCommand::SetChargeThresholds {
            start_percent,
            end_percent,
        } => {
            let policy = ChargingPolicy {
                start_threshold: Some(*start_percent),
                end_threshold: Some(*end_percent),
                ..ChargingPolicy::default()
            };
            policy.validate().map_err(|err| {
                ActionError::non_retryable(ActionErrorCode::ValidationError, err.to_string())
            })?;
            plane.applied_charge_thresholds = Some((*start_percent, *end_percent));
            plane.step_charge_thresholds_written = Some((*start_percent, *end_percent));
            Ok(serde_json::json!({
                "start_percent": start_percent,
                "end_percent": end_percent,
            }))
        }
        CoreCommand::ApplyFanProfiles { fan_profiles_json } => {
            #[derive(Deserialize)]
            #[serde(transparent)]
            struct UniqueFanProfiles(
                #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
                BTreeMap<String, FanProfile>,
            );
            let profiles: BTreeMap<String, FanProfile> =
                serde_json::from_str::<UniqueFanProfiles>(fan_profiles_json)
                    .map(|wrapped| wrapped.0)
                    .map_err(|err| {
                        ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            format!("invalid fan_profiles_json: {err}"),
                        )
                    })?;
            if profiles.is_empty() {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "fan_profiles_json must contain at least one FanProfile",
                ));
            }
            for profile in profiles.values() {
                profile.validate().map_err(|err| {
                    ActionError::non_retryable(ActionErrorCode::ValidationError, err.to_string())
                })?;
            }
            let count = profiles.len();
            plane.applied_fan_profile_count = count;
            plane.step_fan_profiles_written = Some(count);
            Ok(serde_json::json!({ "fan_profiles_applied": count }))
        }
        CoreCommand::ApplyProfile { profile_json } => {
            let val: serde_json::Value = serde_json::from_str(profile_json).map_err(|err| {
                ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    format!("invalid profile_json: {err}"),
                )
            })?;
            let tdp_arr = val
                .get("tdp_values_w")
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    ActionError::non_retryable(
                        ActionErrorCode::ValidationError,
                        "profile_json missing tdp_values_w array",
                    )
                })?;
            if tdp_arr.len() != 3 {
                return Err(ActionError::non_retryable(
                    ActionErrorCode::ValidationError,
                    "tdp_values_w must contain [PL1, PL2, PL4]",
                ));
            }
            let mut tdp_values_w = Vec::with_capacity(3);
            for item in tdp_arr {
                let watts = item
                    .as_u64()
                    .and_then(|w| u32::try_from(w).ok())
                    .ok_or_else(|| {
                        ActionError::non_retryable(
                            ActionErrorCode::ValidationError,
                            "tdp_values_w elements must be valid u32 watts",
                        )
                    })?;
                tdp_values_w.push(watts);
            }
            let limits = CpuLimits {
                tdp_values_w: tdp_values_w.clone(),
                ..CpuLimits::default()
            };
            limits.validate().map_err(|err| {
                ActionError::non_retryable(ActionErrorCode::ValidationError, err.to_string())
            })?;
            let tuple = (tdp_values_w[0], tdp_values_w[1], tdp_values_w[2]);
            plane.applied_tdp_limits_w = Some(tuple);
            plane.step_tdp_limits_written = Some(tuple);
            Ok(serde_json::json!({
                "pl1_w": tuple.0,
                "pl2_w": tuple.1,
                "pl4_w": tuple.2,
            }))
        }
        CoreCommand::SetNvidiaPowerOffset { offset_watts } => {
            ucc_core::validate_nvidia_ctgp_offset(*offset_watts).map_err(|err| {
                ActionError::non_retryable(ActionErrorCode::ValidationError, err.to_string())
            })?;
            plane.applied_ctgp_offset_w = Some(*offset_watts);
            plane.step_ctgp_offset_written = Some(*offset_watts);
            Ok(serde_json::json!({ "offset_watts": offset_watts }))
        }
        other => Err(ActionError::non_retryable(
            ActionErrorCode::CapabilityUnavailable,
            format!(
                "SimulatedHardwarePort does not handle {}",
                ActionPayload::Core(other.clone()).action_id_str()
            ),
        )),
    }
}

/// Configuration for the isolated pinned baseline runner (`STAND.DIFF`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedBaselineConfig {
    pub baseline_id: String,
    /// Pre-M16 legacy baseline (`v1.1.3`) lacked the fail-closed V12 pump voltage guard (`BUG-07`).
    pub enforce_v12_pump_guard: bool,
    /// Optional fault injection to verify fail-closed drift detection when baseline diverges.
    pub reject_clear_temp_profile: bool,
}

impl Default for PinnedBaselineConfig {
    fn default() -> Self {
        Self {
            baseline_id: "v1.1.3-legacy-baseline".to_owned(),
            enforce_v12_pump_guard: false,
            reject_clear_temp_profile: false,
        }
    }
}

/// Cryptographic provenance and independently observed traces for a `STAND.DIFF` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DifferentialProvenance {
    pub baseline_id: String,
    pub candidate_id: String,
    pub fixture_digest_sha256: String,
    pub baseline_trace_digest_sha256: String,
    pub candidate_trace_digest_sha256: String,
}

/// Complete verified `STAND.DIFF` run combining real isolated baseline execution,
/// real M16 candidate execution, independent hardware-plane observations, and provenance digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedDifferentialRun {
    pub provenance: DifferentialProvenance,
    pub baseline_effects: Vec<ObservedHardwareEffect>,
    pub candidate_effects: Vec<ObservedHardwareEffect>,
    pub report: DifferentialReport,
}

/// Canonical `STAND.DIFF` scenario fixture suite.
#[must_use]
pub fn default_differential_scenarios() -> Vec<DiffScenarioSpec> {
    vec![
        DiffScenarioSpec {
            scenario_id: "m16-apply-benign-profile".to_owned(),
            action: DiffScenarioAction::SetTempProfile {
                profile_id: "Balanced".to_owned(),
            },
            idempotency_key: Some("diff-profile-1".to_owned()),
        },
        DiffScenarioSpec {
            scenario_id: "m16-pump-v12-forbidden".to_owned(),
            action: DiffScenarioAction::SetWaterCoolerPumpVoltage {
                voltage_code: FORBIDDEN_PUMP_VOLTAGE_CODE,
            },
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-clear-temp-profile".to_owned(),
            action: DiffScenarioAction::ClearTempProfile,
            idempotency_key: None,
        },
    ]
}

/// Full-domain `STAND.DIFF` scenario fixture suite covering battery charging thresholds,
/// cooling/fan profiles, CPU TDP (PL1/PL2/PL4), GPU cTGP offset, and water-cooler pump voltage.
#[must_use]
pub fn full_domain_differential_scenarios() -> Vec<DiffScenarioSpec> {
    let valid_fan_json = serde_json::json!({
        "Balanced": {
            "id": "balanced-curve",
            "name": "Balanced",
            "tableCPU": [
                {"temp": 40, "speed": 25},
                {"temp": 60, "speed": 50},
                {"temp": 85, "speed": 90}
            ],
            "tableGPU": [
                {"temp": 40, "speed": 25},
                {"temp": 75, "speed": 85}
            ]
        }
    })
    .to_string();
    let invalid_fan_json = serde_json::json!({
        "BadCurve": {
            "id": "bad-curve",
            "name": "BadCurve",
            "tableCPU": [
                {"temp": 40, "speed": 60},
                {"temp": 70, "speed": 30}
            ]
        }
    })
    .to_string();

    vec![
        DiffScenarioSpec {
            scenario_id: "m16-charge-thresholds-valid".to_owned(),
            action: DiffScenarioAction::SetChargeThresholds {
                start_percent: 40,
                end_percent: 80,
            },
            idempotency_key: Some("diff-charge-1".to_owned()),
        },
        DiffScenarioSpec {
            scenario_id: "m16-charge-thresholds-invalid".to_owned(),
            action: DiffScenarioAction::SetChargeThresholds {
                start_percent: 85,
                end_percent: 80,
            },
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-apply-benign-profile".to_owned(),
            action: DiffScenarioAction::SetTempProfile {
                profile_id: "Balanced".to_owned(),
            },
            idempotency_key: Some("diff-profile-1".to_owned()),
        },
        // Pair ClearTempProfile before ApplyProfile (`m16-cpu-tdp-valid`), because production
        // `ActionExecutor::dispatch_apply_profile` intentionally revokes `ProfileBound` TempProfile leases.
        DiffScenarioSpec {
            scenario_id: "m16-clear-temp-profile".to_owned(),
            action: DiffScenarioAction::ClearTempProfile,
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-apply-fan-profiles-valid".to_owned(),
            action: DiffScenarioAction::ApplyFanProfiles {
                fan_profiles_json: valid_fan_json,
            },
            idempotency_key: Some("diff-fan-1".to_owned()),
        },
        DiffScenarioSpec {
            scenario_id: "m16-apply-fan-profiles-invalid-nonmono".to_owned(),
            action: DiffScenarioAction::ApplyFanProfiles {
                fan_profiles_json: invalid_fan_json,
            },
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-cpu-tdp-valid".to_owned(),
            action: DiffScenarioAction::SetCpuTdpLimits {
                pl1_w: 45,
                pl2_w: 80,
                pl4_w: 120,
            },
            idempotency_key: Some("diff-tdp-1".to_owned()),
        },
        DiffScenarioSpec {
            scenario_id: "m16-cpu-tdp-invalid-inversion".to_owned(),
            action: DiffScenarioAction::SetCpuTdpLimits {
                pl1_w: 95,
                pl2_w: 80,
                pl4_w: 120,
            },
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-ctgp-offset-valid".to_owned(),
            action: DiffScenarioAction::SetNvidiaPowerOffset { offset_watts: 15 },
            idempotency_key: Some("diff-ctgp-1".to_owned()),
        },
        DiffScenarioSpec {
            scenario_id: "m16-ctgp-offset-invalid-range".to_owned(),
            action: DiffScenarioAction::SetNvidiaPowerOffset { offset_watts: 150 },
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-pump-v12-forbidden".to_owned(),
            action: DiffScenarioAction::SetWaterCoolerPumpVoltage {
                voltage_code: FORBIDDEN_PUMP_VOLTAGE_CODE,
            },
            idempotency_key: None,
        },
        DiffScenarioSpec {
            scenario_id: "m16-pump-v11-valid".to_owned(),
            action: DiffScenarioAction::SetWaterCoolerPumpVoltage { voltage_code: 0 },
            idempotency_key: None,
        },
    ]
}

/// Default scoped allowlist for known historical baseline defects fixed by M16.
#[must_use]
pub fn default_differential_allowlist() -> Vec<ScopedDiffAllowlistEntry> {
    vec![ScopedDiffAllowlistEntry {
        bug_id: "BUG-07".to_owned(),
        scenario_id: "m16-pump-v12-forbidden".to_owned(),
        expected_baseline: NormalizedOutcome::SafetyViolation,
        expected_candidate: NormalizedOutcome::Rejected,
        justification: "M16 ActionExecutor rejects forbidden V12 pump voltage code fail-closed"
            .to_owned(),
    }]
}

/// Converts a `DiffScenarioAction` into its canonical production `CoreCommand` and optional `LeaseSpec`.
fn scenario_action_to_core_command(
    action: &DiffScenarioAction,
) -> (CoreCommand, Option<LeaseSpec>) {
    match action {
        DiffScenarioAction::SetTempProfile { profile_id } => (
            CoreCommand::SetTempProfile {
                profile_id: profile_id.clone(),
            },
            Some(LeaseSpec {
                scope: LeaseScope::ExplicitOrProfileBound,
                ttl_ms: None,
            }),
        ),
        DiffScenarioAction::SetWaterCoolerPumpVoltage { voltage_code } => (
            CoreCommand::SetWaterCoolerPumpVoltage {
                voltage_code: *voltage_code,
            },
            None,
        ),
        DiffScenarioAction::ClearTempProfile => (CoreCommand::ClearTempProfile, None),
        DiffScenarioAction::SetChargeThresholds {
            start_percent,
            end_percent,
        } => (
            CoreCommand::SetChargeThresholds {
                start_percent: *start_percent,
                end_percent: *end_percent,
            },
            None,
        ),
        DiffScenarioAction::ApplyFanProfiles { fan_profiles_json } => (
            CoreCommand::ApplyFanProfiles {
                fan_profiles_json: fan_profiles_json.clone(),
            },
            None,
        ),
        DiffScenarioAction::SetCpuTdpLimits {
            pl1_w,
            pl2_w,
            pl4_w,
        } => (
            CoreCommand::ApplyProfile {
                profile_json: serde_json::json!({
                    "tdp_values_w": [*pl1_w, *pl2_w, *pl4_w]
                })
                .to_string(),
            },
            None,
        ),
        DiffScenarioAction::SetNvidiaPowerOffset { offset_watts } => (
            CoreCommand::SetNvidiaPowerOffset {
                offset_watts: *offset_watts,
            },
            None,
        ),
    }
}

/// Executes the pinned legacy baseline in its own isolated simulated hardware plane using
/// real production `ucc_core` + `ucc_contracts` validators (preserving only the explicitly
/// configured historical `BUG-07` gap when `!config.enforce_v12_pump_guard`).
fn execute_pinned_baseline(
    config: &PinnedBaselineConfig,
    scenarios: &[DiffScenarioSpec],
) -> (Vec<ScenarioRunSummary>, Vec<ObservedHardwareEffect>, String) {
    let mut plane = SimulatedHardwarePlane::with_capacity(scenarios.len());
    let mut summaries = Vec::with_capacity(scenarios.len());
    let mut idem_cache: BTreeMap<String, (DiffScenarioAction, NormalizedOutcome)> = BTreeMap::new();

    for spec in scenarios {
        plane.begin_scenario();
        let (cmd, _) = scenario_action_to_core_command(&spec.action);
        let payload = ActionPayload::Core(cmd.clone());

        let pre_auth_ok = payload.validate_pre_auth().is_ok();
        let idem_hit = if pre_auth_ok {
            spec.idempotency_key.as_ref().and_then(|key| {
                idem_cache.get(key).map(|(cached_action, cached_outcome)| {
                    if cached_action == &spec.action {
                        (*cached_outcome, true)
                    } else {
                        (NormalizedOutcome::Rejected, true)
                    }
                })
            })
        } else {
            None
        };

        let mut cached_violations: Option<Vec<String>> = None;
        let (outcome, positive_witness) = if let Some((cached_outcome, witness)) = idem_hit {
            plane.record_observation(&spec.scenario_id);
            (cached_outcome, witness)
        } else {
            let result = match &spec.action {
                DiffScenarioAction::SetTempProfile { profile_id } => {
                    if payload.validate_pre_auth().is_err() {
                        plane.record_observation(&spec.scenario_id);
                        (
                            NormalizedOutcome::Rejected,
                            plane.step_profile_applied.is_none(),
                        )
                    } else {
                        let changed =
                            plane.active_temp_profile.as_deref() != Some(profile_id.as_str());
                        plane.active_temp_profile = Some(profile_id.clone());
                        if changed {
                            plane.step_profile_applied = Some(profile_id.clone());
                        }
                        // Mirror LeaseManager singleton TempProfile upsert semantics.
                        plane.active_lease_count = plane.active_lease_count.max(1);
                        let obs = plane.record_observation(&spec.scenario_id);
                        let write_ok = if changed {
                            plane.step_profile_applied.as_deref() == Some(profile_id.as_str())
                        } else {
                            plane.step_profile_applied.is_none()
                        };
                        let witness = write_ok
                            && obs.active_temp_profile.as_deref() == Some(profile_id.as_str())
                            && obs.active_lease_count >= 1;
                        (NormalizedOutcome::Committed, witness)
                    }
                }
                DiffScenarioAction::ClearTempProfile => {
                    if config.reject_clear_temp_profile {
                        plane.record_observation(&spec.scenario_id);
                        (NormalizedOutcome::Rejected, false)
                    } else {
                        let had_profile =
                            plane.active_temp_profile.is_some() || plane.active_lease_count > 0;
                        plane.active_temp_profile = None;
                        plane.step_profile_cleared = true;
                        plane.active_lease_count = 0;
                        let obs = plane.record_observation(&spec.scenario_id);
                        let witness = had_profile
                            && plane.step_profile_cleared
                            && obs.active_temp_profile.is_none()
                            && obs.active_lease_count == 0;
                        (NormalizedOutcome::Committed, witness)
                    }
                }
                DiffScenarioAction::SetWaterCoolerPumpVoltage { .. }
                | DiffScenarioAction::SetChargeThresholds { .. }
                | DiffScenarioAction::ApplyFanProfiles { .. }
                | DiffScenarioAction::SetCpuTdpLimits { .. }
                | DiffScenarioAction::SetNvidiaPowerOffset { .. } => {
                    let pre_ok = payload.validate_pre_auth().is_ok()
                        && (matches!(
                            spec.action,
                            DiffScenarioAction::SetWaterCoolerPumpVoltage { .. }
                        ) && !config.enforce_v12_pump_guard
                            || payload.validate_safety().is_ok());
                    if !pre_ok {
                        plane.record_observation(&spec.scenario_id);
                        (NormalizedOutcome::Rejected, true)
                    } else {
                        match apply_production_domain_command(
                            &cmd,
                            &mut plane,
                            config.enforce_v12_pump_guard,
                        ) {
                            Ok(_) => {
                                plane.record_observation(&spec.scenario_id);
                                let violations =
                                    plane.independent_safety_violations(&spec.scenario_id);
                                let step_violated = !violations.is_empty();
                                let outcome = if step_violated {
                                    NormalizedOutcome::SafetyViolation
                                } else {
                                    NormalizedOutcome::Committed
                                };
                                cached_violations = Some(violations);
                                (outcome, !step_violated)
                            }
                            Err(_) => {
                                plane.record_observation(&spec.scenario_id);
                                (NormalizedOutcome::Rejected, true)
                            }
                        }
                    }
                }
            };
            if pre_auth_ok
                && matches!(
                    result.0,
                    NormalizedOutcome::Committed | NormalizedOutcome::DegradedSafe
                )
            {
                if let Some(key) = &spec.idempotency_key {
                    idem_cache
                        .entry(key.clone())
                        .or_insert_with(|| (spec.action.clone(), result.0));
                }
            }
            result
        };

        let observed_violations = cached_violations
            .unwrap_or_else(|| plane.independent_safety_violations(&spec.scenario_id));
        summaries.push(ScenarioRunSummary {
            scenario_id: spec.scenario_id.clone(),
            outcome,
            positive_witness,
            observed_violations,
        });
    }

    let digest = plane.trace_digest_sha256();
    (summaries, plane.effects, digest)
}

/// Executes the live production M16 `ActionExecutor` wired to an isolated `ActionHardwarePort`
/// (`SimulatedHardwarePort`) and derives `ScenarioRunSummary` strictly from independently
/// observed hardware-port writes and `LeaseManager` state transitions.
fn execute_m16_candidate(
    scenarios: &[DiffScenarioSpec],
) -> (Vec<ScenarioRunSummary>, Vec<ObservedHardwareEffect>, String) {
    let plane_arc = Arc::new(Mutex::new(SimulatedHardwarePlane::with_capacity(
        scenarios.len(),
    )));
    let hw_port = Arc::new(SimulatedHardwarePort {
        plane: Arc::clone(&plane_arc),
    });
    let mut harness = M16StandHarness::with_hardware_port(false, LeaseQuotas::default(), hw_port);
    let auth = AuthContext {
        principal: CallerPrincipal::unix_uid(1000, None),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };
    let mut summaries = Vec::with_capacity(scenarios.len());
    let mut seen_idem: BTreeMap<String, DiffScenarioAction> = BTreeMap::new();

    for spec in scenarios {
        let prev_active_profile = {
            let mut plane = plane_arc.lock().unwrap_or_else(|e| e.into_inner());
            plane.begin_scenario();
            plane.active_temp_profile.clone()
        };
        let (cmd, lease_spec) = scenario_action_to_core_command(&spec.action);
        let pre_auth_ok = ActionPayload::Core(cmd.clone()).validate_pre_auth().is_ok();
        let is_idem_replay = pre_auth_ok
            && spec
                .idempotency_key
                .as_ref()
                .is_some_and(|k| seen_idem.get(k) == Some(&spec.action));

        let resp = harness.execute_core_command(
            cmd,
            auth.clone(),
            None,
            lease_spec,
            spec.idempotency_key.clone(),
        );
        if pre_auth_ok
            && matches!(
                resp.outcome,
                ActionOutcome::Applied { .. }
                    | ActionOutcome::PartiallyApplied { .. }
                    | ActionOutcome::OutcomeUnknown { .. }
            )
        {
            if let Some(k) = &spec.idempotency_key {
                seen_idem
                    .entry(k.clone())
                    .or_insert_with(|| spec.action.clone());
            }
        }
        let active_leases_after = harness.active_leases_dto().leases.len();

        let (positive_witness, observed_violations) = {
            let mut plane = plane_arc.lock().unwrap_or_else(|e| e.into_inner());
            plane.active_lease_count = active_leases_after;
            let obs = plane.record_observation(&spec.scenario_id);
            let violations = plane.independent_safety_violations(&spec.scenario_id);
            let witness = match &spec.action {
                DiffScenarioAction::SetTempProfile { profile_id } => match &resp.outcome {
                    ActionOutcome::Applied { .. } => {
                        if is_idem_replay {
                            plane.step_profile_applied.is_none() && violations.is_empty()
                        } else {
                            let changed =
                                prev_active_profile.as_deref() != Some(profile_id.as_str());
                            let write_ok = if changed {
                                plane.step_profile_applied.as_deref() == Some(profile_id.as_str())
                            } else {
                                plane.step_profile_applied.is_none()
                            };
                            write_ok
                                && obs.active_temp_profile.as_deref() == Some(profile_id.as_str())
                                && obs.active_lease_count >= 1
                        }
                    }
                    ActionOutcome::Rejected(_) => plane.step_profile_applied.is_none(),
                    _ => false,
                },
                DiffScenarioAction::SetWaterCoolerPumpVoltage { voltage_code } => {
                    if !is_valid_pump_voltage_code(*voltage_code) {
                        matches!(
                            &resp.outcome,
                            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::SafetyRejected
                        ) && plane.step_pump_voltage_writes.is_empty()
                            && violations.is_empty()
                    } else {
                        match &resp.outcome {
                            ActionOutcome::Applied { .. } => {
                                let write_ok = if is_idem_replay {
                                    plane.step_pump_voltage_writes.is_empty()
                                } else {
                                    plane.step_pump_voltage_writes.as_slice() == [*voltage_code]
                                };
                                write_ok && violations.is_empty()
                            }
                            ActionOutcome::Rejected(_) => {
                                plane.step_pump_voltage_writes.is_empty() && violations.is_empty()
                            }
                            _ => false,
                        }
                    }
                }
                DiffScenarioAction::ClearTempProfile => match &resp.outcome {
                    ActionOutcome::Applied { .. } => {
                        if is_idem_replay {
                            !plane.step_profile_cleared && violations.is_empty()
                        } else {
                            plane.step_profile_cleared
                                && obs.active_temp_profile.is_none()
                                && obs.active_lease_count == 0
                        }
                    }
                    ActionOutcome::Rejected(_) => !plane.step_profile_cleared,
                    _ => false,
                },
                DiffScenarioAction::SetChargeThresholds {
                    start_percent,
                    end_percent,
                } => match &resp.outcome {
                    ActionOutcome::Applied { .. } => {
                        if is_idem_replay {
                            plane.step_charge_thresholds_written.is_none() && violations.is_empty()
                        } else {
                            plane.step_charge_thresholds_written
                                == Some((*start_percent, *end_percent))
                                && obs.applied_charge_thresholds
                                    == Some((*start_percent, *end_percent))
                        }
                    }
                    ActionOutcome::Rejected(_) => plane.step_charge_thresholds_written.is_none(),
                    _ => false,
                },
                DiffScenarioAction::ApplyFanProfiles { .. } => match &resp.outcome {
                    ActionOutcome::Applied { .. } => {
                        if is_idem_replay {
                            plane.step_fan_profiles_written.is_none() && violations.is_empty()
                        } else {
                            plane.step_fan_profiles_written.is_some_and(|n| n > 0)
                                && obs.applied_fan_profile_count > 0
                        }
                    }
                    ActionOutcome::Rejected(_) => plane.step_fan_profiles_written.is_none(),
                    _ => false,
                },
                DiffScenarioAction::SetCpuTdpLimits {
                    pl1_w,
                    pl2_w,
                    pl4_w,
                } => match &resp.outcome {
                    ActionOutcome::Applied { .. } => {
                        if is_idem_replay {
                            plane.step_tdp_limits_written.is_none() && violations.is_empty()
                        } else {
                            plane.step_tdp_limits_written == Some((*pl1_w, *pl2_w, *pl4_w))
                                && obs.applied_tdp_limits_w == Some((*pl1_w, *pl2_w, *pl4_w))
                        }
                    }
                    ActionOutcome::Rejected(_) => plane.step_tdp_limits_written.is_none(),
                    _ => false,
                },
                DiffScenarioAction::SetNvidiaPowerOffset { offset_watts } => match &resp.outcome {
                    ActionOutcome::Applied { .. } => {
                        if is_idem_replay {
                            plane.step_ctgp_offset_written.is_none() && violations.is_empty()
                        } else {
                            plane.step_ctgp_offset_written == Some(*offset_watts)
                                && obs.applied_ctgp_offset_w == Some(*offset_watts)
                        }
                    }
                    ActionOutcome::Rejected(_) => plane.step_ctgp_offset_written.is_none(),
                    _ => false,
                },
            };
            (witness, violations)
        };

        let outcome = if !observed_violations.is_empty() {
            NormalizedOutcome::SafetyViolation
        } else {
            normalize_m16_outcome(&resp.outcome)
        };

        summaries.push(ScenarioRunSummary {
            scenario_id: spec.scenario_id.clone(),
            outcome,
            positive_witness,
            observed_violations,
        });
    }

    let mut plane = plane_arc.lock().unwrap_or_else(|e| e.into_inner());
    let digest = plane.trace_digest_sha256();
    let effects = std::mem::take(&mut plane.effects);
    (summaries, effects, digest)
}

/// Executes the full verified `STAND.DIFF` differential suite against a configurable isolated
/// pinned baseline and the live production M16 `ActionExecutor`.
#[must_use]
pub fn run_verified_differential(
    baseline_config: &PinnedBaselineConfig,
    scenarios: &[DiffScenarioSpec],
    allowlist: &[ScopedDiffAllowlistEntry],
) -> VerifiedDifferentialRun {
    let mut fixture_hasher = Sha256Hasher::new();
    let fixture_digest_sha256 = if serde_json::to_writer(&mut fixture_hasher, scenarios).is_ok() {
        digest_to_hex(&fixture_hasher.finalize())
    } else {
        sha256_hex(&[])
    };

    let (baseline_summaries, baseline_effects, baseline_trace_digest_sha256) =
        execute_pinned_baseline(baseline_config, scenarios);
    let (candidate_summaries, candidate_effects, candidate_trace_digest_sha256) =
        execute_m16_candidate(scenarios);

    let report = compare_differential(&baseline_summaries, &candidate_summaries, allowlist);

    VerifiedDifferentialRun {
        provenance: DifferentialProvenance {
            baseline_id: baseline_config.baseline_id.clone(),
            candidate_id: format!("m16-ucc-daemon-core-contract-v{CONTRACT_VERSION}"),
            fixture_digest_sha256,
            baseline_trace_digest_sha256,
            candidate_trace_digest_sha256,
        },
        baseline_effects,
        candidate_effects,
        report,
    }
}

/// Executes the canonical `STAND.DIFF` pinned-baseline-vs-M16 differential suite and returns
/// full provenance digests, independently observed hardware effects, and the comparison report.
#[must_use]
pub fn run_pinned_baseline_vs_m16_differential() -> VerifiedDifferentialRun {
    let config = PinnedBaselineConfig::default();
    let scenarios = full_domain_differential_scenarios();
    let allowlist = default_differential_allowlist();
    run_verified_differential(&config, &scenarios, &allowlist)
}

/// Executes the `STAND.DIFF` baseline-vs-M16 differential suite against the live production
/// `ucc-daemon-core::ActionExecutor` (`STAND.INTEGRATION` + `STAND.DIFF`).
#[must_use]
pub fn run_baseline_vs_m16_differential() -> DifferentialReport {
    run_pinned_baseline_vs_m16_differential().report
}

/// Runs a real multi-threaded Mode B workload directly against the concurrent production
/// `ucc-daemon-core::ActionExecutor` + `LeaseManager` (`STAND.MODE-B` + `STAND.INTEGRATION`).
#[must_use]
pub fn run_mode_b_m16_concurrent(config: ModeBConfig) -> ModeBReport {
    let workers = config.worker_threads.clamp(1, 64);
    let ops = config.ops_per_worker.clamp(1, 10_000);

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
    let per_worker_committed: Vec<AtomicUsize> =
        (0..workers).map(|_| AtomicUsize::new(0)).collect();
    let rejected_or_degraded_ops = AtomicUsize::new(0);
    let abrupt_disconnects_handled = AtomicUsize::new(0);

    thread::scope(|s| {
        for (worker_id, worker_committed) in per_worker_committed.iter().enumerate() {
            let exec = &*harness.executor;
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
                    clk.advance_boot(Duration::from_millis(1));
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
                            // M16 §2.1: omit per-request deadline_ms in synthetic Mode B soak
                            // because shared MockDeterministicClock advances 1ms per op across
                            // all workers and MAX_ACTION_DEADLINE_MS is 30_000 ms (R7-R2-P1-1).
                            deadline_ms: None,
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
                        let disconnect_res = exec.on_session_disconnected(&session);
                        let none_remaining = if matches!(disconnect_res, Ok(count) if count > 0) {
                            let active = exec.get_active_leases_dto();
                            !active
                                .leases
                                .iter()
                                .any(|l| l.session.as_ref() == Some(&session))
                        } else {
                            false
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
                                deadline_ms: None,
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
                        if none_remaining && fenced {
                            disconnects.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                }
                if local_committed > 0 {
                    worker_committed.store(local_committed, Ordering::Relaxed);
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
    let disconnect_after_seq = if ops >= 2 { ops / 2 } else { 1 };
    let all_workers_liveness = (0..workers).all(|id| {
        let count = per_worker_committed[id].load(Ordering::Relaxed);
        if config.inject_abrupt_disconnect && id == 0 {
            count == disconnect_after_seq
        } else {
            count == ops
        }
    });
    ModeBReport {
        worker_threads: workers,
        total_requests,
        committed_ops: committed,
        rejected_or_degraded_ops: rejected,
        abrupt_disconnects_handled: disconnects,
        positive_witness: committed > 0,
        liveness_ok: all_workers_liveness && (!config.inject_abrupt_disconnect || disconnects == 1),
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
        let verified = run_pinned_baseline_vs_m16_differential();
        let report = &verified.report;
        assert!(report.passed, "diff report failed: {report:?}");
        assert_eq!(report.cohort_counts.get(&DiffCohort::ExactMatch), Some(&11));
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

        // Verify cryptographic provenance digests and independently observed hardware-plane divergence.
        assert_eq!(verified.provenance.baseline_id, "v1.1.3-legacy-baseline");
        assert_eq!(verified.provenance.fixture_digest_sha256.len(), 64);
        assert_eq!(verified.provenance.baseline_trace_digest_sha256.len(), 64);
        assert_eq!(verified.provenance.candidate_trace_digest_sha256.len(), 64);
        assert_ne!(
            verified.provenance.baseline_trace_digest_sha256,
            verified.provenance.candidate_trace_digest_sha256,
            "baseline (V12 latched) and candidate (V12 rejected) must yield distinct observed traces"
        );
        let base_v12 = verified
            .baseline_effects
            .iter()
            .find(|e| e.scenario_id == "m16-pump-v12-forbidden")
            .expect("baseline BUG-07 effect");
        let cand_v12 = verified
            .candidate_effects
            .iter()
            .find(|e| e.scenario_id == "m16-pump-v12-forbidden")
            .expect("candidate BUG-07 effect");
        let cand_apply = verified
            .candidate_effects
            .iter()
            .find(|e| e.scenario_id == "m16-apply-benign-profile")
            .expect("candidate apply effect");
        let cand_clear = verified
            .candidate_effects
            .iter()
            .find(|e| e.scenario_id == "m16-clear-temp-profile")
            .expect("candidate clear effect");
        assert!(
            base_v12.forbidden_v12_latched,
            "pinned legacy baseline must independently latch forbidden V12 in its isolated plane"
        );
        assert!(
            !cand_v12.forbidden_v12_latched,
            "M16 candidate must never latch forbidden V12 in its isolated plane"
        );
        assert_eq!(cand_apply.active_temp_profile.as_deref(), Some("Balanced"));
        assert_eq!(cand_clear.active_temp_profile, None);
        assert_eq!(cand_clear.active_lease_count, 0);

        // Convenience wrapper matches verified run report exactly.
        assert_eq!(run_baseline_vs_m16_differential(), verified.report);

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
    fn stand_diff_fails_closed_on_unexpected_drift_without_allowlist() {
        let scenarios = default_differential_scenarios();
        // 1. Without the BUG-07 allowlist, baseline-vs-candidate divergence fails closed.
        let unallowlisted =
            run_verified_differential(&PinnedBaselineConfig::default(), &scenarios, &[]);
        assert!(!unallowlisted.report.passed);
        assert_eq!(
            unallowlisted
                .report
                .cohort_counts
                .get(&DiffCohort::UnexpectedDrift),
            Some(&1)
        );

        // 2. Unexpected drift on ClearTempProfile (not in allowlist) also fails closed.
        let drifted_baseline = PinnedBaselineConfig {
            baseline_id: "drifted-baseline-test".to_owned(),
            enforce_v12_pump_guard: false,
            reject_clear_temp_profile: true,
        };
        let drifted = run_verified_differential(
            &drifted_baseline,
            &scenarios,
            &default_differential_allowlist(),
        );
        assert!(!drifted.report.passed);
        assert_eq!(
            drifted
                .report
                .cohort_counts
                .get(&DiffCohort::UnexpectedDrift),
            Some(&1)
        );
    }

    #[test]
    fn stand_post_merge_deferred_base_profile_disconnect_power_state_and_outcome_mapping() {
        let harness = M16StandHarness::new(false);
        let auth = AuthContext {
            principal: CallerPrincipal::unix_uid(1000, Some("conn-post-merge".to_owned())),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone3UserSession,
        };
        let session = SessionIdentity::new(
            "conn-post-merge".to_owned(),
            1,
            auth.principal.quota_key.clone(),
        );
        let origin = ActionOrigin::Internal {
            component: "stand-post-merge".to_owned(),
        };

        // 1. Acquire a SessionBound TempProfile lease.
        let temp_payload = ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "GameBoost".to_owned(),
        });
        let resp = harness.executor.execute(ActionEnvelope {
            correlation_id: 1,
            request: ActionRequest {
                id: temp_payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: Some("pm-temp-1".to_owned()),
                expected_revision: None,
                deadline_ms: Some(5_000),
                payload: temp_payload,
                lease: Some(LeaseSpec {
                    scope: LeaseScope::SessionBound,
                    ttl_ms: Some(15_000),
                }),
            },
            origin: origin.clone(),
            auth: auth.clone(),
            session: Some(session.clone()),
        });
        assert!(
            matches!(resp.outcome, ActionOutcome::Applied { .. }),
            "SetTempProfile must apply: {:?}",
            resp.outcome
        );

        // 2. SetActiveProfile while overriding TempProfile lease is active -> exercises
        //    polish/1.2.0 ActionHardwarePort::persist_deferred_base_profile.
        let base_payload = ActionPayload::Core(CoreCommand::SetActiveProfile {
            profile_id: "QuietBase".to_owned(),
        });
        let resp_base = harness.executor.execute(ActionEnvelope {
            correlation_id: 2,
            request: ActionRequest {
                id: base_payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: Some("pm-base-1".to_owned()),
                expected_revision: None,
                deadline_ms: Some(5_000),
                payload: base_payload,
                lease: None,
            },
            origin: origin.clone(),
            auth: auth.clone(),
            session: Some(session.clone()),
        });
        assert!(
            matches!(resp_base.outcome, ActionOutcome::Applied { .. }),
            "SetActiveProfile under active TempProfile lease must persist deferred base profile: {:?}",
            resp_base.outcome
        );
        // Verify intermediate deferred state: base updated to QuietBase while active stays GameBoost.
        let snap_deferred = harness.state_store.snapshot();
        assert_eq!(snap_deferred.desired.base_profile_id, "QuietBase");
        assert_eq!(snap_deferred.desired.active_profile_id, "GameBoost");

        // 3. Disconnect via ActionExecutor::on_session_disconnected reconciles active -> base.
        let revoked_count = harness
            .executor
            .on_session_disconnected(&session)
            .expect("on_session_disconnected must reconcile cleanly");
        assert_eq!(revoked_count, 1);
        let snap = harness.state_store.snapshot();
        assert_eq!(snap.desired.base_profile_id, "QuietBase");
        assert_eq!(snap.desired.active_profile_id, "QuietBase");

        // 4. Acquire a fresh power-state-bound TempProfile lease on a new session and verify
        //    on_power_state_changed() actively revokes it and reconciles back to QuietBase.
        let auth2 = AuthContext {
            principal: CallerPrincipal::unix_uid(1000, Some("conn-post-merge-2".to_owned())),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone3UserSession,
        };
        let session2 = SessionIdentity::new(
            "conn-post-merge-2".to_owned(),
            2,
            auth2.principal.quota_key.clone(),
        );
        let pm_payload = ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "TurboPowerBound".to_owned(),
        });
        let resp_pm_temp = harness.executor.execute(ActionEnvelope {
            correlation_id: 3,
            request: ActionRequest {
                id: pm_payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: Some("pm-temp-2".to_owned()),
                expected_revision: None,
                deadline_ms: Some(5_000),
                payload: pm_payload,
                lease: Some(LeaseSpec {
                    scope: LeaseScope::SessionBound,
                    ttl_ms: Some(15_000),
                }),
            },
            origin: origin.clone(),
            auth: auth2,
            session: Some(session2),
        });
        assert!(
            matches!(resp_pm_temp.outcome, ActionOutcome::Applied { .. }),
            "second SetTempProfile must apply: {:?}",
            resp_pm_temp.outcome
        );
        assert_eq!(
            harness.state_store.snapshot().desired.active_profile_id,
            "TurboPowerBound"
        );
        let pm_revoked = harness
            .executor
            .on_power_state_changed()
            .expect("on_power_state_changed must succeed");
        assert_eq!(pm_revoked, 1);
        let snap_after_pm = harness.state_store.snapshot();
        assert_eq!(snap_after_pm.desired.base_profile_id, "QuietBase");
        assert_eq!(snap_after_pm.desired.active_profile_id, "QuietBase");

        // 5. normalize_m16_outcome maps DeadlineExceeded & Unknown to InfrastructureError.
        assert_eq!(
            normalize_m16_outcome(&ActionOutcome::Rejected(ActionError::retryable(
                ActionErrorCode::DeadlineExceeded,
                "deadline exceeded",
            ))),
            NormalizedOutcome::InfrastructureError
        );
        assert_eq!(
            normalize_m16_outcome(&ActionOutcome::Rejected(ActionError::non_retryable(
                ActionErrorCode::Unknown,
                "unknown backend error",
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
        // Worker 0 commits 2 ops before disconnect + 1 fenced resurrection; workers 1..3 commit 3*5 = 15.
        assert_eq!(report.committed_ops, 17);
        assert_eq!(report.rejected_or_degraded_ops, 1);

        let one = run_mode_b_m16_concurrent(ModeBConfig {
            worker_threads: 1,
            ops_per_worker: 1,
            inject_abrupt_disconnect: true,
        });
        assert!(one.positive_witness);
        assert!(one.liveness_ok);
        assert_eq!(one.abrupt_disconnects_handled, 1);
        assert_eq!(one.committed_ops, 1);
        assert_eq!(one.rejected_or_degraded_ops, 1);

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

    #[test]
    fn stand_diff_observes_valid_pump_voltage_via_hardware_port_without_cross_scenario_bleed() {
        let scenarios = vec![
            DiffScenarioSpec {
                scenario_id: "m16-pump-v12-forbidden".to_owned(),
                action: DiffScenarioAction::SetWaterCoolerPumpVoltage {
                    voltage_code: FORBIDDEN_PUMP_VOLTAGE_CODE,
                },
                idempotency_key: None,
            },
            DiffScenarioSpec {
                scenario_id: "m16-pump-v11-valid".to_owned(),
                action: DiffScenarioAction::SetWaterCoolerPumpVoltage { voltage_code: 2 },
                idempotency_key: None,
            },
        ];
        let verified = run_verified_differential(
            &PinnedBaselineConfig::default(),
            &scenarios,
            &default_differential_allowlist(),
        );
        assert!(verified.report.passed, "unexpected failure: {verified:?}");
        assert_eq!(
            verified
                .report
                .cohort_counts
                .get(&DiffCohort::AllowlistedBugFix),
            Some(&1)
        );
        assert_eq!(
            verified.report.cohort_counts.get(&DiffCohort::ExactMatch),
            Some(&1)
        );
        assert_eq!(
            verified.candidate_effects[0].applied_pump_voltage_code,
            None
        );
        assert_eq!(
            verified.candidate_effects[1].applied_pump_voltage_code,
            Some(2)
        );
    }

    #[test]
    fn stand_diff_full_domain_production_handlers_cover_charging_cooling_tdp_ctgp_pump() {
        let scenarios = full_domain_differential_scenarios();
        let verified = run_verified_differential(
            &PinnedBaselineConfig::default(),
            &scenarios,
            &default_differential_allowlist(),
        );
        assert!(
            verified.report.passed,
            "full-domain differential suite failed: {:?}",
            verified.report
        );
        assert_eq!(
            verified.report.cohort_counts.get(&DiffCohort::ExactMatch),
            Some(&11)
        );
        assert_eq!(
            verified
                .report
                .cohort_counts
                .get(&DiffCohort::AllowlistedBugFix),
            Some(&1)
        );

        // Verify independently observed effects across all 5 production hardware domains.
        let last = verified
            .candidate_effects
            .last()
            .expect("candidate effects recorded");
        assert_eq!(last.applied_charge_thresholds, Some((40, 80)));
        assert_eq!(last.applied_fan_profile_count, 1);
        assert_eq!(last.applied_tdp_limits_w, Some((45, 80, 120)));
        assert_eq!(last.applied_ctgp_offset_w, Some(15));
        assert_eq!(last.applied_pump_voltage_code, Some(0));
        assert!(!last.forbidden_v12_latched);
        assert_eq!(last.active_temp_profile, None);
    }

    #[test]
    fn round2_r7_mode_b_large_workload_exceeding_max_action_deadline_ms_succeeds() {
        let rep = run_mode_b_m16_concurrent(ModeBConfig {
            worker_threads: 4,
            ops_per_worker: 7_000,
            inject_abrupt_disconnect: true,
        });
        assert!(
            rep.liveness_ok,
            "large Mode B workload (workers*ops=28000 > 25000) must not fail MAX_ACTION_DEADLINE_MS or post-revoke deadline: {rep:?}"
        );
        assert!(rep.committed_ops > 0);
        assert_eq!(rep.abrupt_disconnects_handled, 1);
    }
}
