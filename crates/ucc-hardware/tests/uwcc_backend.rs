// SPDX-License-Identifier: GPL-3.0-or-later

use std::mem::{align_of, size_of};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use ucc_hardware::traits::{MockHardwareIo, MockSysfs};
use ucc_hardware::uwcc::ramfan::{encode_fan_table, flags as ramfan_flags, reg as ramfan_reg};
use ucc_hardware::uwcc::wmi_events::{linux_key, wmi_code};
use ucc_hardware::{
    decode_tachometer_rpm, parse_backend_selection, translate_wmi_event, uwcc_ec_reg, DmiInfo,
    MockPlatformBackend, MockUinputEmitter, MockUwccTransport, PlatformBackend,
    PlatformBackendKind, PlatformBackendSelection, PlatformError, PlatformWrite, RamFanController,
    RamFanCurve, RamFanPoint, SmrwPowerLimits, TuxedoIoBackend, UinputEmitter, UwccBackend,
    UwccEcReg, UwccHotkeyEvent, UwccInfo, UwccPwup, UwccSmrw, UwccTransport, UwccTransportWrite,
    UwccWmiEvent, CHASSIS_PROJECT_0X1A, RAMFAN_BASE, RAMFAN_END, RAMFAN_POINTS,
    SMRW_POWER_LIMITS_OFFSET, UWCC_IOC_EC_READ, UWCC_IOC_EC_WRITE, UWCC_IOC_GET_INFO,
    UWCC_IOC_PWUP, UWCC_IOC_SMRW, UWCC_MAGIC, UWCC_NR_EC_READ, UWCC_NR_EC_WRITE, UWCC_NR_GET_INFO,
    UWCC_NR_PWUP, UWCC_NR_SMRW,
};

#[test]
fn uapi_structs_and_ioctl_abi_match_contract() {
    assert_eq!(UWCC_MAGIC, b'U');

    assert_eq!(size_of::<UwccEcReg>(), 4);
    assert_eq!(align_of::<UwccEcReg>(), 2);
    assert_eq!(size_of::<UwccSmrw>(), 68);
    assert_eq!(align_of::<UwccSmrw>(), 2);
    assert_eq!(size_of::<UwccPwup>(), 8);
    assert_eq!(align_of::<UwccPwup>(), 4);
    assert_eq!(size_of::<UwccInfo>(), 16);
    assert_eq!(align_of::<UwccInfo>(), 4);
    assert_eq!(size_of::<UwccWmiEvent>(), 16);
    assert_eq!(align_of::<UwccWmiEvent>(), align_of::<u64>());

    // Verify ioctl encoding bitfields: (dir << 30) | (size << 16) | (type << 8) | nr.
    // Linux/fallback uses _IOW=1, _IOR=2, _IOWR=3; BSD/macOS uses IOC_OUT=1, IOC_IN=2, IOC_INOUT=3.
    #[cfg(any(target_os = "linux", not(unix)))]
    const DIR_WRITE: u64 = 1;
    #[cfg(any(target_os = "linux", not(unix)))]
    const DIR_READ: u64 = 2;
    #[cfg(all(unix, not(target_os = "linux")))]
    const DIR_WRITE: u64 = 2;
    #[cfg(all(unix, not(target_os = "linux")))]
    const DIR_READ: u64 = 1;
    const DIR_RW: u64 = 3;

    let decode = |ioc: u64| -> (u64, u64, u64, u64) {
        let nr = ioc & 0xFF;
        let ty = (ioc >> 8) & 0xFF;
        let sz = (ioc >> 16) & 0x3FFF;
        let dir = (ioc >> 30) & 0x3;
        (dir, ty, nr, sz)
    };

    assert_eq!(
        decode(UWCC_IOC_GET_INFO),
        (
            DIR_READ,
            u64::from(UWCC_MAGIC),
            u64::from(UWCC_NR_GET_INFO),
            16
        )
    );
    assert_eq!(
        decode(UWCC_IOC_EC_READ),
        (DIR_RW, u64::from(UWCC_MAGIC), u64::from(UWCC_NR_EC_READ), 4)
    );
    assert_eq!(
        decode(UWCC_IOC_EC_WRITE),
        (
            DIR_WRITE,
            u64::from(UWCC_MAGIC),
            u64::from(UWCC_NR_EC_WRITE),
            4
        )
    );
    assert_eq!(
        decode(UWCC_IOC_SMRW),
        (DIR_RW, u64::from(UWCC_MAGIC), u64::from(UWCC_NR_SMRW), 68)
    );
    assert_eq!(
        decode(UWCC_IOC_PWUP),
        (DIR_WRITE, u64::from(UWCC_MAGIC), u64::from(UWCC_NR_PWUP), 8)
    );
}

#[test]
fn uwcc_backend_chassis_0x1a_smrw_limits_and_tdp_bounds() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let custom_limits = SmrwPowerLimits {
        pl1_min_w: 18,
        pl1_max_w: 85,
        pl2_min_w: 25,
        pl2_max_w: 120,
        pl4_min_w: 30,
        pl4_max_w: 150,
        base_tgp_w: 60,
        ctgp_min_w: 60,
        ctgp_max_w: 140,
        dynamic_boost_min_w: 0,
        dynamic_boost_max_w: 25,
        tcc_max_offset_c: 0,
    };
    transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, custom_limits.encode());

    let dmi = DmiInfo {
        sys_vendor: "MECHREVO".into(),
        board_name: "YAOSHI Series-X6AR55xY".into(),
        ..Default::default()
    };

    let backend = UwccBackend::new(Arc::clone(&transport) as _, Some(&dmi), None);
    assert_eq!(backend.kind(), PlatformBackendKind::Uwcc);
    assert_eq!(backend.info().project_id, CHASSIS_PROJECT_0X1A);
    assert_eq!(backend.smrw_limits(), custom_limits);

    assert_eq!(backend.read_tdp_limits(0).unwrap(), (18, 85));
    assert_eq!(backend.read_tdp_limits(1).unwrap(), (25, 120));
    assert_eq!(backend.read_tdp_limits(2).unwrap(), (30, 150));
    assert_eq!(backend.read_ctgp_limits(), (60, 140));
    assert_eq!(backend.read_dynamic_boost_limits(), (0, 25));

    backend.set_tdp(0, 65).unwrap();
    assert_eq!(backend.read_tdp(0).unwrap(), 65);
    assert!(matches!(
        backend.set_tdp(0, 95),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_tdp(3, 50),
        Err(PlatformError::InvalidArgument(_))
    ));

    // cTGP writes offset (115 - 60 = 55) to 0x0744 and sets ONLY BIT(2) on 0x0743 (not BIT(0) DB trigger).
    backend.set_ctgp(115).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::CTGP_WATTS), Some(55));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CTGP_DB_CTRL),
        Some(uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT)
    );
    assert!(matches!(
        backend.set_ctgp(175),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Dynamic Boost writes 0xFF to 0x0745, watts (15) to 0x0746, and sets BIT(1) on 0x0743.
    backend.set_dynamic_boost(15).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0xFF));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS),
        Some(15)
    );
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CTGP_DB_CTRL),
        Some(
            uwcc_ec_reg::CTGP_DB_GENERAL_ENABLE_BIT
                | uwcc_ec_reg::CTGP_DB_DB_ENABLE_BIT
                | uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT
        )
    );
    assert!(matches!(
        backend.set_dynamic_boost(30),
        Err(PlatformError::InvalidArgument(_))
    ));
}

#[test]
fn uwcc_backend_reads_real_rpm_duty_and_ec_temperatures() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // CPU RPM = 3250 (0x0CB2): 0x464 = 0x0C, 0x465 = 0xB2
    transport.set_reg(uwcc_ec_reg::CPU_FAN_RPM_HI, 0x0C);
    transport.set_reg(uwcc_ec_reg::CPU_FAN_RPM_LO, 0xB2);
    // GPU RPM = 2900 (0x0B54): 0x46C = 0x0B, 0x46D = 0x54
    transport.set_reg(uwcc_ec_reg::GPU_FAN_RPM_HI, 0x0B);
    transport.set_reg(uwcc_ec_reg::GPU_FAN_RPM_LO, 0x54);
    // Duty readback 0x75B/0x75C (0..=200 raw)
    transport.set_reg(uwcc_ec_reg::CPU_FAN_DUTY_READ, 120);
    transport.set_reg(uwcc_ec_reg::GPU_FAN_DUTY_READ, 90);
    // EC temps 0x043E / 0x044F
    transport.set_reg(uwcc_ec_reg::CPU_TEMP_C, 67);
    transport.set_reg(uwcc_ec_reg::GPU_TEMP_C, 59);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert_eq!(backend.read_fan_rpm(0).unwrap(), 3250);
    assert_eq!(backend.read_fan_rpm(1).unwrap(), 2900);
    assert_eq!(backend.read_fan_speed_percent(0).unwrap(), 60);
    assert_eq!(backend.read_fan_speed_percent(1).unwrap(), 45);
    assert_eq!(backend.read_fan_temp(0).unwrap(), 67);
    assert_eq!(backend.read_fan_temp(1).unwrap(), 59);

    // Out-of-bounds tachometer reading (> 15000 RPM) is rejected fail-closed
    assert!(matches!(
        decode_tachometer_rpm(0xFF, 0xFF),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Zero temperature reports SensorUnavailable
    transport.set_reg(uwcc_ec_reg::GPU_TEMP_C, 0);
    assert!(matches!(
        backend.read_fan_temp(1),
        Err(PlatformError::SensorUnavailable(1))
    ));
}

#[test]
fn uwcc_backend_tcc_offset_0x0786_0x0463_and_pwup() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // EC 0x0743 is CTGP_DB_CTRL (0x07 on live X6AR55xY); set_tcc_offset must NEVER clobber it.
    transport.set_reg(uwcc_ec_reg::CTGP_DB_CTRL, 0x07);
    backend.set_tcc_offset(15).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::TCC_OFFSET_C),
        Some(0x80 | 15)
    );
    assert_eq!(transport.get_reg(uwcc_ec_reg::CTGP_DB_CTRL), Some(0x07));

    // read_tcc_offset reads 0x0463 & 0x7F.
    transport.set_reg(uwcc_ec_reg::TCC_OFFSET_READ, 0x80 | 15);
    assert_eq!(backend.read_tcc_offset().unwrap(), 15);

    // Boundary 0 (writes 0x80 with BIT(7) enable so EC applies 105 C instead of falling back to
    // 80 C baseline — issue #25) and 40 are accepted; 41 is rejected.
    backend.set_tcc_offset(0).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::TCC_OFFSET_C), Some(0x80));
    backend.set_tcc_offset(40).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::TCC_OFFSET_C),
        Some(0x80 | 40)
    );
    assert!(matches!(
        backend.set_tcc_offset(41),
        Err(PlatformError::InvalidArgument(_))
    ));

    // read_pwup_level decodes 0x07C7 BIT(4..2) (0..=7).
    transport.set_reg(uwcc_ec_reg::LC_STATUS, (5 << 2) | 0x02);
    assert_eq!(backend.read_pwup_level().unwrap(), 5);
    transport.set_reg(uwcc_ec_reg::LC_STATUS, (7 << 2) | 0x63);
    assert_eq!(backend.read_pwup_level().unwrap(), 7);
    // RC-044: 0xFF is an EC bus-fault / unmapped-register sentinel and must fail closed.
    transport.set_reg(uwcc_ec_reg::LC_STATUS, 0xFF);
    assert!(matches!(
        backend.read_pwup_level(),
        Err(PlatformError::Unavailable)
    ));

    backend.set_pwup(true, 2).unwrap();
    backend.set_pwup(true, 5).unwrap();
    backend.set_pwup(false, 0).unwrap();
    assert!(matches!(
        backend.set_pwup(false, 1),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_pwup(true, 8),
        Err(PlatformError::InvalidArgument(_))
    ));

    let journal = transport.journal();
    assert!(journal.contains(&UwccTransportWrite::Pwup {
        enable: true,
        level: 2,
    }));
    assert!(journal.contains(&UwccTransportWrite::Pwup {
        enable: true,
        level: 5,
    }));
    assert!(journal.contains(&UwccTransportWrite::Pwup {
        enable: false,
        level: 0,
    }));
}

#[test]
fn ramfan_15_real_96byte_layout_protocol_and_drop_cleanup() {
    assert_eq!(RAMFAN_BASE, 0x0F00);
    assert_eq!(RAMFAN_END, 0x0F5F);
    assert_eq!(ramfan_reg::CPU_UP_BASE, 0x0F00);
    assert_eq!(ramfan_reg::CPU_DOWN_BASE, 0x0F10);
    assert_eq!(ramfan_reg::CPU_DUTY_BASE, 0x0F20);
    assert_eq!(ramfan_reg::GPU_UP_BASE, 0x0F30);
    assert_eq!(ramfan_reg::GPU_DOWN_BASE, 0x0F40);
    assert_eq!(ramfan_reg::GPU_DUTY_BASE, 0x0F50);

    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // Seed sentinel values in DownT[0] (0x0F10, 0x0F40) and unrelated bits in 0x07C6 (BIT(6) power button!),
    // 0x07C5 (BIT(3)), and 0x0751 (UFME BIT(7)).
    transport.set_reg(ramfan_reg::CPU_DOWN_BASE, 0xA5);
    transport.set_reg(ramfan_reg::GPU_DOWN_BASE, 0x5A);
    transport.set_reg(ramfan_reg::AP_OEM_6, 0x40); // BIT(6) must be preserved!
    transport.set_reg(ramfan_reg::UNIVERSAL_FAN_CTRL, 0x08);
    transport.set_reg(ramfan_reg::FAN_MANUAL_MODE, 0x80);

    let curve = RamFanCurve::balanced_default();
    let expected_cpu = encode_fan_table(&curve.cpu);
    let expected_gpu = encode_fan_table(&curve.gpu);

    {
        let controller = RamFanController::new(Arc::clone(&transport) as _);
        controller.apply_curve(&curve).unwrap();
        assert!(controller.is_custom_active());

        // Verify 96-byte layout: UpT, DownT[1..16], Duty[0]=0 marker, Duty[1..16].
        for i in 0..RAMFAN_POINTS {
            let offset = i as u16;
            assert_eq!(
                transport.get_reg(ramfan_reg::CPU_UP_BASE + offset),
                Some(expected_cpu.up[i])
            );
            assert_eq!(
                transport.get_reg(ramfan_reg::CPU_DUTY_BASE + offset),
                Some(expected_cpu.duty[i])
            );
            assert_eq!(
                transport.get_reg(ramfan_reg::GPU_UP_BASE + offset),
                Some(expected_gpu.up[i])
            );
            assert_eq!(
                transport.get_reg(ramfan_reg::GPU_DUTY_BASE + offset),
                Some(expected_gpu.duty[i])
            );
            if i > 0 {
                assert_eq!(
                    transport.get_reg(ramfan_reg::CPU_DOWN_BASE + offset),
                    Some(expected_cpu.down[i])
                );
                assert_eq!(
                    transport.get_reg(ramfan_reg::GPU_DOWN_BASE + offset),
                    Some(expected_gpu.down[i])
                );
            }
        }

        // F-31: Duty[0] preserves points[0].duty_percent (20% -> raw 40), never forced to 0x00;
        // DownT[0] was NEVER overwritten.
        assert_eq!(transport.get_reg(ramfan_reg::CPU_DUTY_BASE), Some(40));
        assert_eq!(transport.get_reg(ramfan_reg::GPU_DUTY_BASE), Some(40));
        assert_eq!(transport.get_reg(ramfan_reg::CPU_DOWN_BASE), Some(0xA5));
        assert_eq!(transport.get_reg(ramfan_reg::GPU_DOWN_BASE), Some(0x5A));
        // UpT[15] is always 0xFF.
        assert_eq!(transport.get_reg(ramfan_reg::CPU_UP_BASE + 15), Some(0xFF));
        assert_eq!(transport.get_reg(ramfan_reg::GPU_UP_BASE + 15), Some(0xFF));

        // 0x07C5 BIT(7) set while preserving 0x08; 0x07C6 BIT(2) set while preserving BIT(6)=0x40.
        assert_eq!(
            transport.get_reg(ramfan_reg::UNIVERSAL_FAN_CTRL),
            Some(0x08 | ramfan_flags::SPLIT_TABLES)
        );
        assert_eq!(
            transport.get_reg(ramfan_reg::AP_OEM_6),
            Some(0x40 | ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL)
        );

        // Fan Boost uses RMW on 0x0751 BIT(6), preserving UFME (0x80) and NEVER touching 0x0F00/0x0F5C.
        let prev_0f00 = transport.get_reg(0x0F00);
        let prev_0f5c = transport.get_reg(0x0F5C);
        controller.set_fan_boost(true).unwrap();
        assert_eq!(
            transport.get_reg(ramfan_reg::FAN_MANUAL_MODE),
            Some(0x80 | ramfan_flags::FAN_MODE_BOOST)
        );
        assert_eq!(transport.get_reg(0x0F00), prev_0f00);
        assert_eq!(transport.get_reg(0x0F5C), prev_0f5c);
        // Dropping `controller` must clear 0x07C6 BIT(2) and 0x0751 BIT(6) without corrupting 0x0F00/0x0F5C!
    }

    assert_eq!(transport.get_reg(ramfan_reg::AP_OEM_6), Some(0x40));
    assert_eq!(transport.get_reg(ramfan_reg::FAN_MANUAL_MODE), Some(0x80));
    assert_eq!(transport.get_reg(0x0F00), Some(expected_cpu.up[0]));
    assert_eq!(transport.get_reg(0x0F5C), Some(expected_gpu.duty[12]));

    // Non-monotonic curve must be rejected before writing EC RAM
    let mut bad_curve = RamFanCurve::balanced_default();
    bad_curve.cpu[5] = RamFanPoint::new(bad_curve.cpu[4].temp_c - 1, bad_curve.cpu[4].duty_percent);
    assert!(matches!(
        bad_curve.validate(),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Explicit `set_fans_auto` on `UwccBackend` also restores RamFan 1.5 and manual mode
    transport.set_reg(0x078E, 0x40);
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    backend.apply_ramfan_curve(&curve).unwrap();
    backend.set_fans_auto().unwrap();
    assert_eq!(transport.get_reg(ramfan_reg::AP_OEM_6), Some(0x40));
    assert_eq!(transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x00));
}

#[test]
fn lightbar_switch_follows_board_not_shared_project_id() {
    use ucc_hardware::{MockWmiEcTransport, WindowsWmiEcBackend, WmiPlatformLimits};

    for (board, legacy) in [("YAOSHI Series-X6AR55xY", false), ("X6FR559Y", true)] {
        let dmi = DmiInfo {
            board_name: board.into(),
            ..Default::default()
        };
        let uwcc = Arc::new(MockUwccTransport::chassis_0x1a_default());
        let wmi = Arc::new(MockWmiEcTransport::new(true));
        let linux = UwccBackend::new(Arc::clone(&uwcc) as _, Some(&dmi), None);
        let windows = WindowsWmiEcBackend::new(Arc::clone(&wmi) as _, WmiPlatformLimits::default())
            .with_dmi(&dmi);
        let reg = uwcc_ec_reg::LIGHTBAR_AC_CTRL;
        uwcc.set_reg(reg, 0x81);
        wmi.set_reg(reg, 0x81);
        uwcc.clear_journal();
        wmi.clear_ops();
        for enabled in [false, true] {
            for backend in [&linux as &dyn PlatformBackend, &windows] {
                let result = backend.set_lightbar_power(enabled);
                if legacy {
                    result.unwrap();
                } else {
                    assert!(matches!(result, Err(PlatformError::Unsupported(_))));
                }
            }
            let expected = if legacy && !enabled { 0x85 } else { 0x81 };
            assert_eq!(uwcc.get_reg(reg), Some(expected));
            assert_eq!(wmi.get_reg(reg), Some(expected));
        }
        if !legacy {
            assert!(matches!(
                windows.read_lightbar_power(),
                Err(PlatformError::Unsupported(_))
            ));
            assert!(uwcc.journal().is_empty());
            assert!(wmi.ops().is_empty());
        }
    }
}

#[test]
fn uwcc_backend_charge_thresholds_ec_switches_and_lightbar_power() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // Charge thresholds: writes 0x07D0 = start and 0x07B9 = end & 0x7F (NEVER writing back BIT(7)!).
    transport.set_reg(uwcc_ec_reg::CHARGE_CTRL, 0x80 | 90);
    backend.set_charge_thresholds(50, 80).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN), Some(50));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CHARGE_CTRL),
        Some(80),
        "BIT(7) CHARGE_CTRL_REACHED must NEVER be written back to 0x07B9"
    );
    assert_eq!(backend.read_charge_thresholds().unwrap(), (50, 80));

    // End = 100 writes literal 100 (0x64) to 0x07B9 (never 0x00) and reads back as 100%.
    backend.set_charge_thresholds(60, 100).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN), Some(60));
    assert_eq!(transport.get_reg(uwcc_ec_reg::CHARGE_CTRL), Some(100));
    assert_eq!(backend.read_charge_thresholds().unwrap(), (60, 100));
    // Start > 95 is rejected for 0x07D0 (1..=95 hardware range).
    assert!(matches!(
        backend.set_charge_thresholds(96, 100),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Readback masks out BIT(7) when EC sets CHARGE_CTRL_REACHED.
    transport.set_reg(uwcc_ec_reg::CHARGE_CTRL, 0x80 | 85);
    transport.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 70);
    assert_eq!(backend.read_charge_thresholds().unwrap(), (70, 85));

    assert!(matches!(
        backend.set_charge_thresholds(80, 80),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_charge_thresholds(15, 80),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_charge_thresholds(60, 105),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Fn Lock: RMW on BIT(4) of 0x074E preserves unrelated bits (NOT 0x07A4!).
    transport.set_reg(uwcc_ec_reg::FN_LOCK, 0x05);
    transport.set_reg(0x07A4, 0x80); // LC_SUPPORT must remain untouched
    backend.set_fn_lock(true).unwrap();
    assert!(backend.read_fn_lock().unwrap());
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FN_LOCK),
        Some(0x05 | uwcc_ec_reg::FN_LOCK_BIT)
    );
    assert_eq!(transport.get_reg(0x07A4), Some(0x80));
    backend.set_fn_lock(false).unwrap();
    assert!(!backend.read_fn_lock().unwrap());
    assert_eq!(transport.get_reg(uwcc_ec_reg::FN_LOCK), Some(0x05));

    // Win Lock: reads BIT(0) of 0x0768, toggles via BIT(0) of 0x0767
    transport.set_reg(uwcc_ec_reg::WIN_LOCK, 0x00);
    transport.set_reg(uwcc_ec_reg::WIN_LOCK_TRIGGER, 0x10);
    backend.set_win_lock(true).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::WIN_LOCK_TRIGGER),
        Some(0x10 | uwcc_ec_reg::WIN_LOCK_BIT)
    );
    transport.set_reg(uwcc_ec_reg::WIN_LOCK, uwcc_ec_reg::WIN_LOCK_BIT);
    assert!(backend.read_win_lock().unwrap());

    // USB Sleep Charging: RMW on 0x0767 BIT(4) preserves unrelated bits (NOT 0x0762!).
    transport.set_reg(uwcc_ec_reg::USB_SLEEP_CHARGING, 0x02);
    transport.set_reg(0x0762, 0xAA);
    backend.set_usb_sleep_charging(true).unwrap();
    assert!(backend.read_usb_sleep_charging().unwrap());
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::USB_SLEEP_CHARGING),
        Some(0x02 | uwcc_ec_reg::USB_SLEEP_CHARGING_BIT)
    );
    assert_eq!(transport.get_reg(0x0762), Some(0xAA));
    backend.set_usb_sleep_charging(false).unwrap();
    assert!(!backend.read_usb_sleep_charging().unwrap());
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::USB_SLEEP_CHARGING),
        Some(0x02)
    );

    // Lightbar AC control RMW on 0x0748: keeps BIT(0) (LIGHTBAR_APP_EXISTS) set and toggles BIT(2) (S0_OFF).
    transport.set_reg(
        uwcc_ec_reg::LIGHTBAR_AC_CTRL,
        0x80 | uwcc_ec_reg::LIGHTBAR_S0_OFF_BIT,
    );
    transport.set_reg(uwcc_ec_reg::WIN_LOCK_TRIGGER, 0x00);
    backend.set_lightbar_power(true).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::LIGHTBAR_AC_CTRL),
        Some(0x80 | uwcc_ec_reg::LIGHTBAR_APP_EXISTS_BIT)
    );
    assert_eq!(transport.get_reg(uwcc_ec_reg::WIN_LOCK_TRIGGER), Some(0x00));
    backend.set_lightbar_power(false).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::LIGHTBAR_AC_CTRL),
        Some(0x80 | uwcc_ec_reg::LIGHTBAR_APP_EXISTS_BIT | uwcc_ec_reg::LIGHTBAR_S0_OFF_BIT)
    );
}

