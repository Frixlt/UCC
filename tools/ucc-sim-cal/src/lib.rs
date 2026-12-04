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
use ucc_sim_runtime::plant::{
    ActuatorChange, AdversarialPlantEnvelope, ThermalPlantParams, TimestampedActuatorEvent,
};
use ucc_sim_runtime::solver::BackwardEulerSolver;

/// Single time-ordered thermal observation sample (`C08` monotonic `boot_ns`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ThermalObservation {
    pub boot_ns: u64,
    pub cpu_power_w: f64,
    pub gpu_power_w: f64,
    pub ambient_temp_c: f64,
    pub fan_duty_pct: u8,
    pub pump_duty_pct: u8,
    pub observed_cpu_temp_c: f64,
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
                pump_cooling_gain: 0.1,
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
    pub max_train_rmse_c: f64,
    pub max_holdout_rmse_c: f64,
    pub max_holdout_abs_err_c: f64,
    /// Minimum required L2 sensitivity norm (deg C per relative parameter step) to consider a parameter identifiable.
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
    pub rmse_cpu_c: f64,
    pub rmse_gpu_c: f64,
    pub combined_rmse_c: f64,
    pub max_abs_err_c: f64,
    pub sample_count: usize,
}

/// Parametric identifiability report derived from finite-difference sensitivities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdentifiabilityReport {
    pub sensitivities: BTreeMap<String, f64>,
    pub unidentifiable_params: Vec<String>,
    pub min_sensitivity: f64,
    pub max_sensitivity: f64,
    pub identifiable: bool,
}

/// Complete deterministic calibration & holdout verification report (`STAND.CAL`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibrationReport {
    pub calibrated_params: ThermalPlantParams,
    pub train_metrics: TrajectoryMetrics,
    pub holdout_metrics: TrajectoryMetrics,
    pub identifiability: IdentifiabilityReport,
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
    #[error("solver failure during trajectory evaluation: {0}")]
    SolverFailure(String),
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

/// Evaluates `params` over a time-ordered trajectory using `AdversarialPlantEnvelope` + `BackwardEulerSolver`.
pub fn evaluate_trajectory(
    params: &ThermalPlantParams,
    samples: &[ThermalObservation],
) -> Result<(TrajectoryMetrics, Vec<(f64, f64)>), CalibrationError> {
    validate_split("trajectory", samples)?;
    let solver = BackwardEulerSolver::default();
    let first = samples[0];
    let mut plant = AdversarialPlantEnvelope::new(*params, first.ambient_temp_c);
    plant.cpu_temp_c = first.observed_cpu_temp_c;
    plant.gpu_temp_c = first.observed_gpu_temp_c;
    plant.heatsink_temp_c = 0.5
        * (first.observed_cpu_temp_c + first.observed_gpu_temp_c).min(first.ambient_temp_c + 20.0);
    plant.cpu_power_w = first.cpu_power_w;
    plant.gpu_power_w = first.gpu_power_w;
    plant.fan_duty_pct = first.fan_duty_pct;
    plant.pump_duty_pct = first.pump_duty_pct;

    let mut preds = Vec::with_capacity(samples.len());
    preds.push((plant.cpu_temp_c, plant.gpu_temp_c));

    let mut sq_cpu = 0.0f64;
    let mut sq_gpu = 0.0f64;
    let mut max_abs = 0.0f64;

    for win in samples.windows(2) {
        let prev = win[0];
        let cur = win[1];
        let events = [
            TimestampedActuatorEvent {
                boot_ns: prev.boot_ns,
                change: ActuatorChange::CpuPowerW(cur.cpu_power_w),
            },
            TimestampedActuatorEvent {
                boot_ns: prev.boot_ns,
                change: ActuatorChange::GpuPowerW(cur.gpu_power_w),
            },
            TimestampedActuatorEvent {
                boot_ns: prev.boot_ns,
                change: ActuatorChange::AmbientTempC(cur.ambient_temp_c),
            },
            TimestampedActuatorEvent {
                boot_ns: prev.boot_ns,
                change: ActuatorChange::FanDutyPct(cur.fan_duty_pct),
            },
            TimestampedActuatorEvent {
                boot_ns: prev.boot_ns,
                change: ActuatorChange::PumpDutyPct(cur.pump_duty_pct),
            },
        ];
        let out = plant
            .step_multi_rate(&solver, prev.boot_ns, cur.boot_ns, &events)
            .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;
        preds.push((out.cpu_temp_c, out.gpu_temp_c));

        let err_cpu = (out.cpu_temp_c - cur.observed_cpu_temp_c).abs();
        let err_gpu = (out.gpu_temp_c - cur.observed_gpu_temp_c).abs();
        sq_cpu += err_cpu * err_cpu;
        sq_gpu += err_gpu * err_gpu;
        max_abs = max_abs.max(err_cpu).max(err_gpu);
    }

    let n = (samples.len() - 1) as f64;
    let rmse_cpu_c = canonicalize_f64((sq_cpu / n).sqrt());
    let rmse_gpu_c = canonicalize_f64((sq_gpu / n).sqrt());
    let combined_rmse_c = canonicalize_f64(((sq_cpu + sq_gpu) / (2.0 * n)).sqrt());
    Ok((
        TrajectoryMetrics {
            rmse_cpu_c,
            rmse_gpu_c,
            combined_rmse_c,
            max_abs_err_c: canonicalize_f64(max_abs),
            sample_count: samples.len(),
        },
        preds,
    ))
}

