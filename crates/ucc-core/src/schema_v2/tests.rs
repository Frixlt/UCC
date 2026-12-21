// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `Schema v2` domain model and DTOs.

use super::*;
use std::collections::BTreeSet;

fn make_linear_points(count: usize, start_temp: u8, step: u8) -> Vec<FanPointV2> {
    (0..count)
        .map(|i| {
            let temp_c = start_temp + (i as u8) * step;
            let duty_pct = ((i * 100) / count.saturating_sub(1).max(1)) as u8;
            FanPointV2::new(temp_c, duty_pct)
        })
        .collect()
}

#[test]
fn default_v2_routes_battery_to_quiet_and_validates() {
    let cfg = ConfigV2::default_v2();
    assert_eq!(cfg.schema_version, SCHEMA_VERSION_V2);
    assert_eq!(
        cfg.power_routing.state_map.get(&PowerSlot::Battery),
        Some(&ProfileId::new("quiet"))
    );
    assert_ne!(
        cfg.power_routing.state_map.get(&PowerSlot::Battery),
        Some(&ProfileId::new("performance"))
    );
    assert!(cfg.power_routing.state_map.contains_key(&PowerSlot::Ac));
    assert!(cfg.power_routing.state_map.contains_key(&PowerSlot::TypeC));
    assert!(cfg
        .power_routing
        .state_map
        .contains_key(&PowerSlot::WaterCooler));
    assert!(cfg.validate().is_ok(), "default_v2 must be valid");
}

#[test]
fn config_validation_catches_broken_references_and_bounds() {
    let mut cfg = ConfigV2::default_v2();
    cfg.schema_version = 1;
    assert!(cfg.validate().is_err());

    let mut cfg = ConfigV2::default_v2();
    cfg.power_routing
        .state_map
        .insert(PowerSlot::Battery, ProfileId::new("nonexistent"));
    assert!(cfg.validate().is_err());

    let mut cfg = ConfigV2::default_v2();
    cfg.profiles.get_mut(&ProfileId::new("quiet")).unwrap().fan =
        FanBinding::Preset(FanPresetId::new("missing_preset"));
    assert!(cfg.validate().is_err());

    let mut cfg = ConfigV2::default_v2();
    cfg.charging.start_threshold_pct = Some(80);
    cfg.charging.end_threshold_pct = Some(70);
    assert!(cfg.validate().is_err());

    let mut cfg = ConfigV2::default_v2();
    cfg.hardware.lightbar_power_limit_pct = 5;
    assert!(cfg.validate().is_err());

    let mut cfg = ConfigV2::default_v2();
    cfg.hardware.lightbar_battery = Some(LightbarBatteryStateV2 {
        enabled: true,
        red: 201,
        green: 0,
        blue: 0,
    });
    assert!(cfg.validate().is_err());
}

#[test]
fn ec_fan_curve_16_enforces_strict_bounds_and_monotonicity() {
    assert!(EcFanCurve16::try_new(vec![]).is_err());
    assert!(EcFanCurve16::try_new(make_linear_points(1, 50, 1)).is_ok());
    assert!(EcFanCurve16::try_new(make_linear_points(16, 40, 2)).is_ok());
    assert!(EcFanCurve16::try_new(make_linear_points(17, 40, 2)).is_err());

    // Temperature > 115 rejected
    assert!(EcFanCurve16::try_new(vec![FanPointV2::new(116, 100)]).is_err());
    assert!(EcFanCurve16::try_new(vec![FanPointV2::new(115, 100)]).is_ok());

    // Duty > 100 rejected
    assert!(EcFanCurve16::try_new(vec![FanPointV2::new(60, 101)]).is_err());

    // Non-strictly increasing temperature rejected
    assert!(EcFanCurve16::try_new(vec![FanPointV2::new(50, 30), FanPointV2::new(50, 40)]).is_err());

    // Decreasing duty rejected
    assert!(EcFanCurve16::try_new(vec![FanPointV2::new(50, 50), FanPointV2::new(60, 40)]).is_err());
}

