// SPDX-License-Identifier: GPL-3.0-or-later
use crate::charging::{ChargeType, ChargingPolicy};
use crate::cpu::ProfileCpu;
use crate::error::{CoreError, ValidationError};
use crate::fan::{FanPoint, PumpPoint};
use crate::power::PolicyDecision;
use crate::profile::{
    ProfileDisplay, ProfileFanControl, ProfileKeyboard, ProfileLidLighting, ProfileWebcam,
    UccProfile,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Legacy coordinate entry for fan speed or pump curve point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyFanPointDto {
    #[serde(deserialize_with = "crate::fan::deserialize_rounded_temp")]
    pub temp: i32,
    pub speed: i32,
}

/// Legacy wire DTO for display settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyDisplayDto {
    #[serde(
        default = "default_hundred",
        deserialize_with = "crate::profile::deserialize_null_brightness"
    )]
    pub brightness: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub use_brightness: bool,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub refresh_rate: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub use_ref_rate: bool,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub x_resolution: i32,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub y_resolution: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub use_resolution: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "lidCloseAction"
    )]
    pub lid_close_action: Option<String>,
}

const fn default_hundred() -> i32 {
    100
}

const fn default_neg_one() -> i32 {
    -1
}

const fn default_true() -> bool {
    true
}

fn default_fan_profile() -> String {
    "fan-balanced".to_string()
}

fn convert_u32_to_i32_checked(field: &str, value: u32) -> Result<i32, ValidationError> {
    i32::try_from(value)
        .map_err(|_| ValidationError::Custom(format!("{field} value {value} exceeds i32::MAX")))
}

fn convert_fan_points(points: Vec<LegacyFanPointDto>) -> Result<Vec<FanPoint>, ValidationError> {
    let mut out = Vec::with_capacity(points.len());
    for p in points {
        if !(0..=100).contains(&p.speed) {
            return match u8::try_from(p.speed) {
                Ok(speed) => Err(ValidationError::InvalidFanSpeed { speed }),
                Err(_) => Err(ValidationError::Custom(format!(
                    "invalid fan point speed {} at {}°C (must be 0..=100)",
                    p.speed, p.temp
                ))),
            };
        }
        out.push(FanPoint::new(p.temp, p.speed as u8));
    }
    Ok(out)
}

fn convert_pump_points(points: Vec<LegacyFanPointDto>) -> Result<Vec<PumpPoint>, ValidationError> {
    let mut out = Vec::with_capacity(points.len());
    for p in points {
        let speed = u8::try_from(p.speed).map_err(|_| {
            ValidationError::Custom(format!(
                "invalid pump point speed {} at {}°C (must be 0..=3)",
                p.speed, p.temp
            ))
        })?;
        if speed > 3 {
            return Err(ValidationError::InvalidPumpSpeedLevel(speed));
        }
        out.push(PumpPoint::new(p.temp, speed));
    }
    Ok(out)
}

fn convert_charge_threshold(raw: Option<i32>) -> Result<Option<u8>, ValidationError> {
    match raw {
        None | Some(-1) => Ok(None),
        Some(v) if (0..=100).contains(&v) => Ok(Some(v as u8)),
        Some(v) => match u8::try_from(v) {
            Ok(u) => Err(ValidationError::ThresholdOutOfRange(u)),
            Err(_) => Err(ValidationError::Custom(format!(
                "charging threshold {v} out of range (must be -1 or 0..=100)"
            ))),
        },
    }
}

/// Legacy wire DTO for CPU settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LegacyCpuDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online_cores: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_cores: Option<Vec<i32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scaling_min_frequency: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scaling_max_frequency: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub governor: Option<String>,
    #[serde(default, alias = "epp", skip_serializing_if = "Option::is_none")]
    pub energy_performance_preference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_turbo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwp_dynamic_boost: Option<bool>,
    #[serde(rename = "maxTempC", default, skip_serializing_if = "Option::is_none")]
    pub max_temp_c: Option<u8>,
}

/// Legacy wire DTO for webcam settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyWebcamDto {
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub status: bool,
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub use_status: bool,
}

/// Legacy wire DTO for fan control settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyFanDto {
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub use_control: bool,
    #[serde(
        default = "default_fan_profile",
        deserialize_with = "crate::profile::deserialize_null_fan_profile"
    )]
    pub fan_profile: String,
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub same_speed: bool,
    #[serde(
        rename = "autoControlWC",
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub auto_control_wc: bool,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub manual_fan_speed: i32,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "crate::profile::deserialize_null_neg_one"
    )]
    pub manual_pump_voltage: i32,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub enable_water_cooler: bool,
    #[serde(
        rename = "tableCPU",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_cpu: Vec<LegacyFanPointDto>,
    #[serde(
        rename = "tableGPU",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_gpu: Vec<LegacyFanPointDto>,
    #[serde(
        rename = "tablePump",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_pump: Vec<LegacyFanPointDto>,
    #[serde(
        rename = "tableWaterCoolerFan",
        default,
        deserialize_with = "crate::profile::deserialize_null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub table_water_cooler_fan: Vec<LegacyFanPointDto>,
}

