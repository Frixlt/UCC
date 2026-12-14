// SPDX-License-Identifier: GPL-3.0-or-later
use ucc_core::fan::{FanProfile, PumpPoint, PumpVoltage};
use ucc_core::ValidationError;

#[test]
fn a_validated_pump_curve_does_not_ignore_a_matching_temperature_step() {
    let mut profile = FanProfile::new("id", "name");
    profile.table_pump = vec![PumpPoint::new(80, 3), PumpPoint::new(40, 1)];
    assert!(matches!(
        profile.validate(),
        Err(ValidationError::NonMonotonicTemperature { .. })
    ));
    // Defense-in-depth: even if an unvalidated table is queried directly, lookup still finds 40C.
    assert_eq!(profile.get_pump_speed_for_temp(50), PumpVoltage::V7);
}

#[test]
fn legacy_pump_level_4_is_rejected_by_validation_and_clamps_on_runtime_lookup() {
    let mut profile = FanProfile::new("id", "name");
    profile.table_pump = vec![PumpPoint::new(50, 4)];
    assert_eq!(
        profile.validate(),
        Err(ValidationError::InvalidPumpSpeedLevel(4))
    );
    // Defense-in-depth runtime lookup still clamps unvalidated level 4 to V11.
    let voltage = profile.get_pump_speed_for_temp(60);
    #[allow(deprecated)]
    let forbidden_v12 = PumpVoltage::V12;
    assert_ne!(
        voltage, forbidden_v12,
        "V12 must never be returned for hardware execution"
    );
    assert_eq!(voltage, PumpVoltage::V11, "Level 4 should clamp to V11");
}