#[test]
fn uwcc_backend_toggles_only_usb_uvc_rgb_ir_webcam_over_mock_sysfs() {
    let sysfs = Arc::new(MockSysfs::new());

    // Combined USB RGB+IR UVC webcam at 1-6 (interfaces 1-6:1.0 RGB, 1-6:1.2 IR both class 0e)
    sysfs.set_file("/sys/bus/usb/devices/1-6/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idVendor", "04f2");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idProduct", "b751");
    sysfs.set_file(
        "/sys/bus/usb/devices/1-6/product",
        "Integrated RGB+IR Camera",
    );
    sysfs.set_file("/sys/bus/usb/devices/1-6:1.0/bInterfaceClass", "0e");
    sysfs.set_file("/sys/bus/usb/devices/1-6:1.1/bInterfaceClass", "0e");
    sysfs.set_file("/sys/bus/usb/devices/1-6:1.2/bInterfaceClass", "0e");

    // Non-camera USB HID keyboard at 1-4 (class 03) — MUST NEVER be touched!
    sysfs.set_file("/sys/bus/usb/devices/1-4/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-4/idVendor", "048d");
    sysfs.set_file("/sys/bus/usb/devices/1-4/idProduct", "600b");
    sysfs.set_file("/sys/bus/usb/devices/1-4:1.0/bInterfaceClass", "03");

    // Root hub usb1 — MUST NEVER be touched!
    sysfs.set_file("/sys/bus/usb/devices/usb1/authorized", "1");

    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(
        Arc::clone(&transport) as _,
        None,
        Some(Arc::clone(&sysfs) as _),
    );

    assert!(backend.read_webcam().unwrap());
    backend.set_webcam(false).unwrap();

    // Simulate Linux `usb_deauthorize_device` unregistering child UVC interfaces from sysfs.
    sysfs.remove_file("/sys/bus/usb/devices/1-6:1.0/bInterfaceClass");
    sysfs.remove_file("/sys/bus/usb/devices/1-6:1.1/bInterfaceClass");
    sysfs.remove_file("/sys/bus/usb/devices/1-6:1.2/bInterfaceClass");

    assert!(!backend.read_webcam().unwrap());
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/1-6/authorized")
            .as_deref(),
        Some("0")
    );
    // Verify non-camera devices remain untouched
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/1-4/authorized")
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/usb1/authorized")
            .as_deref(),
        Some("1")
    );
    let expected_suffix = std::path::Path::new("1-6").join("authorized");
    assert!(sysfs
        .journal()
        .iter()
        .all(|w| w.path.ends_with(&expected_suffix)));

    backend.set_webcam(true).unwrap();
    assert!(backend.read_webcam().unwrap());
}

#[test]
fn wmi_event_translation_and_mock_uinput_emission() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 100,
        code: wmi_code::FN_LOCK_TOGGLE,
        payload: 1,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 200,
        code: wmi_code::WIN_LOCK_TOGGLE,
        payload: 1,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 300,
        code: wmi_code::TOUCHPAD_TOGGLE,
        payload: 0,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 400,
        code: wmi_code::PERF_MODE_CYCLE,
        payload: 2,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 500,
        code: wmi_code::KBD_BRIGHTNESS_UP,
        payload: 0,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 600,
        code: wmi_code::KBD_BRIGHTNESS_DOWN,
        payload: 0,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 700,
        code: wmi_code::WEBCAM_TOGGLE,
        payload: 0,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 800,
        code: wmi_code::FAN_BOOST_TOGGLE,
        payload: 1,
    });
    transport.push_event(UwccWmiEvent {
        timestamp_ns: 900,
        code: 0xDEAD,
        payload: 0,
    });

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    let emitter = MockUinputEmitter::new();

    let mut decoded = Vec::new();
    while let Some(raw_evt) = backend.poll_wmi_event().unwrap() {
        decoded.push(emitter.handle_wmi_event(raw_evt).unwrap());
    }

    assert_eq!(
        decoded,
        vec![
            UwccHotkeyEvent::FnLockToggle,
            UwccHotkeyEvent::WinLockToggle,
            UwccHotkeyEvent::TouchpadToggle,
            UwccHotkeyEvent::PerformanceModeCycle,
            UwccHotkeyEvent::KeyboardBrightnessUp,
            UwccHotkeyEvent::KeyboardBrightnessDown,
            UwccHotkeyEvent::WebcamToggle,
            UwccHotkeyEvent::FanBoostToggle,
            UwccHotkeyEvent::Unknown(0xDEAD),
        ]
    );
    assert_eq!(
        emitter.emitted_keys(),
        vec![
            linux_key::KEY_FN_ESC,
            linux_key::KEY_PROG3,
            linux_key::KEY_TOUCHPAD_TOGGLE,
            linux_key::KEY_PROG1,
            linux_key::KEY_KBDILLUMUP,
            linux_key::KEY_KBDILLUMDOWN,
            linux_key::KEY_CAMERA,
            linux_key::KEY_PROG2,
        ]
    );

    // Direct translation sanity check
    assert_eq!(
        translate_wmi_event(UwccWmiEvent {
            timestamp_ns: 0,
            code: 0x1234,
            payload: 0,
        }),
        UwccHotkeyEvent::Unknown(0x1234)
    );
}

#[test]
fn platform_backend_selection_parser_and_extended_mock_backend() {
    assert_eq!(
        parse_backend_selection("auto").unwrap(),
        PlatformBackendSelection::Auto
    );
    assert_eq!(
        parse_backend_selection(" UWCC ").unwrap(),
        PlatformBackendSelection::Uwcc
    );
    assert_eq!(
        parse_backend_selection("tuxedo_io").unwrap(),
        PlatformBackendSelection::TuxedoIo
    );
    assert_eq!(
        parse_backend_selection("tuxedo-io").unwrap(),
        PlatformBackendSelection::TuxedoIo
    );
    assert!(matches!(
        parse_backend_selection("invalid"),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Extended MockPlatformBackend supports all new M14 optional methods + journal
    let mock = MockPlatformBackend::uniwill_default();
    mock.set_fan_rpm(0, 3100);
    assert_eq!(mock.read_fan_rpm(0).unwrap(), 3100);

    mock.set_tcc_offset(10).unwrap();
    assert_eq!(mock.read_tcc_offset().unwrap(), 10);

    mock.set_pwup(true, 1).unwrap();
    mock.set_lightbar_power(false).unwrap();
    assert!(!mock.mock_lightbar_power());

    mock.set_fn_lock(true).unwrap();
    assert!(mock.read_fn_lock().unwrap());
    mock.set_win_lock(true).unwrap();
    assert!(mock.read_win_lock().unwrap());
    mock.set_usb_sleep_charging(true).unwrap();
    assert!(mock.read_usb_sleep_charging().unwrap());
    mock.set_charge_thresholds(45, 85).unwrap();
    assert_eq!(mock.read_charge_thresholds().unwrap(), (45, 85));
    mock.set_fan_boost(true).unwrap();
    assert!(mock.mock_fan_boost());

    let curve = RamFanCurve::balanced_default();
    mock.apply_ramfan_curve(&curve).unwrap();
    assert_eq!(mock.mock_ramfan_curve(), Some(curve.clone()));

    mock.push_wmi_event(UwccWmiEvent {
        timestamp_ns: 42,
        code: wmi_code::WEBCAM_TOGGLE,
        payload: 1,
    });
    assert_eq!(
        mock.poll_wmi_event().unwrap().map(|e| e.code),
        Some(wmi_code::WEBCAM_TOGGLE)
    );

    let journal = mock.journal();
    assert!(journal.contains(&PlatformWrite::SetTccOffset(10)));
    assert!(journal.contains(&PlatformWrite::SetPwup {
        enable: true,
        level: 1,
    }));
    assert!(journal.contains(&PlatformWrite::SetLightbarPower(false)));
    assert!(journal.contains(&PlatformWrite::SetFnLock(true)));
    assert!(journal.contains(&PlatformWrite::SetWinLock(true)));
    assert!(journal.contains(&PlatformWrite::SetUsbSleepCharging(true)));
    assert!(journal.contains(&PlatformWrite::SetChargeThresholds { start: 45, end: 85 }));
    assert!(journal.contains(&PlatformWrite::SetFanBoost(true)));
    assert!(journal.contains(&PlatformWrite::ApplyRamFanCurve(Box::new(curve))));

    // Existing TuxedoIoBackend continues to compile and returns Unsupported for optional M14 hooks
    let tuxedo = TuxedoIoBackend::new(MockHardwareIo::new(), None, None);
    assert!(matches!(
        tuxedo.read_fan_rpm(0),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        tuxedo.read_tcc_offset(),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn uwcc_backend_dispatches_npcf_pwbt_pwdb_for_175w_nvidia_unlock_and_mux_switch() {
    use ucc_hardware::{
        MuxActiveGpu, MuxBootMode, UwccGpuPower, UwccMuxState, UWCC_FLAG_HAS_EC,
        UWCC_GPU_POWER_OP_BASE_TGP, UWCC_GPU_POWER_OP_DYNAMIC_BOOST, UWCC_MUX_ACTIVE_DGPU,
        UWCC_MUX_ACTIVE_IGPU, UWCC_MUX_MODE_DGPU_ONLY, UWCC_MUX_MODE_DYNAMIC,
        UWCC_MUX_MODE_IGPU_ONLY, UWCC_MUX_MODE_MSHYBRID, UWCC_MUX_MODE_UNKNOWN,
    };

    assert_eq!(std::mem::size_of::<UwccGpuPower>(), 8);
    assert_eq!(std::mem::size_of::<UwccMuxState>(), 8);

    // Configure an RTX 5080 Mobile 175W (150W Base TGP + 25W Dynamic Boost) SMRW table.
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut rtx5080_limits = SmrwPowerLimits::chassis_0x1a_default();
    rtx5080_limits.base_tgp_w = 55;
    rtx5080_limits.ctgp_min_w = 55;
    rtx5080_limits.ctgp_max_w = 150;
    rtx5080_limits.dynamic_boost_max_w = 25;
    transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, rtx5080_limits.encode());

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    backend.set_ctgp(150).unwrap();
    backend.set_dynamic_boost(25).unwrap();

    let journal = transport.journal();
    assert!(journal.contains(&UwccTransportWrite::GpuPower {
        op: UWCC_GPU_POWER_OP_BASE_TGP,
        value: 95 * 8,
    }));
    assert!(journal.contains(&UwccTransportWrite::GpuPower {
        op: UWCC_GPU_POWER_OP_DYNAMIC_BOOST,
        value: 25 * 8,
    }));

    // Verify hardware MUX read (MXDS/MXDM) and reboot-safe BIOS boot mode update (MXDM).
    let initial_mux = backend.read_mux_state().unwrap();
    assert_eq!(initial_mux.active_gpu, MuxActiveGpu::Igpu);
    assert_eq!(initial_mux.boot_mode, MuxBootMode::Dynamic);

    backend.set_mux_boot_mode(MuxBootMode::DgpuOnly).unwrap();
    assert!(transport.journal().contains(&UwccTransportWrite::MuxSet {
        boot_mode: UWCC_MUX_MODE_DGPU_ONLY,
    }));

    transport.set_mux_state(UwccMuxState {
        active_gpu: UWCC_MUX_ACTIVE_DGPU,
        boot_mode: UWCC_MUX_MODE_DGPU_ONLY,
    });
    let after_reboot_mux = backend.read_mux_state().unwrap();
    assert_eq!(after_reboot_mux.active_gpu, MuxActiveGpu::Dgpu);
    assert_eq!(after_reboot_mux.boot_mode, MuxBootMode::DgpuOnly);

    // Explicit numeric ACPI MXDM 1..=4 wire-code assertions and full 4-mode round-trip.
    assert_eq!(UWCC_MUX_MODE_UNKNOWN, 0);
    assert_eq!(UWCC_MUX_MODE_IGPU_ONLY, 1);
    assert_eq!(UWCC_MUX_MODE_DGPU_ONLY, 2);
    assert_eq!(UWCC_MUX_MODE_MSHYBRID, 3);
    assert_eq!(UWCC_MUX_MODE_DYNAMIC, 4);
    assert_eq!(MuxBootMode::from_raw(0), MuxBootMode::Unknown);
    assert_eq!(MuxBootMode::from_raw(5), MuxBootMode::Unknown);
    assert_eq!(MuxBootMode::Unknown.to_raw(), None);

    for (mode, expected_raw) in [
        (MuxBootMode::IgpuOnly, 1u32),
        (MuxBootMode::DgpuOnly, 2u32),
        (MuxBootMode::MsHybrid, 3u32),
        (MuxBootMode::Dynamic, 4u32),
    ] {
        assert_eq!(mode.to_raw(), Some(expected_raw));
        assert_eq!(MuxBootMode::from_raw(expected_raw), mode);
        transport.clear_journal();
        backend.set_mux_boot_mode(mode).unwrap();
        assert!(transport.journal().contains(&UwccTransportWrite::MuxSet {
            boot_mode: expected_raw,
        }));
        transport.set_mux_state(UwccMuxState {
            active_gpu: UWCC_MUX_ACTIVE_IGPU,
            boot_mode: expected_raw,
        });
        assert_eq!(backend.read_mux_state().unwrap().boot_mode, mode);
    }

    assert!(matches!(
        backend.set_mux_boot_mode(MuxBootMode::Unknown),
        Err(PlatformError::InvalidArgument(_))
    ));

    // Systems without UWCC_FLAG_HAS_MUX report Unsupported cleanly.
    let no_mux_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = no_mux_transport.get_info().unwrap();
    info.flags = UWCC_FLAG_HAS_EC;
    no_mux_transport.set_info(info);
    let no_mux_backend = UwccBackend::new(no_mux_transport, None, None);
    assert!(matches!(
        no_mux_backend.read_mux_state(),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        no_mux_backend.set_mux_boot_mode(MuxBootMode::Dynamic),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn uwcc_backend_upstream_0x1a_register_map_rmw_and_250w_fallback() {
    // Verify exact upstream uniwill-acpi.c addresses
    assert_eq!(uwcc_ec_reg::PROJECT_ID, 0x0740);
    assert_eq!(uwcc_ec_reg::GPU_FAN_RPM_HI, 0x046C);
    assert_eq!(uwcc_ec_reg::GPU_FAN_RPM_LO, 0x046D);
    assert_eq!(uwcc_ec_reg::PL1_WATTS, 0x0783);
    assert_eq!(uwcc_ec_reg::PL2_WATTS, 0x0784);
    assert_eq!(uwcc_ec_reg::PL4_WATTS, 0x0785);
    assert_eq!(uwcc_ec_reg::TCC_OFFSET_C, 0x0786);
    assert_eq!(uwcc_ec_reg::TCC_OFFSET_READ, 0x0463);
    assert_eq!(uwcc_ec_reg::FN_LOCK, 0x074E);
    assert_eq!(uwcc_ec_reg::USB_SLEEP_CHARGING, 0x0767);
    assert_eq!(uwcc_ec_reg::CHARGE_CTRL, 0x07B9);
    assert_eq!(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 0x07D0);
    assert_eq!(uwcc_ec_reg::LIGHTBAR_AC_CTRL, 0x0748);

    // Fallback chassis_0x1a_default() must accept MECHREVO X6AR55xY [210, 210, 250] W TDP
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    backend.set_tdp(0, 210).unwrap();
    backend.set_tdp(1, 210).unwrap();
    backend.set_tdp(2, 250).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL1_WATTS), Some(210));
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL2_WATTS), Some(210));
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL4_WATTS), Some(250));

    // FAN_MANUAL_MODE (0x0751) must RMW BIT(7) without clobbering lower level bits (0x05)
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x05);
    backend.set_fan_speed_percent(0, 60).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(0x05 | uwcc_ec_reg::FAN_MODE_USER_BIT)
    );
    backend.set_fans_auto().unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x05));
}