/// Legacy wire DTO for keyboard backlight references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LegacyKeyboardDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_profile_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_profile_id: Option<String>,
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl<'de> Deserialize<'de> for LegacyProfileDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut wire = LegacyProfileDtoWire::deserialize(deserializer)?;
        if let Some(ref mut ch) = wire.charging {
            if matches!(wire.charging_profile, Some(None)) {
                ch.charging_profile = None;
            }
            if matches!(wire.charging_priority, Some(None)) {
                ch.charging_priority = None;
            }
            if matches!(wire.charge_type, Some(None)) {
                ch.charge_type = None;
            }
            if matches!(wire.charge_start_threshold, Some(None)) {
                ch.start_threshold = None;
            }
            if matches!(wire.charge_end_threshold, Some(None)) {
                ch.end_threshold = None;
            }
        }
        Ok(Self {
            id: wire.id,
            name: wire.name,
            description: wire.description,
            display: wire.display,
            cpu: wire.cpu,
            webcam: wire.webcam,
            fan: wire.fan,
            odm_profile: wire.odm_profile,
            odm_power_limits: wire.odm_power_limits,
            keyboard: wire.keyboard,
            lid: wire.lid,
            selected_keyboard_profile: wire.selected_keyboard_profile,
            nvidia_ctgp_offset: wire.nvidia_ctgp_offset,
            nvidia_dynamic_boost_w: wire.nvidia_dynamic_boost_w,
            charging_profile: wire.charging_profile.flatten(),
            charging_priority: wire.charging_priority.flatten(),
            charge_type: wire.charge_type.flatten(),
            charge_start_threshold: wire.charge_start_threshold.flatten(),
            charge_end_threshold: wire.charge_end_threshold.flatten(),
            charging: wire.charging,
            extra: wire.extra,
        })
    }
}

/// Legacy wire DTO for ODM profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LegacyOdmProfileDto {
    #[serde(default)]
    pub name: Option<String>,
}

/// Legacy wire DTO for ODM power limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LegacyOdmPowerLimitsDto {
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub tdp_values: Vec<i32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LegacyOdmProfileInput {
    Object(LegacyOdmProfileDto),
    String(String),
}

fn deserialize_legacy_odm_profile<'de, D>(
    deserializer: D,
) -> Result<Option<LegacyOdmProfileDto>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<LegacyOdmProfileInput>::deserialize(deserializer)?;
    Ok(opt.map(|v| match v {
        LegacyOdmProfileInput::Object(mut dto) => {
            dto.name = dto.name.and_then(|s| {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            });
            dto
        }
        LegacyOdmProfileInput::String(s) => {
            let trimmed = s.trim();
            LegacyOdmProfileDto {
                name: if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                },
            }
        }
    }))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LegacyOdmPowerLimitsInput {
    Object(LegacyOdmPowerLimitsDto),
    Array(Vec<i32>),
}

fn deserialize_legacy_odm_power_limits<'de, D>(
    deserializer: D,
) -> Result<Option<LegacyOdmPowerLimitsDto>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<LegacyOdmPowerLimitsInput>::deserialize(deserializer)?;
    Ok(opt.map(|v| match v {
        LegacyOdmPowerLimitsInput::Object(dto) => dto,
        LegacyOdmPowerLimitsInput::Array(tdp_values) => LegacyOdmPowerLimitsDto { tdp_values },
    }))
}

fn deserialize_present_opt<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyProfileDtoWire {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    display: Option<LegacyDisplayDto>,
    #[serde(default)]
    cpu: Option<LegacyCpuDto>,
    #[serde(default)]
    webcam: Option<LegacyWebcamDto>,
    #[serde(default)]
    fan: Option<LegacyFanDto>,
    #[serde(
        default,
        rename = "odmProfile",
        deserialize_with = "deserialize_legacy_odm_profile"
    )]
    odm_profile: Option<LegacyOdmProfileDto>,
    #[serde(
        default,
        rename = "odmPowerLimits",
        deserialize_with = "deserialize_legacy_odm_power_limits"
    )]
    odm_power_limits: Option<LegacyOdmPowerLimitsDto>,
    #[serde(default)]
    keyboard: Option<LegacyKeyboardDto>,
    #[serde(default)]
    lid: Option<ProfileLidLighting>,
    #[serde(default, rename = "selectedKeyboardProfile")]
    selected_keyboard_profile: Option<String>,
    #[serde(default, rename = "nvidiaCTGPOffset")]
    nvidia_ctgp_offset: Option<i32>,
    #[serde(default, rename = "nvidiaDynamicBoostW")]
    nvidia_dynamic_boost_w: Option<u8>,
    #[serde(default, deserialize_with = "deserialize_present_opt")]
    charging_profile: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present_opt")]
    charging_priority: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present_opt")]
    charge_type: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present_opt")]
    charge_start_threshold: Option<Option<i32>>,
    #[serde(default, deserialize_with = "deserialize_present_opt")]
    charge_end_threshold: Option<Option<i32>>,
    #[serde(default)]
    charging: Option<ChargingPolicy>,
    #[serde(flatten, default)]
    extra: BTreeMap<String, serde_json::Value>,
}

