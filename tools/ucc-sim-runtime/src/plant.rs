// SPDX-License-Identifier: GPL-3.0-or-later
//! `AdversarialPlantEnvelope`: deterministic two-node (CPU + dGPU) plus shared
//! heatsink/heatpipe thermal plant model for Phase 2 (`G-PLANT`, Contracts `C03`, `C08`, `C09`).
//!
//! Guarantees:
//! - `#![forbid(unsafe_code)]` (crate-wide) and zero `HashMap`/`HashSet` (only `BTreeMap`/`BTreeSet`).
//! - All transcendental math routed through `crate::math::det_exp` and `canonicalize_f64`.
//! - Coupled 3-node Backward Euler integration verified against `BackwardEulerSolver` tolerances
//!   (`abs_tol = 1e-9`, `rel_tol = 1e-9`, `max_iters = 32`); any non-finite input, singular
//!   Jacobian, or non-convergence fails closed with `SolverError::SolverNonConvergence`.
//! - Multi-rate integration splitting across `TimestampedActuatorEvent { boot_ns, change }`
//!   so actuator updates take effect strictly after their phase boundary (`C08`).
//! - Deterministic `thermal_margin` computation verifying
//!   `T_deadman + latency_to_safe + uncertainty < thermal_margin` (`C03`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::math::canonicalize_f64;
use crate::solver::{BackwardEulerSolver, SolverError};

/// Legacy schema v1 reserved `ResourceKey::Custom` slot formerly used to embed
/// `AdversarialPlantEnvelope` inside `WorldSnapshot::hardware_state.resources` (rejected in v2).
pub const PLANT_SNAPSHOT_RESOURCE_KEY: &str = "__plant_envelope_state";

fn serialize_canonical_opt_f64_pair<S>(
    v: &Option<(f64, f64)>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match v {
        Some((a, b)) => serializer
            .serialize_some(&(crate::math::CanonicalF64(*a), crate::math::CanonicalF64(*b))),
        None => serializer.serialize_none(),
    }
}

fn deserialize_canonical_opt_f64_pair<'de, D>(
    deserializer: D,
) -> Result<Option<(f64, f64)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<(crate::math::CanonicalF64, crate::math::CanonicalF64)>::deserialize(
        deserializer,
    )?;
    Ok(opt.map(|(a, b)| (a.0, b.0)))
}

/// Thermal node identifier for critical margin reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ThermalNode {
    Cpu,
    Gpu,
    Heatsink,
}

/// Parametric adversarial environment / hardware degradation profiles (`G-PLANT`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AdversarialProfile {
    /// Nominal cooling and ambient environment.
    Nominal,
    /// Elevated ambient intake temperature (e.g., 40–45 °C worst-case room/chassis).
    WorstCaseAmbient {
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        ambient_temp_c: f64,
    },
    /// Dust-clogged heatsink fins increasing sink-to-ambient thermal resistance by `resistance_multiplier` (> 1.0).
    DustCloggedHeatsink {
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        resistance_multiplier: f64,
    },
    /// Sudden simultaneous CPU + dGPU power step load.
    SuddenLoadStep {
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        cpu_power_w: f64,
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        gpu_power_w: f64,
    },
    /// Fan physically stuck at 0% duty regardless of commanded PWM.
    FanStuckZero,
    /// Liquid-cooler pump failure (zero liquid loop heat rejection).
    PumpFailure,
}

impl AdversarialProfile {
    /// Returns a canonicalized copy (`-0.0 -> +0.0`).
    pub fn canonicalized(&self) -> Self {
        match self {
            Self::Nominal => Self::Nominal,
            Self::WorstCaseAmbient { ambient_temp_c } => Self::WorstCaseAmbient {
                ambient_temp_c: canonicalize_f64(*ambient_temp_c),
            },
            Self::DustCloggedHeatsink {
                resistance_multiplier,
            } => Self::DustCloggedHeatsink {
                resistance_multiplier: canonicalize_f64(*resistance_multiplier),
            },
            Self::SuddenLoadStep {
                cpu_power_w,
                gpu_power_w,
            } => Self::SuddenLoadStep {
                cpu_power_w: canonicalize_f64(*cpu_power_w),
                gpu_power_w: canonicalize_f64(*gpu_power_w),
            },
            Self::FanStuckZero => Self::FanStuckZero,
            Self::PumpFailure => Self::PumpFailure,
        }
    }

    /// Stable deterministic key for `BTreeMap` profile tracking.
    pub fn kind_key(&self) -> &'static str {
        match self {
            Self::Nominal => "nominal",
            Self::WorstCaseAmbient { .. } => "worst_case_ambient",
            Self::DustCloggedHeatsink { .. } => "dust_clogged_heatsink",
            Self::SuddenLoadStep { .. } => "sudden_load_step",
            Self::FanStuckZero => "fan_stuck_zero",
            Self::PumpFailure => "pump_failure",
        }
    }
}

/// Actuator or environmental change applied at a `BootClock` timestamp (`C08`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ActuatorChange {
    /// Commanded air fan duty percentage (`0..=100`).
    FanDutyPct(u8),
    /// Commanded liquid-cooler pump duty percentage (`0..=100`).
    PumpDutyPct(u8),
    /// Instantaneous CPU package power dissipation in Watts.
    CpuPowerW(
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        f64,
    ),
    /// Instantaneous dGPU package power dissipation in Watts.
    GpuPowerW(
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        f64,
    ),
    /// Ambient intake temperature in °C.
    AmbientTempC(
        #[serde(
            serialize_with = "crate::math::serialize_canonical_f64",
            deserialize_with = "crate::math::deserialize_canonical_f64"
        )]
        f64,
    ),
    /// Activate an adversarial profile at this timestamp.
    ApplyProfile(AdversarialProfile),
    /// Clear all adversarial overrides back to nominal plant parameters.
    ResetProfiles,
}

impl ActuatorChange {
    pub fn canonicalized(&self) -> Self {
        match self {
            Self::FanDutyPct(v) => Self::FanDutyPct((*v).min(100)),
            Self::PumpDutyPct(v) => Self::PumpDutyPct((*v).min(100)),
            Self::CpuPowerW(w) => Self::CpuPowerW(canonicalize_f64(*w)),
            Self::GpuPowerW(w) => Self::GpuPowerW(canonicalize_f64(*w)),
            Self::AmbientTempC(t) => Self::AmbientTempC(canonicalize_f64(*t)),
            Self::ApplyProfile(p) => Self::ApplyProfile(p.canonicalized()),
            Self::ResetProfiles => Self::ResetProfiles,
        }
    }
}

/// Timestamped actuator event emitted by an EC/controller step for multi-rate
/// integration splitting (`C08` / `ADR-15b`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimestampedActuatorEvent {
    pub boot_ns: u64,
    pub change: ActuatorChange,
}

/// Physical RC parameters of the coupled two-node (CPU + dGPU) + shared heatsink plant.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThermalPlantParams {
    /// CPU die thermal capacitance (J/K).
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub c_cpu_j_per_k: f64,
    /// dGPU die thermal capacitance (J/K).
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub c_gpu_j_per_k: f64,
    /// Shared heatpipe/heatsink thermal capacitance (J/K).
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub c_sink_j_per_k: f64,
    /// CPU die to shared heatsink thermal resistance (K/W).
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub r_cpu_to_sink_k_per_w: f64,
    /// dGPU die to shared heatsink thermal resistance (K/W).
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub r_gpu_to_sink_k_per_w: f64,
    /// Base heatsink-to-ambient thermal resistance at 0% fan/pump (K/W).
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub r_sink_to_amb_base_k_per_w: f64,
    /// Maximum convective conductance multiplier from air fans at 100% duty.
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub fan_cooling_gain: f64,
    /// Additional convective conductance multiplier from active liquid-cooler pump at 100% duty.
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub pump_cooling_gain: f64,
}

impl Default for ThermalPlantParams {
    fn default() -> Self {
        // Representative high-power gaming laptop (Uniwill N133MRO62 class) thermal RC network:
        // At 100% fan (boost ~ 1 + 2.8*(1 - e^-2) ~ 3.42), R_sink_eff ~ 0.25 K/W;
        // at 0% fan (FanStuckZero), R_sink_eff = 0.85 K/W -> rapid thermal rise under load.
        Self {
            c_cpu_j_per_k: 18.0,
            c_gpu_j_per_k: 24.0,
            c_sink_j_per_k: 95.0,
            r_cpu_to_sink_k_per_w: 0.30,
            r_gpu_to_sink_k_per_w: 0.24,
            r_sink_to_amb_base_k_per_w: 0.85,
            fan_cooling_gain: 2.8,
            pump_cooling_gain: 1.4,
        }
    }
}

impl ThermalPlantParams {
    pub fn canonicalized(self) -> Self {
        Self {
            c_cpu_j_per_k: canonicalize_f64(self.c_cpu_j_per_k),
            c_gpu_j_per_k: canonicalize_f64(self.c_gpu_j_per_k),
            c_sink_j_per_k: canonicalize_f64(self.c_sink_j_per_k),
            r_cpu_to_sink_k_per_w: canonicalize_f64(self.r_cpu_to_sink_k_per_w),
            r_gpu_to_sink_k_per_w: canonicalize_f64(self.r_gpu_to_sink_k_per_w),
            r_sink_to_amb_base_k_per_w: canonicalize_f64(self.r_sink_to_amb_base_k_per_w),
            fan_cooling_gain: canonicalize_f64(self.fan_cooling_gain),
            pump_cooling_gain: canonicalize_f64(self.pump_cooling_gain),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), SolverError> {
        let positive_fields = [
            ("c_cpu_j_per_k", self.c_cpu_j_per_k),
            ("c_gpu_j_per_k", self.c_gpu_j_per_k),
            ("c_sink_j_per_k", self.c_sink_j_per_k),
            ("r_cpu_to_sink_k_per_w", self.r_cpu_to_sink_k_per_w),
            ("r_gpu_to_sink_k_per_w", self.r_gpu_to_sink_k_per_w),
            (
                "r_sink_to_amb_base_k_per_w",
                self.r_sink_to_amb_base_k_per_w,
            ),
        ];
        for (name, val) in positive_fields {
            if !val.is_finite() || val <= 0.0 {
                return Err(SolverError::SolverNonConvergence {
                    reason: format!("invalid thermal plant parameter {name}={val}"),
                    iter: 0,
                    residual: None,
                });
            }
        }
        if !self.fan_cooling_gain.is_finite()
            || self.fan_cooling_gain < 0.0
            || !self.pump_cooling_gain.is_finite()
            || self.pump_cooling_gain < 0.0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "invalid negative or non-finite cooling gain".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        Ok(())
    }
}

/// Output summary of a single or multi-rate thermal plant advancement.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlantStepOutput {
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub cpu_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub gpu_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub heatsink_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub peak_cpu_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub peak_gpu_temp_c: f64,
    pub substeps_executed: u64,
}

