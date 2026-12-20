// SPDX-License-Identifier: GPL-3.0-or-later

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use ucc_hardware::windows_wmi::{
    decode_ec_read_byte, encode_ec_read_arg, encode_ec_write_arg, feature_requirement,
    feature_support, AcpiWmiCommand, DriverRequirement, WmiFeature, WINDOWS_WMI_CAPABILITY_MATRIX,
    WMI_CLASS_ACPI_TEST, WMI_EC_READ_FLAG, WMI_METHOD_GET_SET_ULONG, WMI_METHOD_ID_EC_RW,
    WMI_NAMESPACE,
};
use ucc_hardware::{
    ec_reg, MockWmiEcTransport, PlatformBackend, PlatformBackendKind, PlatformError,
    WindowsWmiEcBackend, WmiEcOp, WmiEcTransport, WmiPlatformLimits,
};

#[test]
fn acpi_wmi_command_64bit_encoding_decoding_round_trips() {
    assert_eq!(WMI_NAMESPACE, r"root\WMI");
    assert_eq!(WMI_CLASS_ACPI_TEST, "AcpiTest_MULong");
    assert_eq!(WMI_METHOD_GET_SET_ULONG, "GetSetULong");

    let read_cmd = AcpiWmiCommand::ReadEcByte {
        addr: ec_reg::CPU_TEMP_C,
    };
    let read_arg = read_cmd.encode_arg();
    assert_eq!(read_arg, encode_ec_read_arg(ec_reg::CPU_TEMP_C));
    assert_eq!(read_arg, u64::from(ec_reg::CPU_TEMP_C) | WMI_EC_READ_FLAG);
    assert_eq!(AcpiWmiCommand::decode_arg(read_arg), read_cmd);
    assert_eq!(read_cmd.method_id(), WMI_METHOD_ID_EC_RW);

    let write_cmd = AcpiWmiCommand::WriteEcByte {
        addr: ec_reg::CPU_FAN_DUTY,
        val: 0xC8,
    };
    let write_arg = write_cmd.encode_arg();
    assert_eq!(write_arg, encode_ec_write_arg(ec_reg::CPU_FAN_DUTY, 0xC8));
    assert_eq!(write_arg, u64::from(ec_reg::CPU_FAN_DUTY) | (0xC8u64 << 16));
    assert_eq!(write_arg & WMI_EC_READ_FLAG, 0);
    assert_eq!(AcpiWmiCommand::decode_arg(write_arg), write_cmd);

    // Upper status bits from firmware return values must be masked out.
    assert_eq!(decode_ec_read_byte(0xFFFF_DEAD_BEEF_004A), 0x4A);
    assert_eq!(decode_ec_read_byte(0x0000_0000_0000_0000), 0x00);
    assert_eq!(decode_ec_read_byte(0x0000_0000_0000_00FF), 0xFF);

    // Boundary register addresses (0x0000 and 0xFFFF) round-trip cleanly.
    for addr in [0x0000u16, 0x0740, 0x07B9, 0x1809, 0xFFFF] {
        let r = AcpiWmiCommand::ReadEcByte { addr };
        assert_eq!(AcpiWmiCommand::decode_arg(r.encode_arg()), r);
        for val in [0x00u8, 0x01, 0x7F, 0xFF] {
            let w = AcpiWmiCommand::WriteEcByte { addr, val };
            assert_eq!(AcpiWmiCommand::decode_arg(w.encode_arg()), w);
        }
    }
}