/// Legacy wire DTO for complete profile representation across D-Bus and JSON files.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LegacyProfileDto {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<LegacyDisplayDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<LegacyCpuDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webcam: Option<LegacyWebcamDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fan: Option<LegacyFanDto>,
    #[serde(rename = "odmProfile", skip_serializing_if = "Option::is_none")]
    pub odm_profile: Option<LegacyOdmProfileDto>,
    #[serde(rename = "odmPowerLimits", skip_serializing_if = "Option::is_none")]
    pub odm_power_limits: Option<LegacyOdmPowerLimitsDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<LegacyKeyboardDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lid: Option<ProfileLidLighting>,
    #[serde(
        rename = "selectedKeyboardProfile",
        skip_serializing_if = "Option::is_none"
    )]
    pub selected_keyboard_profile: Option<String>,
    #[serde(rename = "nvidiaCTGPOffset", skip_serializing_if = "Option::is_none")]
    pub nvidia_ctgp_offset: Option<i32>,
    #[serde(
        rename = "nvidiaDynamicBoostW",
        skip_serializing_if = "Option::is_none"
    )]
    pub nvidia_dynamic_boost_w: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charging_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charging_priority: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_start_threshold: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_end_threshold: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charging: Option<ChargingPolicy>,
    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn is_empty_fan_points(s: &&[FanPoint]) -> bool {
    s.is_empty()
}

fn is_empty_pump_points(s: &&[PumpPoint]) -> bool {
    s.is_empty()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyDisplayDtoRef<'a> {
    brightness: i32,
    use_brightness: bool,
    refresh_rate: i32,
    use_ref_rate: bool,
    x_resolution: i32,
    y_resolution: i32,
    use_resolution: bool,
    #[serde(skip_serializing_if = "Option::is_none", rename = "lidCloseAction")]
    lid_close_action: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyCpuDtoRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    online_cores: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled_cores: Option<&'a [u32]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scaling_min_frequency: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scaling_max_frequency: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    governor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    energy_performance_preference: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    no_turbo: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hwp_dynamic_boost: Option<bool>,
    #[serde(rename = "maxTempC", skip_serializing_if = "Option::is_none")]
    max_temp_c: Option<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyWebcamDtoRef {
    status: bool,
    use_status: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyFanDtoRef<'a> {
    use_control: bool,
    fan_profile: &'a str,
    same_speed: bool,
    #[serde(rename = "autoControlWC")]
    auto_control_wc: bool,
    manual_fan_speed: i32,
    manual_pump_voltage: i32,
    enable_water_cooler: bool,
    #[serde(rename = "tableCPU", skip_serializing_if = "is_empty_fan_points")]
    table_cpu: &'a [FanPoint],
    #[serde(rename = "tableGPU", skip_serializing_if = "is_empty_fan_points")]
    table_gpu: &'a [FanPoint],
    #[serde(rename = "tablePump", skip_serializing_if = "is_empty_pump_points")]
    table_pump: &'a [PumpPoint],
    #[serde(
        rename = "tableWaterCoolerFan",
        skip_serializing_if = "is_empty_fan_points"
    )]
    table_water_cooler_fan: &'a [FanPoint],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyKeyboardDtoRef<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    keyboard_profile_data: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keyboard_profile_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keyboard_profile_id: Option<&'a str>,
    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    extra: &'a BTreeMap<String, serde_json::Value>,
}

#[derive(Serialize)]
struct LegacyOdmProfileDtoRef<'a> {
    name: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyOdmPowerLimitsDtoRef<'a> {
    tdp_values: &'a [u32],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegacyProfileDtoRef<'a> {
    id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    display: LegacyDisplayDtoRef<'a>,
    cpu: LegacyCpuDtoRef<'a>,
    webcam: LegacyWebcamDtoRef,
    fan: LegacyFanDtoRef<'a>,
    #[serde(rename = "odmProfile", skip_serializing_if = "Option::is_none")]
    odm_profile: Option<LegacyOdmProfileDtoRef<'a>>,
    #[serde(rename = "odmPowerLimits", skip_serializing_if = "Option::is_none")]
    odm_power_limits: Option<LegacyOdmPowerLimitsDtoRef<'a>>,
    keyboard: LegacyKeyboardDtoRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lid: Option<&'a ProfileLidLighting>,
    #[serde(
        rename = "selectedKeyboardProfile",
        skip_serializing_if = "Option::is_none"
    )]
    selected_keyboard_profile: Option<&'a str>,
    #[serde(rename = "nvidiaCTGPOffset", skip_serializing_if = "Option::is_none")]
    nvidia_ctgp_offset: Option<i32>,
    #[serde(
        rename = "nvidiaDynamicBoostW",
        skip_serializing_if = "Option::is_none"
    )]
    nvidia_dynamic_boost_w: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charging_profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charging_priority: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_start_threshold: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_end_threshold: Option<i32>,
    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    extra: &'a BTreeMap<String, serde_json::Value>,
}

