// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic Backward Euler implicit ODE solver and simulation Verdict types.
//!
//! Aligns with Phase 1 / §2.4 / Contract C08 & C11:
//! - Default tolerances: `abs_tol = 1e-9`, `rel_tol = 1e-9`, `max_iters = 32`.
//! - Uses pure-Rust `det_exp`/`det_ln` without platform `libm`.
//! - Any `NaN`, `Inf`, singular Jacobian, or iteration limit overflow returns
//!   `Err(SolverError::SolverNonConvergence { .. })`, which maps to
//!   `Verdict::InfrastructureError`.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::math::{canonicalize_f64, det_exp};

static FAN_COOLING_EXP_LUT: OnceLock<[f64; 101]> = OnceLock::new();

#[inline]
fn finite_residual(r: f64) -> Option<f64> {
    if r.is_finite() {
        Some(canonicalize_f64(r))
    } else {
        None
    }
}

#[inline]
pub(crate) fn fan_cooling_exp(fan_duty_pct: u8) -> f64 {
    let lut = FAN_COOLING_EXP_LUT.get_or_init(|| {
        let mut table = [0.0; 101];
        for (pct, slot) in table.iter_mut().enumerate() {
            let fan_frac = (pct as f64) / 100.0;
            *slot = det_exp(-2.0 * fan_frac);
        }
        table
    });
    lut[usize::from(fan_duty_pct.min(100))]
}

/// Failure returned by `BackwardEulerSolver` on non-convergence or non-finite values.
#[derive(Debug, Clone, PartialEq, Error, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SolverError {
    #[error("solver non-convergence after {iter} iterations (residual={residual:?}): {reason}")]
    SolverNonConvergence {
        reason: String,
        iter: usize,
        #[serde(
            default,
            serialize_with = "crate::math::serialize_canonical_opt_f64",
            deserialize_with = "crate::math::deserialize_canonical_opt_f64"
        )]
        residual: Option<f64>,
    },
}

/// Structured reasons for `Verdict::InfrastructureError` (Contract C11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum InfraErrorReason {
    SolverNonConvergence {
        reason: String,
        iter: usize,
        #[serde(
            default,
            serialize_with = "crate::math::serialize_canonical_opt_f64",
            deserialize_with = "crate::math::deserialize_canonical_opt_f64"
        )]
        residual: Option<f64>,
    },
    SameTimeMicrostepLimitExceeded {
        t_ns: u64,
        limit: u32,
    },
    RetroEventRejected {
        t_ns: u64,
        frontier_t_ns: u64,
    },
}

/// Simulation / oracle verdict taxonomy (Contract C11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Verdict {
    Pass,
    Violation { reasons: Vec<String> },
    Inconclusive { reason: String },
    NotApplicable,
    InfrastructureError { reason: InfraErrorReason },
}

impl From<SolverError> for Verdict {
    fn from(err: SolverError) -> Self {
        match err {
            SolverError::SolverNonConvergence {
                reason,
                iter,
                residual,
            } => Self::InfrastructureError {
                reason: InfraErrorReason::SolverNonConvergence {
                    reason,
                    iter,
                    residual: residual.and_then(finite_residual),
                },
            },
        }
    }
}

/// Deterministic implicit Backward Euler solver (`y_{n+1} = y_n + dt * f(t_{n+1}, y_{n+1})`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackwardEulerSolver {
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub abs_tol: f64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub rel_tol: f64,
    pub max_iters: usize,
}

impl Default for BackwardEulerSolver {
    fn default() -> Self {
        Self {
            abs_tol: 1e-9,
            rel_tol: 1e-9,
            max_iters: 32,
        }
    }
}

impl BackwardEulerSolver {
    pub const fn new(abs_tol: f64, rel_tol: f64, max_iters: usize) -> Self {
        Self {
            abs_tol,
            rel_tol,
            max_iters,
        }
    }

    /// Returns a copy with canonicalized tolerance floats (`-0.0 -> +0.0`).
    #[inline]
    pub fn canonicalized(self) -> Self {
        Self {
            abs_tol: canonicalize_f64(self.abs_tol),
            rel_tol: canonicalize_f64(self.rel_tol),
            max_iters: self.max_iters,
        }
    }