#[test]
fn uwcc_backend_decodes_12byte_dsdt_bx90_smrw_and_merges_0x07a7_only_with_0x078e_bit6() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // Exact 12-byte BX90 table from MECHREVO YAOSHI X6AR55xY DSDT.dsl:
    // PL1=205W, PL2=205W, PL4=250W, tcc_offset=5, ctgp_offset=0, DB=25W, max_gpu_temp=87C, DefaultTGP=150W, tail=FF*4
    let mut bx90 = [0u8; 64];
    bx90[..12].copy_from_slice(&[
        0xCD, 0xCD, 0xFA, 0x05, 0x00, 0x19, 0x57, 0x96, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, bx90);
    // Live EC 0x07A7..=0x07A9 factory ceiling (0xD2 = 210W)
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL1_MAX, 0xD2);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL2_MAX, 0xD2);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL4_MAX, 0xD2);

    // 1. Without 0x078E BIT(6), 0x07A7..=0x07A9 is Battery Saver and MUST NOT be merged!
    transport.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x00);
    let backend_no_cap = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert_eq!(backend_no_cap.read_tdp_limits(0).unwrap(), (15, 205));
    assert_eq!(backend_no_cap.read_tdp_limits(1).unwrap(), (20, 205));
    assert_eq!(backend_no_cap.read_tdp_limits(2).unwrap(), (25, 250));
    assert_eq!(backend_no_cap.smrw_limits().base_tgp_w, 150);
    assert_eq!(backend_no_cap.read_ctgp_limits(), (150, 150));
    assert_eq!(backend_no_cap.read_dynamic_boost_limits(), (0, 25));
    assert_eq!(backend_no_cap.smrw_limits().tcc_max_offset_c, 5);

    // 2. With 0x078E BIT(6) set (RamFan 1.5 capable), 0x07A7..=0x07A9 Turbo ceilings ARE merged.
    transport.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert_eq!(backend.read_tdp_limits(0).unwrap(), (15, 210));
    assert_eq!(backend.read_tdp_limits(1).unwrap(), (20, 210));
    assert_eq!(backend.read_tdp_limits(2).unwrap(), (25, 250));
    assert_eq!(backend.smrw_limits().base_tgp_w, 150);
    assert_eq!(backend.read_ctgp_limits(), (150, 150));
    assert_eq!(backend.read_dynamic_boost_limits(), (0, 25));

    // Profile [210, 210, 250] W applies cleanly
    backend.set_tdp(0, 210).unwrap();
    backend.set_tdp(1, 210).unwrap();
    backend.set_tdp(2, 250).unwrap();
}

#[test]
fn uapi_gpu_power_and_mux_ioctl_abi_match_kernel_header() {
    use ucc_hardware::{
        UwccGpuPower, UwccMuxState, UWCC_IOC_GPU_POWER, UWCC_IOC_MUX_GET, UWCC_IOC_MUX_SET,
        UWCC_NR_GPU_POWER, UWCC_NR_MUX_GET, UWCC_NR_MUX_SET,
    };

    assert_eq!(size_of::<UwccGpuPower>(), 8);
    assert_eq!(align_of::<UwccGpuPower>(), 4);
    assert_eq!(size_of::<UwccMuxState>(), 8);
    assert_eq!(align_of::<UwccMuxState>(), 4);

    let decode = |ioc: u64| -> (u64, u64, u64, u64) {
        let nr = ioc & 0xFF;
        let ty = (ioc >> 8) & 0xFF;
        let sz = (ioc >> 16) & 0x3FFF;
        let dir = (ioc >> 30) & 0x3;
        (dir, ty, nr, sz)
    };

    #[cfg(any(target_os = "linux", not(unix)))]
    const DIR_WRITE: u64 = 1;
    #[cfg(any(target_os = "linux", not(unix)))]
    const DIR_READ: u64 = 2;
    #[cfg(all(unix, not(target_os = "linux")))]
    const DIR_WRITE: u64 = 2;
    #[cfg(all(unix, not(target_os = "linux")))]
    const DIR_READ: u64 = 1;

    assert_eq!(
        decode(UWCC_IOC_GPU_POWER),
        (
            DIR_WRITE,
            u64::from(UWCC_MAGIC),
            u64::from(UWCC_NR_GPU_POWER),
            8
        )
    );
    assert_eq!(
        decode(UWCC_IOC_MUX_GET),
        (
            DIR_READ,
            u64::from(UWCC_MAGIC),
            u64::from(UWCC_NR_MUX_GET),
            8
        )
    );
    assert_eq!(
        decode(UWCC_IOC_MUX_SET),
        (
            DIR_WRITE,
            u64::from(UWCC_MAGIC),
            u64::from(UWCC_NR_MUX_SET),
            8
        )
    );
}

#[test]
fn uwcc_backend_smrw_fallback_on_corrupt_or_unavailable_table() {
    use ucc_hardware::UWCC_SMRW_MAX_LEN;

    let expected = SmrwPowerLimits::chassis_0x1a_default();

    // 1. Corrupt SMRW table with min > max must fall back to chassis_0x1a_default()
    let corrupt_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut corrupt_limits = SmrwPowerLimits::chassis_0x1a_default();
    corrupt_limits.pl1_min_w = 120;
    corrupt_limits.pl1_max_w = 60;
    corrupt_transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, corrupt_limits.encode());
    let corrupt_backend = UwccBackend::new(corrupt_transport, None, None);
    assert_eq!(corrupt_backend.smrw_limits(), expected);

    // 2. Zeroed SMRW buffer must fall back to chassis_0x1a_default()
    let zero_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    zero_transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, [0u8; UWCC_SMRW_MAX_LEN]);
    let zero_backend = UwccBackend::new(zero_transport, None, None);
    assert_eq!(zero_backend.smrw_limits(), expected);

    // 3. Unavailable transport during probe must fall back to chassis_0x1a_default()
    let unavail_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    unavail_transport.set_available(false);
    let unavail_backend = UwccBackend::new(unavail_transport, None, None);
    assert_eq!(unavail_backend.smrw_limits(), expected);

    // 4. Available transport whose smrw() explicitly returns Err(Unavailable)
    struct FailingSmrwTransport(MockUwccTransport);
    impl UwccTransport for FailingSmrwTransport {
        fn is_available(&self) -> bool {
            self.0.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.0.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.0.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.0.ec_write(addr, val)
        }
        fn smrw(&self, _req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            Err(PlatformError::Unavailable)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.0.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.0.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.0.poll_event()
        }
    }

    let failing_smrw = Arc::new(FailingSmrwTransport(
        MockUwccTransport::chassis_0x1a_default(),
    ));
    let failing_backend = UwccBackend::new(failing_smrw, None, None);
    assert_eq!(failing_backend.smrw_limits(), expected);
}

#[test]
fn uwcc_backend_ctgp_and_db_respect_pwbt_pwdb_flags_and_fail_writes() {
    use ucc_hardware::{
        UWCC_FLAG_HAS_EC, UWCC_FLAG_HAS_PWBT, UWCC_FLAG_HAS_PWDB, UWCC_GPU_POWER_OP_BASE_TGP,
        UWCC_GPU_POWER_OP_DYNAMIC_BOOST,
    };

    // Without UWCC_FLAG_HAS_PWBT / UWCC_FLAG_HAS_PWDB, only EC registers are written
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = transport.get_info().unwrap();
    info.flags = UWCC_FLAG_HAS_EC;
    transport.set_info(info);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    transport.clear_journal();

    // base_tgp_w = 150 -> offset = 165 - 150 = 15
    backend.set_ctgp(165).unwrap();
    backend.set_dynamic_boost(20).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::CTGP_WATTS), Some(15));
    assert_eq!(transport.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0xFF));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS),
        Some(20)
    );
    assert_eq!(transport.get_reg(uwcc_ec_reg::CTGP_DB_CTRL), Some(0x07));

    // Disabling Dynamic Boost (0W) writes 0x00 to 0x0745, 0 to 0x0746, clears BIT(1) -> 0x05.
    backend.set_dynamic_boost(0).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0x00));
    assert_eq!(transport.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS), Some(0));
    assert_eq!(transport.get_reg(uwcc_ec_reg::CTGP_DB_CTRL), Some(0x05));

    let journal = transport.journal();
    assert!(!journal
        .iter()
        .any(|w| matches!(w, UwccTransportWrite::GpuPower { .. })));

    // Legacy module (UWCC_FLAG_HAS_PWBT without EIGHTH_WATTS): dispatches whole watts (20)
    let pwbt_only = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut pwbt_info = pwbt_only.get_info().unwrap();
    pwbt_info.flags = UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_PWBT;
    pwbt_only.set_info(pwbt_info);

    let pwbt_backend = UwccBackend::new(Arc::clone(&pwbt_only) as _, None, None);
    pwbt_only.clear_journal();
    pwbt_backend.set_ctgp(170).unwrap();
    pwbt_backend.set_dynamic_boost(15).unwrap();
    let pwbt_journal = pwbt_only.journal();
    assert!(pwbt_journal.contains(&UwccTransportWrite::GpuPower {
        op: UWCC_GPU_POWER_OP_BASE_TGP,
        value: 20,
    }));
    assert!(!pwbt_journal.iter().any(|w| matches!(
        w,
        UwccTransportWrite::GpuPower {
            op: UWCC_GPU_POWER_OP_DYNAMIC_BOOST,
            ..
        }
    )));

    // Only UWCC_FLAG_HAS_PWDB enabled: DB dispatches DYNAMIC_BOOST, cTGP does not dispatch BASE_TGP
    let pwdb_only = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut pwdb_info = pwdb_only.get_info().unwrap();
    pwdb_info.flags =
        UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_PWDB | ucc_hardware::UWCC_FLAG_GPU_POWER_EIGHTH_WATTS;
    pwdb_only.set_info(pwdb_info);

    let pwdb_backend = UwccBackend::new(Arc::clone(&pwdb_only) as _, None, None);
    pwdb_only.clear_journal();
    pwdb_backend.set_ctgp(160).unwrap();
    pwdb_backend.set_dynamic_boost(25).unwrap();
    let pwdb_journal = pwdb_only.journal();
    assert!(pwdb_journal.contains(&UwccTransportWrite::GpuPower {
        op: UWCC_GPU_POWER_OP_DYNAMIC_BOOST,
        value: 25 * 8,
    }));
    assert!(!pwdb_journal.iter().any(|w| matches!(
        w,
        UwccTransportWrite::GpuPower {
            op: UWCC_GPU_POWER_OP_BASE_TGP,
            ..
        }
    )));

    // With set_fail_writes(true), both set_ctgp and set_dynamic_boost fail closed
    let fail_transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let fail_backend = UwccBackend::new(Arc::clone(&fail_transport) as _, None, None);
    fail_transport.clear_journal();
    fail_transport.set_fail_writes(true);

    assert!(matches!(
        fail_backend.set_ctgp(160),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        fail_backend.set_dynamic_boost(20),
        Err(PlatformError::Unavailable)
    ));
    assert!(fail_transport.journal().is_empty());
}

