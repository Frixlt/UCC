// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::ValidationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_SUPPORTED_CORES: u32 = 4096;
const MAX_CPU_POLICY_TOKEN_LEN: usize = 64;
const TCC_MAX_TEMP_MIN_C: u8 = 80;
const TCC_MAX_TEMP_MAX_C: u8 = 105;

/// Validates an optional CPU sysfs policy token (`governor` or `energy_performance_preference`).
/// Empty string means unset (no override). Non-empty values must be ASCII alphanumeric plus
/// `_` or `-`, within `MAX_CPU_POLICY_TOKEN_LEN` bytes.
fn validate_cpu_policy_token(field: &str, value: &str) -> Result<(), ValidationError> {
    if value.is_empty() {
        return Ok(());
    }
    if value.len() > MAX_CPU_POLICY_TOKEN_LEN {
        return Err(ValidationError::Custom(format!(
            "{field} exceeds maximum length of {MAX_CPU_POLICY_TOKEN_LEN} characters"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ValidationError::Custom(format!(
            "invalid {field} '{value}': must contain only ASCII alphanumeric, '_' or '-'"
        )));
    }
    Ok(())
}

/// CPU frequency and power limit boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CpuLimits {
    /// Scaling minimum frequency in kHz
    pub min_freq_khz: Option<u32>,
    /// Scaling maximum frequency in kHz
    pub max_freq_khz: Option<u32>,
    /// Power limits (e.g. PL1, PL2, PL3) in Watts
    pub tdp_values_w: Vec<u32>,
    /// Number of active online logical cores
    pub online_cores: Option<u32>,
    /// Explicit list of enabled logical core IDs (0-indexed)
    pub enabled_cores: Option<Vec<u32>>,
}

impl CpuLimits {
    pub fn new() -> Self {
        Self::default()
    }

    /// Zero-allocation validation helper shared by `CpuLimits::validate` and `ProfileCpu::validate`.
    pub(crate) fn validate_parts(
        min_freq_khz: Option<u32>,
        max_freq_khz: Option<u32>,
        tdp_values_w: &[u32],
        online_cores: Option<u32>,
        enabled_cores: Option<&[u32]>,
    ) -> Result<(), ValidationError> {
        // Frequency limits validation
        if let (Some(min), Some(max)) = (min_freq_khz, max_freq_khz) {
            if min > max {
                return Err(ValidationError::InvalidFrequencyRange { min, max });
            }
        }
        if let Some(min) = min_freq_khz {
            if !(100_000..=10_000_000).contains(&min) {
                return Err(ValidationError::InvalidFrequency(min));
            }
        }
        if let Some(max) = max_freq_khz {
            if !(100_000..=10_000_000).contains(&max) {
                return Err(ValidationError::InvalidFrequency(max));
            }
        }

        // TDP limits validation
        for &tdp in tdp_values_w {
            if tdp == 0 || tdp > 500 {
                return Err(ValidationError::InvalidTdp(tdp));
            }
        }
        for i in 1..tdp_values_w.len() {
            if tdp_values_w[i] < tdp_values_w[i - 1] {
                return Err(ValidationError::NonMonotonicTdp {
                    index: i,
                    prev: tdp_values_w[i - 1],
                    curr: tdp_values_w[i],
                });
            }
        }

        // Online cores validation
        if let Some(online) = online_cores {
            if online == 0 {
                return Err(ValidationError::InvalidCoreSelection(
                    "online_cores must be > 0".to_string(),
                ));
            }
            if online > MAX_SUPPORTED_CORES {
                return Err(ValidationError::InvalidCoreSelection(format!(
                    "online_cores exceeds maximum supported {MAX_SUPPORTED_CORES} cores"
                )));
            }
        }

        // Enabled cores validation (matches test_cpu_selection.cpp baseline requirements)
        if let Some(cores) = enabled_cores {
            if cores.is_empty() {
                return Err(ValidationError::InvalidCoreSelection(
                    "enabled_cores must not be empty".to_string(),
                ));
            }
            if cores.len() > MAX_SUPPORTED_CORES as usize {
                return Err(ValidationError::InvalidCoreSelection(format!(
                    "enabled_cores exceeds maximum supported {MAX_SUPPORTED_CORES} cores"
                )));
            }
            let mut seen_low = [0u64; 8];
            let mut seen_high: Option<BTreeSet<u32>> = None;
            for &core in cores {
                if core > 1_048_575 {
                    return Err(ValidationError::InvalidCoreSelection(format!(
                        "core ID {} out of range",
                        core
                    )));
                }
                if core < 512 {
                    let word = (core / 64) as usize;
                    let mask = 1u64 << (core % 64);
                    if (seen_low[word] & mask) != 0 {
                        return Err(ValidationError::InvalidCoreSelection(format!(
                            "duplicate core ID {}",
                            core
                        )));
                    }
                    seen_low[word] |= mask;
                } else if !seen_high.get_or_insert_with(BTreeSet::new).insert(core) {
                    return Err(ValidationError::InvalidCoreSelection(format!(
                        "duplicate core ID {}",
                        core
                    )));
                }
            }
            if (seen_low[0] & 1) == 0 {
                return Err(ValidationError::InvalidCoreSelection(
                    "core 0 is mandatory and cannot be disabled".to_string(),
                ));
            }
        }

        Ok(())
    }

    /// Validates all CPU limits:
    /// - Frequency bounds: min <= max, within [100_000, 10_000_000] kHz.
    /// - TDP bounds: 1..=500 W, monotonic non-decreasing order (PL1 <= PL2 <= PL3).
    /// - Online cores: 1..=4096.
    /// - Enabled cores: non-empty, <= 4096 cores, must contain mandatory core 0, no duplicate IDs.
    pub fn validate(&self) -> Result<(), ValidationError> {
        Self::validate_parts(
            self.min_freq_khz,
            self.max_freq_khz,
            &self.tdp_values_w,
            self.online_cores,
            self.enabled_cores.as_deref(),
        )
    }
}

pub mod cpu_sentinel_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<i128>::deserialize(deserializer)?;
        match opt {
            None | Some(0) | Some(-1) => Ok(None),
            Some(v) if v < -1 => Err(serde::de::Error::custom(format!(
                "invalid CPU sentinel value {v} (expected 0, -1, or positive integer)"
            ))),
            Some(v) if v <= u32::MAX as i128 => Ok(Some(v as u32)),
            Some(_) => Err(serde::de::Error::custom(
                "CPU numeric value exceeds u32::MAX",
            )),
        }
    }

    pub fn serialize<S>(value: &Option<u32>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(v) => serializer.serialize_some(v),
            None => serializer.serialize_none(),
        }
    }
}

