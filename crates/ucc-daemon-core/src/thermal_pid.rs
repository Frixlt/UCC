// SPDX-License-Identifier: GPL-3.0-or-later
//! Closed-loop RAPL `PL1` thermal PID controller (`V2.THERMAL.PID`).
//!
//! Pure, deterministic, `#![forbid(unsafe_code)]`, zero-panic controller with:
//! - Anti-sawtooth temperature deadband;
//! - Clamped integral anti-windup;
//! - Derivative-on-measurement (no setpoint kick);
//! - Optional `energy_uj` package power feed-forward damping;
//! - Asymmetric slew-rate limiting (faster throttle-down than ramp-up);
//! - Fail-safe rollback to baseline `PL1` on sensor dropout, `thermald` conflict, or invalid sample.

const MIN_VALID_TEMP_C: f64 = 0.0;
const MAX_VALID_TEMP_C: f64 = 125.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThermalPidConfig {
    pub target_temp_c: f64,
    pub deadband_c: f64,
    pub baseline_pl1_mw: u32,
    pub pl1_min_mw: u32,
    pub pl1_max_mw: u32,
    pub kp_mw_per_c: f64,
    pub ki_mw_per_c_s: f64,
    pub kd_mw_s_per_c: f64,
    pub feed_forward_gain: f64,
    pub max_step_up_mw_per_s: f64,
    pub max_step_down_mw_per_s: f64,
    pub max_dropout_ms: u64,
}