#[test]
fn ev_whql_vs_driverless_capability_matrix_and_guards() {
    assert_eq!(WINDOWS_WMI_CAPABILITY_MATRIX.len(), 13);

    let driverless = [
        WmiFeature::TempSensors,
        WmiFeature::PerfProfile,
        WmiFeature::TdpPl1Pl2Pl4,
        WmiFeature::CtgpDynamicBoost,
        WmiFeature::ChargeThresholds,
        WmiFeature::FnLock,
        WmiFeature::WebcamSwitch,
        WmiFeature::LightbarPower,
    ];
    let ev_whql = [
        WmiFeature::FanControl,
        WmiFeature::FanBoost,
        WmiFeature::OemMethodPwup,
        WmiFeature::OemMethodSmrw,
        WmiFeature::RawEcArbitraryIo,
    ];

    let transport = Arc::new(MockWmiEcTransport::new(true));
    let backend = WindowsWmiEcBackend::new(transport, WmiPlatformLimits::default());

    for feat in driverless {
        assert_eq!(
            feature_requirement(feat),
            DriverRequirement::DriverlessWmiAcpi
        );
        let entry = feature_support(feat).expect("driverless feature must be in matrix");
        assert_eq!(entry.requirement, DriverRequirement::DriverlessWmiAcpi);
        assert!(entry.transport_path.contains("wmiacpi.sys"));
        assert!(backend.check_feature_support(feat).is_ok());
    }

    for feat in ev_whql {
        assert_eq!(
            feature_requirement(feat),
            DriverRequirement::SignedOemKmdfEvWhql
        );
        let entry = feature_support(feat).expect("EV/WHQL feature must be in matrix");
        assert_eq!(entry.requirement, DriverRequirement::SignedOemKmdfEvWhql);
        assert!(entry.transport_path.contains("UWACPIDriver.sys"));
        assert!(matches!(
            backend.check_feature_support(feat),
            Err(PlatformError::Unsupported(_))
        ));
    }

    assert!(matches!(
        backend.invoke_oem_pwup(1),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        backend.read_oem_smrw_table(),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn windows_wmi_backend_reads_and_writes_ec_within_bounds() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(ec_reg::CPU_TEMP_C, 61);
    transport.set_reg(ec_reg::GPU_TEMP_C, 54);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());
    assert_eq!(backend.kind(), PlatformBackendKind::WindowsWmi);
    assert!(backend.is_available());
    assert_eq!(backend.read_fan_temp(0).unwrap(), 61);
    assert_eq!(backend.read_fan_temp(1).unwrap(), 54);
    assert!(matches!(
        backend.read_fan_temp(2),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Zero temperature reading maps to SensorUnavailable.
    transport.set_reg(ec_reg::CPU_TEMP_C, 0);
    assert!(matches!(
        backend.read_fan_temp(0),
        Err(PlatformError::SensorUnavailable(0))
    ));
    transport.set_reg(ec_reg::GPU_TEMP_C, 0);
    assert!(matches!(
        backend.read_fan_temp(1),
        Err(PlatformError::SensorUnavailable(1))
    ));

    // C03 / M16.WIN-PREVIEW-SAFETY: manual fan writes fail closed in preview with 0 EC writes.
    assert!(!backend.capabilities().device.fan_control);
    let ops_before_fan_writes = transport.ops().len();
    for (fan_idx, pct) in [(0usize, 50u8), (1, 100), (0, 101), (2, 50)] {
        assert!(matches!(
            backend.set_fan_speed_percent(fan_idx, pct),
            Err(PlatformError::Unsupported(_))
        ));
    }
    let curve = ucc_hardware::uwcc::RamFanCurve::balanced_default();
    assert!(matches!(
        backend.apply_ramfan_curve(&curve),
        Err(PlatformError::Unsupported(msg))
            if msg == ucc_hardware::windows_wmi::WINDOWS_PREVIEW_FAN_FAIL_CLOSED_MSG
    ));
    assert_eq!(transport.ops().len(), ops_before_fan_writes);
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), None);
    assert_eq!(transport.get_reg(ec_reg::CPU_FAN_DUTY), None);
    assert_eq!(transport.get_reg(ec_reg::GPU_FAN_DUTY), None);

    // Fan duty telemetry readback and set_fans_auto remain operational.
    transport.set_reg(ec_reg::CPU_FAN_DUTY, 100);
    transport.set_reg(ec_reg::GPU_FAN_DUTY, 200);
    assert_eq!(backend.read_fan_speed_percent(0).unwrap(), 50);
    assert_eq!(backend.read_fan_speed_percent(1).unwrap(), 100);

    transport.set_reg(ec_reg::FAN_MANUAL_MODE, 0x80);
    backend.set_fans_auto().unwrap();
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0));

    backend.set_perf_profile(3).unwrap();
    assert_eq!(backend.read_perf_profile().unwrap(), 3);
    assert!(matches!(
        backend.set_perf_profile(0),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_perf_profile(4),
        Err(PlatformError::InvalidArgument(_))
    ));

    // TDP PL1/PL2/PL4 bounds enforcement.
    assert_eq!(backend.read_tdp_limits(0).unwrap(), (15, 90));
    assert_eq!(backend.read_tdp_limits(1).unwrap(), (20, 120));
    assert_eq!(backend.read_tdp_limits(2).unwrap(), (25, 140));
    assert!(matches!(
        backend.read_tdp_limits(3),
        Err(PlatformError::InvalidArgument(_))
    ));

    backend.set_tdp(0, 45).unwrap();
    backend.set_tdp(1, 80).unwrap();
    backend.set_tdp(2, 110).unwrap();
    assert_eq!(backend.read_tdp(0).unwrap(), 45);
    assert_eq!(backend.read_tdp(1).unwrap(), 80);
    assert_eq!(backend.read_tdp(2).unwrap(), 110);
    assert!(matches!(
        backend.set_tdp(0, 14),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_tdp(0, 200),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_tdp(3, 50),
        Err(PlatformError::InvalidArgument(_))
    ));

    backend.set_mode_enable(true).unwrap();
    assert_eq!(
        transport.get_reg(ec_reg::AP_OEM),
        Some(ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT)
    );
    backend.set_mode(2).unwrap();
    assert_eq!(transport.get_reg(ec_reg::PERF_MODE), Some(2));
    assert!(matches!(
        backend.set_mode(-1),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_mode(256),
        Err(PlatformError::InvalidArgument(_))
    ));
}