#[test]
fn uwcc_backend_manual_fan_speed_bounds_and_unavailable_transport() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // Valid fan indices (0 = CPU, 1 = GPU) across boundary percentages 0, 50, 100
    for (percent, expected_raw) in [(0u8, 0u8), (50, 100), (100, 200)] {
        backend.set_fan_speed_percent(0, percent).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE),
            Some(expected_raw)
        );
        assert_ne!(
            transport
                .get_reg(uwcc_ec_reg::FAN_MANUAL_MODE)
                .unwrap_or_default()
                & uwcc_ec_reg::FAN_MODE_USER_BIT,
            0
        );

        backend.set_fan_speed_percent(1, percent).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::GPU_FAN_DUTY_WRITE),
            Some(expected_raw)
        );
    }

    // Invalid fan index 2 and out-of-range percentage 101 rejected before EC write
    transport.clear_journal();
    assert!(matches!(
        backend.set_fan_speed_percent(2, 50),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_fan_speed_percent(0, 101),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_fan_speed_percent(1, 101),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(transport.journal().is_empty());

    // Disconnected/unavailable transport fails closed on reads and writes
    transport.set_available(false);
    assert!(!backend.is_available());
    assert!(matches!(
        backend.set_fan_speed_percent(0, 50),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.set_fans_auto(),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_speed_percent(0),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_rpm(0),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        backend.read_fan_temp(0),
        Err(PlatformError::Unavailable)
    ));
}

#[test]
fn ramfan_validation_matrix_and_fan_boost_transitions() {
    use ucc_hardware::RAMFAN_MAX_TEMP_C;

    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_reg(ramfan_reg::FAN_MANUAL_MODE, 0x80);
    let controller = RamFanController::new(Arc::clone(&transport) as _);
    transport.clear_journal();

    // 1. Duty > 100 rejected on CPU and GPU
    let mut bad_cpu_duty = RamFanCurve::balanced_default();
    bad_cpu_duty.cpu[RAMFAN_POINTS - 1].duty_percent = 101;
    assert!(matches!(
        controller.apply_curve(&bad_cpu_duty),
        Err(PlatformError::InvalidArgument(_))
    ));

    let mut bad_gpu_duty = RamFanCurve::balanced_default();
    bad_gpu_duty.gpu[RAMFAN_POINTS - 1].duty_percent = 101;
    assert!(matches!(
        controller.apply_curve(&bad_gpu_duty),
        Err(PlatformError::InvalidArgument(_))
    ));

    // 2. Temp > 115 C rejected on CPU and GPU
    let mut bad_cpu_temp = RamFanCurve::balanced_default();
    bad_cpu_temp.cpu[RAMFAN_POINTS - 1].temp_c = RAMFAN_MAX_TEMP_C + 1;
    assert!(matches!(
        controller.apply_curve(&bad_cpu_temp),
        Err(PlatformError::InvalidArgument(_))
    ));

    let mut bad_gpu_temp = RamFanCurve::balanced_default();
    bad_gpu_temp.gpu[RAMFAN_POINTS - 1].temp_c = RAMFAN_MAX_TEMP_C + 1;
    assert!(matches!(
        controller.apply_curve(&bad_gpu_temp),
        Err(PlatformError::InvalidArgument(_))
    ));

    // 3. Non-monotonic duty rejected on CPU and GPU
    let mut non_mono_cpu_duty = RamFanCurve::balanced_default();
    non_mono_cpu_duty.cpu[6].duty_percent = non_mono_cpu_duty.cpu[5].duty_percent - 1;
    assert!(matches!(
        controller.apply_curve(&non_mono_cpu_duty),
        Err(PlatformError::InvalidArgument(_))
    ));

    let mut non_mono_gpu_duty = RamFanCurve::balanced_default();
    non_mono_gpu_duty.gpu[6].duty_percent = non_mono_gpu_duty.gpu[5].duty_percent - 1;
    assert!(matches!(
        controller.apply_curve(&non_mono_gpu_duty),
        Err(PlatformError::InvalidArgument(_))
    ));

    assert!(transport.journal().is_empty());
    assert!(!controller.is_custom_active());

    // 4. Fan boost transitions WITHOUT active custom curve use RMW on 0x0751 BIT(6).
    controller.set_fan_boost(true).unwrap();
    assert!(controller.is_fan_boost_enabled());
    assert!(!controller.is_custom_active());
    assert_eq!(
        transport.get_reg(ramfan_reg::FAN_MANUAL_MODE),
        Some(0x80 | ramfan_flags::FAN_MODE_BOOST)
    );
    assert_eq!(transport.get_reg(ramfan_reg::AP_OEM_6), None);

    controller.set_fan_boost(false).unwrap();
    assert!(!controller.is_fan_boost_enabled());
    assert_eq!(transport.get_reg(ramfan_reg::FAN_MANUAL_MODE), Some(0x80));

    // 5. Fan boost transitions WITH active custom curve keep 0x07C6 BIT(2) latched.
    let valid_curve = RamFanCurve::balanced_default();
    controller.apply_curve(&valid_curve).unwrap();
    assert!(controller.is_custom_active());

    controller.set_fan_boost(true).unwrap();
    assert!(controller.is_fan_boost_enabled());
    assert_eq!(
        transport.get_reg(ramfan_reg::FAN_MANUAL_MODE),
        Some(0x80 | ramfan_flags::FAN_MODE_BOOST)
    );
    assert_eq!(
        transport.get_reg(ramfan_reg::AP_OEM_6),
        Some(ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL)
    );

    controller.set_fan_boost(false).unwrap();
    assert!(!controller.is_fan_boost_enabled());
    assert!(controller.is_custom_active());
    assert_eq!(transport.get_reg(ramfan_reg::FAN_MANUAL_MODE), Some(0x80));
    assert_eq!(
        transport.get_reg(ramfan_reg::AP_OEM_6),
        Some(ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL)
    );

    // Unavailable transport fails closed
    transport.set_available(false);
    assert!(matches!(
        controller.set_fan_boost(true),
        Err(PlatformError::Unavailable)
    ));
}

#[test]
fn usb_webcam_vid_pid_filter_multi_cam_and_errors() {
    use ucc_hardware::UsbWebcamController;

    let sysfs = Arc::new(MockSysfs::new());

    // Camera 1: integrated RGB+IR webcam at 1-6
    sysfs.set_file("/sys/bus/usb/devices/1-6/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idVendor", "04f2");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idProduct", "b751");
    sysfs.set_file("/sys/bus/usb/devices/1-6/product", "Integrated Camera");
    sysfs.set_file("/sys/bus/usb/devices/1-6:1.0/bInterfaceClass", "0e");

    // Camera 2: external USB UVC webcam at 2-3
    sysfs.set_file("/sys/bus/usb/devices/2-3/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/2-3/idVendor", "046d");
    sysfs.set_file("/sys/bus/usb/devices/2-3/idProduct", "0825");
    sysfs.set_file("/sys/bus/usb/devices/2-3/product", "External UVC Cam");
    sysfs.set_file("/sys/bus/usb/devices/2-3:1.0/bInterfaceClass", "0E");

    // Non-camera HID device at 1-4
    sysfs.set_file("/sys/bus/usb/devices/1-4/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-4/idVendor", "048d");
    sysfs.set_file("/sys/bus/usb/devices/1-4/idProduct", "600b");
    sysfs.set_file("/sys/bus/usb/devices/1-4:1.0/bInterfaceClass", "03");

    // Unfiltered controller discovers and toggles both cameras
    let all_cams = UsbWebcamController::new(Arc::clone(&sysfs) as _);
    let discovered = all_cams.discover_webcams().unwrap();
    assert_eq!(discovered.len(), 2);
    assert_eq!(discovered[0].vendor_id, "04f2");
    assert_eq!(discovered[0].product_id, "b751");
    assert_eq!(discovered[1].vendor_id, "046d");
    assert_eq!(discovered[1].product_id, "0825");

    all_cams.set_enabled(false).unwrap();
    assert!(!all_cams.is_enabled().unwrap());
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/1-6/authorized")
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/2-3/authorized")
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/1-4/authorized")
            .as_deref(),
        Some("1")
    );

    all_cams.set_enabled(true).unwrap();
    assert!(all_cams.is_enabled().unwrap());

    // VID/PID filter (case-insensitive) restricts discovery and toggling to matching camera
    let filtered =
        UsbWebcamController::new(Arc::clone(&sysfs) as _).with_vid_pid_filter("04F2", "B751");
    let matched = filtered.discover_webcams().unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].vendor_id, "04f2");

    filtered.set_enabled(false).unwrap();
    assert!(!filtered.is_enabled().unwrap());
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/1-6/authorized")
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        sysfs
            .get_file("/sys/bus/usb/devices/2-3/authorized")
            .as_deref(),
        Some("1")
    );

    // Non-matching VID/PID filter yields Unsupported on read/write
    let no_match =
        UsbWebcamController::new(Arc::clone(&sysfs) as _).with_vid_pid_filter("dead", "beef");
    assert!(no_match.discover_webcams().unwrap().is_empty());
    assert!(matches!(
        no_match.is_enabled(),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        no_match.set_enabled(false),
        Err(PlatformError::Unsupported(_))
    ));

    // Missing /sys/bus/usb/devices root returns Unsupported
    let empty_sysfs = Arc::new(MockSysfs::new());
    let missing_root = UsbWebcamController::new(empty_sysfs);
    assert!(matches!(
        missing_root.discover_webcams(),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        missing_root.is_enabled(),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        missing_root.set_enabled(true),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn wmi_uinput_mock_emitter_error_propagation_and_unknown_codes() {
    let emitter = MockUinputEmitter::new();
    emitter.set_fail(true);

    // Known WMI codes attempt key emission and propagate Unavailable when failing
    let known_evt = UwccWmiEvent {
        timestamp_ns: 1000,
        code: wmi_code::FN_LOCK_TOGGLE,
        payload: 1,
    };
    assert!(matches!(
        emitter.handle_wmi_event(known_evt),
        Err(PlatformError::Unavailable)
    ));
    assert!(matches!(
        emitter.emit_hotkey(UwccHotkeyEvent::WebcamToggle),
        Err(PlatformError::Unavailable)
    ));
    assert!(emitter.emitted_keys().is_empty());

    // Unknown WMI codes do not emit keys, so they succeed cleanly even when set_fail(true)
    let unknown_evt = UwccWmiEvent {
        timestamp_ns: 2000,
        code: 0xBEEF,
        payload: 0,
    };
    assert_eq!(
        emitter.handle_wmi_event(unknown_evt).unwrap(),
        UwccHotkeyEvent::Unknown(0xBEEF)
    );
    assert!(!emitter
        .emit_hotkey(UwccHotkeyEvent::Unknown(0xCAFE))
        .unwrap());
    assert!(emitter.emitted_keys().is_empty());

    // Recovering emitter resumes normal key emission
    emitter.set_fail(false);
    let webcam_evt = UwccWmiEvent {
        timestamp_ns: 3000,
        code: wmi_code::WEBCAM_TOGGLE,
        payload: 1,
    };
    assert_eq!(
        emitter.handle_wmi_event(webcam_evt).unwrap(),
        UwccHotkeyEvent::WebcamToggle
    );
    assert_eq!(emitter.emitted_keys(), vec![linux_key::KEY_CAMERA]);
    emitter.clear();
    assert!(emitter.emitted_keys().is_empty());
}

#[test]
fn uwcc_backend_ignores_0xff_unpopulated_ec_tdp_ceiling_sentinel() {
    use ucc_hardware::UWCC_SMRW_MAX_LEN;
    let transport = Arc::new(MockUwccTransport::new());
    // Native 12-byte INOU0000 BX90 table: PL1=205W, PL2=205W, PL4=250W.
    let mut bx90 = [0u8; UWCC_SMRW_MAX_LEN];
    bx90[..12].copy_from_slice(&[
        0xCD, 0xCD, 0xFA, 0x05, 0x00, 0x19, 0x57, 0x96, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    transport.set_smrw_table(0, bx90);
    transport.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    // Simulate an SKU where EC 0x07A7..=0x07A9 are unprogrammed (0xFF sentinel).
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL1_MAX, 0xFF);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL2_MAX, 0xFF);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL4_MAX, 0xFF);

    let backend = UwccBackend::new(transport, None, None);
    let limits = backend.smrw_limits();
    assert_eq!(limits.pl1_max_w, 205);
    assert_eq!(limits.pl2_max_w, 205);
    assert_eq!(limits.pl4_max_w, 250);
}

#[test]
fn uwcc_backend_decodes_12byte_dsdt_g2x9_smrw_without_fallback() {
    use ucc_hardware::UWCC_SMRW_MAX_LEN;

    struct CountingSmrwTransport {
        inner: MockUwccTransport,
        calls_over_12: AtomicUsize,
    }

    impl UwccTransport for CountingSmrwTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<ucc_hardware::UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            if req.len > 12 {
                self.calls_over_12.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, watts: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, watts)
        }
        fn poll_event(&self) -> Result<Option<ucc_hardware::UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
        fn mux_get(&self) -> Result<ucc_hardware::UwccMuxState, PlatformError> {
            self.inner.mux_get()
        }
        fn mux_set(&self, boot_mode: u32) -> Result<(), PlatformError> {
            self.inner.mux_set(boot_mode)
        }
    }

    let inner = MockUwccTransport::chassis_0x1a_default();
    // data[3]=0x0A (10C TCC offset), data[4]=0x46 (70W cTGP offset), data[5]=0x19 (25W DB), data[7]=0x50 (80W base TGP)
    // -> base_tgp_w=80, ctgp_min_w=80, ctgp_max_w=80+70=150 (DB 25W is NOT added to ctgp_max_w!).
    let mut g2x9 = [0u8; UWCC_SMRW_MAX_LEN];
    g2x9[..12].copy_from_slice(&[
        0xD2, 0xD2, 0xD2, 0x0A, 0x46, 0x19, 0x57, 0x50, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    inner.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, g2x9);

    let counting = Arc::new(CountingSmrwTransport {
        inner,
        calls_over_12: AtomicUsize::new(0),
    });
    let backend = UwccBackend::new(Arc::clone(&counting) as Arc<dyn UwccTransport>, None, None);
    let limits = backend.smrw_limits();

    assert_eq!(counting.calls_over_12.load(Ordering::SeqCst), 0);
    assert_eq!(limits.pl1_max_w, 210);
    assert_eq!(limits.pl2_max_w, 210);
    assert_eq!(limits.pl4_max_w, 210);
    assert_eq!(limits.tcc_max_offset_c, 10);
    assert_eq!(limits.base_tgp_w, 80);
    assert_eq!(limits.ctgp_min_w, 80);
    assert_eq!(limits.ctgp_max_w, 150);
    assert_eq!(limits.dynamic_boost_min_w, 0);
    assert_eq!(limits.dynamic_boost_max_w, 25);
}

#[test]
fn uwcc_12byte_smrw_rejects_excessive_base_tgp_and_ctgp_over_byte_ceiling() {
    // base_tgp_w (data[7]) = 252 > 250 -> rejected.
    let over_base = [
        0xD2, 0xD2, 0xD2, 0x0A, 0, 0, 0x57, 252, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    assert!(SmrwPowerLimits::decode_inou0000_12byte(&over_base).is_none());

    // base_tgp_w (data[7]) = 200 <= 250, ctgp_offset (data[4]) = 60 -> ctgp_max = 260 > 255 -> rejected.
    let over_ctgp = [
        0xD2, 0xD2, 0xD2, 0x0A, 60, 25, 0x57, 200, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    assert!(SmrwPowerLimits::decode_inou0000_12byte(&over_ctgp).is_none());
}

#[test]
fn uwcc_backend_charging_profile_rmw_ctgp_and_lid_logo_ec_sequence() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_reg(0x0767, 0x01); // WIN_LOCK_TRIGGER must remain untouched
    transport.set_reg(0x07A6, 0x89); // BIT(7)=1, BIT(3)=1 (touchpad LED!), BIT(0)=1, BITS(5:4)=00 (high_capacity)
    transport.set_reg(0x07AB, 0x05); // bit0=exists, bit2=preserved
    transport.set_reg(0x07C5, 0x08); // Whisper Mode BIT(6) = 0 so BIT(5) can toggle safely

    let backend = UwccBackend::new(Arc::clone(&transport) as Arc<dyn UwccTransport>, None, None);
    let platform: &dyn PlatformBackend = &backend;

    // Offset 0 in 0x0788 is VALID and returns base_tgp_w (150W)!
    assert!(platform.read_ctgp_limits().is_some());
    assert_eq!(platform.read_ctgp_watts().unwrap(), 150);
    platform.set_ctgp_watts(170).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::CTGP_WATTS), Some(20));
    // Live 0x0788 readback returns base_tgp_w + EC[0x0788].
    transport.set_reg(uwcc_ec_reg::CTGP_LIVE_OFFSET, 20);
    assert_eq!(platform.read_ctgp_watts().unwrap(), 170);

    // Charging profile RMW uses mask 0x30 (0x00/0x10/0x20), strictly preserving BIT(3) touchpad LED (0x08)!
    assert_eq!(
        platform.charging_profiles_available(),
        vec!["high_capacity", "balanced", "stationary"]
    );
    assert_eq!(platform.read_charging_profile().unwrap(), "high_capacity");

    platform.set_charging_profile("balanced").unwrap();
    assert_eq!(transport.get_reg(0x07A6), Some(0x99));
    assert_eq!(platform.read_charging_profile().unwrap(), "balanced");

    platform.set_charging_profile("stationary").unwrap();
    assert_eq!(transport.get_reg(0x07A6), Some(0xA9));
    assert_eq!(platform.read_charging_profile().unwrap(), "stationary");

    platform.set_charging_profile("high_capacity").unwrap();
    assert_eq!(transport.get_reg(0x07A6), Some(0x89));
    assert!(platform.set_charging_profile("invalid_mode").is_err());

    // Also works when BIT(3) touchpad LED is 0 (0x00 / 0x10 / 0x20).
    transport.set_reg(0x07A6, 0x00);
    assert_eq!(platform.read_charging_profile().unwrap(), "high_capacity");
    platform.set_charging_profile("balanced").unwrap();
    assert_eq!(transport.get_reg(0x07A6), Some(0x10));

    // Unrecognized battery mode bits (0x30) return Unavailable.
    transport.set_reg(0x07A6, 0x30);
    assert!(platform.read_charging_profile().is_err());

    // Lid logo EC sequence: 5 brightness levels (0x01/0x21/0x41/0x61/0x81), symmetrical 0x07C5 BIT(5), and readback.
    assert!(platform.has_lid_logo_ec());
    platform.set_lid_logo_ec(true, 0, 255, 128, 50).unwrap();
    assert_eq!(transport.get_reg(0x07AB), Some(0x25));
    platform.set_lid_logo_ec(true, 0, 255, 128, 100).unwrap();
    assert_eq!(transport.get_reg(0x07AB), Some(0x45));
    platform.set_lid_logo_ec(true, 0, 255, 128, 160).unwrap();
    assert_eq!(transport.get_reg(0x07AB), Some(0x65));
    platform.set_lid_logo_ec(true, 0, 255, 128, 255).unwrap();
    assert_eq!(transport.get_reg(0x0767), Some(0x01));
    assert_eq!(transport.get_reg(0x07C5), Some(0x28));
    assert_eq!(transport.get_reg(0x0769), Some(0));
    assert_eq!(transport.get_reg(0x076A), Some(50));
    assert_eq!(transport.get_reg(0x076B), Some(25));
    assert_eq!(transport.get_reg(0x07AB), Some(0x85));
    assert_eq!(transport.get_reg(0x078C), Some(0x10));
    let (en, r, g, b, br) = backend.read_lid_logo_ec().unwrap();
    assert!(en);
    assert_eq!((r, g, b, br), (0, 255, 128, 255));

    // Disable symmetrically clears 0x07C5 BIT(5) (0x28 -> 0x08).
    platform.set_lid_logo_ec(false, 0, 0, 0, 0).unwrap();
    assert_eq!(transport.get_reg(0x07AB), Some(0x05));
    assert_eq!(transport.get_reg(0x07C5), Some(0x08));
    assert_eq!(transport.get_reg(0x078C), Some(0x10));

    // When Whisper Mode BIT(6) is set in 0x07C5, lid logo MUST NOT clobber 0x07C5,
    // and 0x078C commit MUST preserve EC level/status bits outside BIT(4).
    transport.set_reg(0x07C5, 0x48);
    transport.set_reg(0x078C, 0xA3);
    platform.set_lid_logo_ec(true, 255, 0, 0, 255).unwrap();
    assert_eq!(transport.get_reg(0x07C5), Some(0x48));
    assert_eq!(transport.get_reg(0x078C), Some(0xB3));
    transport.set_reg(0x078C, 0x62);
    platform.set_lid_logo_ec(false, 0, 0, 0, 0).unwrap();
    assert_eq!(transport.get_reg(0x07C5), Some(0x48));
    assert_eq!(transport.get_reg(0x078C), Some(0x72));

    // Hardware without LOGO_EXISTS_BIT rejects set_lid_logo_ec without forging bit 0.
    transport.set_reg(0x07AB, 0x00);
    assert!(!platform.has_lid_logo_ec());
    assert!(platform.set_lid_logo_ec(true, 255, 0, 0, 255).is_err());
    assert_eq!(transport.get_reg(0x07AB), Some(0x00));
}

#[test]
fn uwcc_backend_api_version_and_capability_flags_enforcement() {
    use ucc_hardware::{UWCC_API_VERSION, UWCC_FLAG_HAS_EC, UWCC_FLAG_HAS_SMRW};

    // 1. API version mismatch disables availability, capabilities, and operations.
    let bad_ver = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = bad_ver.get_info().unwrap();
    info.api_version = UWCC_API_VERSION + 1;
    bad_ver.set_info(info);
    let bad_backend = UwccBackend::new(bad_ver, None, None);
    assert!(!bad_backend.is_available());
    assert!(!bad_backend.capabilities().device.fan_control);
    assert_eq!(bad_backend.capabilities().tdp_channels, 0);
    assert!(matches!(
        bad_backend.read_fan_temp(0),
        Err(PlatformError::Unsupported(_))
    ));

    // 2. Missing EC/PWUP/WMI_EVENTS flags gate capabilities and methods fail-closed.
    let no_ec = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = no_ec.get_info().unwrap();
    info.flags = UWCC_FLAG_HAS_SMRW; // No EC, PWUP, or WMI_EVENTS
    no_ec.set_info(info);
    let no_ec_backend = UwccBackend::new(no_ec, None, None);
    assert!(no_ec_backend.is_available());
    assert!(!no_ec_backend.capabilities().device.fan_control);
    assert!(!no_ec_backend.capabilities().device.tdp_control);
    assert_eq!(no_ec_backend.capabilities().device.number_of_fans, 0);
    assert!(matches!(
        no_ec_backend.read_fan_temp(0),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        no_ec_backend.set_pwup(true, 1),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        no_ec_backend.poll_wmi_event(),
        Err(PlatformError::Unsupported(_))
    ));

    // 3. EC-only flags (without UWCC_FLAG_HAS_DEADMAN) enable EC telemetry/TDP while
    // keeping manual fan control fail-closed until dead-man support is advertised.
    let ec_only = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = ec_only.get_info().unwrap();
    info.flags = UWCC_FLAG_HAS_EC;
    ec_only.set_info(info);
    let ec_only_backend = UwccBackend::new(ec_only, None, None);
    assert!(!ec_only_backend.capabilities().device.fan_control);
    assert!(!ec_only_backend.capabilities().device.fans_off_available);
    assert!(ec_only_backend.capabilities().device.tdp_control);
    assert!(ec_only_backend.read_fan_temp(0).is_ok());

    let ec_and_deadman = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info_dm = ec_and_deadman.get_info().unwrap();
    info_dm.flags = UWCC_FLAG_HAS_EC | ucc_hardware::uwcc::UWCC_FLAG_HAS_DEADMAN_TOKEN;
    ec_and_deadman.set_info(info_dm);
    let ec_dm_backend = UwccBackend::new(ec_and_deadman, None, None);
    assert!(ec_dm_backend.capabilities().device.fan_control);
    assert!(ec_dm_backend.capabilities().device.fans_off_available);
    assert!(matches!(
        ec_only_backend.set_pwup(true, 1),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        ec_only_backend.poll_wmi_event(),
        Err(PlatformError::Unsupported(_))
    ));
}

#[test]
fn uwcc_set_fans_auto_clears_manual_mode_even_when_ramfan_restore_fails() {
    struct FailRamFanLatchTransport(MockUwccTransport);
    impl UwccTransport for FailRamFanLatchTransport {
        fn is_available(&self) -> bool {
            self.0.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.0.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.0.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == ramfan_reg::AP_OEM_6 {
                return Err(PlatformError::Unavailable);
            }
            self.0.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.0.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.0.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.0.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.0.poll_event()
        }
    }

    let inner = MockUwccTransport::chassis_0x1a_default();
    inner.set_reg(
        ramfan_reg::AP_OEM_6,
        ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
    );
    inner.set_reg(
        uwcc_ec_reg::FAN_MANUAL_MODE,
        0x03 | uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT,
    );
    let transport = Arc::new(FailRamFanLatchTransport(inner));
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // Must return Err because ramfan 0x07C6 restore failed, YET still clear FAN_MODE_USER_BIT & BOOST!
    assert!(backend.set_fans_auto().is_err());
    assert_eq!(
        transport.0.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(0x03)
    );
}

