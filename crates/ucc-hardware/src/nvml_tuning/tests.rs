// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn gpu_tuning_state_serializes_camel_case_contract() {
    let state = GpuTuningState::unsupported();
    let json: serde_json::Value = serde_json::to_value(&state).expect("serialize GpuTuningState");
    assert_eq!(json["supported"], false);
    assert_eq!(json["vfCurveSupported"], false);
    assert_eq!(json["coreOffsetMhz"], 0);
    assert_eq!(json["coreOffsetMinMhz"], DEFAULT_CORE_OFFSET_MIN_MHZ);
    assert_eq!(json["coreOffsetMaxMhz"], DEFAULT_CORE_OFFSET_MAX_MHZ);
    assert_eq!(json["memOffsetMhz"], 0);
    assert_eq!(json["memOffsetMinMhz"], DEFAULT_MEM_OFFSET_MIN_MHZ);
    assert_eq!(json["memOffsetMaxMhz"], DEFAULT_MEM_OFFSET_MAX_MHZ);
    assert_eq!(json["lockedClocksEnabled"], false);
    assert!(json["vfCurve"].is_array());
}

#[test]
fn gpu_tuning_request_deserializes_camel_case_fields() {
    let payload = r#"{
        "coreOffsetMhz": 100,
        "memOffsetMhz": 500,
        "lockedMinMhz": 1200,
        "lockedMaxMhz": 2400,
        "resetLockedClocks": false,
        "powerLimitMw": 150000,
        "undervoltFlatten": { "boostOffsetMhz": 150, "maxVoltageMv": 900 },
        "vfOffsets": [{ "index": 2, "offsetMhz": 75 }]
    }"#;
    let req: GpuTuningRequest = serde_json::from_str(payload).expect("deserialize request");
    assert_eq!(req.core_offset_mhz, Some(100));
    assert_eq!(req.mem_offset_mhz, Some(500));
    assert_eq!(req.locked_min_mhz, Some(1200));
    assert_eq!(req.locked_max_mhz, Some(2400));
    assert_eq!(req.reset_locked_clocks, Some(false));
    assert_eq!(req.power_limit_mw, Some(150000));
    assert_eq!(
        req.undervolt_flatten,
        Some(UndervoltFlattenRequest {
            boost_offset_mhz: 150,
            max_voltage_mv: 900,
        })
    );
    assert_eq!(
        req.vf_offsets,
        Some(vec![VfOffsetUpdate {
            index: 2,
            offset_mhz: 75
        }])
    );
}

#[test]
fn undervolt_flatten_boosts_below_target_and_flattens_above() {
    let curve = vec![
        VfCurvePoint {
            index: 0,
            freq_mhz: 1200,
            voltage_mv: 750,
            offset_mhz: 0,
        },
        VfCurvePoint {
            index: 1,
            freq_mhz: 1800,
            voltage_mv: 900,
            offset_mhz: 0,
        },
        VfCurvePoint {
            index: 2,
            freq_mhz: 2050,
            voltage_mv: 975,
            offset_mhz: 0,
        },
        VfCurvePoint {
            index: 3,
            freq_mhz: 2250,
            voltage_mv: 1050,
            offset_mhz: 0,
        },
    ];
    let updates = compute_undervolt_flatten_offsets(
        &curve,
        UndervoltFlattenRequest {
            boost_offset_mhz: 150,
            max_voltage_mv: 900,
        },
    );
    assert_eq!(updates.len(), 4);
    // Anchor is 900mV @ 1800MHz + 150 = 1950MHz
    assert_eq!(
        updates[0],
        VfOffsetUpdate {
            index: 0,
            offset_mhz: 150
        }
    );
    assert_eq!(
        updates[1],
        VfOffsetUpdate {
            index: 1,
            offset_mhz: 150
        }
    );
    // 2050 -> 1950 = -100MHz; 2250 -> 1950 = -300MHz
    assert_eq!(
        updates[2],
        VfOffsetUpdate {
            index: 2,
            offset_mhz: -100
        }
    );
    assert_eq!(
        updates[3],
        VfOffsetUpdate {
            index: 3,
            offset_mhz: -300
        }
    );
}

