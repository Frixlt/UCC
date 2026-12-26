// SPDX-License-Identifier: GPL-3.0-or-later
//! Fan curve and cooling domain types for `Schema v2`.
//!
//! Hardware constraints:
//! - EC CPU/GPU fans (`RamFan 1.5`): [`EcFanCurve16`] strictly `1..=16` points,
//!   `temp_c: 0..=115`, `duty_pct: 0..=100`.
//! - BLE water cooler (`LCT22002`): [`SoftwareFanCurve`] and [`SoftwarePumpCurve`]
//!   strictly `1..=64` points, `temp_c: 0..=115` (no artificial 16-point cap).

use super::FanPresetId;
use serde::{Deserialize, Serialize};

pub const EC_FAN_CURVE_MIN_POINTS: usize = 1;
pub const EC_FAN_CURVE_MAX_POINTS: usize = 16;
pub const SW_CURVE_MIN_POINTS: usize = 1;
pub const SW_CURVE_MAX_POINTS: usize = 64;
pub const FAN_TEMP_MIN_C: u8 = 0;
pub const FAN_TEMP_MAX_C: u8 = 115;
pub const FAN_DUTY_MAX_PCT: u8 = 100;

/// Hardware-safe water cooler pump voltages (12 V is intentionally unrepresentable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafePumpVolt {
    Off,
    V7,
    V8,
    V11,
}

impl SafePumpVolt {
    pub const fn as_volts(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::V7 => 7,
            Self::V8 => 8,
            Self::V11 => 11,
        }
    }
}

/// EC fan ramp step register value (`0x0787`, units of `100 ms`, valid `0..=0x7F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct FanSwitchSpeedV2(pub u8);

impl FanSwitchSpeedV2 {
    pub const MAX: u8 = 0x7F;
    pub const fn as_ms(self) -> u16 {
        (self.0 as u16) * 100
    }
    pub fn validate(self) -> Result<(), String> {
        if self.0 > Self::MAX {
            return Err(format!(
                "fan_switch_speed must be in 0..={}, got {}",
                Self::MAX,
                self.0
            ));
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for FanSwitchSpeedV2 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Self(u8::deserialize(deserializer)?);
        v.validate().map_err(serde::de::Error::custom)?;
        Ok(v)
    }
}

/// Single temperature/duty point for a fan curve (`0..=115 °C`, `0..=100 %`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FanPointV2 {
    pub temp_c: u8,
    pub duty_pct: u8,
}

impl FanPointV2 {
    pub const fn new(temp_c: u8, duty_pct: u8) -> Self {
        Self { temp_c, duty_pct }
    }

    pub fn validate(self) -> Result<(), String> {
        if self.temp_c > FAN_TEMP_MAX_C {
            return Err(format!(
                "fan temp_c must be in {FAN_TEMP_MIN_C}..={FAN_TEMP_MAX_C}, got {}",
                self.temp_c
            ));
        }
        if self.duty_pct > FAN_DUTY_MAX_PCT {
            return Err(format!(
                "fan duty_pct must be in 0..={FAN_DUTY_MAX_PCT}, got {}",
                self.duty_pct
            ));
        }
        Ok(())
    }
}

/// Single temperature/voltage point for a BLE water cooler pump curve (`0..=115 °C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PumpPointV2 {
    pub temp_c: u8,
    pub voltage: SafePumpVolt,
}

impl PumpPointV2 {
    pub const fn new(temp_c: u8, voltage: SafePumpVolt) -> Self {
        Self { temp_c, voltage }
    }

    pub fn validate(self) -> Result<(), String> {
        if self.temp_c > FAN_TEMP_MAX_C {
            return Err(format!(
                "pump temp_c must be in {FAN_TEMP_MIN_C}..={FAN_TEMP_MAX_C}, got {}",
                self.temp_c
            ));
        }
        Ok(())
    }
}

fn validate_fan_points(
    points: &[FanPointV2],
    min_pts: usize,
    max_pts: usize,
    label: &str,
) -> Result<(), String> {
    if !(min_pts..=max_pts).contains(&points.len()) {
        return Err(format!(
            "{label} point count must be in {min_pts}..={max_pts}, got {}",
            points.len()
        ));
    }
    for (i, pt) in points.iter().enumerate() {
        pt.validate()?;
        if i > 0 {
            let prev = points[i - 1];
            if pt.temp_c <= prev.temp_c {
                return Err(format!(
                    "{label} temp_c must be strictly increasing at index {i} ({} <= {})",
                    pt.temp_c, prev.temp_c
                ));
            }
            if pt.duty_pct < prev.duty_pct {
                return Err(format!(
                    "{label} duty_pct must be non-decreasing at index {i} ({} < {})",
                    pt.duty_pct, prev.duty_pct
                ));
            }
        }
    }
    Ok(())
}

