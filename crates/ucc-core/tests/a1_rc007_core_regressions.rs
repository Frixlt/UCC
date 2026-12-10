// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for F-07 (A1-RC-007) and F-17 / F-44 (CROSS-RC-001) in `ucc-core`:
//! - Hardened `PumpVoltage::V12` (`0x01`) ban across all constructors, parsers, validators, and `SafePumpVoltage`.
//! - `UccProfile::deserialize` structural & safety invariant validation with v1.x compatibility.
//! - SSOT constants and validators for `nvidiaCTGPOffset` (`-50..=100`) and charging thresholds (`20..=95`, `20..=100`, `start < end`).

use serde_json::json;
use ucc_core::{
    validate_charging_thresholds, validate_nvidia_ctgp_offset, ChargingPolicy, FanPoint, PumpPoint,
    PumpVoltage, SafePumpVoltage, UccProfile, ValidationError, CHARGE_END_THRESHOLD_MAX,
    CHARGE_END_THRESHOLD_MIN, CHARGE_START_THRESHOLD_MAX, CHARGE_START_THRESHOLD_MIN,
    NVIDIA_CTGP_OFFSET_MAX, NVIDIA_CTGP_OFFSET_MIN,
};

#[test]
fn f07_pump_voltage_v12_hardening_and_safe_pump_voltage() {
    // 1. Hardware byte & discrete code parsers reject 0x01 (V12) and unknown codes.
    assert_eq!(
        PumpVoltage::from_hw_code(0x01),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        PumpVoltage::from_discrete_code(1),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        PumpVoltage::try_from(0x01u8),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        PumpVoltage::try_from(1i32),
        Err(ValidationError::InvalidPumpVoltage(1))
    );

    // 2. Allowed codes succeed and pass validate_safe() / !is_forbidden().
    for (hw, expected) in [
        (0x00u8, PumpVoltage::V11),
        (0x02, PumpVoltage::V7),
        (0x03, PumpVoltage::V8),
        (0x04, PumpVoltage::Off),
    ] {
        let parsed = PumpVoltage::from_hw_code(hw).expect("allowed hw code");
        assert_eq!(parsed, expected);
        assert!(!parsed.is_forbidden());
        assert_eq!(parsed.validate_safe(), Ok(expected));

        let safe = SafePumpVoltage::try_from(parsed).expect("allowed converts to SafePumpVoltage");
        assert_eq!(safe.to_hw_code(), hw);
        assert_eq!(PumpVoltage::from(safe), expected);
    }

    // 3. Deprecated legacy V12 variant is flagged forbidden and rejected by validate_safe() / SafePumpVoltage / serde.
    #[allow(deprecated)]
    let forbidden = PumpVoltage::V12;
    assert!(forbidden.is_forbidden());
    assert_eq!(
        forbidden.validate_safe(),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        SafePumpVoltage::try_from(forbidden),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        SafePumpVoltage::from_hw_code(0x01),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert!(serde_json::to_string(&forbidden).is_err());
    assert!(serde_json::from_str::<PumpVoltage>(r#""V12""#).is_err());
    assert!(serde_json::from_str::<SafePumpVoltage>(r#""V12""#).is_err());

    // 4. SafePumpVoltage ordering matches physical pump speed: Off < V7 < V8 < V11.
    assert!(SafePumpVoltage::Off < SafePumpVoltage::V7);
    assert!(SafePumpVoltage::V7 < SafePumpVoltage::V8);
    assert!(SafePumpVoltage::V8 < SafePumpVoltage::V11);

    // 5. PumpPoint::try_new and FanPoint::try_new enforce domain bounds.
    assert_eq!(
        PumpPoint::try_new(50, 4),
        Err(ValidationError::InvalidPumpSpeedLevel(4))
    );
    assert_eq!(
        PumpPoint::try_new(200, 2),
        Err(ValidationError::InvalidTemperature { temp: 200 })
    );
    assert_eq!(PumpPoint::try_new(50, 3), Ok(PumpPoint::new(50, 3)));

    assert_eq!(
        FanPoint::try_new(50, 101),
        Err(ValidationError::InvalidFanSpeed { speed: 101 })
    );
    assert_eq!(
        FanPoint::try_new(-25, 50),
        Err(ValidationError::InvalidTemperature { temp: -25 })
    );
    assert_eq!(FanPoint::try_new(50, 50), Ok(FanPoint::new(50, 50)));
}

#[test]
fn f07_ucc_profile_deserialize_enforces_safety_and_structural_invariants() {
    // Reject empty/whitespace id and name.
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "   ",
        "name": "Valid Name"
    }))
    .is_err());
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "valid-id",
        "name": ""
    }))
    .is_err());

    // Reject out-of-range nvidiaCTGPOffset (outside -50..=100) and nvidiaDynamicBoostW (> 25).
    for bad_ctgp in [-51, 101, 150, 1000] {
        assert!(
            serde_json::from_value::<UccProfile>(json!({
                "id": "p-bad-ctgp",
                "name": "Bad cTGP",
                "nvidiaCTGPOffset": bad_ctgp
            }))
            .is_err(),
            "deserialize must reject nvidiaCTGPOffset={bad_ctgp}"
        );
    }
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "p-bad-db",
        "name": "Bad Dynamic Boost",
        "nvidiaDynamicBoostW": 26
    }))
    .is_err());

    // Reject invalid display settings when enabled.
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "p-bad-disp",
        "name": "Bad Display",
        "display": { "useBrightness": true, "brightness": 150 }
    }))
    .is_err());
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "p-bad-lid",
        "name": "Bad Lid",
        "display": { "lidCloseAction": "reboot_now" }
    }))
    .is_err());

    // Reject forbidden pump level 4 (V12), out-of-range fan/pump temperatures, and bad CPU maxTempC.
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "p-bad-pump",
        "name": "Bad Pump",
        "fan": { "tablePump": [{"temp": 50, "speed": 4}] }
    }))
    .is_err());
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "p-bad-temp",
        "name": "Bad Temp",
        "fan": { "tableCPU": [{"temp": 200, "speed": 50}] }
    }))
    .is_err());
    assert!(serde_json::from_value::<UccProfile>(json!({
        "id": "p-bad-cpu",
        "name": "Bad CPU",
        "cpu": { "maxTempC": 70 }
    }))
    .is_err());

    // Accept valid v1.x profile including negative cTGP offset (-50..=100), sentinels, and null defaults.
    let valid: UccProfile = serde_json::from_value(json!({
        "id": "p-valid-v1",
        "name": "Valid v1.x Profile",
        "nvidiaCTGPOffset": -25,
        "nvidiaDynamicBoostW": 15,
        "chargeStartThreshold": 20,
        "chargeEndThreshold": 80,
        "fan": {
            "manualFanSpeed": -1,
            "manualPumpVoltage": -1,
            "tableCPU": [{"temp": 40, "speed": 20}, {"temp": 80, "speed": 90}],
            "tablePump": [{"temp": 45.4, "speed": 1}, {"temp": 70.6, "speed": 3}]
        }
    }))
    .expect("valid v1.x profile must deserialize cleanly");
    assert_eq!(valid.nvidia_ctgp_offset, Some(-25));
    assert!(valid.validate().is_ok());
}