impl<'a> LegacyProfileDtoRef<'a> {
    fn try_from_profile(profile: &'a UccProfile) -> Result<Self, ValidationError> {
        let display = LegacyDisplayDtoRef {
            brightness: profile.display.brightness,
            use_brightness: profile.display.use_brightness,
            refresh_rate: profile.display.refresh_rate,
            use_ref_rate: profile.display.use_ref_rate,
            x_resolution: profile.display.x_resolution,
            y_resolution: profile.display.y_resolution,
            use_resolution: profile.display.use_resolution,
            lid_close_action: profile.display.lid_close_action.as_deref(),
        };

        let online_cores = profile
            .cpu
            .online_cores
            .map(|v| convert_u32_to_i32_checked("onlineCores", v))
            .transpose()?;
        let scaling_min_frequency = match profile.cpu.min_freq_khz {
            Some(v) => Some(convert_u32_to_i32_checked("scalingMinFrequency", v)?),
            None => profile.cpu.min_freq_sentinel,
        };
        let scaling_max_frequency = match profile.cpu.max_freq_khz {
            Some(v) => Some(convert_u32_to_i32_checked("scalingMaxFrequency", v)?),
            None => profile.cpu.max_freq_sentinel,
        };
        if let Some(cores) = profile.cpu.enabled_cores.as_deref() {
            for &core_id in cores {
                convert_u32_to_i32_checked("enabledCores", core_id)?;
            }
        }
        for &tdp in &profile.odm_power_limits {
            convert_u32_to_i32_checked("odmPowerLimits", tdp)?;
        }

        let cpu = LegacyCpuDtoRef {
            online_cores,
            enabled_cores: profile.cpu.enabled_cores.as_deref(),
            scaling_min_frequency,
            scaling_max_frequency,
            governor: if profile.cpu.governor.is_empty() {
                None
            } else {
                Some(&profile.cpu.governor)
            },
            energy_performance_preference: if profile.cpu.energy_performance_preference.is_empty() {
                None
            } else {
                Some(&profile.cpu.energy_performance_preference)
            },
            no_turbo: Some(profile.cpu.no_turbo),
            hwp_dynamic_boost: Some(profile.cpu.hwp_dynamic_boost),
            max_temp_c: profile.cpu.max_temp_c,
        };

        let webcam = LegacyWebcamDtoRef {
            status: profile.webcam.status,
            use_status: profile.webcam.use_status,
        };

        let fan = LegacyFanDtoRef {
            use_control: profile.fan.use_control,
            fan_profile: &profile.fan.fan_profile,
            same_speed: profile.fan.same_speed,
            auto_control_wc: profile.fan.auto_control_wc,
            manual_fan_speed: profile.fan.manual_fan_speed.map(i32::from).unwrap_or(-1),
            manual_pump_voltage: profile.fan.manual_pump_voltage.unwrap_or(-1),
            enable_water_cooler: profile.fan.enable_water_cooler,
            table_cpu: &profile.fan.table_cpu,
            table_gpu: &profile.fan.table_gpu,
            table_pump: &profile.fan.table_pump,
            table_water_cooler_fan: &profile.fan.table_water_cooler_fan,
        };

        let keyboard = LegacyKeyboardDtoRef {
            keyboard_profile_data: if profile.keyboard.keyboard_profile_data.is_empty() {
                None
            } else {
                Some(&profile.keyboard.keyboard_profile_data)
            },
            keyboard_profile_name: if profile.keyboard.keyboard_profile_name.is_empty() {
                None
            } else {
                Some(&profile.keyboard.keyboard_profile_name)
            },
            keyboard_profile_id: if profile.keyboard.keyboard_profile_id.is_empty() {
                None
            } else {
                Some(&profile.keyboard.keyboard_profile_id)
            },
            extra: &profile.keyboard.extra,
        };

        let odm_profile = profile
            .odm_profile_name
            .as_deref()
            .map(|name| LegacyOdmProfileDtoRef { name: Some(name) });

        let odm_power_limits = if profile.odm_power_limits.is_empty() {
            None
        } else {
            Some(LegacyOdmPowerLimitsDtoRef {
                tdp_values: &profile.odm_power_limits,
            })
        };

        Ok(Self {
            id: &profile.id,
            name: &profile.name,
            description: if profile.description.is_empty() {
                None
            } else {
                Some(&profile.description)
            },
            display,
            cpu,
            webcam,
            fan,
            odm_profile,
            odm_power_limits,
            keyboard,
            lid: profile.lid.as_ref(),
            selected_keyboard_profile: if profile.keyboard.keyboard_profile_id.is_empty() {
                profile.selected_keyboard_profile.as_deref()
            } else {
                Some(&profile.keyboard.keyboard_profile_id)
            },
            nvidia_ctgp_offset: profile.nvidia_ctgp_offset,
            nvidia_dynamic_boost_w: profile.nvidia_dynamic_boost_w,
            charging_profile: profile.charging.charging_profile.as_deref(),
            charging_priority: profile.charging.charging_priority.as_deref(),
            charge_type: profile.charging.charge_type.map(ChargeType::as_str),
            charge_start_threshold: profile.charging.start_threshold.map(i32::from),
            charge_end_threshold: profile.charging.end_threshold.map(i32::from),
            extra: &profile.extra,
        })
    }
}

