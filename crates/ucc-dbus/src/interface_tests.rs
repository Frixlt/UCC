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

#[tokio::test]
async fn validate_ec_ext_json_offloaded_accepts_valid_and_rejects_bad_payloads() {
    let ok = super::validate_ec_ext_json_offloaded(
        r#"{"enabled":true,"red":10,"green":20,"blue":30}"#,
        "too big",
        |s| crate::ec_ext_dbus::parse_lightbar_battery_patch(s).map(|_| ()),
    )
    .await;
    assert!(ok.is_ok(), "expected valid JSON patch to pass: {ok:?}");

    let bad = super::validate_ec_ext_json_offloaded("{not json", "too big", |s| {
        crate::ec_ext_dbus::parse_lightbar_battery_patch(s).map(|_| ())
    })
    .await;
    assert!(matches!(bad, Err(zbus::fdo::Error::InvalidArgs(_))));

    let oversized = "x".repeat(super::MAX_DBUS_JSON_PAYLOAD_BYTES + 1);
    let err = super::validate_ec_ext_json_offloaded(
        &oversized,
        "storage drain JSON payload exceeds max size",
        |s| crate::ec_ext_dbus::parse_storage_drain_command(s).map(|_| ()),
    )
    .await;
    assert!(matches!(err, Err(zbus::fdo::Error::InvalidArgs(_))));

    let deep = format!("{}0{}", "[".repeat(32), "]".repeat(32));
    let err = super::validate_ec_ext_json_offloaded(&deep, "too big", |s| {
        crate::ec_ext_dbus::parse_storage_drain_command(s).map(|_| ())
    })
    .await;
    assert!(matches!(err, Err(zbus::fdo::Error::InvalidArgs(_))));
}

