// SPDX-License-Identifier: GPL-3.0-or-later
use ucc_core::{ChargeType, LegacyFanDto, LegacyFanPointDto, LegacyProfileDto, ValidationError};

#[test]
fn legacy_profile_rejects_negative_core_ids() {
    let doc = r#"{"id":"p","name":"P","cpu":{"enabledCores":[0,-1]}}"#;
    let result = LegacyProfileDto::parse_json(doc);
    assert!(
        result.is_err(),
        "negative core ID accepted and discarded: {result:?}"
    );
}

#[test]
fn legacy_profile_never_shifts_tdp_slot_by_filtering_entries() {
    let doc = r#"{"id":"p","name":"P","odmPowerLimits":{"tdpValues":[45,0,80]}}"#;
    assert!(
        matches!(
            LegacyProfileDto::parse_json(doc),
            Err(ucc_core::CoreError::Validation(ValidationError::InvalidTdp(0)))
        ),
        "zero TDP entry must fail validation rather than being filtered out or rejected for another reason"
    );
}

#[test]
fn legacy_profile_dto_rejects_out_of_range_and_preserves_valid_boundaries() {
    // 1. Out-of-range fan/pump/charging values must be rejected rather than silently clamped or dropped.
    let bad_manual_fan = LegacyProfileDto {
        id: "bad-fan".to_string(),
        name: "Bad Fan".to_string(),
        fan: Some(LegacyFanDto {
            use_control: true,
            fan_profile: "fan-custom".to_string(),
            same_speed: false,
            auto_control_wc: false,
            manual_fan_speed: 150,
            manual_pump_voltage: -1,
            enable_water_cooler: true,
            table_cpu: Vec::new(),
            table_gpu: Vec::new(),
            table_pump: Vec::new(),
            table_water_cooler_fan: Vec::new(),
        }),
        ..LegacyProfileDto::default()
    };
    assert_eq!(
        bad_manual_fan.into_profile(),
        Err(ValidationError::InvalidFanSpeed { speed: 150 })
    );

    let bad_curve = LegacyProfileDto {
        id: "bad-curve".to_string(),
        name: "Bad Curve".to_string(),
        fan: Some(LegacyFanDto {
            use_control: true,
            fan_profile: "fan-custom".to_string(),
            same_speed: false,
            auto_control_wc: false,
            manual_fan_speed: -1,
            manual_pump_voltage: -1,
            enable_water_cooler: false,
            table_cpu: vec![LegacyFanPointDto {
                temp: 30,
                speed: -25,
            }],
            table_gpu: Vec::new(),
            table_pump: Vec::new(),
            table_water_cooler_fan: Vec::new(),
        }),
        ..LegacyProfileDto::default()
    };
    assert!(bad_curve.into_profile().is_err());

    let bad_pump_v12 = LegacyProfileDto {
        id: "bad-pump".to_string(),
        name: "Bad Pump".to_string(),
        fan: Some(LegacyFanDto {
            use_control: true,
            fan_profile: "fan-custom".to_string(),
            same_speed: false,
            auto_control_wc: false,
            manual_fan_speed: -1,
            manual_pump_voltage: -1,
            enable_water_cooler: true,
            table_cpu: Vec::new(),
            table_gpu: Vec::new(),
            table_pump: vec![LegacyFanPointDto { temp: 75, speed: 4 }],
            table_water_cooler_fan: Vec::new(),
        }),
        ..LegacyProfileDto::default()
    };
    assert_eq!(
        bad_pump_v12.into_profile(),
        Err(ValidationError::InvalidPumpSpeedLevel(4))
    );

    let bad_charge_type = LegacyProfileDto {
        id: "bad-charge-type".to_string(),
        name: "Bad Charge Type".to_string(),
        charge_type: Some("UnknownMode".to_string()),
        ..LegacyProfileDto::default()
    };
    assert!(bad_charge_type.into_profile().is_err());

    let bad_charge_threshold = LegacyProfileDto {
        id: "bad-charge-thresh".to_string(),
        name: "Bad Charge Thresh".to_string(),
        charge_start_threshold: Some(-5),
        ..LegacyProfileDto::default()
    };
    assert!(bad_charge_threshold.into_profile().is_err());

    // 2. Exact inclusive boundary values (0, 100, discrete pump codes {0, 2, 3, 4}, Long Life alias)
    //    roundtrip faithfully through into_profile -> from_profile.
    for (manual_fan, pump_code) in [(0, 0), (50, 2), (100, 3), (0, 4)] {
        let valid_dto = LegacyProfileDto {
            id: "exact-bounds".to_string(),
            name: "Exact Bounds".to_string(),
            fan: Some(LegacyFanDto {
                use_control: true,
                fan_profile: "fan-balanced".to_string(),
                same_speed: true,
                auto_control_wc: true,
                manual_fan_speed: manual_fan,
                manual_pump_voltage: pump_code,
                enable_water_cooler: true,
                table_cpu: Vec::new(),
                table_gpu: Vec::new(),
                table_pump: Vec::new(),
                table_water_cooler_fan: Vec::new(),
            }),
            charge_type: Some("Long Life".to_string()),
            charge_start_threshold: Some(20),
            charge_end_threshold: Some(100),
            ..LegacyProfileDto::default()
        };

        let prof = valid_dto
            .into_profile()
            .expect("exact boundary values must pass");
        assert_eq!(prof.fan.manual_fan_speed, Some(manual_fan as u8));
        assert_eq!(prof.fan.manual_pump_voltage, Some(pump_code));
        assert_eq!(prof.charging.charge_type, Some(ChargeType::LongLife));
        assert_eq!(prof.charging.start_threshold, Some(20));
        assert_eq!(prof.charging.end_threshold, Some(100));

        let rt = LegacyProfileDto::from_profile(&prof);
        let fan = rt.fan.expect("fan dto present");
        assert_eq!(fan.manual_fan_speed, manual_fan);
        assert_eq!(fan.manual_pump_voltage, pump_code);
        assert_eq!(rt.charge_type.as_deref(), Some("LongLife"));
        assert_eq!(rt.charge_start_threshold, Some(20));
        assert_eq!(rt.charge_end_threshold, Some(100));
    }

    // 3. Invalid charging threshold ordering (start >= end within 0..=100) still fails validation.
    let bad_thresholds = LegacyProfileDto {
        id: "bad-charge".to_string(),
        name: "Bad Charge".to_string(),
        charge_start_threshold: Some(80),
        charge_end_threshold: Some(80),
        ..LegacyProfileDto::default()
    };
    assert_eq!(
        bad_thresholds.into_profile(),
        Err(ValidationError::InvalidChargingThresholds { start: 80, end: 80 })
    );
}

