// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for UCC-Revorked v1.0.0 Phase 1 (`ucc-core` P0/P1 fixes).

use serde_json::json;
use std::collections::BTreeMap;
use ucc_core::{
    default_mode_btn, CpuLimits, ExperimentalSettings, FanControlLogic, FanLogicType, FanProfile,
    LegacyCpuDto, LegacyFanDto, LegacyFanPointDto, LegacyOdmPowerLimitsDto, LegacyProfileDto,
    ProfileCpu, ProfileDisplay, PumpPoint, TemperatureFilter, UccProfile, ValidationError,
    VALID_HOTKEY_ACTIONS, VALID_HOTKEY_IDS, VALID_MODE_BUTTON_ACTIONS,
};

#[test]
fn regression_temperature_filter_rejects_nan_inf_and_invalid_alpha() {
    // 1. try_new rejects NaN, +/-Inf, <= 0.0, and > 1.0.
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        -0.0,
        -0.5,
        1.0001,
        2.0,
    ] {
        assert!(
            TemperatureFilter::try_new(bad, 0.15).is_err(),
            "try_new must reject alpha_rising={bad}"
        );
        assert!(
            TemperatureFilter::try_new(0.5, bad).is_err(),
            "try_new must reject alpha_falling={bad}"
        );
    }
    assert!(TemperatureFilter::try_new(0.001, 1.0).is_ok());

    // 2. new() sanitizes NaN/Inf/<=0/>1 so filtered_value() never becomes 0 on overheat.
    for (ar, af) in [
        (f64::NAN, f64::NAN),
        (f64::INFINITY, f64::NEG_INFINITY),
        (0.0, 0.0),
        (-1.0, 5.0),
    ] {
        let mut f = TemperatureFilter::new(ar, af);
        assert!(f.alpha_rising().is_finite() && f.alpha_rising() > 0.0 && f.alpha_rising() <= 1.0);
        assert!(
            f.alpha_falling().is_finite() && f.alpha_falling() > 0.0 && f.alpha_falling() <= 1.0
        );
        f.push(40);
        f.push(95);
        assert!(
            f.filtered_value() > 40,
            "sanitized filter must track rising overheat temp for ({ar}, {af}), got {}",
            f.filtered_value()
        );
    }
}

#[test]
fn regression_nvidia_ctgp_offset_validation_range() {
    for valid in [-50, -10, 0, 15, 100] {
        let mut p = UccProfile::new("ctgp-ok", "cTGP OK");
        p.nvidia_ctgp_offset = Some(valid);
        assert!(p.validate().is_ok(), "offset {valid} should be valid");
    }
    for invalid in [-100, -51, 101, 500, 1000, i32::MAX, i32::MIN] {
        let mut p = UccProfile::new("ctgp-bad", "cTGP Bad");
        p.nvidia_ctgp_offset = Some(invalid);
        assert!(
            p.validate().is_err(),
            "offset {invalid} outside -50..=100 must fail validate()"
        );
    }
}

#[test]
fn regression_profile_cpu_max_temp_c_contract_and_validation() {
    // Default is None and omitted from JSON.
    let default_cpu = ProfileCpu::default();
    assert_eq!(default_cpu.max_temp_c, None);
    let default_val = serde_json::to_value(&default_cpu).unwrap();
    assert!(default_val.get("maxTempC").is_none());

    // Valid range 80..=105 roundtrips via camelCase `maxTempC`.
    for temp in [80u8, 85, 90, 95, 100, 105] {
        let raw = json!({ "maxTempC": temp });
        let cpu: ProfileCpu = serde_json::from_value(raw).unwrap();
        assert_eq!(cpu.max_temp_c, Some(temp));
        assert!(cpu.validate(&[]).is_ok());
        let out = serde_json::to_value(&cpu).unwrap();
        assert_eq!(out["maxTempC"], temp);
    }

    // Out-of-range values fail validate().
    for bad_temp in [0u8, 50, 79, 106, 110, 255] {
        let cpu = ProfileCpu {
            max_temp_c: Some(bad_temp),
            ..ProfileCpu::default()
        };
        assert!(
            cpu.validate(&[]).is_err(),
            "max_temp_c={bad_temp} outside 80..=105 must be rejected"
        );
    }
}