#[test]
fn manual_fan_write_fails_closed_preserving_existing_fan_mode_bits() {
    // C03 / M16.WIN-PREVIEW-SAFETY: manual fan control fails closed before touching EC registers.
    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(ec_reg::FAN_MANUAL_MODE, 0);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());
    assert!(!backend.capabilities().device.fan_control);

    let err = backend.set_fan_speed_percent(0, 75);
    assert!(matches!(err, Err(PlatformError::Unsupported(_))));
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0));
    assert!(transport.ops().is_empty());

    // Previously set UFME (BIT(7) = 0x80) + FAN_BOOST (BIT(6) = 0x40) remain untouched with 0 writes.
    transport.set_reg(ec_reg::FAN_MANUAL_MODE, 0xC0);
    let err2 = backend.set_fan_speed_percent(0, 80);
    assert!(matches!(err2, Err(PlatformError::Unsupported(_))));
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0xC0));
    assert!(transport.ops().is_empty());
}

#[test]
fn extended_controls_charge_thresholds_switches_boost_and_ctgp() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    // Charge thresholds validation: bounds 20..=100 and start < end.
    assert!(matches!(
        backend.set_charge_thresholds(19, 80),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_charge_thresholds(80, 101),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_charge_thresholds(80, 80),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_charge_thresholds(90, 70),
        Err(PlatformError::InvalidArgument(_))
    ));

    backend.set_charge_thresholds(40, 80).unwrap();
    assert_eq!(transport.get_reg(ec_reg::CHARGE_START_THRESHOLD), Some(40));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_END_THRESHOLD), Some(80));
    assert_eq!(backend.read_charge_thresholds().unwrap(), (40, 80));

    // Rollback start threshold if writing end threshold fails.
    transport.set_fail_write_reg(Some(ec_reg::CHARGE_END_THRESHOLD));
    assert!(matches!(
        backend.set_charge_thresholds(50, 90),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_START_THRESHOLD), Some(40));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_END_THRESHOLD), Some(80));
    transport.set_fail_write_reg(None);

    // Fn-Lock (0x074E BIT(4) RMW, preserving other bits).
    transport.set_reg(ec_reg::FN_LOCK, 0xA5);
    assert!(!backend.read_fn_lock().unwrap());
    backend.set_fn_lock(true).unwrap();
    assert_eq!(transport.get_reg(ec_reg::FN_LOCK), Some(0xB5));
    assert!(backend.read_fn_lock().unwrap());
    backend.set_fn_lock(false).unwrap();
    assert_eq!(transport.get_reg(ec_reg::FN_LOCK), Some(0xA5));
    assert!(!backend.read_fn_lock().unwrap());

    // Webcam switch (both helper methods and PlatformBackend trait methods).
    backend.set_webcam_switch(true).unwrap();
    assert_eq!(transport.get_reg(ec_reg::WEBCAM_SWITCH), Some(1));
    assert!(backend.read_webcam_switch().unwrap());
    assert!(backend.read_webcam().unwrap());
    backend.set_webcam(false).unwrap();
    assert_eq!(transport.get_reg(ec_reg::WEBCAM_SWITCH), Some(0));
    assert!(!backend.read_webcam().unwrap());

    // Lightbar power (0x0748 BIT(0) APP_EXISTS + inverted BIT(2) S0_OFF, preserving other bits).
    transport.set_reg(ec_reg::LIGHTBAR_POWER, 0x40);
    backend.set_lightbar_power(true).unwrap();
    assert_eq!(transport.get_reg(ec_reg::LIGHTBAR_POWER), Some(0x41));
    assert!(backend.read_lightbar_power().unwrap());
    backend.set_lightbar_power(false).unwrap();
    assert_eq!(transport.get_reg(ec_reg::LIGHTBAR_POWER), Some(0x45));
    assert!(!backend.read_lightbar_power().unwrap());

    // F-32 / M16.WIN-PREVIEW-SAFETY: set_fan_boost(true) fails closed with Unsupported when
    // caps.device.fan_control == false, while set_fan_boost(false) clears BIT(6) preserving 0x90.
    transport.set_reg(ec_reg::FAN_BOOST, 0x90);
    assert!(!backend.read_fan_boost().unwrap());
    assert!(matches!(
        backend.set_fan_boost(true),
        Err(PlatformError::Unsupported(_))
    ));
    assert_eq!(transport.get_reg(ec_reg::FAN_BOOST), Some(0x90));
    transport.set_reg(ec_reg::FAN_BOOST, 0xD0);
    assert!(backend.read_fan_boost().unwrap());
    backend.set_fan_boost(false).unwrap();
    assert_eq!(transport.get_reg(ec_reg::FAN_BOOST), Some(0x90));
    assert!(!backend.read_fan_boost().unwrap());

    // cTGP offset & Dynamic Boost (with 0x0743 ctrl latch and 0x0745 TPP target).
    backend.set_ctgp_offset_watts(15).unwrap();
    assert_eq!(transport.get_reg(ec_reg::CTGP_OFFSET_WATTS), Some(15));
    assert_eq!(transport.get_reg(0x0743).unwrap_or(0) & 0x05, 0x04);
    assert_eq!(backend.read_ctgp_offset_watts().unwrap(), 15);

    backend.set_dynamic_boost_watts(25).unwrap();
    assert_eq!(transport.get_reg(ec_reg::DYNAMIC_BOOST_WATTS), Some(25));
    assert_eq!(transport.get_reg(0x0745), Some(0xFF));
    assert_eq!(transport.get_reg(0x0743).unwrap_or(0) & 0x03, 0x03);
    assert_eq!(backend.read_dynamic_boost_watts().unwrap(), 25);

    backend.set_dynamic_boost_watts(0).unwrap();
    assert_eq!(transport.get_reg(ec_reg::DYNAMIC_BOOST_WATTS), Some(0));
    assert_eq!(transport.get_reg(0x0745), Some(0x00));
    assert_eq!(transport.get_reg(0x0743).unwrap_or(0) & 0x03, 0x01);
    assert_eq!(backend.read_dynamic_boost_watts().unwrap(), 0);

    // read_pwup_level decodes 0x07C7 BIT(4..2) (0..=7); absolute PlatformBackend cTGP fails closed.
    transport.set_reg(0x07C7, 4 << 2);
    assert_eq!(PlatformBackend::read_pwup_level(&backend).unwrap(), 4);
    assert!(matches!(
        PlatformBackend::read_ctgp_watts(&backend),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        PlatformBackend::set_ctgp_watts(&backend, 150),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn fault_injection_unavailable_transport_and_poisoned_mutex_recovery() {
    let transport = Arc::new(MockWmiEcTransport::new(false));
    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    assert!(!backend.is_available());
    assert!(matches!(
        backend.read_fan_temp(0),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_tdp(0, 45),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_charge_thresholds(40, 80),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        transport.call_wmi_method(WMI_METHOD_ID_EC_RW, encode_ec_read_arg(ec_reg::CPU_TEMP_C)),
        Err(PlatformError::Unavailable)
    ));

    // Re-enable transport and verify WMI method recording works.
    transport.set_available(true);
    let read_arg = encode_ec_read_arg(ec_reg::CPU_TEMP_C);
    assert_eq!(
        transport
            .call_wmi_method(WMI_METHOD_ID_EC_RW, read_arg)
            .unwrap(),
        0
    );
    assert!(transport.ops().contains(&WmiEcOp::CallMethod {
        method_id: WMI_METHOD_ID_EC_RW,
        arg: read_arg,
    }));

    // Poison the internal register mutex and verify panic-free recovery.
    transport.set_reg(ec_reg::CPU_TEMP_C, 58);
    let poison_result = catch_unwind(AssertUnwindSafe(|| {
        transport.update_regs(|regs| {
            regs.insert(ec_reg::GPU_TEMP_C, 49);
            panic!("intentional mutex poison");
        });
    }));
    assert!(poison_result.is_err());

    // Subsequent reads and writes must recover the poisoned lock without panicking.
    assert_eq!(backend.read_fan_temp(0).unwrap(), 58);
    assert_eq!(backend.read_fan_temp(1).unwrap(), 49);
    // F-32: set_fan_boost(true) fails closed in preview; set_fan_boost(false) safely clears BIT(6).
    transport.set_reg(ec_reg::FAN_BOOST, ec_reg::FAN_BOOST_BIT);
    assert!(matches!(
        backend.set_fan_boost(true),
        Err(PlatformError::Unsupported(_))
    ));
    backend.set_fan_boost(false).unwrap();
    assert!(!backend.read_fan_boost().unwrap());
}

#[test]
fn windows_wmi_backend_webcam_and_ec_switch_write_failures() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    // Seed initial register state so we can confirm failed writes leave state intact.
    transport.set_reg(ec_reg::PL1_WATTS, 35);
    transport.set_reg(ec_reg::PL2_WATTS, 55);
    transport.set_reg(ec_reg::PL4_WATTS, 75);
    transport.set_reg(ec_reg::FAN_MANUAL_MODE, 0);
    transport.set_reg(ec_reg::CPU_FAN_DUTY, 40);
    transport.set_reg(ec_reg::GPU_FAN_DUTY, 40);
    transport.set_reg(ec_reg::CHARGE_START_THRESHOLD, 40);
    transport.set_reg(ec_reg::CHARGE_END_THRESHOLD, 80);
    transport.set_reg(ec_reg::FN_LOCK, 0);
    transport.set_reg(ec_reg::WEBCAM_SWITCH, 1);
    transport.set_reg(ec_reg::LIGHTBAR_POWER, 0);
    transport.set_reg(ec_reg::FAN_BOOST, 0);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    // set_tdp write failures across PL1/PL2/PL4.
    for (idx, reg, watts, prev) in [
        (0, ec_reg::PL1_WATTS, 45, 35u8),
        (1, ec_reg::PL2_WATTS, 65, 55u8),
        (2, ec_reg::PL4_WATTS, 95, 75u8),
    ] {
        transport.set_fail_write_reg(Some(reg));
        assert!(matches!(
            backend.set_tdp(idx, watts),
            Err(PlatformError::Unavailable)
        ));
        assert_eq!(transport.get_reg(reg), Some(prev));
    }

    // C03 / M16.WIN-PREVIEW-SAFETY: set_fan_speed_percent fails closed with Unsupported and 0 EC writes.
    assert!(!backend.capabilities().device.fan_control);
    let ops_before_fan_writes = transport.ops().len();
    transport.set_fail_write_reg(Some(ec_reg::FAN_MANUAL_MODE));
    assert!(matches!(
        backend.set_fan_speed_percent(0, 60),
        Err(PlatformError::Unsupported(_))
    ));
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0));
    assert_eq!(transport.get_reg(ec_reg::CPU_FAN_DUTY), Some(40));

    transport.set_fail_write_reg(Some(ec_reg::GPU_FAN_DUTY));
    assert!(matches!(
        backend.set_fan_speed_percent(1, 70),
        Err(PlatformError::Unsupported(_))
    ));
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0));
    assert_eq!(transport.get_reg(ec_reg::GPU_FAN_DUTY), Some(40));
    assert_eq!(transport.ops().len(), ops_before_fan_writes);

    // set_charge_thresholds write failure on start register and on end register (with rollback).
    transport.set_fail_write_reg(Some(ec_reg::CHARGE_START_THRESHOLD));
    assert!(matches!(
        backend.set_charge_thresholds(50, 90),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_START_THRESHOLD), Some(40));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_END_THRESHOLD), Some(80));

    transport.set_fail_write_reg(Some(ec_reg::CHARGE_END_THRESHOLD));
    assert!(matches!(
        backend.set_charge_thresholds(50, 90),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_START_THRESHOLD), Some(40));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_END_THRESHOLD), Some(80));

    // set_fn_lock write failure.
    transport.set_fail_write_reg(Some(ec_reg::FN_LOCK));
    assert!(matches!(
        backend.set_fn_lock(true),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::FN_LOCK), Some(0));

    // set_webcam / set_webcam_switch write failure.
    transport.set_fail_write_reg(Some(ec_reg::WEBCAM_SWITCH));
    assert!(matches!(
        backend.set_webcam(false),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_webcam_switch(false),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::WEBCAM_SWITCH), Some(1));

    // set_lightbar_power write failure.
    transport.set_fail_write_reg(Some(ec_reg::LIGHTBAR_POWER));
    assert!(matches!(
        backend.set_lightbar_power(true),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::LIGHTBAR_POWER), Some(0));

    // F-32: set_fan_boost(true) fails closed with Unsupported; set_fan_boost(false) propagates
    // EC write failure when clearing an active boost bit.
    transport.set_reg(ec_reg::FAN_BOOST, ec_reg::FAN_BOOST_BIT);
    transport.set_fail_write_reg(Some(ec_reg::FAN_BOOST));
    assert!(matches!(
        backend.set_fan_boost(true),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        backend.set_fan_boost(false),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(ec_reg::FAN_BOOST),
        Some(ec_reg::FAN_BOOST_BIT)
    );

    // Clearing failure injection restores writes.
    transport.set_fail_write_reg(None);
    backend.set_webcam(false).unwrap();
    assert_eq!(transport.get_reg(ec_reg::WEBCAM_SWITCH), Some(0));
}