impl LegacyProfileDto {
    /// Converts legacy DTO into the internal strongly-typed `UccProfile`.
    /// Rejects out-of-range values instead of silently clamping or dropping them before validation.
    pub fn into_profile(self) -> Result<UccProfile, ValidationError> {
        let display = if let Some(d) = self.display {
            ProfileDisplay {
                brightness: d.brightness,
                use_brightness: d.use_brightness,
                refresh_rate: d.refresh_rate,
                use_ref_rate: d.use_ref_rate,
                x_resolution: d.x_resolution,
                y_resolution: d.y_resolution,
                use_resolution: d.use_resolution,
                lid_close_action: d.lid_close_action,
            }
        } else {
            ProfileDisplay::default()
        };

        let cpu = if let Some(c) = self.cpu {
            let online_cores = match c.online_cores {
                None | Some(0) | Some(-1) => None,
                Some(v) if v > 0 => Some(u32::try_from(v).map_err(|_| {
                    ValidationError::InvalidCoreSelection(format!("invalid onlineCores {v}"))
                })?),
                Some(v) => {
                    return Err(ValidationError::InvalidCoreSelection(format!(
                        "onlineCores must be -1, 0, or > 0, got {v}"
                    )));
                }
            };
            let enabled_cores = match c.enabled_cores {
                Some(cores) => {
                    let mut out = Vec::with_capacity(cores.len());
                    for x in cores {
                        let core_id = u32::try_from(x).map_err(|_| {
                            ValidationError::InvalidCoreSelection(
                                "Negative core ID is not allowed in enabledCores".to_string(),
                            )
                        })?;
                        out.push(core_id);
                    }
                    Some(out)
                }
                None => None,
            };
            let (min_freq_khz, min_freq_sentinel) = match c.scaling_min_frequency {
                None | Some(0) => (None, None),
                Some(v) if v < 0 => (None, Some(v)),
                Some(v) => (Some(v as u32), None),
            };
            let (max_freq_khz, max_freq_sentinel) = match c.scaling_max_frequency {
                None | Some(0) => (None, None),
                Some(v) if v < 0 => (None, Some(v)),
                Some(v) => (Some(v as u32), None),
            };
            ProfileCpu {
                online_cores,
                enabled_cores,
                min_freq_khz,
                max_freq_khz,
                min_freq_sentinel,
                max_freq_sentinel,
                governor: c.governor.unwrap_or_default(),
                energy_performance_preference: c.energy_performance_preference.unwrap_or_default(),
                no_turbo: c.no_turbo.unwrap_or(false),
                hwp_dynamic_boost: c.hwp_dynamic_boost.unwrap_or(false),
                max_temp_c: c.max_temp_c,
            }
        } else {
            ProfileCpu::default()
        };

        let webcam = if let Some(w) = self.webcam {
            ProfileWebcam {
                status: w.status,
                use_status: w.use_status,
            }
        } else {
            ProfileWebcam::default()
        };

        let fan = if let Some(f) = self.fan {
            let manual_fan_speed = match f.manual_fan_speed {
                -1 => None,
                v if (0..=100).contains(&v) => Some(v as u8),
                v => {
                    return match u8::try_from(v) {
                        Ok(speed) => Err(ValidationError::InvalidFanSpeed { speed }),
                        Err(_) => Err(ValidationError::Custom(format!(
                            "manualFanSpeed must be -1 or 0..=100, got {v}"
                        ))),
                    };
                }
            };

            // Only -1 is the unset/auto sentinel; negative values < -1 and invalid non-negative
            // codes (such as forbidden code 1 / V12) must be rejected explicitly.
            let manual_pump_voltage = match f.manual_pump_voltage {
                -1 => None,
                v if v < -1 => return Err(ValidationError::InvalidPumpVoltage(v)),
                v => Some(v),
            };

            let table_cpu = convert_fan_points(f.table_cpu)?;
            let table_gpu = convert_fan_points(f.table_gpu)?;
            let table_water_cooler_fan = convert_fan_points(f.table_water_cooler_fan)?;
            let table_pump = convert_pump_points(f.table_pump)?;

            ProfileFanControl {
                use_control: f.use_control,
                fan_profile: f.fan_profile,
                same_speed: f.same_speed,
                auto_control_wc: f.auto_control_wc,
                manual_fan_speed,
                manual_pump_voltage,
                enable_water_cooler: f.enable_water_cooler,
                table_cpu,
                table_gpu,
                table_pump,
                table_water_cooler_fan,
            }
        } else {
            ProfileFanControl::default()
        };

        let (keyboard_profile_name, keyboard_profile_data, kbd_id, kbd_extra) = match self.keyboard
        {
            Some(k) => (
                k.keyboard_profile_name.unwrap_or_default(),
                k.keyboard_profile_data.unwrap_or_default(),
                k.keyboard_profile_id,
                k.extra,
            ),
            None => (String::new(), String::new(), None, BTreeMap::new()),
        };
        let keyboard = ProfileKeyboard {
            keyboard_profile_name,
            keyboard_profile_id: self
                .selected_keyboard_profile
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(kbd_id)
                .unwrap_or_default(),
            keyboard_profile_data,
            extra: kbd_extra,
        };

        let odm_power_limits = match self.odm_power_limits {
            Some(l) => {
                let mut out = Vec::with_capacity(l.tdp_values.len());
                for x in l.tdp_values {
                    let tdp = u32::try_from(x).map_err(|_| {
                        ValidationError::Custom(format!(
                            "negative TDP value {x} is not allowed in odmPowerLimits"
                        ))
                    })?;
                    out.push(tdp);
                }
                out
            }
            None => Vec::new(),
        };

        let charge_type = match self.charge_type.as_deref() {
            None => None,
            Some(s) if s.trim().is_empty() => None,
            Some(s) => Some(
                ChargeType::parse(s)
                    .ok_or_else(|| ValidationError::Custom(format!("invalid chargeType '{s}'")))?,
            ),
        };

        let start_threshold = convert_charge_threshold(self.charge_start_threshold)?;
        let end_threshold = convert_charge_threshold(self.charge_end_threshold)?;

        let mut charging = self.charging.unwrap_or_default();
        if self.charging_profile.is_some() {
            charging.charging_profile = self.charging_profile;
        }
        if self.charging_priority.is_some() {
            charging.charging_priority = self.charging_priority;
        }
        if self.charge_type.is_some() {
            charging.charge_type = charge_type;
        }
        if self.charge_start_threshold.is_some() {
            charging.start_threshold = start_threshold;
        }
        if self.charge_end_threshold.is_some() {
            charging.end_threshold = end_threshold;
        }

        let profile = UccProfile {
            id: self.id,
            name: self.name,
            description: self.description.unwrap_or_default(),
            display,
            cpu,
            webcam,
            fan,
            keyboard,
            lid: self.lid,
            odm_profile_name: self.odm_profile.and_then(|o| o.name),
            odm_power_limits,
            nvidia_ctgp_offset: self.nvidia_ctgp_offset,
            nvidia_dynamic_boost_w: self.nvidia_dynamic_boost_w,
            selected_keyboard_profile: self.selected_keyboard_profile,
            charging,
            extra: self.extra,
        };

        profile.validate()?;
        Ok(profile)
    }