/// Hardware EC CPU/GPU fan curve (`RamFan 1.5`, strictly `1..=16` points).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct EcFanCurve16(Vec<FanPointV2>);

impl<'de> Deserialize<'de> for EcFanCurve16 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_new(Vec::<FanPointV2>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl EcFanCurve16 {
    pub fn try_new(points: Vec<FanPointV2>) -> Result<Self, String> {
        validate_fan_points(
            &points,
            EC_FAN_CURVE_MIN_POINTS,
            EC_FAN_CURVE_MAX_POINTS,
            "EcFanCurve16",
        )?;
        Ok(Self(points))
    }

    pub fn points(&self) -> &[FanPointV2] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_fan_points(
            &self.0,
            EC_FAN_CURVE_MIN_POINTS,
            EC_FAN_CURVE_MAX_POINTS,
            "EcFanCurve16",
        )
    }
}

/// Software-interpolated BLE water cooler fan curve (`LCT22002`, strictly `1..=64` points).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SoftwareFanCurve(Vec<FanPointV2>);

impl<'de> Deserialize<'de> for SoftwareFanCurve {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_new(Vec::<FanPointV2>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl SoftwareFanCurve {
    pub fn try_new(points: Vec<FanPointV2>) -> Result<Self, String> {
        validate_fan_points(
            &points,
            SW_CURVE_MIN_POINTS,
            SW_CURVE_MAX_POINTS,
            "SoftwareFanCurve",
        )?;
        Ok(Self(points))
    }

    pub fn points(&self) -> &[FanPointV2] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_fan_points(
            &self.0,
            SW_CURVE_MIN_POINTS,
            SW_CURVE_MAX_POINTS,
            "SoftwareFanCurve",
        )
    }
}

/// Software-interpolated BLE water cooler pump curve (`LCT22002`, strictly `1..=64` points).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SoftwarePumpCurve(Vec<PumpPointV2>);

impl<'de> Deserialize<'de> for SoftwarePumpCurve {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_new(Vec::<PumpPointV2>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

fn validate_pump_points(points: &[PumpPointV2]) -> Result<(), String> {
    if !(SW_CURVE_MIN_POINTS..=SW_CURVE_MAX_POINTS).contains(&points.len()) {
        return Err(format!(
            "SoftwarePumpCurve point count must be in {SW_CURVE_MIN_POINTS}..={SW_CURVE_MAX_POINTS}, got {}",
            points.len()
        ));
    }
    for (i, pt) in points.iter().enumerate() {
        pt.validate()?;
        if i > 0 {
            let prev = points[i - 1];
            if pt.temp_c <= prev.temp_c {
                return Err(format!(
                    "SoftwarePumpCurve temp_c must be strictly increasing at index {i} ({} <= {})",
                    pt.temp_c, prev.temp_c
                ));
            }
            if pt.voltage < prev.voltage {
                return Err(format!(
                    "SoftwarePumpCurve voltage must be non-decreasing at index {i} ({} V < {} V)",
                    pt.voltage.as_volts(),
                    prev.voltage.as_volts()
                ));
            }
        }
    }
    Ok(())
}

impl SoftwarePumpCurve {
    pub fn try_new(points: Vec<PumpPointV2>) -> Result<Self, String> {
        validate_pump_points(&points)?;
        Ok(Self(points))
    }

    pub fn points(&self) -> &[PumpPointV2] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_pump_points(&self.0)
    }
}

/// Downsamples a validated fan curve of arbitrary length (`>= 1`) into an [`EcFanCurve16`].
///
/// Preserves the first and last points verbatim and evenly resamples intermediate points
/// while maintaining strictly increasing `temp_c` and non-decreasing `duty_pct`.
pub fn downsample_to_ec_16(points: &[FanPointV2]) -> Result<EcFanCurve16, String> {
    if points.is_empty() {
        return Err("cannot downsample empty fan curve".to_string());
    }
    validate_fan_points(points, 1, usize::MAX, "downsample input")?;

    if points.len() <= EC_FAN_CURVE_MAX_POINTS {
        return EcFanCurve16::try_new(points.to_vec());
    }

    let first = points[0];
    let last = points[points.len() - 1];
    let slots = EC_FAN_CURVE_MAX_POINTS - 1;
    if usize::from(last.temp_c - first.temp_c) < slots {
        return Err(format!(
            "cannot fit {EC_FAN_CURVE_MAX_POINTS} strictly increasing temperatures between {} and {}",
            first.temp_c, last.temp_c
        ));
    }

    let mut out = Vec::with_capacity(EC_FAN_CURVE_MAX_POINTS);
    out.push(first);

    let last_idx = points.len() - 1;
    for i in 1..slots {
        // Nearest-neighbor rounding across `slots` intervals (round half up without float math).
        let src_idx = (2 * i * last_idx + slots) / (2 * slots);
        let candidate = points[src_idx];
        let prev = out[i - 1];
        let min_temp = prev.temp_c + 1;
        let max_temp = last.temp_c - (slots - i) as u8;
        let temp_c = candidate.temp_c.clamp(min_temp, max_temp);
        let duty_pct = candidate.duty_pct.clamp(prev.duty_pct, last.duty_pct);
        out.push(FanPointV2::new(temp_c, duty_pct));
    }

    out.push(last);
    EcFanCurve16::try_new(out)
}

/// Complete set of fan and water-cooler curves for a preset or inline binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawFanCurvesV2")]
pub struct FanCurvesV2 {
    #[serde(default)]
    pub sync_cpu_gpu: bool,
    pub cpu: EcFanCurve16,
    pub gpu: EcFanCurve16,
    #[serde(default)]
    pub wc_fan: Option<SoftwareFanCurve>,
    #[serde(default)]
    pub wc_pump: Option<SoftwarePumpCurve>,
    #[serde(default)]
    pub wc_auto_control: bool,
    #[serde(default)]
    pub manual_speed_pct: Option<u8>,
    #[serde(default)]
    pub fan_switch_speed: Option<FanSwitchSpeedV2>,
}

impl FanCurvesV2 {
    pub fn validate(&self) -> Result<(), String> {
        self.cpu.validate()?;
        self.gpu.validate()?;
        if self.sync_cpu_gpu && self.cpu != self.gpu {
            return Err("cpu and gpu curves must be equal when sync_cpu_gpu is true".to_string());
        }
        if let Some(ref wc_fan) = self.wc_fan {
            wc_fan.validate()?;
        }
        if let Some(ref wc_pump) = self.wc_pump {
            wc_pump.validate()?;
        }
        if let Some(pct) = self.manual_speed_pct {
            if pct > FAN_DUTY_MAX_PCT {
                return Err(format!(
                    "manual_speed_pct must be in 0..={FAN_DUTY_MAX_PCT}, got {pct}"
                ));
            }
        }
        if let Some(speed) = self.fan_switch_speed {
            speed.validate()?;
        }
        Ok(())
    }
}

/// Reusable catalog entry for fan/cooling curves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawFanPresetV2")]
pub struct FanPresetV2 {
    pub id: FanPresetId,
    pub name: String,
    #[serde(default)]
    pub builtin: bool,
    pub curves: FanCurvesV2,
}

impl FanPresetV2 {
    pub fn default_quiet() -> Self {
        let curve = EcFanCurve16(vec![
            FanPointV2::new(40, 0),
            FanPointV2::new(55, 25),
            FanPointV2::new(70, 45),
            FanPointV2::new(80, 80),
            FanPointV2::new(90, 100),
        ]);
        Self::builtin("quiet", "Quiet", curve)
    }

