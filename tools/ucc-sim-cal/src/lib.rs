// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust offline-first calibration, parameter identifiability, and independent holdout
//! verification for `ThermalPlantParams` (`STAND.CAL`, `G-PLANT`, `C08`, `C11`).
//!
//! Guarantees:
//! - `#![forbid(unsafe_code)]`, zero `HashMap`/`HashSet` (only `BTreeMap`/`BTreeSet`).
//! - Deterministic coordinate-descent calibration over `AdversarialPlantEnvelope` +
//!   `BackwardEulerSolver`.
//! - Explicit finite-difference Jacobian sensitivity check flagging unidentifiable parameters
//!   (e.g., `pump_cooling_gain` when pump duty is identically zero).
//! - Independent train vs holdout split with declared uncertainty bounds (`STAND.CAL-AC01`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::math::{canonicalize_f64, digest_to_hex, Sha256Hasher};
use ucc_sim_runtime::plant::{AdversarialPlantEnvelope, ThermalPlantParams};
use ucc_sim_runtime::solver::BackwardEulerSolver;

/// Single time-ordered thermal observation sample (`C08` monotonic `boot_ns`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThermalObservation {
    pub boot_ns: u64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub cpu_power_w: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub gpu_power_w: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub ambient_temp_c: f64,
    pub fan_duty_pct: u8,
    pub pump_duty_pct: u8,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub observed_cpu_temp_c: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub observed_gpu_temp_c: f64,
}

/// Canonical raw measurement units recorded alongside every acquisition series (`A3-RC-002`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawUnits {
    pub time_unit: String,
    pub power_unit: String,
    pub temp_unit: String,
    pub duty_unit: String,
}

impl Default for RawUnits {
    fn default() -> Self {
        Self {
            time_unit: "ns".to_owned(),
            power_unit: "W".to_owned(),
            temp_unit: "degC".to_owned(),
            duty_unit: "pct".to_owned(),
        }
    }
}

/// Immutable acquisition/run provenance for a calibration trajectory (`A3-RC-002`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesProvenance {
    pub acquisition_id: String,
    pub run_id: String,
    pub source_digest_sha256: String,
    pub interval_start_ns: u64,
    pub interval_end_ns: u64,
    pub raw_units: RawUnits,
    #[serde(default)]
    pub rebased_from_start_ns: Option<u64>,
}

/// Calibration acceptance mode (`A3-RC-002`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CalibrationMode {
    /// Diagnostic fit without verifiable holdout independence; produces `DiagnosticOnly` status.
    Diagnostic,
    /// Certification mode requiring verified independent acquisition/run provenance and content.
    Certification,
}

/// Honest calibration acceptance status (`A3-RC-002`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CalibrationStatus {
    /// Holdout independence verified and all acceptance thresholds met.
    Certified,
    /// Numerical fit completed without certification-grade holdout independence verification.
    #[default]
    DiagnosticOnly,
    /// Holdout independence verified, but accuracy/underprediction/identifiability thresholds failed.
    Rejected,
}

/// Independent train and holdout trajectories (`G-PLANT`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationDataset {
    pub train: Vec<ThermalObservation>,
    pub holdout: Vec<ThermalObservation>,
}

/// Certification-grade dataset pairing train/holdout series with immutable provenance (`A3-RC-002`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertifiedCalibrationDataset {
    pub train: Vec<ThermalObservation>,
    pub holdout: Vec<ThermalObservation>,
    pub train_provenance: SeriesProvenance,
    pub holdout_provenance: SeriesProvenance,
}

/// Physical min/max bounds for all 8 `ThermalPlantParams` fields.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParameterBounds {
    pub min: ThermalPlantParams,
    pub max: ThermalPlantParams,
}

impl Default for ParameterBounds {
    fn default() -> Self {
        Self {
            min: ThermalPlantParams {
                c_cpu_j_per_k: 5.0,
                c_gpu_j_per_k: 5.0,
                c_sink_j_per_k: 20.0,
                r_cpu_to_sink_k_per_w: 0.05,
                r_gpu_to_sink_k_per_w: 0.05,
                r_sink_to_amb_base_k_per_w: 0.20,
                fan_cooling_gain: 0.5,
                pump_cooling_gain: 0.0,
            },
            max: ThermalPlantParams {
                c_cpu_j_per_k: 80.0,
                c_gpu_j_per_k: 80.0,
                c_sink_j_per_k: 300.0,
                r_cpu_to_sink_k_per_w: 1.50,
                r_gpu_to_sink_k_per_w: 1.50,
                r_sink_to_amb_base_k_per_w: 3.00,
                fan_cooling_gain: 8.0,
                pump_cooling_gain: 5.0,
            },
        }
    }
}

/// Acceptance thresholds for calibration and holdout validation (`STAND.CAL-AC01`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationThresholds {
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_train_rmse_c: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_holdout_rmse_c: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_holdout_abs_err_c: f64,
    /// Maximum allowed safety-critical underprediction (`max(obs - pred, 0)`) on holdout (deg C).
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_holdout_underprediction_c: f64,
    /// Minimum required L2 sensitivity norm (deg C per relative parameter step) to consider a parameter identifiable.
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub min_parameter_sensitivity: f64,
}

impl Default for CalibrationThresholds {
    fn default() -> Self {
        Self {
            max_train_rmse_c: 1.5,
            max_holdout_rmse_c: 2.0,
            max_holdout_abs_err_c: 3.5,
            max_holdout_underprediction_c: 2.0,
            min_parameter_sensitivity: 1e-3,
        }
    }
}

/// Error metrics computed on a trajectory.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrajectoryMetrics {
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub rmse_cpu_c: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub rmse_gpu_c: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub combined_rmse_c: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_abs_err_c: f64,
    /// Mean Absolute Error on CPU temperature (deg C).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub mae_cpu_c: f64,
    /// Mean Absolute Error on GPU temperature (deg C).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub mae_gpu_c: f64,
    /// Mean signed bias (`pred - obs`) on CPU temperature (negative = underprediction).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub bias_cpu_c: f64,
    /// Mean signed bias (`pred - obs`) on GPU temperature (negative = underprediction).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub bias_gpu_c: f64,
    /// Worst-case safety-critical CPU underprediction `max(obs - pred, 0.0)` (deg C).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_underprediction_cpu_c: f64,
    /// Worst-case safety-critical GPU underprediction `max(obs - pred, 0.0)` (deg C).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_underprediction_gpu_c: f64,
    /// Peak CPU temperature error `pred_peak - obs_peak` (deg C).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub peak_temp_err_cpu_c: f64,
    /// RMSE of transient CPU dT/dt (deg C / s).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub transient_deriv_rmse_c_per_s: f64,
    pub sample_count: usize,
}

fn serialize_canonical_f64_map<S>(
    map: &BTreeMap<String, f64>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.collect_map(
        map.iter()
            .map(|(k, &v)| (k, ucc_sim_runtime::math::CanonicalF64(v))),
    )
}

fn deserialize_canonical_f64_map<'de, D>(deserializer: D) -> Result<BTreeMap<String, f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct CanonicalF64MapVisitor;
    impl<'de> serde::de::Visitor<'de> for CanonicalF64MapVisitor {
        type Value = BTreeMap<String, f64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of string keys to canonical f64 values (finite f64 or NaN/Infinity/-Infinity)")
        }

        fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut out = BTreeMap::new();
            while let Some((k, v)) =
                access.next_entry::<String, ucc_sim_runtime::math::CanonicalF64>()?
            {
                if out.insert(k, v.0).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate key in canonical BTreeMap",
                    ));
                }
            }
            Ok(out)
        }
    }
    deserializer.deserialize_map(CanonicalF64MapVisitor)
}

/// Parametric identifiability report derived from finite-difference sensitivities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentifiabilityReport {
    #[serde(
        serialize_with = "serialize_canonical_f64_map",
        deserialize_with = "deserialize_canonical_f64_map"
    )]
    pub sensitivities: BTreeMap<String, f64>,
    pub unidentifiable_params: Vec<String>,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub min_sensitivity: f64,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_sensitivity: f64,
    /// Maximum pairwise |cos(theta)| among non-zero parameter Jacobian columns (1.0 = collinear).
    #[serde(
        default,
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub max_collinearity_cosine: f64,
    pub identifiable: bool,
}

/// Complete deterministic calibration & holdout verification report (`STAND.CAL`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationReport {
    pub calibrated_params: ThermalPlantParams,
    pub train_metrics: TrajectoryMetrics,
    pub holdout_metrics: TrajectoryMetrics,
    pub identifiability: IdentifiabilityReport,
    #[serde(
        serialize_with = "ucc_sim_runtime::math::serialize_canonical_f64",
        deserialize_with = "ucc_sim_runtime::math::deserialize_canonical_f64"
    )]
    pub declared_uncertainty_c: f64,
    pub thresholds_met: bool,
    pub iterations: usize,
    #[serde(default)]
    pub status: CalibrationStatus,
    #[serde(default)]
    pub holdout_independence_verified: bool,
}