    /// Converts internal strongly-typed `UccProfile` into legacy DTO matching C++ wire schema.
    /// Checked conversion from domain [`UccProfile`] rejecting any `u32 > i32::MAX`
    /// fields (matching [`LegacyProfileDto::to_json`]) instead of saturating to `i32::MAX`.
    pub fn try_from_profile(profile: &UccProfile) -> Result<Self, ValidationError> {
        let _ = LegacyProfileDtoRef::try_from_profile(profile)?;
        Ok(Self::from_profile(profile))
    }

    /// Infallible conversion from [`UccProfile`]; saturates out-of-range `u32 > i32::MAX`
    /// fields to `i32::MAX`. Prefer [`Self::try_from_profile`] for strict validation.
    pub fn from_profile(profile: &UccProfile) -> Self {
        let display = Some(LegacyDisplayDto {
            brightness: profile.display.brightness,
            use_brightness: profile.display.use_brightness,
            refresh_rate: profile.display.refresh_rate,
            use_ref_rate: profile.display.use_ref_rate,
            x_resolution: profile.display.x_resolution,
            y_resolution: profile.display.y_resolution,
            use_resolution: profile.display.use_resolution,
            lid_close_action: profile.display.lid_close_action.clone(),
        });

        let cpu = Some(LegacyCpuDto {
            online_cores: profile
                .cpu
                .online_cores
                .map(|v| i32::try_from(v).unwrap_or(i32::MAX)),
            enabled_cores: profile.cpu.enabled_cores.as_ref().map(|cores| {
                cores
                    .iter()
                    .map(|&x| i32::try_from(x).unwrap_or(i32::MAX))
                    .collect()
            }),
            scaling_min_frequency: profile
                .cpu
                .min_freq_khz
                .map(|v| i32::try_from(v).unwrap_or(i32::MAX))
                .or(profile.cpu.min_freq_sentinel),
            scaling_max_frequency: profile
                .cpu
                .max_freq_khz
                .map(|v| i32::try_from(v).unwrap_or(i32::MAX))
                .or(profile.cpu.max_freq_sentinel),
            governor: if profile.cpu.governor.is_empty() {
                None
            } else {
                Some(profile.cpu.governor.clone())
            },
            energy_performance_preference: if profile.cpu.energy_performance_preference.is_empty() {
                None
            } else {
                Some(profile.cpu.energy_performance_preference.clone())
            },
            no_turbo: Some(profile.cpu.no_turbo),
            hwp_dynamic_boost: Some(profile.cpu.hwp_dynamic_boost),
            max_temp_c: profile.cpu.max_temp_c,
        });

        let webcam = Some(LegacyWebcamDto {
            status: profile.webcam.status,
            use_status: profile.webcam.use_status,
        });

        let fan = Some(LegacyFanDto {
            use_control: profile.fan.use_control,
            fan_profile: profile.fan.fan_profile.clone(),
            same_speed: profile.fan.same_speed,
            auto_control_wc: profile.fan.auto_control_wc,
            manual_fan_speed: profile.fan.manual_fan_speed.map(i32::from).unwrap_or(-1),
            manual_pump_voltage: profile.fan.manual_pump_voltage.unwrap_or(-1),
            enable_water_cooler: profile.fan.enable_water_cooler,
            table_cpu: profile
                .fan
                .table_cpu
                .iter()
                .map(|p| LegacyFanPointDto {
                    temp: p.temp,
                    speed: i32::from(p.speed),
                })
                .collect(),
            table_gpu: profile
                .fan
                .table_gpu
                .iter()
                .map(|p| LegacyFanPointDto {
                    temp: p.temp,
                    speed: i32::from(p.speed),
                })
                .collect(),
            table_pump: profile
                .fan
                .table_pump
                .iter()
                .map(|p| LegacyFanPointDto {
                    temp: p.temp,
                    speed: i32::from(p.speed),
                })
                .collect(),
            table_water_cooler_fan: profile
                .fan
                .table_water_cooler_fan
                .iter()
                .map(|p| LegacyFanPointDto {
                    temp: p.temp,
                    speed: i32::from(p.speed),
                })
                .collect(),
        });

        let keyboard = Some(LegacyKeyboardDto {
            keyboard_profile_data: if profile.keyboard.keyboard_profile_data.is_empty() {
                None
            } else {
                Some(profile.keyboard.keyboard_profile_data.clone())
            },
            keyboard_profile_name: if profile.keyboard.keyboard_profile_name.is_empty() {
                None
            } else {
                Some(profile.keyboard.keyboard_profile_name.clone())
            },
            keyboard_profile_id: if profile.keyboard.keyboard_profile_id.is_empty() {
                None
            } else {
                Some(profile.keyboard.keyboard_profile_id.clone())
            },
            extra: profile.keyboard.extra.clone(),
        });

        let odm_profile = profile
            .odm_profile_name
            .as_ref()
            .map(|name| LegacyOdmProfileDto {
                name: Some(name.clone()),
            });

        let odm_power_limits = if profile.odm_power_limits.is_empty() {
            None
        } else {
            Some(LegacyOdmPowerLimitsDto {
                tdp_values: profile
                    .odm_power_limits
                    .iter()
                    .map(|&x| i32::try_from(x).unwrap_or(i32::MAX))
                    .collect(),
            })
        };

        let charge_type = profile.charging.charge_type.map(|t| t.as_str().to_string());

        Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            description: if profile.description.is_empty() {
                None
            } else {
                Some(profile.description.clone())
            },
            display,
            cpu,
            webcam,
            fan,
            odm_profile,
            odm_power_limits,
            keyboard,
            lid: profile.lid.clone(),
            selected_keyboard_profile: if profile.keyboard.keyboard_profile_id.is_empty() {
                profile.selected_keyboard_profile.clone()
            } else {
                Some(profile.keyboard.keyboard_profile_id.clone())
            },
            nvidia_ctgp_offset: profile.nvidia_ctgp_offset,
            nvidia_dynamic_boost_w: profile.nvidia_dynamic_boost_w,
            charging_profile: profile.charging.charging_profile.clone(),
            charging_priority: profile.charging.charging_priority.clone(),
            charge_type,
            charge_start_threshold: profile.charging.start_threshold.map(i32::from),
            charge_end_threshold: profile.charging.end_threshold.map(i32::from),
            charging: None,
            extra: profile.extra.clone(),
        }
    }

    /// Parses JSON string from D-Bus into typed `UccProfile`.
    pub fn parse_json(json: &str) -> Result<UccProfile, CoreError> {
        let dto: Self = serde_json::from_str(json)?;
        let profile = dto.into_profile()?;
        Ok(profile)
    }

    /// Serializes typed `UccProfile` into legacy wire JSON without cloning strings or curves.
    pub fn to_json(profile: &UccProfile) -> Result<String, CoreError> {
        let dto = LegacyProfileDtoRef::try_from_profile(profile)?;
        let s = serde_json::to_string(&dto)?;
        Ok(s)
    }
}