#[test]
fn regression_nvidia_dynamic_boost_w_contract_and_validation() {
    let default_prof = UccProfile::new("db-default", "DB Default");
    assert_eq!(default_prof.nvidia_dynamic_boost_w, None);
    let out = serde_json::to_value(&default_prof).unwrap();
    assert!(out.get("nvidiaDynamicBoostW").is_none());

    for valid_w in [0u8, 5, 15, 25] {
        let raw = json!({
            "id": "db-ok",
            "name": "DB OK",
            "nvidiaDynamicBoostW": valid_w
        });
        let prof: UccProfile = serde_json::from_value(raw).unwrap();
        assert_eq!(prof.nvidia_dynamic_boost_w, Some(valid_w));
        assert!(prof.validate().is_ok());
        let rt = serde_json::to_value(&prof).unwrap();
        assert_eq!(rt["nvidiaDynamicBoostW"], valid_w);
    }

    for invalid_w in [26u8, 30, 100, 255] {
        let mut prof = UccProfile::new("db-bad", "DB Bad");
        prof.nvidia_dynamic_boost_w = Some(invalid_w);
        assert!(
            prof.validate().is_err(),
            "nvidia_dynamic_boost_w={invalid_w} > 25 must fail validate()"
        );
    }
}

#[test]
fn regression_experimental_settings_contract_and_validation() {
    assert_eq!(default_mode_btn(), "firmware");
    let def = ExperimentalSettings::default();
    assert_eq!(def.mode_button_0x00b0_action, "firmware");
    assert!(def.validate().is_ok());

    // Empty JSON object deserializes with default `"firmware"`.
    let from_empty: ExperimentalSettings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(from_empty, def);

    for &action in VALID_MODE_BUTTON_ACTIONS {
        let raw = json!({ "modeButton0x00b0Action": action });
        let parsed: ExperimentalSettings = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.mode_button_0x00b0_action, action);
        assert!(parsed.validate().is_ok());
        let rt = serde_json::to_value(&parsed).unwrap();
        assert_eq!(rt["modeButton0x00b0Action"], action);
    }

    for invalid in ["", "FIRMWARE", "reboot", "emit_key_f15", "firmware\n"] {
        let bad = ExperimentalSettings {
            mode_button_0x00b0_action: invalid.to_string(),
            ..Default::default()
        };
        assert!(
            bad.validate().is_err(),
            "invalid modeButton0x00b0Action '{invalid}' must be rejected"
        );
    }
}

#[test]
fn regression_manual_fan_speed_serde_strict_sentinel() {
    let ok_sentinel: UccProfile = serde_json::from_value(json!({
        "id": "s1",
        "name": "S1",
        "fan": { "manualFanSpeed": -1 }
    }))
    .unwrap();
    assert_eq!(ok_sentinel.fan.manual_fan_speed, None);

    for bad in [-100i64, -2, 101, 255, 1000] {
        let res: Result<UccProfile, _> = serde_json::from_value(json!({
            "id": "bad",
            "name": "Bad",
            "fan": { "manualFanSpeed": bad }
        }));
        assert!(
            res.is_err(),
            "manualFanSpeed={bad} must fail deserialization"
        );
    }
}

#[test]
fn regression_table_pump_monotonicity_and_forbid_v12() {
    // Speed > 3 (V12) rejected in both FanProfile and UccProfile.
    let mut fp = FanProfile::new("p1", "P1");
    fp.table_pump = vec![PumpPoint::new(50, 4)];
    assert_eq!(
        fp.validate(),
        Err(ValidationError::InvalidPumpSpeedLevel(4))
    );

    let mut prof = UccProfile::new("p1", "P1");
    prof.fan.table_pump = vec![PumpPoint::new(50, 4)];
    assert_eq!(
        prof.validate(),
        Err(ValidationError::InvalidPumpSpeedLevel(4))
    );

    // Non-monotonic temperature (decreasing or equal) rejected.
    fp.table_pump = vec![PumpPoint::new(60, 1), PumpPoint::new(60, 2)];
    assert!(matches!(
        fp.validate(),
        Err(ValidationError::NonMonotonicTemperature { .. })
    ));
    prof.fan.table_pump = vec![PumpPoint::new(70, 1), PumpPoint::new(50, 2)];
    assert!(matches!(
        prof.validate(),
        Err(ValidationError::NonMonotonicTemperature { .. })
    ));

    // Non-monotonic speed (decreasing) rejected.
    fp.table_pump = vec![PumpPoint::new(40, 3), PumpPoint::new(60, 2)];
    assert!(matches!(
        fp.validate(),
        Err(ValidationError::NonMonotonicSpeed { .. })
    ));
    prof.fan.table_pump = vec![PumpPoint::new(40, 2), PumpPoint::new(60, 1)];
    assert!(matches!(
        prof.validate(),
        Err(ValidationError::NonMonotonicSpeed { .. })
    ));

    // Valid monotonic table_pump passes.
    prof.fan.table_pump = vec![
        PumpPoint::new(40, 0),
        PumpPoint::new(55, 1),
        PumpPoint::new(70, 2),
        PumpPoint::new(85, 3),
    ];
    assert!(prof.validate().is_ok());
}

