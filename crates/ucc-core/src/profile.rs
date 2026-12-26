// SPDX-License-Identifier: GPL-3.0-or-later
use crate::charging::{ChargeType, ChargingPolicy};
use crate::cpu::ProfileCpu;
use crate::error::ValidationError;
use crate::fan::{FanCurve, FanPoint, PumpPoint, PumpVoltage};
use serde::{Deserialize, Serialize};

/// Minimum allowed display refresh rate in Hz (shared SSOT across v1 and v2 schemas).
pub const DISPLAY_REFRESH_RATE_MIN_HZ: u16 = 1;
/// Maximum allowed display refresh rate in Hz (shared SSOT across v1 and v2 schemas).
pub const DISPLAY_REFRESH_RATE_MAX_HZ: u16 = 1000;
const MAX_DISPLAY_REFRESH_RATE_HZ: i32 = DISPLAY_REFRESH_RATE_MAX_HZ as i32;
const MAX_DISPLAY_RESOLUTION_PX: i32 = 16384;
/// Minimum allowed NVIDIA cTGP offset in Watts (`CROSS-RC-001` SSOT).
pub const NVIDIA_CTGP_OFFSET_MIN: i32 = -50;
/// Maximum allowed NVIDIA cTGP offset in Watts (`CROSS-RC-001` SSOT).
pub const NVIDIA_CTGP_OFFSET_MAX: i32 = 100;

/// Validates an NVIDIA cTGP offset in Watts against the SSOT bounds (`-50..=100`).
pub fn validate_nvidia_ctgp_offset(offset: i32) -> Result<(), ValidationError> {
    if !(NVIDIA_CTGP_OFFSET_MIN..=NVIDIA_CTGP_OFFSET_MAX).contains(&offset) {
        return Err(ValidationError::Custom(format!(
            "nvidiaCTGPOffset {offset} out of range (must be {NVIDIA_CTGP_OFFSET_MIN}..={NVIDIA_CTGP_OFFSET_MAX})"
        )));
    }
    Ok(())
}
pub(crate) const NVIDIA_DYNAMIC_BOOST_MAX_W: u8 = 25;

/// Display resolution and refresh rate settings for a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDisplay {
    #[serde(
        default = "default_brightness",
        deserialize_with = "deserialize_null_brightness"
    )]
    pub brightness: i32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub use_brightness: bool,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "deserialize_null_neg_one"
    )]
    pub refresh_rate: i32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub use_ref_rate: bool,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "deserialize_null_neg_one"
    )]
    pub x_resolution: i32,
    #[serde(
        default = "default_neg_one",
        deserialize_with = "deserialize_null_neg_one"
    )]
    pub y_resolution: i32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub use_resolution: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "lidCloseAction"
    )]
    pub lid_close_action: Option<String>,
}

impl Default for ProfileDisplay {
    fn default() -> Self {
        Self {
            brightness: 100,
            use_brightness: false,
            refresh_rate: -1,
            use_ref_rate: false,
            x_resolution: -1,
            y_resolution: -1,
            use_resolution: false,
            lid_close_action: None,
        }
    }
}

impl ProfileDisplay {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.use_brightness && !(0..=100).contains(&self.brightness) {
            return Err(ValidationError::InvalidDisplayBrightness(self.brightness));
        }
        if self.use_ref_rate && !(1..=MAX_DISPLAY_REFRESH_RATE_HZ).contains(&self.refresh_rate) {
            return Err(ValidationError::Custom(format!(
                "invalid display refreshRate {} (must be 1..={MAX_DISPLAY_REFRESH_RATE_HZ} when useRefRate is true)",
                self.refresh_rate
            )));
        }
        if self.use_resolution
            && (!(1..=MAX_DISPLAY_RESOLUTION_PX).contains(&self.x_resolution)
                || !(1..=MAX_DISPLAY_RESOLUTION_PX).contains(&self.y_resolution))
        {
            return Err(ValidationError::Custom(format!(
                "invalid display resolution {}x{} (must be 1..={MAX_DISPLAY_RESOLUTION_PX} when useResolution is true)",
                self.x_resolution, self.y_resolution
            )));
        }
        if let Some(ref action) = self.lid_close_action {
            let trimmed = action.trim();
            if !trimmed.is_empty()
                && !matches!(
                    trimmed,
                    "screen_off" | "ignore" | "suspend" | "hibernate" | "poweroff" | "lock"
                )
            {
                return Err(ValidationError::Custom(format!(
                    "invalid display lidCloseAction '{action}'"
                )));
            }
        }
        Ok(())
    }
}

