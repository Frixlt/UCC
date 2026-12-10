// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::ValidationError;
use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer, Serialize};

/// Minimum allowed battery charge start threshold percentage (`CROSS-RC-001` SSOT).
pub const CHARGE_START_THRESHOLD_MIN: u8 = 20;
/// Maximum allowed battery charge start threshold percentage (`CROSS-RC-001` SSOT).
pub const CHARGE_START_THRESHOLD_MAX: u8 = 95;
/// Minimum allowed battery charge end threshold percentage (`CROSS-RC-001` SSOT).
pub const CHARGE_END_THRESHOLD_MIN: u8 = 20;
/// Maximum allowed battery charge end threshold percentage (`CROSS-RC-001` SSOT).
pub const CHARGE_END_THRESHOLD_MAX: u8 = 100;

/// Validates battery charging thresholds against the SSOT bounds (`CROSS-RC-001`):
/// - `start` (when `Some`) must be in `CHARGE_START_THRESHOLD_MIN..=CHARGE_START_THRESHOLD_MAX` (`20..=95`).
/// - `end` (when `Some`) must be in `CHARGE_END_THRESHOLD_MIN..=CHARGE_END_THRESHOLD_MAX` (`20..=100`).
/// - When both are `Some`, `start < end` is strictly required.
pub fn validate_charging_thresholds(
    start: Option<u8>,
    end: Option<u8>,
) -> Result<(), ValidationError> {
    if let Some(s) = start {
        if !(CHARGE_START_THRESHOLD_MIN..=CHARGE_START_THRESHOLD_MAX).contains(&s) {
            return Err(ValidationError::ThresholdOutOfRange(s));
        }
    }
    if let Some(e) = end {
        if !(CHARGE_END_THRESHOLD_MIN..=CHARGE_END_THRESHOLD_MAX).contains(&e) {
            return Err(ValidationError::ThresholdOutOfRange(e));
        }
    }
    if let (Some(s), Some(e)) = (start, end) {
        if s >= e {
            return Err(ValidationError::InvalidChargingThresholds { start: s, end: e });
        }
    }
    Ok(())
}

pub fn deserialize_opt_threshold<'de, D>(deserializer: D) -> Result<Option<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt: Option<i64> = Option::deserialize(deserializer)?;
    match opt {
        None | Some(-1) => Ok(None),
        Some(v) if (0..=100).contains(&v) => Ok(Some(v as u8)),
        Some(v) => Err(serde::de::Error::custom(format!(
            "charge threshold must be -1 or 0..=100, got {v}"
        ))),
    }
}

pub(crate) fn deserialize_opt_charge_type<'de, D>(
    deserializer: D,
) -> Result<Option<ChargeType>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptChargeTypeVisitor;
    impl<'de> serde::de::Visitor<'de> for OptChargeTypeVisitor {
        type Value = Option<ChargeType>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional ChargeType string or null")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_str(self)
        }
        fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Self::Value, E> {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                ChargeType::deserialize(trimmed.into_deserializer()).map(Some)
            }
        }
    }
    deserializer.deserialize_option(OptChargeTypeVisitor)
}

/// Battery charging control mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChargeType {
    Standard,
    Custom,
    Trickle,
    Fast,
    Adaptive,
    #[serde(alias = "Long Life")]
    LongLife,
    Bypass,
}

impl ChargeType {
    /// Canonical wire/sysfs string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Custom => "Custom",
            Self::Trickle => "Trickle",
            Self::Fast => "Fast",
            Self::Adaptive => "Adaptive",
            Self::LongLife => "LongLife",
            Self::Bypass => "Bypass",
        }
    }

    /// Parses a charge type string returned by kernel sysfs or C++/Rust configs.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "Standard" => Some(Self::Standard),
            "Custom" => Some(Self::Custom),
            "Trickle" => Some(Self::Trickle),
            "Fast" => Some(Self::Fast),
            "Adaptive" => Some(Self::Adaptive),
            "LongLife" | "Long Life" => Some(Self::LongLife),
            "Bypass" => Some(Self::Bypass),
            _ => None,
        }
    }
}

/// Global and profile-level battery charging policy and threshold settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ChargingPolicy {
    /// Firmware-level charging profile descriptor (e.g. "balanced", "stationary", "high_capacity")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_profile: Option<String>,
    /// USB-C Power Delivery charging priority (e.g. "performance", "charge_battery")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_priority: Option<String>,
    /// Charge mode type (see [`ChargeType`]).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_charge_type"
    )]
    pub charge_type: Option<ChargeType>,
    /// Start charging below this battery percentage (0..=100)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_threshold"
    )]
    pub start_threshold: Option<u8>,
    /// Stop charging at this battery percentage (0..=100)
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_threshold"
    )]
    pub end_threshold: Option<u8>,
}

impl ChargingPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates charging thresholds against the SSOT bounds:
    /// - `start_threshold` must be in `CHARGE_START_THRESHOLD_MIN..=CHARGE_START_THRESHOLD_MAX` (`20..=95`).
    /// - `end_threshold` must be in `CHARGE_END_THRESHOLD_MIN..=CHARGE_END_THRESHOLD_MAX` (`20..=100`).
    /// - `start_threshold < end_threshold` when both are defined.
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate_charging_thresholds(self.start_threshold, self.end_threshold)
    }
}