    pub fn default_balanced() -> Self {
        let curve = EcFanCurve16(vec![
            FanPointV2::new(40, 20),
            FanPointV2::new(55, 35),
            FanPointV2::new(68, 55),
            FanPointV2::new(80, 80),
            FanPointV2::new(90, 100),
        ]);
        Self::builtin("balanced", "Balanced", curve)
    }

    pub fn default_performance() -> Self {
        let curve = EcFanCurve16(vec![
            FanPointV2::new(35, 30),
            FanPointV2::new(50, 50),
            FanPointV2::new(65, 70),
            FanPointV2::new(80, 85),
            FanPointV2::new(90, 100),
        ]);
        Self::builtin("performance", "Performance", curve)
    }

    fn builtin(id: &str, name: &str, curve: EcFanCurve16) -> Self {
        Self {
            id: FanPresetId::new(id),
            name: name.to_string(),
            builtin: true,
            curves: FanCurvesV2 {
                sync_cpu_gpu: true,
                cpu: curve.clone(),
                gpu: curve,
                wc_fan: None,
                wc_pump: None,
                wc_auto_control: true,
                manual_speed_pct: None,
                fan_switch_speed: None,
            },
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        super::validate_display_text("fan preset id", self.id.as_str(), 128, false)?;
        super::validate_display_text(
            &format!("fan preset '{}' name", self.id),
            &self.name,
            128,
            false,
        )?;
        self.curves.validate()
    }
}

/// Explicit fan binding on a [`super::profile::ProfileV2`] (no hidden merges).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    try_from = "super::raw_de::RawFanBinding"
)]
pub enum FanBinding {
    Preset(FanPresetId),
    Inline(FanCurvesV2),
}

impl FanBinding {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Preset(id) => {
                super::validate_display_text("fan preset reference id", id.as_str(), 128, false)
            }
            Self::Inline(curves) => curves.validate(),
        }
    }
}
