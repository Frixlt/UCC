// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::ValidationError;
use serde::{Deserialize, Serialize};

/// Single temperature/fan speed coordinate point in a fan curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FanPoint {
    /// Temperature in degrees Celsius
    #[serde(deserialize_with = "deserialize_bounded_temp")]
    pub temp: i32,
    /// Fan speed percentage (0..=100)
    #[serde(deserialize_with = "deserialize_fan_speed")]
    pub speed: u8,
}

impl FanPoint {
    pub const fn new(temp: i32, speed: u8) -> Self {
        Self { temp, speed }
    }

    /// Constructs a validated `FanPoint`, rejecting out-of-range temperatures or speeds.
    pub fn try_new(temp: i32, speed: u8) -> Result<Self, ValidationError> {
        let pt = Self { temp, speed };
        pt.validate()?;
        Ok(pt)
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.speed > 100 {
            return Err(ValidationError::InvalidFanSpeed { speed: self.speed });
        }
        if self.temp < -20 || self.temp > 150 {
            return Err(ValidationError::InvalidTemperature { temp: self.temp });
        }
        Ok(())
    }
}

/// A continuous piecewise-linear fan curve defined by a sequence of points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FanCurve {
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub points: Vec<FanPoint>,
}

impl FanCurve {
    pub fn new(points: Vec<FanPoint>) -> Result<Self, ValidationError> {
        Self::validate_slice(&points)?;
        Ok(Self { points })
    }

    /// Validates a slice of fan curve points against monotonicity invariants without allocating:
    /// 1. Curve must not be empty.
    /// 2. Temperatures must be strictly monotonically increasing: `t_{i-1} < t_i`.
    /// 3. Fan speeds must be monotonically non-decreasing: `s_{i-1} <= s_i`.
    /// 4. Speeds must be in range 0..=100%.
    pub fn validate_slice(points: &[FanPoint]) -> Result<(), ValidationError> {
        if points.is_empty() {
            return Err(ValidationError::EmptyFanCurve);
        }

        for (i, point) in points.iter().enumerate() {
            point.validate()?;
            if i > 0 {
                let prev = &points[i - 1];
                if point.temp <= prev.temp {
                    return Err(ValidationError::NonMonotonicTemperature {
                        index: i,
                        prev: prev.temp,
                        curr: point.temp,
                    });
                }
                if point.speed < prev.speed {
                    return Err(ValidationError::NonMonotonicSpeed {
                        index: i,
                        prev: prev.speed,
                        curr: point.speed,
                    });
                }
            }
        }
        Ok(())
    }

    /// Validates fan curve monotonicity invariants:
    /// 1. Curve must not be empty.
    /// 2. Temperatures must be strictly monotonically increasing: `t_{i-1} < t_i`.
    /// 3. Fan speeds must be monotonically non-decreasing: `s_{i-1} <= s_i`.
    /// 4. Speeds must be in range 0..=100%.
    pub fn validate(&self) -> Result<(), ValidationError> {
        Self::validate_slice(&self.points)
    }

    /// Computes fan speed percentage (0..=100) for a given temperature directly from a slice
    /// via exact integer-rounded linear interpolation (round-half-away-from-zero, avoiding
    /// IEEE-754 1-ULP drift).
    ///
    /// Precondition: `points` should be validated (sorted by strictly ascending `temp` with
    /// `speed <= 100`).
    /// Returns -1 if the slice is empty.
    /// Clamps below the first entry to the first speed, and above the last entry to the last speed.
    pub fn get_speed_for_temp_slice(points: &[FanPoint], temp: i32) -> i32 {
        if points.is_empty() {
            return -1;
        }

        let first = &points[0];
        if temp <= first.temp {
            return first.speed.min(100) as i32;
        }

        let last = &points[points.len() - 1];
        if temp >= last.temp {
            return last.speed.min(100) as i32;
        }

        for window in points.windows(2) {
            let prev = &window[0];
            let entry = &window[1];

            if entry.temp == temp {
                return entry.speed.min(100) as i32;
            }

            if temp > prev.temp && temp < entry.temp {
                let prev_speed = prev.speed.min(100);
                let entry_speed = entry.speed.min(100);
                if prev_speed == entry_speed {
                    return prev_speed as i32;
                }
                let temp_diff = i64::from(entry.temp) - i64::from(prev.temp);
                let dt = i64::from(temp) - i64::from(prev.temp);
                let ds = i64::from(entry_speed) - i64::from(prev_speed);
                // Exact non-negative rational value: (prev_speed * temp_diff + dt * ds) / temp_diff.
                // Round half away from zero: (2 * total_num + temp_diff) / (2 * temp_diff).
                let total_num = i64::from(prev_speed) * temp_diff + dt * ds;
                return (((total_num * 2 + temp_diff) / (2 * temp_diff)).clamp(0, 100)) as i32;
            }
        }

        last.speed.min(100) as i32
    }