#[test]
fn undervolt_flatten_handles_empty_curve() {
    let updates = compute_undervolt_flatten_offsets(
        &[],
        UndervoltFlattenRequest {
            boost_offset_mhz: 150,
            max_voltage_mv: 900,
        },
    );
    assert!(updates.is_empty());
}

#[test]
fn undervolt_flatten_returns_empty_when_max_voltage_below_curve() {
    let curve = vec![
        VfCurvePoint {
            index: 0,
            freq_mhz: 1200,
            voltage_mv: 750,
            offset_mhz: 0,
        },
        VfCurvePoint {
            index: 1,
            freq_mhz: 1800,
            voltage_mv: 900,
            offset_mhz: 0,
        },
    ];
    let updates = compute_undervolt_flatten_offsets(
        &curve,
        UndervoltFlattenRequest {
            boost_offset_mhz: 150,
            max_voltage_mv: 500,
        },
    );
    assert!(updates.is_empty());
}

#[test]
fn undervolt_flatten_preserves_input_order() {
    let curve = vec![
        VfCurvePoint {
            index: 2,
            freq_mhz: 2050,
            voltage_mv: 975,
            offset_mhz: 0,
        },
        VfCurvePoint {
            index: 0,
            freq_mhz: 1200,
            voltage_mv: 750,
            offset_mhz: 0,
        },
        VfCurvePoint {
            index: 1,
            freq_mhz: 1800,
            voltage_mv: 900,
            offset_mhz: 0,
        },
    ];
    let updates = compute_undervolt_flatten_offsets(
        &curve,
        UndervoltFlattenRequest {
            boost_offset_mhz: 150,
            max_voltage_mv: 900,
        },
    );
    assert_eq!(
        updates,
        vec![
            VfOffsetUpdate {
                index: 2,
                offset_mhz: -100,
            },
            VfOffsetUpdate {
                index: 0,
                offset_mhz: 150,
            },
            VfOffsetUpdate {
                index: 1,
                offset_mhz: 150,
            },
        ]
    );
}

#[test]
fn locked_clock_range_validation_rejects_invalid_bounds() {
    assert!(validate_locked_clock_range(210, 2400).is_ok());
    assert!(validate_locked_clock_range(0, 2400).is_err());
    assert!(validate_locked_clock_range(1, 1).is_err());
    assert!(validate_locked_clock_range(2400, 1200).is_err());
    assert!(validate_locked_clock_range(u32::MAX, u32::MAX).is_err());
    assert!(validate_locked_clock_range_with_max(210, 2800, 2700).is_err());
    assert!(validate_locked_clock_range_with_max(210, 2700, 2700).is_ok());
}

#[test]
fn clock_offset_validation_rejects_out_of_bounds_values() {
    assert!(validate_clock_offset(0, -500, 500).is_ok());
    assert!(validate_clock_offset(-500, -500, 500).is_ok());
    assert!(validate_clock_offset(500, -500, 500).is_ok());
    assert!(validate_clock_offset(501, -500, 500).is_err());
    assert!(validate_clock_offset(-501, -500, 500).is_err());
    assert!(validate_clock_offset(i32::MAX, -500, 500).is_err());
    assert!(validate_clock_offset(i32::MIN, -500, 500).is_err());
    assert!(validate_clock_offset(0, 100, -100).is_err());
}