/// Legacy wire DTO for `/etc/ucc/settings.json` and `GetSettingsJSON()`.
fn deserialize_null_auto<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(default_auto))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacySettingsDto {
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub fahrenheit: bool,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub state_map: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub profiles: BTreeMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub custom_keyboard_profiles: BTreeMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub custom_fan_profiles: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_time: Option<String>,
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub cpu_settings_enabled: bool,
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub fan_control_enabled: bool,
    #[serde(
        default = "default_true",
        deserialize_with = "crate::profile::deserialize_null_true"
    )]
    pub keyboard_backlight_control_supported: bool,
    #[serde(default = "default_auto", deserialize_with = "deserialize_null_auto")]
    pub keyboard_layout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_backlight_states: Option<serde_json::Value>,
    #[serde(
        default,
        rename = "powerDevices",
        skip_serializing_if = "Option::is_none"
    )]
    pub power_devices: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightbar: Option<serde_json::Value>,
    #[serde(
        default,
        rename = "ycbcr420Workaround",
        skip_serializing_if = "Option::is_none"
    )]
    pub ycbcr420_workaround: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_start_threshold: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_end_threshold: Option<i32>,
    #[serde(default, deserialize_with = "crate::profile::deserialize_null_default")]
    pub experimental: crate::ExperimentalSettings,
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for LegacySettingsDto {
    fn default() -> Self {
        Self {
            fahrenheit: false,
            state_map: BTreeMap::new(),
            profiles: BTreeMap::new(),
            custom_keyboard_profiles: BTreeMap::new(),
            custom_fan_profiles: BTreeMap::new(),
            shutdown_time: None,
            cpu_settings_enabled: true,
            fan_control_enabled: true,
            keyboard_backlight_control_supported: true,
            keyboard_layout: default_auto(),
            keyboard_backlight_states: None,
            power_devices: None,
            lightbar: None,
            ycbcr420_workaround: None,
            charging_profile: None,
            charging_priority: None,
            charge_type: None,
            charge_start_threshold: None,
            charge_end_threshold: None,
            experimental: crate::ExperimentalSettings::default(),
            extra: BTreeMap::new(),
        }
    }
}