#[test]
fn ramfan_diff_write_cache_skips_unchanged_and_invalidates_on_reset_or_error() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let ctrl = RamFanController::new(Arc::clone(&transport) as _);
    let mut curve = RamFanCurve::balanced_default();

    // First apply writes: 0x07C5 BIT(7) + 94 table bytes (skipping DownT[0] at 0x0F10 & 0x0F40) + 0x07C6 BIT(2) = 96 writes.
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    assert_eq!(transport.journal().len(), 96);

    // Re-applying identical curve performs 0 EC writes.
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    assert_eq!(transport.journal().len(), 0);

    // Modifying a single breakpoint duty writes: 0x07C6 BIT(2)=0 + 1 duty byte + 0x07C6 BIT(2)=1 = 3 writes.
    curve.cpu[RAMFAN_POINTS - 1].duty_percent = 99;
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    assert_eq!(transport.journal().len(), 3);

    // restore_firmware_auto invalidates cache so next apply writes 94 table bytes + 0x07C6 BIT(2)=1 = 95 writes
    // (0x07C5 BIT(7) is already 1 and 0x07C6 BIT(2) is already 0, so RMW skips no-op writes).
    ctrl.restore_firmware_auto().unwrap();
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    assert_eq!(transport.journal().len(), 95);

    // Write failure invalidates cache so subsequent apply writes all 95 registers again.
    curve.gpu[RAMFAN_POINTS - 1].duty_percent = 98;
    transport.set_fail_writes(true);
    assert!(ctrl.apply_curve(&curve).is_err());
    transport.set_fail_writes(false);
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    // 0x07C6 BIT(2) was still 1 from before failed write, so: clear 0x07C6 + 94 table bytes + set 0x07C6 = 96 writes.
    assert_eq!(transport.journal().len(), 96);

    // External EC reset clearing 0x07C6 BIT(2) behind the controller's back must force a full re-upload
    // even when re-applying the exact same curve.
    let prev_c6 = transport.get_reg(ramfan_reg::AP_OEM_6).unwrap_or(0);
    transport.set_reg(
        ramfan_reg::AP_OEM_6,
        prev_c6 & !ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
    );
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    assert_eq!(transport.journal().len(), 95);
    assert_ne!(
        transport.get_reg(ramfan_reg::AP_OEM_6).unwrap_or(0)
            & ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
        0
    );

    // Explicit invalidate_cache() (e.g. post-suspend) also forces a full table re-upload on identical curve.
    ctrl.invalidate_cache();
    transport.clear_journal();
    ctrl.apply_curve(&curve).unwrap();
    assert_eq!(transport.journal().len(), 96);
    assert_ne!(
        transport.get_reg(ramfan_reg::AP_OEM_6).unwrap_or(0)
            & ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
        0
    );
}

#[test]
fn webcam_ttl_cache_and_bounded_sysfs_journal_and_d3cold_temp_guard() {
    use std::time::Duration;
    use ucc_hardware::ioctl::requests;
    use ucc_hardware::sysfs::{SysfsWriteJournal, DEFAULT_MAX_JOURNAL_ENTRIES};
    use ucc_hardware::uwcc::UsbWebcamController;

    // 1. Webcam TTL cache skips redundant sysfs scans within TTL and rescans after invalidation.
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file("/sys/bus/usb/devices/1-6/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idVendor", "04f2");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idProduct", "b751");
    sysfs.set_file("/sys/bus/usb/devices/1-6:1.0/bInterfaceClass", "0e");

    let webcam =
        UsbWebcamController::new(Arc::clone(&sysfs) as _).with_cache_ttl(Duration::from_secs(60));
    assert_eq!(webcam.discover_webcams().unwrap().len(), 1);

    // Adding a second camera is not seen while within TTL, then seen after invalidation.
    sysfs.set_file("/sys/bus/usb/devices/1-7/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-7/idVendor", "04f2");
    sysfs.set_file("/sys/bus/usb/devices/1-7/idProduct", "b752");
    sysfs.set_file("/sys/bus/usb/devices/1-7:1.0/bInterfaceClass", "0e");
    assert_eq!(webcam.discover_webcams().unwrap().len(), 1);
    webcam.invalidate_cache();
    assert_eq!(webcam.discover_webcams().unwrap().len(), 2);

    // 2. Bounded SysfsWriteJournal evicts oldest entries FIFO at cap.
    let journal = SysfsWriteJournal::with_max_entries(4);
    for i in 0..10 {
        journal.record(format!("/sys/test/{i}"), format!("{i}"), true);
    }
    assert_eq!(journal.count(), 4);
    let payloads: Vec<String> = journal.entries().into_iter().map(|e| e.payload).collect();
    assert_eq!(payloads, vec!["6", "7", "8", "9"]);
    assert_eq!(
        SysfsWriteJournal::new().max_entries(),
        DEFAULT_MAX_JOURNAL_ENTRIES
    );

    // 3. TuxedoIoBackend rejects D3cold/sentinel temperatures > 150 C.
    let hw = MockHardwareIo::new();
    hw.set_i32_read(requests::R_HWCHECK_UW, 1);
    hw.set_i32_read(requests::R_UW_FAN_TEMP, 255);
    let backend = TuxedoIoBackend::new(hw, None, None);
    assert!(matches!(
        backend.read_fan_temp(0),
        Err(PlatformError::SensorUnavailable(0))
    ));
}

#[test]
fn set_tdp_latches_ap_oem_manual_ctrl_preserving_upper_bits() {
    let transport = Arc::new(MockUwccTransport::new());
    transport.set_reg(uwcc_ec_reg::AP_OEM, 0x80);
    let backend = UwccBackend::new(transport.clone(), None, None);

    backend.set_tdp(0, 120).expect("set PL1");
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::AP_OEM),
        Some(0x81),
        "set_tdp must RMW BIT(0) on 0x0741 without clobbering upper bits"
    );
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL1_WATTS), Some(120));
}

#[test]
fn wmi_0x00b0_is_performance_mode_not_touchpad_toggle() {
    assert_eq!(wmi_code::PERF_MODE_CYCLE, 0x00B0);
    assert_eq!(wmi_code::TOUCHPAD_TOGGLE_ON, 0x0004);
    assert_eq!(wmi_code::TOUCHPAD_TOGGLE_OFF, 0x0005);
    assert_eq!(wmi_code::TOUCHPAD_TOGGLE, 0x0005);
    assert_eq!(
        translate_wmi_event(UwccWmiEvent {
            timestamp_ns: 1,
            code: 0x00B0,
            payload: 0,
        }),
        UwccHotkeyEvent::PerformanceModeCycle
    );
    assert_ne!(
        ucc_hardware::uwcc::hotkey_to_linux_keycode(UwccHotkeyEvent::PerformanceModeCycle),
        Some(linux_key::KEY_TOUCHPAD_TOGGLE)
    );
    assert_eq!(
        translate_wmi_event(UwccWmiEvent {
            timestamp_ns: 2,
            code: 0x0004,
            payload: 0,
        }),
        UwccHotkeyEvent::TouchpadToggle
    );
    assert_eq!(
        translate_wmi_event(UwccWmiEvent {
            timestamp_ns: 3,
            code: 0x0005,
            payload: 0,
        }),
        UwccHotkeyEvent::TouchpadToggle
    );
}

#[test]
fn chassis_0x1a_custom_mode_tdp_profiles_mode_enable_and_drop_cleanup() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // Seed realistic X6AR55xY registers including PL4D (BIT(7) = 0x80) on 0x0727
    // and non-zero 0x0753 (CPU VRM current limit) that MUST NOT be clobbered.
    transport.set_reg(uwcc_ec_reg::AP_OEM, 0x80);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x48);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80); // PL4D = 1
    transport.set_reg(
        uwcc_ec_reg::AP_OEM_6,
        0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
    );
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x10); // Turbo
    transport.set_reg(uwcc_ec_reg::CPU_VRM_CURRENT_LIMIT, 0x55);

    {
        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

        // 1. set_tdp activates Custom mode on 0x1A while preserving PL4D (BIT(7) on 0x0727).
        backend.set_tdp(0, 120).unwrap();
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM), Some(0x81));
        assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0xC8));
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0xC0),
            "CUME BIT(6) must be set while strictly preserving PL4D BIT(7)"
        );
        // Direct manual fan duty must clear 0x07C6 BIT(2) (preserving BIT(6)=0x40).
        backend.set_fan_speed_percent(0, 75).unwrap();
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM_6), Some(0x40));
        assert_eq!(transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x80));
        assert_eq!(transport.get_reg(uwcc_ec_reg::PL1_WATTS), Some(120));
        assert_eq!(backend.read_perf_profile().unwrap(), 3);
        assert_eq!(backend.read_pmsc_mode().unwrap(), "custom");

        // 2. Switching to Office (1) and Gaming (2) clears CUME while keeping PL4D untouched.
        backend.set_perf_profile(1).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0x80)
        );
        assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x48));
        assert_eq!(transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0xA0));
        assert_eq!(backend.read_perf_profile().unwrap(), 1);
        assert_eq!(backend.read_pmsc_mode().unwrap(), "office");

        backend.set_perf_profile(2).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0x80)
        );
        assert_eq!(transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x00));
        assert_eq!(backend.read_perf_profile().unwrap(), 2);
        assert_eq!(backend.read_pmsc_mode().unwrap(), "gaming");

        backend.set_perf_profile(3).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0xC0)
        );
        assert_eq!(backend.read_perf_profile().unwrap(), 3);

        // 3. set_mode_enable toggles 0x0741 BIT(0) on 0x1A and NEVER touches 0x0753.
        backend.set_mode_enable(false).unwrap();
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM), Some(0x80));
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CPU_VRM_CURRENT_LIMIT),
            Some(0x55)
        );
        backend.set_mode_enable(true).unwrap();
        assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM), Some(0x81));
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CPU_VRM_CURRENT_LIMIT),
            Some(0x55)
        );

        // Re-arm RamFan latch and Fan Boost to verify full Drop cleanup order.
        transport.set_reg(
            uwcc_ec_reg::AP_OEM_6,
            0x40 | uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
        );
        backend.set_fan_boost(true).unwrap();
        transport.clear_journal();
    }

    // 4. Dropping UwccBackend clears 0x07C6 BIT(2), 0x0751 BIT(7|6), CUME/0x0726 BIT(7), then 0x0741 BIT(0).
    assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM_6), Some(0x40));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
            & (uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT),
        0,
        "Drop must clear both UFME (BIT 7) and BOOST (BIT 6) so 0x1A does not fall into 45 W Office mode"
    );
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
        Some(0x80),
        "Drop must clear CUME BIT(6) while strictly preserving PL4D BIT(7)"
    );
    assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x48));
    assert_eq!(transport.get_reg(uwcc_ec_reg::AP_OEM), Some(0x80));

    let ec_write_addrs: Vec<u16> = transport
        .journal()
        .into_iter()
        .filter_map(|w| match w {
            UwccTransportWrite::EcWrite { addr, .. } => Some(addr),
            _ => None,
        })
        .collect();
    let idx_c6 = ec_write_addrs
        .iter()
        .position(|&a| a == uwcc_ec_reg::AP_OEM_6)
        .unwrap();
    let idx_51 = ec_write_addrs
        .iter()
        .position(|&a| a == uwcc_ec_reg::FAN_MANUAL_MODE)
        .unwrap();
    let idx_27 = ec_write_addrs
        .iter()
        .position(|&a| a == uwcc_ec_reg::CUSTOM_MODE_ENABLE)
        .unwrap();
    let idx_26 = ec_write_addrs
        .iter()
        .position(|&a| a == uwcc_ec_reg::CUSTOM_MODE_CTRL)
        .unwrap();
    let idx_41 = ec_write_addrs
        .iter()
        .position(|&a| a == uwcc_ec_reg::AP_OEM)
        .unwrap();
    assert!(idx_c6 < idx_51 && idx_51 < idx_27 && idx_27 < idx_26 && idx_26 < idx_41);
}

#[test]
fn chassis_0x1a_fan_boost_hysteresis_and_custom_mode_0706() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_reg(uwcc_ec_reg::AP_OEM, 0x80);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x00);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // set_tdp latches 0x0706 = 0x41
    backend.set_tdp(0, 150).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_0706), Some(0x41));

    // 100% fan target enables FAN_MODE_BOOST (0x0751 BIT(6)) for ~5200+ RPM
    backend.set_fan_speed_percent(0, 100).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT)
    );

    // 96% stays in hysteresis band (boost remains set)
    backend.set_fan_speed_percent(0, 96).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT)
    );

    // Below 95% clears FAN_MODE_BOOST
    backend.set_fan_speed_percent(0, 90).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(uwcc_ec_reg::FAN_MODE_USER_BIT)
    );

    // Explicit set_fan_boost toggles 0x0751 BIT(6) on 0x1A
    backend.set_fan_boost(true).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT)
    );
    backend.set_fan_boost(false).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(uwcc_ec_reg::FAN_MODE_USER_BIT)
    );

    // Best-effort 0x0706 write rejection (e.g. older kernel allowlist) must not abort set_tdp.
    struct Fail0706Transport(MockUwccTransport);
    impl UwccTransport for Fail0706Transport {
        fn is_available(&self) -> bool {
            self.0.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.0.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.0.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::CUSTOM_MODE_0706 {
                return Err(PlatformError::InvalidArgument(
                    "0x0706 blocked by allowlist",
                ));
            }
            self.0.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.0.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.0.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.0.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.0.poll_event()
        }
    }
    let inner_0706 = MockUwccTransport::chassis_0x1a_default();
    inner_0706.set_reg(uwcc_ec_reg::CUSTOM_MODE_0706, 0x40);
    inner_0706.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
    let tx_0706 = Arc::new(Fail0706Transport(inner_0706));
    let backend_0706 = UwccBackend::new(Arc::clone(&tx_0706) as _, None, None);
    backend_0706.set_tdp(0, 140).unwrap();
    assert_eq!(tx_0706.0.get_reg(uwcc_ec_reg::PL1_WATTS), Some(140));
    assert_eq!(tx_0706.0.get_reg(uwcc_ec_reg::CUSTOM_MODE_0706), Some(0x40));
    assert_eq!(
        tx_0706.0.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
        Some(0xC0)
    );
}

#[test]
fn regression_pl4_doubled_0x0727_bit7_scales_smrw_0x07a9_and_0x0785() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // Hardware indicates pl4_doubled (2 W/LSB) via RO 0x0727 BIT(7).
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
    transport.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    // SMRW[2] = 200 raw -> 400W; EC 0x07A9 = 210 raw -> 420W.
    let mut smrw = [0u8; 64];
    smrw[..12].copy_from_slice(&[
        0xCD, 0xCD, 200, 0x05, 55, 25, 0x57, 95, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, smrw);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL1_MAX, 210);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL2_MAX, 210);
    transport.set_reg(uwcc_ec_reg::TDP_FACTORY_PL4_MAX, 210);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert!(backend.is_pl4_doubled());
    assert_eq!(backend.read_tdp_limits(2).unwrap(), (25, 420));

    // Writing 300W to PL4 encodes 150 (300 / 2) in 0x0785 and reads back 300W (150 * 2).
    backend.set_tdp(2, 300).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL4_WATTS), Some(150));
    assert_eq!(backend.read_tdp(2).unwrap(), 300);
    // Odd watts floor-divide: 301 / 2 = 150 -> reads back 300W.
    backend.set_tdp(2, 301).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL4_WATTS), Some(150));
    // Out-of-bounds PL4 writes (above scaled max 420W or below min 25W) must be rejected.
    assert!(matches!(
        backend.set_tdp(2, 421),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert!(matches!(
        backend.set_tdp(2, 24),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert_eq!(transport.get_reg(uwcc_ec_reg::PL4_WATTS), Some(150));

    // 0x0727 BIT(7) must NEVER be cleared.
    assert_ne!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE).unwrap() & 0x80,
        0
    );

    // Control case: when 0x0727 BIT(7) is clear, pl4_doubled == false (1 W/LSB encoding).
    let tx_1x = Arc::new(MockUwccTransport::chassis_0x1a_default());
    tx_1x.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x00);
    tx_1x.set_reg(
        uwcc_ec_reg::FAN_CTRL_CAPS,
        uwcc_ec_reg::FAN_CTRL_CAPS_RAMFAN15_BIT,
    );
    tx_1x.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, smrw);
    tx_1x.set_reg(uwcc_ec_reg::TDP_FACTORY_PL4_MAX, 210);
    let backend_1x = UwccBackend::new(Arc::clone(&tx_1x) as _, None, None);
    assert!(!backend_1x.is_pl4_doubled());
    assert_eq!(backend_1x.read_tdp_limits(2).unwrap(), (25, 210));
    backend_1x.set_tdp(2, 180).unwrap();
    assert_eq!(tx_1x.get_reg(uwcc_ec_reg::PL4_WATTS), Some(180));
    assert_eq!(backend_1x.read_tdp(2).unwrap(), 180);
    assert!(matches!(
        backend_1x.set_tdp(2, 211),
        Err(PlatformError::InvalidArgument(_))
    ));
}

#[test]
fn regression_gpu_power_live_0x0788_0x07d5_and_fallbacks() {
    struct SelectiveErrTransport {
        inner: MockUwccTransport,
        fail_0788: bool,
        fail_07d5: bool,
    }
    impl UwccTransport for SelectiveErrTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            if self.fail_0788 && addr == uwcc_ec_reg::CTGP_LIVE_OFFSET {
                return Err(PlatformError::Unavailable);
            }
            if self.fail_07d5 && addr == uwcc_ec_reg::DB_LIVE_WATTS {
                return Err(PlatformError::Unavailable);
            }
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    // 1. Live 0x0788 and 0x07D5 readback (including offset 0 = base_tgp_w).
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut smrw = [0u8; 64];
    // base_tgp=95 (data[7]), ctgp_offset_max=55 (data[4]), db_max=25 (data[5])
    smrw[..12].copy_from_slice(&[210, 210, 210, 10, 55, 25, 87, 95, 0xFF, 0xFF, 0xFF, 0xFF]);
    transport.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, smrw);
    transport.set_reg(uwcc_ec_reg::CTGP_LIVE_OFFSET, 0);
    transport.set_reg(uwcc_ec_reg::DB_LIVE_WATTS, 24);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    let platform: &dyn PlatformBackend = &backend;
    assert_eq!(platform.read_ctgp_watts().unwrap(), 95);
    assert_eq!(platform.read_dynamic_boost_watts().unwrap(), 24);

    platform.set_dynamic_boost_watts(20).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0xFF));
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS),
        Some(20)
    );

    // 2. Fallback to 0x0744 / 0x0746 when 0x0788 / 0x07D5 return Err.
    let inner = MockUwccTransport::chassis_0x1a_default();
    inner.set_smrw_table(SMRW_POWER_LIMITS_OFFSET, smrw);
    inner.set_reg(uwcc_ec_reg::CTGP_WATTS, 35); // 95 + 35 = 130W
    inner.set_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS, 15);
    let fallback_transport = Arc::new(SelectiveErrTransport {
        inner,
        fail_0788: true,
        fail_07d5: true,
    });
    let fb_backend = UwccBackend::new(fallback_transport, None, None);
    assert_eq!(fb_backend.read_ctgp_watts().unwrap(), 130);
    assert_eq!(fb_backend.read_dynamic_boost_watts().unwrap(), 15);
}