/// Webcam toggle status for a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileWebcam {
    #[serde(default = "default_true", deserialize_with = "deserialize_null_true")]
    pub status: bool,
    #[serde(default = "default_true", deserialize_with = "deserialize_null_true")]
    pub use_status: bool,
}

impl Default for ProfileWebcam {
    fn default() -> Self {
        Self {
            status: true,
            use_status: true,
        }
    }
}

mod manual_fan_speed_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(val: &Option<u8>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match val {
            Some(v) => serializer.serialize_some(v),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt: Option<i64> = Option::deserialize(deserializer)?;
        match opt {
            None | Some(-1) => Ok(None),
            Some(v) if (0..=100).contains(&v) => Ok(Some(v as u8)),
            Some(v) => Err(serde::de::Error::custom(format!(
                "manualFanSpeed must be -1 or 0..=100, got {v}"
            ))),
        }
    }
}

mod manual_pump_voltage_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(val: &Option<i32>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match val {
            Some(v) => serializer.serialize_some(v),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt: Option<i64> = Option::deserialize(deserializer)?;
        match opt {
            None | Some(-1) => Ok(None),
            Some(v) => {
                let code = i32::try_from(v).map_err(|_| {
                    serde::de::Error::custom(format!("manualPumpVoltage {v} out of range"))
                })?;
                super::PumpVoltage::from_discrete_code(code).map_err(|_| {
                    serde::de::Error::custom(format!(
                        "manualPumpVoltage must be -1 or a valid discrete voltage code (0, 2, 3, 4), got {v}"
                    ))
                })?;
                Ok(Some(code))
            }
        }
    }
}

/// Fan and water cooler control settings within a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileFanControl {
    #[serde(default = "default_true", deserialize_with = "deserialize_null_true")]
    pub use_control: bool,
    #[serde(
        default = "default_fan_profile",
        deserialize_with = "deserialize_null_fan_profile"
    )]
    pub fan_profile: String,
    #[serde(default = "default_true", deserialize_with = "deserialize_null_true")]
    pub same_speed: bool,
    #[serde(
        rename = "autoControlWC",
        default = "default_true",
        deserialize_with = "deserialize_null_true"
    )]
    pub auto_control_wc: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "manual_fan_speed_serde::deserialize",
        serialize_with = "manual_fan_speed_serde::serialize"
    )]
    pub manual_fan_speed: Option<u8>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "manual_pump_voltage_serde::deserialize",
        serialize_with = "manual_pump_voltage_serde::serialize"
    )]
    pub manual_pump_voltage: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub enable_water_cooler: bool,
    #[serde(
        rename = "tableCPU",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub table_cpu: Vec<FanPoint>,
    #[serde(
        rename = "tableGPU",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub table_gpu: Vec<FanPoint>,
    #[serde(
        rename = "tablePump",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub table_pump: Vec<PumpPoint>,
    #[serde(
        rename = "tableWaterCoolerFan",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub table_water_cooler_fan: Vec<FanPoint>,
}

