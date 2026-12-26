// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for `ucc_core::schema_v2` validation and serde boundaries.

use std::collections::BTreeSet;
use ucc_core::schema_v2::{
    ConfigPatchV2Dto, ConfigV2, CpuPolicyV2, CpuPowerLimitsW, DevicePolicyId, EventEnvelopeV2,
    FanPresetId, GpuPolicyV2, KeyboardPresetId, LeaseLifetime, LeasePriority, LeaseTarget, LeaseV2,
    PowerSlot, ProfileId, ProfileKeyboardV2, StateSnapshotV2Dto, SystemEventV2, SCHEMA_VERSION_V2,
};

#[test]
fn cpu_policy_v2_enforces_core0_cap_freq_and_token_charset() {
    // Valid baseline
    let valid = CpuPolicyV2 {
        governor: Some("powersave".to_string()),
        epp: Some("balance_performance".to_string()),
        min_freq_khz: Some(100_000),
        max_freq_khz: Some(10_000_000),
        enabled_cores: Some(BTreeSet::from([0, 1, 2, 3])),
        ..CpuPolicyV2::default()
    };
    assert!(valid.validate().is_ok());

    // Mandatory core 0 check (direct & serde)
    let mut missing_core0 = valid.clone();
    missing_core0.enabled_cores = Some(BTreeSet::from([1, 2]));
    assert!(missing_core0.validate().is_err());
    assert!(serde_json::from_str::<CpuPolicyV2>(r#"{"enabled_cores":[1,2]}"#).is_err());

    // 4096-core cap check
    let mut too_many_cores = valid.clone();
    too_many_cores.enabled_cores = Some((0u16..=4096).collect());
    assert!(too_many_cores.validate().is_err());

    let mut exact_max_cores = valid.clone();
    exact_max_cores.enabled_cores = Some((0u16..4096).collect());
    assert!(exact_max_cores.validate().is_ok());

    // Frequency bounds (100_000..=10_000_000 kHz)
    assert!(serde_json::from_str::<CpuPolicyV2>(r#"{"min_freq_khz":0}"#).is_err());
    assert!(serde_json::from_str::<CpuPolicyV2>(r#"{"min_freq_khz":99999}"#).is_err());
    assert!(serde_json::from_str::<CpuPolicyV2>(r#"{"max_freq_khz":10000001}"#).is_err());
    assert!(serde_json::from_str::<CpuPolicyV2>(
        r#"{"min_freq_khz":100000,"max_freq_khz":10000000}"#
    )
    .is_ok());

    // Strict governor / EPP charset
    for bad in ["", "perf;rm -rf", "../etc/passwd", "power save", "a\nb"] {
        let mut g = valid.clone();
        g.governor = Some(bad.to_string());
        assert!(g.validate().is_err(), "governor '{bad}' should fail");

        let mut e = valid.clone();
        e.epp = Some(bad.to_string());
        assert!(e.validate().is_err(), "epp '{bad}' should fail");
    }
    let long_token = "a".repeat(65);
    let mut g_long = valid.clone();
    g_long.governor = Some(long_token);
    assert!(g_long.validate().is_err());
    let mut g_ok64 = valid;
    g_ok64.governor = Some("a".repeat(64));
    assert!(g_ok64.validate().is_ok());
}

#[test]
fn cpu_power_limits_v2_enforces_bounds_and_transitive_pl1_le_pl4() {
    assert!(CpuPowerLimitsW {
        pl1_w: Some(1),
        pl2_w: Some(250),
        pl4_w: Some(500),
    }
    .validate()
    .is_ok());

    // Zero / > 500 rejected
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl1_w":0}"#).is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl2_w":0}"#).is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl4_w":0}"#).is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl1_w":501}"#).is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl2_w":501}"#).is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl4_w":65535}"#).is_err());

    // Transitive PL1 <= PL4 when pl2_w is None
    assert!(CpuPowerLimitsW {
        pl1_w: Some(120),
        pl2_w: None,
        pl4_w: Some(80),
    }
    .validate()
    .is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl1_w":120,"pl4_w":80}"#).is_err());
    assert!(serde_json::from_str::<CpuPowerLimitsW>(r#"{"pl1_w":80,"pl4_w":80}"#).is_ok());
}

#[test]
fn gpu_dynamic_boost_w_capped_at_25w() {
    assert!(GpuPolicyV2 {
        ctgp_offset_w: None,
        dynamic_boost_w: Some(0),
    }
    .validate()
    .is_ok());
    assert!(GpuPolicyV2 {
        ctgp_offset_w: None,
        dynamic_boost_w: Some(25),
    }
    .validate()
    .is_ok());
    assert!(GpuPolicyV2 {
        ctgp_offset_w: None,
        dynamic_boost_w: Some(26),
    }
    .validate()
    .is_err());
    assert!(serde_json::from_str::<GpuPolicyV2>(r#"{"dynamic_boost_w":26}"#).is_err());
    assert!(serde_json::from_str::<GpuPolicyV2>(r#"{"dynamic_boost_w":100}"#).is_err());
}

#[test]
fn profile_keyboard_v2_validates_preset_id() {
    assert!(ProfileKeyboardV2 {
        preset_id: Some(KeyboardPresetId::new("ocean")),
        brightness_pct: Some(75),
    }
    .validate()
    .is_ok());

    for bad in ["", "   ", "bad\nid", "bad\0id"] {
        assert!(
            ProfileKeyboardV2 {
                preset_id: Some(KeyboardPresetId::new(bad)),
                brightness_pct: Some(50),
            }
            .validate()
            .is_err(),
            "preset_id '{bad:?}' should fail"
        );
    }
    assert!(ProfileKeyboardV2 {
        preset_id: Some(KeyboardPresetId::new("a".repeat(129))),
        brightness_pct: None,
    }
    .validate()
    .is_err());
}

#[test]
fn id_newtypes_and_lease_variants_validate_on_deserialize() {
    // id_newtype!
    assert!(serde_json::from_str::<ProfileId>(r#""""#).is_err());
    assert!(serde_json::from_str::<ProfileId>(r#""   ""#).is_err());
    assert!(serde_json::from_str::<ProfileId>(r#""bad\n""#).is_err());
    assert!(serde_json::from_str::<FanPresetId>(r#""""#).is_err());
    assert!(serde_json::from_str::<DevicePolicyId>(r#""""#).is_err());
    assert!(serde_json::from_str::<KeyboardPresetId>(r#""""#).is_err());
    assert!(serde_json::from_str::<ProfileId>(r#""quiet""#).is_ok());

    // LeaseLifetime standalone
    assert!(serde_json::from_str::<LeaseLifetime>(r#"{"kind":"ttl_seconds","value":0}"#).is_err());
    assert!(
        serde_json::from_str::<LeaseLifetime>(r#"{"kind":"ttl_seconds","value":86401}"#).is_err()
    );
    assert!(serde_json::from_str::<LeaseLifetime>(r#"{"kind":"ttl_seconds","value":1}"#).is_ok());
    assert!(
        serde_json::from_str::<LeaseLifetime>(r#"{"kind":"ttl_seconds","value":86400}"#).is_ok()
    );

    // LeaseTarget standalone
    assert!(serde_json::from_str::<LeaseTarget>(r#"{"kind":"profile","value":""}"#).is_err());
    assert!(
        serde_json::from_str::<LeaseTarget>(r#"{"kind":"device_policy","value":"\n"}"#).is_err()
    );
    assert!(serde_json::from_str::<LeaseTarget>(r#"{"kind":"profile","value":"quiet"}"#).is_ok());
}

#[test]
fn dto_validation_and_deserialize_guards() {
    let cfg = ConfigV2::default_v2();
    let valid_snap = StateSnapshotV2Dto {
        schema_version: SCHEMA_VERSION_V2,
        revision: 1,
        active_profile_id: ProfileId::new("balanced"),
        effective_power_slot: PowerSlot::Ac,
        profiles: cfg.profiles.clone(),
        state_map: cfg.power_routing.state_map.clone(),
        fan_presets: cfg.fan_presets.clone(),
        leases: vec![LeaseV2 {
            lease_id: "l1".to_string(),
            owner: "ucc-ui".to_string(),
            priority: LeasePriority::UiPreview,
            lifetime: LeaseLifetime::TtlSeconds(60),
            target: LeaseTarget::Profile(ProfileId::new("quiet")),
            reason: None,
        }],
        ec_features: Default::default(),
        ec_telemetry: Default::default(),
        capabilities: vec!["ramfan_1_5".to_string()],
    };
    let json = serde_json::to_string(&valid_snap).unwrap();
    let roundtrip: StateSnapshotV2Dto = serde_json::from_str(&json).unwrap();
    assert_eq!(valid_snap, roundtrip);

    // Wrong schema_version
    let mut bad_ver = valid_snap.clone();
    bad_ver.schema_version = 1;
    assert!(
        serde_json::from_str::<StateSnapshotV2Dto>(&serde_json::to_string(&bad_ver).unwrap())
            .is_err()
    );

    // Missing active_profile_id in profiles
    let mut bad_active = valid_snap.clone();
    bad_active.active_profile_id = ProfileId::new("missing");
    assert!(serde_json::from_str::<StateSnapshotV2Dto>(
        &serde_json::to_string(&bad_active).unwrap()
    )
    .is_err());

    // Dangling state_map target
    let mut bad_map = valid_snap;
    bad_map
        .state_map
        .insert(PowerSlot::Battery, ProfileId::new("ghost"));
    assert!(
        serde_json::from_str::<StateSnapshotV2Dto>(&serde_json::to_string(&bad_map).unwrap())
            .is_err()
    );

    // ConfigPatchV2Dto default is valid, invalid nested charging fails
    assert!(serde_json::from_str::<ConfigPatchV2Dto>("{}").is_ok());
    assert!(serde_json::from_str::<ConfigPatchV2Dto>(
        r#"{"charging":{"start_threshold_pct":90,"end_threshold_pct":50}}"#
    )
    .is_err());

    // SystemEventV2 & EventEnvelopeV2
    assert!(serde_json::from_str::<SystemEventV2>(
        r#"{"kind":"lease_updated","payload":{"lease_id":""}}"#
    )
    .is_err());
    assert!(serde_json::from_str::<SystemEventV2>(
        r#"{"kind":"lease_released","payload":{"lease_id":"\n"}}"#
    )
    .is_err());
    let ok_env = EventEnvelopeV2 {
        event_seq: 1,
        timestamp_unix_ms: 1_700_000_000_000,
        event: SystemEventV2::LeaseUpdated {
            lease_id: "lease-1".to_string(),
        },
    };
    let env_json = serde_json::to_string(&ok_env).unwrap();
    assert_eq!(
        serde_json::from_str::<EventEnvelopeV2>(&env_json).unwrap(),
        ok_env
    );
}