#[test]
fn regression_read_pmsc_mode_priority_and_set_mode_rejected_on_0x1a() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // 1. CUME (0x0727 BIT(6)) takes highest priority over TBME and UFME.
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x90); // TBME + UFME
    assert_eq!(backend.read_pmsc_mode().unwrap(), "custom");

    // 2. TBME (0x0751 BIT(4)) takes priority over UFME when CUME = 0.
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x90);
    assert_eq!(backend.read_pmsc_mode().unwrap(), "turbo");

    // 3. UFME (0x0751 BIT(7)) -> "office" when CUME = 0 and TBME = 0.
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0xA0);
    assert_eq!(backend.read_pmsc_mode().unwrap(), "office");

    // 4. Else -> "gaming".
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    assert_eq!(backend.read_pmsc_mode().unwrap(), "gaming");

    // 5. set_mode() rejects raw 0x0752 writes on 0x1A without touching 0x0752.
    transport.set_reg(uwcc_ec_reg::PERF_MODE, 0x22);
    assert!(matches!(
        backend.set_mode(1),
        Err(PlatformError::Unsupported(_))
    ));
    assert_eq!(transport.get_reg(uwcc_ec_reg::PERF_MODE), Some(0x22));
}

#[test]
fn regression_tear_free_rpm_retry_and_ramfan_10pt_padding_and_zero_verify() {
    // 1. Tear-free RPM retries when hi1 != hi2, then succeeds on matching hi1 == hi2.
    struct TearingRpmTransport {
        inner: MockUwccTransport,
        hi_reads: AtomicUsize,
        always_tear: bool,
    }
    impl UwccTransport for TearingRpmTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            if addr == uwcc_ec_reg::CPU_FAN_RPM_HI {
                let n = self.hi_reads.fetch_add(1, Ordering::SeqCst);
                if self.always_tear {
                    return Ok((n as u8) & 0x0F);
                }
                // First attempt: hi1 = 0x06, hi2 = 0x07 (tear!); second attempt: hi1 = 0x07, hi2 = 0x07.
                return Ok(if n == 0 { 0x06 } else { 0x07 });
            }
            if addr == uwcc_ec_reg::CPU_FAN_RPM_LO {
                return Ok(0x00);
            }
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    let recover_tx = Arc::new(TearingRpmTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        hi_reads: AtomicUsize::new(0),
        always_tear: false,
    });
    let recover_backend = UwccBackend::new(recover_tx, None, None);
    assert_eq!(recover_backend.read_fan_rpm(0).unwrap(), 0x0700);

    let stuck_tx = Arc::new(TearingRpmTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        hi_reads: AtomicUsize::new(0),
        always_tear: true,
    });
    let stuck_backend = UwccBackend::new(stuck_tx, None, None);
    assert!(matches!(
        stuck_backend.read_fan_rpm(0),
        Err(PlatformError::Unavailable)
    ));

    // 2. 10-point curve encodes hysteresis down[1..=10], pads unused up/down with 0xFF,
    //    and pads unused duty[10..16] with last active duty.
    let pts: Vec<RamFanPoint> = (0..10)
        .map(|i| RamFanPoint::new(40 + i * 5, 20 + i * 8))
        .collect();
    let curve10 = RamFanCurve::from_points(&pts, &pts).unwrap();
    let enc = encode_fan_table(&curve10.cpu);
    assert_eq!(enc.active_points, 10);
    // F-31: slot 0 preserves pts[0].duty_percent (20% -> raw 40).
    assert_eq!(enc.duty[0], 40);
    assert_eq!(enc.up[0], 40);
    assert_eq!(enc.up[9], 85);
    assert_eq!(enc.up[10], 0xFF);
    assert_eq!(enc.up[15], 0xFF);
    assert_eq!(enc.down[1], 36); // 40 - 4
    assert_eq!(enc.down[9], 76); // 80 - 4
    assert_eq!(enc.down[10], 81); // up[9] (85) - 4
    assert_eq!(enc.down[11], 0xFF);
    assert_eq!(enc.duty[9], 184); // 92% * 2
    assert_eq!(enc.duty[10], 184); // padded with last duty
    assert_eq!(enc.duty[15], 184);

    // 3. Zeroed UpT[0..=1] (points[0].temp_c == 0 && points[1].temp_c == 0) is rejected at validation.
    assert!(
        RamFanCurve::from_points(&[RamFanPoint::new(0, 50)], &[RamFanPoint::new(0, 50)]).is_err()
    );
    assert!(RamFanCurve::from_points(
        &[RamFanPoint::new(0, 30), RamFanPoint::new(0, 50)],
        &[RamFanPoint::new(0, 30), RamFanPoint::new(0, 50)],
    )
    .is_err());
}

#[test]
fn regression_set_fan_speed_percent_propagates_rmw_errors_and_non_0x1a_drop_clears_0x0741() {
    // 1. set_fan_speed_percent propagates RMW failure on 0x0726/0x0727/0x07C6 (no swallowed `let _ =`).
    struct FailCustomCtrlTransport(MockUwccTransport);
    impl UwccTransport for FailCustomCtrlTransport {
        fn is_available(&self) -> bool {
            self.0.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.0.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.0.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::CUSTOM_MODE_CTRL {
                return Err(PlatformError::Unavailable);
            }
            self.0.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.0.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.0.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.0.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.0.poll_event()
        }
    }

    let fail_tx = Arc::new(FailCustomCtrlTransport(
        MockUwccTransport::chassis_0x1a_default(),
    ));
    let fail_backend = UwccBackend::new(fail_tx, None, None);
    assert!(matches!(
        fail_backend.set_fan_speed_percent(0, 50),
        Err(PlatformError::Unavailable)
    ));

    // 2. Non-0x1A EC chassis also clears 0x07C6 BIT(2), 0x0751 BIT(6), and 0x0741 BIT(0) on Drop
    //    without touching 0x0727/0x0726.
    let non_1a = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut info = non_1a.get_info().unwrap();
    info.project_id = 0x10; // Tsunami X629
    non_1a.set_info(info);
    non_1a.set_reg(uwcc_ec_reg::AP_OEM, 0x81);
    non_1a.set_reg(
        uwcc_ec_reg::AP_OEM_6,
        uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
    );
    non_1a.set_reg(
        uwcc_ec_reg::FAN_MANUAL_MODE,
        uwcc_ec_reg::FAN_MODE_BOOST_BIT,
    );
    non_1a.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);

    {
        let _backend = UwccBackend::new(Arc::clone(&non_1a) as _, None, None);
    }

    assert_eq!(non_1a.get_reg(uwcc_ec_reg::AP_OEM_6), Some(0x00));
    assert_eq!(non_1a.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x00));
    assert_eq!(non_1a.get_reg(uwcc_ec_reg::AP_OEM), Some(0x80));
    assert_eq!(non_1a.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE), Some(0xC0));
}

#[test]
fn decode_inou0000_12byte_rejects_0xff_pl_sentinels() {
    let bad_pl4 = [120, 160, 0xFF, 20, 25, 25, 87, 115, 0xFF, 0xFF, 0xFF, 0xFF];
    assert!(SmrwPowerLimits::decode_inou0000_12byte(&bad_pl4).is_none());
    let bad_pl1 = [0xFF, 160, 120, 20, 25, 25, 87, 115, 0xFF, 0xFF, 0xFF, 0xFF];
    assert!(SmrwPowerLimits::decode_inou0000_12byte(&bad_pl1).is_none());
}

#[test]
fn chassis_0x1a_ramfan_boost_requires_both_targets_or_explicit_request() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // Match live MECHREVO X6AR55xY EC: 0x078E = 0xFC (RamFan 1.5 BIT(6) set),
    // 0x0727 = 0xC0 (PL4D + CUME), 0x1804/0x1809 unmapped (0xFF).
    transport.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0xFC);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0);
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x80);
    transport.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80);
    transport.set_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE, 0xFF);
    transport.set_reg(uwcc_ec_reg::GPU_FAN_DUTY_WRITE, 0xFF);

    {
        let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

        // The temporary 100% fallback for an unset peer is not a request for shared boost.
        backend.set_fan_speed_percent(0, 100).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
            Some(uwcc_ec_reg::FAN_MODE_USER_BIT)
        );
        backend.set_fan_speed_percent(1, 55).unwrap();

        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CPU_FAN_DUTY_WRITE),
            Some(0xFF)
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::GPU_FAN_DUTY_WRITE),
            Some(0xFF)
        );
        assert_eq!(transport.get_reg(0x0F20), Some(0x00));
        assert_eq!(transport.get_reg(0x0F21), Some(200));
        assert_eq!(transport.get_reg(0x0F50), Some(0x00));
        assert_eq!(transport.get_reg(0x0F51), Some(110));
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::AP_OEM_6).unwrap()
                & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
            uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
            "RamFan 1.5 latch (0x07C6 BIT(2)) must be armed on 0x1A"
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE),
            Some(0xC0),
            "CUME BIT(6) and PL4D BIT(7) must remain intact"
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
            Some(uwcc_ec_reg::FAN_MODE_USER_BIT),
            "Global boost overrides the independent GPU table"
        );

        let boosted = || {
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT
                != 0
        };
        backend.set_fan_speed_percent(1, 98).unwrap();
        assert!(boosted());
        backend.set_fan_speed_percent(0, 95).unwrap();
        assert!(boosted());
        backend.set_fan_speed_percent(0, 94).unwrap();
        assert!(!boosted());
        backend.set_fan_speed_percent(0, 30).unwrap();
        backend.set_fan_speed_percent(1, 100).unwrap();
        assert!(!boosted());
        assert_eq!(transport.get_reg(0x0F21), Some(60));
        assert_eq!(transport.get_reg(0x0F51), Some(200));
        backend.set_fan_speed_percent(0, 100).unwrap();
        assert!(boosted());
        backend.set_fan_speed_percent(1, 55).unwrap();
        assert!(!boosted());

        // Independent lower targets retain the programmed per-channel duties.
        backend.set_fan_speed_percent(0, 80).unwrap();
        assert_eq!(transport.get_reg(0x0F21), Some(160));
        assert_eq!(transport.get_reg(0x0F51), Some(110));
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
            Some(uwcc_ec_reg::FAN_MODE_USER_BIT)
        );

        // Explicit Fan Boost must not be clobbered by subsequent low-percent fan ticks.
        backend.set_fan_boost(true).unwrap();
        backend.set_fan_speed_percent(0, 40).unwrap();
        backend.set_fan_speed_percent(1, 40).unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & uwcc_ec_reg::FAN_MODE_BOOST_BIT,
            uwcc_ec_reg::FAN_MODE_BOOST_BIT
        );

        // set_fans_auto clears RamFan latch, UFME, BOOST, and preserves PL4D.
        backend.set_fans_auto().unwrap();
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::AP_OEM_6).unwrap()
                & uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
            0
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE).unwrap()
                & (uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT),
            0
        );
        assert_eq!(
            transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE).unwrap()
                & uwcc_ec_reg::CUSTOM_MODE_PL4D_BIT,
            uwcc_ec_reg::CUSTOM_MODE_PL4D_BIT
        );
    }
}