    /// Computes fan speed percentage (0..=100) for a given temperature via linear interpolation.
    /// Returns -1 if the curve is empty.
    /// Clamps below the first entry to the first speed, and above the last entry to the last speed.
    /// Uses exact round-half-away-from-zero interpolation matching C++ `std::lround`.
    pub fn get_speed_for_temp(&self, temp: i32) -> i32 {
        Self::get_speed_for_temp_slice(&self.points, temp)
    }
}

/// Discrete pump voltage levels for external liquid coolers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PumpVoltage {
    V11 = 0x00,
    #[deprecated(note = "V12 (0x01) is forbidden on production hardware; use SafePumpVoltage")]
    V12 = 0x01, // Reserved/forbidden on LCT coolers in production
    V7 = 0x02,
    V8 = 0x03,
    Off = 0x04,
}

impl serde::Serialize for PumpVoltage {
    #[allow(deprecated)]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::V11 => serializer.serialize_str("V11"),
            Self::V12 => Err(serde::ser::Error::custom(
                "PumpVoltage::V12 is forbidden in production",
            )),
            Self::V7 => serializer.serialize_str("V7"),
            Self::V8 => serializer.serialize_str("V8"),
            Self::Off => serializer.serialize_str("Off"),
        }
    }
}

impl<'de> serde::Deserialize<'de> for PumpVoltage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        enum RawPumpVoltage {
            V11,
            V12,
            V7,
            V8,
            Off,
        }
        match RawPumpVoltage::deserialize(deserializer)? {
            RawPumpVoltage::V11 => Ok(Self::V11),
            RawPumpVoltage::V12 => Err(serde::de::Error::custom(
                "PumpVoltage::V12 is forbidden in production",
            )),
            RawPumpVoltage::V7 => Ok(Self::V7),
            RawPumpVoltage::V8 => Ok(Self::V8),
            RawPumpVoltage::Off => Ok(Self::Off),
        }
    }
}

impl Ord for PumpVoltage {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        voltage_to_pump_speed(*self).cmp(&voltage_to_pump_speed(*other))
    }
}

impl PartialOrd for PumpVoltage {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PumpVoltage {
    /// Validates discrete pump voltage codes according to the UCC specification:
    /// - 0: 11V (`V11`)
    /// - 2: 7V (`V7`)
    /// - 3: 8V (`V8`)
    /// - 4: Off
    ///
    /// Code 1 (`V12`) is strictly forbidden / rejected on production hardware.
    /// All other values are invalid.
    pub fn from_discrete_code(code: i32) -> Result<Self, ValidationError> {
        match code {
            0 => Ok(Self::V11),
            2 => Ok(Self::V7),
            3 => Ok(Self::V8),
            4 => Ok(Self::Off),
            1 => Err(ValidationError::InvalidPumpVoltage(1)),
            other => Err(ValidationError::InvalidPumpVoltage(other)),
        }
    }

    /// Parses a raw hardware pump voltage byte (`0x00`, `0x02`, `0x03`, `0x04`).
    ///
    /// Strictly rejects `0x01` (`V12` overdrive) and any unknown code.
    pub fn from_hw_code(code: u8) -> Result<Self, ValidationError> {
        Self::from_discrete_code(i32::from(code))
    }

    /// Returns `true` if this variant is forbidden on production hardware (`V12` / `0x01`).
    #[allow(deprecated)]
    pub const fn is_forbidden(self) -> bool {
        matches!(self, Self::V12)
    }

    /// Validates that this voltage is safe for production hardware (rejects `V12`).
    pub fn validate_safe(self) -> Result<Self, ValidationError> {
        if self.is_forbidden() {
            return Err(ValidationError::InvalidPumpVoltage(1));
        }
        Ok(self)
    }