fn default_auto() -> String {
    "auto".to_string()
}

/// Legacy DTO for `GetPowerPolicyJSON()`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyPowerPolicyStatusDto {
    pub real_power_source: String,
    pub current_mode: String,
    pub manual_mode: String,
    pub profile_state: String,
    pub water_cooler_connected: bool,
    pub registered_apps: Vec<LegacyAppPowerRequestDto>,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyAppPowerRequestDto {
    pub owner: String,
    pub name: String,
    pub reason: String,
    pub force_mode: String,
}

impl From<&PolicyDecision> for LegacyPowerPolicyStatusDto {
    fn from(d: &PolicyDecision) -> Self {
        let apps: Vec<LegacyAppPowerRequestDto> = d.status["registered_apps"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|v| LegacyAppPowerRequestDto {
                        owner: v["owner"].as_str().unwrap_or_default().to_string(),
                        name: v["name"].as_str().unwrap_or_default().to_string(),
                        reason: v["reason"].as_str().unwrap_or_default().to_string(),
                        force_mode: v["force_mode"].as_str().unwrap_or_default().to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        Self {
            real_power_source: d.source.mode_name().to_string(),
            current_mode: d.effective.mode_name().to_string(),
            manual_mode: d.status["manual_mode"]
                .as_str()
                .unwrap_or("auto")
                .to_string(),
            profile_state: d.profile_state.as_str().to_string(),
            water_cooler_connected: d.status["water_cooler_connected"]
                .as_bool()
                .unwrap_or(false),
            registered_apps: apps,
            revision: d.status["revision"].as_u64().unwrap_or(0),
        }
    }
}

/// Legacy fan metric entry (speed or temperature timestamped reading).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyMetricDataDto {
    pub timestamp: i64,
    pub data: i32,
}

/// Legacy fan telemetry structure returned as `a{sv}` by `GetFanDataCPU`, `GetFanDataGPU1`, `GetFanDataGPU2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyFanDataDto {
    pub speed: LegacyMetricDataDto,
    pub temp: LegacyMetricDataDto,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_dto_preserves_lid_close_action_and_lid_lighting() {
        let mut profile = UccProfile::new("p1", "Profile 1");
        profile.display.lid_close_action = Some("suspend".to_string());
        profile.lid = Some(ProfileLidLighting {
            turn_off_keyboard_backlight_on_lid_close: Some(true),
            turn_off_water_cooler_led_on_lid_close: Some(false),
        });

        let owned = LegacyProfileDto::from_profile(&profile);
        assert_eq!(
            owned
                .display
                .as_ref()
                .and_then(|d| d.lid_close_action.as_deref()),
            Some("suspend")
        );
        assert_eq!(owned.lid, profile.lid);

        let via_to_json = LegacyProfileDto::to_json(&profile).expect("to_json");
        let via_owned_json = serde_json::to_string(&owned).expect("owned json");
        assert_eq!(via_to_json, via_owned_json);

        let parsed = LegacyProfileDto::parse_json(&via_to_json).expect("parse_json");
        assert_eq!(parsed.display.lid_close_action.as_deref(), Some("suspend"));
        assert_eq!(parsed.lid, profile.lid);
    }

    #[test]
    fn step7_odm_object_trim_lid_close_validation_and_null_charging_parity() {
        let raw = r#"{
            "id": "p1",
            "name": "P1",
            "odmProfile": { "name": "  " },
            "charging": { "chargeType": "Custom", "startThreshold": 90 },
            "chargeType": null,
            "chargeStartThreshold": null,
            "chargeEndThreshold": 80
        }"#;
        let p_direct: UccProfile = serde_json::from_str(raw).expect("UccProfile");
        let p_dto = LegacyProfileDto::parse_json(raw).expect("LegacyProfileDto");
        assert_eq!(p_direct.odm_profile_name, None);
        assert_eq!(p_dto.odm_profile_name, None);
        assert_eq!(p_direct.charging, p_dto.charging);
        assert_eq!(p_dto.charging.charge_type, None);
        assert_eq!(p_dto.charging.start_threshold, None);
        assert_eq!(p_dto.charging.end_threshold, Some(80));

        let padded = r#"{"id":"p2","name":"P2","odmProfile":{"name":" balanced "}}"#;
        assert_eq!(
            LegacyProfileDto::parse_json(padded)
                .unwrap()
                .odm_profile_name
                .as_deref(),
            Some("balanced")
        );

        let bad_lid = r#"{"id":"p3","name":"P3","display":{"lidCloseAction":"sleep"}}"#;
        assert!(LegacyProfileDto::parse_json(bad_lid).is_err());

        assert!(crate::fan::PumpVoltage::Off < crate::fan::PumpVoltage::V7);
        assert!(crate::fan::PumpVoltage::V7 < crate::fan::PumpVoltage::V8);
        assert!(crate::fan::PumpVoltage::V8 < crate::fan::PumpVoltage::V11);
        #[allow(deprecated)]
        let forbidden_v12 = crate::fan::PumpVoltage::V12;
        assert!(crate::fan::PumpVoltage::V11 < forbidden_v12);
    }
}