/// CPU settings as configured within a UCC system profile.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileCpu {
    pub online_cores: Option<u32>,
    pub enabled_cores: Option<Vec<u32>>,
    pub min_freq_khz: Option<u32>,
    pub max_freq_khz: Option<u32>,
    pub min_freq_sentinel: Option<i32>,
    pub max_freq_sentinel: Option<i32>,
    pub governor: String,
    pub energy_performance_preference: String,
    pub no_turbo: bool,
    pub hwp_dynamic_boost: bool,
    /// Optional CPU maximum temperature target (TCC) in °C (`80..=105`, `None` = do not change).
    pub max_temp_c: Option<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileCpuWire {
    #[serde(default, with = "cpu_sentinel_serde")]
    online_cores: Option<u32>,
    #[serde(default)]
    enabled_cores: Option<Vec<u32>>,
    #[serde(rename = "scalingMinFrequency", default)]
    scaling_min_frequency: Option<i64>,
    #[serde(rename = "scalingMaxFrequency", default)]
    scaling_max_frequency: Option<i64>,
    #[serde(default)]
    governor: Option<String>,
    #[serde(default, alias = "epp")]
    energy_performance_preference: Option<String>,
    #[serde(rename = "noTurbo", default)]
    no_turbo: Option<bool>,
    #[serde(rename = "hwpDynamicBoost", default)]
    hwp_dynamic_boost: Option<bool>,
    #[serde(rename = "maxTempC", default)]
    max_temp_c: Option<u8>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProfileCpuWireRef<'a> {
    #[serde(
        serialize_with = "cpu_sentinel_serde::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    online_cores: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled_cores: Option<&'a [u32]>,
    #[serde(
        rename = "scalingMinFrequency",
        skip_serializing_if = "Option::is_none"
    )]
    scaling_min_frequency: Option<i64>,
    #[serde(
        rename = "scalingMaxFrequency",
        skip_serializing_if = "Option::is_none"
    )]
    scaling_max_frequency: Option<i64>,
    governor: &'a str,
    energy_performance_preference: &'a str,
    #[serde(rename = "noTurbo")]
    no_turbo: bool,
    #[serde(rename = "hwpDynamicBoost")]
    hwp_dynamic_boost: bool,
    #[serde(rename = "maxTempC", skip_serializing_if = "Option::is_none")]
    max_temp_c: Option<u8>,
}

fn split_freq_value(raw: Option<i64>) -> Result<(Option<u32>, Option<i32>), &'static str> {
    match raw {
        None | Some(0) => Ok((None, None)),
        Some(-1) => Ok((None, Some(-1))),
        Some(-2) => Ok((None, Some(-2))),
        Some(v) if v < 0 => Err("CPU frequency sentinel must be -1 or -2"),
        Some(v) => {
            let khz = u32::try_from(v).map_err(|_| "CPU frequency exceeds u32::MAX")?;
            Ok((Some(khz), None))
        }
    }
}

