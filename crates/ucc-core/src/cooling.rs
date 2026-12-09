// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure fan cooling mathematics ported from `FanControlWorker.hpp`.
//!
//! Combines linear fan-curve interpolation, falling hysteresis, asymmetric EWMA
//! temperature/speed filtering, hardware fan-off/min-speed limits, and critical
//! temperature safety overrides.

use crate::error::ValidationError;
use crate::fan::{FanCurve, FanPoint, FanProfile, PumpPoint};
use serde::{Deserialize, Serialize};

/// Asymmetric Exponentially Weighted Moving Average filter for temperatures.
///
/// Reacts quickly to rising temperatures (`alpha_rising = 0.5`) while smoothing
/// cool-down (`alpha_falling = 0.15`) to avoid oscillating fan speeds.
#[derive(Debug, Clone)]
pub struct TemperatureFilter {
    value: Option<f64>,
    alpha_rising: f64,
    alpha_falling: f64,
}

impl Default for TemperatureFilter {
    fn default() -> Self {
        Self::new(Self::DEFAULT_ALPHA_RISING, Self::DEFAULT_ALPHA_FALLING)
    }
}

impl TemperatureFilter {
    pub const DEFAULT_ALPHA_RISING: f64 = 0.5;
    pub const DEFAULT_ALPHA_FALLING: f64 = 0.15;
    pub const MIN_ALPHA: f64 = 1e-4;

    const fn sanitize_alpha(alpha: f64, fallback: f64) -> f64 {
        if alpha >= Self::MIN_ALPHA && alpha <= 1.0 {
            alpha
        } else if alpha > 1.0 && alpha != f64::INFINITY {
            1.0
        } else {
            fallback
        }
    }

    /// Creates a new filter, sanitizing `alpha_rising` and `alpha_falling` so they are always
    /// finite and strictly within `(0.0..=1.0]` (preventing `NaN`/`Inf` poisoning or frozen
    /// filters from disabling overheat protection).
    pub const fn new(alpha_rising: f64, alpha_falling: f64) -> Self {
        Self {
            value: None,
            alpha_rising: Self::sanitize_alpha(alpha_rising, Self::DEFAULT_ALPHA_RISING),
            alpha_falling: Self::sanitize_alpha(alpha_falling, Self::DEFAULT_ALPHA_FALLING),
        }
    }

    /// Checked constructor that rejects non-finite or out-of-range `[1e-4..=1.0]` alphas.
    pub fn try_new(alpha_rising: f64, alpha_falling: f64) -> Result<Self, ValidationError> {
        if !alpha_rising.is_finite() || alpha_rising < Self::MIN_ALPHA || alpha_rising > 1.0 {
            return Err(ValidationError::Custom(format!(
                "alpha_rising {alpha_rising} must be finite and within [1e-4..=1.0]"
            )));
        }
        if !alpha_falling.is_finite() || alpha_falling < Self::MIN_ALPHA || alpha_falling > 1.0 {
            return Err(ValidationError::Custom(format!(
                "alpha_falling {alpha_falling} must be finite and within [1e-4..=1.0]"
            )));
        }
        Ok(Self {
            value: None,
            alpha_rising,
            alpha_falling,
        })
    }

    pub const fn alpha_rising(&self) -> f64 {
        self.alpha_rising
    }

    pub const fn alpha_falling(&self) -> f64 {
        self.alpha_falling
    }

    pub fn add_value(&mut self, raw_temp_c: i32) {
        let raw = f64::from(raw_temp_c);
        match self.value {
            None => self.value = Some(raw),
            Some(prev) if !prev.is_finite() => {
                // Recover immediately if internal state is ever non-finite.
                self.value = Some(raw);
            }
            Some(prev) => {
                let alpha = if raw > prev {
                    self.alpha_rising
                } else {
                    self.alpha_falling
                };
                let next = prev + alpha * (raw - prev);
                self.value = Some(if next.is_finite() { next } else { raw });
            }
        }
    }

    /// Alias for [`Self::add_value`].
    pub fn push(&mut self, raw_temp_c: i32) {
        self.add_value(raw_temp_c);
    }

