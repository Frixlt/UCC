// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile, CPU/GPU/display/lid policies, peripheral device policies, and leases for `Schema v2`.

use super::fan::FanBinding;
use super::{validate_display_text, DevicePolicyId, FanPresetId, KeyboardPresetId, ProfileId};
use crate::profile::{NVIDIA_CTGP_OFFSET_MAX, NVIDIA_CTGP_OFFSET_MIN};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Minimum allowed Intel TCC temperature offset in degrees Celsius.
pub const INTEL_TCC_OFFSET_MIN_C: u8 = 0;
/// Maximum allowed Intel TCC temperature offset in degrees Celsius.
pub const INTEL_TCC_OFFSET_MAX_C: u8 = 40;
/// Minimum allowed AMD direct TCC target temperature in degrees Celsius.
pub const AMD_TCC_DIRECT_MIN_C: u8 = 80;
/// Maximum allowed AMD direct TCC target temperature in degrees Celsius.
pub const AMD_TCC_DIRECT_MAX_C: u8 = 120;

/// Platform-specific Thermal Control Circuit target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    try_from = "super::raw_de::RawTccTargetV2"
)]
pub enum TccTargetV2 {
    /// Intel offset subtracted from TjMax (`0..=40 °C`).
    IntelOffsetC(u8),
    /// AMD direct target temperature (`80..=120 °C`).
    AmdDirectC(u8),
}

impl TccTargetV2 {
    pub fn validate(self) -> Result<(), String> {
        match self {
            Self::IntelOffsetC(v)
                if (INTEL_TCC_OFFSET_MIN_C..=INTEL_TCC_OFFSET_MAX_C).contains(&v) =>
            {
                Ok(())
            }
            Self::IntelOffsetC(v) => Err(format!(
                "Intel TCC offset must be in {INTEL_TCC_OFFSET_MIN_C}..={INTEL_TCC_OFFSET_MAX_C}, got {v}"
            )),
            Self::AmdDirectC(v) if (AMD_TCC_DIRECT_MIN_C..=AMD_TCC_DIRECT_MAX_C).contains(&v) => {
                Ok(())
            }
            Self::AmdDirectC(v) => Err(format!(
                "AMD TCC target must be in {AMD_TCC_DIRECT_MIN_C}..={AMD_TCC_DIRECT_MAX_C}, got {v}"
            )),
        }
    }
}

/// CPU package power limits in Watts (`PL1` / `PL2` / `PL4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(try_from = "super::raw_de::RawCpuPowerLimitsW")]
pub struct CpuPowerLimitsW {
    #[serde(default)]
    pub pl1_w: Option<u16>,
    #[serde(default)]
    pub pl2_w: Option<u16>,
    #[serde(default)]
    pub pl4_w: Option<u16>,
}

impl CpuPowerLimitsW {
    pub fn validate(&self) -> Result<(), String> {
        if let (Some(pl1), Some(pl2)) = (self.pl1_w, self.pl2_w) {
            if pl1 > pl2 {
                return Err(format!("PL1 ({pl1} W) must not exceed PL2 ({pl2} W)"));
            }
        }
        if let (Some(pl2), Some(pl4)) = (self.pl2_w, self.pl4_w) {
            if pl2 > pl4 {
                return Err(format!("PL2 ({pl2} W) must not exceed PL4 ({pl4} W)"));
            }
        }
        Ok(())
    }
}

/// Complete CPU policy stored exclusively in [`ProfileV2::cpu`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(try_from = "super::raw_de::RawCpuPolicyV2")]
pub struct CpuPolicyV2 {
    #[serde(default)]
    pub factory_turbo_0x1a: bool,
    #[serde(default)]
    pub power_limits_w: Option<CpuPowerLimitsW>,
    #[serde(default)]
    pub governor: Option<String>,
    #[serde(default)]
    pub epp: Option<String>,
    #[serde(default)]
    pub turbo_enabled: Option<bool>,
    #[serde(default)]
    pub hwp_dynamic_boost: Option<bool>,
    #[serde(default)]
    pub min_freq_khz: Option<u32>,
    #[serde(default)]
    pub max_freq_khz: Option<u32>,
    #[serde(default)]
    pub enabled_cores: Option<BTreeSet<u16>>,
    #[serde(default)]
    pub tcc: Option<TccTargetV2>,
}