    pub const fn to_discrete_code(self) -> i32 {
        self as u8 as i32
    }

    pub const fn is_valid_manual_code(code: i32) -> bool {
        matches!(code, 0 | 2 | 3 | 4)
    }
}

impl TryFrom<u8> for PumpVoltage {
    type Error = ValidationError;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        Self::from_hw_code(code)
    }
}

impl TryFrom<i32> for PumpVoltage {
    type Error = ValidationError;

    fn try_from(code: i32) -> Result<Self, Self::Error> {
        Self::from_discrete_code(code)
    }
}

/// Type-safe pump voltage enum that structurally excludes the forbidden `V12` (`0x01`) overdrive level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum SafePumpVoltage {
    V11 = 0x00,
    V7 = 0x02,
    V8 = 0x03,
    Off = 0x04,
}

impl SafePumpVoltage {
    /// Parses a hardware pump voltage byte (`0x00`, `0x02`, `0x03`, `0x04`), rejecting `0x01` (`V12`).
    pub fn from_hw_code(code: u8) -> Result<Self, ValidationError> {
        Self::from_discrete_code(i32::from(code))
    }

    /// Parses a discrete pump voltage code (`0`, `2`, `3`, `4`), rejecting `1` (`V12`).
    pub fn from_discrete_code(code: i32) -> Result<Self, ValidationError> {
        match code {
            0 => Ok(Self::V11),
            2 => Ok(Self::V7),
            3 => Ok(Self::V8),
            4 => Ok(Self::Off),
            other => Err(ValidationError::InvalidPumpVoltage(other)),
        }
    }

    pub const fn to_hw_code(self) -> u8 {
        self as u8
    }

    pub const fn to_discrete_code(self) -> i32 {
        self as u8 as i32
    }

    pub const fn speed_level(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::V7 => 1,
            Self::V8 => 2,
            Self::V11 => 3,
        }
    }
}

impl Ord for SafePumpVoltage {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.speed_level().cmp(&other.speed_level())
    }
}

impl PartialOrd for SafePumpVoltage {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl From<SafePumpVoltage> for PumpVoltage {
    fn from(v: SafePumpVoltage) -> Self {
        match v {
            SafePumpVoltage::V11 => Self::V11,
            SafePumpVoltage::V7 => Self::V7,
            SafePumpVoltage::V8 => Self::V8,
            SafePumpVoltage::Off => Self::Off,
        }
    }
}

impl TryFrom<PumpVoltage> for SafePumpVoltage {
    type Error = ValidationError;

    #[allow(deprecated)]
    fn try_from(v: PumpVoltage) -> Result<Self, Self::Error> {
        match v {
            PumpVoltage::V11 => Ok(Self::V11),
            PumpVoltage::V12 => Err(ValidationError::InvalidPumpVoltage(1)),
            PumpVoltage::V7 => Ok(Self::V7),
            PumpVoltage::V8 => Ok(Self::V8),
            PumpVoltage::Off => Ok(Self::Off),
        }
    }
}

impl TryFrom<u8> for SafePumpVoltage {
    type Error = ValidationError;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        Self::from_hw_code(code)
    }
}

impl TryFrom<i32> for SafePumpVoltage {
    type Error = ValidationError;

    fn try_from(code: i32) -> Result<Self, Self::Error> {
        Self::from_discrete_code(code)
    }
}

/// Deserializes an integer or finite floating-point temperature (rounded half-away-from-zero
/// to `i32`), preserving compatibility with legacy Qt curve editors that emit float coordinates.
fn deserialize_fan_speed<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let speed = u8::deserialize(deserializer)?;
    if speed > 100 {
        return Err(serde::de::Error::custom(format!(
            "fan speed {speed} exceeds maximum 100%"
        )));
    }
    Ok(speed)
}

pub(crate) fn deserialize_rounded_temp<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct RoundedTempVisitor;

    impl serde::de::Visitor<'_> for RoundedTempVisitor {
        type Value = i32;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an integer or finite floating-point temperature")
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            i32::try_from(v).map_err(|_| E::custom(format!("temperature {v} out of i32 range")))
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            i32::try_from(v).map_err(|_| E::custom(format!("temperature {v} out of i32 range")))
        }

        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            if !v.is_finite() {
                return Err(E::custom("temperature must be finite"));
            }
            let rounded = v.round();
            if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
                return Err(E::custom(format!("temperature {v} out of i32 range")));
            }
            Ok(rounded as i32)
        }
    }

    deserializer.deserialize_any(RoundedTempVisitor)
}