    pub fn filtered_value(&self) -> i32 {
        match self.value {
            Some(v) if v.is_finite() => v.round() as i32,
            // Fail-safe: never cast NaN to 0 (which would disable overheat protection).
            Some(_) => FanControlLogic::OVERHEAT_TEMPERATURE_C,
            None => 0,
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.value.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanLogicType {
    Cpu,
    Gpu,
}

/// Optional temporary curve overrides (live preview in UI) layered over a profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemporaryFanCurves {
    pub cpu: Vec<FanPoint>,
    pub gpu: Vec<FanPoint>,
    pub water_cooler_fan: Vec<FanPoint>,
    pub pump: Vec<PumpPoint>,
}

impl TemporaryFanCurves {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !self.cpu.is_empty() {
            FanCurve::validate_slice(&self.cpu)?;
        }
        if !self.gpu.is_empty() {
            FanCurve::validate_slice(&self.gpu)?;
        }
        if !self.water_cooler_fan.is_empty() {
            FanCurve::validate_slice(&self.water_cooler_fan)?;
        }
        if !self.pump.is_empty() {
            PumpPoint::validate_slice(&self.pump)?;
        }
        Ok(())
    }

    pub fn apply_to_profile(&self, base: &FanProfile, fan_index: usize) -> FanProfile {
        FanProfile {
            id: base.id.clone(),
            name: base.name.clone(),
            table_cpu: if fan_index == 0 && !self.cpu.is_empty() {
                self.cpu.clone()
            } else {
                base.table_cpu.clone()
            },
            table_gpu: if fan_index > 0 && !self.gpu.is_empty() {
                self.gpu.clone()
            } else {
                base.table_gpu.clone()
            },
            table_pump: if !self.pump.is_empty() {
                self.pump.clone()
            } else {
                base.table_pump.clone()
            },
            table_water_cooler_fan: if !self.water_cooler_fan.is_empty() {
                self.water_cooler_fan.clone()
            } else {
                base.table_water_cooler_fan.clone()
            },
        }
    }
}

/// Typed thermal safety override policy decoupled from the smoothed curve regulator (`A1-RC-003`).
///
/// The raw emergency thermal predicate evaluates every incoming temperature sample directly,
/// guaranteeing zero smoothing lag on sudden thermal spikes (e.g., 50 -> 90 °C on a flat-zero curve).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThermalSafetyPolicy {
    pub critical_temp_c: i32,
    pub emergency_temp_c: i32,
    pub critical_min_speed_percent: u8,
    pub emergency_min_speed_percent: u8,
    pub hysteresis_deg: i32,
}

impl ThermalSafetyPolicy {
    pub const MIN_CRITICAL_SPEED_PERCENT: u8 = 50;
    pub const MIN_EMERGENCY_SPEED_PERCENT: u8 = 80;

    pub const DEFAULT: Self = Self {
        critical_temp_c: FanControlLogic::CRITICAL_TEMPERATURE_C,
        emergency_temp_c: FanControlLogic::OVERHEAT_TEMPERATURE_C,
        critical_min_speed_percent: 80,
        emergency_min_speed_percent: 100,
        hysteresis_deg: FanControlLogic::HYSTERESIS_DEG,
    };

    /// Constructs a validated thermal safety policy (clamping/enforcing monotonic thresholds).
    #[must_use]
    pub const fn new(
        critical_temp_c: i32,
        emergency_temp_c: i32,
        critical_min_speed_percent: u8,
        emergency_min_speed_percent: u8,
        hysteresis_deg: i32,
    ) -> Self {
        let crit_t = if critical_temp_c < 40 {
            40
        } else if critical_temp_c > 95 {
            95
        } else {
            critical_temp_c
        };
        let emerg_t = if emergency_temp_c <= crit_t {
            crit_t + 5
        } else if emergency_temp_c > 105 {
            105
        } else {
            emergency_temp_c
        };
        let crit_spd = if critical_min_speed_percent < Self::MIN_CRITICAL_SPEED_PERCENT {
            Self::MIN_CRITICAL_SPEED_PERCENT
        } else if critical_min_speed_percent > 100 {
            100
        } else {
            critical_min_speed_percent
        };
        let min_emerg_spd = if crit_spd > Self::MIN_EMERGENCY_SPEED_PERCENT {
            crit_spd
        } else {
            Self::MIN_EMERGENCY_SPEED_PERCENT
        };
        let emerg_spd = if emergency_min_speed_percent < min_emerg_spd {
            min_emerg_spd
        } else if emergency_min_speed_percent > 100 {
            100
        } else {
            emergency_min_speed_percent
        };
        let hyst = if hysteresis_deg < 0 {
            0
        } else if hysteresis_deg > 10 {
            10
        } else {
            hysteresis_deg
        };
        Self {
            critical_temp_c: crit_t,
            emergency_temp_c: emerg_t,
            critical_min_speed_percent: crit_spd,
            emergency_min_speed_percent: emerg_spd,
            hysteresis_deg: hyst,
        }
    }