#[test]
fn regression_cpu_online_cores_limit_and_governor_epp_charset() {
    // online_cores > 4096 rejected, 4096 accepted.
    let mut ok_limits = CpuLimits::new();
    ok_limits.online_cores = Some(4096);
    assert!(ok_limits.validate().is_ok());

    let mut bad_limits = CpuLimits::new();
    bad_limits.online_cores = Some(4097);
    assert!(matches!(
        bad_limits.validate(),
        Err(ValidationError::InvalidCoreSelection(_))
    ));

    // Valid governor / epp tokens pass.
    let mut cpu = ProfileCpu {
        governor: "powersave".to_string(),
        energy_performance_preference: "balance_performance".to_string(),
        ..ProfileCpu::default()
    };
    assert!(cpu.validate(&[]).is_ok());
    cpu.governor = "sched-util_1".to_string();
    assert!(cpu.validate(&[]).is_ok());

    // Invalid charset or excessive length rejected.
    let too_long = "a".repeat(65);
    for bad in [
        " ",
        "powersave\n",
        "../etc/passwd",
        "power save",
        "perf;rm -rf",
        too_long.as_str(),
    ] {
        let c1 = ProfileCpu {
            governor: bad.to_string(),
            ..ProfileCpu::default()
        };
        assert!(c1.validate(&[]).is_err(), "governor '{bad}' must fail");

        let c2 = ProfileCpu {
            energy_performance_preference: bad.to_string(),
            ..ProfileCpu::default()
        };
        assert!(c2.validate(&[]).is_err(), "epp '{bad}' must fail");
    }
}

#[test]
fn regression_profile_non_empty_id_name_and_display_flags() {
    assert!(UccProfile::new("", "Name").validate().is_err());
    assert!(UccProfile::new("   ", "Name").validate().is_err());
    assert!(UccProfile::new("id", "").validate().is_err());
    assert!(UccProfile::new("id", "\t ").validate().is_err());

    // ProfileDisplay when flags are enabled.
    let mut d = ProfileDisplay::default();
    assert!(d.validate().is_ok()); // flags are false, -1 defaults are fine

    d.use_ref_rate = true;
    d.refresh_rate = -1;
    assert!(d.validate().is_err());
    d.refresh_rate = 0;
    assert!(d.validate().is_err());
    d.refresh_rate = 1001;
    assert!(d.validate().is_err());
    d.refresh_rate = 144;
    assert!(d.validate().is_ok());

    d.use_resolution = true;
    d.x_resolution = -1;
    d.y_resolution = 1080;
    assert!(d.validate().is_err());
    d.x_resolution = 1920;
    d.y_resolution = 0;
    assert!(d.validate().is_err());
    d.y_resolution = 20000;
    assert!(d.validate().is_err());
    d.y_resolution = 1080;
    assert!(d.validate().is_ok());
}

