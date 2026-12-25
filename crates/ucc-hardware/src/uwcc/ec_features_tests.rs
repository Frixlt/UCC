// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `uwcc::ec_features` using `MockUwccTransport`.

use std::sync::Arc;

use super::ec_features::{ext_reg, StorageDrainState, TypeCPowerPriority};
use super::{uwcc_ec_reg, MockUwccTransport, UwccBackend};
use crate::platform::PlatformBackend;

fn mock_backend() -> (Arc<MockUwccTransport>, UwccBackend) {
    let tr = Arc::new(MockUwccTransport::new());
    tr.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0x80); // PL4D doubled
    tr.set_reg(uwcc_ec_reg::FAN_CTRL_CAPS, 0x40); // RamFan 1.5
    tr.set_reg(uwcc_ec_reg::POWER_SOURCE_STATUS, 0x07); // AC + healthy battery
    let backend = UwccBackend::new(tr.clone(), None, None);
    (tr, backend)
}

#[test]
fn ac_auto_boot_and_type_c_priority_preserve_neighbor_bits() {
    let (tr, b) = mock_backend();
    tr.set_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL, 0x70);
    b.set_ac_auto_boot(true).unwrap();
    assert_eq!(tr.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x78));
    assert!(b.read_ac_auto_boot().unwrap());
    b.set_ac_auto_boot(false).unwrap();
    assert_eq!(tr.get_reg(uwcc_ec_reg::CUSTOM_MODE_CTRL), Some(0x70));

    tr.set_reg(uwcc_ec_reg::PD_PORT_STATUS, 0x01);
    b.set_type_c_power_priority(TypeCPowerPriority::Performance)
        .unwrap();
    assert_eq!(tr.get_reg(uwcc_ec_reg::PD_PORT_STATUS), Some(0x81));
    assert_eq!(
        b.read_type_c_power_priority().unwrap(),
        TypeCPowerPriority::Performance
    );
}

#[test]
fn storage_drain_and_turbo_and_ro_telemetry() {
    let (tr, b) = mock_backend();
    b.start_storage_drain(90, 30).unwrap();
    assert_eq!(
        b.read_storage_drain().unwrap(),
        StorageDrainState {
            remaining_minutes: 90,
            target_percent: 30,
        }
    );
    b.stop_storage_drain().unwrap();
    assert_eq!(b.read_storage_drain().unwrap().remaining_minutes, 0);

    tr.set_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE, 0xC0); // PL4D | CUME
    tr.set_reg(uwcc_ec_reg::FAN_MANUAL_MODE, 0x80); // UFME
    b.set_turbo_mode_0x1a().unwrap();
    assert_eq!(tr.get_reg(uwcc_ec_reg::CUSTOM_MODE_ENABLE), Some(0x80));
    assert_eq!(tr.get_reg(uwcc_ec_reg::FAN_MANUAL_MODE), Some(0x10));
    assert_eq!(b.read_pmsc_mode().unwrap(), "turbo");

    tr.set_reg(ext_reg::CPU_VRM_CURRENT_LIMIT, 180);
    tr.set_reg(ext_reg::SSD_TEMP_C, 42);
    tr.set_reg(ext_reg::FACTORY_GAMING_PL1, 90);
    tr.set_reg(ext_reg::FACTORY_GAMING_PL1 + 1, 120);
    tr.set_reg(ext_reg::FACTORY_GAMING_PL1 + 2, 150);
    let t = b.read_extended_ec_telemetry().unwrap();
    assert_eq!(t.cpu_vrm_current_limit_a, Some(180));
    assert_eq!(t.ssd_temp_c, Some(42));
    assert_eq!(t.factory_gaming.unwrap().pl4_w, 300);
}

#[test]
fn reapply_volatile_ec_state_reads_valid_start_threshold() {
    let (tr, b) = mock_backend();
    tr.set_reg(uwcc_ec_reg::CHARGE_LIMIT_DOWN, 70);
    tr.set_reg(uwcc_ec_reg::CHARGE_CTRL, 85);
    b.reapply_volatile_ec_state(None, Some(80), None).unwrap();
    assert_eq!(tr.get_reg(uwcc_ec_reg::CHARGE_CTRL), Some(80));
}