#[test]
fn legacy_profile_dto_rejects_forbidden_v12_and_invalid_pump_codes() {
    for invalid_code in [1, 5, 99] {
        let dto = LegacyProfileDto {
            id: "forbidden-pump".to_string(),
            name: "Forbidden Pump".to_string(),
            fan: Some(LegacyFanDto {
                use_control: true,
                fan_profile: "fan-balanced".to_string(),
                same_speed: true,
                auto_control_wc: true,
                manual_fan_speed: -1,
                manual_pump_voltage: invalid_code,
                enable_water_cooler: true,
                table_cpu: Vec::new(),
                table_gpu: Vec::new(),
                table_pump: Vec::new(),
                table_water_cooler_fan: Vec::new(),
            }),
            ..LegacyProfileDto::default()
        };
        assert_eq!(
            dto.into_profile(),
            Err(ValidationError::InvalidPumpVoltage(invalid_code)),
            "LegacyProfileDto must not silently drop invalid pump voltage code {invalid_code}"
        );
    }

    let raw_v12 = r#"{"id":"v12","name":"V12","fan":{"manualPumpVoltage":1}}"#;
    assert!(matches!(
        LegacyProfileDto::parse_json(raw_v12),
        Err(ucc_core::CoreError::Validation(
            ValidationError::InvalidPumpVoltage(1)
        ))
    ));
}