#[test]
fn software_curves_allow_more_than_16_up_to_64_points() {
    assert!(SoftwareFanCurve::try_new(vec![]).is_err());
    assert!(SoftwareFanCurve::try_new(make_linear_points(24, 30, 3)).is_ok());
    assert!(SoftwareFanCurve::try_new(make_linear_points(64, 30, 1)).is_ok());
    assert!(SoftwareFanCurve::try_new(make_linear_points(65, 30, 1)).is_err());

    let pump_64: Vec<PumpPointV2> = (0..64)
        .map(|i| {
            let volt = match i {
                0..=15 => SafePumpVolt::Off,
                16..=31 => SafePumpVolt::V7,
                32..=47 => SafePumpVolt::V8,
                _ => SafePumpVolt::V11,
            };
            PumpPointV2::new(30 + i as u8, volt)
        })
        .collect();
    assert!(SoftwarePumpCurve::try_new(pump_64.clone()).is_ok());
    let mut pump_65 = pump_64;
    pump_65.push(PumpPointV2::new(94, SafePumpVolt::V11));
    assert!(SoftwarePumpCurve::try_new(pump_65).is_err());

    assert_eq!(SafePumpVolt::Off.as_volts(), 0);
    assert_eq!(SafePumpVolt::V7.as_volts(), 7);
    assert_eq!(SafePumpVolt::V8.as_volts(), 8);
    assert_eq!(SafePumpVolt::V11.as_volts(), 11);
}

#[test]
fn downsample_to_ec_16_preserves_endpoints_and_monotonicity() {
    let input_17 = make_linear_points(17, 35, 3);
    let ds = downsample_to_ec_16(&input_17).expect("17->16 should succeed");
    assert_eq!(ds.len(), 16);
    assert_eq!(ds.points().first(), input_17.first());
    assert_eq!(ds.points().last(), input_17.last());
    assert!(ds.validate().is_ok());

    let input_40 = make_linear_points(40, 25, 2);
    let ds40 = downsample_to_ec_16(&input_40).expect("40->16 should succeed");
    assert_eq!(ds40.len(), 16);
    assert_eq!(ds40.points().first(), input_40.first());
    assert_eq!(ds40.points().last(), input_40.last());
    assert!(ds40.validate().is_ok());

    let input_5 = make_linear_points(5, 40, 10);
    let ds5 = downsample_to_ec_16(&input_5).expect("<=16 passthrough should succeed");
    assert_eq!(ds5.points(), input_5.as_slice());

    assert!(downsample_to_ec_16(&[]).is_err());
}

#[test]
fn tcc_target_validates_intel_and_amd_ranges() {
    assert!(TccTargetV2::IntelOffsetC(0).validate().is_ok());
    assert!(TccTargetV2::IntelOffsetC(40).validate().is_ok());
    assert!(TccTargetV2::IntelOffsetC(41).validate().is_err());

    assert!(TccTargetV2::AmdDirectC(80).validate().is_ok());
    assert!(TccTargetV2::AmdDirectC(120).validate().is_ok());
    assert!(TccTargetV2::AmdDirectC(79).validate().is_err());
    assert!(TccTargetV2::AmdDirectC(121).validate().is_err());
}

#[test]
fn cpu_and_device_policy_and_lease_validation() {
    let cpu = CpuPolicyV2 {
        factory_turbo_0x1a: true,
        power_limits_w: Some(CpuPowerLimitsW {
            pl1_w: Some(45),
            pl2_w: Some(65),
            pl4_w: Some(90),
        }),
        min_freq_khz: Some(800_000),
        max_freq_khz: Some(4_500_000),
        enabled_cores: Some(BTreeSet::from([0, 1, 2, 3])),
        tcc: Some(TccTargetV2::IntelOffsetC(10)),
        ..CpuPolicyV2::default()
    };
    assert!(cpu.validate().is_ok());

    let mut bad_cpu = cpu.clone();
    bad_cpu.enabled_cores = Some(BTreeSet::new());
    assert!(bad_cpu.validate().is_err());

    let mut bad_limits = cpu;
    bad_limits.power_limits_w = Some(CpuPowerLimitsW {
        pl1_w: Some(80),
        pl2_w: Some(65),
        pl4_w: Some(90),
    });
    assert!(bad_limits.validate().is_err());

    let policy = DevicePolicyV2 {
        id: DevicePolicyId::new("battery_save"),
        name: "Battery Save".to_string(),
        rules: vec![DeviceRuleV2 {
            id: "r1".to_string(),
            kind: DeviceRuleKind::PciRuntimePm,
            match_key: DeviceMatchKey::PciBdf("0000:01:00.0".to_string()),
            enabled: true,
            description: None,
        }],
    };
    assert!(policy.validate().is_ok());

    let lease = LeaseV2 {
        lease_id: "l1".to_string(),
        owner: "ucc-ui".to_string(),
        priority: LeasePriority::UiPreview,
        lifetime: LeaseLifetime::TtlSeconds(30),
        target: LeaseTarget::Profile(ProfileId::new("performance")),
        reason: Some("preview".to_string()),
    };
    assert!(lease.validate().is_ok());
    assert!(LeasePriority::ThermalSafety > LeasePriority::UiPreview);
    assert!(LeasePriority::UiPreview > LeasePriority::UserTemporary);
}