/// Fail-closed calibration errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CalibrationError {
    #[error("dataset split `{split}` requires at least 2 samples, got {count}")]
    InsufficientSamples { split: &'static str, count: usize },
    #[error("non-monotonic boot_ns in `{split}` at index {index}: {prev_ns} >= {cur_ns}")]
    NonMonotonicTimestamp {
        split: &'static str,
        index: usize,
        prev_ns: u64,
        cur_ns: u64,
    },
    #[error("non-finite observation value in `{split}` at index {index}")]
    NonFiniteObservation { split: &'static str, index: usize },
    #[error("invalid fan/pump duty (> 100%) in `{split}` at index {index}")]
    InvalidDutyPct { split: &'static str, index: usize },
    #[error("negative power reading in `{split}` at index {index}")]
    InvalidPower { split: &'static str, index: usize },
    #[error("solver failure during trajectory evaluation: {0}")]
    SolverFailure(String),
    #[error("invalid parameter bounds: {0}")]
    InvalidBounds(&'static str),
    #[error("invalid calibration thresholds: {0}")]
    InvalidThresholds(&'static str),
    #[error("invalid schedule: {0}")]
    InvalidSchedule(&'static str),
    #[error("train and holdout splits share overlapping boot_ns timestamp {boot_ns}")]
    SplitTimestampOverlap { boot_ns: u64 },
    #[error("invalid series provenance: {0}")]
    InvalidProvenance(String),
    #[error("holdout series is not independent of train series: {0}")]
    DependentHoldout(String),
}

const PARAM_NAMES: [&str; 8] = [
    "c_cpu_j_per_k",
    "c_gpu_j_per_k",
    "c_sink_j_per_k",
    "r_cpu_to_sink_k_per_w",
    "r_gpu_to_sink_k_per_w",
    "r_sink_to_amb_base_k_per_w",
    "fan_cooling_gain",
    "pump_cooling_gain",
];

fn params_to_array(p: &ThermalPlantParams) -> [f64; 8] {
    [
        p.c_cpu_j_per_k,
        p.c_gpu_j_per_k,
        p.c_sink_j_per_k,
        p.r_cpu_to_sink_k_per_w,
        p.r_gpu_to_sink_k_per_w,
        p.r_sink_to_amb_base_k_per_w,
        p.fan_cooling_gain,
        p.pump_cooling_gain,
    ]
}

fn array_to_params(a: [f64; 8]) -> ThermalPlantParams {
    ThermalPlantParams {
        c_cpu_j_per_k: canonicalize_f64(a[0]),
        c_gpu_j_per_k: canonicalize_f64(a[1]),
        c_sink_j_per_k: canonicalize_f64(a[2]),
        r_cpu_to_sink_k_per_w: canonicalize_f64(a[3]),
        r_gpu_to_sink_k_per_w: canonicalize_f64(a[4]),
        r_sink_to_amb_base_k_per_w: canonicalize_f64(a[5]),
        fan_cooling_gain: canonicalize_f64(a[6]),
        pump_cooling_gain: canonicalize_f64(a[7]),
    }
}

fn validate_split(
    split: &'static str,
    samples: &[ThermalObservation],
) -> Result<(), CalibrationError> {
    if samples.len() < 2 {
        return Err(CalibrationError::InsufficientSamples {
            split,
            count: samples.len(),
        });
    }
    for (idx, obs) in samples.iter().enumerate() {
        if !(obs.cpu_power_w.is_finite()
            && obs.gpu_power_w.is_finite()
            && obs.ambient_temp_c.is_finite()
            && obs.observed_cpu_temp_c.is_finite()
            && obs.observed_gpu_temp_c.is_finite())
        {
            return Err(CalibrationError::NonFiniteObservation { split, index: idx });
        }
        if obs.cpu_power_w < 0.0 || obs.gpu_power_w < 0.0 {
            return Err(CalibrationError::InvalidPower { split, index: idx });
        }
        if obs.fan_duty_pct > 100 || obs.pump_duty_pct > 100 {
            return Err(CalibrationError::InvalidDutyPct { split, index: idx });
        }
        if idx > 0 && obs.boot_ns <= samples[idx - 1].boot_ns {
            return Err(CalibrationError::NonMonotonicTimestamp {
                split,
                index: idx,
                prev_ns: samples[idx - 1].boot_ns,
                cur_ns: obs.boot_ns,
            });
        }
    }
    Ok(())
}

fn validate_bounds_and_params(
    params: &ThermalPlantParams,
    bounds: &ParameterBounds,
    require_in_bounds: bool,
) -> Result<(), CalibrationError> {
    let p_arr = params_to_array(params);
    let min_arr = params_to_array(&bounds.min);
    let max_arr = params_to_array(&bounds.max);
    for i in 0..8 {
        let min_ok = if i < 6 {
            min_arr[i] > 0.0
        } else {
            min_arr[i] >= 0.0
        };
        if !min_arr[i].is_finite() || !max_arr[i].is_finite() || !min_ok || min_arr[i] > max_arr[i]
        {
            return Err(CalibrationError::InvalidBounds(
                "bounds must be finite, physically valid, and satisfy min <= max",
            ));
        }
        let p_ok = if i < 6 {
            p_arr[i] > 0.0
        } else {
            p_arr[i] >= 0.0
        };
        if !p_arr[i].is_finite() || !p_ok {
            return Err(CalibrationError::InvalidBounds(
                "thermal plant parameters must be finite and physically valid",
            ));
        }
        if require_in_bounds && (p_arr[i] < min_arr[i] || p_arr[i] > max_arr[i]) {
            return Err(CalibrationError::InvalidBounds(
                "parameters must lie within [bounds.min, bounds.max]",
            ));
        }
    }
    Ok(())
}

fn validate_thresholds(thresholds: &CalibrationThresholds) -> Result<(), CalibrationError> {
    let vals = [
        thresholds.max_train_rmse_c,
        thresholds.max_holdout_rmse_c,
        thresholds.max_holdout_abs_err_c,
        thresholds.max_holdout_underprediction_c,
        thresholds.min_parameter_sensitivity,
    ];
    if vals.iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return Err(CalibrationError::InvalidThresholds(
            "all thresholds must be finite and > 0.0",
        ));
    }
    Ok(())
}

fn initial_heatsink_temp_qss(
    plant: &AdversarialPlantEnvelope,
    first_cpu: f64,
    first_gpu: f64,
    first_amb: f64,
) -> Result<f64, CalibrationError> {
    let r_sa = plant
        .effective_sink_resistance()
        .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;
    let g_cs = 1.0 / plant.params.r_cpu_to_sink_k_per_w;
    let g_gs = 1.0 / plant.params.r_gpu_to_sink_k_per_w;
    let g_sa = 1.0 / r_sa;
    let g_sum = g_cs + g_gs + g_sa;
    let t_sink_qss = (g_cs * first_cpu + g_gs * first_gpu + g_sa * first_amb) / g_sum;
    if !t_sink_qss.is_finite() {
        return Err(CalibrationError::SolverFailure(
            "non-finite quasi-steady-state heatsink initial temperature".to_owned(),
        ));
    }
    let lo = first_amb.min(first_cpu).min(first_gpu);
    let hi = first_amb.max(first_cpu).max(first_gpu);
    Ok(canonicalize_f64(t_sink_qss.clamp(lo, hi)))
}

struct MetricsScratch {
    errs: Vec<(f64, f64)>,
    deriv_errs: Vec<f64>,
}

impl MetricsScratch {
    fn with_capacity(cap: usize) -> Self {
        Self {
            errs: Vec::with_capacity(cap),
            deriv_errs: Vec::with_capacity(cap),
        }
    }
}

fn evaluate_trajectory_into(
    params: &ThermalPlantParams,
    samples: &[ThermalObservation],
    mut preds_out: Option<&mut Vec<(f64, f64)>>,
    mut metrics_scratch: Option<&mut MetricsScratch>,
) -> Result<Option<TrajectoryMetrics>, CalibrationError> {
    let solver = BackwardEulerSolver::default();
    let first = samples[0];
    let first_amb = canonicalize_f64(first.ambient_temp_c);
    let first_cpu = canonicalize_f64(first.observed_cpu_temp_c);
    let first_gpu = canonicalize_f64(first.observed_gpu_temp_c);
    let mut plant = AdversarialPlantEnvelope::new(*params, first_amb);
    plant.cpu_temp_c = first_cpu;
    plant.gpu_temp_c = first_gpu;
    plant.cpu_power_w = canonicalize_f64(first.cpu_power_w);
    plant.gpu_power_w = canonicalize_f64(first.gpu_power_w);
    plant.fan_duty_pct = first.fan_duty_pct;
    plant.pump_duty_pct = first.pump_duty_pct;
    plant.heatsink_temp_c = initial_heatsink_temp_qss(&plant, first_cpu, first_gpu, first_amb)?;
    plant
        .validate_state(&solver)
        .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;

    if let Some(preds) = preds_out.as_deref_mut() {
        preds.clear();
        preds.reserve(samples.len());
        preds.push((plant.cpu_temp_c, plant.gpu_temp_c));
    }
    if let Some(scratch) = metrics_scratch.as_deref_mut() {
        scratch.errs.clear();
        scratch.errs.reserve(samples.len() - 1);
        scratch.deriv_errs.clear();
        scratch.deriv_errs.reserve(samples.len() - 1);
    }
    let mut max_abs = 0.0f64;
    let mut max_under_cpu = 0.0f64;
    let mut max_under_gpu = 0.0f64;
    let mut pred_peak_cpu = plant.cpu_temp_c;
    let mut obs_peak_cpu = samples[0].observed_cpu_temp_c;
    let mut prev_pred_cpu = plant.cpu_temp_c;
    let mut max_abs_deriv = 0.0f64;

    for win in samples.windows(2) {
        let prev = win[0];
        let cur = win[1];
        plant.cpu_power_w = canonicalize_f64(cur.cpu_power_w);
        plant.gpu_power_w = canonicalize_f64(cur.gpu_power_w);
        plant.ambient_temp_c = canonicalize_f64(cur.ambient_temp_c);
        plant.fan_duty_pct = cur.fan_duty_pct;
        plant.pump_duty_pct = cur.pump_duty_pct;
        let dt_s = ((cur.boot_ns - prev.boot_ns) as f64) * 1e-9;
        let out = plant
            .step_dt(&solver, dt_s)
            .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;
        let pred_cpu = canonicalize_f64(out.cpu_temp_c);
        let pred_gpu = canonicalize_f64(out.gpu_temp_c);
        if let Some(preds) = preds_out.as_deref_mut() {
            preds.push((pred_cpu, pred_gpu));
        }

        if let Some(scratch) = metrics_scratch.as_deref_mut() {
            let errs = &mut scratch.errs;
            let signed_cpu = pred_cpu - cur.observed_cpu_temp_c;
            let signed_gpu = pred_gpu - cur.observed_gpu_temp_c;
            let err_cpu = signed_cpu.abs();
            let err_gpu = signed_gpu.abs();
            if !err_cpu.is_finite() || !err_gpu.is_finite() {
                return Err(CalibrationError::SolverFailure(
                    "non-finite trajectory residual".to_owned(),
                ));
            }
            errs.push((signed_cpu, signed_gpu));
            max_abs = max_abs.max(err_cpu).max(err_gpu);
            if signed_cpu < 0.0 {
                max_under_cpu = max_under_cpu.max(-signed_cpu);
            }
            if signed_gpu < 0.0 {
                max_under_gpu = max_under_gpu.max(-signed_gpu);
            }
            pred_peak_cpu = pred_peak_cpu.max(pred_cpu);
            obs_peak_cpu = obs_peak_cpu.max(cur.observed_cpu_temp_c);
            if dt_s > 0.0 {
                let pred_d = (pred_cpu - prev_pred_cpu) / dt_s;
                let obs_d = (cur.observed_cpu_temp_c - prev.observed_cpu_temp_c) / dt_s;
                let de = (pred_d - obs_d).abs();
                if !de.is_finite() {
                    return Err(CalibrationError::SolverFailure(
                        "non-finite transient derivative residual".to_owned(),
                    ));
                }
                max_abs_deriv = max_abs_deriv.max(de);
                scratch.deriv_errs.push(de);
            }
            prev_pred_cpu = pred_cpu;
        }
    }

    let Some(scratch) = metrics_scratch.as_deref() else {
        return Ok(None);
    };
    let errs = scratch.errs.as_slice();
    let deriv_errs = scratch.deriv_errs.as_slice();
    let n = (samples.len() - 1) as f64;
    let (rmse_cpu_c, rmse_gpu_c, combined_rmse_c, mae_cpu_c, mae_gpu_c, bias_cpu_c, bias_gpu_c) =
        if max_abs == 0.0 {
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
        } else {
            let mut sq_cpu = 0.0f64;
            let mut sq_gpu = 0.0f64;
            let mut abs_cpu = 0.0f64;
            let mut abs_gpu = 0.0f64;
            let mut signed_cpu_acc = 0.0f64;
            let mut signed_gpu_acc = 0.0f64;
            for &(rc, rg) in errs {
                let sc = rc / max_abs;
                let sg = rg / max_abs;
                sq_cpu += sc * sc;
                sq_gpu += sg * sg;
                abs_cpu += sc.abs();
                abs_gpu += sg.abs();
                signed_cpu_acc += sc;
                signed_gpu_acc += sg;
            }
            (
                canonicalize_f64(max_abs * (sq_cpu / n).sqrt()),
                canonicalize_f64(max_abs * (sq_gpu / n).sqrt()),
                canonicalize_f64(max_abs * ((sq_cpu + sq_gpu) / (2.0 * n)).sqrt()),
                canonicalize_f64(max_abs * (abs_cpu / n)),
                canonicalize_f64(max_abs * (abs_gpu / n)),
                canonicalize_f64(max_abs * (signed_cpu_acc / n)),
                canonicalize_f64(max_abs * (signed_gpu_acc / n)),
            )
        };
    let transient_deriv_rmse_c_per_s = if max_abs_deriv == 0.0 || deriv_errs.is_empty() {
        0.0
    } else {
        let mut sq_d = 0.0f64;
        for &de in deriv_errs {
            let sd = de / max_abs_deriv;
            sq_d += sd * sd;
        }
        canonicalize_f64(max_abs_deriv * (sq_d / deriv_errs.len() as f64).sqrt())
    };
    let max_underprediction_cpu_c = canonicalize_f64(max_under_cpu);
    let max_underprediction_gpu_c = canonicalize_f64(max_under_gpu);
    let peak_temp_err_cpu_c = canonicalize_f64(pred_peak_cpu - obs_peak_cpu);
    if !(rmse_cpu_c.is_finite()
        && rmse_gpu_c.is_finite()
        && combined_rmse_c.is_finite()
        && mae_cpu_c.is_finite()
        && mae_gpu_c.is_finite()
        && bias_cpu_c.is_finite()
        && bias_gpu_c.is_finite()
        && max_underprediction_cpu_c.is_finite()
        && max_underprediction_gpu_c.is_finite()
        && peak_temp_err_cpu_c.is_finite()
        && transient_deriv_rmse_c_per_s.is_finite())
    {
        return Err(CalibrationError::SolverFailure(
            "non-finite trajectory metric".to_owned(),
        ));
    }
    Ok(Some(TrajectoryMetrics {
        rmse_cpu_c,
        rmse_gpu_c,
        combined_rmse_c,
        max_abs_err_c: canonicalize_f64(max_abs),
        mae_cpu_c,
        mae_gpu_c,
        bias_cpu_c,
        bias_gpu_c,
        max_underprediction_cpu_c,
        max_underprediction_gpu_c,
        peak_temp_err_cpu_c,
        transient_deriv_rmse_c_per_s,
        sample_count: samples.len(),
    }))
}

/// Evaluates `params` over a time-ordered trajectory using `AdversarialPlantEnvelope` + `BackwardEulerSolver`.
pub fn evaluate_trajectory(
    params: &ThermalPlantParams,
    samples: &[ThermalObservation],
) -> Result<(TrajectoryMetrics, Vec<(f64, f64)>), CalibrationError> {
    validate_split("trajectory", samples)?;
    let mut preds = Vec::with_capacity(samples.len());
    let mut scratch = MetricsScratch::with_capacity(samples.len() - 1);
    let metrics = evaluate_trajectory_into(params, samples, Some(&mut preds), Some(&mut scratch))?
        .ok_or_else(|| {
            CalibrationError::SolverFailure("trajectory metrics unavailable".to_owned())
        })?;
    Ok((metrics, preds))
}

fn assess_identifiability_validated(
    params: &ThermalPlantParams,
    bounds: &ParameterBounds,
    samples: &[ThermalObservation],
    min_sensitivity: f64,
) -> Result<IdentifiabilityReport, CalibrationError> {
    let mut base_preds = Vec::with_capacity(samples.len());
    let _ = evaluate_trajectory_into(params, samples, Some(&mut base_preds), None)?;
    let mut plus_preds = Vec::with_capacity(samples.len());
    let mut minus_preds = Vec::with_capacity(samples.len());
    let base_arr = params_to_array(params);
    let min_arr = params_to_array(&bounds.min);
    let max_arr = params_to_array(&bounds.max);

    let mut sensitivities = BTreeMap::new();
    let mut unidentifiable_params = Vec::new();
    let mut min_s = f64::INFINITY;
    let mut max_s = 0.0f64;
    let mut jacobian_cols: [Vec<f64>; 8] = std::array::from_fn(|_| Vec::new());

    for i in 0..8 {
        let delta = (base_arr[i].abs() * 1e-5).max(1e-6);
        let plus = (base_arr[i] + delta).min(max_arr[i]);
        let minus = (base_arr[i] - delta).max(min_arr[i]);
        let can_plus = (plus - base_arr[i]) > 1e-12;
        let can_minus = (base_arr[i] - minus) > 1e-12;

        let (lo_preds, hi_preds, span) = if can_plus && can_minus {
            let mut p_plus = base_arr;
            p_plus[i] = plus;
            let mut p_minus = base_arr;
            p_minus[i] = minus;
            let _ = evaluate_trajectory_into(
                &array_to_params(p_plus),
                samples,
                Some(&mut plus_preds),
                None,
            )?;
            let _ = evaluate_trajectory_into(
                &array_to_params(p_minus),
                samples,
                Some(&mut minus_preds),
                None,
            )?;
            (&minus_preds, &plus_preds, plus - minus)
        } else if can_plus {
            let mut p_plus = base_arr;
            p_plus[i] = plus;
            let _ = evaluate_trajectory_into(
                &array_to_params(p_plus),
                samples,
                Some(&mut plus_preds),
                None,
            )?;
            (&base_preds, &plus_preds, plus - base_arr[i])
        } else if can_minus {
            let mut p_minus = base_arr;
            p_minus[i] = minus;
            let _ = evaluate_trajectory_into(
                &array_to_params(p_minus),
                samples,
                Some(&mut minus_preds),
                None,
            )?;
            (&minus_preds, &base_preds, base_arr[i] - minus)
        } else {
            (&base_preds, &base_preds, 0.0)
        };

        let sens = if span <= 1e-12 {
            0.0
        } else {
            let mut max_d = 0.0f64;
            for ((lc, lg), (hc, hg)) in lo_preds.iter().zip(hi_preds.iter()).skip(1) {
                let dc = (hc - lc).abs();
                let dg = (hg - lg).abs();
                max_d = max_d.max(dc).max(dg);
            }
            let scale = base_arr[i].abs().max(1.0);
            let rel_step = span / scale;
            if max_d == 0.0 || !rel_step.is_finite() || rel_step <= 1e-15 {
                0.0
            } else {
                let mut sum_sq = 0.0f64;
                let col = &mut jacobian_cols[i];
                col.reserve((lo_preds.len().saturating_sub(1)) * 2);
                for ((lc, lg), (hc, hg)) in lo_preds.iter().zip(hi_preds.iter()).skip(1) {
                    let dc = hc - lc;
                    let dg = hg - lg;
                    let sc = dc / max_d;
                    let sg = dg / max_d;
                    col.push(sc);
                    col.push(sg);
                    sum_sq += sc * sc + sg * sg;
                }
                let n = (lo_preds.len().saturating_sub(1)).max(1) as f64;
                let val = canonicalize_f64((max_d * (sum_sq / (2.0 * n)).sqrt()) / rel_step);
                if !val.is_finite() {
                    return Err(CalibrationError::SolverFailure(
                        "non-finite parameter sensitivity".to_owned(),
                    ));
                }
                val
            }
        };
        min_s = min_s.min(sens);
        max_s = max_s.max(sens);
        let name = PARAM_NAMES[i].to_owned();
        if !sens.is_finite() || sens < min_sensitivity {
            unidentifiable_params.push(name.clone());
        }
        sensitivities.insert(name, sens);
    }

    if !min_s.is_finite() {
        min_s = 0.0;
    }

    // Build column-normalized 8x8 Gram matrix G = J_hat^T J_hat and check both pairwise
    // collinearity and full multi-parameter rank via Cholesky pivots (> 1e-8).
    let mut norms = [0.0f64; 8];
    let mut all_cols_valid = true;
    for i in 0..8 {
        if jacobian_cols[i].is_empty() {
            all_cols_valid = false;
            continue;
        }
        let n_i = jacobian_cols[i].iter().map(|&u| u * u).sum::<f64>().sqrt();
        if !n_i.is_finite() || n_i <= 1e-12 {
            all_cols_valid = false;
        } else {
            norms[i] = n_i;
        }
    }

    let mut gram = [[0.0f64; 8]; 8];
    let mut max_collinearity_cosine = 0.0f64;
    for i in 0..8 {
        if norms[i] <= 1e-12 {
            continue;
        }
        gram[i][i] = 1.0;
        for j in (i + 1)..8 {
            if norms[j] <= 1e-12 || jacobian_cols[j].len() != jacobian_cols[i].len() {
                continue;
            }
            let dot: f64 = jacobian_cols[i]
                .iter()
                .zip(jacobian_cols[j].iter())
                .map(|(&a, &b)| a * b)
                .sum();
            let signed_cos = (dot / (norms[i] * norms[j])).clamp(-1.0, 1.0);
            if signed_cos.is_finite() {
                gram[i][j] = signed_cos;
                gram[j][i] = signed_cos;
                let abs_cos = signed_cos.abs();
                if abs_cos > max_collinearity_cosine {
                    max_collinearity_cosine = abs_cos;
                }
            }
        }
    }

    let mut full_rank = all_cols_valid;
    if full_rank {
        let mut l = [[0.0f64; 8]; 8];
        for i in 0..8 {
            for j in 0..=i {
                let mut sum = gram[i][j];
                for (&lik, &ljk) in l[i].iter().zip(l[j].iter()).take(j) {
                    sum -= lik * ljk;
                }
                if i == j {
                    if !sum.is_finite() || sum <= 1e-8 {
                        full_rank = false;
                        break;
                    }
                    l[i][j] = sum.sqrt();
                } else {
                    l[i][j] = sum / l[j][j];
                }
            }
            if !full_rank {
                break;
            }
        }
    }

    Ok(IdentifiabilityReport {
        sensitivities,
        identifiable: unidentifiable_params.is_empty()
            && full_rank
            && max_collinearity_cosine < 0.99999,
        unidentifiable_params,
        min_sensitivity: canonicalize_f64(min_s),
        max_sensitivity: canonicalize_f64(max_s),
        max_collinearity_cosine: canonicalize_f64(max_collinearity_cosine),
    })
}

/// Computes finite-difference sensitivity for every `ThermalPlantParams` parameter on `samples`.
pub fn assess_identifiability(
    params: &ThermalPlantParams,
    bounds: &ParameterBounds,
    samples: &[ThermalObservation],
    min_sensitivity: f64,
) -> Result<IdentifiabilityReport, CalibrationError> {
    if !min_sensitivity.is_finite() || min_sensitivity <= 0.0 {
        return Err(CalibrationError::InvalidThresholds(
            "min_sensitivity must be finite and > 0.0",
        ));
    }
    validate_bounds_and_params(params, bounds, true)?;
    validate_split("trajectory", samples)?;
    assess_identifiability_validated(params, bounds, samples, min_sensitivity)
}

/// Runs deterministic coordinate-descent calibration on `dataset.train`, evaluates parameter
/// identifiability, and verifies generalization on the independent `dataset.holdout` split.
pub fn calibrate_thermal_plant(
    dataset: &CalibrationDataset,
    initial: ThermalPlantParams,
    bounds: ParameterBounds,
    thresholds: CalibrationThresholds,
    max_iters: usize,
) -> Result<CalibrationReport, CalibrationError> {
    validate_split("train", &dataset.train)?;
    validate_split("holdout", &dataset.holdout)?;
    calibrate_thermal_plant_validated(
        &dataset.train,
        &dataset.holdout,
        initial,
        bounds,
        thresholds,
        max_iters,
    )
}

fn calibrate_thermal_plant_validated(
    train: &[ThermalObservation],
    holdout: &[ThermalObservation],
    initial: ThermalPlantParams,
    bounds: ParameterBounds,
    thresholds: CalibrationThresholds,
    max_iters: usize,
) -> Result<CalibrationReport, CalibrationError> {
    validate_bounds_and_params(&initial, &bounds, false)?;
    validate_thresholds(&thresholds)?;
    {
        let train_start = train[0].boot_ns;
        let train_end = train[train.len() - 1].boot_ns;
        let hold_start = holdout[0].boot_ns;
        let hold_end = holdout[holdout.len() - 1].boot_ns;
        if train_start <= hold_end && hold_start <= train_end {
            return Err(CalibrationError::SplitTimestampOverlap {
                boot_ns: train_start.max(hold_start),
            });
        }
    }

    let min_arr = params_to_array(&bounds.min);
    let max_arr = params_to_array(&bounds.max);
    let mut cur = params_to_array(&initial);
    for i in 0..8 {
        cur[i] = cur[i].clamp(min_arr[i], max_arr[i]);
    }

    let mut scratch = MetricsScratch::with_capacity(train.len().max(holdout.len()));
    let mut best_train =
        evaluate_trajectory_into(&array_to_params(cur), train, None, Some(&mut scratch))?
            .ok_or_else(|| {
                CalibrationError::SolverFailure("training metrics unavailable".to_owned())
            })?;
    let has_fan = train.iter().any(|s| s.fan_duty_pct > 0);
    let has_pump = train.iter().any(|s| s.pump_duty_pct > 0);
    let mut step_frac = 0.20f64;
    let mut iterations = 0usize;

    for iter in 0..max_iters {
        iterations = iter + 1;
        let mut improved = false;
        for i in 0..8 {
            if (i == 6 && !has_fan) || (i == 7 && !has_pump) {
                continue;
            }
            let span = max_arr[i] - min_arr[i];
            let delta = (cur[i].abs().max(span * 0.05) * step_frac).min(span);
            for dir in [-1.0f64, 1.0f64] {
                let cand_val = (cur[i] + dir * delta).clamp(min_arr[i], max_arr[i]);
                if (cand_val - cur[i]).abs() <= 1e-12 {
                    continue;
                }
                let mut cand = cur;
                cand[i] = cand_val;
                let metrics = evaluate_trajectory_into(
                    &array_to_params(cand),
                    train,
                    None,
                    Some(&mut scratch),
                )?
                .ok_or_else(|| {
                    CalibrationError::SolverFailure("candidate metrics unavailable".to_owned())
                })?;
                if metrics.combined_rmse_c + 1e-9 < best_train.combined_rmse_c {
                    cur = cand;
                    best_train = metrics;
                    improved = true;
                    break;
                }
            }
        }
        if !improved {
            step_frac *= 0.5;
            if step_frac < 1e-3 {
                break;
            }
        }
    }

    let calibrated_params = array_to_params(cur);
    let holdout_metrics =
        evaluate_trajectory_into(&calibrated_params, holdout, None, Some(&mut scratch))?
            .ok_or_else(|| {
                CalibrationError::SolverFailure("holdout metrics unavailable".to_owned())
            })?;
    let identifiability = assess_identifiability_validated(
        &calibrated_params,
        &bounds,
        train,
        thresholds.min_parameter_sensitivity,
    )?;

    // Declared conservative uncertainty bound (1.5x holdout max abs error, floor 0.5 C).
    let declared_uncertainty_c = canonicalize_f64((holdout_metrics.max_abs_err_c * 1.5).max(0.5));
    if !declared_uncertainty_c.is_finite() {
        return Err(CalibrationError::SolverFailure(
            "non-finite declared_uncertainty_c".to_owned(),
        ));
    }
    let max_holdout_underpred = holdout_metrics
        .max_underprediction_cpu_c
        .max(holdout_metrics.max_underprediction_gpu_c);
    let thresholds_met = best_train.combined_rmse_c <= thresholds.max_train_rmse_c
        && holdout_metrics.combined_rmse_c <= thresholds.max_holdout_rmse_c
        && holdout_metrics.max_abs_err_c <= thresholds.max_holdout_abs_err_c
        && max_holdout_underpred <= thresholds.max_holdout_underprediction_c
        && identifiability.identifiable;

    Ok(CalibrationReport {
        calibrated_params,
        train_metrics: best_train,
        holdout_metrics,
        identifiability,
        declared_uncertainty_c,
        thresholds_met,
        iterations,
        status: CalibrationStatus::DiagnosticOnly,
        holdout_independence_verified: false,
    })
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Computes an immutable canonical SHA-256 digest over a raw trajectory and its units (`A3-RC-002`).
#[must_use]
pub fn compute_series_source_digest_sha256(
    samples: &[ThermalObservation],
    raw_units: &RawUnits,
) -> String {
    let mut h = Sha256Hasher::new();
    for field in [
        raw_units.time_unit.as_str(),
        raw_units.power_unit.as_str(),
        raw_units.temp_unit.as_str(),
        raw_units.duty_unit.as_str(),
    ] {
        h.update(&(field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    h.update(&(samples.len() as u64).to_le_bytes());
    for s in samples {
        h.update(&s.boot_ns.to_le_bytes());
        h.update(&canonicalize_f64(s.cpu_power_w).to_bits().to_le_bytes());
        h.update(&canonicalize_f64(s.gpu_power_w).to_bits().to_le_bytes());
        h.update(&canonicalize_f64(s.ambient_temp_c).to_bits().to_le_bytes());
        h.update(&[s.fan_duty_pct, s.pump_duty_pct]);
        h.update(
            &canonicalize_f64(s.observed_cpu_temp_c)
                .to_bits()
                .to_le_bytes(),
        );
        h.update(
            &canonicalize_f64(s.observed_gpu_temp_c)
                .to_bits()
                .to_le_bytes(),
        );
    }
    digest_to_hex(&h.finalize())
}

/// Computes a timestamp-rebase-invariant SHA-256 digest over `(raw_units, dt_from_start_ns, channels)` so
/// shifting the same trajectory to different absolute timestamps is detected (`A3-RC-002`).
fn compute_relative_trajectory_digest_bytes(
    samples: &[ThermalObservation],
    raw_units: &RawUnits,
) -> [u8; 32] {
    let mut h = Sha256Hasher::new();
    for field in [
        raw_units.time_unit.as_str(),
        raw_units.power_unit.as_str(),
        raw_units.temp_unit.as_str(),
        raw_units.duty_unit.as_str(),
    ] {
        h.update(&(field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    let base_ns = samples.first().map_or(0, |s| s.boot_ns);
    h.update(&(samples.len() as u64).to_le_bytes());
    for s in samples {
        let dt_ns = s.boot_ns.saturating_sub(base_ns);
        h.update(&dt_ns.to_le_bytes());
        h.update(&canonicalize_f64(s.cpu_power_w).to_bits().to_le_bytes());
        h.update(&canonicalize_f64(s.gpu_power_w).to_bits().to_le_bytes());
        h.update(&canonicalize_f64(s.ambient_temp_c).to_bits().to_le_bytes());
        h.update(&[s.fan_duty_pct, s.pump_duty_pct]);
        h.update(
            &canonicalize_f64(s.observed_cpu_temp_c)
                .to_bits()
                .to_le_bytes(),
        );
        h.update(
            &canonicalize_f64(s.observed_gpu_temp_c)
                .to_bits()
                .to_le_bytes(),
        );
    }
    h.finalize()
}

#[must_use]
pub fn compute_relative_trajectory_digest_sha256(
    samples: &[ThermalObservation],
    raw_units: &RawUnits,
) -> String {
    digest_to_hex(&compute_relative_trajectory_digest_bytes(
        samples, raw_units,
    ))
}

/// Rebases a trajectory's `boot_ns` timestamps to start at `new_start_boot_ns` while strictly
/// preserving `acquisition_id`, `run_id`, immutable `source_digest_sha256`, `raw_units`, and
/// recording `rebased_from_start_ns` (`A3-RC-002`).
pub fn rebase_trajectory_preserving_provenance(
    samples: &[ThermalObservation],
    provenance: &SeriesProvenance,
    new_start_boot_ns: u64,
) -> Result<(Vec<ThermalObservation>, SeriesProvenance), CalibrationError> {
    validate_split("rebase", samples)?;
    validate_series_provenance("rebase", samples, provenance)?;
    let old_start = samples[0].boot_ns;
    let mut rebased = Vec::with_capacity(samples.len());
    for s in samples {
        let offset = s.boot_ns.saturating_sub(old_start);
        let new_ts = new_start_boot_ns.checked_add(offset).ok_or_else(|| {
            CalibrationError::InvalidProvenance("rebased timestamp overflow".to_owned())
        })?;
        let mut copy = *s;
        copy.boot_ns = new_ts;
        rebased.push(copy);
    }
    let mut new_prov = provenance.clone();
    new_prov.interval_start_ns = rebased[0].boot_ns;
    new_prov.interval_end_ns = rebased[rebased.len() - 1].boot_ns;
    if new_prov.rebased_from_start_ns.is_none() {
        new_prov.rebased_from_start_ns = Some(old_start);
    }
    Ok((rebased, new_prov))
}

fn validate_series_provenance(
    split: &'static str,
    samples: &[ThermalObservation],
    prov: &SeriesProvenance,
) -> Result<(), CalibrationError> {
    if prov.acquisition_id.trim().is_empty()
        || prov.acquisition_id.trim() != prov.acquisition_id
        || prov.acquisition_id.chars().any(char::is_control)
    {
        return Err(CalibrationError::InvalidProvenance(format!(
            "{split}.acquisition_id must be non-empty, trimmed, and free of control characters"
        )));
    }
    if prov.run_id.trim().is_empty()
        || prov.run_id.trim() != prov.run_id
        || prov.run_id.chars().any(char::is_control)
    {
        return Err(CalibrationError::InvalidProvenance(format!(
            "{split}.run_id must be non-empty, trimmed, and free of control characters"
        )));
    }
    if !is_valid_sha256_hex(&prov.source_digest_sha256) {
        return Err(CalibrationError::InvalidProvenance(format!(
            "{split}.source_digest_sha256 must be a 64-char hex SHA-256 digest"
        )));
    }
    if prov.raw_units != RawUnits::default() {
        return Err(CalibrationError::InvalidProvenance(format!(
            "{split}.raw_units must match canonical solver units (ns, W, degC, pct)"
        )));
    }
    let first_ns = samples[0].boot_ns;
    let last_ns = samples[samples.len() - 1].boot_ns;
    if prov.interval_start_ns != first_ns || prov.interval_end_ns != last_ns {
        return Err(CalibrationError::InvalidProvenance(format!(
            "{split} provenance interval [{}..{}] does not match samples [{}..{}]",
            prov.interval_start_ns, prov.interval_end_ns, first_ns, last_ns
        )));
    }
    let computed = if let Some(orig_start_ns) = prov.rebased_from_start_ns {
        let mut h = Sha256Hasher::new();
        for field in [
            prov.raw_units.time_unit.as_str(),
            prov.raw_units.power_unit.as_str(),
            prov.raw_units.temp_unit.as_str(),
            prov.raw_units.duty_unit.as_str(),
        ] {
            h.update(&(field.len() as u64).to_le_bytes());
            h.update(field.as_bytes());
        }
        h.update(&(samples.len() as u64).to_le_bytes());
        for s in samples {
            let offset = s.boot_ns.checked_sub(first_ns).ok_or_else(|| {
                CalibrationError::InvalidProvenance(format!(
                    "{split} rebased sample timestamp precedes interval start"
                ))
            })?;
            let orig_boot_ns = orig_start_ns.checked_add(offset).ok_or_else(|| {
                CalibrationError::InvalidProvenance(format!(
                    "{split} reconstructed original timestamp overflow"
                ))
            })?;
            h.update(&orig_boot_ns.to_le_bytes());
            h.update(&canonicalize_f64(s.cpu_power_w).to_bits().to_le_bytes());
            h.update(&canonicalize_f64(s.gpu_power_w).to_bits().to_le_bytes());
            h.update(&canonicalize_f64(s.ambient_temp_c).to_bits().to_le_bytes());
            h.update(&[s.fan_duty_pct, s.pump_duty_pct]);
            h.update(
                &canonicalize_f64(s.observed_cpu_temp_c)
                    .to_bits()
                    .to_le_bytes(),
            );
            h.update(
                &canonicalize_f64(s.observed_gpu_temp_c)
                    .to_bits()
                    .to_le_bytes(),
            );
        }
        digest_to_hex(&h.finalize())
    } else {
        compute_series_source_digest_sha256(samples, &prov.raw_units)
    };
    if !prov.source_digest_sha256.eq_ignore_ascii_case(&computed) {
        return Err(CalibrationError::InvalidProvenance(format!(
            "{split}.source_digest_sha256 does not match immutable raw samples"
        )));
    }
    Ok(())
}

/// Calibrates `ThermalPlantParams` under an explicit [`CalibrationMode`] (`A3-RC-002`).
///
/// - In [`CalibrationMode::Certification`], requires verified independent `acquisition_id`,
///   `run_id`, immutable `source_digest_sha256`, matching `raw_units`, non-overlapping intervals,
///   and distinct relative-time trajectory content (rejecting rebased copies of the train series).
/// - In [`CalibrationMode::Diagnostic`], computes numerical fit metrics with honest
///   [`CalibrationStatus::DiagnosticOnly`] status (`holdout_independence_verified = false`).
pub fn calibrate_thermal_plant_with_mode(
    dataset: &CertifiedCalibrationDataset,
    initial: ThermalPlantParams,
    bounds: ParameterBounds,
    thresholds: CalibrationThresholds,
    max_iterations: usize,
    mode: CalibrationMode,
) -> Result<CalibrationReport, CalibrationError> {
    validate_split("train", &dataset.train)?;
    validate_split("holdout", &dataset.holdout)?;

    // Enforce canonical physical units in BOTH Certification and Diagnostic modes so
    // non-canonical units (e.g. degF / mW) can never silently enter the (ns, W, degC, pct) solver.
    let canonical_units = RawUnits::default();
    if dataset.train_provenance.raw_units != canonical_units
        || dataset.holdout_provenance.raw_units != canonical_units
    {
        return Err(CalibrationError::InvalidProvenance(
            "train and holdout raw_units must match canonical RawUnits::default()".to_owned(),
        ));
    }

    if mode == CalibrationMode::Certification {
        validate_series_provenance("train", &dataset.train, &dataset.train_provenance)?;
        validate_series_provenance("holdout", &dataset.holdout, &dataset.holdout_provenance)?;
        if dataset.train_provenance.acquisition_id == dataset.holdout_provenance.acquisition_id {
            return Err(CalibrationError::DependentHoldout(
                "train and holdout share identical acquisition_id".to_owned(),
            ));
        }
        if dataset.train_provenance.run_id == dataset.holdout_provenance.run_id {
            return Err(CalibrationError::DependentHoldout(
                "train and holdout share identical run_id".to_owned(),
            ));
        }
        // Reject overlapping original (pre-rebase) capture intervals in Certification mode (R9-R3-P3-2).
        if dataset.train_provenance.rebased_from_start_ns.is_some()
            || dataset.holdout_provenance.rebased_from_start_ns.is_some()
        {
            let orig_interval = |prov: &SeriesProvenance| -> Result<(u64, u64), CalibrationError> {
                let dur = prov
                    .interval_end_ns
                    .checked_sub(prov.interval_start_ns)
                    .ok_or_else(|| {
                        CalibrationError::InvalidProvenance(
                            "provenance interval_end_ns < interval_start_ns".to_owned(),
                        )
                    })?;
                let start = prov.rebased_from_start_ns.unwrap_or(prov.interval_start_ns);
                let end = start.checked_add(dur).ok_or_else(|| {
                    CalibrationError::InvalidProvenance(
                        "reconstructed original interval overflow".to_owned(),
                    )
                })?;
                Ok((start, end))
            };
            let (orig_train_start, orig_train_end) = orig_interval(&dataset.train_provenance)?;
            let (orig_hold_start, orig_hold_end) = orig_interval(&dataset.holdout_provenance)?;
            if orig_train_start <= orig_hold_end && orig_hold_start <= orig_train_end {
                return Err(CalibrationError::SplitTimestampOverlap {
                    boot_ns: orig_train_start.max(orig_hold_start),
                });
            }
        }
        if dataset
            .train_provenance
            .source_digest_sha256
            .eq_ignore_ascii_case(&dataset.holdout_provenance.source_digest_sha256)
        {
            return Err(CalibrationError::DependentHoldout(
                "train and holdout share identical immutable source_digest_sha256".to_owned(),
            ));
        }
        let rel_train = compute_relative_trajectory_digest_bytes(
            &dataset.train,
            &dataset.train_provenance.raw_units,
        );
        let rel_holdout = compute_relative_trajectory_digest_bytes(
            &dataset.holdout,
            &dataset.holdout_provenance.raw_units,
        );
        if rel_train == rel_holdout {
            return Err(CalibrationError::DependentHoldout(
                "holdout trajectory is a timestamp-shifted duplicate of train trajectory"
                    .to_owned(),
            ));
        }
        // Reject trimmed / sub-slice holdout leakage (e.g., train[1..] or overlapping windows)
        // via rolling relative k-sample window digests, skipping trivial constant-sensor plateaus
        // so independent steady-state idle recordings do not trigger false positives.
        let is_non_trivial_window = |w: &[ThermalObservation]| -> bool {
            let first = &w[0];
            let first_cpu = canonicalize_f64(first.observed_cpu_temp_c).to_bits();
            let first_gpu = canonicalize_f64(first.observed_gpu_temp_c).to_bits();
            let first_amb = canonicalize_f64(first.ambient_temp_c).to_bits();
            let first_cpu_p = canonicalize_f64(first.cpu_power_w).to_bits();
            let first_gpu_p = canonicalize_f64(first.gpu_power_w).to_bits();
            w[1..].iter().any(|s| {
                canonicalize_f64(s.observed_cpu_temp_c).to_bits() != first_cpu
                    || canonicalize_f64(s.observed_gpu_temp_c).to_bits() != first_gpu
                    || canonicalize_f64(s.ambient_temp_c).to_bits() != first_amb
                    || canonicalize_f64(s.cpu_power_w).to_bits() != first_cpu_p
                    || canonicalize_f64(s.gpu_power_w).to_bits() != first_gpu_p
                    || s.fan_duty_pct != first.fan_duty_pct
                    || s.pump_duty_pct != first.pump_duty_pct
            })
        };
        let win_k = 4usize.min(dataset.train.len()).min(dataset.holdout.len());
        if win_k >= 2 {
            let mut train_windows: std::collections::BTreeSet<[u8; 32]> =
                std::collections::BTreeSet::new();
            for w in dataset.train.windows(win_k) {
                if is_non_trivial_window(w) {
                    train_windows.insert(compute_relative_trajectory_digest_bytes(
                        w,
                        &dataset.train_provenance.raw_units,
                    ));
                }
            }
            for w in dataset.holdout.windows(win_k) {
                if !is_non_trivial_window(w) {
                    continue;
                }
                let hw = compute_relative_trajectory_digest_bytes(
                    w,
                    &dataset.holdout_provenance.raw_units,
                );
                if train_windows.contains(&hw) {
                    return Err(CalibrationError::DependentHoldout(
                        "holdout shares an identical contiguous sub-window with train trajectory"
                            .to_owned(),
                    ));
                }
            }
        }
    }

    let mut report = calibrate_thermal_plant_validated(
        &dataset.train,
        &dataset.holdout,
        initial,
        bounds,
        thresholds,
        max_iterations,
    )?;
    if mode == CalibrationMode::Certification {
        report.holdout_independence_verified = true;
        report.status = if report.thresholds_met {
            CalibrationStatus::Certified
        } else {
            CalibrationStatus::Rejected
        };
    } else {
        report.holdout_independence_verified = false;
        report.status = CalibrationStatus::DiagnosticOnly;
    }
    Ok(report)
}

/// Generates a synthetic deterministic trajectory from `truth` for testing/self-verification.
pub fn generate_synthetic_trajectory(
    truth: &ThermalPlantParams,
    schedule: &[(u64, f64, f64, f64, u8, u8)],
) -> Result<Vec<ThermalObservation>, CalibrationError> {
    if schedule.len() < 2 {
        return Err(CalibrationError::InsufficientSamples {
            split: "synthetic",
            count: schedule.len(),
        });
    }
    for (idx, &(t, p_cpu, p_gpu, amb, fan, pump)) in schedule.iter().enumerate() {
        if !p_cpu.is_finite()
            || !p_gpu.is_finite()
            || !amb.is_finite()
            || p_cpu < 0.0
            || p_gpu < 0.0
        {
            return Err(CalibrationError::InvalidSchedule(
                "power/ambient values must be finite and power >= 0.0",
            ));
        }
        if fan > 100 || pump > 100 {
            return Err(CalibrationError::InvalidSchedule(
                "fan or pump duty exceeds 100%",
            ));
        }
        if idx > 0 && t <= schedule[idx - 1].0 {
            return Err(CalibrationError::InvalidSchedule(
                "schedule timestamps must be strictly increasing",
            ));
        }
    }
    let solver = BackwardEulerSolver::default();
    let (t0, p_cpu0, p_gpu0, amb0, fan0, pump0) = schedule[0];
    let mut plant = AdversarialPlantEnvelope::new(*truth, amb0);
    plant.cpu_temp_c = amb0 + 15.0;
    plant.gpu_temp_c = amb0 + 12.0;
    plant.cpu_power_w = p_cpu0;
    plant.gpu_power_w = p_gpu0;
    plant.fan_duty_pct = fan0;
    plant.pump_duty_pct = pump0;
    plant.heatsink_temp_c =
        initial_heatsink_temp_qss(&plant, plant.cpu_temp_c, plant.gpu_temp_c, amb0)?;
    plant
        .validate_state(&solver)
        .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;

    let mut out = Vec::with_capacity(schedule.len());
    out.push(ThermalObservation {
        boot_ns: t0,
        cpu_power_w: canonicalize_f64(p_cpu0),
        gpu_power_w: canonicalize_f64(p_gpu0),
        ambient_temp_c: canonicalize_f64(amb0),
        fan_duty_pct: fan0,
        pump_duty_pct: pump0,
        observed_cpu_temp_c: canonicalize_f64(plant.cpu_temp_c),
        observed_gpu_temp_c: canonicalize_f64(plant.gpu_temp_c),
    });

    for win in schedule.windows(2) {
        let prev_t = win[0].0;
        let (cur_t, p_cpu, p_gpu, amb, fan, pump) = win[1];
        plant.cpu_power_w = canonicalize_f64(p_cpu);
        plant.gpu_power_w = canonicalize_f64(p_gpu);
        plant.ambient_temp_c = canonicalize_f64(amb);
        plant.fan_duty_pct = fan;
        plant.pump_duty_pct = pump;
        let dt_s = ((cur_t - prev_t) as f64) * 1e-9;
        let step = plant
            .step_dt(&solver, dt_s)
            .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;
        out.push(ThermalObservation {
            boot_ns: cur_t,
            cpu_power_w: canonicalize_f64(p_cpu),
            gpu_power_w: canonicalize_f64(p_gpu),
            ambient_temp_c: canonicalize_f64(amb),
            fan_duty_pct: fan,
            pump_duty_pct: pump,
            observed_cpu_temp_c: canonicalize_f64(step.cpu_temp_c),
            observed_gpu_temp_c: canonicalize_f64(step.gpu_temp_c),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibration_recovers_perturbed_plant_and_passes_independent_holdout() {
        let truth = ThermalPlantParams::default();
        // Rich excitation across CPU/GPU power, fan duty, and pump duty so all 8 params are identifiable.
        let train_sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..16u64)
            .map(|i| {
                let t = i * 2_000_000_000;
                let cpu_w = if i < 8 { 95.0 } else { 35.0 };
                let gpu_w = if i % 4 < 2 { 130.0 } else { 40.0 };
                let fan = if i < 5 {
                    30
                } else if i < 11 {
                    90
                } else {
                    50
                };
                let pump = if i % 3 == 0 { 80 } else { 0 };
                (t, cpu_w, gpu_w, 25.0, fan, pump)
            })
            .collect();
        let holdout_sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..12u64)
            .map(|i| {
                let t = (100 + i) * 2_000_000_000;
                let cpu_w = if i < 6 { 110.0 } else { 45.0 };
                let gpu_w = if i < 6 { 140.0 } else { 25.0 };
                let fan = if i < 4 { 40 } else { 85 };
                let pump = if i >= 6 { 70 } else { 20 };
                (t, cpu_w, gpu_w, 30.0, fan, pump)
            })
            .collect();

        let dataset = CalibrationDataset {
            train: generate_synthetic_trajectory(&truth, &train_sched).unwrap(),
            holdout: generate_synthetic_trajectory(&truth, &holdout_sched).unwrap(),
        };

        // Start from perturbed initial guess (+20% / -15%).
        let initial = ThermalPlantParams {
            c_cpu_j_per_k: truth.c_cpu_j_per_k * 1.2,
            c_gpu_j_per_k: truth.c_gpu_j_per_k * 0.85,
            c_sink_j_per_k: truth.c_sink_j_per_k * 1.15,
            r_cpu_to_sink_k_per_w: truth.r_cpu_to_sink_k_per_w * 1.2,
            r_gpu_to_sink_k_per_w: truth.r_gpu_to_sink_k_per_w * 0.85,
            r_sink_to_amb_base_k_per_w: truth.r_sink_to_amb_base_k_per_w * 1.15,
            fan_cooling_gain: truth.fan_cooling_gain * 0.85,
            pump_cooling_gain: truth.pump_cooling_gain * 1.2,
        };

        let report = calibrate_thermal_plant(
            &dataset,
            initial,
            ParameterBounds::default(),
            CalibrationThresholds::default(),
            40,
        )
        .unwrap();

        assert!(
            report.identifiability.identifiable,
            "all 8 params should be identifiable"
        );
        assert!(
            report.thresholds_met,
            "report failed thresholds: {report:?}"
        );
        assert!(report.holdout_metrics.combined_rmse_c < 2.0);
    }

    #[test]
    fn identifiability_flags_pump_gain_when_pump_never_activated() {
        let truth = ThermalPlantParams::default();
        let sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..8u64)
            .map(|i| (i * 2_000_000_000, 80.0, 90.0, 25.0, 60, 0))
            .collect();
        let samples = generate_synthetic_trajectory(&truth, &sched).unwrap();
        let id_rep =
            assess_identifiability(&truth, &ParameterBounds::default(), &samples, 1e-3).unwrap();
        assert!(!id_rep.identifiable);
        assert!(id_rep
            .unidentifiable_params
            .contains(&"pump_cooling_gain".to_owned()));
    }

    #[test]
    fn calibration_rejects_invalid_bounds_thresholds_schedules_and_extreme_values() {
        let truth = ThermalPlantParams::default();
        let sched = [
            (0u64, 40.0, 20.0, 25.0, 40u8, 50u8),
            (5_000_000_000, 70.0, 50.0, 25.0, 70, 80),
        ];
        let samples = generate_synthetic_trajectory(&truth, &sched).unwrap();
        let ds = CalibrationDataset {
            train: samples.clone(),
            holdout: samples.clone(),
        };

        // Inverted bounds must return Err(InvalidBounds), never panic in f64::clamp.
        let mut bad_bounds = ParameterBounds::default();
        bad_bounds.min.c_cpu_j_per_k = 90.0;
        bad_bounds.max.c_cpu_j_per_k = 10.0;
        assert!(matches!(
            calibrate_thermal_plant(&ds, truth, bad_bounds, CalibrationThresholds::default(), 5),
            Err(CalibrationError::InvalidBounds(_))
        ));

        // NaN sensitivity threshold must fail closed.
        assert!(matches!(
            assess_identifiability(&truth, &ParameterBounds::default(), &samples, f64::NAN),
            Err(CalibrationError::InvalidThresholds(_))
        ));

        // Infinite threshold in CalibrationThresholds must fail closed.
        let inf_th = CalibrationThresholds {
            max_holdout_rmse_c: f64::INFINITY,
            ..CalibrationThresholds::default()
        };
        assert!(matches!(
            calibrate_thermal_plant(&ds, truth, ParameterBounds::default(), inf_th, 5),
            Err(CalibrationError::InvalidThresholds(_))
        ));

        // Duplicate timestamps & >100% duty in generate_synthetic_trajectory fail closed.
        assert!(matches!(
            generate_synthetic_trajectory(
                &truth,
                &[(0, 40.0, 20.0, 25.0, 40, 50), (0, 40.0, 20.0, 25.0, 40, 50)]
            ),
            Err(CalibrationError::InvalidSchedule(_))
        ));
        assert!(matches!(
            generate_synthetic_trajectory(
                &truth,
                &[
                    (0, 40.0, 20.0, 25.0, 150, 50),
                    (1_000, 40.0, 20.0, 25.0, 50, 50)
                ]
            ),
            Err(CalibrationError::InvalidSchedule(_))
        ));

        // Extreme finite observation 1e200 must compute finite RMSE without squaring overflow.
        let mut extreme = samples;
        extreme[1].observed_cpu_temp_c = 1e200;
        let (m, _) = evaluate_trajectory(&truth, &extreme).unwrap();
        assert!(m.rmse_cpu_c.is_finite());
        assert!(m.combined_rmse_c.is_finite());
    }

    #[test]
    fn ha3_06_rejects_overlapping_train_and_holdout_timestamps() {
        let truth = ThermalPlantParams::default();
        let train = generate_synthetic_trajectory(
            &truth,
            &[
                (0, 45.0, 20.0, 25.0, 40, 20),
                (5_000_000_000, 80.0, 40.0, 25.0, 70, 50),
            ],
        )
        .expect("train");
        let ds = CalibrationDataset {
            train: train.clone(),
            holdout: train,
        };
        let err = calibrate_thermal_plant(
            &ds,
            truth,
            ParameterBounds::default(),
            CalibrationThresholds::default(),
            5,
        )
        .expect_err("overlapping train/holdout must be rejected");
        assert!(matches!(
            err,
            CalibrationError::SplitTimestampOverlap { .. }
        ));
    }

    #[test]
    fn ha3_06_independent_rk4_reference_quantifies_backward_euler_underprediction() {
        let p = ThermalPlantParams::default();
        let amb = 25.0f64;
        let p_cpu = 95.0f64;
        let p_gpu = 40.0f64;
        let fan_pct = 50u8;
        let pump_pct = 50u8;
        let fan_eff = 1.0 - (-2.0 * (f64::from(fan_pct) / 100.0)).exp();
        let pump_eff = 1.0 - (-2.0 * (f64::from(pump_pct) / 100.0)).exp();
        let r_sa = p.r_sink_to_amb_base_k_per_w
            / (1.0 + p.fan_cooling_gain * fan_eff + p.pump_cooling_gain * pump_eff);

        let deriv = |y: [f64; 3]| -> [f64; 3] {
            let [tc, tg, ts] = y;
            let dc = (p_cpu - (tc - ts) / p.r_cpu_to_sink_k_per_w) / p.c_cpu_j_per_k;
            let dg = (p_gpu - (tg - ts) / p.r_gpu_to_sink_k_per_w) / p.c_gpu_j_per_k;
            let ds = ((tc - ts) / p.r_cpu_to_sink_k_per_w + (tg - ts) / p.r_gpu_to_sink_k_per_w
                - (ts - amb) / r_sa)
                / p.c_sink_j_per_k;
            [dc, dg, ds]
        };

        let mut y = [amb, amb, amb];
        let mut obs = Vec::new();
        let h = 0.01f64;
        for sec in 0..=20u64 {
            obs.push(ThermalObservation {
                boot_ns: sec * 1_000_000_000,
                cpu_power_w: p_cpu,
                gpu_power_w: p_gpu,
                ambient_temp_c: amb,
                fan_duty_pct: fan_pct,
                pump_duty_pct: pump_pct,
                observed_cpu_temp_c: y[0],
                observed_gpu_temp_c: y[1],
            });
            for _ in 0..100 {
                let k1 = deriv(y);
                let y2 = [
                    y[0] + 0.5 * h * k1[0],
                    y[1] + 0.5 * h * k1[1],
                    y[2] + 0.5 * h * k1[2],
                ];
                let k2 = deriv(y2);
                let y3 = [
                    y[0] + 0.5 * h * k2[0],
                    y[1] + 0.5 * h * k2[1],
                    y[2] + 0.5 * h * k2[2],
                ];
                let k3 = deriv(y3);
                let y4 = [y[0] + h * k3[0], y[1] + h * k3[1], y[2] + h * k3[2]];
                let k4 = deriv(y4);
                for idx in 0..3 {
                    y[idx] += (h / 6.0) * (k1[idx] + 2.0 * k2[idx] + 2.0 * k3[idx] + k4[idx]);
                }
            }
        }

        let (metrics, _) = evaluate_trajectory(&p, &obs).expect("evaluate vs RK4");
        assert!(
            metrics.rmse_cpu_c < 1.0,
            "RMSE vs independent RK4 too large: {}",
            metrics.rmse_cpu_c
        );
        assert!(
            metrics.max_underprediction_cpu_c > 0.0 && metrics.bias_cpu_c < 0.0,
            "Backward Euler damping must measurably underpredict rising transient vs RK4 (bias={}, under={})",
            metrics.bias_cpu_c,
            metrics.max_underprediction_cpu_c
        );
        assert!(metrics.mae_cpu_c <= metrics.rmse_cpu_c + 1e-9);
    }

    #[test]
    fn r4_identifiability_rejects_two_way_and_three_way_structural_collinearity() {
        let truth = ThermalPlantParams::default();
        let bounds = ParameterBounds::default();

        let sched_2way: Vec<(u64, f64, f64, f64, u8, u8)> = (0..=40)
            .map(|k| {
                (
                    k * 1_000_000_000,
                    60.0 + (k % 5) as f64 * 10.0,
                    30.0,
                    25.0,
                    100,
                    100,
                )
            })
            .collect();
        let obs_2way = generate_synthetic_trajectory(&truth, &sched_2way).unwrap();
        let id_2way = assess_identifiability(&truth, &bounds, &obs_2way, 1e-3).unwrap();
        assert!(
            !id_2way.identifiable,
            "constant fan+pump schedule must be flagged structurally unidentifiable, got {id_2way:?}"
        );

        let sched_3way: Vec<(u64, f64, f64, f64, u8, u8)> = (0..=40)
            .map(|k| {
                let pump = if k < 20 { 30 } else { 90 };
                (
                    k * 1_000_000_000,
                    50.0 + (k % 4) as f64 * 15.0,
                    25.0 + (k % 3) as f64 * 10.0,
                    25.0,
                    80,
                    pump,
                )
            })
            .collect();
        let obs_3way = generate_synthetic_trajectory(&truth, &sched_3way).unwrap();
        let id_3way = assess_identifiability(&truth, &bounds, &obs_3way, 1e-3).unwrap();
        assert!(
            !id_3way.identifiable,
            "3-way collinear constant-fan / varying-pump schedule must be rejected by Gram rank check, got {id_3way:?}"
        );
    }

    #[test]
    fn a3_rc_002_certified_holdout_independence_provenance_rebasing_and_diagnostic_status() {
        let truth = ThermalPlantParams::default();
        let bounds = ParameterBounds::default();
        let thresholds = CalibrationThresholds::default();
        let units = RawUnits::default();

        let train_sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..=30)
            .map(|k| {
                let cpu_w = if k < 10 {
                    30.0
                } else if k < 20 {
                    95.0
                } else {
                    55.0
                };
                let gpu_w = if k < 15 { 15.0 } else { 85.0 };
                let fan = if k < 12 {
                    35
                } else if k < 22 {
                    85
                } else {
                    55
                };
                let pump = if k < 8 {
                    0
                } else if k < 24 {
                    75
                } else {
                    30
                };
                (k * 1_000_000_000, cpu_w, gpu_w, 25.0, fan, pump)
            })
            .collect();
        let train = generate_synthetic_trajectory(&truth, &train_sched).unwrap();
        let train_prov = SeriesProvenance {
            acquisition_id: "acq-train-001".to_owned(),
            run_id: "run-train-001".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&train, &units),
            interval_start_ns: train.first().unwrap().boot_ns,
            interval_end_ns: train.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };

        let (rebased_holdout, rebased_prov) =
            rebase_trajectory_preserving_provenance(&train, &train_prov, 500_000_000_000).unwrap();
        assert_eq!(rebased_prov.acquisition_id, train_prov.acquisition_id);
        assert_eq!(rebased_prov.run_id, train_prov.run_id);
        assert_eq!(
            rebased_prov.source_digest_sha256,
            train_prov.source_digest_sha256
        );
        assert_eq!(rebased_prov.rebased_from_start_ns, Some(0));

        let forged_holdout_prov = SeriesProvenance {
            acquisition_id: "acq-forged-002".to_owned(),
            run_id: "run-forged-002".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&rebased_holdout, &units),
            interval_start_ns: rebased_holdout.first().unwrap().boot_ns,
            interval_end_ns: rebased_holdout.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };
        let shifted_dup_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: rebased_holdout.clone(),
            train_provenance: train_prov.clone(),
            holdout_provenance: forged_holdout_prov,
        };
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &shifted_dup_ds,
                truth,
                bounds,
                thresholds,
                5,
                CalibrationMode::Certification
            ),
            Err(CalibrationError::DependentHoldout(_))
        ));

        let diag_rep = calibrate_thermal_plant_with_mode(
            &shifted_dup_ds,
            truth,
            bounds,
            thresholds,
            5,
            CalibrationMode::Diagnostic,
        )
        .expect("diagnostic mode succeeds with restricted status");
        assert_eq!(diag_rep.status, CalibrationStatus::DiagnosticOnly);
        assert!(!diag_rep.holdout_independence_verified);

        let holdout_sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..=25)
            .map(|k| {
                let cpu_w = if k < 8 {
                    70.0
                } else if k < 18 {
                    40.0
                } else {
                    105.0
                };
                let gpu_w = if k < 10 { 65.0 } else { 25.0 };
                let fan = if k < 10 { 70 } else { 45 };
                let pump = if k < 12 { 60 } else { 20 };
                (
                    1_000_000_000_000 + k * 1_000_000_000,
                    cpu_w,
                    gpu_w,
                    24.0,
                    fan,
                    pump,
                )
            })
            .collect();
        let holdout = generate_synthetic_trajectory(&truth, &holdout_sched).unwrap();
        let holdout_prov = SeriesProvenance {
            acquisition_id: "acq-holdout-002".to_owned(),
            run_id: "run-holdout-002".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&holdout, &units),
            interval_start_ns: holdout.first().unwrap().boot_ns,
            interval_end_ns: holdout.last().unwrap().boot_ns,
            raw_units: units,
            rebased_from_start_ns: None,
        };
        let cert_ds = CertifiedCalibrationDataset {
            train,
            holdout,
            train_provenance: train_prov,
            holdout_provenance: holdout_prov,
        };
        let cert_rep = calibrate_thermal_plant_with_mode(
            &cert_ds,
            truth,
            bounds,
            thresholds,
            5,
            CalibrationMode::Certification,
        )
        .expect("independent holdout must certify");
        assert_eq!(cert_rep.status, CalibrationStatus::Certified);
        assert!(cert_rep.holdout_independence_verified);
        assert!(cert_rep.thresholds_met);
    }

    #[test]
    fn f20_rebased_holdout_tampering_is_rejected_in_certification_mode() {
        let truth = ThermalPlantParams::default();
        let bounds = ParameterBounds::default();
        let thresholds = CalibrationThresholds::default();
        let units = RawUnits::default();

        let train_sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..=30)
            .map(|k| {
                let cpu_w = if k < 10 {
                    30.0
                } else if k < 20 {
                    95.0
                } else {
                    55.0
                };
                let gpu_w = if k < 15 { 15.0 } else { 85.0 };
                let fan = if k < 12 {
                    35
                } else if k < 22 {
                    85
                } else {
                    55
                };
                let pump = if k < 8 {
                    0
                } else if k < 24 {
                    75
                } else {
                    30
                };
                (k * 1_000_000_000, cpu_w, gpu_w, 25.0, fan, pump)
            })
            .collect();
        let train = generate_synthetic_trajectory(&truth, &train_sched).unwrap();
        let train_prov = SeriesProvenance {
            acquisition_id: "acq-train-f20".to_owned(),
            run_id: "run-train-f20".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&train, &units),
            interval_start_ns: train.first().unwrap().boot_ns,
            interval_end_ns: train.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };

        let holdout_sched: Vec<(u64, f64, f64, f64, u8, u8)> = (0..=25)
            .map(|k| {
                let cpu_w = if k < 8 {
                    70.0
                } else if k < 18 {
                    40.0
                } else {
                    105.0
                };
                let gpu_w = if k < 10 { 65.0 } else { 25.0 };
                let fan = if k < 10 { 70 } else { 45 };
                let pump = if k < 12 { 60 } else { 20 };
                (
                    1_000_000_000_000 + k * 1_000_000_000,
                    cpu_w,
                    gpu_w,
                    24.0,
                    fan,
                    pump,
                )
            })
            .collect();
        let holdout = generate_synthetic_trajectory(&truth, &holdout_sched).unwrap();
        let holdout_prov = SeriesProvenance {
            acquisition_id: "acq-holdout-f20".to_owned(),
            run_id: "run-holdout-f20".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&holdout, &units),
            interval_start_ns: holdout.first().unwrap().boot_ns,
            interval_end_ns: holdout.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };

        // Legitimate rebased independent holdout must certify cleanly.
        let (rebased_holdout, rebased_holdout_prov) =
            rebase_trajectory_preserving_provenance(&holdout, &holdout_prov, 2_000_000_000_000)
                .unwrap();
        assert_eq!(
            rebased_holdout_prov.rebased_from_start_ns,
            Some(1_000_000_000_000)
        );
        let valid_rebased_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: rebased_holdout.clone(),
            train_provenance: train_prov.clone(),
            holdout_provenance: rebased_holdout_prov.clone(),
        };
        let valid_rep = calibrate_thermal_plant_with_mode(
            &valid_rebased_ds,
            truth,
            bounds,
            thresholds,
            5,
            CalibrationMode::Certification,
        )
        .expect("untampered rebased independent holdout must certify");
        assert_eq!(valid_rep.status, CalibrationStatus::Certified);

        // Tampering with data in a rebased holdout while keeping rebased_from_start_ns = Some(...)
        // must be strictly rejected in Certification mode.
        let mut tampered_holdout = rebased_holdout.clone();
        tampered_holdout[5].observed_cpu_temp_c += 1.5;
        let tampered_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: tampered_holdout,
            train_provenance: train_prov.clone(),
            holdout_provenance: rebased_holdout_prov.clone(),
        };
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &tampered_ds,
                truth,
                bounds,
                thresholds,
                5,
                CalibrationMode::Certification
            ),
            Err(CalibrationError::InvalidProvenance(_))
        ));

        // Overflowing reconstructed original timestamp must fail closed with InvalidProvenance.
        let mut overflow_prov = rebased_holdout_prov;
        overflow_prov.rebased_from_start_ns = Some(u64::MAX);
        let overflow_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: rebased_holdout,
            train_provenance: train_prov,
            holdout_provenance: overflow_prov,
        };
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &overflow_ds,
                truth,
                bounds,
                thresholds,
                5,
                CalibrationMode::Certification
            ),
            Err(CalibrationError::InvalidProvenance(_))
        ));

        // Relative trajectory digest must bind raw_units.
        let mut alt_units = units.clone();
        alt_units.temp_unit = "kelvin".to_owned();
        assert_ne!(
            compute_relative_trajectory_digest_sha256(&train, &units),
            compute_relative_trajectory_digest_sha256(&train, &alt_units)
        );
    }

    #[test]
    fn f20_rebased_holdout_pre_rebase_overlap_is_rejected_in_certification_mode() {
        let truth = ThermalPlantParams::default();
        let bounds = ParameterBounds::default();
        let thresholds = CalibrationThresholds::default();
        let units = RawUnits::default();

        let make_sched = |start_ns: u64| -> Vec<(u64, f64, f64, f64, u8, u8)> {
            (0..=25)
                .map(|k| {
                    let cpu_w = if k < 8 {
                        70.0
                    } else if k < 18 {
                        40.0
                    } else {
                        105.0
                    };
                    let gpu_w = if k < 10 { 65.0 } else { 25.0 };
                    let fan = if k < 10 { 70 } else { 45 };
                    let pump = if k < 12 { 60 } else { 20 };
                    (start_ns + k * 1_000_000_000, cpu_w, gpu_w, 24.0, fan, pump)
                })
                .collect()
        };

        let train = generate_synthetic_trajectory(&truth, &make_sched(0)).unwrap();
        let train_prov = SeriesProvenance {
            acquisition_id: "acq-train-overlap".to_owned(),
            run_id: "run-train-overlap".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&train, &units),
            interval_start_ns: train.first().unwrap().boot_ns,
            interval_end_ns: train.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };

        // Case 1: Strict pre-rebase overlap [0..=25s] vs [10s..=35s], rebased to 2000s.
        let overlap_start = 10_000_000_000u64;
        let overlap_holdout =
            generate_synthetic_trajectory(&truth, &make_sched(overlap_start)).unwrap();
        let overlap_prov = SeriesProvenance {
            acquisition_id: "acq-holdout-overlap".to_owned(),
            run_id: "run-holdout-overlap".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&overlap_holdout, &units),
            interval_start_ns: overlap_holdout.first().unwrap().boot_ns,
            interval_end_ns: overlap_holdout.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };
        let (rebased_overlap, rebased_overlap_prov) = rebase_trajectory_preserving_provenance(
            &overlap_holdout,
            &overlap_prov,
            2_000_000_000_000,
        )
        .unwrap();
        let overlap_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: rebased_overlap,
            train_provenance: train_prov.clone(),
            holdout_provenance: rebased_overlap_prov,
        };
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &overlap_ds,
                truth,
                bounds,
                thresholds,
                5,
                CalibrationMode::Certification
            ),
            Err(CalibrationError::SplitTimestampOverlap { boot_ns }) if boot_ns == overlap_start
        ));

        // Case 2: Boundary-touching pre-rebase intervals [0..=25s] vs [25s..=50s], rebased to 2000s.
        let boundary_start = train_prov.interval_end_ns;
        let boundary_holdout =
            generate_synthetic_trajectory(&truth, &make_sched(boundary_start)).unwrap();
        let boundary_prov = SeriesProvenance {
            acquisition_id: "acq-holdout-boundary".to_owned(),
            run_id: "run-holdout-boundary".to_owned(),
            source_digest_sha256: compute_series_source_digest_sha256(&boundary_holdout, &units),
            interval_start_ns: boundary_holdout.first().unwrap().boot_ns,
            interval_end_ns: boundary_holdout.last().unwrap().boot_ns,
            raw_units: units.clone(),
            rebased_from_start_ns: None,
        };
        let (rebased_boundary, rebased_boundary_prov) = rebase_trajectory_preserving_provenance(
            &boundary_holdout,
            &boundary_prov,
            2_000_000_000_000,
        )
        .unwrap();
        let boundary_ds = CertifiedCalibrationDataset {
            train,
            holdout: rebased_boundary,
            train_provenance: train_prov,
            holdout_provenance: rebased_boundary_prov,
        };
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &boundary_ds,
                truth,
                bounds,
                thresholds,
                5,
                CalibrationMode::Certification
            ),
            Err(CalibrationError::SplitTimestampOverlap { boot_ns }) if boot_ns == boundary_start
        ));
    }

    #[test]
    fn f47_initial_heatsink_temp_follows_quasi_steady_state_balance_at_high_load() {
        let params = ThermalPlantParams::default();
        let solver = BackwardEulerSolver::default();
        let amb = 25.0;
        let first_cpu = 92.0;
        let first_gpu = 88.0;
        let fan_pct = 10u8;
        let pump_pct = 0u8;

        let mut plant = AdversarialPlantEnvelope::new(params, amb);
        plant.cpu_temp_c = first_cpu;
        plant.gpu_temp_c = first_gpu;
        plant.cpu_power_w = 110.0;
        plant.gpu_power_w = 120.0;
        plant.fan_duty_pct = fan_pct;
        plant.pump_duty_pct = pump_pct;

        let r_sa = plant.effective_sink_resistance().unwrap();
        let g_cs = 1.0 / params.r_cpu_to_sink_k_per_w;
        let g_gs = 1.0 / params.r_gpu_to_sink_k_per_w;
        let g_sa = 1.0 / r_sa;
        let expected_qss =
            (g_cs * first_cpu + g_gs * first_gpu + g_sa * amb) / (g_cs + g_gs + g_sa);

        let computed_qss = initial_heatsink_temp_qss(&plant, first_cpu, first_gpu, amb).unwrap();
        assert!(
            computed_qss > amb + 20.0 + 15.0,
            "QSS heatsink temp ({computed_qss}) must follow thermal balance and not cap at amb + 20"
        );
        assert!(
            (computed_qss - expected_qss).abs() < 1e-12,
            "computed_qss={computed_qss}, expected_qss={expected_qss}"
        );

        // Stepping from the QSS heatsink temperature must match evaluate_trajectory to machine precision.
        plant.heatsink_temp_c = computed_qss;
        let step1 = plant.step_dt(&solver, 1.0).unwrap();
        let samples = vec![
            ThermalObservation {
                boot_ns: 0,
                cpu_power_w: 110.0,
                gpu_power_w: 120.0,
                ambient_temp_c: amb,
                fan_duty_pct: fan_pct,
                pump_duty_pct: pump_pct,
                observed_cpu_temp_c: first_cpu,
                observed_gpu_temp_c: first_gpu,
            },
            ThermalObservation {
                boot_ns: 1_000_000_000,
                cpu_power_w: 110.0,
                gpu_power_w: 120.0,
                ambient_temp_c: amb,
                fan_duty_pct: fan_pct,
                pump_duty_pct: pump_pct,
                observed_cpu_temp_c: step1.cpu_temp_c,
                observed_gpu_temp_c: step1.gpu_temp_c,
            },
        ];
        let (metrics, _) = evaluate_trajectory(&params, &samples).unwrap();
        assert!(
            metrics.max_abs_err_c < 1e-12,
            "evaluate_trajectory should reproduce QSS-initialized step exactly, got max_abs_err_c={}",
            metrics.max_abs_err_c
        );
    }

    #[test]
    fn polish_r7_canonical_units_trimmed_ids_rebase_validation_and_zero_start_convergence() {
        let truth = ThermalPlantParams::default();
        let sched_train: Vec<(u64, f64, f64, f64, u8, u8)> = (0..12)
            .map(|i| {
                (
                    1_000_000_000 + i * 1_000_000_000,
                    if i < 6 { 55.0 } else { 95.0 },
                    if i < 6 { 30.0 } else { 75.0 },
                    24.0,
                    if i < 6 { 45 } else { 85 },
                    if i < 6 { 0 } else { 60 },
                )
            })
            .collect();
        let sched_holdout: Vec<(u64, f64, f64, f64, u8, u8)> = (0..12)
            .map(|i| {
                (
                    50_000_000_000 + i * 1_000_000_000,
                    if i < 6 { 40.0 } else { 80.0 },
                    if i < 6 { 20.0 } else { 60.0 },
                    25.0,
                    if i < 6 { 50 } else { 75 },
                    if i < 6 { 20 } else { 40 },
                )
            })
            .collect();
        let train = generate_synthetic_trajectory(&truth, &sched_train).expect("train traj");
        let holdout = generate_synthetic_trajectory(&truth, &sched_holdout).expect("holdout traj");
        let units = RawUnits::default();

        let make_prov =
            |acq: &str, run: &str, samples: &[ThermalObservation], u: &RawUnits| SeriesProvenance {
                acquisition_id: acq.to_owned(),
                run_id: run.to_owned(),
                source_digest_sha256: compute_series_source_digest_sha256(samples, u),
                interval_start_ns: samples.first().unwrap().boot_ns,
                interval_end_ns: samples.last().unwrap().boot_ns,
                raw_units: u.clone(),
                rebased_from_start_ns: None,
            };

        // 1. P1: Non-canonical RawUnits must be rejected (e.g. Fahrenheit or milli-C).
        let bad_units = RawUnits {
            temp_unit: "degF".to_owned(),
            ..Default::default()
        };
        let bad_units_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: holdout.clone(),
            train_provenance: make_prov("acq-train", "run-train", &train, &bad_units),
            holdout_provenance: make_prov("acq-holdout", "run-holdout", &holdout, &units),
        };
        assert!(
            calibrate_thermal_plant_with_mode(
                &bad_units_ds,
                truth,
                ParameterBounds::default(),
                CalibrationThresholds::default(),
                4,
                CalibrationMode::Certification,
            )
            .is_err(),
            "non-canonical RawUnits must be rejected"
        );

        // 2. P2: Untrimmed / control-char IDs and rebase_trajectory_preserving_provenance validation.
        let ws_prov = make_prov("acq-train ", "run-train", &train, &units);
        assert!(rebase_trajectory_preserving_provenance(&train, &ws_prov, 2_000_000_000).is_err());

        let ctrl_prov = make_prov(
            "acq
train",
            "run-train",
            &train,
            &units,
        );
        assert!(
            rebase_trajectory_preserving_provenance(&train, &ctrl_prov, 2_000_000_000).is_err()
        );

        // 3. P2: Coordinate descent escapes exact zero initial parameter (e.g. pump_cooling_gain == 0.0).
        let mut zero_init = truth;
        zero_init.pump_cooling_gain = 0.0;
        let ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: holdout.clone(),
            train_provenance: make_prov("acq-train", "run-train", &train, &units),
            holdout_provenance: make_prov("acq-holdout", "run-holdout", &holdout, &units),
        };
        let rep = calibrate_thermal_plant_with_mode(
            &ds,
            zero_init,
            ParameterBounds::default(),
            CalibrationThresholds::default(),
            8,
            CalibrationMode::Certification,
        )
        .expect("calibration from zero pump_cooling_gain must succeed");
        assert!(
            rep.calibrated_params.pump_cooling_gain > 0.0,
            "coordinate descent must move off exact 0.0 using span-scaled step"
        );

        // 4. P1: Trimmed/sub-slice holdout (train[1..]) rebased to disjoint timestamps must be rejected.
        let sub_holdout: Vec<ThermalObservation> = train[1..]
            .iter()
            .map(|o| {
                let mut c = *o;
                c.boot_ns += 100_000_000_000;
                c
            })
            .collect();
        let leaked_ds = CertifiedCalibrationDataset {
            train: train.clone(),
            holdout: sub_holdout.clone(),
            train_provenance: make_prov("acq-train", "run-train", &train, &units),
            holdout_provenance: make_prov("acq-leaked", "run-leaked", &sub_holdout, &units),
        };
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &leaked_ds,
                truth,
                ParameterBounds::default(),
                CalibrationThresholds::default(),
                4,
                CalibrationMode::Certification,
            ),
            Err(CalibrationError::DependentHoldout(_))
        ));

        // 5. P2: Diagnostic mode must also reject non-canonical RawUnits.
        assert!(matches!(
            calibrate_thermal_plant_with_mode(
                &bad_units_ds,
                truth,
                ParameterBounds::default(),
                CalibrationThresholds::default(),
                4,
                CalibrationMode::Diagnostic,
            ),
            Err(CalibrationError::InvalidProvenance(_))
        ));
    }

    #[test]
    fn rc_a3_15_identifiability_report_rejects_duplicate_sensitivity_keys() {
        struct DupMapAccess {
            idx: usize,
        }
        impl<'de> serde::de::MapAccess<'de> for DupMapAccess {
            type Error = serde::de::value::Error;
            fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
            where
                K: serde::de::DeserializeSeed<'de>,
            {
                if self.idx < 2 {
                    seed.deserialize(serde::de::value::StrDeserializer::new("r_cpu_hs"))
                        .map(Some)
                } else {
                    Ok(None)
                }
            }
            fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
            where
                V: serde::de::DeserializeSeed<'de>,
            {
                let v = if self.idx == 0 { 0.0 } else { 1.5 };
                self.idx += 1;
                seed.deserialize(serde::de::value::F64Deserializer::new(v))
            }
        }
        let de = serde::de::value::MapAccessDeserializer::new(DupMapAccess { idx: 0 });
        let err = deserialize_canonical_f64_map(de)
            .expect_err("duplicate sensitivities key must fail closed");
        assert!(err.to_string().contains("duplicate key"));
    }
}
