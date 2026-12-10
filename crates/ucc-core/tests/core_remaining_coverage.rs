// SPDX-License-Identifier: GPL-3.0-or-later

use serde::de::{self, Deserializer, IntoDeserializer, MapAccess};
use ucc_core::clock::{DeterministicClock, MockDeterministicClock};
use ucc_core::cooling::{FanControlLogic, FanLogicType, ThermalSafetyPolicy};
use ucc_core::dto::LegacyProfileDto;
use ucc_core::error::ValidationError;
use ucc_core::fan::{FanProfile, PumpPoint, SafePumpVoltage};
use ucc_core::profile::UccProfile;

#[test]
fn thermal_safety_policy_new_clamps_bounds_and_enforces_monotonicity() {
    // Lower-bound clamping and monotonic enforcement
    let low = ThermalSafetyPolicy::new(10, 30, 60, 40, -5);
    assert_eq!(low.critical_temp_c, 40);
    assert_eq!(low.emergency_temp_c, 45);
    assert_eq!(low.critical_min_speed_percent, 60);
    assert_eq!(
        low.emergency_min_speed_percent,
        ThermalSafetyPolicy::MIN_EMERGENCY_SPEED_PERCENT
    );
    let mono = ThermalSafetyPolicy::new(70, 85, 90, 60, 2);
    assert_eq!(mono.critical_min_speed_percent, 90);
    assert_eq!(mono.emergency_min_speed_percent, 90);
    assert_eq!(low.hysteresis_deg, 0);

    // Upper-bound clamping
    let high = ThermalSafetyPolicy::new(120, 140, 150, 200, 25);
    assert_eq!(high.critical_temp_c, 95);
    assert_eq!(high.emergency_temp_c, 105);
    assert_eq!(high.critical_min_speed_percent, 100);
    assert_eq!(high.emergency_min_speed_percent, 100);
    assert_eq!(high.hysteresis_deg, 10);

    // In-range values preserved verbatim
    let mid = ThermalSafetyPolicy::new(75, 92, 70, 95, 4);
    assert_eq!(mid.critical_temp_c, 75);
    assert_eq!(mid.emergency_temp_c, 92);
    assert_eq!(mid.critical_min_speed_percent, 70);
    assert_eq!(mid.emergency_min_speed_percent, 95);
    assert_eq!(mid.hysteresis_deg, 4);

    // Equal critical/emergency temperature triggers +5 separation
    let equal_t = ThermalSafetyPolicy::new(80, 80, 80, 90, 3);
    assert_eq!(equal_t.critical_temp_c, 80);
    assert_eq!(equal_t.emergency_temp_c, 85);

    // Default trait matches DEFAULT constant
    assert_eq!(ThermalSafetyPolicy::default(), ThermalSafetyPolicy::DEFAULT);
}

#[test]
fn fan_control_logic_exposes_configured_safety_policy() {
    let custom_policy = ThermalSafetyPolicy::new(72, 88, 65, 95, 2);
    let logic =
        FanControlLogic::with_policy(FanProfile::default(), FanLogicType::Cpu, custom_policy);
    assert_eq!(logic.safety_policy(), custom_policy);
    assert_eq!(
        logic.safety_policy().evaluate_raw_emergency_floor(72),
        Some(65)
    );
    assert_eq!(
        logic.safety_policy().evaluate_raw_emergency_floor(88),
        Some(95)
    );
}

#[test]
fn safe_pump_voltage_try_from_u8_and_i32_enforce_safety_bounds() {
    // Hardware byte codes: 0=V11, 2=V7, 3=V8, 4=Off; 1=V12 is forbidden
    assert_eq!(
        SafePumpVoltage::try_from(0u8).unwrap(),
        SafePumpVoltage::V11
    );
    assert_eq!(SafePumpVoltage::try_from(2u8).unwrap(), SafePumpVoltage::V7);
    assert_eq!(SafePumpVoltage::try_from(3u8).unwrap(), SafePumpVoltage::V8);
    assert_eq!(
        SafePumpVoltage::try_from(4u8).unwrap(),
        SafePumpVoltage::Off
    );
    assert_eq!(
        SafePumpVoltage::try_from(1u8),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        SafePumpVoltage::try_from(9u8),
        Err(ValidationError::InvalidPumpVoltage(9))
    );

    // Discrete i32 codes mirror hw codes: 0=V11, 2=V7, 3=V8, 4=Off; 1=V12 and negative rejected
    assert_eq!(
        SafePumpVoltage::try_from(0i32).unwrap(),
        SafePumpVoltage::V11
    );
    assert_eq!(
        SafePumpVoltage::try_from(2i32).unwrap(),
        SafePumpVoltage::V7
    );
    assert_eq!(
        SafePumpVoltage::try_from(3i32).unwrap(),
        SafePumpVoltage::V8
    );
    assert_eq!(
        SafePumpVoltage::try_from(4i32).unwrap(),
        SafePumpVoltage::Off
    );
    assert_eq!(
        SafePumpVoltage::try_from(1i32),
        Err(ValidationError::InvalidPumpVoltage(1))
    );
    assert_eq!(
        SafePumpVoltage::try_from(-1i32),
        Err(ValidationError::InvalidPumpVoltage(-1))
    );
}