impl Default for ProfileFanControl {
    fn default() -> Self {
        Self {
            use_control: true,
            fan_profile: "fan-balanced".to_string(),
            same_speed: true,
            auto_control_wc: true,
            manual_fan_speed: None,
            manual_pump_voltage: None,
            enable_water_cooler: false,
            table_cpu: Vec::new(),
            table_gpu: Vec::new(),
            table_pump: Vec::new(),
            table_water_cooler_fan: Vec::new(),
        }
    }
}

impl ProfileFanControl {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(speed) = self.manual_fan_speed {
            if speed > 100 {
                return Err(ValidationError::InvalidFanSpeed { speed });
            }
        }

        if let Some(voltage) = self.manual_pump_voltage {
            PumpVoltage::from_discrete_code(voltage)?;
        }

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
}

pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

pub(crate) fn deserialize_null_brightness<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i32>::deserialize(deserializer)?.unwrap_or_else(default_brightness))
}

pub(crate) fn deserialize_null_neg_one<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i32>::deserialize(deserializer)?.unwrap_or_else(default_neg_one))
}

pub(crate) fn deserialize_null_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or_else(default_true))
}

pub(crate) fn deserialize_null_fan_profile<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(default_fan_profile))
}

/// Keyboard backlight references and per-profile brightness within a profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProfileKeyboard {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub keyboard_profile_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub keyboard_profile_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub keyboard_profile_data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<u8>,
    #[serde(default)]
    pub use_brightness: bool,
    #[serde(
        flatten,
        default,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Per-profile lid-close lighting behavior overrides.
///
/// Missing fields fall back to global `powerDevices.lid` settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileLidLighting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_off_keyboard_backlight_on_lid_close: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_off_water_cooler_led_on_lid_close: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OdmPowerLimitsSerde {
    Object {
        #[serde(
            rename = "tdpValues",
            default,
            deserialize_with = "deserialize_null_default"
        )]
        tdp_values: Vec<u32>,
    },
    Array(Vec<u32>),
}

fn deserialize_odm_power_limits<'de, D>(deserializer: D) -> Result<Vec<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<OdmPowerLimitsSerde>::deserialize(deserializer)?;
    match opt {
        Some(OdmPowerLimitsSerde::Object { tdp_values }) => Ok(tdp_values),
        Some(OdmPowerLimitsSerde::Array(vals)) => Ok(vals),
        None => Ok(Vec::new()),
    }
}

fn serialize_odm_power_limits_ref<S>(limits: &&[u32], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(Some(1))?;
    map.serialize_entry("tdpValues", *limits)?;
    map.end()
}

fn is_empty_u32_slice(slice: &&[u32]) -> bool {
    slice.is_empty()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OdmProfileSerde {
    Object {
        #[serde(default)]
        name: Option<String>,
    },
    String(String),
}

fn deserialize_odm_profile<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<OdmProfileSerde>::deserialize(deserializer)?;
    match opt {
        Some(OdmProfileSerde::Object { name }) => Ok(name.and_then(|s| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })),
        Some(OdmProfileSerde::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
        }
        None => Ok(None),
    }
}

fn serialize_odm_profile_ref<S>(name: &Option<&str>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;
    match name {
        Some(n) => {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("name", *n)?;
            map.end()
        }
        None => serializer.serialize_none(),
    }
}