impl<'de> Deserialize<'de> for ProfileCpu {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = ProfileCpuWire::deserialize(deserializer)?;
        let (min_freq_khz, min_freq_sentinel) =
            split_freq_value(wire.scaling_min_frequency).map_err(serde::de::Error::custom)?;
        let (max_freq_khz, max_freq_sentinel) =
            split_freq_value(wire.scaling_max_frequency).map_err(serde::de::Error::custom)?;
        Ok(Self {
            online_cores: wire.online_cores,
            enabled_cores: wire.enabled_cores,
            min_freq_khz,
            max_freq_khz,
            min_freq_sentinel,
            max_freq_sentinel,
            governor: wire.governor.unwrap_or_default(),
            energy_performance_preference: wire.energy_performance_preference.unwrap_or_default(),
            no_turbo: wire.no_turbo.unwrap_or_default(),
            hwp_dynamic_boost: wire.hwp_dynamic_boost.unwrap_or_default(),
            max_temp_c: wire.max_temp_c,
        })
    }
}

impl Serialize for ProfileCpu {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = ProfileCpuWireRef {
            online_cores: self.online_cores,
            enabled_cores: self.enabled_cores.as_deref(),
            scaling_min_frequency: self
                .min_freq_khz
                .map(i64::from)
                .or_else(|| self.min_freq_sentinel.map(i64::from)),
            scaling_max_frequency: self
                .max_freq_khz
                .map(i64::from)
                .or_else(|| self.max_freq_sentinel.map(i64::from)),
            governor: &self.governor,
            energy_performance_preference: &self.energy_performance_preference,
            no_turbo: self.no_turbo,
            hwp_dynamic_boost: self.hwp_dynamic_boost,
            max_temp_c: self.max_temp_c,
        };
        wire.serialize(serializer)
    }
}

impl ProfileCpu {
    pub fn to_limits(&self, tdp_values: &[u32]) -> CpuLimits {
        CpuLimits {
            min_freq_khz: self.min_freq_khz,
            max_freq_khz: self.max_freq_khz,
            tdp_values_w: tdp_values.to_vec(),
            online_cores: self.online_cores,
            enabled_cores: self.enabled_cores.clone(),
        }
    }

    pub fn validate(&self, tdp_values: &[u32]) -> Result<(), ValidationError> {
        if self.min_freq_khz.is_some() && self.min_freq_sentinel.is_some() {
            return Err(ValidationError::Custom(
                "scalingMinFrequency cannot set both concrete frequency and sentinel".to_string(),
            ));
        }
        if self.max_freq_khz.is_some() && self.max_freq_sentinel.is_some() {
            return Err(ValidationError::Custom(
                "scalingMaxFrequency cannot set both concrete frequency and sentinel".to_string(),
            ));
        }
        CpuLimits::validate_parts(
            self.min_freq_khz,
            self.max_freq_khz,
            tdp_values,
            self.online_cores,
            self.enabled_cores.as_deref(),
        )?;
        for (field, sentinel) in [
            ("scalingMinFrequency", self.min_freq_sentinel),
            ("scalingMaxFrequency", self.max_freq_sentinel),
        ] {
            if let Some(s) = sentinel {
                if !matches!(s, -1 | -2) {
                    return Err(ValidationError::Custom(format!(
                        "{field} sentinel {s} is invalid (must be -1 or -2)"
                    )));
                }
            }
        }
        validate_cpu_policy_token("governor", &self.governor)?;
        validate_cpu_policy_token(
            "energy_performance_preference",
            &self.energy_performance_preference,
        )?;
        if let Some(max_temp) = self.max_temp_c {
            if !(TCC_MAX_TEMP_MIN_C..=TCC_MAX_TEMP_MAX_C).contains(&max_temp) {
                return Err(ValidationError::Custom(format!(
                    "maxTempC {max_temp} out of range (must be {TCC_MAX_TEMP_MIN_C}..={TCC_MAX_TEMP_MAX_C})"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_cpu_rejects_simultaneous_freq_and_sentinel() {
        let min_both = ProfileCpu {
            min_freq_khz: Some(800_000),
            min_freq_sentinel: Some(-1),
            ..Default::default()
        };
        assert!(min_both.validate(&[]).is_err());

        let max_both = ProfileCpu {
            max_freq_khz: Some(3_200_000),
            max_freq_sentinel: Some(-2),
            ..Default::default()
        };
        assert!(max_both.validate(&[]).is_err());
    }
}
