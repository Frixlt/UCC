// SPDX-License-Identifier: GPL-3.0-or-later
//! Raw serde helper structs that enforce `validate()` during `Deserialize`.

use super::*;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawLightbarBatteryStateV2 {
    enabled: bool,
    red: u8,
    green: u8,
    blue: u8,
}

impl TryFrom<RawLightbarBatteryStateV2> for LightbarBatteryStateV2 {
    type Error = String;
    fn try_from(r: RawLightbarBatteryStateV2) -> Result<Self, Self::Error> {
        let s = Self {
            enabled: r.enabled,
            red: r.red,
            green: r.green,
            blue: r.blue,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawChargingConfigV2 {
    #[serde(default)]
    start_threshold_pct: Option<u8>,
    #[serde(default)]
    end_threshold_pct: Option<u8>,
    #[serde(default)]
    charge_type: Option<ChargeType>,
    #[serde(default)]
    type_c_power_priority: Option<TypeCPowerPriority>,
    #[serde(default)]
    storage_drain_default_target_pct: Option<u8>,
}

impl TryFrom<RawChargingConfigV2> for ChargingConfigV2 {
    type Error = String;
    fn try_from(r: RawChargingConfigV2) -> Result<Self, Self::Error> {
        let s = Self {
            start_threshold_pct: r.start_threshold_pct,
            end_threshold_pct: r.end_threshold_pct,
            charge_type: r.charge_type,
            type_c_power_priority: r.type_c_power_priority,
            storage_drain_default_target_pct: r.storage_drain_default_target_pct,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawFanPresetV2 {
    id: FanPresetId,
    name: String,
    #[serde(default)]
    builtin: bool,
    curves: FanCurvesV2,
}

impl TryFrom<RawFanPresetV2> for FanPresetV2 {
    type Error = String;
    fn try_from(r: RawFanPresetV2) -> Result<Self, Self::Error> {
        let s = Self {
            id: r.id,
            name: r.name,
            builtin: r.builtin,
            curves: r.curves,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(super) enum RawFanBinding {
    Preset(FanPresetId),
    Inline(FanCurvesV2),
}

impl TryFrom<RawFanBinding> for FanBinding {
    type Error = String;
    fn try_from(r: RawFanBinding) -> Result<Self, Self::Error> {
        let s = match r {
            RawFanBinding::Preset(id) => Self::Preset(id),
            RawFanBinding::Inline(curves) => Self::Inline(curves),
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawHardwareConfigV2 {
    #[serde(default)]
    ac_auto_boot: Option<bool>,
    #[serde(default)]
    touchpad_enabled: Option<bool>,
    #[serde(default)]
    fn_lock: Option<bool>,
    #[serde(default)]
    win_lock: Option<bool>,
    #[serde(default)]
    usb_sleep_charging: Option<bool>,
    #[serde(default = "default_lightbar_power_limit")]
    lightbar_power_limit_pct: u8,
    #[serde(default)]
    lightbar_battery: Option<LightbarBatteryStateV2>,
    #[serde(default = "default_true")]
    ec_handshake_enabled: bool,
    #[serde(default = "default_true")]
    reapply_volatile_ec_on_resume: bool,
}

impl TryFrom<RawHardwareConfigV2> for HardwareConfigV2 {
    type Error = String;
    fn try_from(r: RawHardwareConfigV2) -> Result<Self, Self::Error> {
        let s = Self {
            ac_auto_boot: r.ac_auto_boot,
            touchpad_enabled: r.touchpad_enabled,
            fn_lock: r.fn_lock,
            win_lock: r.win_lock,
            usb_sleep_charging: r.usb_sleep_charging,
            lightbar_power_limit_pct: r.lightbar_power_limit_pct,
            lightbar_battery: r.lightbar_battery,
            ec_handshake_enabled: r.ec_handshake_enabled,
            reapply_volatile_ec_on_resume: r.reapply_volatile_ec_on_resume,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawConfigV2 {
    schema_version: u32,
    #[serde(default)]
    profiles: BTreeMap<ProfileId, ProfileV2>,
    #[serde(default)]
    fan_presets: BTreeMap<FanPresetId, FanPresetV2>,
    #[serde(default)]
    power_routing: PowerRoutingV2,
    #[serde(default)]
    device_policies: BTreeMap<DevicePolicyId, DevicePolicyV2>,
    #[serde(default)]
    charging: ChargingConfigV2,
    #[serde(default)]
    hardware: HardwareConfigV2,
    #[serde(default)]
    hotkeys: HotkeyConfigV2,
    #[serde(default)]
    ui: UiPreferencesV2,
}

impl TryFrom<RawConfigV2> for ConfigV2 {
    type Error = String;
    fn try_from(r: RawConfigV2) -> Result<Self, Self::Error> {
        let s = Self {
            schema_version: r.schema_version,
            profiles: r.profiles,
            fan_presets: r.fan_presets,
            power_routing: r.power_routing,
            device_policies: r.device_policies,
            charging: r.charging,
            hardware: r.hardware,
            hotkeys: r.hotkeys,
            ui: r.ui,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawFanCurvesV2 {
    #[serde(default)]
    sync_cpu_gpu: bool,
    cpu: EcFanCurve16,
    gpu: EcFanCurve16,
    #[serde(default)]
    wc_fan: Option<SoftwareFanCurve>,
    #[serde(default)]
    wc_pump: Option<SoftwarePumpCurve>,
    #[serde(default)]
    wc_auto_control: bool,
    #[serde(default)]
    manual_speed_pct: Option<u8>,
    #[serde(default)]
    fan_switch_speed: Option<FanSwitchSpeedV2>,
}

impl TryFrom<RawFanCurvesV2> for FanCurvesV2 {
    type Error = String;
    fn try_from(r: RawFanCurvesV2) -> Result<Self, Self::Error> {
        let s = Self {
            sync_cpu_gpu: r.sync_cpu_gpu,
            cpu: r.cpu,
            gpu: r.gpu,
            wc_fan: r.wc_fan,
            wc_pump: r.wc_pump,
            wc_auto_control: r.wc_auto_control,
            manual_speed_pct: r.manual_speed_pct,
            fan_switch_speed: r.fan_switch_speed,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(super) enum RawTccTargetV2 {
    IntelOffsetC(u8),
    AmdDirectC(u8),
}

impl TryFrom<RawTccTargetV2> for TccTargetV2 {
    type Error = String;
    fn try_from(r: RawTccTargetV2) -> Result<Self, Self::Error> {
        let s = match r {
            RawTccTargetV2::IntelOffsetC(v) => Self::IntelOffsetC(v),
            RawTccTargetV2::AmdDirectC(v) => Self::AmdDirectC(v),
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawCpuPowerLimitsW {
    #[serde(default)]
    pl1_w: Option<u16>,
    #[serde(default)]
    pl2_w: Option<u16>,
    #[serde(default)]
    pl4_w: Option<u16>,
}

impl TryFrom<RawCpuPowerLimitsW> for CpuPowerLimitsW {
    type Error = String;
    fn try_from(r: RawCpuPowerLimitsW) -> Result<Self, Self::Error> {
        let s = Self {
            pl1_w: r.pl1_w,
            pl2_w: r.pl2_w,
            pl4_w: r.pl4_w,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawCpuPolicyV2 {
    #[serde(default)]
    factory_turbo_0x1a: bool,
    #[serde(default)]
    power_limits_w: Option<CpuPowerLimitsW>,
    #[serde(default)]
    governor: Option<String>,
    #[serde(default)]
    epp: Option<String>,
    #[serde(default)]
    turbo_enabled: Option<bool>,
    #[serde(default)]
    hwp_dynamic_boost: Option<bool>,
    #[serde(default)]
    min_freq_khz: Option<u32>,
    #[serde(default)]
    max_freq_khz: Option<u32>,
    #[serde(default)]
    enabled_cores: Option<BTreeSet<u16>>,
    #[serde(default)]
    tcc: Option<TccTargetV2>,
}

impl TryFrom<RawCpuPolicyV2> for CpuPolicyV2 {
    type Error = String;
    fn try_from(r: RawCpuPolicyV2) -> Result<Self, Self::Error> {
        let s = Self {
            factory_turbo_0x1a: r.factory_turbo_0x1a,
            power_limits_w: r.power_limits_w,
            governor: r.governor,
            epp: r.epp,
            turbo_enabled: r.turbo_enabled,
            hwp_dynamic_boost: r.hwp_dynamic_boost,
            min_freq_khz: r.min_freq_khz,
            max_freq_khz: r.max_freq_khz,
            enabled_cores: r.enabled_cores,
            tcc: r.tcc,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawGpuPolicyV2 {
    #[serde(default)]
    ctgp_offset_w: Option<i16>,
    #[serde(default)]
    dynamic_boost_w: Option<u16>,
}

impl TryFrom<RawGpuPolicyV2> for GpuPolicyV2 {
    type Error = String;
    fn try_from(r: RawGpuPolicyV2) -> Result<Self, Self::Error> {
        let s = Self {
            ctgp_offset_w: r.ctgp_offset_w,
            dynamic_boost_w: r.dynamic_boost_w,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawDisplayPolicyV2 {
    #[serde(default)]
    brightness_pct: Option<u8>,
    #[serde(default)]
    refresh_rate_hz: Option<u16>,
}

impl TryFrom<RawDisplayPolicyV2> for DisplayPolicyV2 {
    type Error = String;
    fn try_from(r: RawDisplayPolicyV2) -> Result<Self, Self::Error> {
        let s = Self {
            brightness_pct: r.brightness_pct,
            refresh_rate_hz: r.refresh_rate_hz,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawProfileKeyboardV2 {
    #[serde(default)]
    preset_id: Option<KeyboardPresetId>,
    #[serde(default)]
    brightness_pct: Option<u8>,
}

impl TryFrom<RawProfileKeyboardV2> for ProfileKeyboardV2 {
    type Error = String;
    fn try_from(r: RawProfileKeyboardV2) -> Result<Self, Self::Error> {
        let s = Self {
            preset_id: r.preset_id,
            brightness_pct: r.brightness_pct,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawProfileV2 {
    id: ProfileId,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    builtin: bool,
    #[serde(default)]
    cpu: CpuPolicyV2,
    #[serde(default)]
    gpu: GpuPolicyV2,
    fan: FanBinding,
    #[serde(default)]
    display: DisplayPolicyV2,
    #[serde(default)]
    lid: LidPolicyV2,
    #[serde(default)]
    keyboard: ProfileKeyboardV2,
    #[serde(default)]
    webcam_enabled: Option<bool>,
    #[serde(default)]
    device_policy_override: Option<DevicePolicyId>,
}

impl TryFrom<RawProfileV2> for ProfileV2 {
    type Error = String;
    fn try_from(r: RawProfileV2) -> Result<Self, Self::Error> {
        let s = Self {
            id: r.id,
            name: r.name,
            description: r.description,
            builtin: r.builtin,
            cpu: r.cpu,
            gpu: r.gpu,
            fan: r.fan,
            display: r.display,
            lid: r.lid,
            keyboard: r.keyboard,
            webcam_enabled: r.webcam_enabled,
            device_policy_override: r.device_policy_override,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(super) enum RawDeviceMatchKey {
    PciBdf(String),
    UsbVidPid { vid: String, pid: String },
    InterfaceName(String),
    UnitName(String),
}

impl TryFrom<RawDeviceMatchKey> for DeviceMatchKey {
    type Error = String;
    fn try_from(r: RawDeviceMatchKey) -> Result<Self, Self::Error> {
        let s = match r {
            RawDeviceMatchKey::PciBdf(v) => Self::PciBdf(v),
            RawDeviceMatchKey::UsbVidPid { vid, pid } => Self::UsbVidPid { vid, pid },
            RawDeviceMatchKey::InterfaceName(v) => Self::InterfaceName(v),
            RawDeviceMatchKey::UnitName(v) => Self::UnitName(v),
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawDeviceRuleV2 {
    id: String,
    kind: DeviceRuleKind,
    match_key: DeviceMatchKey,
    enabled: bool,
    #[serde(default)]
    description: Option<String>,
}

impl TryFrom<RawDeviceRuleV2> for DeviceRuleV2 {
    type Error = String;
    fn try_from(r: RawDeviceRuleV2) -> Result<Self, Self::Error> {
        let s = Self {
            id: r.id,
            kind: r.kind,
            match_key: r.match_key,
            enabled: r.enabled,
            description: r.description,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawDevicePolicyV2 {
    id: DevicePolicyId,
    name: String,
    #[serde(default)]
    rules: Vec<DeviceRuleV2>,
}

impl TryFrom<RawDevicePolicyV2> for DevicePolicyV2 {
    type Error = String;
    fn try_from(r: RawDevicePolicyV2) -> Result<Self, Self::Error> {
        let s = Self {
            id: r.id,
            name: r.name,
            rules: r.rules,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(super) enum RawLeaseLifetime {
    UntilReleased,
    TtlSeconds(u64),
    UntilPowerSlotChange,
}

impl TryFrom<RawLeaseLifetime> for LeaseLifetime {
    type Error = String;
    fn try_from(r: RawLeaseLifetime) -> Result<Self, Self::Error> {
        let s = match r {
            RawLeaseLifetime::UntilReleased => Self::UntilReleased,
            RawLeaseLifetime::TtlSeconds(v) => Self::TtlSeconds(v),
            RawLeaseLifetime::UntilPowerSlotChange => Self::UntilPowerSlotChange,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(super) enum RawLeaseTarget {
    Profile(ProfileId),
    FanBinding(FanBinding),
    DevicePolicy(DevicePolicyId),
}

impl TryFrom<RawLeaseTarget> for LeaseTarget {
    type Error = String;
    fn try_from(r: RawLeaseTarget) -> Result<Self, Self::Error> {
        let s = match r {
            RawLeaseTarget::Profile(id) => Self::Profile(id),
            RawLeaseTarget::FanBinding(binding) => Self::FanBinding(binding),
            RawLeaseTarget::DevicePolicy(id) => Self::DevicePolicy(id),
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawLeaseV2 {
    lease_id: String,
    owner: String,
    priority: LeasePriority,
    lifetime: LeaseLifetime,
    target: LeaseTarget,
    #[serde(default)]
    reason: Option<String>,
}

impl TryFrom<RawLeaseV2> for LeaseV2 {
    type Error = String;
    fn try_from(r: RawLeaseV2) -> Result<Self, Self::Error> {
        let s = Self {
            lease_id: r.lease_id,
            owner: r.owner,
            priority: r.priority,
            lifetime: r.lifetime,
            target: r.target,
            reason: r.reason,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawStateSnapshotV2Dto {
    schema_version: u32,
    revision: u64,
    active_profile_id: ProfileId,
    effective_power_slot: PowerSlot,
    profiles: BTreeMap<ProfileId, ProfileV2>,
    state_map: BTreeMap<PowerSlot, ProfileId>,
    fan_presets: BTreeMap<FanPresetId, FanPresetV2>,
    #[serde(default)]
    leases: Vec<LeaseV2>,
    #[serde(default)]
    ec_features: EcFeaturesStatusDto,
    #[serde(default)]
    ec_telemetry: EcExtendedTelemetryDto,
    #[serde(default)]
    capabilities: Vec<String>,
}

impl TryFrom<RawStateSnapshotV2Dto> for StateSnapshotV2Dto {
    type Error = String;
    fn try_from(r: RawStateSnapshotV2Dto) -> Result<Self, Self::Error> {
        let s = Self {
            schema_version: r.schema_version,
            revision: r.revision,
            active_profile_id: r.active_profile_id,
            effective_power_slot: r.effective_power_slot,
            profiles: r.profiles,
            state_map: r.state_map,
            fan_presets: r.fan_presets,
            leases: r.leases,
            ec_features: r.ec_features,
            ec_telemetry: r.ec_telemetry,
            capabilities: r.capabilities,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawConfigPatchV2Dto {
    #[serde(default)]
    expected_revision: Option<u64>,
    #[serde(default)]
    power_routing: Option<PowerRoutingV2>,
    #[serde(default)]
    charging: Option<ChargingConfigV2>,
    #[serde(default)]
    hardware: Option<HardwareConfigV2>,
    #[serde(default)]
    hotkeys: Option<HotkeyConfigV2>,
    #[serde(default)]
    ui: Option<UiPreferencesV2>,
    #[serde(default)]
    upsert_profiles: Vec<ProfileV2>,
    #[serde(default)]
    delete_profiles: Vec<ProfileId>,
    #[serde(default)]
    upsert_fan_presets: Vec<FanPresetV2>,
    #[serde(default)]
    delete_fan_presets: Vec<FanPresetId>,
}

impl TryFrom<RawConfigPatchV2Dto> for ConfigPatchV2Dto {
    type Error = String;
    fn try_from(r: RawConfigPatchV2Dto) -> Result<Self, Self::Error> {
        let s = Self {
            expected_revision: r.expected_revision,
            power_routing: r.power_routing,
            charging: r.charging,
            hardware: r.hardware,
            hotkeys: r.hotkeys,
            ui: r.ui,
            upsert_profiles: r.upsert_profiles,
            delete_profiles: r.delete_profiles,
            upsert_fan_presets: r.upsert_fan_presets,
            delete_fan_presets: r.delete_fan_presets,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
pub(super) struct RawEventEnvelopeV2 {
    event_seq: u64,
    timestamp_unix_ms: u64,
    event: SystemEventV2,
}

impl TryFrom<RawEventEnvelopeV2> for EventEnvelopeV2 {
    type Error = String;
    fn try_from(r: RawEventEnvelopeV2) -> Result<Self, Self::Error> {
        let s = Self {
            event_seq: r.event_seq,
            timestamp_unix_ms: r.timestamp_unix_ms,
            event: r.event,
        };
        s.validate()?;
        Ok(s)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub(super) enum RawSystemEventV2 {
    SnapshotInvalidated {
        revision: u64,
    },
    ActiveProfileChanged {
        profile_id: ProfileId,
        slot: PowerSlot,
    },
    PowerSlotChanged {
        slot: PowerSlot,
    },
    LeaseUpdated {
        lease_id: String,
    },
    LeaseReleased {
        lease_id: String,
    },
    EcFeaturesChanged,
    SystemResumed,
}

impl TryFrom<RawSystemEventV2> for SystemEventV2 {
    type Error = String;
    fn try_from(r: RawSystemEventV2) -> Result<Self, Self::Error> {
        let s = match r {
            RawSystemEventV2::SnapshotInvalidated { revision } => {
                Self::SnapshotInvalidated { revision }
            }
            RawSystemEventV2::ActiveProfileChanged { profile_id, slot } => {
                Self::ActiveProfileChanged { profile_id, slot }
            }
            RawSystemEventV2::PowerSlotChanged { slot } => Self::PowerSlotChanged { slot },
            RawSystemEventV2::LeaseUpdated { lease_id } => Self::LeaseUpdated { lease_id },
            RawSystemEventV2::LeaseReleased { lease_id } => Self::LeaseReleased { lease_id },
            RawSystemEventV2::EcFeaturesChanged => Self::EcFeaturesChanged,
            RawSystemEventV2::SystemResumed => Self::SystemResumed,
        };
        s.validate()?;
        Ok(s)
    }
}