#[test]
fn windows_wmi_backend_unavailable_transport_fail_closed() {
    let transport = Arc::new(MockWmiEcTransport::new(false));
    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    assert!(!backend.is_available());

    // All reads must fail closed with PlatformError::Unavailable.
    assert!(matches!(
        backend.read_fan_temp(0),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_temp(1),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_speed_percent(0),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_speed_percent(1),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_tdp(0),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_tdp(1),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_tdp(2),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_perf_profile(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_webcam(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_webcam_switch(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_charge_thresholds(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fn_lock(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_lightbar_power(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_boost(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_ctgp_offset_watts(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_dynamic_boost_watts(),
        Err(PlatformError::Unavailable)
    ));

    // All writes must fail closed with PlatformError::Unavailable.
    assert!(matches!(
        backend.set_fan_speed_percent(0, 50),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.apply_ramfan_curve(&ucc_hardware::uwcc::RamFanCurve::balanced_default()),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_fans_auto(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_tdp(0, 45),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_perf_profile(2),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_mode_enable(true),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_mode(2),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_webcam(true),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_webcam_switch(false),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_charge_thresholds(40, 80),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_fn_lock(true),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_lightbar_power(true),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_fan_boost(true),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_ctgp_offset_watts(10),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_dynamic_boost_watts(15),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        transport.call_wmi_method(WMI_METHOD_ID_EC_RW, encode_ec_read_arg(ec_reg::CPU_TEMP_C)),
        Err(PlatformError::Unavailable)
    ));

    // Unavailable transport must not record any executed EC operations.
    assert!(transport.ops().is_empty());
}

#[test]
fn charge_thresholds_start_ge_current_end_orders_writes_strips_bit7_and_rolls_back_end() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    // Seed 0x07B9 with CHARGE_CTRL_REACHED (BIT(7) = 0x80) set alongside end = 60%.
    transport.set_reg(ec_reg::CHARGE_START_THRESHOLD, 40);
    transport.set_reg(ec_reg::CHARGE_END_THRESHOLD, 0x80 | 60);
    assert_eq!(backend.read_charge_thresholds().unwrap(), (40, 60));

    // Raising thresholds from (40, 60) -> (70, 90) has start (70) >= current_end (60),
    // so END (0x07B9) must be written before START (0x07D0) with BIT(7) cleared.
    // Injecting a START write failure must roll END back to 60 (with BIT(7) cleared).
    transport.set_fail_write_reg(Some(ec_reg::CHARGE_START_THRESHOLD));
    assert!(matches!(
        backend.set_charge_thresholds(70, 90),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_START_THRESHOLD), Some(40));
    assert_eq!(
        transport.get_reg(ec_reg::CHARGE_END_THRESHOLD).unwrap() & 0x7F,
        60
    );
    assert_eq!(
        transport.get_reg(ec_reg::CHARGE_END_THRESHOLD).unwrap() & 0x80,
        0
    );

    // Succeeding write strips BIT(7) on 0x07B9.
    transport.set_fail_write_reg(None);
    backend.set_charge_thresholds(70, 90).unwrap();
    assert_eq!(transport.get_reg(ec_reg::CHARGE_START_THRESHOLD), Some(70));
    assert_eq!(transport.get_reg(ec_reg::CHARGE_END_THRESHOLD), Some(90));
    assert_eq!(backend.read_charge_thresholds().unwrap(), (70, 90));
}

#[test]
fn windows_wmi_pl4_doubled_scaling_via_0x0727_bit7() {
    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport
        .write_ec_byte(ec_reg::CUSTOM_MODE_ENABLE, ec_reg::CUSTOM_MODE_PL4D_BIT)
        .unwrap();
    transport.write_ec_byte(ec_reg::PL4_WATTS, 210).unwrap();
    let limits = WmiPlatformLimits {
        tdp_limits: [(15, 210), (15, 210), (15, 500)],
        ..WmiPlatformLimits::default()
    };
    let backend = WindowsWmiEcBackend::new(transport.clone(), limits);

    assert_eq!(backend.read_tdp(2).unwrap(), 420);
    backend.set_tdp(2, 420).unwrap();
    assert_eq!(transport.read_ec_byte(ec_reg::PL4_WATTS).unwrap(), 210);
}

#[test]
fn windows_wmi_0x1a_custom_mode_sets_rolls_back_and_clears_ac_shadow_0x07e8() {
    use ucc_hardware::uwcc::uwcc_ec_reg;

    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
    transport.set_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_reg::CUSTOM_MODE_PL4D_BIT);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x18);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, 0x0A);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
    transport.set_reg(uwcc_ec_reg::AP_OEM_6, 0x40);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    // Entering Custom mode via set_tdp sets 0x07E8 BIT(5) while preserving unrelated bits.
    backend.set_tdp(0, 55).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT)
    );

    // Exiting Custom mode via set_fans_auto clears 0x07E8 BIT(5) while preserving 0x0A.
    backend.set_fans_auto().unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A)
    );

    // Failure after latching 0x07E8 during set_tdp rolls 0x07E8 back to 0x0A.
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
    transport.set_fail_write_reg(Some(ec_reg::PL1_WATTS));
    assert!(matches!(
        backend.set_tdp(0, 65),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A)
    );

    // Failure on 0x0706 during set_perf_profile(3) also rolls 0x07E8 back to 0x0A.
    transport.set_fail_write_reg(Some(uwcc_ec_reg::CUSTOM_MODE_0706));
    assert!(matches!(
        backend.set_perf_profile(3),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A)
    );
    transport.set_fail_write_reg(None);

    // set_perf_profile(3) sets 0x07E8 BIT(5); set_perf_profile(2) and (1) clear it.
    backend.set_perf_profile(3).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT)
    );
    backend.set_perf_profile(2).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A)
    );

    backend.set_perf_profile(3).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT)
    );
    backend.set_perf_profile(1).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A)
    );

    // Mid-sequence failures in set_perf_profile(1) and (2) with all 5 registers dirty roll back 0x07E8.
    transport.set_reg(
        uwcc_ec_reg::AP_OEM_6,
        0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
    );
    transport.set_reg(
        ec_reg::CUSTOM_MODE_ENABLE,
        ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT,
    );
    transport.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
        0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
    );
    transport.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_CTRL,
        0x18 | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
    );
    transport.set_reg(ec_reg::FAN_MANUAL_MODE, ec_reg::FAN_MANUAL_MODE_BIT);

    transport.set_fail_write_reg(Some(ec_reg::FAN_MANUAL_MODE));
    assert!(matches!(
        backend.set_perf_profile(1),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT)
    );

    transport.set_fail_write_reg(Some(uwcc_ec_reg::CUSTOM_MODE_CTRL));
    assert!(matches!(
        backend.set_perf_profile(2),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT)
    );
}