    /// Pure stateless raw thermal emergency predicate (decoupled from EWMA/hysteresis).
    /// Returns `Some(floor_speed)` when `temp_c` breaches `critical_temp_c` or `emergency_temp_c`.
    #[must_use]
    pub const fn evaluate_raw_emergency_floor(&self, temp_c: i32) -> Option<u8> {
        let p = Self::new(
            self.critical_temp_c,
            self.emergency_temp_c,
            self.critical_min_speed_percent,
            self.emergency_min_speed_percent,
            self.hysteresis_deg,
        );
        if temp_c >= p.emergency_temp_c {
            Some(p.emergency_min_speed_percent)
        } else if temp_c >= p.critical_temp_c {
            Some(p.critical_min_speed_percent)
        } else {
            None
        }
    }

    /// Combines the raw-sample emergency predicate and hysteresis-held effective temperature
    /// with the smoothed regulator output.
    #[must_use]
    pub const fn apply_emergency_floor(
        &self,
        raw_temp_c: i32,
        effective_temp_c: i32,
        regulated_speed: i32,
    ) -> i32 {
        let worst = if raw_temp_c >= effective_temp_c {
            raw_temp_c
        } else {
            effective_temp_c
        };
        match self.evaluate_raw_emergency_floor(worst) {
            Some(floor) => {
                let floor_i32 = floor as i32;
                if floor_i32 > regulated_speed {
                    floor_i32
                } else {
                    regulated_speed
                }
            }
            None => regulated_speed,
        }
    }
}

impl Default for ThermalSafetyPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-fan controller implementing interpolation, hysteresis, EWMA speed smoothing,
/// hardware limits, and decoupled raw emergency thermal override.
#[derive(Debug, Clone)]
pub struct FanControlLogic {
    fan_profile: FanProfile,
    logic_type: FanLogicType,
    policy: ThermalSafetyPolicy,
    temp_filter: TemperatureFilter,
    latest_speed_percent: u8,
    smoothed_speed: Option<f64>,
    last_effective_temp: Option<i32>,
    fans_min_speed_hw_limit: i32,
    fans_off_available: bool,
}

impl FanControlLogic {
    pub const HYSTERESIS_DEG: i32 = 3;
    pub const SPEED_ALPHA_UP: f64 = 0.4;
    pub const SPEED_ALPHA_DOWN: f64 = 0.08;
    pub const CRITICAL_TEMPERATURE_C: i32 = 80;
    pub const OVERHEAT_TEMPERATURE_C: i32 = 90;

    pub fn new(fan_profile: FanProfile, logic_type: FanLogicType) -> Self {
        Self::with_policy(fan_profile, logic_type, ThermalSafetyPolicy::DEFAULT)
    }

    pub fn with_policy(
        fan_profile: FanProfile,
        logic_type: FanLogicType,
        policy: ThermalSafetyPolicy,
    ) -> Self {
        let policy = ThermalSafetyPolicy::new(
            policy.critical_temp_c,
            policy.emergency_temp_c,
            policy.critical_min_speed_percent,
            policy.emergency_min_speed_percent,
            policy.hysteresis_deg,
        );
        Self {
            fan_profile,
            logic_type,
            policy,
            temp_filter: TemperatureFilter::default(),
            latest_speed_percent: 0,
            smoothed_speed: None,
            last_effective_temp: None,
            fans_min_speed_hw_limit: 0,
            fans_off_available: true,
        }
    }