#[test]
fn regression_dto_no_silent_clamp_and_maps_new_fields_and_try_from() {
    // 1. New fields roundtrip through LegacyProfileDto.
    let raw = r#"{
        "id": "dto-v1",
        "name": "DTO v1",
        "cpu": { "maxTempC": 88 },
        "nvidiaDynamicBoostW": 20
    }"#;
    let prof = LegacyProfileDto::parse_json(raw).expect("valid v1 fields parse");
    assert_eq!(prof.cpu.max_temp_c, Some(88));
    assert_eq!(prof.nvidia_dynamic_boost_w, Some(20));
    let rt_json = LegacyProfileDto::to_json(&prof).expect("serialize back");
    assert!(rt_json.contains("\"maxTempC\":88"));
    assert!(rt_json.contains("\"nvidiaDynamicBoostW\":20"));

    // 2. Out-of-range fields in LegacyProfileDto are rejected (no silent clamp or drop).
    let bad_tdp = LegacyProfileDto {
        id: "t".to_string(),
        name: "T".to_string(),
        odm_power_limits: Some(LegacyOdmPowerLimitsDto {
            tdp_values: vec![-5, 45],
        }),
        ..LegacyProfileDto::default()
    };
    assert!(bad_tdp.into_profile().is_err());

    let bad_gpu_curve = LegacyProfileDto {
        id: "g".to_string(),
        name: "G".to_string(),
        fan: Some(LegacyFanDto {
            use_control: true,
            fan_profile: "fan-custom".to_string(),
            same_speed: true,
            auto_control_wc: true,
            manual_fan_speed: -1,
            manual_pump_voltage: -1,
            enable_water_cooler: false,
            table_cpu: Vec::new(),
            table_gpu: vec![LegacyFanPointDto {
                temp: 50,
                speed: 140,
            }],
            table_pump: Vec::new(),
            table_water_cooler_fan: Vec::new(),
        }),
        ..LegacyProfileDto::default()
    };
    assert!(bad_gpu_curve.into_profile().is_err());

    let bad_online = LegacyProfileDto {
        id: "c".to_string(),
        name: "C".to_string(),
        cpu: Some(LegacyCpuDto {
            online_cores: Some(-5),
            ..LegacyCpuDto::default()
        }),
        ..LegacyProfileDto::default()
    };
    assert!(bad_online.into_profile().is_err());

    // 3. u32 > i32::MAX fails to_json via i32::try_from instead of wrapping negative.
    let mut overflow_prof = UccProfile::new("ovf", "Overflow");
    overflow_prof.cpu.min_freq_khz = Some(u32::MAX);
    assert!(LegacyProfileDto::to_json(&overflow_prof).is_err());
    let dto_sat = LegacyProfileDto::from_profile(&overflow_prof);
    assert_eq!(
        dto_sat.cpu.unwrap().scaling_min_frequency,
        Some(i32::MAX),
        "from_profile must not wrap u32::MAX to -1"
    );
}

#[test]
fn r1_regressions_strict_sentinels_subnormal_alpha_and_dto_overflow() {
    // manualPumpVoltage: only -1 is sentinel; -2, 1 (V12), 99 must fail deserialization
    let neg2 = r#"{"id":"p","name":"P","fan":{"manualPumpVoltage":-2}}"#;
    assert!(serde_json::from_str::<UccProfile>(neg2).is_err());
    let v12 = r#"{"id":"p","name":"P","fan":{"manualPumpVoltage":1}}"#;
    assert!(serde_json::from_str::<UccProfile>(v12).is_err());
    let bad99 = r#"{"id":"p","name":"P","fan":{"manualPumpVoltage":99}}"#;
    assert!(serde_json::from_str::<UccProfile>(bad99).is_err());
    let sentinel = r#"{"id":"p","name":"P","fan":{"manualPumpVoltage":-1}}"#;
    let parsed_sentinel: UccProfile = serde_json::from_str(sentinel).unwrap();
    assert_eq!(parsed_sentinel.fan.manual_pump_voltage, None);

    // onlineCores: -5 must fail deserialization
    let bad_cores = r#"{"id":"p","name":"P","cpu":{"onlineCores":-5}}"#;
    assert!(serde_json::from_str::<UccProfile>(bad_cores).is_err());

    // scalingMinFrequency: arbitrary sentinel -3 must fail deserialization
    let bad_freq_sentinel = r#"{"id":"p","name":"P","cpu":{"scalingMinFrequency":-3}}"#;
    assert!(serde_json::from_str::<UccProfile>(bad_freq_sentinel).is_err());

    // TemperatureFilter: subnormal alpha and -0.0 must not freeze filter
    assert!(TemperatureFilter::try_new(f64::MIN_POSITIVE, 0.15).is_err());
    let mut tf_sub = TemperatureFilter::new(f64::MIN_POSITIVE, -0.0);
    assert!(tf_sub.alpha_rising() >= TemperatureFilter::MIN_ALPHA);
    assert!(tf_sub.alpha_falling() >= TemperatureFilter::MIN_ALPHA);
    tf_sub.add_value(40);
    tf_sub.add_value(95);
    assert!(tf_sub.filtered_value() > 40);

    // LegacyProfileDto::to_json must reject enabled_cores / odm_power_limits > i32::MAX
    let mut prof = UccProfile::new("p", "P");
    prof.odm_power_limits = vec![u32::MAX];
    assert!(LegacyProfileDto::to_json(&prof).is_err());
    let mut prof2 = UccProfile::new("p", "P");
    prof2.cpu.enabled_cores = Some(vec![u32::MAX]);
    assert!(LegacyProfileDto::to_json(&prof2).is_err());
}