fn deserialize_bounded_temp<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let temp = deserialize_rounded_temp(deserializer)?;
    if !(-20..=150).contains(&temp) {
        return Err(serde::de::Error::custom(format!(
            "temperature {temp}°C out of valid range (-20..=150)"
        )));
    }
    Ok(temp)
}

fn deserialize_safe_pump_speed<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let speed = u8::deserialize(deserializer)?;
    if speed > 3 {
        return Err(serde::de::Error::custom(format!(
            "pump speed level {speed} exceeds safe maximum 3 (V12 is hardware-forbidden)"
        )));
    }
    Ok(speed)
}

/// Single temperature/pump speed level coordinate point in a pump curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PumpPoint {
    #[serde(deserialize_with = "deserialize_bounded_temp")]
    pub temp: i32,
    /// Pump speed discrete level: 0=Off, 1=V7, 2=V8, 3=V11 (level 4/V12 is forbidden)
    #[serde(deserialize_with = "deserialize_safe_pump_speed")]
    pub speed: u8,
}

impl PumpPoint {
    pub const fn new(temp: i32, speed: u8) -> Self {
        Self { temp, speed }
    }

    /// Constructs a validated `PumpPoint`, rejecting out-of-range temperatures and forbidden
    /// pump speed levels (`speed > 3`, including level `4` / `V12`).
    pub fn try_new(temp: i32, speed: u8) -> Result<Self, ValidationError> {
        let pt = Self { temp, speed };
        pt.validate()?;
        Ok(pt)
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.speed > 3 {
            return Err(ValidationError::InvalidPumpSpeedLevel(self.speed));
        }
        if self.temp < -20 || self.temp > 150 {
            return Err(ValidationError::InvalidTemperature { temp: self.temp });
        }
        Ok(())
    }

