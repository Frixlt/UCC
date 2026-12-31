// SPDX-License-Identifier: GPL-3.0-or-later

//! Integration tests for `DisplayRefreshRateMode` (`off` / `notify` / `force`) serde, legacy
//! compatibility, and validation invariants.

use ucc_core::{DisplayRefreshRateMode, ProfileDisplay};

#[test]
fn display_refresh_rate_mode_serde_and_parse_round_trip() {
    for (mode, expected) in [
        (DisplayRefreshRateMode::Off, "off"),
        (DisplayRefreshRateMode::Notify, "notify"),
        (DisplayRefreshRateMode::Force, "force"),
    ] {
        assert_eq!(mode.as_str(), expected);
        assert_eq!(DisplayRefreshRateMode::parse_str(expected), Some(mode));
        assert_eq!(
            DisplayRefreshRateMode::parse_str(&expected.to_uppercase()),
            Some(mode)
        );
        let json = serde_json::to_string(&mode).unwrap();
        assert_eq!(json, format!("\"{expected}\""));
        assert_eq!(
            serde_json::from_str::<DisplayRefreshRateMode>(&json).unwrap(),
            mode
        );
    }
    assert_eq!(DisplayRefreshRateMode::parse_str("auto"), None);
}

#[test]
fn profile_display_legacy_compat_and_validation() {
    let legacy_on = ProfileDisplay {
        use_ref_rate: true,
        refresh_rate: 60,
        refresh_rate_mode: None,
        ..Default::default()
    };
    assert_eq!(
        legacy_on.effective_refresh_rate_mode(),
        DisplayRefreshRateMode::Notify
    );
    assert!(legacy_on.validate().is_ok());

    let legacy_off = ProfileDisplay {
        use_ref_rate: false,
        refresh_rate: 0,
        refresh_rate_mode: None,
        ..Default::default()
    };
    assert_eq!(
        legacy_off.effective_refresh_rate_mode(),
        DisplayRefreshRateMode::Off
    );
    assert!(legacy_off.validate().is_ok());

    let force_zero = ProfileDisplay {
        use_ref_rate: false,
        refresh_rate: 0,
        refresh_rate_mode: Some(DisplayRefreshRateMode::Force),
        ..Default::default()
    };
    assert!(force_zero.validate().is_err());

    let force_ok = ProfileDisplay {
        use_ref_rate: false,
        refresh_rate: 60,
        refresh_rate_mode: Some(DisplayRefreshRateMode::Force),
        ..Default::default()
    };
    assert!(force_ok.validate().is_ok());

    let explicit_off = ProfileDisplay {
        use_ref_rate: false,
        refresh_rate: -1,
        refresh_rate_mode: Some(DisplayRefreshRateMode::Off),
        ..Default::default()
    };
    assert!(explicit_off.validate().is_ok());
}