impl CpuPolicyV2 {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref gov) = self.governor {
            validate_display_text("cpu.governor", gov, 64, false)?;
        }
        if let Some(ref epp) = self.epp {
            validate_display_text("cpu.epp", epp, 64, false)?;
        }
        if let Some(ref limits) = self.power_limits_w {
            limits.validate()?;
        }
        if let (Some(min_f), Some(max_f)) = (self.min_freq_khz, self.max_freq_khz) {
            if min_f > max_f {
                return Err(format!(
                    "min_freq_khz ({min_f}) must not exceed max_freq_khz ({max_f})"
                ));
            }
        }
        if let Some(ref cores) = self.enabled_cores {
            if cores.is_empty() {
                return Err("enabled_cores must not be empty when specified".to_string());
            }
        }
        if let Some(tcc) = self.tcc {
            tcc.validate()?;
        }
        Ok(())
    }
}

/// Discrete GPU power policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(try_from = "super::raw_de::RawGpuPolicyV2")]
pub struct GpuPolicyV2 {
    #[serde(default)]
    pub ctgp_offset_w: Option<i16>,
    #[serde(default)]
    pub dynamic_boost_w: Option<u16>,
}

impl GpuPolicyV2 {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(offset) = self.ctgp_offset_w {
            let offset_i32 = i32::from(offset);
            if !(NVIDIA_CTGP_OFFSET_MIN..=NVIDIA_CTGP_OFFSET_MAX).contains(&offset_i32) {
                return Err(format!(
                    "gpu.ctgp_offset_w must be in {NVIDIA_CTGP_OFFSET_MIN}..={NVIDIA_CTGP_OFFSET_MAX}, got {offset}"
                ));
            }
        }
        Ok(())
    }
}

/// Internal display policy associated with a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(try_from = "super::raw_de::RawDisplayPolicyV2")]
pub struct DisplayPolicyV2 {
    #[serde(default)]
    pub brightness_pct: Option<u8>,
    #[serde(default)]
    pub refresh_rate_hz: Option<u16>,
}

impl DisplayPolicyV2 {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(b) = self.brightness_pct {
            if b > 100 {
                return Err(format!(
                    "display.brightness_pct must be in 0..=100, got {b}"
                ));
            }
        }
        Ok(())
    }
}

/// Action to take when the laptop lid is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LidCloseAction {
    #[default]
    Default,
    Sleep,
    Hibernate,
    PowerOff,
    DoNothing,
}

/// Lid-close behavior policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct LidPolicyV2 {
    #[serde(default)]
    pub action: Option<LidCloseAction>,
    #[serde(default)]
    pub turn_off_rgb_on_close: bool,
    #[serde(default)]
    pub turn_off_wc_on_close: bool,
}

/// Profile-level keyboard lighting reference.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(try_from = "super::raw_de::RawProfileKeyboardV2")]
pub struct ProfileKeyboardV2 {
    #[serde(default)]
    pub preset_id: Option<KeyboardPresetId>,
    #[serde(default)]
    pub brightness_pct: Option<u8>,
}

impl ProfileKeyboardV2 {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(b) = self.brightness_pct {
            if b > 100 {
                return Err(format!(
                    "keyboard.brightness_pct must be in 0..=100, got {b}"
                ));
            }
        }
        Ok(())
    }
}

/// Canonical `Schema v2` performance/power profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawProfileV2")]
pub struct ProfileV2 {
    pub id: ProfileId,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub cpu: CpuPolicyV2,
    #[serde(default)]
    pub gpu: GpuPolicyV2,
    pub fan: FanBinding,
    #[serde(default)]
    pub display: DisplayPolicyV2,
    #[serde(default)]
    pub lid: LidPolicyV2,
    #[serde(default)]
    pub keyboard: ProfileKeyboardV2,
    #[serde(default)]
    pub webcam_enabled: Option<bool>,
    #[serde(default)]
    pub device_policy_override: Option<DevicePolicyId>,
}

impl ProfileV2 {
    pub fn default_builtin(
        id: ProfileId,
        name: impl Into<String>,
        fan_preset: FanPresetId,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            description: None,
            builtin: true,
            cpu: CpuPolicyV2::default(),
            gpu: GpuPolicyV2::default(),
            fan: FanBinding::Preset(fan_preset),
            display: DisplayPolicyV2::default(),
            lid: LidPolicyV2::default(),
            keyboard: ProfileKeyboardV2::default(),
            webcam_enabled: None,
            device_policy_override: None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_display_text("profile id", self.id.as_str(), 128, false)?;
        validate_display_text(
            &format!("profile '{}' name", self.id),
            &self.name,
            128,
            false,
        )?;
        if let Some(ref desc) = self.description {
            validate_display_text(
                &format!("profile '{}' description", self.id),
                desc,
                512,
                true,
            )?;
        }
        self.cpu.validate()?;
        self.gpu.validate()?;
        self.fan.validate()?;
        self.display.validate()?;
        self.keyboard.validate()?;
        Ok(())
    }
}

