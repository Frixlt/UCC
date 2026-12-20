// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for LegacyProfileDto compatibility and Issue #89 per-profile keyboard brightness.

use ucc_core::{LegacyProfileDto, PumpVoltage, UccProfile};

#[test]
fn step7_odm_object_trim_lid_close_validation_and_null_charging_parity() {
    let raw = r#"{"id":"p1","name":"P1","odmProfile":{"name":"  "},"charging":{"chargeType":"Custom","startThreshold":90},"chargeType":null,"chargeStartThreshold":null,"chargeEndThreshold":80}"#;
    let p_direct: UccProfile = serde_json::from_str(raw).expect("UccProfile");
    let p_dto = LegacyProfileDto::parse_json(raw).expect("LegacyProfileDto");
    assert_eq!(
        (p_direct.odm_profile_name, p_dto.odm_profile_name),
        (None, None)
    );
    assert_eq!(p_direct.charging, p_dto.charging);
    assert_eq!(
        (
            p_dto.charging.charge_type,
            p_dto.charging.start_threshold,
            p_dto.charging.end_threshold
        ),
        (None, None, Some(80))
    );

    let padded = r#"{"id":"p2","name":"P2","odmProfile":{"name":" balanced "}}"#;
    assert_eq!(
        LegacyProfileDto::parse_json(padded)
            .unwrap()
            .odm_profile_name
            .as_deref(),
        Some("balanced")
    );
    assert!(LegacyProfileDto::parse_json(
        r#"{"id":"p3","name":"P3","display":{"lidCloseAction":"sleep"}}"#
    )
    .is_err());

    #[allow(deprecated)]
    let order = [
        PumpVoltage::Off,
        PumpVoltage::V7,
        PumpVoltage::V8,
        PumpVoltage::V11,
        PumpVoltage::V12,
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn issue89_profile_keyboard_brightness_serde_and_validation() {
    let raw = r#"{"id":"p-kb","name":"Night","keyboard":{"brightness":35,"useBrightness":true}}"#;
    let p: UccProfile = serde_json::from_str(raw).expect("valid keyboard brightness");
    assert_eq!(p.keyboard.brightness, Some(35));
    assert!(p.keyboard.use_brightness);

    let json = LegacyProfileDto::to_json(&p).expect("to_json");
    let roundtrip = LegacyProfileDto::parse_json(&json).expect("roundtrip");
    assert_eq!(roundtrip.keyboard.brightness, Some(35));
    assert!(roundtrip.keyboard.use_brightness);

    // Out-of-range brightness (> 100) must be rejected
    let invalid =
        r#"{"id":"p-bad","name":"Bad","keyboard":{"brightness":120,"useBrightness":true}}"#;
    assert!(serde_json::from_str::<UccProfile>(invalid).is_err());
}