#[test]
fn f17_ssot_nvidia_ctgp_offset_constants_and_validator() {
    assert_eq!(NVIDIA_CTGP_OFFSET_MIN, -50);
    assert_eq!(NVIDIA_CTGP_OFFSET_MAX, 100);

    for ok in [-50, -25, -1, 0, 15, 100] {
        assert!(
            validate_nvidia_ctgp_offset(ok).is_ok(),
            "offset {ok} must be valid"
        );
    }
    for bad in [i32::MIN, -100, -51, 101, 150, 1000, i32::MAX] {
        assert!(
            validate_nvidia_ctgp_offset(bad).is_err(),
            "offset {bad} must be rejected"
        );
    }
}

#[test]
fn f44_ssot_charging_threshold_constants_and_validator() {
    assert_eq!(CHARGE_START_THRESHOLD_MIN, 20);
    assert_eq!(CHARGE_START_THRESHOLD_MAX, 95);
    assert_eq!(CHARGE_END_THRESHOLD_MIN, 20);
    assert_eq!(CHARGE_END_THRESHOLD_MAX, 100);

    // Valid pairs and single-ended options.
    for (start, end) in [
        (None, None),
        (Some(20), None),
        (Some(95), None),
        (None, Some(20)),
        (None, Some(100)),
        (Some(20), Some(21)),
        (Some(20), Some(100)),
        (Some(40), Some(80)),
        (Some(95), Some(100)),
    ] {
        assert_eq!(
            validate_charging_thresholds(start, end),
            Ok(()),
            "({start:?}, {end:?}) must be valid"
        );
        let policy = ChargingPolicy {
            start_threshold: start,
            end_threshold: end,
            ..Default::default()
        };
        assert_eq!(policy.validate(), Ok(()));
    }

    // Out-of-range start (< 20 or > 95) and end (< 20 or > 100).
    for (start, end, bad_val) in [
        (Some(0), Some(100), 0),
        (Some(10), Some(80), 10),
        (Some(19), Some(80), 19),
        (Some(96), Some(100), 96),
        (Some(98), Some(100), 98),
        (Some(99), Some(100), 99),
        (Some(20), Some(19), 19),
        (Some(20), Some(101), 101),
    ] {
        assert_eq!(
            validate_charging_thresholds(start, end),
            Err(ValidationError::ThresholdOutOfRange(bad_val)),
            "({start:?}, {end:?}) must fail with ThresholdOutOfRange({bad_val})"
        );
        let policy = ChargingPolicy {
            start_threshold: start,
            end_threshold: end,
            ..Default::default()
        };
        let err = policy
            .validate()
            .expect_err("out-of-range threshold must fail");
        assert_eq!(err, ValidationError::ThresholdOutOfRange(bad_val));
        assert_eq!(
            err.to_string(),
            format!(
                "Charging threshold {bad_val}% out of range (start must be 20..=95, end must be 20..=100)"
            )
        );
    }

    // Ordering violation (start >= end within valid ranges).
    for (start, end) in [(20, 20), (80, 80), (85, 80), (95, 95)] {
        assert_eq!(
            validate_charging_thresholds(Some(start), Some(end)),
            Err(ValidationError::InvalidChargingThresholds { start, end })
        );
        let policy = ChargingPolicy {
            start_threshold: Some(start),
            end_threshold: Some(end),
            ..Default::default()
        };
        assert_eq!(
            policy.validate(),
            Err(ValidationError::InvalidChargingThresholds { start, end })
        );
    }
}