#[test]
fn serde_roundtrip_config_and_dtos() {
    let mut cfg = ConfigV2::default_v2();
    cfg.hotkeys
        .bindings
        .insert(HotkeyId::ModeButton, HotkeyAction::CycleProfiles);
    cfg.charging.type_c_power_priority = Some(TypeCPowerPriority::Performance);
    cfg.hardware.lightbar_battery = Some(LightbarBatteryStateV2 {
        enabled: true,
        red: 12,
        green: 34,
        blue: 56,
    });
    cfg.validate().unwrap();

    let json = serde_json::to_string(&cfg).expect("serialize ConfigV2");
    let decoded: ConfigV2 = serde_json::from_str(&json).expect("deserialize ConfigV2");
    assert_eq!(cfg, decoded);

    let snapshot = StateSnapshotV2Dto {
        schema_version: SCHEMA_VERSION_V2,
        revision: 7,
        active_profile_id: ProfileId::new("balanced"),
        effective_power_slot: PowerSlot::Ac,
        profiles: cfg.profiles.clone(),
        state_map: cfg.power_routing.state_map.clone(),
        fan_presets: cfg.fan_presets.clone(),
        leases: vec![],
        ec_features: EcFeaturesStatusDto::default(),
        ec_telemetry: EcExtendedTelemetryDto::default(),
        capabilities: vec!["ramfan_1_5".to_string()],
    };
    let snap_json = serde_json::to_string(&snapshot).expect("serialize snapshot");
    let snap_decoded: StateSnapshotV2Dto =
        serde_json::from_str(&snap_json).expect("deserialize snapshot");
    assert_eq!(snapshot, snap_decoded);

    let env = EventEnvelopeV2 {
        event_seq: 42,
        timestamp_unix_ms: 1_700_000_000_000,
        event: SystemEventV2::ActiveProfileChanged {
            profile_id: ProfileId::new("quiet"),
            slot: PowerSlot::Battery,
        },
    };
    let env_json = serde_json::to_string(&env).expect("serialize event");
    let env_decoded: EventEnvelopeV2 = serde_json::from_str(&env_json).expect("deserialize event");
    assert_eq!(env, env_decoded);
}