#[test]
fn windows_wmi_non_0x1a_set_tdp_latches_ap_oem_and_rolls_back_on_error() {
    use ucc_hardware::uwcc::uwcc_ec_reg;

    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x05);
    transport.set_reg(ec_reg::AP_OEM, 0x10);
    transport.set_reg(ec_reg::PL1_WATTS, 35);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    // Failed write to PL1 rolls back AP_OEM BIT(0) while preserving unrelated bit 0x10.
    transport.set_fail_write_reg(Some(ec_reg::PL1_WATTS));
    assert!(matches!(
        backend.set_tdp(0, 50),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(transport.get_reg(ec_reg::AP_OEM), Some(0x10));
    assert_eq!(transport.get_reg(ec_reg::PL1_WATTS), Some(35));

    // Successful set_tdp latches AP_OEM BIT(0) and writes PL1_WATTS.
    transport.set_fail_write_reg(None);
    backend.set_tdp(0, 50).unwrap();
    assert_eq!(
        transport.get_reg(ec_reg::AP_OEM),
        Some(0x10 | ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT)
    );
    assert_eq!(transport.get_reg(ec_reg::PL1_WATTS), Some(50));

    // When AP_OEM BIT(0) was already set prior to a failing write, rollback preserves it.
    transport.set_fail_write_reg(Some(ec_reg::PL2_WATTS));
    assert!(matches!(
        backend.set_tdp(1, 80),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(ec_reg::AP_OEM),
        Some(0x10 | ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT)
    );
}

#[test]
fn windows_wmi_non_0x1a_read_perf_profile_rejects_out_of_range_codes() {
    use ucc_hardware::uwcc::uwcc_ec_reg;

    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x05);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    for invalid in [0u8, 4, 0xFF] {
        transport.set_reg(ec_reg::PERF_MODE, invalid);
        assert!(
            matches!(backend.read_perf_profile(), Err(PlatformError::Unavailable)),
            "expected Unavailable for invalid PERF_MODE byte {invalid:#x}"
        );
    }

    for valid in [1u8, 2, 3] {
        transport.set_reg(ec_reg::PERF_MODE, valid);
        assert_eq!(backend.read_perf_profile().unwrap(), i32::from(valid));
    }
}

#[test]
fn windows_wmi_wbem_next_timeout_is_strictly_less_than_worker_recv_timeout() {
    use ucc_hardware::windows_wmi::{WBEM_NEXT_TIMEOUT_MS, WMI_WORKER_RECV_TIMEOUT_MS};

    assert_eq!(WBEM_NEXT_TIMEOUT_MS, 2_000);
    assert!(
        WBEM_NEXT_TIMEOUT_MS > 0 && (WBEM_NEXT_TIMEOUT_MS as u64) < WMI_WORKER_RECV_TIMEOUT_MS,
        "WBEM_NEXT_TIMEOUT_MS ({WBEM_NEXT_TIMEOUT_MS}) must be strictly less than worker recv_timeout ({WMI_WORKER_RECV_TIMEOUT_MS})"
    );
}

#[test]
fn windows_wmi_0x1a_set_fans_auto_is_best_effort_and_returns_first_error() {
    use ucc_hardware::uwcc::uwcc_ec_reg;

    let transport = Arc::new(MockWmiEcTransport::new(true));
    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    let seed_0x1a_manual_state = |t: &MockWmiEcTransport| {
        t.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
        t.set_reg(
            uwcc_ec_reg::AP_OEM_6,
            uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
        );
        t.set_reg(
            ec_reg::FAN_MANUAL_MODE,
            ec_reg::FAN_MANUAL_MODE_BIT
                | ec_reg::FAN_BOOST_BIT
                | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                | uwcc_ec_reg::FAN_MODE_TURBO_BIT,
        );
        t.set_reg(
            ec_reg::CUSTOM_MODE_ENABLE,
            ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT,
        );
        t.set_reg(
            uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
            uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
        );
        t.set_reg(
            uwcc_ec_reg::CUSTOM_MODE_CTRL,
            uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
        );
    };

    // Failure on step 1 (AP_OEM_6) must still run step 2 (FAN_MANUAL_MODE) and step 3 (custom mode off).
    seed_0x1a_manual_state(&transport);
    transport.set_fail_write_reg(Some(uwcc_ec_reg::AP_OEM_6));
    assert!(matches!(
        backend.set_fans_auto(),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(ec_reg::FAN_MANUAL_MODE),
        Some(0x00),
        "step 2 (FAN_MANUAL_MODE) must still execute when step 1 fails"
    );
    assert_eq!(
        transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
        Some(ec_reg::CUSTOM_MODE_PL4D_BIT),
        "step 3 (CUME clear) must still execute while preserving PL4D"
    );
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
        Some(0x00),
        "step 3 (CUSTOM_MODE_CTRL clear) must still execute when step 1 fails"
    );

    // Failure on step 2 (FAN_MANUAL_MODE) must still run step 3 (custom mode off) and return step 2's error.
    seed_0x1a_manual_state(&transport);
    transport.set_fail_write_reg(Some(ec_reg::FAN_MANUAL_MODE));
    assert!(matches!(
        backend.set_fans_auto(),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::AP_OEM_6),
        Some(0x00),
        "step 1 (AP_OEM_6) must have succeeded"
    );
    assert_eq!(
        transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
        Some(ec_reg::CUSTOM_MODE_PL4D_BIT),
        "step 3 (CUME clear) must still execute when step 2 fails"
    );
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
        Some(0x00),
        "step 3 (CUSTOM_MODE_CTRL clear) must still execute when step 2 fails"
    );
    transport.set_fail_write_reg(None);
}