    /// Validates a pump curve slice against range and monotonicity invariants:
    /// 1. Each point has `temp` in `-20..=150` and `speed` in `0..=3` (forbids `V12`).
    /// 2. Temperatures are strictly monotonically increasing: `t_{i-1} < t_i`.
    /// 3. Speeds are monotonically non-decreasing: `s_{i-1} <= s_i`.
    pub fn validate_slice(points: &[PumpPoint]) -> Result<(), ValidationError> {
        for (i, point) in points.iter().enumerate() {
            point.validate()?;
            if i > 0 {
                let prev = &points[i - 1];
                if point.temp <= prev.temp {
                    return Err(ValidationError::NonMonotonicTemperature {
                        index: i,
                        prev: prev.temp,
                        curr: point.temp,
                    });
                }
                if point.speed < prev.speed {
                    return Err(ValidationError::NonMonotonicSpeed {
                        index: i,
                        prev: prev.speed,
                        curr: point.speed,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Translates a tablePump discrete speed step index (`0..=3`) into the corresponding `PumpVoltage`:
/// - 0 -> `PumpVoltage::Off` (hardware code 4)
/// - 1 -> `PumpVoltage::V7` (hardware code 2)
/// - 2 -> `PumpVoltage::V8` (hardware code 3)
/// - 3 -> `PumpVoltage::V11` (hardware code 0)
///
/// Level 4 (`PumpVoltage::V12`, hardware code 1) is strictly forbidden in production and rejected.
pub fn pump_speed_to_voltage(speed_idx: u8) -> Result<PumpVoltage, ValidationError> {
    match speed_idx {
        0 => Ok(PumpVoltage::Off),
        1 => Ok(PumpVoltage::V7),
        2 => Ok(PumpVoltage::V8),
        3 => Ok(PumpVoltage::V11),
        other => Err(ValidationError::InvalidPumpSpeedLevel(other)),
    }
}

/// Translates a `PumpVoltage` to the tablePump discrete speed step index (0..=4).
#[allow(deprecated)]
pub const fn voltage_to_pump_speed(voltage: PumpVoltage) -> u8 {
    match voltage {
        PumpVoltage::Off => 0,
        PumpVoltage::V7 => 1,
        PumpVoltage::V8 => 2,
        PumpVoltage::V11 => 3,
        PumpVoltage::V12 => 4,
    }
}

/// Step-wise (floor) lookup for pump speed based on temperature, matching C++ `FanProfile::getPumpSpeedForTemp`.
/// Scans in O(n) without allocating or sorting (breaking duplicate-temperature ties by last entry,
/// matching stable sort semantics) and clamps legacy pump level 4 (V12) to V11 for safe hardware execution.
pub fn get_pump_speed_for_temp(table: &[PumpPoint], temp: i32) -> PumpVoltage {
    let mut best: Option<&PumpPoint> = None;
    for entry in table {
        if temp >= entry.temp && best.is_none_or(|b| entry.temp >= b.temp) {
            best = Some(entry);
        }
    }
    if let Some(entry) = best {
        let speed_clamped = entry.speed.min(3);
        if let Ok(voltage) = pump_speed_to_voltage(speed_clamped) {
            return voltage;
        }
    }
    PumpVoltage::Off
}

/// Full fan profile containing CPU, GPU, pump, and water cooler fan curves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FanProfile {
    pub id: String,
    pub name: String,
    #[serde(
        rename = "tableCPU",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_cpu: Vec<FanPoint>,
    #[serde(
        rename = "tableGPU",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_gpu: Vec<FanPoint>,
    #[serde(
        rename = "tablePump",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_pump: Vec<PumpPoint>,
    #[serde(
        rename = "tableWaterCoolerFan",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_water_cooler_fan: Vec<FanPoint>,
}

impl FanProfile {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn is_valid(&self) -> bool {
        !self.table_cpu.is_empty() && !self.table_gpu.is_empty() && self.validate().is_ok()
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if !self.table_cpu.is_empty() {
            FanCurve::validate_slice(&self.table_cpu)?;
        }
        if !self.table_gpu.is_empty() {
            FanCurve::validate_slice(&self.table_gpu)?;
        }
        if !self.table_water_cooler_fan.is_empty() {
            FanCurve::validate_slice(&self.table_water_cooler_fan)?;
        }
        if !self.table_pump.is_empty() {
            PumpPoint::validate_slice(&self.table_pump)?;
        }
        Ok(())
    }

    pub fn get_speed_for_temp(&self, temp: i32, use_cpu: bool) -> i32 {
        let points = if use_cpu {
            &self.table_cpu
        } else {
            &self.table_gpu
        };
        FanCurve::get_speed_for_temp_slice(points, temp)
    }

    /// Returns water cooler fan speed. If the water cooler fan table is empty,
    /// falls back to `max(cpu_speed, gpu_speed)` matching C++ reference behavior.
    pub fn get_water_cooler_fan_speed_for_temp(&self, temp: i32) -> i32 {
        if self.table_water_cooler_fan.is_empty() {
            let cpu_speed = self.get_speed_for_temp(temp, true);
            let gpu_speed = self.get_speed_for_temp(temp, false);
            cpu_speed.max(gpu_speed)
        } else {
            FanCurve::get_speed_for_temp_slice(&self.table_water_cooler_fan, temp)
        }
    }

    pub fn get_pump_speed_for_temp(&self, temp: i32) -> PumpVoltage {
        get_pump_speed_for_temp(&self.table_pump, temp)
    }
}

#[cfg(test)]
mod r2_fan_deserialize_tests {
    use super::*;

    #[test]
    fn fan_and_pump_points_reject_out_of_range_temperatures_on_deserialize() {
        assert!(serde_json::from_str::<FanPoint>(r#"{"temp": 999999, "speed": 50}"#).is_err());
        assert!(serde_json::from_str::<FanPoint>(r#"{"temp": -21, "speed": 50}"#).is_err());
        assert!(serde_json::from_str::<FanPoint>(r#"{"temp": 151, "speed": 50}"#).is_err());
        assert!(serde_json::from_str::<PumpPoint>(r#"{"temp": -500, "speed": 3}"#).is_err());
        assert!(serde_json::from_str::<PumpPoint>(r#"{"temp": 151, "speed": 2}"#).is_err());

        let fp: FanPoint = serde_json::from_str(r#"{"temp": -20, "speed": 100}"#).unwrap();
        assert_eq!(fp, FanPoint::new(-20, 100));
        let pp: PumpPoint = serde_json::from_str(r#"{"temp": 150, "speed": 3}"#).unwrap();
        assert_eq!(pp, PumpPoint::new(150, 3));
    }
}