#[test]
fn primary_proxy_exposes_all_24_primary_only_methods() {
    // Compile-time assertion that `primary::UccdProxy` has typed methods for
    // all 24 primary-only endpoints (21 v2 EcExtendedFeatures + cpu_load_l2 + 3 dGPU tuning).
    #[allow(dead_code)]
    fn check_fut<F: std::future::Future>(_fut: F) {}
    #[allow(dead_code)]
    fn _assert_methods<'a>(p: &'a crate::proxy::primary::UccdProxy<'a>) {
        check_fut(p.get_ec_extended_status_json());
        check_fut(p.get_ec_diagnostics_json());
        check_fut(p.get_cpu_load_l2_json());
        check_fut(p.get_has_discrete_gpu_ec());
        check_fut(p.get_win_key_lock());
        check_fut(p.set_win_key_lock(true));
        check_fut(p.get_touchpad_locked());
        check_fut(p.set_touchpad_locked(true));
        check_fut(p.get_type_c_power_priority());
        check_fut(p.set_type_c_power_priority("charging"));
        check_fut(p.get_ac_auto_boot());
        check_fut(p.set_ac_auto_boot(true));
        check_fut(p.get_lightbar_battery_state_json());
        check_fut(p.set_lightbar_battery_state_json("{}"));
        check_fut(p.get_storage_drain_json());
        check_fut(p.set_storage_drain_json("{}"));
        check_fut(p.get_fan_switch_speed_json());
        check_fut(p.set_fan_switch_speed(true, 64));
        check_fut(p.get_tcc_target_temp_amd());
        check_fut(p.set_tcc_target_temp_amd(95));
        check_fut(p.set_turbo_mode_0x1a());
        check_fut(p.get_dgpu_tuning_json());
        check_fut(p.set_dgpu_tuning_json("{}"));
        check_fut(p.reset_dgpu_tuning());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn v2_ec_setters_enforce_auth_before_parse_and_trim_priority() {
    use std::sync::{Arc, Mutex};

    struct RecordingPriorityBackend {
        inner: crate::backend::DefaultUccdBackend,
        last_priority: Arc<Mutex<Option<String>>>,
    }

    impl crate::backend::UccdBackend for RecordingPriorityBackend {
        fn get_device_name(&self) -> String {
            self.inner.get_device_name()
        }
        fn set_type_c_power_priority(&self, priority: &str) -> bool {
            *self.last_priority.lock().unwrap() = Some(priority.to_string());
            true
        }
        fn set_lightbar_battery_state_json(&self, _json: &str) -> bool {
            true
        }
        fn set_storage_drain_json(&self, _json: &str) -> bool {
            true
        }
        fn set_fan_switch_speed(&self, _enabled: bool, _level: u8) -> bool {
            true
        }
        fn set_tcc_target_temp_amd(&self, _temp_c: i32) -> bool {
            true
        }
        fn set_dgpu_tuning_json(&self, _payload: &str) -> bool {
            true
        }
        fn reset_dgpu_tuning(&self) -> bool {
            true
        }
    }

    let last_priority = Arc::new(Mutex::new(None));
    let deny_iface = super::UccdInterface::with_authorizer(
        RecordingPriorityBackend {
            inner: crate::backend::DefaultUccdBackend::new(),
            last_priority: Arc::clone(&last_priority),
        },
        Arc::new(crate::auth::DenyAllAuthorizer),
    );
    let allow_iface = super::UccdInterface::with_authorizer(
        RecordingPriorityBackend {
            inner: crate::backend::DefaultUccdBackend::new(),
            last_priority: Arc::clone(&last_priority),
        },
        Arc::new(crate::auth::AllowAllAuthorizer),
    );

    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let mut daemon = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon must be installed");
    let mut addr = String::new();
    BufReader::new(daemon.stdout.take().expect("stdout"))
        .read_line(&mut addr)
        .expect("read dbus address");
    let server_conn = zbus::connection::Builder::address(addr.trim())
        .expect("dbus addr")
        .build()
        .await
        .expect("server conn");
    let _kill_guard = scopeguard_kill(daemon);

    fn scopeguard_kill(child: std::process::Child) -> impl Drop {
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        KillOnDrop(child)
    }

    let msg = zbus::message::Message::method_call("/com/uniwill/uccd", "SetTypeCPowerPriority")
        .expect("method call msg")
        .interface("com.uniwill.uccd")
        .expect("iface")
        .build(&())
        .expect("build msg");
    let hdr = msg.header();

    // Unprivileged callers MUST receive AccessDenied even for invalid payloads (auth-before-parse).
    assert!(matches!(
        deny_iface
            .set_type_c_power_priority("invalid".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(matches!(
        deny_iface
            .set_lightbar_battery_state_json("{bad json".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(matches!(
        deny_iface
            .set_storage_drain_json("{bad json".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(matches!(
        deny_iface
            .set_fan_switch_speed(true, 200, &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(matches!(
        deny_iface
            .set_tcc_target_temp_amd(50, &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(matches!(
        deny_iface
            .set_dgpu_tuning_json("{bad json".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));
    assert!(matches!(
        deny_iface
            .reset_dgpu_tuning(&server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::AccessDenied(_))
    ));

    // Authorized caller with whitespace-padded priority receives trimmed string at backend.
    assert!(allow_iface
        .set_type_c_power_priority("  charging  ".into(), &server_conn, hdr.clone())
        .await
        .expect("trimmed priority should succeed"));
    assert_eq!(last_priority.lock().unwrap().as_deref(), Some("charging"));

    // Authorized caller with invalid payloads receives InvalidArgs.
    assert!(matches!(
        allow_iface
            .set_lightbar_battery_state_json("{bad".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::InvalidArgs(_))
    ));
    assert!(matches!(
        allow_iface
            .set_storage_drain_json("{bad".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::InvalidArgs(_))
    ));
    assert!(matches!(
        allow_iface
            .set_dgpu_tuning_json("{bad".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::InvalidArgs(_))
    ));
    assert!(matches!(
        allow_iface
            .set_dgpu_tuning_json("[]".into(), &server_conn, hdr.clone())
            .await,
        Err(zbus::fdo::Error::InvalidArgs(_))
    ));
    assert!(allow_iface
        .reset_dgpu_tuning(&server_conn, hdr)
        .await
        .expect("authorized reset should succeed"));
}