#[test]
fn regression_experimental_hotkey_actions_serde_and_validation() {
    // 1. Default hotkey_actions is empty and omitted from JSON (skip_serializing_if = "BTreeMap::is_empty").
    let def = ExperimentalSettings::default();
    assert!(def.hotkey_actions.is_empty());
    let def_val = serde_json::to_value(&def).unwrap();
    assert!(
        def_val.get("hotkeyActions").is_none(),
        "empty hotkey_actions must be omitted from serialized JSON"
    );
    assert!(def_val.get("hotkey_actions").is_none());

    // 2. camelCase `hotkeyActions` round-trip.
    let raw = json!({
        "modeButton0x00b0Action": "cycle_profiles",
        "hotkeyActions": {
            "fn_f2": "lock_screen",
            "mode_button": "toggle_custom_max",
            "camera": "toggle_webcam"
        }
    });
    let parsed: ExperimentalSettings = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(parsed.mode_button_0x00b0_action, "cycle_profiles");
    assert_eq!(
        parsed.hotkey_actions,
        BTreeMap::from([
            ("camera".to_string(), "toggle_webcam".to_string()),
            ("fn_f2".to_string(), "lock_screen".to_string()),
            ("mode_button".to_string(), "toggle_custom_max".to_string()),
        ])
    );
    assert!(parsed.validate().is_ok());
    let roundtripped = serde_json::to_value(&parsed).unwrap();
    assert_eq!(roundtripped, raw);
    assert!(roundtripped.get("hotkey_actions").is_none());

    // 3. Validation accepts every VALID_HOTKEY_IDS x VALID_HOTKEY_ACTIONS combination
    //    except `action == "firmware"` on non-`mode_button` keys (enforced since f6f4616b).
    for &key in VALID_HOTKEY_IDS {
        for &action in VALID_HOTKEY_ACTIONS {
            let mut settings = ExperimentalSettings::default();
            settings
                .hotkey_actions
                .insert(key.to_string(), action.to_string());
            if action == "firmware" && key != "mode_button" {
                assert!(
                    settings.validate().is_err(),
                    "hotkey mapping ({key} -> firmware) must be rejected for non-mode_button keys"
                );
            } else {
                assert!(
                    settings.validate().is_ok(),
                    "valid hotkey mapping ({key} -> {action}) must pass validate()"
                );
            }
        }
    }

    // 4. Validation rejects invalid hotkey keys.
    for bad_key in ["", "fn_f1", "FN_F2", "mode_button\n", "unknown_hotkey"] {
        let mut settings = ExperimentalSettings::default();
        settings
            .hotkey_actions
            .insert(bad_key.to_string(), "default".to_string());
        assert!(
            settings.validate().is_err(),
            "invalid hotkeyActions key '{bad_key}' must be rejected"
        );
    }

    // 5. Validation rejects invalid hotkey actions.
    for bad_action in ["", "DEFAULT", "reboot", "emit_key_f21", "lock_screen\n"] {
        let mut settings = ExperimentalSettings::default();
        settings
            .hotkey_actions
            .insert("fn_f2".to_string(), bad_action.to_string());
        assert!(
            settings.validate().is_err(),
            "invalid hotkeyActions action '{bad_action}' must be rejected"
        );
    }
}