/// Supported peripheral power-management rule categories (zero CPU fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRuleKind {
    PciRuntimePm,
    UsbAutosuspend,
    WifiPowersave,
    ServiceState,
}

/// Stable device selector key for a [`DeviceRuleV2`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    try_from = "super::raw_de::RawDeviceMatchKey"
)]
pub enum DeviceMatchKey {
    PciBdf(String),
    UsbVidPid { vid: String, pid: String },
    InterfaceName(String),
    UnitName(String),
}

fn is_valid_pci_bdf(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_hexdigit())
}

impl DeviceMatchKey {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::PciBdf(s) => {
                validate_display_text("device PciBdf", s, 12, false)?;
                if !is_valid_pci_bdf(s) {
                    return Err(format!("invalid PCI BDF format '{s}'"));
                }
                Ok(())
            }
            Self::UsbVidPid { vid, pid } => {
                if vid.len() != 4 || !vid.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(format!("invalid USB VID '{vid}'"));
                }
                if pid.len() != 4 || !pid.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err(format!("invalid USB PID '{pid}'"));
                }
                Ok(())
            }
            Self::InterfaceName(s) => {
                validate_display_text("device InterfaceName", s, 15, false)?;
                if !s
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
                {
                    return Err(format!("invalid network interface name '{s}'"));
                }
                Ok(())
            }
            Self::UnitName(s) => {
                validate_display_text("device UnitName", s, 256, false)?;
                if !s.bytes().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'@' | b':')
                }) {
                    return Err(format!("invalid systemd unit name '{s}'"));
                }
                Ok(())
            }
        }
    }
}

/// Single peripheral power-management rule inside a [`DevicePolicyV2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawDeviceRuleV2")]
pub struct DeviceRuleV2 {
    pub id: String,
    pub kind: DeviceRuleKind,
    pub match_key: DeviceMatchKey,
    pub enabled: bool,
    #[serde(default)]
    pub description: Option<String>,
}

impl DeviceRuleV2 {
    pub fn validate(&self) -> Result<(), String> {
        validate_display_text("device rule id", &self.id, 128, false)?;
        if let Some(ref desc) = self.description {
            validate_display_text("device rule description", desc, 512, true)?;
        }
        self.match_key.validate()
    }
}

/// Catalog entry for PCI/USB/Wi-Fi/service power rules (strictly no CPU fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawDevicePolicyV2")]
pub struct DevicePolicyV2 {
    pub id: DevicePolicyId,
    pub name: String,
    #[serde(default)]
    pub rules: Vec<DeviceRuleV2>,
}

impl DevicePolicyV2 {
    pub fn validate(&self) -> Result<(), String> {
        validate_display_text("device policy id", self.id.as_str(), 128, false)?;
        validate_display_text(
            &format!("device policy '{}' name", self.id),
            &self.name,
            128,
            false,
        )?;
        for rule in &self.rules {
            rule.validate()?;
        }
        Ok(())
    }
}

/// Arbitration priority for [`LeaseV2`] (higher wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum LeasePriority {
    Automation = 10,
    AppRequest = 20,
    UserTemporary = 30,
    UiPreview = 40,
    ThermalSafety = 100,
}

/// Lifetime semantics for a temporary override lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum LeaseLifetime {
    UntilReleased,
    TtlSeconds(u64),
    UntilPowerSlotChange,
}

/// Resource overridden by a [`LeaseV2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum LeaseTarget {
    Profile(ProfileId),
    FanBinding(FanBinding),
    DevicePolicy(DevicePolicyId),
}

/// Unified temporary override lease replacing legacy ad-hoc temp fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "super::raw_de::RawLeaseV2")]
pub struct LeaseV2 {
    pub lease_id: String,
    pub owner: String,
    pub priority: LeasePriority,
    pub lifetime: LeaseLifetime,
    pub target: LeaseTarget,
    #[serde(default)]
    pub reason: Option<String>,
}

impl LeaseV2 {
    pub fn validate(&self) -> Result<(), String> {
        validate_display_text("lease_id", &self.lease_id, 128, false)?;
        validate_display_text("lease owner", &self.owner, 128, false)?;
        if let Some(ref reason) = self.reason {
            validate_display_text("lease reason", reason, 512, true)?;
        }
        if let LeaseTarget::FanBinding(ref binding) = self.target {
            binding.validate()?;
        }
        Ok(())
    }
}