    /// Solves the implicit scalar Backward Euler equation:
    /// `G(y) = y - y_prev - dt * f(t_next, y) = 0`
    /// using Newton-Raphson with analytic derivative `df_dy(t_next, y)`.
    pub fn step_scalar<F, DF>(
        &self,
        t_next: f64,
        y_prev: f64,
        dt: f64,
        f: F,
        df_dy: DF,
    ) -> Result<f64, SolverError>
    where
        F: Fn(f64, f64) -> f64,
        DF: Fn(f64, f64) -> f64,
    {
        if !self.abs_tol.is_finite()
            || self.abs_tol <= 0.0
            || !self.rel_tol.is_finite()
            || self.rel_tol <= 0.0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "invalid solver tolerances (abs_tol/rel_tol must be finite and > 0.0)"
                    .to_owned(),
                iter: 0,
                residual: None,
            });
        }
        if !t_next.is_finite() || !y_prev.is_finite() || !dt.is_finite() || dt <= 0.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite input or non-positive dt".to_owned(),
                iter: 0,
                residual: None,
            });
        }

        let mut y = canonicalize_f64(y_prev);
        let mut last_residual = f64::INFINITY;

        for iter in 1..=self.max_iters {
            let fv = f(t_next, y);
            let dfv = df_dy(t_next, y);
            if !fv.is_finite() || !dfv.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite RHS or Jacobian evaluation".to_owned(),
                    iter,
                    residual: None,
                });
            }

            let g = y - y_prev - dt * fv;
            let abs_g = g.abs();
            last_residual = abs_g;
            let tol = self.abs_tol + self.rel_tol * y.abs().max(y_prev.abs());
            if !abs_g.is_finite() || !tol.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite residual or tolerance overflow".to_owned(),
                    iter,
                    residual: None,
                });
            }
            if abs_g <= tol {
                return Ok(canonicalize_f64(y));
            }

            let dg = 1.0 - dt * dfv;
            if !dg.is_finite() || dg.abs() < 1e-18 {
                return Err(SolverError::SolverNonConvergence {
                    reason: "singular or non-finite Newton Jacobian".to_owned(),
                    iter,
                    residual: finite_residual(abs_g),
                });
            }

            let delta = g / dg;
            let y_next = y - delta;
            if !y_next.is_finite() {
                return Err(SolverError::SolverNonConvergence {
                    reason: "non-finite iterate produced".to_owned(),
                    iter,
                    residual: finite_residual(abs_g),
                });
            }

            y = canonicalize_f64(y_next);
            if delta.abs() <= tol {
                // Verify residual at converged iterate.
                let final_f = f(t_next, y);
                if !final_f.is_finite() {
                    return Err(SolverError::SolverNonConvergence {
                        reason: "non-finite RHS at converged iterate".to_owned(),
                        iter,
                        residual: None,
                    });
                }
                let final_g = (y - y_prev - dt * final_f).abs();
                let final_tol = self.abs_tol + self.rel_tol * y.abs().max(y_prev.abs());
                if !final_g.is_finite() || !final_tol.is_finite() {
                    return Err(SolverError::SolverNonConvergence {
                        reason: "non-finite converged residual or tolerance overflow".to_owned(),
                        iter,
                        residual: None,
                    });
                }
                if final_g <= final_tol {
                    return Ok(y);
                }
                last_residual = final_g;
            }
        }

        Err(SolverError::SolverNonConvergence {
            reason: format!("exceeded max_iters ({})", self.max_iters),
            iter: self.max_iters,
            residual: finite_residual(last_residual),
        })
    }

    /// Advances a 1-node thermal RC plant with fan-assisted convection using the
    /// exact closed-form linear Backward Euler step and cached `0..=100` fan-cooling LUT:
    /// `dT/dt = (P - (T - T_amb) / R_eff(fan_duty)) / C_th`.
    #[allow(clippy::too_many_arguments)]
    pub fn step_thermal_plant(
        &self,
        t_next_s: f64,
        temp_prev_c: f64,
        ambient_c: f64,
        power_w: f64,
        r_th_base: f64,
        c_th: f64,
        fan_duty_pct: u8,
        dt_s: f64,
    ) -> Result<f64, SolverError> {
        if !self.abs_tol.is_finite()
            || self.abs_tol <= 0.0
            || !self.rel_tol.is_finite()
            || self.rel_tol <= 0.0
            || self.max_iters == 0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "invalid solver tolerances or max_iters".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        if !t_next_s.is_finite()
            || !temp_prev_c.is_finite()
            || !ambient_c.is_finite()
            || !power_w.is_finite()
            || power_w < 0.0
            || !dt_s.is_finite()
            || dt_s <= 0.0
        {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite input or non-positive dt".to_owned(),
                iter: 0,
                residual: None,
            });
        }
        if !r_th_base.is_finite() || r_th_base <= 0.0 || !c_th.is_finite() || c_th <= 0.0 {
            return Err(SolverError::SolverNonConvergence {
                reason: "invalid thermal RC parameters".to_owned(),
                iter: 0,
                residual: None,
            });
        }

        // Higher fan duty reduces effective thermal resistance via cached deterministic exp().
        let cooling_boost = 1.0 + 1.5 * (1.0 - fan_cooling_exp(fan_duty_pct));
        let r_eff = r_th_base / cooling_boost;
        let inv_tau = 1.0 / (r_eff * c_th);
        let denom = 1.0 + dt_s * inv_tau;
        if !denom.is_finite() || denom.abs() < 1e-18 {
            return Err(SolverError::SolverNonConvergence {
                reason: "singular or non-finite linear Backward Euler denominator".to_owned(),
                iter: 1,
                residual: None,
            });
        }

        let numer = temp_prev_c + dt_s * ((power_w / c_th) + ambient_c * inv_tau);
        let temp_next = numer / denom;
        if !temp_next.is_finite() {
            return Err(SolverError::SolverNonConvergence {
                reason: "non-finite thermal plant step result".to_owned(),
                iter: 1,
                residual: None,
            });
        }

        let rhs = (power_w - (temp_next - ambient_c) / r_eff) / c_th;
        let residual = ((temp_next - temp_prev_c) - dt_s * rhs).abs();
        let scale = temp_next.abs().max(temp_prev_c.abs());
        let tol = self.abs_tol + self.rel_tol * scale;
        if !residual.is_finite() || !tol.is_finite() || residual > tol {
            return Err(SolverError::SolverNonConvergence {
                reason: "thermal plant step residual exceeded tolerance".to_owned(),
                iter: 1,
                residual: finite_residual(residual),
            });
        }

        Ok(canonicalize_f64(temp_next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_tolerances_fail_immediately() {
        let mut bad = BackwardEulerSolver {
            abs_tol: 0.0,
            ..Default::default()
        };
        let err = bad.step_scalar(0.1, 40.0, 0.1, |_, _| 0.0, |_, _| 0.0);
        assert!(matches!(
            err,
            Err(SolverError::SolverNonConvergence { iter: 0, .. })
        ));
        bad.abs_tol = 1e-9;
        bad.rel_tol = f64::NAN;
        let err2 = bad.step_scalar(0.1, 40.0, 0.1, |_, _| 0.0, |_, _| 0.0);
        assert!(matches!(
            err2,
            Err(SolverError::SolverNonConvergence { iter: 0, .. })
        ));
    }

    #[test]
    fn step_thermal_plant_rejects_overflowing_tolerance() {
        let solver = BackwardEulerSolver {
            abs_tol: f64::MAX,
            rel_tol: f64::MAX,
            ..Default::default()
        };
        let err = solver.step_thermal_plant(0.1, 40.0, 25.0, 50.0, 1.0, 10.0, 50, 0.1);
        assert!(matches!(
            err,
            Err(SolverError::SolverNonConvergence { iter: 1, .. })
        ));
    }

    #[test]
    fn step_thermal_plant_verifies_residual_against_tolerance() {
        let ultra_tight = BackwardEulerSolver {
            abs_tol: f64::MIN_POSITIVE,
            rel_tol: f64::MIN_POSITIVE,
            max_iters: 16,
        };
        let err = ultra_tight.step_thermal_plant(1.0, 50.0, 25.0, 1e12, 0.35, 18.0, 50, 0.1);
        assert!(
            matches!(err, Err(SolverError::SolverNonConvergence { iter: 1, .. })),
            "expected residual non-convergence error, got {err:?}"
        );
    }
}