    #[must_use]
    pub const fn safety_policy(&self) -> ThermalSafetyPolicy {
        self.policy
    }

    pub fn set_fans_min_speed_hw_limit(&mut self, speed: i32) {
        self.fans_min_speed_hw_limit = speed.clamp(0, 100);
    }

    pub fn set_fans_off_available(&mut self, available: bool) {
        self.fans_off_available = available;
    }

    pub fn update_fan_profile(&mut self, fan_profile: FanProfile) {
        self.fan_profile = fan_profile;
    }

    pub fn fan_profile(&self) -> &FanProfile {
        &self.fan_profile
    }

    pub fn speed_percent(&self) -> u8 {
        self.latest_speed_percent
    }

    pub fn filtered_temperature(&self) -> i32 {
        self.temp_filter.filtered_value()
    }

    /// Feeds a raw temperature sample in degrees Celsius and returns the updated speed (`0..=100`).
    /// For empty/absent fan curves, prefer [`Self::report_temperature_checked`].
    pub fn report_temperature(&mut self, temperature_c: i32) -> u8 {
        match self.report_temperature_checked(temperature_c) {
            Some(speed) => speed,
            None => {
                let effective_temp = self
                    .last_effective_temp
                    .unwrap_or_else(|| self.temp_filter.filtered_value());
                let base = self.apply_hw_fan_limitations(0);
                let floor_speed =
                    self.policy
                        .apply_emergency_floor(temperature_c, effective_temp, base);
                let speed = if floor_speed > base {
                    floor_speed.max(self.fans_min_speed_hw_limit)
                } else {
                    base
                };
                let speed = speed.clamp(0, 100) as u8;
                self.smoothed_speed = Some(f64::from(speed));
                self.latest_speed_percent = speed;
                speed
            }
        }
    }

    /// Feeds a raw temperature sample and returns `Some(speed)` when the active curve defines at
    /// least one point, or `None` when the curve table is empty/absent (distinct from an explicit `0%` point).
    pub fn report_temperature_checked(&mut self, temperature_c: i32) -> Option<u8> {
        self.temp_filter.add_value(temperature_c);
        self.calculate_speed_percent_checked(temperature_c)
            .inspect(|&spd| {
                self.latest_speed_percent = spd;
            })
    }

    fn apply_hysteresis(&mut self, filtered_temp: i32) -> i32 {
        let next = match self.last_effective_temp {
            None => filtered_temp,
            Some(prev) if filtered_temp >= prev => filtered_temp,
            Some(prev) => {
                let floor = filtered_temp.saturating_add(self.policy.hysteresis_deg);
                prev.min(floor).max(filtered_temp)
            }
        };
        self.last_effective_temp = Some(next);
        next
    }

    fn apply_hw_fan_limitations(&self, speed: i32) -> i32 {
        let min_speed = self.fans_min_speed_hw_limit;
        let half_min = min_speed / 2;
        if speed < min_speed {
            if self.fans_off_available && (speed == 0 || speed < half_min) {
                return 0;
            }
            return min_speed;
        }
        speed
    }

    fn smooth_speed(&mut self, target_speed: i32) -> i32 {
        let target = f64::from(target_speed);
        match self.smoothed_speed {
            None => {
                self.smoothed_speed = Some(target);
                target_speed
            }
            Some(prev) if !prev.is_finite() => {
                self.smoothed_speed = Some(target);
                target_speed
            }
            Some(prev) => {
                let alpha = if target > prev {
                    Self::SPEED_ALPHA_UP
                } else {
                    Self::SPEED_ALPHA_DOWN
                };
                let next = prev + alpha * (target - prev);
                if next.is_finite() {
                    self.smoothed_speed = Some(next);
                    next.round() as i32
                } else {
                    self.smoothed_speed = Some(target);
                    target_speed
                }
            }
        }
    }