#[test]
fn nvapi_struct_versions_and_helpers_match_expected_layouts() {
    use super::nvapi_vf_types::*;
    let info = ClockClientClkVfPointsInfoV1::boxed_default();
    assert_eq!(info.version >> 16, 1);
    assert_eq!(
        info.version & 0xFFFF,
        std::mem::size_of::<ClockClientClkVfPointsInfoV1>() as u32 & 0xFFFF
    );
    let status = ClockClientClkVfPointsStatusV3::boxed_with_mask([0b111, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(status.version >> 16, 3);
    let ctrl = ClockClientClkVfPointsControlV1::boxed_with_mask([0b111, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(ctrl.version >> 16, 1);
    let reg = NvGpuRegisterOpDataV1::boxed_read(REG_OFFSET_BLACKWELL_HOTSPOT_AGGREGATED);
    assert_eq!(reg.op_count, 1);
    assert_eq!(reg.op[0].offset, REG_OFFSET_BLACKWELL_HOTSPOT_AGGREGATED);
    assert_eq!(parse_gddr_temp(0x28), Some(40));
    assert_eq!(parse_gddr_temp(0x50), Some(120));
    assert_eq!(parse_gddr_temp(0x10), None);
}

#[test]
fn vf_curve_build_validate_and_zero() {
    use super::nvapi_vf_types::*;
    let mut info = ClockClientClkVfPointsInfoV1::boxed_default();
    info.vf_points_mask = [0b111, 0, 0, 0, 0, 0, 0, 0];
    info.vf_points[0] = ClockClientClkVfPointInfoV1 {
        type_: CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG,
        b_voltage_based: 1,
        rsvd: [0; 16],
    };
    info.vf_points[1] = ClockClientClkVfPointInfoV1 {
        type_: CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG,
        b_voltage_based: 1,
        rsvd: [0; 16],
    };
    info.vf_points[2] = ClockClientClkVfPointInfoV1 {
        type_: 1,
        b_voltage_based: 0,
        rsvd: [0; 16],
    };

    let mut status = ClockClientClkVfPointsStatusV3::boxed_with_mask(info.vf_points_mask);
    status.b_vf_tuple_base_supported = 1;
    status.vf_points[0].vf_tuple_base = ClockClientClkVfPointTupleV1 {
        freq_khz: 1_500_000,
        voltage_uv: 800_000,
        rsvd: [0; 32],
    };
    status.vf_points[1].vf_tuple_base = ClockClientClkVfPointTupleV1 {
        freq_khz: 2_100_000,
        voltage_uv: 925_000,
        rsvd: [0; 32],
    };

    let mut control = ClockClientClkVfPointsControlV1::boxed_with_mask(info.vf_points_mask);
    control.vf_points[0].data.prog.freq_offset_khz = 120_000;
    let curve = build_vf_curve(&info, &status, &control);
    assert_eq!(curve.len(), 2);
    assert_eq!(curve[0].freq_mhz, 1500);
    assert_eq!(curve[0].voltage_mv, 800);
    assert_eq!(curve[0].offset_mhz, 120);

    let updated = build_curve_control(
        &[VfOffsetUpdate {
            index: 1,
            offset_mhz: -150,
        }],
        &info,
        &status,
        control,
        (-500, 500),
    )
    .unwrap();
    assert_eq!(
        unsafe { updated.vf_points[1].data.prog.freq_offset_khz },
        -150_000
    );
    assert!(build_curve_control(
        &[VfOffsetUpdate {
            index: 2,
            offset_mhz: 0,
        }],
        &info,
        &status,
        updated.clone(),
        (-500, 500),
    )
    .is_err());
    assert!(build_curve_control(
        &[VfOffsetUpdate {
            index: 0,
            offset_mhz: 600,
        }],
        &info,
        &status,
        updated.clone(),
        (-500, 500),
    )
    .is_err());

    let zeroed = zero_curve_control(&info, updated);
    assert_eq!(unsafe { zeroed.vf_points[0].data.prog.freq_offset_khz }, 0);
    assert_eq!(unsafe { zeroed.vf_points[1].data.prog.freq_offset_khz }, 0);
}