#[test]
fn pump_point_rejects_out_of_range_and_non_finite_float_temperatures() {
    // Out-of-i32-range finite floats via JSON
    let too_high: Result<PumpPoint, _> = serde_json::from_str(r#"{"temp": 1e20, "speed": 1}"#);
    assert!(
        too_high.is_err(),
        "expected out-of-range positive float temp to fail"
    );
    let too_low: Result<PumpPoint, _> = serde_json::from_str(r#"{"temp": -1e20, "speed": 1}"#);
    assert!(
        too_low.is_err(),
        "expected out-of-range negative float temp to fail"
    );

    // Non-finite floats (NaN, Infinity) via custom serde Deserializer
    struct NonFinitePumpMap {
        step: u8,
        temp: f64,
    }

    impl<'de> MapAccess<'de> for NonFinitePumpMap {
        type Error = de::value::Error;

        fn next_key_seed<K: de::DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, Self::Error> {
            match self.step {
                0 => {
                    self.step = 1;
                    seed.deserialize("temp".into_deserializer()).map(Some)
                }
                1 => {
                    self.step = 2;
                    seed.deserialize("speed".into_deserializer()).map(Some)
                }
                _ => Ok(None),
            }
        }

        fn next_value_seed<V: de::DeserializeSeed<'de>>(
            &mut self,
            seed: V,
        ) -> Result<V::Value, Self::Error> {
            match self.step {
                1 => seed.deserialize(self.temp.into_deserializer()),
                _ => seed.deserialize(1u8.into_deserializer()),
            }
        }
    }

    struct NonFinitePumpDeserializer(f64);

    impl<'de> Deserializer<'de> for NonFinitePumpDeserializer {
        type Error = de::value::Error;

        fn deserialize_any<V: de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            visitor.visit_map(NonFinitePumpMap {
                step: 0,
                temp: self.0,
            })
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
            option unit unit_struct newtype_struct seq tuple tuple_struct map struct
            enum identifier ignored_any
        }
    }

    let nan_err: Result<PumpPoint, de::value::Error> =
        serde::Deserialize::deserialize(NonFinitePumpDeserializer(f64::NAN));
    assert!(nan_err.is_err());
    assert!(nan_err.unwrap_err().to_string().contains("finite"));

    let inf_err: Result<PumpPoint, de::value::Error> =
        serde::Deserialize::deserialize(NonFinitePumpDeserializer(f64::INFINITY));
    assert!(inf_err.is_err());
    assert!(inf_err.unwrap_err().to_string().contains("finite"));
}

#[test]
fn legacy_profile_dto_top_level_null_charging_fields_clear_nested_charging_values() {
    let json = r#"{
        "id": "p1",
        "name": "Null Override",
        "charging": {
            "chargingProfile": "stationary",
            "chargingPriority": "charge_battery",
            "chargeType": "Custom",
            "startThreshold": 40,
            "endThreshold": 80
        },
        "chargingProfile": null,
        "chargingPriority": null,
        "chargeType": null,
        "chargeStartThreshold": null,
        "chargeEndThreshold": null
    }"#;

    let dto: LegacyProfileDto = serde_json::from_str(json).expect("valid legacy profile JSON");
    let ch = dto.charging.expect("nested charging struct present");
    assert_eq!(ch.charging_profile, None);
    assert_eq!(ch.charging_priority, None);
    assert_eq!(ch.charge_type, None);
    assert_eq!(ch.start_threshold, None);
    assert_eq!(ch.end_threshold, None);
}

#[test]
fn legacy_profile_dto_try_from_profile_validates_u32_to_i32_bounds() {
    let mut profile = UccProfile::new("p1", "Default Profile");
    let ok_dto = LegacyProfileDto::try_from_profile(&profile).expect("valid profile converts");
    assert_eq!(ok_dto.id, profile.id);
    assert_eq!(ok_dto.name, profile.name);

    // u32 > i32::MAX must be rejected by try_from_profile
    profile.cpu.online_cores = Some(u32::MAX);
    let err = LegacyProfileDto::try_from_profile(&profile)
        .expect_err("online_cores > i32::MAX must fail try_from_profile");
    assert!(
        matches!(err, ValidationError::Custom(_)),
        "unexpected error: {err:?}"
    );
}

#[test]
fn mock_deterministic_clock_default_initializes_zeroed_axes() {
    let clock = MockDeterministicClock::default();
    assert_eq!(clock.awake_now().as_nanos(), 0);
    let boot = clock.boot_now();
    assert_eq!(boot.boot_id, [1u8; 16]);
    assert_eq!(boot.boot_ns, 0);
    assert_eq!(clock.calendar_now().as_nanos(), 0);
}
