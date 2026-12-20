// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests extracted from `interface.rs` to stay under the LOC baseline.

use crate::ipc::{
    power_device_settings_requires_manage_hardware,
    validate_and_classify_power_device_settings_json,
};

#[test]
fn escalates_kernel_sysctl_service_aspm_and_no_turbo_to_manage_hardware() {
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"devices":[{"type":"sys","path":"/proc/sys/kernel/nmi_watchdog","name":"NMI","ac_val":"0","type_c_val":"0","bat_val":"0"}]}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"devices":[{"type":"service","path":"nvidia-powerd.service","name":"NV","ac_val":"active","type_c_val":"active","bat_val":"inactive"}]}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"cpu":{"bat":{"governor":"powersave","aspm":"powersupersave"}}}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"cpu":{"bat":{"noTurbo":true}}}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"cpu":{"ac":{"governor":"schedutil","epp":"balance_performance","aspm":""}},"devices":[{"type":"pci","path":"/sys/bus/pci/devices/0000:00:00.0/power/control","name":"PCI","ac_val":"on","type_c_val":"auto","bat_val":"auto"}]}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"devices":[{"type":"wifi","path":"wlan0","name":"WiFi","ac_val":"off","type_c_val":"on","bat_val":"on"}]}"#
    ));
    assert!(!power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"cpu":{"ac":{"governor":"schedutil","epp":"balance_performance","aspm":""}},"devices":[{"type":"usb","path":"/sys/bus/usb/devices/1-1/power/control","name":"USB","ac_val":"on","type_c_val":"auto","bat_val":"auto"}]}"#
    ));
    // P1-1: lid wakeup & system-power actions escalate to ManageHardware.
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"lid":{"wakeOnlyLidAndKeyboard":true}}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"lid":{"wakeOnlyLidAndKeyboard":false}}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"lid":{"ac":"poweroff"}}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"lid":{"bat":"hibernate"}}"#
    ));
    assert!(power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"lid":{"type_c":"suspend"}}"#
    ));
    assert!(!power_device_settings_requires_manage_hardware(
        r#"{"enabled":true,"lid":{"ac":"ignore","bat":"lock","turnOffKeyboardBacklightOnLidClose":true}}"#
    ));
    // Malformed, non-object, oversized, or deeply nested JSON is rejected before Polkit
    // and fails closed to ManageHardware.
    let deep = format!(
        "{}1{}",
        "{\"a\":".repeat(ucc_contracts::MAX_ACTION_JSON_DEPTH + 4),
        "}".repeat(ucc_contracts::MAX_ACTION_JSON_DEPTH + 4)
    );
    let oversized = format!(
        "{{\"pad\":\"{}\"}}",
        "x".repeat(crate::ipc::MAX_IPC_FRAME_BYTES + 1)
    );
    for bad in [
        "{bad",
        "[]",
        "null",
        "123",
        deep.as_str(),
        oversized.as_str(),
    ] {
        assert!(
            validate_and_classify_power_device_settings_json(bad).is_err(),
            "expected Err for invalid/oversized/deep JSON payload"
        );
        assert!(
            power_device_settings_requires_manage_hardware(bad),
            "expected fail-closed ManageHardware for payload"
        );
    }
}