#[test]
fn regression_profile_cpu_rejects_simultaneous_concrete_freq_and_sentinel() {
    for sentinel in [-1, -2] {
        let min_both = ProfileCpu {
            min_freq_khz: Some(800_000),
            min_freq_sentinel: Some(sentinel),
            ..ProfileCpu::default()
        };
        assert!(
            min_both.validate(&[]).is_err(),
            "simultaneous min_freq_khz + min_freq_sentinel={sentinel} must fail validate()"
        );

        let max_both = ProfileCpu {
            max_freq_khz: Some(3_200_000),
            max_freq_sentinel: Some(sentinel),
            ..ProfileCpu::default()
        };
        assert!(
            max_both.validate(&[]).is_err(),
            "simultaneous max_freq_khz + max_freq_sentinel={sentinel} must fail validate()"
        );

        let mut prof = UccProfile::new("freq-conflict", "Freq Conflict");
        prof.cpu = min_both;
        assert!(
            prof.validate().is_err(),
            "UccProfile::validate() must reject simultaneous min_freq_khz + sentinel={sentinel}"
        );
        prof.cpu = max_both;
        assert!(
            prof.validate().is_err(),
            "UccProfile::validate() must reject simultaneous max_freq_khz + sentinel={sentinel}"
        );
    }

    // Mutually exclusive concrete frequencies or sentinels remain valid.
    let concrete_only = ProfileCpu {
        min_freq_khz: Some(800_000),
        max_freq_khz: Some(3_200_000),
        ..ProfileCpu::default()
    };
    assert!(concrete_only.validate(&[]).is_ok());

    let sentinel_only = ProfileCpu {
        min_freq_sentinel: Some(-1),
        max_freq_sentinel: Some(-2),
        ..ProfileCpu::default()
    };
    assert!(sentinel_only.validate(&[]).is_ok());
}

#[test]
fn regression_fan_control_empty_curve_thermal_safety_override() {
    for logic_type in [FanLogicType::Cpu, FanLogicType::Gpu] {
        // Overheat (>= 90C) forces 100% in report_temperature() while report_temperature_checked() returns None.
        for temp in [FanControlLogic::OVERHEAT_TEMPERATURE_C, 95] {
            let mut logic = FanControlLogic::new(FanProfile::new("empty", "Empty"), logic_type);
            assert_eq!(logic.report_temperature_checked(temp), None);
            assert_eq!(logic.report_temperature(temp), 100);
            assert_eq!(logic.speed_percent(), 100);
        }

        // Critical (>= 80C, < 90C) enforces high (>= 80%) fan in report_temperature() while checked returns None.
        for temp in [FanControlLogic::CRITICAL_TEMPERATURE_C, 89] {
            let mut logic = FanControlLogic::new(FanProfile::new("empty", "Empty"), logic_type);
            assert_eq!(logic.report_temperature_checked(temp), None);
            let speed = logic.report_temperature(temp);
            assert_eq!(speed, 80);
            assert_eq!(logic.speed_percent(), 80);
        }

        // Below critical (< 80C) returns 0% on empty curve while checked still returns None.
        for temp in [60, FanControlLogic::CRITICAL_TEMPERATURE_C - 1] {
            let mut logic = FanControlLogic::new(FanProfile::new("empty", "Empty"), logic_type);
            assert_eq!(logic.report_temperature_checked(temp), None);
            assert_eq!(logic.report_temperature(temp), 0);
            assert_eq!(logic.speed_percent(), 0);
        }
    }
}