/// Complete UCC system performance and hardware configuration profile.
#[derive(Debug, Clone, PartialEq)]
pub struct UccProfile {
    pub id: String,
    pub name: String,
    pub description: String,
    pub display: ProfileDisplay,
    pub cpu: ProfileCpu,
    pub webcam: ProfileWebcam,
    pub fan: ProfileFanControl,
    pub keyboard: ProfileKeyboard,
    pub lid: Option<ProfileLidLighting>,
    pub odm_profile_name: Option<String>,
    pub odm_power_limits: Vec<u32>,
    pub nvidia_ctgp_offset: Option<i32>,
    /// Optional NVIDIA Dynamic Boost budget in Watts (`0..=25`).
    pub nvidia_dynamic_boost_w: Option<u8>,
    pub selected_keyboard_profile: Option<String>,
    pub charging: ChargingPolicy,
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UccProfileWire {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    description: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    display: ProfileDisplay,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    cpu: ProfileCpu,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    webcam: ProfileWebcam,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    fan: ProfileFanControl,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    keyboard: ProfileKeyboard,
    #[serde(default)]
    lid: Option<ProfileLidLighting>,
    #[serde(
        default,
        rename = "odmProfile",
        deserialize_with = "deserialize_odm_profile"
    )]
    odm_profile_name: Option<String>,
    #[serde(
        default,
        rename = "odmPowerLimits",
        deserialize_with = "deserialize_odm_power_limits"
    )]
    odm_power_limits: Vec<u32>,
    #[serde(default, rename = "nvidiaCTGPOffset")]
    nvidia_ctgp_offset: Option<i32>,
    #[serde(default, rename = "nvidiaDynamicBoostW")]
    nvidia_dynamic_boost_w: Option<u8>,
    #[serde(default, rename = "selectedKeyboardProfile")]
    selected_keyboard_profile: Option<String>,
    #[serde(default)]
    charging: Option<ChargingPolicy>,
    #[serde(default, deserialize_with = "deserialize_present_opt_string")]
    charging_profile: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present_opt_string")]
    charging_priority: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_present_opt_charge_type")]
    charge_type: Option<Option<ChargeType>>,
    #[serde(default, deserialize_with = "deserialize_present_opt_threshold")]
    charge_start_threshold: Option<Option<u8>>,
    #[serde(default, deserialize_with = "deserialize_present_opt_threshold")]
    charge_end_threshold: Option<Option<u8>>,
    #[serde(flatten, default)]
    extra: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UccProfileWireRef<'a> {
    id: &'a str,
    name: &'a str,
    description: &'a str,
    display: &'a ProfileDisplay,
    cpu: &'a ProfileCpu,
    webcam: &'a ProfileWebcam,
    fan: &'a ProfileFanControl,
    keyboard: &'a ProfileKeyboard,
    #[serde(skip_serializing_if = "Option::is_none")]
    lid: Option<&'a ProfileLidLighting>,
    #[serde(
        rename = "odmProfile",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_odm_profile_ref"
    )]
    odm_profile_name: Option<&'a str>,
    #[serde(
        rename = "odmPowerLimits",
        skip_serializing_if = "is_empty_u32_slice",
        serialize_with = "serialize_odm_power_limits_ref"
    )]
    odm_power_limits: &'a [u32],
    #[serde(rename = "nvidiaCTGPOffset", skip_serializing_if = "Option::is_none")]
    nvidia_ctgp_offset: Option<i32>,
    #[serde(
        rename = "nvidiaDynamicBoostW",
        skip_serializing_if = "Option::is_none"
    )]
    nvidia_dynamic_boost_w: Option<u8>,
    #[serde(
        rename = "selectedKeyboardProfile",
        skip_serializing_if = "Option::is_none"
    )]
    selected_keyboard_profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charging_profile: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charging_priority: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_type: Option<ChargeType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_start_threshold: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_end_threshold: Option<u8>,
    #[serde(flatten, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    extra: &'a std::collections::BTreeMap<String, serde_json::Value>,
}

fn deserialize_present_opt_string<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn deserialize_present_opt_charge_type<'de, D>(
    deserializer: D,
) -> Result<Option<Option<ChargeType>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    crate::charging::deserialize_opt_charge_type(deserializer).map(Some)
}