#[test]
fn windows_wmi_0x1a_disable_custom_mode_is_best_effort_on_0x0727_failure() {
    use ucc_hardware::uwcc::uwcc_ec_reg;

    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
    transport.set_reg(
        ec_reg::CUSTOM_MODE_ENABLE,
        ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT,
    );
    transport.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
        0x0A | uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
    );
    transport.set_reg(
        uwcc_ec_reg::CUSTOM_MODE_CTRL,
        0x18 | uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
    );

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());

    // Fail write to 0x0727 (CUSTOM_MODE_ENABLE): 0x07E8 and 0x0726 must still be cleared,
    // and set_fans_auto() must return the error from 0x0727.
    transport.set_fail_write_reg(Some(ec_reg::CUSTOM_MODE_ENABLE));
    assert!(matches!(
        backend.set_fans_auto(),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        transport.get_reg(ec_reg::CUSTOM_MODE_ENABLE),
        Some(ec_reg::CUSTOM_MODE_PL4D_BIT | ec_reg::CUSTOM_MODE_CUME_BIT),
        "0x0727 write failed so CUME bit remained set"
    );
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x0A),
        "0x07E8 BIT(5) must still be cleared when 0x0727 fails"
    );
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL),
        Some(0x18),
        "0x0726 BIT(7) must still be cleared when 0x0727 fails"
    );
    transport.set_fail_write_reg(None);
}