#[test]
fn regression_legacy_null_defaults_and_dto_parity() {
    let profile_json = r#"{
        "id": "null-compat",
        "name": "Null Compat",
        "description": null,
        "display": {
            "brightness": null,
            "useBrightness": null,
            "refreshRate": null,
            "useRefRate": null,
            "xResolution": null,
            "yResolution": null,
            "useResolution": null
        },
        "webcam": { "status": null, "useStatus": null },
        "fan": {
            "useControl": null,
            "fanProfile": null,
            "sameSpeed": null,
            "autoControlWC": null,
            "manualFanSpeed": null,
            "manualPumpVoltage": null,
            "enableWaterCooler": null,
            "tableCPU": null,
            "tableGPU": null,
            "tablePump": null,
            "tableWaterCoolerFan": null
        },
        "odmProfile": "balanced",
        "odmPowerLimits": [35, 45],
        "keyboard": {
            "keyboardProfileName": null,
            "keyboardProfileId": "kbd-1",
            "keyboardProfileData": null,
            "customKey": 7
        },
        "charging": {
            "chargeType": " Standard ",
            "startThreshold": 40,
            "endThreshold": 80
        },
        "customTop": "keep-me"
    }"#;

    let from_profile: ucc_core::UccProfile =
        serde_json::from_str(profile_json).expect("UccProfile must accept null defaults");
    assert_eq!(from_profile.display.brightness, 100);
    assert_eq!(from_profile.display.refresh_rate, -1);
    assert!(from_profile.webcam.status);
    assert!(from_profile.fan.use_control);
    assert_eq!(from_profile.fan.fan_profile, "fan-balanced");
    assert_eq!(
        from_profile.charging.charge_type,
        Some(ucc_core::ChargeType::Standard)
    );

    let from_dto = ucc_core::LegacyProfileDto::parse_json(profile_json)
        .expect("LegacyProfileDto must accept null defaults, bare odmProfile/odmPowerLimits, nested charging");
    assert_eq!(from_dto.display.brightness, 100);
    assert_eq!(from_dto.display.refresh_rate, -1);
    assert!(from_dto.webcam.status);
    assert!(from_dto.fan.use_control);
    assert_eq!(from_dto.fan.fan_profile, "fan-balanced");
    assert_eq!(from_dto.odm_profile_name.as_deref(), Some("balanced"));
    assert_eq!(from_dto.odm_power_limits, vec![35, 45]);
    assert_eq!(from_dto.keyboard.keyboard_profile_id, "kbd-1");
    assert_eq!(
        from_dto.keyboard.extra.get("customKey"),
        Some(&serde_json::json!(7))
    );
    assert_eq!(
        from_dto.extra.get("customTop"),
        Some(&serde_json::json!("keep-me"))
    );
    assert_eq!(
        from_dto.charging.charge_type,
        Some(ucc_core::ChargeType::Standard)
    );
    assert_eq!(from_dto.charging.start_threshold, Some(40));
    assert_eq!(from_dto.charging.end_threshold, Some(80));

    let fan_profile: ucc_core::FanProfile = serde_json::from_str(
        r#"{"id":"f1","name":"F1","tableCPU":null,"tableGPU":null,"tablePump":null,"tableWaterCoolerFan":null}"#,
    )
    .expect("FanProfile must accept null tables");
    assert!(fan_profile.table_cpu.is_empty());

    let curve: ucc_core::FanCurve =
        serde_json::from_str(r#"{"points":null}"#).expect("FanCurve must accept null points");
    assert!(curve.points.is_empty());

    let exp: ucc_core::ExperimentalSettings =
        serde_json::from_str(r#"{"modeButton0x00b0Action":null,"hotkeyActions":null}"#)
            .expect("ExperimentalSettings must accept null fields");
    assert_eq!(exp.mode_button_0x00b0_action, "firmware");
    assert!(exp.hotkey_actions.is_empty());

    let legacy_settings: ucc_core::LegacySettingsDto = serde_json::from_str(
        r#"{"fahrenheit":null,"stateMap":null,"profiles":null,"customKeyboardProfiles":null,"customFanProfiles":null,"cpuSettingsEnabled":null,"fanControlEnabled":null,"keyboardBacklightControlSupported":null,"keyboardLayout":null,"experimental":null}"#,
    )
    .expect("LegacySettingsDto must accept null fields");
    assert!(legacy_settings.cpu_settings_enabled);
    assert!(legacy_settings.fan_control_enabled);
    assert!(legacy_settings.keyboard_backlight_control_supported);
    assert_eq!(legacy_settings.keyboard_layout, "auto");
    assert_eq!(
        legacy_settings.experimental.mode_button_0x00b0_action,
        "firmware"
    );
}

#[test]
fn regression_experimental_settings_preserves_unknown_v1_1_extra_fields() {
    let raw = json!({
        "modeButton0x00b0Action": "cycle_profiles",
        "v11ManualPwmLeaseSecs": 30,
        "v11StorageDrainThreshold": 60
    });
    let parsed: ExperimentalSettings = serde_json::from_value(raw).expect("parse with extra");
    assert_eq!(parsed.mode_button_0x00b0_action, "cycle_profiles");
    assert_eq!(parsed.extra.get("v11ManualPwmLeaseSecs"), Some(&json!(30)));
    assert_eq!(
        parsed.extra.get("v11StorageDrainThreshold"),
        Some(&json!(60))
    );
    assert!(parsed.validate().is_ok());

    let rt = serde_json::to_value(&parsed).expect("serialize with extra");
    assert_eq!(rt["modeButton0x00b0Action"], "cycle_profiles");
    assert_eq!(rt["v11ManualPwmLeaseSecs"], 30);
    assert_eq!(rt["v11StorageDrainThreshold"], 60);
}

#[test]
fn regression_extra_maps_reject_shadowing_known_keys_and_legacy_settings_dto_preserves_extra() {
    for reserved in ["modeButton0x00b0Action", "hotkeyActions"] {
        let mut exp = ExperimentalSettings::default();
        exp.extra
            .insert(reserved.to_string(), json!("shadowed_value"));
        assert!(
            exp.validate().is_err(),
            "ExperimentalSettings::validate must reject reserved extra key '{reserved}'"
        );
    }

    for reserved in ["id", "fan", "nvidiaDynamicBoostW", "chargeStartThreshold"] {
        let mut prof = UccProfile::new("p1", "P1");
        prof.extra.insert(reserved.to_string(), json!(1));
        assert!(
            prof.validate().is_err(),
            "UccProfile::validate must reject reserved extra key '{reserved}'"
        );
    }

    for reserved in [
        "keyboardProfileName",
        "keyboardProfileId",
        "keyboardProfileData",
    ] {
        let mut prof = UccProfile::new("p1", "P1");
        prof.keyboard.extra.insert(reserved.to_string(), json!("x"));
        assert!(
            prof.validate().is_err(),
            "UccProfile::validate must reject reserved keyboard.extra key '{reserved}'"
        );
    }

    let raw_settings = json!({
        "platformBackend": "uwcc",
        "waterCoolerEnabled": true,
        "fnLockEnabled": true,
        "futureV11Flag": "keep-me"
    });
    let dto: ucc_core::LegacySettingsDto =
        serde_json::from_value(raw_settings).expect("deserialize LegacySettingsDto with extra");
    let rt = serde_json::to_value(&dto).expect("serialize LegacySettingsDto with extra");
    assert_eq!(rt["platformBackend"], "uwcc");
    assert_eq!(rt["waterCoolerEnabled"], true);
    assert_eq!(rt["fnLockEnabled"], true);
    assert_eq!(rt["futureV11Flag"], "keep-me");
}

#[test]
fn ha11_table_pump_accepts_finite_fractional_temperatures_and_rejects_non_numeric() {
    let raw_profile = r#"{
        "id": "p-float-pump",
        "name": "Float Pump",
        "fan": {
            "tablePump": [
                {"temp": 20, "speed": 1},
                {"temp": 65.01210653753026, "speed": 2},
                {"temp": 79.93088739546089, "speed": 3}
            ]
        }
    }"#;
    let prof: UccProfile = serde_json::from_str(raw_profile).expect("fractional tablePump temp");
    assert_eq!(
        prof.fan.table_pump,
        vec![
            PumpPoint::new(20, 1),
            PumpPoint::new(65, 2),
            PumpPoint::new(80, 3),
        ]
    );
    assert!(prof.validate().is_ok());

    let legacy: ucc_core::LegacyProfileDto =
        serde_json::from_str(raw_profile).expect("legacy DTO fractional tablePump temp");
    let converted = legacy.into_profile().expect("legacy DTO conversion");
    assert_eq!(converted.fan.table_pump, prof.fan.table_pump);

    // Non-numeric temp must still fail closed.
    let bad = r#"{"temp": "not-a-number", "speed": 1}"#;
    assert!(serde_json::from_str::<PumpPoint>(bad).is_err());

    // V12 speed=4 remains forbidden even with fractional temp.
    let bad_v12 = r#"{"id":"p","name":"P","fan":{"tablePump":[{"temp":65.4,"speed":4}]}}"#;
    assert!(serde_json::from_str::<UccProfile>(bad_v12).is_err());
}