impl Default for ThermalPidConfig {
    fn default() -> Self {
        Self {
            target_temp_c: 85.0,
            deadband_c: 1.5,
            baseline_pl1_mw: 45_000,
            pl1_min_mw: 15_000,
            pl1_max_mw: 65_000,
            kp_mw_per_c: 1_200.0,
            ki_mw_per_c_s: 150.0,
            kd_mw_s_per_c: 400.0,
            feed_forward_gain: 0.15,
            max_step_up_mw_per_s: 2_500.0,
            max_step_down_mw_per_s: 6_000.0,
            max_dropout_ms: 5_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThermalPidInput {
    pub temp_c: f64,
    pub dt_ms: u64,
    pub package_power_mw: Option<f64>,
    pub thermald_conflict: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThermalPidFault {
    SensorDropout,
    InvalidSample,
    ThermaldConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermalPidOutput {
    pub pl1_mw: u32,
    pub fault: Option<ThermalPidFault>,
    pub rolled_back: bool,
}

#[derive(Debug, Clone)]
pub struct ThermalPidController {
    cfg: ThermalPidConfig,
    integral_mw: f64,
    last_temp_c: Option<f64>,
    current_pl1_mw: f64,
}

impl ThermalPidController {
    pub fn new(cfg: ThermalPidConfig) -> Self {
        let lo = f64::from(cfg.pl1_min_mw.min(cfg.pl1_max_mw));
        let hi = f64::from(cfg.pl1_min_mw.max(cfg.pl1_max_mw));
        let start = f64::from(cfg.baseline_pl1_mw).clamp(lo, hi);
        Self {
            cfg,
            integral_mw: 0.0,
            last_temp_c: None,
            current_pl1_mw: start,
        }
    }

    pub fn config(&self) -> ThermalPidConfig {
        self.cfg
    }

    /// P0 suspend / shutdown / profile-switch rollback to safe baseline `PL1`.
    pub fn reset_to_baseline(&mut self) -> ThermalPidOutput {
        let lo = self.cfg.pl1_min_mw.min(self.cfg.pl1_max_mw);
        let hi = self.cfg.pl1_min_mw.max(self.cfg.pl1_max_mw);
        let base = self.cfg.baseline_pl1_mw.clamp(lo, hi);
        self.integral_mw = 0.0;
        self.last_temp_c = None;
        self.current_pl1_mw = f64::from(base);
        ThermalPidOutput {
            pl1_mw: base,
            fault: None,
            rolled_back: true,
        }
    }

    pub fn step(&mut self, input: ThermalPidInput) -> ThermalPidOutput {
        if input.thermald_conflict {
            let mut out = self.reset_to_baseline();
            out.fault = Some(ThermalPidFault::ThermaldConflict);
            return out;
        }
        if input.dt_ms == 0 || input.dt_ms > self.cfg.max_dropout_ms {
            let mut out = self.reset_to_baseline();
            out.fault = Some(ThermalPidFault::SensorDropout);
            return out;
        }
        if !input.temp_c.is_finite()
            || !(MIN_VALID_TEMP_C..=MAX_VALID_TEMP_C).contains(&input.temp_c)
        {
            let mut out = self.reset_to_baseline();
            out.fault = Some(ThermalPidFault::InvalidSample);
            return out;
        }

        let dt_s = (input.dt_ms as f64) / 1_000.0;
        let raw_err = self.cfg.target_temp_c - input.temp_c;
        if raw_err.abs() <= self.cfg.deadband_c {
            self.last_temp_c = Some(input.temp_c);
            return ThermalPidOutput {
                pl1_mw: self.current_pl1_mw.round() as u32,
                fault: None,
                rolled_back: false,
            };
        }
        let err = raw_err - raw_err.signum() * self.cfg.deadband_c;

        let p_term = self.cfg.kp_mw_per_c * err;
        let d_term = match self.last_temp_c {
            Some(prev) => -self.cfg.kd_mw_s_per_c * ((input.temp_c - prev) / dt_s),
            None => 0.0,
        };
        let ff_term = match input.package_power_mw {
            Some(pwr) if pwr.is_finite() && pwr > f64::from(self.cfg.baseline_pl1_mw) => {
                -self.cfg.feed_forward_gain * (pwr - f64::from(self.cfg.baseline_pl1_mw))
            }
            _ => 0.0,
        };

        let lo = f64::from(self.cfg.pl1_min_mw.min(self.cfg.pl1_max_mw));
        let hi = f64::from(self.cfg.pl1_min_mw.max(self.cfg.pl1_max_mw));
        let max_i = (hi - lo).max(0.0);
        self.integral_mw =
            (self.integral_mw + self.cfg.ki_mw_per_c_s * err * dt_s).clamp(-max_i, max_i);

        let desired =
            (f64::from(self.cfg.baseline_pl1_mw) + p_term + self.integral_mw + d_term + ff_term)
                .clamp(lo, hi);

        let max_up = (self.cfg.max_step_up_mw_per_s * dt_s).max(0.0);
        let max_down = (self.cfg.max_step_down_mw_per_s * dt_s).max(0.0);
        let delta = (desired - self.current_pl1_mw).clamp(-max_down, max_up);
        self.current_pl1_mw = (self.current_pl1_mw + delta).clamp(lo, hi);
        self.last_temp_c = Some(input.temp_c);

        ThermalPidOutput {
            pl1_mw: self.current_pl1_mw.round() as u32,
            fault: None,
            rolled_back: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttles_down_on_step_load_and_respects_slew_rate() {
        let mut pid = ThermalPidController::new(ThermalPidConfig::default());
        let out1 = pid.step(ThermalPidInput {
            temp_c: 95.0,
            dt_ms: 1_000,
            package_power_mw: Some(55_000.0),
            thermald_conflict: false,
        });
        assert!(out1.fault.is_none());
        assert!(out1.pl1_mw < 45_000);
        assert!(
            out1.pl1_mw >= 39_000,
            "slew down limit violated: {}",
            out1.pl1_mw
        );
    }

    #[test]
    fn deadband_prevents_sawtooth_oscillation() {
        let mut pid = ThermalPidController::new(ThermalPidConfig::default());
        let o1 = pid.step(ThermalPidInput {
            temp_c: 85.5,
            dt_ms: 1_000,
            package_power_mw: None,
            thermald_conflict: false,
        });
        let o2 = pid.step(ThermalPidInput {
            temp_c: 84.5,
            dt_ms: 1_000,
            package_power_mw: None,
            thermald_conflict: false,
        });
        assert_eq!(o1.pl1_mw, 45_000);
        assert_eq!(o2.pl1_mw, 45_000);
    }

    #[test]
    fn sensor_dropout_invalid_sample_and_thermald_conflict_roll_back_to_baseline() {
        let mut pid = ThermalPidController::new(ThermalPidConfig::default());
        let _ = pid.step(ThermalPidInput {
            temp_c: 96.0,
            dt_ms: 1_000,
            package_power_mw: None,
            thermald_conflict: false,
        });

        let drop = pid.step(ThermalPidInput {
            temp_c: 90.0,
            dt_ms: 10_000,
            package_power_mw: None,
            thermald_conflict: false,
        });
        assert_eq!(drop.fault, Some(ThermalPidFault::SensorDropout));
        assert!(drop.rolled_back);
        assert_eq!(drop.pl1_mw, 45_000);

        let nan = pid.step(ThermalPidInput {
            temp_c: f64::NAN,
            dt_ms: 1_000,
            package_power_mw: None,
            thermald_conflict: false,
        });
        assert_eq!(nan.fault, Some(ThermalPidFault::InvalidSample));
        assert_eq!(nan.pl1_mw, 45_000);

        let conflict = pid.step(ThermalPidInput {
            temp_c: 80.0,
            dt_ms: 1_000,
            package_power_mw: None,
            thermald_conflict: true,
        });
        assert_eq!(conflict.fault, Some(ThermalPidFault::ThermaldConflict));
        assert!(conflict.rolled_back);
        assert_eq!(conflict.pl1_mw, 45_000);
    }
}