#[test]
fn windows_wmi_0x1a_preview_custom_mode_clears_high_tbme_without_latching_ufme() {
    use ucc_hardware::uwcc::uwcc_ec_reg;

    let transport = Arc::new(MockWmiEcTransport::new(true));
    transport.set_reg(uwcc_ec_reg::PROJECT_ID, 0x1A);
    transport.set_reg(ec_reg::FAN_MANUAL_MODE, 0x00);

    let backend =
        WindowsWmiEcBackend::new(Arc::clone(&transport) as _, WmiPlatformLimits::default());
    assert!(
        !backend.capabilities().device.fan_control,
        "preview mode must have fan_control == false"
    );

    // Profile 1 (Balanced/High) sets FAN_MODE_HIGH_BIT in 0x0751.
    backend.set_perf_profile(1).unwrap();
    assert_ne!(
        transport.get_reg(ec_reg::FAN_MANUAL_MODE).unwrap() & uwcc_ec_reg::FAN_MODE_HIGH_BIT,
        0,
        "set_perf_profile(1) must assert FAN_MODE_HIGH_BIT"
    );

    // Entering Custom mode via set_perf_profile(3) in preview mode clears HIGH/TBME
    // without ever setting UFME (BIT(7)) or FAN_BOOST (BIT(6)).
    backend.set_perf_profile(3).unwrap();
    let fan_mode = transport.get_reg(ec_reg::FAN_MANUAL_MODE).unwrap();
    assert_eq!(
        fan_mode & (uwcc_ec_reg::FAN_MODE_HIGH_BIT | uwcc_ec_reg::FAN_MODE_TURBO_BIT),
        0,
        "set_perf_profile(3) must clear HIGH and TBME bits"
    );
    assert_eq!(
        fan_mode & (ec_reg::FAN_MANUAL_MODE_BIT | ec_reg::FAN_BOOST_BIT),
        0,
        "preview mode must never set BIT(7) UFME or BIT(6) FAN_BOOST"
    );

    // Same check via set_tdp after set_perf_profile(1).
    backend.set_perf_profile(1).unwrap();
    assert_ne!(
        transport.get_reg(ec_reg::FAN_MANUAL_MODE).unwrap() & uwcc_ec_reg::FAN_MODE_HIGH_BIT,
        0
    );
    backend.set_tdp(0, 55).unwrap();
    let fan_mode_tdp = transport.get_reg(ec_reg::FAN_MANUAL_MODE).unwrap();
    assert_eq!(
        fan_mode_tdp & (uwcc_ec_reg::FAN_MODE_HIGH_BIT | uwcc_ec_reg::FAN_MODE_TURBO_BIT),
        0,
        "set_tdp must clear HIGH and TBME bits"
    );
    assert_eq!(
        fan_mode_tdp & (ec_reg::FAN_MANUAL_MODE_BIT | ec_reg::FAN_BOOST_BIT),
        0,
        "set_tdp in preview mode must never set BIT(7) UFME or BIT(6) FAN_BOOST"
    );

    // When HIGH and TBME bits are already clear, 0x0751 must not be written at all.
    transport.set_reg(ec_reg::FAN_MANUAL_MODE, 0x05);
    let ops_before = transport.ops().len();
    backend.set_perf_profile(3).unwrap();
    let fan_mode_writes = transport.ops()[ops_before..]
        .iter()
        .filter(
            |op| matches!(op, WmiEcOp::WriteByte { addr, .. } if *addr == ec_reg::FAN_MANUAL_MODE),
        )
        .count();
    assert_eq!(
        fan_mode_writes, 0,
        "0x0751 must not be written when HIGH and TBME bits are already clear"
    );
    assert_eq!(transport.get_reg(ec_reg::FAN_MANUAL_MODE), Some(0x05));
}