    fn calculate_speed_percent_checked(&mut self, raw_temp: i32) -> Option<u8> {
        let filtered_temp = self.temp_filter.filtered_value();
        let effective_temp = self.apply_hysteresis(filtered_temp);

        let is_cpu = self.logic_type == FanLogicType::Cpu;
        let raw_curve_speed = self.fan_profile.get_speed_for_temp(effective_temp, is_cpu);
        if raw_curve_speed < 0 {
            return None;
        }

        let curve_speed = self.apply_hw_fan_limitations(raw_curve_speed.clamp(0, 100));
        let mut speed = self.smooth_speed(curve_speed);
        speed = self.apply_hw_fan_limitations(speed.clamp(0, 100));
        let floor_speed = self
            .policy
            .apply_emergency_floor(raw_temp, effective_temp, speed);
        let critical_speed = if floor_speed > speed {
            floor_speed.max(self.fans_min_speed_hw_limit)
        } else {
            speed
        };
        if critical_speed > speed {
            // Keep EWMA state aligned with thermal override so exiting the hysteresis band
            // ramps down smoothly instead of whipsawing back to the un-overridden curve speed.
            self.smoothed_speed = Some(f64::from(critical_speed));
            speed = critical_speed;
        }
        Some(speed.clamp(0, 100) as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_curve_enforces_critical_temp_in_unchecked_report() {
        let mut logic = FanControlLogic::new(FanProfile::new("empty", "Empty"), FanLogicType::Cpu);
        assert_eq!(logic.report_temperature_checked(95), None);
        assert_eq!(logic.report_temperature(95), 100);
        assert_eq!(logic.speed_percent(), 100);

        let mut logic_crit =
            FanControlLogic::new(FanProfile::new("empty", "Empty"), FanLogicType::Cpu);
        assert_eq!(logic_crit.report_temperature_checked(85), None);
        assert_eq!(logic_crit.report_temperature(85), 80);

        let mut logic_cool =
            FanControlLogic::new(FanProfile::new("empty", "Empty"), FanLogicType::Cpu);
        assert_eq!(logic_cool.report_temperature_checked(60), None);
        assert_eq!(logic_cool.report_temperature(60), 0);
    }

    #[test]
    fn empty_curve_preserves_hysteresis_and_hw_limits() {
        let mut logic = FanControlLogic::new(FanProfile::new("empty", "Empty"), FanLogicType::Cpu);
        logic.set_fans_off_available(false);
        logic.set_fans_min_speed_hw_limit(25);

        let crit = FanControlLogic::CRITICAL_TEMPERATURE_C;
        // Hit critical threshold (80°C per SAFE-HW-003) -> override to 80% and sync EWMA state.
        assert_eq!(logic.report_temperature(crit), 80);
        assert_eq!(logic.smoothed_speed, Some(80.0));

        // Drop filtered temperature by 1°C (crit + 0.15 * ((crit - 5) - crit) = crit - 0.75 -> crit - 1):
        // 3°C hysteresis keeps effective_temp at `crit`, holding 80% instead of dropping.
        assert_eq!(logic.report_temperature(crit - 5), 80);
        assert_eq!(logic.filtered_temperature(), crit - 1);
        assert_eq!(logic.smoothed_speed, Some(80.0));

        // Cool below hysteresis band (filtered <= crit - 4 -> effective <= crit - 1):
        // falls back to hardware minimum speed (25%) rather than 0% when fans_off_available == false.
        let exit_filtered = crit - FanControlLogic::HYSTERESIS_DEG - 1;
        let mut speed = 80;
        for _ in 0..20 {
            speed = logic.report_temperature(60);
            if logic.filtered_temperature() <= exit_filtered {
                break;
            }
        }
        assert!(logic.filtered_temperature() <= exit_filtered);
        assert_eq!(speed, 25);
        assert_eq!(logic.smoothed_speed, Some(25.0));
    }

    #[test]
    fn temporary_fan_curves_validate_rejects_invalid_tables() {
        assert!(TemporaryFanCurves::default().validate().is_ok());

        let valid = TemporaryFanCurves {
            cpu: vec![FanPoint::new(40, 20), FanPoint::new(80, 100)],
            gpu: vec![FanPoint::new(40, 25), FanPoint::new(85, 100)],
            water_cooler_fan: vec![FanPoint::new(35, 30), FanPoint::new(75, 90)],
            pump: vec![PumpPoint::new(40, 1), PumpPoint::new(70, 3)],
        };
        assert!(valid.validate().is_ok());

        let bad_cpu = TemporaryFanCurves {
            cpu: vec![FanPoint::new(60, 50), FanPoint::new(50, 60)],
            ..Default::default()
        };
        assert!(bad_cpu.validate().is_err());

        let bad_pump = TemporaryFanCurves {
            pump: vec![PumpPoint::new(40, 4)],
            ..Default::default()
        };
        assert!(bad_pump.validate().is_err());
    }

    #[test]
    fn temperature_filter_try_new_error_mentions_min_alpha_range() {
        let err = TemperatureFilter::try_new(0.0, 0.5)
            .unwrap_err()
            .to_string();
        assert!(err.contains("[1e-4..=1.0]"), "unexpected error: {err}");
        let err2 = TemperatureFilter::try_new(0.5, 1e-5)
            .unwrap_err()
            .to_string();
        assert!(err2.contains("[1e-4..=1.0]"), "unexpected error: {err2}");
    }

    #[test]
    fn critical_override_respects_hw_min_speed_above_80() {
        let mut logic = FanControlLogic::new(FanProfile::new("empty", "Empty"), FanLogicType::Cpu);
        logic.set_fans_min_speed_hw_limit(85);
        logic.set_fans_off_available(true);
        assert_eq!(logic.report_temperature(85), 85);

        let mut profile = FanProfile::new("zero", "Zero");
        profile.table_cpu = vec![
            crate::fan::FanPoint::new(0, 0),
            crate::fan::FanPoint::new(100, 0),
        ];
        let mut logic2 = FanControlLogic::new(profile, FanLogicType::Cpu);
        logic2.set_fans_min_speed_hw_limit(85);
        logic2.set_fans_off_available(true);
        assert_eq!(logic2.report_temperature_checked(85), Some(85));
    }

    #[test]
    fn thermal_safety_policy_new_clamps_minimum_emergency_and_critical_speeds() {
        let clamped = ThermalSafetyPolicy::new(80, 90, 0, 0, 3);
        assert_eq!(
            clamped.critical_min_speed_percent,
            ThermalSafetyPolicy::MIN_CRITICAL_SPEED_PERCENT
        );
        assert_eq!(
            clamped.emergency_min_speed_percent,
            ThermalSafetyPolicy::MIN_EMERGENCY_SPEED_PERCENT
        );

        let monotonic = ThermalSafetyPolicy::new(80, 90, 90, 60, 3);
        assert_eq!(monotonic.critical_min_speed_percent, 90);
        assert_eq!(monotonic.emergency_min_speed_percent, 90);
    }

    #[test]
    fn fan_control_logic_with_policy_normalizes_struct_literal_zero_speeds() {
        let mut profile = FanProfile::new("flat-zero", "Flat Zero");
        profile.table_cpu = vec![FanPoint::new(0, 0), FanPoint::new(100, 0)];
        let unsafe_literal = ThermalSafetyPolicy {
            critical_temp_c: 80,
            emergency_temp_c: 90,
            critical_min_speed_percent: 0,
            emergency_min_speed_percent: 0,
            hysteresis_deg: 3,
        };
        let mut logic = FanControlLogic::with_policy(profile, FanLogicType::Cpu, unsafe_literal);
        assert_eq!(
            logic.safety_policy().critical_min_speed_percent,
            ThermalSafetyPolicy::MIN_CRITICAL_SPEED_PERCENT
        );
        assert_eq!(
            logic.safety_policy().emergency_min_speed_percent,
            ThermalSafetyPolicy::MIN_EMERGENCY_SPEED_PERCENT
        );
        assert_eq!(
            logic.report_temperature_checked(80),
            Some(ThermalSafetyPolicy::MIN_CRITICAL_SPEED_PERCENT)
        );
        assert_eq!(
            logic.report_temperature_checked(90),
            Some(ThermalSafetyPolicy::MIN_EMERGENCY_SPEED_PERCENT)
        );
    }
}