/// Computes finite-difference sensitivity for every `ThermalPlantParams` parameter on `samples`.
pub fn assess_identifiability(
    params: &ThermalPlantParams,
    bounds: &ParameterBounds,
    samples: &[ThermalObservation],
    min_sensitivity: f64,
) -> Result<IdentifiabilityReport, CalibrationError> {
    let (_, base_preds) = evaluate_trajectory(params, samples)?;
    let base_arr = params_to_array(params);
    let min_arr = params_to_array(&bounds.min);
    let max_arr = params_to_array(&bounds.max);

    let mut sensitivities = BTreeMap::new();
    let mut unidentifiable_params = Vec::new();
    let mut min_s = f64::INFINITY;
    let mut max_s = 0.0f64;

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
            let (_, pert_preds) = evaluate_trajectory(&p_params, samples)?;
            let mut sum_sq = 0.0f64;
            for ((bc, bg), (pc, pg)) in base_preds.iter().zip(pert_preds.iter()).skip(1) {
                let dc = pc - bc;
                let dg = pg - bg;
                sum_sq += dc * dc + dg * dg;
            }
            let n = (base_preds.len().saturating_sub(1)).max(1) as f64;
            let rel_step = actual_delta / base_arr[i].max(1e-6);
            canonicalize_f64((sum_sq / (2.0 * n)).sqrt() / rel_step)
        };
        min_s = min_s.min(sens);
        max_s = max_s.max(sens);
        let name = PARAM_NAMES[i].to_owned();
        if sens < min_sensitivity {
            unidentifiable_params.push(name.clone());
        }
        sensitivities.insert(name, sens);
    }

    if !min_s.is_finite() {
        min_s = 0.0;
    }
    Ok(IdentifiabilityReport {
        sensitivities,
        identifiable: unidentifiable_params.is_empty(),
        unidentifiable_params,
        min_sensitivity: canonicalize_f64(min_s),
        max_sensitivity: canonicalize_f64(max_s),
    })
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

    let min_arr = params_to_array(&bounds.min);
    let max_arr = params_to_array(&bounds.max);
    let mut cur = params_to_array(&initial);
    for i in 0..8 {
        cur[i] = cur[i].clamp(min_arr[i], max_arr[i]);
    }

    let (mut best_train, _) = evaluate_trajectory(&array_to_params(cur), &dataset.train)?;
    let mut step_frac = 0.20f64;
    let mut iterations = 0usize;

    for iter in 0..max_iters {
        iterations = iter + 1;
        let mut improved = false;
        for i in 0..8 {
            let delta = (cur[i] * step_frac).max(1e-4);
            for dir in [-1.0f64, 1.0f64] {
                let cand_val = (cur[i] + dir * delta).clamp(min_arr[i], max_arr[i]);
                if (cand_val - cur[i]).abs() <= 1e-12 {
                    continue;
                }
                let mut cand = cur;
                cand[i] = cand_val;
                let (metrics, _) = evaluate_trajectory(&array_to_params(cand), &dataset.train)?;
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
    let (holdout_metrics, _) = evaluate_trajectory(&calibrated_params, &dataset.holdout)?;
    let identifiability = assess_identifiability(
        &calibrated_params,
        &bounds,
        &dataset.train,
        thresholds.min_parameter_sensitivity,
    )?;

    // Declared conservative uncertainty bound (1.5x holdout max abs error, floor 0.5 C).
    let declared_uncertainty_c = canonicalize_f64((holdout_metrics.max_abs_err_c * 1.5).max(0.5));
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

    let mut out = Vec::with_capacity(schedule.len());
    out.push(ThermalObservation {
        boot_ns: t0,
        cpu_power_w: p_cpu0,
        gpu_power_w: p_gpu0,
        ambient_temp_c: amb0,
        fan_duty_pct: fan0,
        pump_duty_pct: pump0,
        observed_cpu_temp_c: plant.cpu_temp_c,
        observed_gpu_temp_c: plant.gpu_temp_c,
    });

    for win in schedule.windows(2) {
        let prev_t = win[0].0;
        let (cur_t, p_cpu, p_gpu, amb, fan, pump) = win[1];
        let events = [
            TimestampedActuatorEvent {
                boot_ns: prev_t,
                change: ActuatorChange::CpuPowerW(p_cpu),
            },
            TimestampedActuatorEvent {
                boot_ns: prev_t,
                change: ActuatorChange::GpuPowerW(p_gpu),
            },
            TimestampedActuatorEvent {
                boot_ns: prev_t,
                change: ActuatorChange::AmbientTempC(amb),
            },
            TimestampedActuatorEvent {
                boot_ns: prev_t,
                change: ActuatorChange::FanDutyPct(fan),
            },
            TimestampedActuatorEvent {
                boot_ns: prev_t,
                change: ActuatorChange::PumpDutyPct(pump),
            },
        ];
        let step = plant
            .step_multi_rate(&solver, prev_t, cur_t, &events)
            .map_err(|e| CalibrationError::SolverFailure(format!("{e:?}")))?;
        out.push(ThermalObservation {
            boot_ns: cur_t,
            cpu_power_w: p_cpu,
            gpu_power_w: p_gpu,
            ambient_temp_c: amb,
            fan_duty_pct: fan,
            pump_duty_pct: pump,
            observed_cpu_temp_c: step.cpu_temp_c,
            observed_gpu_temp_c: step.gpu_temp_c,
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
}