#[test]
fn w7_02_thermal_safety_policy_floor_normalizes_struct_literals() {
    use ucc_core::ThermalSafetyPolicy;

    let unnormalized = ThermalSafetyPolicy {
        critical_temp_c: 99,
        emergency_temp_c: 50,
        critical_min_speed_percent: 0,
        emergency_min_speed_percent: 0,
        hysteresis_deg: 255,
    };
    assert_eq!(unnormalized.evaluate_raw_emergency_floor(99), Some(50));
    assert_eq!(unnormalized.evaluate_raw_emergency_floor(100), Some(80));
    assert_eq!(unnormalized.apply_emergency_floor(100, 100, 10), 80);

    let overflow_speed = ThermalSafetyPolicy {
        critical_temp_c: 85,
        emergency_temp_c: 95,
        critical_min_speed_percent: 200,
        emergency_min_speed_percent: 250,
        hysteresis_deg: 2,
    };
    assert_eq!(overflow_speed.evaluate_raw_emergency_floor(85), Some(100));
    assert_eq!(overflow_speed.evaluate_raw_emergency_floor(95), Some(100));
}

#[test]
fn w7_03_pump_point_serde_rejects_forbidden_v12_level() {
    use ucc_core::{FanProfile, TemporaryFanCurves};

    assert!(serde_json::from_str::<PumpPoint>(r#"{"temp":50,"speed":4}"#).is_err());
    assert!(serde_json::from_str::<PumpPoint>(r#"{"temp":50,"speed":255}"#).is_err());
    assert_eq!(
        serde_json::from_str::<PumpPoint>(r#"{"temp":50,"speed":3}"#).unwrap(),
        PumpPoint::new(50, 3)
    );

    assert!(serde_json::from_str::<FanProfile>(
        r#"{"name":"bad","tableCPU":[],"tableGPU":[],"tablePump":[{"temp":50,"speed":4}]}"#
    )
    .is_err());
    assert!(serde_json::from_str::<TemporaryFanCurves>(
        r#"{"cpu":[],"gpu":[],"pump":[{"temp":50,"speed":4}]}"#
    )
    .is_err());
}

#[test]
fn w16_11_fan_point_serde_rejects_speed_over_100_and_slice_clamps() {
    use ucc_core::{FanCurve, FanPoint, FanProfile, TemporaryFanCurves};

    assert!(serde_json::from_str::<FanPoint>(r#"{"temp":50,"speed":101}"#).is_err());
    assert!(serde_json::from_str::<FanPoint>(r#"{"temp":50,"speed":255}"#).is_err());
    assert_eq!(
        serde_json::from_str::<FanPoint>(r#"{"temp":50,"speed":100}"#).unwrap(),
        FanPoint::new(50, 100)
    );
    assert!(serde_json::from_str::<FanProfile>(
        r#"{"name":"bad","tableCPU":[{"temp":50,"speed":150}],"tableGPU":[],"tablePump":[]}"#
    )
    .is_err());
    assert!(serde_json::from_str::<TemporaryFanCurves>(
        r#"{"cpu":[{"temp":50,"speed":120}],"gpu":[],"pump":[]}"#
    )
    .is_err());

    // Programmatically constructed out-of-range FanPoint must still clamp to 100%.
    let raw = [
        FanPoint {
            temp: 40,
            speed: 150,
        },
        FanPoint {
            temp: 80,
            speed: 255,
        },
    ];
    assert_eq!(FanCurve::get_speed_for_temp_slice(&raw, 40), 100);
    assert_eq!(FanCurve::get_speed_for_temp_slice(&raw, 60), 100);
    assert_eq!(FanCurve::get_speed_for_temp_slice(&raw, 90), 100);
}