#[test]
fn deserialize_enforces_bounded_invariants_and_string_validation() {
    assert!(serde_json::from_str::<FanSwitchSpeedV2>("127").is_ok());
    assert!(serde_json::from_str::<FanSwitchSpeedV2>("128").is_err());

    assert!(serde_json::from_str::<EcFanCurve16>("[]").is_err());
    assert!(serde_json::from_str::<EcFanCurve16>(r#"[{"temp_c":120,"duty_pct":50}]"#).is_err());
    assert!(serde_json::from_str::<EcFanCurve16>(r#"[{"temp_c":50,"duty_pct":101}]"#).is_err());
    assert!(serde_json::from_str::<EcFanCurve16>(
        r#"[{"temp_c":60,"duty_pct":50},{"temp_c":50,"duty_pct":60}]"#
    )
    .is_err());

    assert!(serde_json::from_str::<SoftwareFanCurve>("[]").is_err());
    assert!(serde_json::from_str::<SoftwarePumpCurve>("[]").is_err());

    assert!(serde_json::from_str::<LightbarBatteryStateV2>(
        r#"{"enabled":true,"red":200,"green":200,"blue":200}"#
    )
    .is_ok());
    assert!(serde_json::from_str::<LightbarBatteryStateV2>(
        r#"{"enabled":true,"red":201,"green":0,"blue":0}"#
    )
    .is_err());

    // FanCurvesV2::validate catches out-of-range FanSwitchSpeedV2 even if constructed directly.
    let mut preset = FanPresetV2::default_balanced();
    preset.curves.fan_switch_speed = Some(FanSwitchSpeedV2(128));
    assert!(preset.curves.validate().is_err());

    // Free-form string & DeviceMatchKey validation.
    assert!(DeviceMatchKey::PciBdf("0000:01:00.0".to_string())
        .validate()
        .is_ok());
    assert!(DeviceMatchKey::PciBdf("bad-bdf".to_string())
        .validate()
        .is_err());
    assert!(DeviceMatchKey::UsbVidPid {
        vid: "12ab".to_string(),
        pid: "cd34".to_string(),
    }
    .validate()
    .is_ok());
    assert!(DeviceMatchKey::UsbVidPid {
        vid: "zz".to_string(),
        pid: "0000".to_string(),
    }
    .validate()
    .is_err());
    assert!(DeviceMatchKey::InterfaceName("wlan0".to_string())
        .validate()
        .is_ok());
    assert!(DeviceMatchKey::InterfaceName("bad/if".to_string())
        .validate()
        .is_err());
    assert!(DeviceMatchKey::UnitName("bluetooth.service".to_string())
        .validate()
        .is_ok());
    assert!(DeviceMatchKey::UnitName("bad\nunit.service".to_string())
        .validate()
        .is_err());
}

#[test]
fn deserialize_rejects_invalid_composite_policy_json() {
    // ChargingConfigV2
    assert!(serde_json::from_str::<ChargingConfigV2>(
        r#"{"start_threshold_pct":80,"end_threshold_pct":70}"#
    )
    .is_err());
    assert!(
        serde_json::from_str::<ChargingConfigV2>(r#"{"storage_drain_default_target_pct":15}"#)
            .is_err()
    );
    // HardwareConfigV2
    assert!(serde_json::from_str::<HardwareConfigV2>(r#"{"lightbar_power_limit_pct":5}"#).is_err());
    // ConfigV2
    assert!(serde_json::from_str::<ConfigV2>(r#"{"schema_version":1}"#).is_err());
    assert!(serde_json::from_str::<ConfigV2>(r#"{"schema_version":2,"profiles":{}}"#).is_err());
    // FanCurvesV2
    assert!(serde_json::from_str::<FanCurvesV2>(
        r#"{"cpu":[{"temp_c":50,"duty_pct":50}],"gpu":[{"temp_c":50,"duty_pct":50}],"manual_speed_pct":101}"#
    )
    .is_err());
    // TccTargetV2
    assert!(
        serde_json::from_str::<TccTargetV2>(r#"{"kind":"intel_offset_c","value":41}"#).is_err()
    );
    assert!(serde_json::from_str::<TccTargetV2>(r#"{"kind":"amd_direct_c","value":79}"#).is_err());
    // CpuPowerLimitsW & CpuPolicyV2
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl1_w":80,"pl2_w":65}"#).is_err());
    assert!(
        serde_json::from_str::<CpuPolicyV2>(r#"{"min_freq_khz":3000,"max_freq_khz":2000}"#)
            .is_err()
    );
    assert!(serde_json::from_str::<CpuPolicyV2>(r#"{"enabled_cores":[]}"#).is_err());
    // GpuPolicyV2, DisplayPolicyV2, ProfileKeyboardV2
    assert!(serde_json::from_str::<GpuPolicyV2>(r#"{"ctgp_offset_w":999}"#).is_err());
    assert!(serde_json::from_str::<DisplayPolicyV2>(r#"{"brightness_pct":101}"#).is_err());
    assert!(serde_json::from_str::<ProfileKeyboardV2>(r#"{"brightness_pct":101}"#).is_err());
    // ProfileV2
    assert!(serde_json::from_str::<ProfileV2>(
        r#"{"id":"","name":"Bad","fan":{"kind":"preset","value":"quiet"}}"#
    )
    .is_err());
    // DeviceMatchKey, DeviceRuleV2, DevicePolicyV2
    assert!(serde_json::from_str::<DeviceMatchKey>(r#"{"kind":"pci_bdf","value":"bad"}"#).is_err());
    assert!(serde_json::from_str::<DeviceRuleV2>(
        r#"{"id":"","kind":"pci_runtime_pm","match_key":{"kind":"pci_bdf","value":"0000:01:00.0"},"enabled":true}"#
    )
    .is_err());
    assert!(
        serde_json::from_str::<DevicePolicyV2>(r#"{"id":"","name":"Bad","rules":[]}"#).is_err()
    );
    // LeaseV2
    assert!(serde_json::from_str::<LeaseV2>(
        r#"{"lease_id":"","owner":"ui","priority":"ui_preview","lifetime":{"kind":"until_released"},"target":{"kind":"profile","value":"quiet"}}"#
    )
    .is_err());
    // FanPresetV2 & FanBinding
    assert!(serde_json::from_str::<FanPresetV2>(
        r#"{"id":"","name":"Bad","curves":{"cpu":[{"temp_c":50,"duty_pct":50}],"gpu":[{"temp_c":50,"duty_pct":50}]}}"#
    )
    .is_err());
    assert!(serde_json::from_str::<FanPresetV2>(
        r#"{"id":"bad","name":"","curves":{"cpu":[{"temp_c":50,"duty_pct":50}],"gpu":[{"temp_c":50,"duty_pct":50}]}}"#
    )
    .is_err());
    assert!(serde_json::from_str::<FanBinding>(r#"{"kind":"preset","value":""}"#).is_err());
    let q = FanPresetV2::default_quiet();
    assert_eq!(
        serde_json::from_str::<FanPresetV2>(&serde_json::to_string(&q).unwrap()).unwrap(),
        q
    );
    let b = FanBinding::Preset(FanPresetId::new("quiet"));
    assert_eq!(
        serde_json::from_str::<FanBinding>(&serde_json::to_string(&b).unwrap()).unwrap(),
        b
    );
}