#[test]
fn set_ctgp_and_db_readback_succeeds_when_live_0x0788_0x07d5_lag() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let mut smrw = [0u8; 64];
    // base_tgp=80, ctgp_offset_max=70 (max=150), db_max=25
    smrw[..12].copy_from_slice(&[210, 210, 210, 10, 70, 25, 87, 80, 0xFF, 0xFF, 0xFF, 0xFF]);
    transport.set_smrw_table(0, smrw);
    // Simulate EC live registers lagging behind at stale/idle values (e.g. GPU in P8).
    transport.set_reg(uwcc_ec_reg::CTGP_LIVE_OFFSET, 15);
    transport.set_reg(uwcc_ec_reg::DB_LIVE_WATTS, 5);

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    backend.set_ctgp_watts(150).unwrap();
    assert_eq!(backend.read_ctgp_watts().unwrap(), 150);
    backend.set_ctgp_watts(80).unwrap();
    assert_eq!(backend.read_ctgp_watts().unwrap(), 80);

    backend.set_dynamic_boost_watts(25).unwrap();
    assert_eq!(backend.read_dynamic_boost_watts().unwrap(), 25);

    // Disabling Dynamic Boost (0W) clears 0x0743 BIT(1) and writes 0x00 to 0x0745/0x0746;
    // readback must still report 0W even when live 0x07D5 lags behind at 5W.
    backend.set_dynamic_boost_watts(0).unwrap();
    assert_eq!(transport.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0x00));
    assert_eq!(transport.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS), Some(0));
    assert_eq!(backend.read_dynamic_boost_watts().unwrap(), 0);

    // When 0x0743 BIT(2) is set but 0x0744 holds invalid sentinel 0xFF, fall back to live 0x0788.
    transport.set_reg(
        uwcc_ec_reg::CTGP_DB_CTRL,
        uwcc_ec_reg::CTGP_DB_GENERAL_ENABLE_BIT | uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT,
    );
    transport.set_reg(uwcc_ec_reg::CTGP_WATTS, 0xFF);
    transport.set_reg(uwcc_ec_reg::CTGP_LIVE_OFFSET, 20);
    assert_eq!(backend.read_ctgp_watts().unwrap(), 100);

    // PWBT / PWDB ioctl write failures must roll back EC registers 0x0743..=0x0746.
    struct FailGpuPowerTransport(MockUwccTransport);
    impl UwccTransport for FailGpuPowerTransport {
        fn is_available(&self) -> bool {
            self.0.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.0.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.0.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.0.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.0.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.0.pwup(enable, level)
        }
        fn set_gpu_power(&self, _op: u32, _value: u32) -> Result<(), PlatformError> {
            Err(PlatformError::Unavailable)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.0.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.0.poll_event()
        }
    }
    let rb_inner = MockUwccTransport::chassis_0x1a_default();
    rb_inner.set_smrw_table(0, smrw);
    rb_inner.set_reg(uwcc_ec_reg::CTGP_WATTS, 10);
    rb_inner.set_reg(uwcc_ec_reg::DB_TPP_TARGET, 0x00);
    rb_inner.set_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS, 5);
    rb_inner.set_reg(uwcc_ec_reg::CTGP_DB_CTRL, 0x01);
    let rb_tx = Arc::new(FailGpuPowerTransport(rb_inner));
    let rb_backend = UwccBackend::new(Arc::clone(&rb_tx) as _, None, None);

    rb_tx.0.clear_journal();
    assert!(matches!(
        rb_backend.set_ctgp_watts(140),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(rb_tx.0.get_reg(uwcc_ec_reg::CTGP_WATTS), Some(10));
    assert_eq!(rb_tx.0.get_reg(uwcc_ec_reg::CTGP_DB_CTRL), Some(0x01));
    let ctgp_ec_writes: Vec<(u16, u8)> = rb_tx
        .0
        .journal()
        .into_iter()
        .filter_map(|w| match w {
            UwccTransportWrite::EcWrite { addr, val } => Some((addr, val)),
            _ => None,
        })
        .collect();
    assert_eq!(
        ctgp_ec_writes,
        vec![
            (uwcc_ec_reg::CTGP_WATTS, 60),
            (
                uwcc_ec_reg::CTGP_DB_CTRL,
                0x01 | uwcc_ec_reg::CTGP_DB_CTGP_ENABLE_BIT,
            ),
            (uwcc_ec_reg::CTGP_DB_CTRL, 0x01),
            (uwcc_ec_reg::CTGP_WATTS, 10),
        ]
    );

    rb_tx.0.clear_journal();
    assert!(matches!(
        rb_backend.set_dynamic_boost_watts(20),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(rb_tx.0.get_reg(uwcc_ec_reg::DB_TPP_TARGET), Some(0x00));
    assert_eq!(rb_tx.0.get_reg(uwcc_ec_reg::DYNAMIC_BOOST_WATTS), Some(5));
    assert_eq!(rb_tx.0.get_reg(uwcc_ec_reg::CTGP_DB_CTRL), Some(0x01));
    let db_ec_writes: Vec<(u16, u8)> = rb_tx
        .0
        .journal()
        .into_iter()
        .filter_map(|w| match w {
            UwccTransportWrite::EcWrite { addr, val } => Some((addr, val)),
            _ => None,
        })
        .collect();
    assert_eq!(
        db_ec_writes,
        vec![
            (uwcc_ec_reg::DB_TPP_TARGET, 0xFF),
            (uwcc_ec_reg::DYNAMIC_BOOST_WATTS, 20),
            (
                uwcc_ec_reg::CTGP_DB_CTRL,
                0x01 | uwcc_ec_reg::CTGP_DB_GENERAL_ENABLE_BIT | uwcc_ec_reg::CTGP_DB_DB_ENABLE_BIT,
            ),
            (uwcc_ec_reg::CTGP_DB_CTRL, 0x01),
            (uwcc_ec_reg::DYNAMIC_BOOST_WATTS, 5),
            (uwcc_ec_reg::DB_TPP_TARGET, 0x00),
        ]
    );
}

#[test]
fn wmi_0x1a_fn_f2_dedup_fn_f4_webcam_both_states_and_osd_status_ignored() {
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    // 1. Fn+F2 (Win-Lock) paired events: 0x0040 + 0x00A5, then 0x0041 + 0x00A5 -> only 2 KEY_PROG3 total.
    for (ts, code) in [
        (100, wmi_code::WIN_LOCK_DISABLE),
        (300, wmi_code::WIN_LOCK_TOGGLE),
        (500, wmi_code::WIN_LOCK_ENABLE),
        (700, wmi_code::WIN_LOCK_TOGGLE),
        // 2. Fn+F4 (0x00A4) -> KEY_F15
        (900, wmi_code::FN_F4_HOTKEY),
        // 3. Camera button both states (0x00CF and 0x00D0) -> KEY_CAMERA
        (1100, wmi_code::WEBCAM_TOGGLE),
        (1300, wmi_code::WEBCAM_OFF),
        // 4. Status/OSD codes -> no uinput emission
        (1500, wmi_code::OSD_CAPSLOCK),
        (1600, wmi_code::OSD_NUMLOCK),
        (1700, wmi_code::OSD_STATUS_C1),
        (1800, wmi_code::OSD_STATUS_D1),
    ] {
        transport.push_event(UwccWmiEvent {
            timestamp_ns: ts,
            code,
            payload: 0,
        });
    }

    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    let emitter = MockUinputEmitter::new();
    let mut handled_events = Vec::new();
    while let Some(raw_evt) = backend.poll_wmi_event().unwrap() {
        handled_events.push(emitter.handle_wmi_event(raw_evt).unwrap());
    }

    assert_eq!(
        handled_events,
        vec![
            UwccHotkeyEvent::Unknown(wmi_code::WIN_LOCK_DISABLE),
            UwccHotkeyEvent::WinLockToggle,
            UwccHotkeyEvent::Unknown(wmi_code::WIN_LOCK_ENABLE),
            UwccHotkeyEvent::WinLockToggle,
            UwccHotkeyEvent::FnF4,
            UwccHotkeyEvent::WebcamToggle,
            UwccHotkeyEvent::WebcamToggle,
            UwccHotkeyEvent::Unknown(wmi_code::OSD_CAPSLOCK),
            UwccHotkeyEvent::Unknown(wmi_code::OSD_NUMLOCK),
            UwccHotkeyEvent::Unknown(wmi_code::OSD_STATUS_C1),
            UwccHotkeyEvent::Unknown(wmi_code::OSD_STATUS_D1),
        ]
    );
    assert_eq!(
        emitter.emitted_keys(),
        vec![
            linux_key::KEY_PROG3,
            linux_key::KEY_PROG3,
            linux_key::KEY_F15,
            linux_key::KEY_CAMERA,
            linux_key::KEY_CAMERA,
        ]
    );

    // Orphan 0x0040 / 0x0041 events without a paired 0x00A5 must emit zero keys and return Unknown.
    let orphan_emitter = MockUinputEmitter::new();
    for (ts, code) in [
        (2000, wmi_code::WIN_LOCK_DISABLE),
        (2100, wmi_code::WIN_LOCK_ENABLE),
    ] {
        let ev = orphan_emitter
            .handle_wmi_event(UwccWmiEvent {
                timestamp_ns: ts,
                code,
                payload: 0,
            })
            .unwrap();
        assert_eq!(ev, UwccHotkeyEvent::Unknown(code));
    }
    assert!(orphan_emitter.emitted_keys().is_empty());
}

#[test]
fn regression_webcam_toctou_ramfan_gpu_zero_verify_tcc_sentinels_and_pl4_fallback() {
    use ucc_hardware::uwcc::UsbWebcamController;
    use ucc_hardware::{Sysfs, UWCC_FLAG_HAS_EC};

    // 1. UsbWebcamController::set_enabled must abort with Unavailable if idVendor/idProduct
    //    changed at the cached sysfs path between discover_webcams() and set_enabled() (TOCTOU).
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file("/sys/bus/usb/devices/1-6/authorized", "1");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idVendor", "04f2");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idProduct", "b751");
    sysfs.set_file("/sys/bus/usb/devices/1-6:1.0/bInterfaceClass", "0e");
    let cam = UsbWebcamController::new(Arc::clone(&sysfs) as _);
    assert_eq!(cam.discover_webcams().unwrap().len(), 1);

    // Simulate USB port reuse by an unrelated device before set_enabled().
    sysfs.set_file("/sys/bus/usb/devices/1-6/idVendor", "1234");
    sysfs.set_file("/sys/bus/usb/devices/1-6/idProduct", "5678");
    assert!(matches!(
        cam.set_enabled(false),
        Err(PlatformError::Unavailable)
    ));
    assert_eq!(
        sysfs
            .read(std::path::Path::new("/sys/bus/usb/devices/1-6/authorized"))
            .unwrap(),
        "1",
        "TOCTOU mismatch must never mutate authorized on a swapped USB device"
    );

    // 2. RamFanController::apply_curve must fail and disarm 0x07C6 BIT(2) if GPU table
    //    EC[0x0F30..=0x0F31] reads back as zero.
    struct ZeroGpuUpTransport(MockUwccTransport);
    impl UwccTransport for ZeroGpuUpTransport {
        fn is_available(&self) -> bool {
            self.0.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.0.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            if addr == ramfan_reg::GPU_UP_BASE || addr == ramfan_reg::GPU_UP_BASE + 1 {
                return Ok(0);
            }
            self.0.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.0.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.0.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.0.pwup(enable, level)
        }
        fn heartbeat(
            &self,
            req: ucc_hardware::uwcc::UwccHeartbeat,
        ) -> Result<ucc_hardware::uwcc::UwccHeartbeat, PlatformError> {
            self.0.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.0.poll_event()
        }
    }
    let gpu_zero_tx = Arc::new(ZeroGpuUpTransport(MockUwccTransport::chassis_0x1a_default()));
    let ramfan = RamFanController::new(Arc::clone(&gpu_zero_tx) as _);
    let curve = RamFanCurve::balanced_default();
    assert!(matches!(
        ramfan.apply_curve(&curve),
        Err(PlatformError::InvalidArgument(_))
    ));
    assert_eq!(
        gpu_zero_tx.0.get_reg(ramfan_reg::AP_OEM_6).unwrap_or(0)
            & ramfan_flags::ENABLE_UNIVERSAL_FAN_CTRL,
        0
    );

    // 3. read_tcc_offset must reject 0xFF and values > MAX_TCC_OFFSET_C (40) as Unavailable.
    let tcc_tx = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let tcc_backend = UwccBackend::new(Arc::clone(&tcc_tx) as _, None, None);
    tcc_tx.set_reg(uwcc_ec_reg::TCC_OFFSET_READ, 0xFF);
    assert!(matches!(
        tcc_backend.read_tcc_offset(),
        Err(PlatformError::Unavailable)
    ));
    tcc_tx.set_reg(uwcc_ec_reg::TCC_OFFSET_READ, 0x80 | 41);
    assert!(matches!(
        tcc_backend.read_tcc_offset(),
        Err(PlatformError::Unavailable)
    ));
    tcc_tx.set_reg(uwcc_ec_reg::TCC_OFFSET_READ, 0x80 | 25);
    assert_eq!(tcc_backend.read_tcc_offset().unwrap(), 25);

    // 4. pl4_doubled fallback without SMRW must lift pl4_max_w from 255W to 500W.
    let no_smrw_tx = Arc::new(MockUwccTransport::chassis_0x1a_default());
    no_smrw_tx.set_info(UwccInfo {
        api_version: ucc_hardware::UWCC_API_VERSION,
        project_id: 0x1A,
        ec_version: 0x4D00,
        flags: UWCC_FLAG_HAS_EC,
    });
    no_smrw_tx.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80);
    let no_smrw_backend = UwccBackend::new(Arc::clone(&no_smrw_tx) as _, None, None);
    assert!(no_smrw_backend.is_pl4_doubled());
    assert_eq!(no_smrw_backend.read_tdp_limits(2).unwrap(), (25, 500));
}

#[cfg(target_os = "linux")]
#[test]
fn c_uapi_header_structs_offsets_and_all_9_ioctls_match_rust_byte_for_byte() {
    use std::mem::{offset_of, size_of};
    use std::path::PathBuf;
    use std::process::Command;
    use ucc_hardware::{
        UwccGpuPower, UwccHeartbeat, UwccMuxState, UWCC_IOC_GPU_POWER, UWCC_IOC_HEARTBEAT,
        UWCC_IOC_MUX_GET, UWCC_IOC_MUX_SET,
    };

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir
        .join("../../kernel/uwcc-rs/include/uapi")
        .canonicalize()
        .expect("kernel/uwcc-rs/include/uapi directory must exist");
    assert!(include_dir.join("uwcc.h").is_file());

    let rust_sizes: &[(&str, usize)] = &[
        ("SIZE_uwcc_ec_reg", size_of::<UwccEcReg>()),
        ("SIZE_uwcc_smrw", size_of::<UwccSmrw>()),
        ("SIZE_uwcc_pwup", size_of::<UwccPwup>()),
        ("SIZE_uwcc_info", size_of::<UwccInfo>()),
        ("SIZE_uwcc_wmi_event", size_of::<UwccWmiEvent>()),
        ("SIZE_uwcc_gpu_power", size_of::<UwccGpuPower>()),
        ("SIZE_uwcc_mux_state", size_of::<UwccMuxState>()),
        ("SIZE_uwcc_heartbeat", size_of::<UwccHeartbeat>()),
    ];

    let rust_offsets: &[(&str, usize)] = &[
        ("OFF_uwcc_ec_reg_addr", offset_of!(UwccEcReg, addr)),
        ("OFF_uwcc_ec_reg_val", offset_of!(UwccEcReg, val)),
        ("OFF_uwcc_ec_reg__pad", offset_of!(UwccEcReg, _pad)),
        ("OFF_uwcc_smrw_offset", offset_of!(UwccSmrw, offset)),
        ("OFF_uwcc_smrw_len", offset_of!(UwccSmrw, len)),
        ("OFF_uwcc_smrw_data", offset_of!(UwccSmrw, data)),
        ("OFF_uwcc_pwup_enable", offset_of!(UwccPwup, enable)),
        ("OFF_uwcc_pwup_level", offset_of!(UwccPwup, level)),
        (
            "OFF_uwcc_info_api_version",
            offset_of!(UwccInfo, api_version),
        ),
        ("OFF_uwcc_info_project_id", offset_of!(UwccInfo, project_id)),
        ("OFF_uwcc_info_ec_version", offset_of!(UwccInfo, ec_version)),
        ("OFF_uwcc_info_flags", offset_of!(UwccInfo, flags)),
        (
            "OFF_uwcc_wmi_event_timestamp_ns",
            offset_of!(UwccWmiEvent, timestamp_ns),
        ),
        ("OFF_uwcc_wmi_event_code", offset_of!(UwccWmiEvent, code)),
        (
            "OFF_uwcc_wmi_event_payload",
            offset_of!(UwccWmiEvent, payload),
        ),
        ("OFF_uwcc_gpu_power_op", offset_of!(UwccGpuPower, op)),
        ("OFF_uwcc_gpu_power_value", offset_of!(UwccGpuPower, value)),
        (
            "OFF_uwcc_mux_state_active_gpu",
            offset_of!(UwccMuxState, active_gpu),
        ),
        (
            "OFF_uwcc_mux_state_boot_mode",
            offset_of!(UwccMuxState, boot_mode),
        ),
        ("OFF_uwcc_heartbeat_seq", offset_of!(UwccHeartbeat, seq)),
        (
            "OFF_uwcc_heartbeat_owner_generation",
            offset_of!(UwccHeartbeat, owner_generation),
        ),
        (
            "OFF_uwcc_heartbeat_timeout_ms",
            offset_of!(UwccHeartbeat, timeout_ms),
        ),
        ("OFF_uwcc_heartbeat_flags", offset_of!(UwccHeartbeat, flags)),
    ];

    let rust_ioctls: &[(&str, u64)] = &[
        ("UWCC_IOC_GET_INFO", UWCC_IOC_GET_INFO),
        ("UWCC_IOC_EC_READ", UWCC_IOC_EC_READ),
        ("UWCC_IOC_EC_WRITE", UWCC_IOC_EC_WRITE),
        ("UWCC_IOC_SMRW", UWCC_IOC_SMRW),
        ("UWCC_IOC_PWUP", UWCC_IOC_PWUP),
        ("UWCC_IOC_GPU_POWER", UWCC_IOC_GPU_POWER),
        ("UWCC_IOC_MUX_GET", UWCC_IOC_MUX_GET),
        ("UWCC_IOC_MUX_SET", UWCC_IOC_MUX_SET),
        ("UWCC_IOC_HEARTBEAT", UWCC_IOC_HEARTBEAT),
    ];

    let c_src = r#"
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include "uwcc.h"

int main(void) {
    printf("SIZE_uwcc_ec_reg=%zu\n", sizeof(struct uwcc_ec_reg));
    printf("SIZE_uwcc_smrw=%zu\n", sizeof(struct uwcc_smrw));
    printf("SIZE_uwcc_pwup=%zu\n", sizeof(struct uwcc_pwup));
    printf("SIZE_uwcc_info=%zu\n", sizeof(struct uwcc_info));
    printf("SIZE_uwcc_wmi_event=%zu\n", sizeof(struct uwcc_wmi_event));
    printf("SIZE_uwcc_gpu_power=%zu\n", sizeof(struct uwcc_gpu_power));
    printf("SIZE_uwcc_mux_state=%zu\n", sizeof(struct uwcc_mux_state));
    printf("SIZE_uwcc_heartbeat=%zu\n", sizeof(struct uwcc_heartbeat));

    printf("OFF_uwcc_ec_reg_addr=%zu\n", offsetof(struct uwcc_ec_reg, addr));
    printf("OFF_uwcc_ec_reg_val=%zu\n", offsetof(struct uwcc_ec_reg, val));
    printf("OFF_uwcc_ec_reg__pad=%zu\n", offsetof(struct uwcc_ec_reg, _pad));
    printf("OFF_uwcc_smrw_offset=%zu\n", offsetof(struct uwcc_smrw, offset));
    printf("OFF_uwcc_smrw_len=%zu\n", offsetof(struct uwcc_smrw, len));
    printf("OFF_uwcc_smrw_data=%zu\n", offsetof(struct uwcc_smrw, data));
    printf("OFF_uwcc_pwup_enable=%zu\n", offsetof(struct uwcc_pwup, enable));
    printf("OFF_uwcc_pwup_level=%zu\n", offsetof(struct uwcc_pwup, level));
    printf("OFF_uwcc_info_api_version=%zu\n", offsetof(struct uwcc_info, api_version));
    printf("OFF_uwcc_info_project_id=%zu\n", offsetof(struct uwcc_info, project_id));
    printf("OFF_uwcc_info_ec_version=%zu\n", offsetof(struct uwcc_info, ec_version));
    printf("OFF_uwcc_info_flags=%zu\n", offsetof(struct uwcc_info, flags));
    printf("OFF_uwcc_wmi_event_timestamp_ns=%zu\n", offsetof(struct uwcc_wmi_event, timestamp_ns));
    printf("OFF_uwcc_wmi_event_code=%zu\n", offsetof(struct uwcc_wmi_event, code));
    printf("OFF_uwcc_wmi_event_payload=%zu\n", offsetof(struct uwcc_wmi_event, payload));
    printf("OFF_uwcc_gpu_power_op=%zu\n", offsetof(struct uwcc_gpu_power, op));
    printf("OFF_uwcc_gpu_power_value=%zu\n", offsetof(struct uwcc_gpu_power, value));
    printf("OFF_uwcc_mux_state_active_gpu=%zu\n", offsetof(struct uwcc_mux_state, active_gpu));
    printf("OFF_uwcc_mux_state_boot_mode=%zu\n", offsetof(struct uwcc_mux_state, boot_mode));
    printf("OFF_uwcc_heartbeat_seq=%zu\n", offsetof(struct uwcc_heartbeat, seq));
    printf("OFF_uwcc_heartbeat_owner_generation=%zu\n", offsetof(struct uwcc_heartbeat, owner_generation));
    printf("OFF_uwcc_heartbeat_timeout_ms=%zu\n", offsetof(struct uwcc_heartbeat, timeout_ms));
    printf("OFF_uwcc_heartbeat_flags=%zu\n", offsetof(struct uwcc_heartbeat, flags));

    printf("UWCC_IOC_GET_INFO=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_GET_INFO);
    printf("UWCC_IOC_EC_READ=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_EC_READ);
    printf("UWCC_IOC_EC_WRITE=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_EC_WRITE);
    printf("UWCC_IOC_SMRW=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_SMRW);
    printf("UWCC_IOC_PWUP=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_PWUP);
    printf("UWCC_IOC_GPU_POWER=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_GPU_POWER);
    printf("UWCC_IOC_MUX_GET=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_MUX_GET);
    printf("UWCC_IOC_MUX_SET=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_MUX_SET);
    printf("UWCC_IOC_HEARTBEAT=0x%llx\n", (unsigned long long)(uint32_t)UWCC_IOC_HEARTBEAT);
    return 0;
}
"#;

    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("ucc_uwcc_uapi_abi.c");
    let bin_path = tmp.path().join("ucc_uwcc_uapi_abi");
    std::fs::write(&src_path, c_src).unwrap();

    let compile = Command::new("cc")
        .arg("-std=c11")
        .arg("-I")
        .arg(&include_dir)
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("C compiler (cc) must be available for UWCC UAPI ABI verification");
    assert!(
        compile.status.success(),
        "C UAPI reference compile failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&bin_path)
        .output()
        .expect("Failed to execute C UWCC UAPI reference binary");
    assert!(run.status.success());

    let stdout = String::from_utf8(run.stdout).unwrap();
    let mut parsed = std::collections::HashMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            parsed.insert(k.to_string(), v.to_string());
        }
    }

    for (name, rust_val) in rust_sizes.iter().chain(rust_offsets.iter()) {
        let c_val = parsed
            .get(*name)
            .unwrap_or_else(|| panic!("Missing {name} in C harness output"));
        let rust_str = rust_val.to_string();
        assert_eq!(
            c_val, &rust_str,
            "Layout mismatch for {name}: C={c_val} Rust={rust_str}"
        );
    }

    for (name, rust_val) in rust_ioctls {
        let c_hex = parsed
            .get(*name)
            .unwrap_or_else(|| panic!("Missing macro {name} in C harness output"));
        let rust_hex = format!("0x{rust_val:x}");
        assert_eq!(
            c_hex, &rust_hex,
            "Ioctl ABI mismatch for {name}: C={c_hex} Rust={rust_hex}"
        );
    }
}

#[test]
fn regression_0x07e8_ac_shadow_eeprom_0x07b9_skip_and_x6ar55xy_profile() {
    use ucc_hardware::{ChassisProfile, PlatformBackend, UwccBackend, UwccTransportWrite};

    // 1. ChassisProfile::intel_x6ar55xy() reflects boardview X6AR5XXX V1.1 + VBIOS 98.03.5E.00.5C.
    let profile = ChassisProfile::intel_x6ar55xy();
    assert!(!profile.supports_dds);
    assert!(!profile.has_ec_webcam_switch);
    assert!(!profile.has_ec_lightbar_power_reg);
    assert!(!profile.has_charge_start_reg);
    assert_eq!(profile.fan_channel_count, 2);
    assert_eq!(profile.gpu_base_tgp_w, 150);
    assert_eq!(profile.gpu_max_tgp_w, 175);
    assert_eq!(profile.gpu_max_temp_c, 89);

    // 2. Enabling Custom mode latches 0x07E8 BIT(5) (AC-replug CUME shadow) preserving other bits,
    //    and switching to Balanced profile clears BIT(5) while preserving unrelated bits.
    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport.set_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW, 0x85);
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    backend.set_tdp(0, 120).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0xA5)
    );
    backend.set_perf_profile(2).unwrap();
    assert_eq!(
        transport.get_reg(uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW),
        Some(0x85)
    );

    // 3. set_charge_thresholds skips writing 0x07B9 when end threshold is already equal
    //    (prevents wearing external I2C EEPROM 0xA0:0xF3 on repeated polling writes).
    transport.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 75);
    transport.set_reg(uwcc_ec_reg::CHARGE_CTRL, 0x80 | 80); // BIT(7) reached + 80%
    transport.clear_journal();
    backend.set_charge_thresholds(75, 80).unwrap();
    let writes_07b9 = transport
        .journal()
        .iter()
        .filter(|w| {
            matches!(
                w,
                UwccTransportWrite::EcWrite { addr, .. } if *addr == uwcc_ec_reg::CHARGE_CTRL
            )
        })
        .count();
    assert_eq!(
        writes_07b9, 0,
        "unchanged end threshold must not rewrite 0x07B9 EEPROM"
    );
}

#[test]
fn uwcc_backend_claims_deadman_on_manual_writes_and_sends_heartbeats() {
    use ucc_hardware::uwcc::{UwccTransportWrite, UWCC_HB_CLAIM};

    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(transport.clone(), None, None);

    // Before any manual write, heartbeat_deadman is a no-op (nothing claimed yet).
    backend.heartbeat_deadman().unwrap();
    assert!(
        !transport
            .journal()
            .iter()
            .any(|w| matches!(w, UwccTransportWrite::Heartbeat(_))),
        "heartbeat_deadman must not arm watchdog before first manual write"
    );

    // First manual fan write must issue UWCC_HB_CLAIM (seq=0, owner_generation=1) before EC writes.
    backend.set_fan_speed_percent(0, 60).unwrap();
    let journal = transport.journal();
    let claim_idx = journal
        .iter()
        .position(|w| {
            matches!(
                w,
                UwccTransportWrite::Heartbeat(hb)
                    if hb.seq == 0 && hb.owner_generation == 1 && hb.flags == UWCC_HB_CLAIM
            )
        })
        .expect("set_fan_speed_percent must issue UWCC_HB_CLAIM");
    let first_ec_idx = journal
        .iter()
        .position(|w| matches!(w, UwccTransportWrite::EcWrite { .. }))
        .expect("set_fan_speed_percent must write EC registers");
    assert!(
        claim_idx < first_ec_idx,
        "CLAIM must precede manual fan EC writes"
    );

    // Subsequent heartbeat_deadman calls advance seq monotonically with flags=0.
    backend.heartbeat_deadman().unwrap();
    backend.heartbeat_deadman().unwrap();
    let hbs: Vec<(u64, u64, u32)> = transport
        .journal()
        .into_iter()
        .filter_map(|w| match w {
            UwccTransportWrite::Heartbeat(hb) => Some((hb.seq, hb.owner_generation, hb.flags)),
            _ => None,
        })
        .collect();
    assert_eq!(hbs, vec![(0, 1, UWCC_HB_CLAIM), (1, 1, 0), (2, 1, 0)]);

    // On Uniwill 0x1A, set_tdp enters Custom mode (writes 0x0751 UFME) and must also claim.
    let transport_tdp = Arc::new(MockUwccTransport::chassis_0x1a_default());
    transport_tdp.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    let backend_tdp = UwccBackend::new(transport_tdp.clone(), None, None);
    backend_tdp.set_tdp(0, 65).unwrap();
    let tdp_journal = transport_tdp.journal();
    let tdp_claim_idx = tdp_journal
        .iter()
        .position(|w| {
            matches!(
                w,
                UwccTransportWrite::Heartbeat(hb)
                    if hb.seq == 0 && hb.owner_generation == 1 && hb.flags == UWCC_HB_CLAIM
            )
        })
        .expect("0x1A set_tdp must issue UWCC_HB_CLAIM");
    let tdp_ufme_idx = tdp_journal
        .iter()
        .position(|w| {
            matches!(
                w,
                UwccTransportWrite::EcWrite {
                    addr: uwcc_ec_reg::FAN_MANUAL_MODE,
                    ..
                }
            )
        })
        .expect("0x1A set_tdp must write 0x0751 UFME");
    assert!(
        tdp_claim_idx < tdp_ufme_idx,
        "0x1A set_tdp must claim dead-man before writing 0x0751 UFME"
    );

    // After reset_deadman_lease (e.g. suspend/resume), next manual write must re-CLAIM token 2.
    backend.reset_deadman_lease();
    backend.set_fan_speed_percent(0, 55).unwrap();
    let reclaim_ok = transport.journal().iter().any(|w| {
        matches!(
            w,
            UwccTransportWrite::Heartbeat(hb)
                if hb.seq == 0 && hb.owner_generation == 2 && hb.flags == UWCC_HB_CLAIM
        )
    });
    assert!(
        reclaim_ok,
        "reset_deadman_lease must trigger fresh kernel-issued CLAIM token 2 on next manual write"
    );
}

#[test]
fn round6_set_charge_thresholds_from_zero_charge_ctrl_lowers_start_before_end() {
    use ucc_hardware::uwcc::UwccTransportWrite;

    let transport = Arc::new(MockUwccTransport::chassis_0x1a_default());
    let backend = UwccBackend::new(transport.clone(), None, None);

    // 0x07B9 == 0 encodes stock 100%; lowering end to 80 with start=75 must write
    // CHARGE_LIMIT_DOWN (75) BEFORE CHARGE_CTRL (80) so start < end holds at every step.
    transport.set_reg(uwcc_ec_reg::CHARGE_CTRL, 0);
    transport.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 90);
    transport.clear_journal();

    backend.set_charge_thresholds(75, 80).unwrap();

    let journal = transport.journal();
    let down_idx = journal
        .iter()
        .position(|w| matches!(w, UwccTransportWrite::EcWrite { addr, val: 75 } if *addr == uwcc_ec_reg::CHARGE_LIMIT_DOWN))
        .expect("CHARGE_LIMIT_DOWN write expected");
    let ctrl_idx = journal
        .iter()
        .position(|w| matches!(w, UwccTransportWrite::EcWrite { addr, val: 80 } if *addr == uwcc_ec_reg::CHARGE_CTRL))
        .expect("CHARGE_CTRL write expected");
    assert!(
        down_idx < ctrl_idx,
        "CHARGE_LIMIT_DOWN must be written before CHARGE_CTRL when lowering from 0 (100%)"
    );
}

#[test]
fn write_tcc_reg_compat_clears_stale_deadman_lease_when_reclaim_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use ucc_hardware::uwcc::{UwccHeartbeat, UWCC_HB_CLAIM};

    struct TccDeadmanFailureTransport {
        inner: MockUwccTransport,
        reject_tcc_write: AtomicBool,
        fail_claim: AtomicBool,
    }

    impl UwccTransport for TccDeadmanFailureTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::TCC_OFFSET_C && self.reject_tcc_write.load(Ordering::SeqCst) {
                return Err(PlatformError::Io {
                    context: "ec_write",
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "dead-man lease expired",
                    ),
                });
            }
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, value)
        }
        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 && self.fail_claim.load(Ordering::SeqCst) {
                return Err(PlatformError::Unavailable);
            }
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    let transport = Arc::new(TccDeadmanFailureTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        reject_tcc_write: AtomicBool::new(false),
        fail_claim: AtomicBool::new(false),
    });
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    // Establish an active dead-man lease first via manual fan control.
    backend.set_fan_speed_percent(0, 50).unwrap();
    assert!(backend.is_deadman_lease_claimed());
    assert_eq!(backend.deadman_owner_generation(), Some(1));

    // Simulate kernel rejecting TCC write due to expired/revoked lease while reclaim also fails.
    transport.reject_tcc_write.store(true, Ordering::SeqCst);
    transport.fail_claim.store(true, Ordering::SeqCst);

    let err = backend.set_tcc_offset(10);
    assert!(
        matches!(err, Err(PlatformError::Unavailable)),
        "expected Unavailable from failed claim_fan_owner, got {err:?}"
    );
    assert!(
        !backend.is_deadman_lease_claimed(),
        "stale dead-man lease must be cleared when write_tcc_reg_compat reclaim fails"
    );
    assert_eq!(backend.deadman_owner_generation(), None);
}

