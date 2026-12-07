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
use ucc_sim_runtime::math::canonicalize_f64;
use ucc_sim_runtime::plant::{AdversarialPlantEnvelope, ThermalPlantParams};
use ucc_sim_runtime::solver::BackwardEulerSolver;

/// Single time-ordered thermal observation sample (`C08` monotonic `boot_ns`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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

/// Independent train and holdout trajectories (`G-PLANT`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationDataset {
    pub train: Vec<ThermalObservation>,
    pub holdout: Vec<ThermalObservation>,
}

/// Physical min/max bounds for all 8 `ThermalPlantParams` fields.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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
            min_parameter_sensitivity: 1e-3,
        }
    }
}

/// Error metrics computed on a trajectory.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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
            formatter.write_str("a map of string keys to finite f64 values")
        }

        fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut out = BTreeMap::new();
            while let Some((k, v)) =
                access.next_entry::<String, ucc_sim_runtime::math::CanonicalF64>()?
            {
                out.insert(k, v.0);
            }
            Ok(out)
        }
    }
    deserializer.deserialize_map(CanonicalF64MapVisitor)
}

/// Parametric identifiability report derived from finite-difference sensitivities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
        thresholds.min_parameter_sensitivity,
    ];
    if vals.iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return Err(CalibrationError::InvalidThresholds(
            "all thresholds must be finite and > 0.0",
        ));
    }
    Ok(())
}