/// Evaluation of the Contract `C03` safety margin inequality:
/// `T_deadman + latency_to_safe + uncertainty < thermal_margin`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThermalMarginReport {
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub deadman_timeout_s: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub latency_to_safe_s: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub uncertainty_s: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub required_budget_s: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub thermal_margin_s: f64,
    pub critical_node: Option<ThermalNode>,
    pub satisfied: bool,
}

/// Coupled 2-node (CPU + dGPU) + shared heatsink adversarial thermal plant envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdversarialPlantEnvelope {
    pub params: ThermalPlantParams,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub cpu_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub gpu_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub heatsink_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub ambient_temp_c: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub cpu_power_w: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub gpu_power_w: f64,
    pub fan_duty_pct: u8,
    pub pump_duty_pct: u8,
    pub fan_stuck_zero: bool,
    pub pump_failed: bool,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub dust_resistance_multiplier: f64,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub active_profiles: BTreeMap<String, AdversarialProfile>,
    #[serde(
        default,
        serialize_with = "crate::math::serialize_canonical_opt_f64",
        deserialize_with = "crate::math::deserialize_canonical_opt_f64"
    )]
    pub nominal_ambient_temp_c: Option<f64>,
    #[serde(
        default,
        serialize_with = "serialize_canonical_opt_f64_pair",
        deserialize_with = "deserialize_canonical_opt_f64_pair"
    )]
    pub nominal_power_w: Option<(f64, f64)>,
    pub last_boot_ns: u64,
    pub total_substeps: u64,
}

impl Default for AdversarialPlantEnvelope {
    fn default() -> Self {
        Self {
            params: ThermalPlantParams::default(),
            cpu_temp_c: 42.0,
            gpu_temp_c: 38.0,
            heatsink_temp_c: 34.0,
            ambient_temp_c: 25.0,
            cpu_power_w: 35.0,
            gpu_power_w: 15.0,
            fan_duty_pct: 30,
            pump_duty_pct: 0,
            fan_stuck_zero: false,
            pump_failed: false,
            dust_resistance_multiplier: 1.0,
            active_profiles: BTreeMap::new(),
            nominal_ambient_temp_c: None,
            nominal_power_w: None,
            last_boot_ns: 0,
            total_substeps: 0,
        }
    }
}

impl AdversarialPlantEnvelope {
    /// Creates a new plant envelope with custom RC parameters and initial temperatures.
    pub fn new(params: ThermalPlantParams, ambient_temp_c: f64) -> Self {
        let amb = canonicalize_f64(ambient_temp_c);
        Self {
            params: params.canonicalized(),
            cpu_temp_c: amb,
            gpu_temp_c: amb,
            heatsink_temp_c: amb,
            ambient_temp_c: amb,
            ..Self::default()
        }
    }

    /// Returns a canonicalized copy (`-0.0 -> +0.0` on all float fields) for bit-exact hashing.
    pub fn canonicalized(&self) -> Self {
        let mut profiles = BTreeMap::new();
        for (k, v) in &self.active_profiles {
            profiles.insert(k.clone(), v.canonicalized());
        }
        Self {
            params: self.params.canonicalized(),
            cpu_temp_c: canonicalize_f64(self.cpu_temp_c),
            gpu_temp_c: canonicalize_f64(self.gpu_temp_c),
            heatsink_temp_c: canonicalize_f64(self.heatsink_temp_c),
            ambient_temp_c: canonicalize_f64(self.ambient_temp_c),
            cpu_power_w: canonicalize_f64(self.cpu_power_w),
            gpu_power_w: canonicalize_f64(self.gpu_power_w),
            fan_duty_pct: self.fan_duty_pct.min(100),
            pump_duty_pct: self.pump_duty_pct.min(100),
            fan_stuck_zero: self.fan_stuck_zero,
            pump_failed: self.pump_failed,
            dust_resistance_multiplier: canonicalize_f64(self.dust_resistance_multiplier),
            active_profiles: profiles,
            nominal_ambient_temp_c: self.nominal_ambient_temp_c.map(canonicalize_f64),
            nominal_power_w: self
                .nominal_power_w
                .map(|(c, g)| (canonicalize_f64(c), canonicalize_f64(g))),
            last_boot_ns: self.last_boot_ns,
            total_substeps: self.total_substeps,
        }
    }

    /// Applies an adversarial profile overlay to the plant.
    pub fn apply_profile(&mut self, profile: AdversarialProfile) {
        let profile = profile.canonicalized();
        match &profile {
            AdversarialProfile::Nominal => {
                self.reset_profiles();
                return;
            }
            AdversarialProfile::WorstCaseAmbient { ambient_temp_c } => {
                self.nominal_ambient_temp_c
                    .get_or_insert(canonicalize_f64(self.ambient_temp_c));
                self.ambient_temp_c = *ambient_temp_c;
            }
            AdversarialProfile::DustCloggedHeatsink {
                resistance_multiplier,
            } => {
                self.dust_resistance_multiplier = *resistance_multiplier;
            }
            AdversarialProfile::SuddenLoadStep {
                cpu_power_w,
                gpu_power_w,
            } => {
                self.nominal_power_w.get_or_insert((
                    canonicalize_f64(self.cpu_power_w),
                    canonicalize_f64(self.gpu_power_w),
                ));
                self.cpu_power_w = *cpu_power_w;
                self.gpu_power_w = *gpu_power_w;
            }
            AdversarialProfile::FanStuckZero => {
                self.fan_stuck_zero = true;
            }
            AdversarialProfile::PumpFailure => {
                self.pump_failed = true;
            }
        }
        self.active_profiles
            .insert(profile.kind_key().to_owned(), profile);
    }

    /// Clears all adversarial overlays back to nominal cooling, ambient, and load baselines.
    pub fn reset_profiles(&mut self) {
        self.fan_stuck_zero = false;
        self.pump_failed = false;
        self.dust_resistance_multiplier = 1.0;
        if let Some(amb) = self.nominal_ambient_temp_c.take() {
            self.ambient_temp_c = amb;
        }
        if let Some((cpu_w, gpu_w)) = self.nominal_power_w.take() {
            self.cpu_power_w = cpu_w;
            self.gpu_power_w = gpu_w;
        }
        self.active_profiles.clear();
    }

    /// Applies a single `ActuatorChange` to the plant state.
    pub fn apply_change(&mut self, change: &ActuatorChange) {
        match change.canonicalized() {
            ActuatorChange::FanDutyPct(pct) => {
                self.fan_duty_pct = pct.min(100);
            }
            ActuatorChange::PumpDutyPct(pct) => {
                self.pump_duty_pct = pct.min(100);
            }
            ActuatorChange::CpuPowerW(w) => {
                self.cpu_power_w = w;
                if let Some((ref mut nom_cpu, nom_gpu)) = self.nominal_power_w {
                    *nom_cpu = w;
                    if canonicalize_f64(self.gpu_power_w).to_bits()
                        == canonicalize_f64(nom_gpu).to_bits()
                    {
                        self.nominal_power_w = None;
                        self.active_profiles.remove("sudden_load_step");
                    } else if let Some(AdversarialProfile::SuddenLoadStep { cpu_power_w, .. }) =
                        self.active_profiles.get_mut("sudden_load_step")
                    {
                        *cpu_power_w = w;
                    }
                } else {
                    self.active_profiles.remove("sudden_load_step");
                }
            }
            ActuatorChange::GpuPowerW(w) => {
                self.gpu_power_w = w;
                if let Some((nom_cpu, ref mut nom_gpu)) = self.nominal_power_w {
                    *nom_gpu = w;
                    if canonicalize_f64(self.cpu_power_w).to_bits()
                        == canonicalize_f64(nom_cpu).to_bits()
                    {
                        self.nominal_power_w = None;
                        self.active_profiles.remove("sudden_load_step");
                    } else if let Some(AdversarialProfile::SuddenLoadStep { gpu_power_w, .. }) =
                        self.active_profiles.get_mut("sudden_load_step")
                    {
                        *gpu_power_w = w;
                    }
                } else {
                    self.active_profiles.remove("sudden_load_step");
                }
            }
            ActuatorChange::AmbientTempC(t) => {
                self.ambient_temp_c = t;
                self.nominal_ambient_temp_c = None;
                self.active_profiles.remove("worst_case_ambient");
            }
            ActuatorChange::ApplyProfile(p) => {
                self.apply_profile(p);
            }
            ActuatorChange::ResetProfiles => {
                self.reset_profiles();
            }
        }
    }

    /// Effective fan duty taking `FanStuckZero` into account.
    #[inline]
    pub fn effective_fan_duty_pct(&self) -> u8 {
        if self.fan_stuck_zero {
            0
        } else {
            self.fan_duty_pct.min(100)
        }
    }

    /// Effective liquid-cooler pump duty taking `PumpFailure` into account.
    #[inline]
    pub fn effective_pump_duty_pct(&self) -> u8 {
        if self.pump_failed {
            0
        } else {
            self.pump_duty_pct.min(100)
        }
    }