#[cfg(unix)]
#[test]
fn write_tcc_reg_compat_does_not_treat_eperm_as_lease_loss() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use ucc_hardware::uwcc::{UwccHeartbeat, UWCC_HB_CLAIM};

    struct TccEpermTransport {
        inner: MockUwccTransport,
        fail_tcc_with_eperm: AtomicBool,
        claim_calls: AtomicUsize,
    }

    impl UwccTransport for TccEpermTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::TCC_OFFSET_C && self.fail_tcc_with_eperm.load(Ordering::SeqCst)
            {
                return Err(PlatformError::Io {
                    context: "ec_write",
                    source: std::io::Error::from_raw_os_error(libc::EPERM),
                });
            }
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, value)
        }
        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 {
                self.claim_calls.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    let transport = Arc::new(TccEpermTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        fail_tcc_with_eperm: AtomicBool::new(false),
        claim_calls: AtomicUsize::new(0),
    });
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);

    backend.set_fan_speed_percent(0, 50).unwrap();
    assert!(backend.is_deadman_lease_claimed());
    assert_eq!(backend.deadman_owner_generation(), Some(1));
    let claims_before = transport.claim_calls.load(Ordering::SeqCst);

    transport.fail_tcc_with_eperm.store(true, Ordering::SeqCst);
    let res = backend.set_tcc_offset(10);
    assert!(
        matches!(res, Err(PlatformError::Io { ref source, .. }) if source.raw_os_error() == Some(libc::EPERM)),
        "expected EPERM to propagate directly, got {res:?}"
    );
    assert_eq!(
        transport.claim_calls.load(Ordering::SeqCst),
        claims_before,
        "EPERM must not trigger dead-man re-claim"
    );
    assert!(
        backend.is_deadman_lease_claimed(),
        "EPERM must not invalidate an active dead-man lease"
    );
    assert_eq!(backend.deadman_owner_generation(), Some(1));
}

#[test]
fn write_tcc_reg_compat_preserves_lease_on_retry_eacces_and_restores_on_ebusy() {
    use std::sync::atomic::{AtomicU8, Ordering};
    use ucc_hardware::uwcc::{UwccHeartbeat, UWCC_HB_CLAIM};

    // mode 0 = normal, 1 = EACCES/PermissionDenied, 2 = ESTALE (unix)
    struct TccLeaseEdgeTransport {
        inner: MockUwccTransport,
        tcc_err_mode: AtomicU8,
        claim_busy: std::sync::atomic::AtomicBool,
    }

    impl UwccTransport for TccLeaseEdgeTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::TCC_OFFSET_C {
                match self.tcc_err_mode.load(Ordering::SeqCst) {
                    1 => {
                        #[cfg(unix)]
                        let source = std::io::Error::from_raw_os_error(libc::EACCES);
                        #[cfg(not(unix))]
                        let source =
                            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EACCES");
                        return Err(PlatformError::Io {
                            context: "ec_write",
                            source,
                        });
                    }
                    #[cfg(unix)]
                    2 => {
                        return Err(PlatformError::Io {
                            context: "ec_write",
                            source: std::io::Error::from_raw_os_error(libc::ESTALE),
                        });
                    }
                    _ => {}
                }
            }
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, value)
        }
        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 && self.claim_busy.load(Ordering::SeqCst) {
                #[cfg(unix)]
                let source = std::io::Error::from_raw_os_error(libc::EBUSY);
                #[cfg(not(unix))]
                let source = std::io::Error::new(std::io::ErrorKind::ResourceBusy, "EBUSY");
                return Err(PlatformError::Io {
                    context: "heartbeat_claim",
                    source,
                });
            }
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    // (b) When retry after a fresh claim fails with EACCES, keep the newly issued lease.
    let transport = Arc::new(TccLeaseEdgeTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        tcc_err_mode: AtomicU8::new(1),
        claim_busy: std::sync::atomic::AtomicBool::new(false),
    });
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert!(!backend.is_deadman_lease_claimed());
    assert!(backend.set_tcc_offset(10).is_err());
    assert!(
        backend.is_deadman_lease_claimed(),
        "retry EACCES must not invalidate the newly issued dead-man lease"
    );
    assert_eq!(backend.deadman_owner_generation(), Some(1));

    // (c) When prev_gen is active, initial error is EACCES (not ESTALE/EPIPE), and
    // claim_fan_owner(0) returns -EBUSY, restore lease.claimed = true.
    transport.claim_busy.store(true, Ordering::SeqCst);
    assert!(backend.set_tcc_offset(12).is_err());
    assert!(
        backend.is_deadman_lease_claimed(),
        "-EBUSY from claim_fan_owner after EACCES confirms the kernel lease is still active"
    );
    assert_eq!(backend.deadman_owner_generation(), Some(1));

    // Control on Unix: ESTALE + EBUSY does NOT restore the lost lease; retry ESTALE invalidates it.
    #[cfg(unix)]
    {
        transport.tcc_err_mode.store(2, Ordering::SeqCst);
        assert!(backend.set_tcc_offset(14).is_err());
        assert!(
            !backend.is_deadman_lease_claimed(),
            "ESTALE indicates the lease was genuinely lost even if reclaim returned EBUSY"
        );

        transport.claim_busy.store(false, Ordering::SeqCst);
        assert!(backend.set_tcc_offset(15).is_err());
        assert!(
            !backend.is_deadman_lease_claimed(),
            "retry ESTALE must invalidate the newly issued dead-man lease"
        );
    }
}

#[test]
fn set_fan_speed_percent_and_apply_ramfan_curve_claim_deadman_inside_manual_targets_lock() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use ucc_hardware::uwcc::{UwccHeartbeat, UWCC_HB_CLAIM};

    struct BlockingAutoTransport {
        inner: MockUwccTransport,
        block_next_ap_oem6_write: AtomicBool,
        entered_tx: std::sync::Mutex<Option<mpsc::Sender<()>>>,
        release_rx: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
        claim_calls: AtomicUsize,
    }

    impl UwccTransport for BlockingAutoTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            if addr == uwcc_ec_reg::AP_OEM_6
                && self.block_next_ap_oem6_write.swap(false, Ordering::SeqCst)
            {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, value)
        }
        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 {
                self.claim_calls.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    for test_curve in [false, true] {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let transport = Arc::new(BlockingAutoTransport {
            inner: MockUwccTransport::chassis_0x1a_default(),
            block_next_ap_oem6_write: AtomicBool::new(true),
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release_rx: std::sync::Mutex::new(Some(release_rx)),
            claim_calls: AtomicUsize::new(0),
        });
        // Enable RamFan 1.5 capability (0x078E BIT(6)) and seed AP_OEM_6 so set_fans_auto writes it.
        transport.inner.set_reg(0x078E, 0x40);
        transport.inner.set_reg(
            uwcc_ec_reg::AP_OEM_6,
            uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
        );
        let backend = Arc::new(UwccBackend::new(Arc::clone(&transport) as _, None, None));

        let b_auto = Arc::clone(&backend);
        let auto_thread = std::thread::spawn(move || b_auto.set_fans_auto().unwrap());

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("set_fans_auto must hold manual_fan_targets lock");

        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let b_manual = Arc::clone(&backend);
        let manual_thread = std::thread::spawn(move || {
            let _ = started_tx.send(());
            if test_curve {
                let curve = RamFanCurve::balanced_default();
                b_manual.apply_ramfan_curve(&curve).unwrap();
            } else {
                b_manual.set_fan_speed_percent(0, 60).unwrap();
            }
        });

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("manual_thread must start before negative claim_calls check");
        // Give the started manual thread time to reach manual_fan_targets.lock(); it must NOT
        // claim the dead-man lease before acquiring that lock.
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            transport.claim_calls.load(Ordering::SeqCst),
            0,
            "ensure_deadman_claimed must happen after manual_fan_targets.lock() (test_curve={test_curve})"
        );

        let _ = release_tx.send(());
        auto_thread.join().unwrap();
        manual_thread.join().unwrap();

        assert_eq!(transport.claim_calls.load(Ordering::SeqCst), 1);
        assert!(
            backend.is_deadman_lease_claimed(),
            "dead-man lease must remain claimed after serialized manual fan op (test_curve={test_curve})"
        );
    }
}

#[test]
fn set_fan_boost_false_in_ufme_mode_does_not_claim_deadman_lease() {
    use std::sync::atomic::Ordering;
    use ucc_hardware::uwcc::{UwccHeartbeat, UWCC_HB_CLAIM};

    struct ClaimCountingTransport {
        inner: MockUwccTransport,
        claim_calls: AtomicUsize,
    }

    impl UwccTransport for ClaimCountingTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, value)
        }
        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 {
                self.claim_calls.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    let transport = Arc::new(ClaimCountingTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        claim_calls: AtomicUsize::new(0),
    });
    // Simulate Custom/UFME mode with Fan Boost active (0x80 | 0x40 = 0xC0).
    transport.inner.set_reg(
        uwcc_ec_reg::FAN_MANUAL_MODE,
        uwcc_ec_reg::FAN_MODE_USER_BIT | uwcc_ec_reg::FAN_MODE_BOOST_BIT,
    );
    let backend = UwccBackend::new(Arc::clone(&transport) as _, None, None);
    assert!(!backend.is_deadman_lease_claimed());

    backend.set_fan_boost(false).unwrap();

    assert_eq!(
        transport.inner.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE),
        Some(uwcc_ec_reg::FAN_MODE_USER_BIT),
        "disabling boost must clear BIT(6) while preserving UFME BIT(7)"
    );
    assert_eq!(
        transport.claim_calls.load(Ordering::SeqCst),
        0,
        "set_fan_boost(false) in UFME mode must not claim the 15s dead-man lease"
    );
    assert!(!backend.is_deadman_lease_claimed());
}

#[cfg(unix)]
#[test]
fn deadman_claim_retries_transient_eagain_and_fails_fast_on_ebusy() {
    use ucc_hardware::uwcc::{UwccHeartbeat, UWCC_HB_CLAIM};

    struct ClaimRetryTransport {
        inner: MockUwccTransport,
        fail_remaining: AtomicUsize,
        claim_attempts: AtomicUsize,
        fail_with_busy: bool,
    }

    impl UwccTransport for ClaimRetryTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.inner.ec_write(addr, val)
        }
        fn smrw(&self, req: UwccSmrw) -> Result<UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn set_gpu_power(&self, op: u32, value: u32) -> Result<(), PlatformError> {
            self.inner.set_gpu_power(op, value)
        }
        fn heartbeat(&self, req: UwccHeartbeat) -> Result<UwccHeartbeat, PlatformError> {
            if (req.flags & UWCC_HB_CLAIM) != 0 {
                self.claim_attempts.fetch_add(1, Ordering::SeqCst);
                let prev = self.fail_remaining.load(Ordering::SeqCst);
                if prev > 0 {
                    self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                    let errno = if self.fail_with_busy {
                        libc::EBUSY
                    } else {
                        libc::EAGAIN
                    };
                    return Err(PlatformError::Io {
                        context: "heartbeat_claim",
                        source: std::io::Error::from_raw_os_error(errno),
                    });
                }
            }
            self.inner.heartbeat(req)
        }
        fn poll_event(&self) -> Result<Option<UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    // Case 1: Two transient EAGAIN/WouldBlock responses during post-resume restore drain,
    // followed by success on the 3rd attempt -> set_tdp(0, 20) succeeds cleanly.
    let retry_tx = Arc::new(ClaimRetryTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        fail_remaining: AtomicUsize::new(2),
        claim_attempts: AtomicUsize::new(0),
        fail_with_busy: false,
    });
    retry_tx.inner.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    let retry_backend = UwccBackend::new(Arc::clone(&retry_tx) as _, None, None);
    retry_backend.set_tdp(0, 20).unwrap();
    assert_eq!(retry_tx.claim_attempts.load(Ordering::SeqCst), 3);
    assert!(retry_backend.is_deadman_lease_claimed());
    drop(retry_backend);

    // Case 2: Non-retryable EBUSY/Other failure fails immediately on the 1st CLAIM attempt.
    let busy_tx = Arc::new(ClaimRetryTransport {
        inner: MockUwccTransport::chassis_0x1a_default(),
        fail_remaining: AtomicUsize::new(5),
        claim_attempts: AtomicUsize::new(0),
        fail_with_busy: true,
    });
    busy_tx.inner.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x00);
    let busy_backend = UwccBackend::new(Arc::clone(&busy_tx) as _, None, None);
    let err = busy_backend.set_tdp(0, 20).unwrap_err();
    assert!(matches!(err, PlatformError::Io { .. }));
    assert_eq!(busy_tx.claim_attempts.load(Ordering::SeqCst), 1);
}