fn evaluate_trajectory_into(
    params: &ThermalPlantParams,
    samples: &[ThermalObservation],
    mut preds_out: Option<&mut Vec<(f64, f64)>>,
    mut errs_scratch: Option<&mut Vec<(f64, f64)>>,
) -> Result<Option<TrajectoryMetrics>, CalibrationError> {
    let solver = BackwardEulerSolver::default();
    let first = samples[0];
    let first_amb = canonicalize_f64(first.ambient_temp_c);
    let first_cpu = canonicalize_f64(first.observed_cpu_temp_c);
    let first_gpu = canonicalize_f64(first.observed_gpu_temp_c);
    let mut plant = AdversarialPlantEnvelope::new(*params, first_amb);
    plant.cpu_temp_c = first_cpu;
    plant.gpu_temp_c = first_gpu;
    let mean_die = 0.5 * first_cpu + 0.5 * first_gpu;
    plant.heatsink_temp_c = canonicalize_f64(mean_die.min(first_amb + 20.0));
    plant.cpu_power_w = canonicalize_f64(first.cpu_power_w);
    plant.gpu_power_w = canonicalize_f64(first.gpu_power_w);
    plant.fan_duty_pct = first.fan_duty_pct;
    plant.pump_duty_pct = first.pump_duty_pct;
    plant
        .validate_state(&solver)
        .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;

    if let Some(preds) = preds_out.as_deref_mut() {
        preds.clear();
        preds.reserve(samples.len());
        preds.push((plant.cpu_temp_c, plant.gpu_temp_c));
    }
    let compute_metrics = errs_scratch.is_some();
    if let Some(errs) = errs_scratch.as_deref_mut() {
        errs.clear();
        errs.reserve(samples.len() - 1);
    }
    let mut max_abs = 0.0f64;
    let mut max_under_cpu = 0.0f64;
    let mut max_under_gpu = 0.0f64;
    let mut pred_peak_cpu = plant.cpu_temp_c;
    let mut obs_peak_cpu = samples[0].observed_cpu_temp_c;
    let mut prev_pred_cpu = plant.cpu_temp_c;
    let mut deriv_errs = Vec::with_capacity(samples.len().saturating_sub(1));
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

        if let Some(errs) = errs_scratch.as_deref_mut() {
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
                deriv_errs.push(de);
            }
            prev_pred_cpu = pred_cpu;
        }
    }

    if !compute_metrics {
        return Ok(None);
    }
    let errs = errs_scratch.as_deref().map_or(&[][..], Vec::as_slice);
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
        for &de in &deriv_errs {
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
    let mut errs = Vec::with_capacity(samples.len() - 1);
    let metrics = evaluate_trajectory_into(params, samples, Some(&mut preds), Some(&mut errs))?
        .expect("metrics requested");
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
    let mut pert_preds = Vec::with_capacity(samples.len());
    let base_arr = params_to_array(params);
    let min_arr = params_to_array(&bounds.min);
    let max_arr = params_to_array(&bounds.max);

    let mut sensitivities = BTreeMap::new();
    let mut unidentifiable_params = Vec::new();
    let mut min_s = f64::INFINITY;
    let mut max_s = 0.0f64;
    let mut jacobian_cols: [Vec<f64>; 8] = std::array::from_fn(|_| Vec::new());

    for i in 0..8 {
        let delta = (base_arr[i] * 0.05).max(1e-3);
        let mut perturbed = base_arr;
        let plus = (base_arr[i] + delta).min(max_arr[i]);
        let minus = (base_arr[i] - delta).max(min_arr[i]);
        let actual_delta = if (plus - base_arr[i]).abs() >= (base_arr[i] - minus).abs() {
            perturbed[i] = plus;
            plus - base_arr[i]
        } else {
            perturbed[i] = minus;
            base_arr[i] - minus
        };
        let sens = if actual_delta <= 1e-12 {
            0.0
        } else {
            let p_params = array_to_params(perturbed);
            let _ = evaluate_trajectory_into(&p_params, samples, Some(&mut pert_preds), None)?;
            let mut max_d = 0.0f64;
            for ((bc, bg), (pc, pg)) in base_preds.iter().zip(pert_preds.iter()).skip(1) {
                let dc = (pc - bc).abs();
                let dg = (pg - bg).abs();
                max_d = max_d.max(dc).max(dg);
            }
            let scale = if base_arr[i].abs() > 1e-6 {
                base_arr[i].abs()
            } else {
                1.0
            };
            let rel_step = actual_delta / scale;
            if max_d == 0.0 || !rel_step.is_finite() || rel_step <= 1e-15 {
                0.0
            } else {
                let mut sum_sq = 0.0f64;
                let col = &mut jacobian_cols[i];
                col.reserve((base_preds.len().saturating_sub(1)) * 2);
                for ((bc, bg), (pc, pg)) in base_preds.iter().zip(pert_preds.iter()).skip(1) {
                    let dc = pc - bc;
                    let dg = pg - bg;
                    col.push(dc / rel_step);
                    col.push(dg / rel_step);
                    let sc = dc / max_d;
                    let sg = dg / max_d;
                    sum_sq += sc * sc + sg * sg;
                }
                let n = (base_preds.len().saturating_sub(1)).max(1) as f64;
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
    let mut max_collinearity_cosine = 0.0f64;
    let mut col_scales = [0.0f64; 8];
    for i in 0..8 {
        col_scales[i] = jacobian_cols[i].iter().fold(0.0f64, |m, &v| m.max(v.abs()));
    }
    for i in 0..8 {
        let si = col_scales[i];
        if jacobian_cols[i].is_empty() || !si.is_finite() || si <= 1e-12 {
            continue;
        }
        let norm_i = jacobian_cols[i]
            .iter()
            .map(|&v| {
                let u = v / si;
                u * u
            })
            .sum::<f64>()
            .sqrt();
        if !norm_i.is_finite() || norm_i <= 1e-12 {
            continue;
        }
        for j in (i + 1)..8 {
            let sj = col_scales[j];
            if jacobian_cols[j].len() != jacobian_cols[i].len() || !sj.is_finite() || sj <= 1e-12 {
                continue;
            }
            let norm_j = jacobian_cols[j]
                .iter()
                .map(|&v| {
                    let u = v / sj;
                    u * u
                })
                .sum::<f64>()
                .sqrt();
            if !norm_j.is_finite() || norm_j <= 1e-12 {
                continue;
            }
            let dot: f64 = jacobian_cols[i]
                .iter()
                .zip(jacobian_cols[j].iter())
                .map(|(&a, &b)| (a / si) * (b / sj))
                .sum();
            let cos = (dot / (norm_i * norm_j)).abs().min(1.0);
            if cos.is_finite() && cos > max_collinearity_cosine {
                max_collinearity_cosine = cos;
            }
        }
    }
    Ok(IdentifiabilityReport {
        sensitivities,
        identifiable: unidentifiable_params.is_empty() && max_collinearity_cosine < 0.99999,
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
    validate_bounds_and_params(&initial, &bounds, false)?;
    validate_thresholds(&thresholds)?;
    {
        let train_start = dataset.train[0].boot_ns;
        let train_end = dataset.train[dataset.train.len() - 1].boot_ns;
        let hold_start = dataset.holdout[0].boot_ns;
        let hold_end = dataset.holdout[dataset.holdout.len() - 1].boot_ns;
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

    let mut errs_scratch = Vec::with_capacity(dataset.train.len().max(dataset.holdout.len()));
    let mut best_train = evaluate_trajectory_into(
        &array_to_params(cur),
        &dataset.train,
        None,
        Some(&mut errs_scratch),
    )?
    .expect("metrics requested");
    let mut step_frac = 0.20f64;
    let mut iterations = 0usize;

    for iter in 0..max_iters {
        iterations = iter + 1;
        let mut improved = false;
        for i in 0..8 {
            let delta = (cur[i] * step_frac).max(1e-4);
            let orig_bits = canonicalize_f64(cur[i]).to_bits();
            for dir in [-1.0f64, 1.0f64] {
                let cand_val = (cur[i] + dir * delta).clamp(min_arr[i], max_arr[i]);
                if (cand_val - cur[i]).abs() <= 1e-12 {
                    continue;
                }
                if dir > 0.0 && canonicalize_f64(cand_val).to_bits() == orig_bits {
                    continue;
                }
                let mut cand = cur;
                cand[i] = cand_val;
                let metrics = evaluate_trajectory_into(
                    &array_to_params(cand),
                    &dataset.train,
                    None,
                    Some(&mut errs_scratch),
                )?
                .expect("metrics requested");
                if metrics.combined_rmse_c + 1e-9 < best_train.combined_rmse_c {
                    cur = cand;
                    best_train = metrics;
                    improved = true;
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
    let holdout_metrics = evaluate_trajectory_into(
        &calibrated_params,
        &dataset.holdout,
        None,
        Some(&mut errs_scratch),
    )?
    .expect("metrics requested");
    let identifiability = assess_identifiability_validated(
        &calibrated_params,
        &bounds,
        &dataset.train,
        thresholds.min_parameter_sensitivity,
    )?;

    // Declared conservative uncertainty bound (1.5x holdout max abs error, floor 0.5 C).
    let declared_uncertainty_c = canonicalize_f64((holdout_metrics.max_abs_err_c * 1.5).max(0.5));
    if !declared_uncertainty_c.is_finite() {
        return Err(CalibrationError::SolverFailure(
            "non-finite declared_uncertainty_c".to_owned(),
        ));
    }
    let thresholds_met = best_train.combined_rmse_c <= thresholds.max_train_rmse_c
        && holdout_metrics.combined_rmse_c <= thresholds.max_holdout_rmse_c
        && holdout_metrics.max_abs_err_c <= thresholds.max_holdout_abs_err_c
        && identifiability.identifiable;

    Ok(CalibrationReport {
        calibrated_params,
        train_metrics: best_train,
        holdout_metrics,
        identifiability,
        declared_uncertainty_c,
        thresholds_met,
        iterations,
    })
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
    plant.heatsink_temp_c = amb0 + 10.0;
    plant.cpu_power_w = p_cpu0;
    plant.gpu_power_w = p_gpu0;
    plant.fan_duty_pct = fan0;
    plant.pump_duty_pct = pump0;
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
}