    /// Computes effective sink-to-ambient thermal resistance (K/W) using pure-Rust `det_exp`.
    pub fn effective_sink_resistance(&self) -> Result<f64, SolverError> {
        self.params.validate()?;
        if !self.dust_resistance_multiplier.is_finite() || self.dust_resistance_multiplier < 1.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: format!(
                    "invalid dust_resistance_multiplier={}",
                    self.dust_resistance_multiplier
                ),
                iter: 0,
                residual: None,
            });
        }
        let fan_exp = crate::solver::fan_cooling_exp(self.effective_fan_duty_pct());
        let pump_exp = crate::solver::fan_cooling_exp(self.effective_pump_duty_pct());
        let fan_boost = self.params.fan_cooling_gain * (1.0 - fan_exp);
        let pump_boost = self.params.pump_cooling_gain * (1.0 - pump_exp);
        let total_boost = 1.0 + fan_boost + pump_boost;
        let r_eff = (self.params.r_sink_to_amb_base_k_per_w * self.dust_resistance_multiplier)
            / total_boost;
        if !r_eff.is_finite() || r_eff <= 0.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite or non-positive effective heatsink resistance".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        Ok(canonicalize_f64(r_eff))
    }

    /// Fail-closed validation of solver parameters, plant temperatures/powers, and sink resistance.
    pub fn validate_state(&self, solver: &BackwardEulerSolver) -> Result<(), SolverError> {
        let _ = self.validate_state_and_sink_resistance(solver)?;
        Ok(())
    }

    fn validate_state_and_sink_resistance(
        &self,
        solver: &BackwardEulerSolver,
    ) -> Result<f64, SolverError> {
        if !solver.abs_tol.is_finite()
            || solver.abs_tol <= 0.0
            || !solver.rel_tol.is_finite()
            || solver.rel_tol <= 0.0
            || solver.max_iters == 0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "invalid solver tolerances or max_iters == 0".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        if !self.cpu_temp_c.is_finite()
            || !self.gpu_temp_c.is_finite()
            || !self.heatsink_temp_c.is_finite()
            || !self.ambient_temp_c.is_finite()
            || !self.cpu_power_w.is_finite()
            || !self.gpu_power_w.is_finite()
            || self.cpu_power_w < 0.0
            || self.gpu_power_w < 0.0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite plant state or negative power dissipation".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        if let Some(amb) = self.nominal_ambient_temp_c {
            if !amb.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite nominal_ambient_temp_c".to_owned(),
                    iter: 0,
                    residual: None,
                });
            }
        }
        if let Some((cpu_w, gpu_w)) = self.nominal_power_w {
            if !cpu_w.is_finite() || !gpu_w.is_finite() || cpu_w < 0.0 || gpu_w < 0.0 {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite or negative nominal_power_w".to_owned(),
                    iter: 0,
                    residual: None,
                });
            }
        }
        for profile in self.active_profiles.values() {
            match profile {
                AdversarialProfile::WorstCaseAmbient { ambient_temp_c }
                    if !ambient_temp_c.is_finite() =>
                {
                    return Err(SolverError::SolverNonConvergence {
                        reason: "non-finite WorstCaseAmbient profile payload".to_owned(),
                        iter: 0,
                        residual: None,
                    });
                }
                AdversarialProfile::DustCloggedHeatsink {
                    resistance_multiplier,
                } if !resistance_multiplier.is_finite() || *resistance_multiplier < 1.0 => {
                    return Err(SolverError::SolverNonConvergence {
                        reason: "invalid DustCloggedHeatsink profile payload".to_owned(),
                        iter: 0,
                        residual: None,
                    });
                }
                AdversarialProfile::SuddenLoadStep {
                    cpu_power_w,
                    gpu_power_w,
                } if !cpu_power_w.is_finite()
                    || !gpu_power_w.is_finite()
                    || *cpu_power_w < 0.0
                    || *gpu_power_w < 0.0 =>
                {
                    return Err(SolverError::SolverNonConvergence {
                        reason: "invalid SuddenLoadStep profile payload".to_owned(),
                        iter: 0,
                        residual: None,
                    });
                }
                _ => {}
            }
        }
        self.effective_sink_resistance()
    }

    #[allow(clippy::too_many_arguments)]
    fn step_3node_precomputed(
        p: ThermalPlantParams,
        cpu_power_w: f64,
        gpu_power_w: f64,
        ambient_temp_c: f64,
        g_cs: f64,
        g_gs: f64,
        g_sa: f64,
        cpu_temp_c: f64,
        gpu_temp_c: f64,
        heatsink_temp_c: f64,
        solver: &BackwardEulerSolver,
        dt_s: f64,
    ) -> Result<(f64, f64, f64), SolverError> {
        // Implicit Backward Euler for:
        //   T_c' = (P_c - g_cs * (T_c - T_s)) / C_c
        //   T_g' = (P_g - g_gs * (T_g - T_s)) / C_g
        //   T_s' = (g_cs * (T_c - T_s) + g_gs * (T_g - T_s) - g_sa * (T_s - T_a)) / C_s
        let a_cc = 1.0 + dt_s * (g_cs / p.c_cpu_j_per_k);
        let a_cs = dt_s * (g_cs / p.c_cpu_j_per_k);
        let b_c = cpu_temp_c + dt_s * (cpu_power_w / p.c_cpu_j_per_k);

        let a_gg = 1.0 + dt_s * (g_gs / p.c_gpu_j_per_k);
        let a_gs = dt_s * (g_gs / p.c_gpu_j_per_k);
        let b_g = gpu_temp_c + dt_s * (gpu_power_w / p.c_gpu_j_per_k);

        let a_sc = dt_s * (g_cs / p.c_sink_j_per_k);
        let a_sg = dt_s * (g_gs / p.c_sink_j_per_k);
        let b_s = heatsink_temp_c + dt_s * (g_sa * ambient_temp_c / p.c_sink_j_per_k);

        if !a_cc.is_finite() || a_cc.abs() < 1e-18 || !a_gg.is_finite() || a_gg.abs() < 1e-18 {
            return Err(SolverError::SolverNonConvergence {
                reason: "singular CPU/GPU Backward Euler diagonal".to_owned(),
                iter: 1,
                residual: None,
            });
        }

        // Subtraction-free Schur complement (using a_cc - a_cs == 1.0 and a_gg - a_gs == 1.0)
        // to eliminate catastrophic cancellation on stiff die-to-sink couplings.
        let schur_s = 1.0 + dt_s * (g_sa / p.c_sink_j_per_k) + (a_sc / a_cc) + (a_sg / a_gg);
        if !schur_s.is_finite() || schur_s.abs() < 1e-18 {
            return Err(SolverError::SolverNonConvergence {
                reason: "singular heatsink Schur complement".to_owned(),
                iter: 1,
                residual: None,
            });
        }

        let rhs_s = b_s + a_sc * (b_c / a_cc) + a_sg * (b_g / a_gg);
        let mut t_s = rhs_s / schur_s;
        let mut t_c = (b_c + a_cs * t_s) / a_cc;
        let mut t_g = (b_g + a_gs * t_s) / a_gg;

        // Iterative refinement / Newton verification against solver.abs_tol, rel_tol, max_iters.
        let mut last_res = f64::INFINITY;
        let mut converged = false;
        for iter in 1..=solver.max_iters {
            if !t_c.is_finite() || !t_g.is_finite() || !t_s.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite thermal iterate produced".to_owned(),
                    iter,
                    residual: None,
                });
            }

            let fc = (cpu_power_w - g_cs * (t_c - t_s)) / p.c_cpu_j_per_k;
            let fg = (gpu_power_w - g_gs * (t_g - t_s)) / p.c_gpu_j_per_k;
            let fs = (g_cs * (t_c - t_s) + g_gs * (t_g - t_s) - g_sa * (t_s - ambient_temp_c))
                / p.c_sink_j_per_k;

            let rc = t_c - cpu_temp_c - dt_s * fc;
            let rg = t_g - gpu_temp_c - dt_s * fg;
            let rs = t_s - heatsink_temp_c - dt_s * fs;

            if !rc.is_finite() || !rg.is_finite() || !rs.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite Backward Euler residual".to_owned(),
                    iter,
                    residual: None,
                });
            }
            let max_res = rc.abs().max(rg.abs()).max(rs.abs());
            last_res = max_res;

            let scale = t_c
                .abs()
                .max(t_g.abs())
                .max(t_s.abs())
                .max(cpu_temp_c.abs())
                .max(gpu_temp_c.abs())
                .max(heatsink_temp_c.abs());
            let tol = solver.abs_tol + solver.rel_tol * scale;
            if !tol.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite thermal tolerance overflow".to_owned(),
                    iter,
                    residual: max_res.is_finite().then_some(max_res),
                });
            }
            if max_res <= tol {
                converged = true;
                break;
            }

            // One Schur-complement Newton correction step on the residual.
            let drhs_s = rs + a_sc * (rc / a_cc) + a_sg * (rg / a_gg);
            let dt_sink = drhs_s / schur_s;
            let dt_cpu = (rc + a_cs * dt_sink) / a_cc;
            let dt_gpu = (rg + a_gs * dt_sink) / a_gg;

            t_s -= dt_sink;
            t_c -= dt_cpu;
            t_g -= dt_gpu;
        }

        if !converged {
            return Err(SolverError::SolverNonConvergence {
                reason: format!(
                    "coupled 3-node Backward Euler exceeded max_iters ({})",
                    solver.max_iters
                ),
                iter: solver.max_iters,
                residual: if last_res.is_finite() {
                    Some(canonicalize_f64(last_res))
                } else {
                    None
                },
            });
        }

        Ok((
            canonicalize_f64(t_c),
            canonicalize_f64(t_g),
            canonicalize_f64(t_s),
        ))
    }

    /// Advances the coupled 3-node thermal network (CPU, dGPU, shared heatsink) by `dt_s`
    /// using an implicit Backward Euler step verified against `solver` tolerances.
    fn step_dt_validated(
        &mut self,
        solver: &BackwardEulerSolver,
        dt_s: f64,
        r_sink_amb: f64,
    ) -> Result<PlantStepOutput, SolverError> {
        let p = self.params;
        let g_cs = 1.0 / p.r_cpu_to_sink_k_per_w;
        let g_gs = 1.0 / p.r_gpu_to_sink_k_per_w;
        let g_sa = 1.0 / r_sink_amb;

        let (t_c, t_g, t_s) = Self::step_3node_precomputed(
            p,
            self.cpu_power_w,
            self.gpu_power_w,
            self.ambient_temp_c,
            g_cs,
            g_gs,
            g_sa,
            self.cpu_temp_c,
            self.gpu_temp_c,
            self.heatsink_temp_c,
            solver,
            dt_s,
        )?;

        let prev_cpu = canonicalize_f64(self.cpu_temp_c);
        let prev_gpu = canonicalize_f64(self.gpu_temp_c);
        self.cpu_temp_c = t_c;
        self.gpu_temp_c = t_g;
        self.heatsink_temp_c = t_s;
        self.total_substeps = self.total_substeps.saturating_add(1);

        Ok(PlantStepOutput {
            cpu_temp_c: self.cpu_temp_c,
            gpu_temp_c: self.gpu_temp_c,
            heatsink_temp_c: self.heatsink_temp_c,
            peak_cpu_temp_c: prev_cpu.max(self.cpu_temp_c),
            peak_gpu_temp_c: prev_gpu.max(self.gpu_temp_c),
            substeps_executed: 1,
        })
    }

    pub fn step_dt(
        &mut self,
        solver: &BackwardEulerSolver,
        dt_s: f64,
    ) -> Result<PlantStepOutput, SolverError> {
        if !dt_s.is_finite() || dt_s <= 0.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: format!("non-finite or non-positive dt_s={dt_s}"),
                iter: 0,
                residual: None,
            });
        }
        let r_sink_amb = self.validate_state_and_sink_resistance(solver)?;
        self.step_dt_validated(solver, dt_s, r_sink_amb)
    }

    /// Multi-rate integration splitting over `[start_boot_ns, end_boot_ns]` by
    /// `TimestampedActuatorEvent { boot_ns, change }` (`C08` / `ADR-15b`).
    ///
    /// Actuator changes take effect strictly *after* the sub-interval ending at `event.boot_ns`
    /// is integrated, preserving phase-boundary causality. Events outside
    /// `[start_boot_ns, end_boot_ns]` are rejected fail-closed.
    pub fn step_multi_rate(
        &mut self,
        solver: &BackwardEulerSolver,
        start_boot_ns: u64,
        end_boot_ns: u64,
        events: &[TimestampedActuatorEvent],
    ) -> Result<PlantStepOutput, SolverError> {
        if end_boot_ns < start_boot_ns {
            return Err(SolverError::SolverNonConvergence {
                reason: format!(
                    "multi-rate window inverted: start_boot_ns={start_boot_ns} > end_boot_ns={end_boot_ns}"
                ),
                iter: 0,
                residual: None,
            });
        }
        if start_boot_ns < self.last_boot_ns {
            return Err(SolverError::SolverNonConvergence {
                reason: format!(
                    "retrograde multi-rate window: start_boot_ns={start_boot_ns} < last_boot_ns={}",
                    self.last_boot_ns
                ),
                iter: 0,
                residual: None,
            });
        }

        if events.is_empty() {
            let mut peak_cpu = canonicalize_f64(self.cpu_temp_c);
            let mut peak_gpu = canonicalize_f64(self.gpu_temp_c);
            let substeps_executed = if end_boot_ns > start_boot_ns {
                let dt_s = ((end_boot_ns - start_boot_ns) as f64) * 1e-9;
                let out = self.step_dt(solver, dt_s)?;
                if out.cpu_temp_c > peak_cpu {
                    peak_cpu = out.cpu_temp_c;
                }
                if out.gpu_temp_c > peak_gpu {
                    peak_gpu = out.gpu_temp_c;
                }
                out.substeps_executed
            } else {
                self.validate_state(solver)?;
                0
            };
            self.last_boot_ns = end_boot_ns;
            return Ok(PlantStepOutput {
                cpu_temp_c: canonicalize_f64(self.cpu_temp_c),
                gpu_temp_c: canonicalize_f64(self.gpu_temp_c),
                heatsink_temp_c: canonicalize_f64(self.heatsink_temp_c),
                peak_cpu_temp_c: canonicalize_f64(peak_cpu),
                peak_gpu_temp_c: canonicalize_f64(peak_gpu),
                substeps_executed,
            });
        }

        let mut is_sorted = true;
        let mut prev_ns = start_boot_ns;
        for (idx, ev) in events.iter().enumerate() {
            if ev.boot_ns < start_boot_ns || ev.boot_ns > end_boot_ns {
                return Err(SolverError::SolverNonConvergence {
                    reason: format!(
                        "actuator event boot_ns={} outside integration window [{}..={}]",
                        ev.boot_ns, start_boot_ns, end_boot_ns
                    ),
                    iter: 0,
                    residual: None,
                });
            }
            if idx > 0 && ev.boot_ns < prev_ns {
                is_sorted = false;
            }
            prev_ns = ev.boot_ns;
        }

        let mut next = self.clone();
        let mut r_sink_amb = next.validate_state_and_sink_resistance(solver)?;

        let mut cursor = start_boot_ns;
        let mut substeps_executed = 0u64;
        let mut peak_cpu = canonicalize_f64(next.cpu_temp_c);
        let mut peak_gpu = canonicalize_f64(next.gpu_temp_c);

        if is_sorted {
            for ev in events {
                if ev.boot_ns > cursor {
                    let dt_s = ((ev.boot_ns - cursor) as f64) * 1e-9;
                    let out = next.step_dt_validated(solver, dt_s, r_sink_amb)?;
                    substeps_executed = substeps_executed.saturating_add(out.substeps_executed);
                    if out.cpu_temp_c > peak_cpu {
                        peak_cpu = out.cpu_temp_c;
                    }
                    if out.gpu_temp_c > peak_gpu {
                        peak_gpu = out.gpu_temp_c;
                    }
                    cursor = ev.boot_ns;
                }
                next.apply_change(&ev.change);
                r_sink_amb = next.validate_state_and_sink_resistance(solver)?;
            }
        } else {
            let mut order: Vec<usize> = (0..events.len()).collect();
            order.sort_by_key(|&i| events[i].boot_ns);
            for idx in order {
                let ev = &events[idx];
                if ev.boot_ns > cursor {
                    let dt_s = ((ev.boot_ns - cursor) as f64) * 1e-9;
                    let out = next.step_dt_validated(solver, dt_s, r_sink_amb)?;
                    substeps_executed = substeps_executed.saturating_add(out.substeps_executed);
                    if out.cpu_temp_c > peak_cpu {
                        peak_cpu = out.cpu_temp_c;
                    }
                    if out.gpu_temp_c > peak_gpu {
                        peak_gpu = out.gpu_temp_c;
                    }
                    cursor = ev.boot_ns;
                }
                next.apply_change(&ev.change);
                r_sink_amb = next.validate_state_and_sink_resistance(solver)?;
            }
        }

        if end_boot_ns > cursor {
            let dt_s = ((end_boot_ns - cursor) as f64) * 1e-9;
            let out = next.step_dt_validated(solver, dt_s, r_sink_amb)?;
            substeps_executed = substeps_executed.saturating_add(out.substeps_executed);
            if out.cpu_temp_c > peak_cpu {
                peak_cpu = out.cpu_temp_c;
            }
            if out.gpu_temp_c > peak_gpu {
                peak_gpu = out.gpu_temp_c;
            }
        }
        next.last_boot_ns = end_boot_ns;
        *self = next;

        Ok(PlantStepOutput {
            cpu_temp_c: canonicalize_f64(self.cpu_temp_c),
            gpu_temp_c: canonicalize_f64(self.gpu_temp_c),
            heatsink_temp_c: canonicalize_f64(self.heatsink_temp_c),
            peak_cpu_temp_c: canonicalize_f64(peak_cpu),
            peak_gpu_temp_c: canonicalize_f64(peak_gpu),
            substeps_executed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn step_rk4_3node_precomputed(
        p: ThermalPlantParams,
        cpu_power_w: f64,
        gpu_power_w: f64,
        ambient_temp_c: f64,
        g_cs: f64,
        g_gs: f64,
        g_sa: f64,
        cpu_temp_c: f64,
        gpu_temp_c: f64,
        heatsink_temp_c: f64,
        dt_s: f64,
    ) -> Result<(f64, f64, f64), SolverError> {
        let inv_cc = 1.0 / p.c_cpu_j_per_k;
        let inv_cg = 1.0 / p.c_gpu_j_per_k;
        let inv_cs = 1.0 / p.c_sink_j_per_k;
        let deriv = |tc: f64, tg: f64, ts: f64| -> (f64, f64, f64) {
            let q_cs = g_cs * (tc - ts);
            let q_gs = g_gs * (tg - ts);
            let q_sa = g_sa * (ts - ambient_temp_c);
            (
                (cpu_power_w - q_cs) * inv_cc,
                (gpu_power_w - q_gs) * inv_cg,
                (q_cs + q_gs - q_sa) * inv_cs,
            )
        };

        let k1 = deriv(cpu_temp_c, gpu_temp_c, heatsink_temp_c);
        let half_dt = 0.5 * dt_s;
        let k2 = deriv(
            cpu_temp_c + half_dt * k1.0,
            gpu_temp_c + half_dt * k1.1,
            heatsink_temp_c + half_dt * k1.2,
        );
        let k3 = deriv(
            cpu_temp_c + half_dt * k2.0,
            gpu_temp_c + half_dt * k2.1,
            heatsink_temp_c + half_dt * k2.2,
        );
        let k4 = deriv(
            cpu_temp_c + dt_s * k3.0,
            gpu_temp_c + dt_s * k3.1,
            heatsink_temp_c + dt_s * k3.2,
        );
        let scale = dt_s / 6.0;
        let t_c = cpu_temp_c + scale * (k1.0 + 2.0 * k2.0 + 2.0 * k3.0 + k4.0);
        let t_g = gpu_temp_c + scale * (k1.1 + 2.0 * k2.1 + 2.0 * k3.1 + k4.1);
        let t_s = heatsink_temp_c + scale * (k1.2 + 2.0 * k2.2 + 2.0 * k3.2 + k4.2);
        if !t_c.is_finite() || !t_g.is_finite() || !t_s.is_finite() {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite RK4 thermal margin state".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        Ok((
            canonicalize_f64(t_c),
            canonicalize_f64(t_g),
            canonicalize_f64(t_s),
        ))
    }

    /// Computes `thermal_margin` (seconds until either CPU reaches `critical_cpu_c` or
    /// dGPU reaches `critical_gpu_c` under the current envelope/adversarial profile) and
    /// checks Contract `C03`:
    /// `T_deadman + latency_to_safe + uncertainty < thermal_margin`.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_thermal_margin(
        &self,
        solver: &BackwardEulerSolver,
        deadman_timeout_s: f64,
        latency_to_safe_s: f64,
        uncertainty_s: f64,
        critical_cpu_c: f64,
        critical_gpu_c: f64,
        step_s: f64,
        max_horizon_s: f64,
    ) -> Result<ThermalMarginReport, SolverError> {
        let non_neg = [
            deadman_timeout_s,
            latency_to_safe_s,
            uncertainty_s,
            critical_cpu_c,
            critical_gpu_c,
        ];
        if non_neg.iter().any(|v| !v.is_finite() || *v < 0.0)
            || !step_s.is_finite()
            || step_s <= 0.0
            || !max_horizon_s.is_finite()
            || max_horizon_s <= 0.0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "invalid thermal margin evaluation parameters".to_owned(),
                iter: 0,
                residual: None,
            });
        }

        let r_sink_amb = self.validate_state_and_sink_resistance(solver)?;

        let required_budget_s =
            canonicalize_f64(deadman_timeout_s + latency_to_safe_s + uncertainty_s);
        if !required_budget_s.is_finite() {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite required_budget_s overflow".to_owned(),
                iter: 0,
                residual: None,
            });
        }

        if self.cpu_temp_c >= critical_cpu_c {
            return Ok(ThermalMarginReport {
                deadman_timeout_s: canonicalize_f64(deadman_timeout_s),
                latency_to_safe_s: canonicalize_f64(latency_to_safe_s),
                uncertainty_s: canonicalize_f64(uncertainty_s),
                required_budget_s,
                thermal_margin_s: 0.0,
                critical_node: Some(ThermalNode::Cpu),
                satisfied: false,
            });
        }
        if self.gpu_temp_c >= critical_gpu_c {
            return Ok(ThermalMarginReport {
                deadman_timeout_s: canonicalize_f64(deadman_timeout_s),
                latency_to_safe_s: canonicalize_f64(latency_to_safe_s),
                uncertainty_s: canonicalize_f64(uncertainty_s),
                required_budget_s,
                thermal_margin_s: 0.0,
                critical_node: Some(ThermalNode::Gpu),
                satisfied: false,
            });
        }

        let p = self.params;
        let g_cs = 1.0 / p.r_cpu_to_sink_k_per_w;
        let g_gs = 1.0 / p.r_gpu_to_sink_k_per_w;
        let g_sa = 1.0 / r_sink_amb;
        let min_tau = (p.r_cpu_to_sink_k_per_w * p.c_cpu_j_per_k)
            .min(p.r_gpu_to_sink_k_per_w * p.c_gpu_j_per_k)
            .min(p.c_sink_j_per_k / (g_cs + g_gs + g_sa));
        if !min_tau.is_finite() || min_tau <= 0.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: format!(
                    "non-positive or non-finite thermal time constant (min_tau={min_tau})"
                ),
                iter: 0,
                residual: None,
            });
        }
        let eff_step_s = step_s.min(0.05 * min_tau);
        let needed_steps = (max_horizon_s / eff_step_s).ceil();
        if !needed_steps.is_finite() || needed_steps > 1_000_000.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: format!(
                    "thermal margin horizon exceeds 1_000_000 steps (needed={needed_steps})"
                ),
                iter: 0,
                residual: None,
            });
        }
        let max_steps = needed_steps as u64;

        // Exact infinity-norm ||A||_inf of the 3-node Metzler thermal Jacobian.
        let a_inf = (2.0 * g_cs / p.c_cpu_j_per_k)
            .max(2.0 * g_gs / p.c_gpu_j_per_k)
            .max((2.0 * g_cs + 2.0 * g_gs + g_sa) / p.c_sink_j_per_k);
        if !a_inf.is_finite() || a_inf <= 0.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: format!("non-positive or non-finite thermal Jacobian norm (a_inf={a_inf})"),
                iter: 0,
                residual: None,
            });
        }

        // Rigorous 1-step RK4 local truncation + floating-point rounding error bound (R5-P1-1):
        // For linear autonomous T' = A T + b with h * ||A||_inf <= 0.1 < 6,
        // ||e^{hA} - sum_{k=0}^4 (hA)^k/k!|| * ||T(0)-T_eq|| <= (h*||A||_inf)^4 * h * ||T'(0)||_inf / 100.
        let local_rk4_err = |c0: f64, g0: f64, s0: f64, h: f64| -> Result<f64, SolverError> {
            let d1_c = (self.cpu_power_w - g_cs * (c0 - s0)) / p.c_cpu_j_per_k;
            let d1_g = (self.gpu_power_w - g_gs * (g0 - s0)) / p.c_gpu_j_per_k;
            let d1_s = (g_cs * (c0 - s0) + g_gs * (g0 - s0) - g_sa * (s0 - self.ambient_temp_c))
                / p.c_sink_j_per_k;
            let d1_inf = d1_c.abs().max(d1_g.abs()).max(d1_s.abs());
            let q = h * a_inf;
            let scale = 1.0_f64
                .max(c0.abs())
                .max(g0.abs())
                .max(s0.abs())
                .max(self.ambient_temp_c.abs())
                .max(h * d1_inf);
            let err = (q * q * q * q) * h * d1_inf / 60.0 + 1e-11 * scale;
            if !err.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite RK4 local error bound".to_owned(),
                    iter: 0,
                    residual: None,
                });
            }
            Ok(err)
        };

        // Rigorous continuous-interval upper bound over [0, h] accounting for BOTH endpoint
        // global error bounds (err0, err1) and Peano curvature ||T''_exact(0)||_inf <= ||T''_hat(0)||_inf + ||A||_inf^2 * err0.
        let interval_upper = |c0: f64,
                              g0: f64,
                              s0: f64,
                              err0: f64,
                              c1: f64,
                              g1: f64,
                              err1: f64,
                              h: f64|
         -> Result<(f64, f64), SolverError> {
            let d1_c = (self.cpu_power_w - g_cs * (c0 - s0)) / p.c_cpu_j_per_k;
            let d1_g = (self.gpu_power_w - g_gs * (g0 - s0)) / p.c_gpu_j_per_k;
            let d1_s = (g_cs * (c0 - s0) + g_gs * (g0 - s0) - g_sa * (s0 - self.ambient_temp_c))
                / p.c_sink_j_per_k;

            let d2_c = -g_cs * (d1_c - d1_s) / p.c_cpu_j_per_k;
            let d2_g = -g_gs * (d1_g - d1_s) / p.c_gpu_j_per_k;
            let d2_s =
                (g_cs * (d1_c - d1_s) + g_gs * (d1_g - d1_s) - g_sa * d1_s) / p.c_sink_j_per_k;
            let d2_inf = d2_c.abs().max(d2_g.abs()).max(d2_s.abs()) + a_inf * a_inf * err0;

            let peano_pad = 0.125 * h * h * d2_inf;
            let cu = (c0 + err0).max(c1 + err1) + peano_pad;
            let gu = (g0 + err0).max(g1 + err1) + peano_pad;
            if !cu.is_finite() || !gu.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite thermal interval upper bound".to_owned(),
                    iter: 0,
                    residual: None,
                });
            }
            Ok((cu, gu))
        };

        let mut probe_cpu = self.cpu_temp_c;
        let mut probe_gpu = self.gpu_temp_c;
        let mut probe_sink = self.heatsink_temp_c;
        let mut global_err_c = 0.0_f64;
        let mut elapsed_s = 0.0_f64;
        let mut critical_node = None;
        let mut total_subdiv_nodes: usize = 0;
        const MAX_TOTAL_SUBDIV_NODES: usize = 32_768;

        struct SubInterval {
            t0: f64,
            h: f64,
            c0: f64,
            g0: f64,
            s0: f64,
            err0: f64,
            c1: f64,
            g1: f64,
            err1: f64,
            depth: u8,
        }
        let mut stack: Vec<SubInterval> = Vec::new();

        for step_idx in 0..max_steps {
            let prev_cpu = probe_cpu;
            let prev_gpu = probe_gpu;
            let prev_sink = probe_sink;
            let prev_err = global_err_c;
            let next_elapsed = (((step_idx + 1) as f64) * eff_step_s).min(max_horizon_s);
            let dt = next_elapsed - elapsed_s;
            if dt <= 0.0 {
                break;
            }
            let (next_cpu, next_gpu, next_sink) = Self::step_rk4_3node_precomputed(
                p,
                self.cpu_power_w,
                self.gpu_power_w,
                self.ambient_temp_c,
                g_cs,
                g_gs,
                g_sa,
                probe_cpu,
                probe_gpu,
                probe_sink,
                dt,
            )?;
            let step_err = local_rk4_err(prev_cpu, prev_gpu, prev_sink, dt)?;
            let next_err = prev_err + step_err;

            let (step_cpu_upper, step_gpu_upper) = interval_upper(
                prev_cpu, prev_gpu, prev_sink, prev_err, next_cpu, next_gpu, next_err, dt,
            )?;

            if step_cpu_upper >= critical_cpu_c || step_gpu_upper >= critical_gpu_c {
                // Iterative left-first branch-and-bound over [0, dt] with recomputed right
                // endpoints and tracked global error bounds (R5-P1-1, R5-P1-2).
                const MAX_SUBDIV_DEPTH: u8 = 28;
                const MIN_SUBDIV_DT_S: f64 = 1e-7;

                stack.clear();
                if stack.capacity() == 0 {
                    stack.reserve(32);
                }
                stack.push(SubInterval {
                    t0: 0.0,
                    h: dt,
                    c0: prev_cpu,
                    g0: prev_gpu,
                    s0: prev_sink,
                    err0: prev_err,
                    c1: next_cpu,
                    g1: next_gpu,
                    err1: next_err,
                    depth: 0,
                });

                let mut found: Option<(f64, ThermalNode)> = None;

                while let Some(seg) = stack.pop() {
                    total_subdiv_nodes += 1;
                    let c0_hit = seg.c0 + seg.err0 >= critical_cpu_c;
                    let g0_hit = seg.g0 + seg.err0 >= critical_gpu_c;
                    if c0_hit || g0_hit {
                        let node = if c0_hit {
                            ThermalNode::Cpu
                        } else {
                            ThermalNode::Gpu
                        };
                        found = Some((seg.t0, node));
                        break;
                    }

                    let (cu, gu) = interval_upper(
                        seg.c0, seg.g0, seg.s0, seg.err0, seg.c1, seg.g1, seg.err1, seg.h,
                    )?;
                    let cpu_may_hit = cu >= critical_cpu_c;
                    let gpu_may_hit = gu >= critical_gpu_c;
                    if !cpu_may_hit && !gpu_may_hit {
                        continue;
                    }

                    if seg.h <= MIN_SUBDIV_DT_S
                        || seg.depth >= MAX_SUBDIV_DEPTH
                        || total_subdiv_nodes >= MAX_TOTAL_SUBDIV_NODES
                    {
                        // Fail closed at the left endpoint of the unresolved straddling interval.
                        let node = if !cpu_may_hit {
                            ThermalNode::Gpu
                        } else if !gpu_may_hit {
                            ThermalNode::Cpu
                        } else {
                            let cpu_excess = cu - critical_cpu_c;
                            let gpu_excess = gu - critical_gpu_c;
                            if gpu_excess > cpu_excess {
                                ThermalNode::Gpu
                            } else {
                                ThermalNode::Cpu
                            }
                        };
                        found = Some((seg.t0, node));
                        break;
                    }

                    let half = 0.5 * seg.h;
                    let right_h = seg.h - half;
                    let (mc, mg, ms) = Self::step_rk4_3node_precomputed(
                        p,
                        self.cpu_power_w,
                        self.gpu_power_w,
                        self.ambient_temp_c,
                        g_cs,
                        g_gs,
                        g_sa,
                        seg.c0,
                        seg.g0,
                        seg.s0,
                        half,
                    )?;
                    let err_mid = seg.err0 + local_rk4_err(seg.c0, seg.g0, seg.s0, half)?;
                    // Recompute right endpoint from midpoint at halved step so its error bound
                    // shrinks rigorously instead of inheriting coarse outer-step error (R5-P1-2).
                    let (rc, rg, _rs) = Self::step_rk4_3node_precomputed(
                        p,
                        self.cpu_power_w,
                        self.gpu_power_w,
                        self.ambient_temp_c,
                        g_cs,
                        g_gs,
                        g_sa,
                        mc,
                        mg,
                        ms,
                        right_h,
                    )?;
                    let err_right = err_mid + local_rk4_err(mc, mg, ms, right_h)?;

                    // Push right half first so left half is popped and explored first.
                    stack.push(SubInterval {
                        t0: seg.t0 + half,
                        h: right_h,
                        c0: mc,
                        g0: mg,
                        s0: ms,
                        err0: err_mid,
                        c1: rc,
                        g1: rg,
                        err1: err_right,
                        depth: seg.depth + 1,
                    });
                    stack.push(SubInterval {
                        t0: seg.t0,
                        h: half,
                        c0: seg.c0,
                        g0: seg.g0,
                        s0: seg.s0,
                        err0: seg.err0,
                        c1: mc,
                        g1: mg,
                        err1: err_mid,
                        depth: seg.depth + 1,
                    });
                }

                if let Some((local_t_lo, hit_node)) = found {
                    // Because `interval_upper` already includes the accumulated global RK4 error
                    // bound `err0`/`err1` and curvature pad, `elapsed_s + local_t_lo` is a
                    // rigorous lower bound on the true earliest crossing time even at flat peaks.
                    let t_lo = elapsed_s + local_t_lo;
                    if !t_lo.is_finite() {
                        return Err(SolverError::SolverNonConvergence {
                            reason: "non-finite thermal margin elapsed_s".to_owned(),
                            iter: 0,
                            residual: None,
                        });
                    }
                    elapsed_s = canonicalize_f64((t_lo - 1e-6_f64.max(t_lo * 1e-12)).max(0.0));
                    critical_node = Some(hit_node);
                    break;
                }
            }

            probe_cpu = next_cpu;
            probe_gpu = next_gpu;
            probe_sink = next_sink;
            global_err_c = next_err;

            elapsed_s = canonicalize_f64(next_elapsed);
            if elapsed_s >= max_horizon_s {
                break;
            }
        }

        let thermal_margin_s = canonicalize_f64(elapsed_s);
        Ok(ThermalMarginReport {
            deadman_timeout_s: canonicalize_f64(deadman_timeout_s),
            latency_to_safe_s: canonicalize_f64(latency_to_safe_s),
            uncertainty_s: canonicalize_f64(uncertainty_s),
            required_budget_s,
            thermal_margin_s,
            critical_node,
            satisfied: required_budget_s < thermal_margin_s,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coupled_two_node_heatsink_transfers_heat_between_cpu_and_gpu() {
        let solver = BackwardEulerSolver::default();
        let mut plant = AdversarialPlantEnvelope::new(ThermalPlantParams::default(), 25.0);
        plant.cpu_power_w = 0.0;
        plant.gpu_power_w = 120.0;
        plant.fan_duty_pct = 20;

        for _ in 0..80 {
            plant.step_dt(&solver, 0.25).unwrap();
        }

        assert!(plant.gpu_temp_c > plant.heatsink_temp_c);
        assert!(plant.heatsink_temp_c > 25.0);
        // Even at 0 W CPU power, shared heatsink warming pulls CPU above ambient.
        assert!(plant.cpu_temp_c > 30.0);
    }

    #[test]
    fn adversarial_profiles_degrade_thermal_headroom_monotonically() {
        let solver = BackwardEulerSolver::default();

        let mut nominal = AdversarialPlantEnvelope {
            cpu_power_w: 85.0,
            gpu_power_w: 110.0,
            fan_duty_pct: 100,
            pump_duty_pct: 100,
            ..Default::default()
        };

        let mut dusty = nominal.clone();
        dusty.apply_profile(AdversarialProfile::DustCloggedHeatsink {
            resistance_multiplier: 1.8,
        });

        let mut fan_stuck = nominal.clone();
        fan_stuck.apply_profile(AdversarialProfile::FanStuckZero);

        let mut pump_failed = nominal.clone();
        pump_failed.apply_profile(AdversarialProfile::PumpFailure);

        let mut hot_room = nominal.clone();
        hot_room.apply_profile(AdversarialProfile::WorstCaseAmbient {
            ambient_temp_c: 42.0,
        });

        for _ in 0..60 {
            nominal.step_dt(&solver, 0.25).unwrap();
            dusty.step_dt(&solver, 0.25).unwrap();
            fan_stuck.step_dt(&solver, 0.25).unwrap();
            pump_failed.step_dt(&solver, 0.25).unwrap();
            hot_room.step_dt(&solver, 0.25).unwrap();
        }

        assert!(dusty.cpu_temp_c > nominal.cpu_temp_c);
        assert!(fan_stuck.cpu_temp_c > nominal.cpu_temp_c);
        assert!(pump_failed.cpu_temp_c > nominal.cpu_temp_c);
        assert!(hot_room.cpu_temp_c > nominal.cpu_temp_c);
    }

    #[test]
    fn multi_rate_splitting_applies_actuator_changes_strictly_at_boot_ns_boundary() {
        let solver = BackwardEulerSolver::default();
        let mut split_plant = AdversarialPlantEnvelope {
            cpu_power_w: 90.0,
            gpu_power_w: 80.0,
            fan_duty_pct: 0,
            ..Default::default()
        };

        let mut manual_plant = split_plant.clone();

        // Single multi-rate window [0, 2s] with fan ramp at 0.5s and load step at 1.25s.
        let events = vec![
            TimestampedActuatorEvent {
                boot_ns: 1_250_000_000,
                change: ActuatorChange::ApplyProfile(AdversarialProfile::SuddenLoadStep {
                    cpu_power_w: 130.0,
                    gpu_power_w: 140.0,
                }),
            },
            TimestampedActuatorEvent {
                boot_ns: 500_000_000,
                change: ActuatorChange::FanDutyPct(100),
            },
        ];

        let out = split_plant
            .step_multi_rate(&solver, 0, 2_000_000_000, &events)
            .unwrap();
        assert_eq!(out.substeps_executed, 3);

        // Equivalent manual sequence strictly respecting phase boundaries.
        manual_plant.step_dt(&solver, 0.5).unwrap();
        manual_plant.fan_duty_pct = 100;
        manual_plant.step_dt(&solver, 0.75).unwrap();
        manual_plant.apply_profile(AdversarialProfile::SuddenLoadStep {
            cpu_power_w: 130.0,
            gpu_power_w: 140.0,
        });
        manual_plant.step_dt(&solver, 0.75).unwrap();

        assert_eq!(
            split_plant.cpu_temp_c.to_bits(),
            manual_plant.cpu_temp_c.to_bits()
        );
        assert_eq!(
            split_plant.gpu_temp_c.to_bits(),
            manual_plant.gpu_temp_c.to_bits()
        );
        assert_eq!(
            split_plant.heatsink_temp_c.to_bits(),
            manual_plant.heatsink_temp_c.to_bits()
        );
    }

    #[test]
    fn thermal_margin_checks_c03_deadman_inequality() {
        let solver = BackwardEulerSolver::default();

        // Moderate load with active fan: thermal_margin easily exceeds 15s + 1.5s + 2.0s = 18.5s.
        let safe_plant = AdversarialPlantEnvelope {
            cpu_power_w: 55.0,
            gpu_power_w: 40.0,
            fan_duty_pct: 85,
            ..Default::default()
        };
        let safe_rep = safe_plant
            .evaluate_thermal_margin(&solver, 15.0, 1.5, 2.0, 105.0, 95.0, 0.25, 60.0)
            .unwrap();
        assert!(safe_rep.satisfied);
        assert!(safe_rep.thermal_margin_s > safe_rep.required_budget_s);

        // Extreme adversarial load with FanStuckZero + hot ambient: violates C03 budget!
        let mut unsafe_plant = AdversarialPlantEnvelope {
            cpu_temp_c: 78.0,
            gpu_temp_c: 72.0,
            heatsink_temp_c: 65.0,
            ..Default::default()
        };
        unsafe_plant.apply_profile(AdversarialProfile::WorstCaseAmbient {
            ambient_temp_c: 42.0,
        });
        unsafe_plant.apply_profile(AdversarialProfile::FanStuckZero);
        unsafe_plant.apply_profile(AdversarialProfile::SuddenLoadStep {
            cpu_power_w: 145.0,
            gpu_power_w: 150.0,
        });
        let unsafe_rep = unsafe_plant
            .evaluate_thermal_margin(&solver, 15.0, 1.5, 2.0, 105.0, 95.0, 0.1, 60.0)
            .unwrap();
        assert!(!unsafe_rep.satisfied);
        assert!(unsafe_rep.critical_node.is_some());
        assert!(unsafe_rep.thermal_margin_s < unsafe_rep.required_budget_s);
    }

    #[test]
    fn invalid_plant_params_fail_closed_with_solver_non_convergence() {
        let solver = BackwardEulerSolver::default();
        let mut plant = AdversarialPlantEnvelope::default();
        plant.params.c_cpu_j_per_k = 0.0;
        let err = plant.step_dt(&solver, 0.1).unwrap_err();
        assert!(matches!(err, SolverError::SolverNonConvergence { .. }));

        let mut plant2 = AdversarialPlantEnvelope {
            cpu_power_w: f64::NAN,
            ..Default::default()
        };
        let err2 = plant2.step_dt(&solver, 0.1).unwrap_err();
        assert!(matches!(err2, SolverError::SolverNonConvergence { .. }));
    }

    #[test]
    fn step_multi_rate_is_atomic_and_validates_zero_dt_and_end_boundary() {
        let solver = BackwardEulerSolver::default();
        let mut plant = AdversarialPlantEnvelope::default();
        let before = plant.clone();

        // Zero-dt window with invalid state must fail closed.
        let mut bad_plant = AdversarialPlantEnvelope {
            cpu_temp_c: f64::NAN,
            ..Default::default()
        };
        assert!(bad_plant.step_multi_rate(&solver, 100, 100, &[]).is_err());

        // End-boundary event introducing invalid state must fail closed AND leave plant unchanged.
        let events = vec![
            TimestampedActuatorEvent {
                boot_ns: 500_000_000,
                change: ActuatorChange::CpuPowerW(80.0),
            },
            TimestampedActuatorEvent {
                boot_ns: 1_000_000_000,
                change: ActuatorChange::CpuPowerW(-5.0),
            },
        ];
        assert!(plant
            .step_multi_rate(&solver, 0, 1_000_000_000, &events)
            .is_err());
        assert_eq!(plant, before, "failed step_multi_rate must not mutate self");
    }

    #[test]
    fn evaluate_thermal_margin_validates_state_budget_and_step_limit() {
        let solver = BackwardEulerSolver::default();
        let inf_plant = AdversarialPlantEnvelope {
            cpu_temp_c: f64::INFINITY,
            ..Default::default()
        };
        assert!(inf_plant
            .evaluate_thermal_margin(&solver, 15.0, 2.0, 1.0, 105.0, 95.0, 0.25, 60.0)
            .is_err());

        let normal = AdversarialPlantEnvelope::default();
        assert!(normal
            .evaluate_thermal_margin(&solver, f64::MAX, f64::MAX, 1.0, 105.0, 95.0, 0.25, 60.0)
            .is_err());
        assert!(normal
            .evaluate_thermal_margin(&solver, 15.0, 2.0, 1.0, 105.0, 95.0, 1e-6, 10.0)
            .is_err());
    }

    #[test]
    fn reset_profiles_restores_ambient_and_power_and_rejects_sub_unit_dust() {
        let mut plant = AdversarialPlantEnvelope::default();
        let nom_amb = plant.ambient_temp_c;
        let nom_cpu = plant.cpu_power_w;
        let nom_gpu = plant.gpu_power_w;

        plant.apply_profile(AdversarialProfile::WorstCaseAmbient {
            ambient_temp_c: 45.0,
        });
        plant.apply_profile(AdversarialProfile::SuddenLoadStep {
            cpu_power_w: 140.0,
            gpu_power_w: 150.0,
        });
        assert_eq!(plant.ambient_temp_c, 45.0);
        assert_eq!(plant.cpu_power_w, 140.0);

        plant.apply_profile(AdversarialProfile::Nominal);
        assert_eq!(plant.ambient_temp_c, nom_amb);
        assert_eq!(plant.cpu_power_w, nom_cpu);
        assert_eq!(plant.gpu_power_w, nom_gpu);

        plant.dust_resistance_multiplier = 0.5;
        assert!(plant.effective_sink_resistance().is_err());
    }

    #[test]
    fn f47_thermal_margin_is_strictly_conservative_vs_fine_rk4_reference() {
        let solver = BackwardEulerSolver::default();
        let mut plant = AdversarialPlantEnvelope {
            cpu_temp_c: 78.0,
            gpu_temp_c: 72.0,
            heatsink_temp_c: 65.0,
            ..Default::default()
        };
        plant.apply_profile(AdversarialProfile::WorstCaseAmbient {
            ambient_temp_c: 42.0,
        });
        plant.apply_profile(AdversarialProfile::FanStuckZero);
        plant.apply_profile(AdversarialProfile::SuddenLoadStep {
            cpu_power_w: 145.0,
            gpu_power_w: 150.0,
        });

        let critical_cpu_c = 105.0;
        let critical_gpu_c = 95.0;

        // Compute fine-grid independent RK4 reference crossing time with dt = 1e-4 s.
        let p = plant.params;
        let r_sa = plant.effective_sink_resistance().unwrap();
        let g_cs = 1.0 / p.r_cpu_to_sink_k_per_w;
        let g_gs = 1.0 / p.r_gpu_to_sink_k_per_w;
        let g_sa = 1.0 / r_sa;
        let dt_ref = 1e-4_f64;
        let mut tc = plant.cpu_temp_c;
        let mut tg = plant.gpu_temp_c;
        let mut ts = plant.heatsink_temp_c;
        let mut t_ref = 0.0_f64;
        let mut ref_crossing_s = None;
        for step in 0..600_000u64 {
            let (ntc, ntg, nts) = AdversarialPlantEnvelope::step_rk4_3node_precomputed(
                p,
                plant.cpu_power_w,
                plant.gpu_power_w,
                plant.ambient_temp_c,
                g_cs,
                g_gs,
                g_sa,
                tc,
                tg,
                ts,
                dt_ref,
            )
            .unwrap();
            let next_t = ((step + 1) as f64) * dt_ref;
            let cpu_hit = ntc >= critical_cpu_c;
            let gpu_hit = ntg >= critical_gpu_c;
            if cpu_hit || gpu_hit {
                let cpu_frac = if cpu_hit && ntc > tc {
                    ((critical_cpu_c - tc) / (ntc - tc)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let gpu_frac = if gpu_hit && ntg > tg {
                    ((critical_gpu_c - tg) / (ntg - tg)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let frac = match (cpu_hit, gpu_hit) {
                    (true, true) => cpu_frac.min(gpu_frac),
                    (true, false) => cpu_frac,
                    (false, true) => gpu_frac,
                    (false, false) => unreachable!(),
                };
                ref_crossing_s = Some(t_ref + frac * dt_ref);
                break;
            }
            tc = ntc;
            tg = ntg;
            ts = nts;
            t_ref = next_t;
        }
        let reference_rk4_crossing_time_s =
            ref_crossing_s.expect("reference RK4 must cross critical threshold");

        for step_s in [0.25_f64, 0.1_f64, 0.05_f64] {
            let reported = plant
                .evaluate_thermal_margin(
                    &solver,
                    15.0,
                    1.5,
                    2.0,
                    critical_cpu_c,
                    critical_gpu_c,
                    step_s,
                    60.0,
                )
                .unwrap();
            assert!(reported.critical_node.is_some());
            assert!(
                reported.thermal_margin_s <= reference_rk4_crossing_time_s,
                "step_s={step_s}: reported margin ({}) exceeded fine RK4 reference ({reference_rk4_crossing_time_s})",
                reported.thermal_margin_s
            );
            assert!(
                reference_rk4_crossing_time_s - reported.thermal_margin_s < 1e-3,
                "step_s={step_s}: reported margin ({}) too far below reference ({reference_rk4_crossing_time_s})",
                reported.thermal_margin_s
            );
        }
    }

    #[test]
    fn ucc17_non_monotonic_inter_step_cpu_excursion_detected_at_coarse_step() {
        // Exact UCC-17 reproducer: default RC params, CPU/GPU/sink = 99/25/99.5 C,
        // ambient = 25 C, zero power and zero cooling, limit = 99.003 C.
        // At dt = 0.27 s, both endpoints sit below 99.003 C, while the true continuous
        // trajectory crosses 99.003 C around t ~= 0.03885856 s before cooling back down.
        let solver = BackwardEulerSolver::default();
        let mut plant = AdversarialPlantEnvelope::new(ThermalPlantParams::default(), 25.0);
        plant.cpu_temp_c = 99.0;
        plant.gpu_temp_c = 25.0;
        plant.heatsink_temp_c = 99.5;
        plant.cpu_power_w = 0.0;
        plant.gpu_power_w = 0.0;
        plant.fan_duty_pct = 0;
        plant.pump_duty_pct = 0;

        let fine = plant
            .evaluate_thermal_margin(&solver, 0.05, 0.0, 0.0, 99.003, 100.0, 0.001, 0.27)
            .unwrap();
        assert_eq!(fine.critical_node, Some(ThermalNode::Cpu));
        assert!(!fine.satisfied);
        assert!(
            fine.thermal_margin_s > 0.035 && fine.thermal_margin_s <= 0.040,
            "fine reference crossing expected near 0.03885856 s, got {}",
            fine.thermal_margin_s
        );

        for coarse_step in [0.5_f64, 0.27_f64, 0.1_f64, 0.05_f64] {
            let coarse = plant
                .evaluate_thermal_margin(&solver, 0.05, 0.0, 0.0, 99.003, 100.0, coarse_step, 0.27)
                .unwrap();
            assert_eq!(
                coarse.critical_node,
                Some(ThermalNode::Cpu),
                "UCC-17: coarse step {coarse_step}s missed inter-step CPU excursion"
            );
            assert!(
                !coarse.satisfied,
                "UCC-17: coarse step {coarse_step}s must not return optimistic satisfied=true"
            );
            assert!(
                coarse.thermal_margin_s <= fine.thermal_margin_s + 1e-4,
                "UCC-17: coarse step {coarse_step}s margin ({}) exceeded fine reference ({})",
                coarse.thermal_margin_s,
                fine.thermal_margin_s
            );
        }

        // Safely above the transient peak (~99.005 C): must still report satisfied=true.
        let safe = plant
            .evaluate_thermal_margin(&solver, 0.05, 0.0, 0.0, 99.5, 100.0, 0.27, 0.27)
            .unwrap();
        assert_eq!(safe.critical_node, None);
        assert!(safe.satisfied);
    }

    #[test]
    fn ucc17_non_monotonic_inter_step_gpu_excursion_detected_at_coarse_step() {
        let solver = BackwardEulerSolver::default();
        let mut plant = AdversarialPlantEnvelope::new(ThermalPlantParams::default(), 25.0);
        plant.cpu_temp_c = 25.0;
        plant.gpu_temp_c = 99.0;
        plant.heatsink_temp_c = 99.5;
        plant.cpu_power_w = 0.0;
        plant.gpu_power_w = 0.0;
        plant.fan_duty_pct = 0;
        plant.pump_duty_pct = 0;

        let coarse = plant
            .evaluate_thermal_margin(&solver, 0.05, 0.0, 0.0, 100.0, 99.003, 0.27, 0.27)
            .unwrap();
        assert_eq!(coarse.critical_node, Some(ThermalNode::Gpu));
        assert!(!coarse.satisfied);
        assert!(coarse.thermal_margin_s < 0.05);
    }

    #[test]
    fn round1_r5_p1_1_flat_peak_global_rk4_error_never_false_safe() {
        let plant = AdversarialPlantEnvelope {
            cpu_temp_c: 25.0,
            gpu_temp_c: 200.0,
            heatsink_temp_c: 25.0,
            ambient_temp_c: 25.0,
            cpu_power_w: 0.0,
            gpu_power_w: 0.0,
            fan_duty_pct: 50,
            ..Default::default()
        };
        let solver = BackwardEulerSolver::default();

        // Find high-res peak CPU temperature (~65.966 C around t ~ 23.52 s) with fine step.
        let fine = plant
            .evaluate_thermal_margin(&solver, 1.0, 0.1, 0.05, 1000.0, 1000.0, 0.01, 60.0)
            .expect("fine horizon");
        assert!(fine.critical_node.is_none());

        // Compute exact reference peak CPU temp via fine RK4 (dt = 0.01s).
        let p = plant.params;
        let r_sa = plant
            .validate_state_and_sink_resistance(&solver)
            .expect("r_sa");
        let g_cs = 1.0 / p.r_cpu_to_sink_k_per_w;
        let g_gs = 1.0 / p.r_gpu_to_sink_k_per_w;
        let g_sa = 1.0 / r_sa;
        let (mut rc, mut rg, mut rs) = (plant.cpu_temp_c, plant.gpu_temp_c, plant.heatsink_temp_c);
        let mut peak_cpu = rc;
        for _ in 0..6000 {
            (rc, rg, rs) = AdversarialPlantEnvelope::step_rk4_3node_precomputed(
                p,
                0.0,
                0.0,
                plant.ambient_temp_c,
                g_cs,
                g_gs,
                g_sa,
                rc,
                rg,
                rs,
                0.01,
            )
            .expect("fine rk4 step");
            if rc > peak_cpu {
                peak_cpu = rc;
            }
        }
        // Threshold slightly below the flat peak: must detect crossing (never return 60.0s / None).
        let crit = peak_cpu - 1e-7;
        let report = plant
            .evaluate_thermal_margin(&solver, 1.0, 0.1, 0.05, crit, 1000.0, 0.27, 60.0)
            .expect("margin evaluation");
        assert_eq!(
            report.critical_node,
            Some(ThermalNode::Cpu),
            "flat-peak threshold below true peak must trigger crossing, got {report:?}"
        );
        assert!(
            report.thermal_margin_s < 60.0,
            "margin must be strictly below horizon, got {}",
            report.thermal_margin_s
        );
    }

    #[test]
    fn round1_r5_p1_2_right_subinterval_recomputed_endpoint_never_false_safe() {
        let plant = AdversarialPlantEnvelope {
            cpu_temp_c: 25.0,
            gpu_temp_c: 25.0,
            heatsink_temp_c: 25.0,
            ambient_temp_c: 42.0,
            cpu_power_w: 150.0,
            gpu_power_w: 0.0,
            ..Default::default()
        };
        let solver = BackwardEulerSolver::default();
        let report = plant
            .evaluate_thermal_margin(
                &solver,
                0.05,
                0.01,
                0.01,
                27.196395820225,
                1000.0,
                0.27,
                0.27,
            )
            .expect("step 0 margin");
        assert_eq!(
            report.critical_node,
            Some(ThermalNode::Cpu),
            "right-half crossing near step-0 endpoint must not be missed, got {report:?}"
        );
    }

    #[test]
    fn round2_r5_p2_1_extreme_power_step_ratio_rounding_floor_never_false_safe() {
        let params = ThermalPlantParams {
            c_cpu_j_per_k: 1.0,
            c_gpu_j_per_k: 1.0,
            c_sink_j_per_k: 1.0,
            r_cpu_to_sink_k_per_w: 1e10,
            r_gpu_to_sink_k_per_w: 1e10,
            r_sink_to_amb_base_k_per_w: 1e10,
            fan_cooling_gain: 0.0,
            pump_cooling_gain: 0.0,
        };
        let plant = AdversarialPlantEnvelope {
            params,
            cpu_temp_c: 25.0,
            gpu_temp_c: 25.0,
            heatsink_temp_c: 25.0,
            ambient_temp_c: 25.0,
            cpu_power_w: 1e20,
            gpu_power_w: 0.0,
            ..Default::default()
        };
        let solver = BackwardEulerSolver::default();
        let report = plant
            .evaluate_thermal_margin(
                &solver,
                0.0,
                0.0,
                0.0,
                100_000_000_000_024.99,
                1e18,
                1e-6,
                1e-6,
            )
            .expect("extreme power step margin evaluation must succeed");
        assert_eq!(
            report.critical_node,
            Some(ThermalNode::Cpu),
            "post-step magnitude h*d1_inf in rounding floor must prevent false-safe: {report:?}"
        );
        assert!(report.thermal_margin_s <= 1e-6);
    }

    #[test]
    fn sudden_load_step_single_and_dual_channel_overrides() {
        let mut plant = AdversarialPlantEnvelope::default();
        let orig_cpu = plant.cpu_power_w;
        let orig_gpu = plant.gpu_power_w;
        plant.apply_change(&ActuatorChange::ApplyProfile(
            AdversarialProfile::SuddenLoadStep {
                cpu_power_w: 95.0,
                gpu_power_w: 110.0,
            },
        ));
        assert!(plant.active_profiles.contains_key("sudden_load_step"));
        assert_eq!(plant.nominal_power_w, Some((orig_cpu, orig_gpu)));

        // Overriding only CPU keeps sudden_load_step active for GPU.
        plant.apply_change(&ActuatorChange::CpuPowerW(45.0));
        assert!(plant.active_profiles.contains_key("sudden_load_step"));
        assert_eq!(plant.nominal_power_w, Some((45.0, orig_gpu)));
        assert_eq!(plant.cpu_power_w, 45.0);
        assert_eq!(plant.gpu_power_w, 110.0);

        // Resetting restores GPU to orig_gpu while preserving overridden CPU power.
        plant.reset_profiles();
        assert!(!plant.active_profiles.contains_key("sudden_load_step"));
        assert_eq!(plant.nominal_power_w, None);
        assert_eq!(plant.cpu_power_w, 45.0);
        assert_eq!(plant.gpu_power_w, orig_gpu);

        // Overriding both channels clears both nominal_power_w and sudden_load_step.
        plant.apply_change(&ActuatorChange::ApplyProfile(
            AdversarialProfile::SuddenLoadStep {
                cpu_power_w: 95.0,
                gpu_power_w: 110.0,
            },
        ));
        plant.apply_change(&ActuatorChange::CpuPowerW(50.0));
        plant.apply_change(&ActuatorChange::GpuPowerW(60.0));
        assert!(!plant.active_profiles.contains_key("sudden_load_step"));
        assert_eq!(plant.nominal_power_w, None);
        assert_eq!(plant.cpu_power_w, 50.0);
        assert_eq!(plant.gpu_power_w, 60.0);
    }

    #[test]
    fn rc_a3_16_apply_change_canonicalizes_negative_zero_in_sudden_load_step() {
        let mut plant = AdversarialPlantEnvelope {
            cpu_power_w: -0.0,
            gpu_power_w: -0.0,
            ..Default::default()
        };
        plant.apply_profile(AdversarialProfile::SuddenLoadStep {
            cpu_power_w: 80.0,
            gpu_power_w: 0.0,
        });
        // Restoring CPU power while GPU is already equal (+0.0 == -0.0) must clear the overlay.
        plant.gpu_power_w = -0.0;
        plant.apply_change(&ActuatorChange::CpuPowerW(20.0));
        assert!(
            !plant.active_profiles.contains_key("sudden_load_step"),
            "-0.0 vs +0.0 on gpu_power_w must match nominal_power_w and clear sudden_load_step"
        );
        assert_eq!(plant.nominal_power_w, None);

        // Symmetric check on cpu_power_w (-0.0 vs +0.0) when overriding GpuPowerW.
        plant.cpu_power_w = 0.0;
        plant.gpu_power_w = 15.0;
        plant.apply_profile(AdversarialProfile::SuddenLoadStep {
            cpu_power_w: 0.0,
            gpu_power_w: 95.0,
        });
        plant.cpu_power_w = -0.0;
        plant.apply_change(&ActuatorChange::GpuPowerW(30.0));
        assert!(
            !plant.active_profiles.contains_key("sudden_load_step"),
            "-0.0 vs +0.0 on cpu_power_w must match nominal_power_w and clear sudden_load_step"
        );
        assert_eq!(plant.nominal_power_w, None);
    }
}