fn deserialize_present_opt_threshold<'de, D>(
    deserializer: D,
) -> Result<Option<Option<u8>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    crate::charging::deserialize_opt_threshold(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for UccProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = UccProfileWire::deserialize(deserializer)?;
        let mut charging = wire.charging.unwrap_or_default();
        if let Some(cp) = wire.charging_profile {
            charging.charging_profile = cp;
        }
        if let Some(cp) = wire.charging_priority {
            charging.charging_priority = cp;
        }
        if let Some(ct) = wire.charge_type {
            charging.charge_type = ct;
        }
        if let Some(start) = wire.charge_start_threshold {
            charging.start_threshold = start;
        }
        if let Some(end) = wire.charge_end_threshold {
            charging.end_threshold = end;
        }
        let mut keyboard = wire.keyboard;
        if let Some(ref sel) = wire.selected_keyboard_profile {
            if !sel.is_empty() {
                keyboard.keyboard_profile_id = sel.clone();
            }
        }
        let profile = Self {
            id: wire.id,
            name: wire.name,
            description: wire.description,
            display: wire.display,
            cpu: wire.cpu,
            webcam: wire.webcam,
            fan: wire.fan,
            keyboard,
            lid: wire.lid,
            odm_profile_name: wire.odm_profile_name,
            odm_power_limits: wire.odm_power_limits,
            nvidia_ctgp_offset: wire.nvidia_ctgp_offset,
            nvidia_dynamic_boost_w: wire.nvidia_dynamic_boost_w,
            selected_keyboard_profile: wire.selected_keyboard_profile,
            charging,
            extra: wire.extra,
        };
        profile
            .validate_serde_invariants()
            .map_err(serde::de::Error::custom)?;
        Ok(profile)
    }
}

impl Serialize for UccProfile {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let selected_keyboard_profile = self
            .selected_keyboard_profile
            .as_deref()
            .filter(|s| !s.is_empty());
        let wire = UccProfileWireRef {
            id: &self.id,
            name: &self.name,
            description: &self.description,
            display: &self.display,
            cpu: &self.cpu,
            webcam: &self.webcam,
            fan: &self.fan,
            keyboard: &self.keyboard,
            lid: self.lid.as_ref(),
            odm_profile_name: self.odm_profile_name.as_deref(),
            odm_power_limits: &self.odm_power_limits,
            nvidia_ctgp_offset: self.nvidia_ctgp_offset,
            nvidia_dynamic_boost_w: self.nvidia_dynamic_boost_w,
            selected_keyboard_profile,
            charging_profile: self.charging.charging_profile.as_deref(),
            charging_priority: self.charging.charging_priority.as_deref(),
            charge_type: self.charging.charge_type,
            charge_start_threshold: self.charging.start_threshold,
            charge_end_threshold: self.charging.end_threshold,
            extra: &self.extra,
        };
        wire.serialize(serializer)
    }
}

