// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile, CPU/GPU/display/lid policies, peripheral device policies, and leases for `Schema v2`.

use super::fan::FanBinding;
use super::{validate_display_text, DevicePolicyId, FanPresetId, KeyboardPresetId, ProfileId};
use crate::profile::{NVIDIA_CTGP_OFFSET_MAX, NVIDIA_CTGP_OFFSET_MIN, NVIDIA_DYNAMIC_BOOST_MAX_W};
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
/// Minimum allowed CPU package power limit in Watts.
pub const CPU_POWER_LIMIT_MIN_W: u16 = 1;
/// Maximum allowed CPU package power limit in Watts.
pub const CPU_POWER_LIMIT_MAX_W: u16 = 500;
/// Minimum allowed CPU scaling frequency in kHz.
pub const CPU_FREQ_MIN_KHZ: u32 = 100_000;
/// Maximum allowed CPU scaling frequency in kHz.
pub const CPU_FREQ_MAX_KHZ: u32 = 10_000_000;
/// Maximum allowed logical CPU core count.
pub const CPU_MAX_CORES: usize = 4096;
/// Maximum length of a CPU governor or EPP policy token in bytes.
pub const CPU_POLICY_TOKEN_MAX_LEN: usize = 64;

fn validate_cpu_policy_token_v2(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if value.len() > CPU_POLICY_TOKEN_MAX_LEN {
        return Err(format!(
            "{field} exceeds max length of {CPU_POLICY_TOKEN_MAX_LEN} bytes"
        ));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "invalid {field} '{value}': must contain only ASCII alphanumeric, '_' or '-'"
        ));
    }
    Ok(())
}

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
        let (name, v, lo, hi) = match self {
            Self::IntelOffsetC(v) => (
                "Intel TCC offset",
                v,
                INTEL_TCC_OFFSET_MIN_C,
                INTEL_TCC_OFFSET_MAX_C,
            ),
            Self::AmdDirectC(v) => (
                "AMD TCC target",
                v,
                AMD_TCC_DIRECT_MIN_C,
                AMD_TCC_DIRECT_MAX_C,
            ),
        };
        if !(lo..=hi).contains(&v) {
            return Err(format!("{name} must be in {lo}..={hi}, got {v}"));
        }
        Ok(())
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
        for (label, limit) in [
            ("PL1", self.pl1_w),
            ("PL2", self.pl2_w),
            ("PL4", self.pl4_w),
        ] {
            if let Some(w) = limit {
                if !(CPU_POWER_LIMIT_MIN_W..=CPU_POWER_LIMIT_MAX_W).contains(&w) {
                    return Err(format!(
                        "{label} ({w} W) must be in {CPU_POWER_LIMIT_MIN_W}..={CPU_POWER_LIMIT_MAX_W}"
                    ));
                }
            }
        }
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
        if let (Some(pl1), Some(pl4)) = (self.pl1_w, self.pl4_w) {
            if pl1 > pl4 {
                return Err(format!("PL1 ({pl1} W) must not exceed PL4 ({pl4} W)"));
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
        if let Some(ref g) = self.governor {
            validate_cpu_policy_token_v2("cpu.governor", g)?;
        }
        if let Some(ref e) = self.epp {
            validate_cpu_policy_token_v2("cpu.epp", e)?;
        }
        if let Some(ref l) = self.power_limits_w {
            l.validate()?;
        }
        if let Some(min) = self.min_freq_khz {
            if !(CPU_FREQ_MIN_KHZ..=CPU_FREQ_MAX_KHZ).contains(&min) {
                return Err(format!(
                    "min_freq_khz ({min}) must be in {CPU_FREQ_MIN_KHZ}..={CPU_FREQ_MAX_KHZ}"
                ));
            }
        }
        if let Some(max) = self.max_freq_khz {
            if !(CPU_FREQ_MIN_KHZ..=CPU_FREQ_MAX_KHZ).contains(&max) {
                return Err(format!(
                    "max_freq_khz ({max}) must be in {CPU_FREQ_MIN_KHZ}..={CPU_FREQ_MAX_KHZ}"
                ));
            }
        }
        if matches!((self.min_freq_khz, self.max_freq_khz), (Some(a), Some(b)) if a > b) {
            return Err("min_freq_khz must not exceed max_freq_khz".to_string());
        }
        if let Some(ref cores) = self.enabled_cores {
            if cores.is_empty() {
                return Err("enabled_cores must not be empty when specified".to_string());
            }
            if cores.len() > CPU_MAX_CORES {
                return Err(format!(
                    "enabled_cores exceeds maximum supported {CPU_MAX_CORES} cores"
                ));
            }
            if !cores.contains(&0) {
                return Err("core 0 is mandatory and cannot be disabled".to_string());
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
            let o = i32::from(offset);
            if !(NVIDIA_CTGP_OFFSET_MIN..=NVIDIA_CTGP_OFFSET_MAX).contains(&o) {
                return Err(format!("gpu.ctgp_offset_w out of range: {offset}"));
            }
        }
        if self
            .dynamic_boost_w
            .is_some_and(|w| w > u16::from(NVIDIA_DYNAMIC_BOOST_MAX_W))
        {
            return Err(format!(
                "gpu.dynamic_boost_w must be in 0..={NVIDIA_DYNAMIC_BOOST_MAX_W}"
            ));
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
        if self.brightness_pct.is_some_and(|b| b > 100) {
            return Err("display.brightness_pct must be in 0..=100".to_string());
        }
        if self.refresh_rate_hz.is_some_and(|hz| {
            !(crate::profile::DISPLAY_REFRESH_RATE_MIN_HZ
                ..=crate::profile::DISPLAY_REFRESH_RATE_MAX_HZ)
                .contains(&hz)
        }) {
            return Err(format!(
                "display.refresh_rate_hz must be in {}..={}",
                crate::profile::DISPLAY_REFRESH_RATE_MIN_HZ,
                crate::profile::DISPLAY_REFRESH_RATE_MAX_HZ
            ));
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
        if let Some(ref id) = self.preset_id {
            validate_display_text("keyboard.preset_id", id.as_str(), 128, false)?;
        }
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
        let id = self.id.as_str();
        validate_display_text("profile id", id, 128, false)?;
        validate_display_text(&format!("profile '{id}' name"), &self.name, 128, false)?;
        if let Some(ref desc) = self.description {
            validate_display_text(&format!("profile '{id}' description"), desc, 512, true)?;
        }
        if let Some(ref dp) = self.device_policy_override {
            validate_display_text("profile device_policy_override", dp.as_str(), 128, false)?;
        }
        self.cpu.validate()?;
        self.gpu.validate()?;
        self.fan.validate()?;
        self.display.validate()?;
        self.keyboard.validate()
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

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || matches!(b, b'a'..=b'f')
}

fn is_valid_pci_bdf(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10) || is_lower_hex(*c))
}

impl DeviceMatchKey {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::PciBdf(s) => {
                validate_display_text("device PciBdf", s, 12, false)?;
                is_valid_pci_bdf(s)
                    .then_some(())
                    .ok_or_else(|| format!("invalid PCI BDF format '{s}'"))
            }
            Self::UsbVidPid { vid, pid } => {
                let is_hex4 = |v: &str| v.len() == 4 && v.bytes().all(is_lower_hex);
                if !is_hex4(vid) {
                    return Err(format!("invalid USB VID '{vid}'"));
                }
                if !is_hex4(pid) {
                    return Err(format!("invalid USB PID '{pid}'"));
                }
                Ok(())
            }
            Self::InterfaceName(s) => {
                validate_display_text("device InterfaceName", s, 15, false)?;
                if s == "." || s == ".." || s.starts_with('-') {
                    return Err(format!("invalid network interface name '{s}'"));
                }
                let ok = s
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c));
                ok.then_some(())
                    .ok_or_else(|| format!("invalid network interface name '{s}'"))
            }
            Self::UnitName(s) => {
                validate_display_text("device UnitName", s, 256, false)?;
                if s == "." || s == ".." || s.starts_with('-') {
                    return Err(format!("invalid systemd unit name '{s}'"));
                }
                let ok = s
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.@:".contains(&c));
                ok.then_some(())
                    .ok_or_else(|| format!("invalid systemd unit name '{s}'"))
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
        self.match_key.validate()?;
        let kind_matches = matches!(
            (self.kind, &self.match_key),
            (DeviceRuleKind::PciRuntimePm, DeviceMatchKey::PciBdf(_))
                | (
                    DeviceRuleKind::UsbAutosuspend,
                    DeviceMatchKey::UsbVidPid { .. }
                )
                | (
                    DeviceRuleKind::WifiPowersave,
                    DeviceMatchKey::InterfaceName(_)
                )
                | (DeviceRuleKind::ServiceState, DeviceMatchKey::UnitName(_))
        );
        if !kind_matches {
            return Err(format!(
                "device rule '{}' kind {:?} does not match key {:?}",
                self.id, self.kind, self.match_key
            ));
        }
        Ok(())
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

pub const MAX_DEVICE_RULES_PER_POLICY: usize = 128;

impl DevicePolicyV2 {
    pub fn validate(&self) -> Result<(), String> {
        validate_display_text("device policy id", self.id.as_str(), 128, false)?;
        validate_display_text(
            &format!("device policy '{}' name", self.id),
            &self.name,
            128,
            false,
        )?;
        if self.rules.len() > MAX_DEVICE_RULES_PER_POLICY {
            return Err(format!(
                "too many rules (max {MAX_DEVICE_RULES_PER_POLICY})"
            ));
        }
        let mut seen = BTreeSet::new();
        for rule in &self.rules {
            rule.validate()?;
            if !seen.insert(rule.id.as_str()) {
                return Err(format!("duplicate device rule id '{}'", rule.id));
            }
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
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    try_from = "super::raw_de::RawLeaseLifetime"
)]
pub enum LeaseLifetime {
    UntilReleased,
    TtlSeconds(u64),
    UntilPowerSlotChange,
}

impl LeaseLifetime {
    pub fn validate(self) -> Result<(), String> {
        if let Self::TtlSeconds(s) = self {
            if !(1..=86_400).contains(&s) {
                return Err(format!("lease ttl_s must be in 1..=86400, got {s}"));
            }
        }
        Ok(())
    }
}

/// Resource overridden by a [`LeaseV2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    try_from = "super::raw_de::RawLeaseTarget"
)]
pub enum LeaseTarget {
    Profile(ProfileId),
    FanBinding(FanBinding),
    DevicePolicy(DevicePolicyId),
}

impl LeaseTarget {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Profile(id) => validate_display_text("lease profile id", id.as_str(), 128, false),
            Self::DevicePolicy(id) => {
                validate_display_text("lease device policy id", id.as_str(), 128, false)
            }
            Self::FanBinding(binding) => binding.validate(),
        }
    }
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
        self.lifetime.validate()?;
        self.target.validate()
    }
}