impl UccProfile {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: String::new(),
            display: ProfileDisplay::default(),
            cpu: ProfileCpu::default(),
            webcam: ProfileWebcam::default(),
            fan: ProfileFanControl::default(),
            keyboard: ProfileKeyboard::default(),
            lid: None,
            odm_profile_name: None,
            odm_power_limits: Vec::new(),
            nvidia_ctgp_offset: None,
            nvidia_dynamic_boost_w: None,
            selected_keyboard_profile: None,
            charging: ChargingPolicy::default(),
            extra: std::collections::BTreeMap::new(),
        }
    }

    /// Enforces hard structural and safety invariants during `UccProfile::deserialize` (`F-07`):
    /// - Non-empty `id` and `name`
    /// - NVIDIA cTGP offset (`-50..=100` SSOT) and Dynamic Boost (`0..=25`)
    /// - No reserved key shadowing in `extra` / `keyboard.extra`
    /// - Display bounds (`ProfileDisplay::validate`)
    /// - CPU scalar bounds (`ProfileCpu::validate` without legacy TDP monotonicity)
    /// - Per-point fan/pump safety bounds and forbidden `PumpVoltage::V12` rejection
    ///
    /// Legacy cross-entry monotonicity (TDP/fan curves) and charging threshold bounds remain
    /// enforced by [`Self::validate`] so `ucc-config` can quarantine a single quirky v1.x
    /// legacy profile without rejecting the entire `settings.json` file.
    fn validate_common_invariants(&self) -> Result<(), ValidationError> {
        if self.id.trim().is_empty() {
            return Err(ValidationError::Custom(
                "profile id must not be empty".to_string(),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(ValidationError::Custom(
                "profile name must not be empty".to_string(),
            ));
        }
        if let Some(offset) = self.nvidia_ctgp_offset {
            validate_nvidia_ctgp_offset(offset)?;
        }
        if let Some(boost_w) = self.nvidia_dynamic_boost_w {
            if boost_w > NVIDIA_DYNAMIC_BOOST_MAX_W {
                return Err(ValidationError::Custom(format!(
                    "nvidiaDynamicBoostW {boost_w} out of range (must be 0..={NVIDIA_DYNAMIC_BOOST_MAX_W})"
                )));
            }
        }
        if !self.extra.is_empty() {
            const RESERVED_PROFILE_KEYS: &str = "id name description display cpu webcam fan keyboard lid odmProfile odmPowerLimits nvidiaCTGPOffset nvidiaDynamicBoostW selectedKeyboardProfile charging chargingProfile chargingPriority chargeType chargeStartThreshold chargeEndThreshold";
            for reserved in RESERVED_PROFILE_KEYS.split_whitespace() {
                if self.extra.contains_key(reserved) {
                    return Err(ValidationError::Custom(format!(
                        "profile.extra must not shadow known key '{reserved}'"
                    )));
                }
            }
        }
        if !self.keyboard.extra.is_empty() {
            for reserved in [
                "keyboardProfileName",
                "keyboardProfileId",
                "keyboardProfileData",
                "brightness",
                "useBrightness",
            ] {
                if self.keyboard.extra.contains_key(reserved) {
                    return Err(ValidationError::Custom(format!(
                        "profile.keyboard.extra must not shadow known key '{reserved}'"
                    )));
                }
            }
        }
        if let Some(kb) = self.keyboard.brightness {
            if kb > 100 {
                return Err(ValidationError::Custom(format!(
                    "keyboard brightness {kb} out of range 0..=100"
                )));
            }
        }
        self.display.validate()?;
        Ok(())
    }

    fn validate_serde_invariants(&self) -> Result<(), ValidationError> {
        self.validate_common_invariants()?;
        self.cpu.validate(&[])?;
        if let Some(speed) = self.fan.manual_fan_speed {
            if speed > 100 {
                return Err(ValidationError::InvalidFanSpeed { speed });
            }
        }
        if let Some(voltage) = self.fan.manual_pump_voltage {
            PumpVoltage::from_discrete_code(voltage)?;
        }
        for pt in self
            .fan
            .table_cpu
            .iter()
            .chain(self.fan.table_gpu.iter())
            .chain(self.fan.table_water_cooler_fan.iter())
        {
            pt.validate()?;
        }
        for pt in &self.fan.table_pump {
            pt.validate()?;
        }
        Ok(())
    }

    /// Validates the profile against all domain invariants:
    /// - Non-empty profile `id` and `name`
    /// - Display brightness, refresh rate, and resolution when enabled
    /// - CPU limits, frequency bounds, core selection, governor/EPP charset, TCC `max_temp_c`
    /// - ODM power limits (TDP range and monotonicity)
    /// - NVIDIA cTGP offset (`-50..=100`) and Dynamic Boost (`0..=25`)
    /// - Fan speed, pump voltage, and curve/pump monotonicity
    /// - Charging policy thresholds (`20..=95` / `20..=100`, `start < end`)
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.validate_common_invariants()?;
        self.cpu.validate(&self.odm_power_limits)?;
        self.fan.validate()?;
        self.charging.validate()?;
        Ok(())
    }
}

const fn default_brightness() -> i32 {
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
