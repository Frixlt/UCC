// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::Arc;
use ucc_dbus::*;

#[test]
fn test_all_122_methods_accounted_for_in_status_json() {
    let json_bytes = include_bytes!("../../../../docs/rust/execution/dbus-status.json");
    let json: serde_json::Value =
        serde_json::from_slice(json_bytes).expect("Failed to parse dbus-status.json");
    let methods = json["methods"]
        .as_array()
        .expect("methods field is not an array");
    assert_eq!(
        methods.len(),
        122,
        "dbus-status.json must contain exactly 122 baseline methods"
    );
}

#[tokio::test]
async fn test_dbus_server_and_client_proxies_live() {
    // Unique service path and service name on session bus for test isolation
    let unique_id = std::process::id();
    let service_name = format!("com.uniwill.uccd.test{unique_id}");
    let path = DBUS_PATH;

    let daemon = crate::common::PrivateDbusDaemon::spawn().await;
    let server_conn = daemon
        .builder()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let backend = Arc::new(DefaultUccdBackend::new());
    let authorizer = Arc::new(AllowAllAuthorizer);

    // Register both com.uniwill.uccd and de.uniwill.uccd
    register_uccd_service(&server_conn, backend, authorizer)
        .await
        .unwrap();

    let client_conn = daemon.connect().await;

    // 1. Test Primary Proxy (com.uniwill.uccd)
    let primary_proxy = UccdProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(path)
        .unwrap()
        .build()
        .await
        .unwrap();

    let dev_name = primary_proxy.get_device_name().await.unwrap();
    assert_eq!(dev_name, "ucc-rusted Laptop");

    let is_supp = primary_proxy.is_device_supported().await.unwrap();
    assert!(is_supp);

    let pwr_state = primary_proxy.get_power_state().await.unwrap();
    assert_eq!(pwr_state, "power_ac");

    let disp_set = primary_proxy.set_display_brightness(75).await.unwrap();
    assert!(disp_set);

    let charge_start = primary_proxy.set_charge_start_threshold(45).await.unwrap();
    assert!(charge_start);

    let charge_end = primary_proxy.set_charge_end_threshold(85).await.unwrap();
    assert!(charge_end);

    let charge_type = primary_proxy.set_charge_type("Standard").await.unwrap();
    assert!(charge_type);

    let pump_volt = primary_proxy
        .set_water_cooler_pump_voltage(3)
        .await
        .unwrap();
    assert!(pump_volt);

    let fan_spd = primary_proxy.set_water_cooler_fan_speed(60).await.unwrap();
    assert!(fan_spd);

    let odm_profs = primary_proxy.odm_profiles_available().await.unwrap();
    assert!(odm_profs.is_empty());

    let cpu_freq = primary_proxy.get_cpu_frequency_mhz().await.unwrap();
    assert_eq!(cpu_freq, 0);

    // 2. Test Legacy Proxy (de.uniwill.uccd alias)
    let legacy_proxy = UccdLegacyProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(path)
        .unwrap()
        .build()
        .await
        .unwrap();

    let dev_name_leg = legacy_proxy.get_device_name().await.unwrap();
    assert_eq!(dev_name_leg, "ucc-rusted Laptop");

    let is_supp_leg = legacy_proxy.is_device_supported().await.unwrap();
    assert!(is_supp_leg);

    let disp_set_leg = legacy_proxy.set_display_brightness(60).await.unwrap();
    assert!(disp_set_leg);

    let charge_start_leg = legacy_proxy.set_charge_start_threshold(50).await.unwrap();
    assert!(charge_start_leg);
}

#[tokio::test]
async fn test_dbus_server_authorization_rejection() {
    let unique_id = std::process::id();
    let service_name = format!("com.uniwill.uccd.deny{unique_id}");
    let path = DBUS_PATH;

    let daemon = crate::common::PrivateDbusDaemon::spawn().await;
    let server_conn = daemon
        .builder()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let backend = Arc::new(DefaultUccdBackend::new());
    let authorizer = Arc::new(DenyAllAuthorizer);

    register_uccd_service(&server_conn, backend, authorizer)
        .await
        .unwrap();

    let client_conn = daemon.connect().await;

    let proxy = UccdProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(path)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Rejection on Control method -> returns false
    let disp = proxy.set_display_brightness(50).await.unwrap();
    assert!(!disp, "Denied Control method must return false");

    // Rejection on ManageHardware method -> returns false
    let charge = proxy.set_charge_start_threshold(50).await.unwrap();
    assert!(!charge, "Denied ManageHardware method must return false");

    // Rejection on Read JSON method -> returns default "{}"
    let prof_json = proxy.get_active_profile_json().await.unwrap();
    assert_eq!(
        prof_json, "{}",
        "Denied Read JSON method must return empty json object"
    );
}

#[tokio::test]
async fn test_dbus_introspection_contains_all_122_methods_and_7_signals() {
    let unique_id = std::process::id();
    let service_name = format!("com.uniwill.uccd.intro{unique_id}");
    let path = DBUS_PATH;

    let daemon = crate::common::PrivateDbusDaemon::spawn().await;
    let server_conn = daemon
        .builder()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let backend = Arc::new(DefaultUccdBackend::new());
    let authorizer = Arc::new(AllowAllAuthorizer);

    register_uccd_service(&server_conn, backend, authorizer)
        .await
        .unwrap();

    let client_conn = daemon.connect().await;

    let introspect_proxy = zbus::fdo::IntrospectableProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(path)
        .unwrap()
        .build()
        .await
        .unwrap();

    let xml = introspect_proxy.introspect().await.unwrap();

    // Verify com.uniwill.uccd interface exists
    assert!(
        xml.contains("interface name=\"com.uniwill.uccd\""),
        "Missing com.uniwill.uccd interface in introspection"
    );

    // Verify de.uniwill.uccd interface exists
    fn extract_interface_block<'a>(xml: &'a str, iface: &str) -> &'a str {
        let start_tag = format!("<interface name=\"{iface}\">");
        let start = xml
            .find(&start_tag)
            .unwrap_or_else(|| panic!("Missing {iface} interface in introspection XML"));
        let rest = &xml[start..];
        let end = rest
            .find("</interface>")
            .unwrap_or_else(|| panic!("Unterminated {iface} interface block in introspection XML"));
        &rest[..end + "</interface>".len()]
    }

    fn extract_tag_names(block: &str, tag: &str) -> std::collections::BTreeSet<String> {
        let needle = format!("<{tag} name=\"");
        let mut names = std::collections::BTreeSet::new();
        let mut rest = block;
        while let Some(idx) = rest.find(&needle) {
            rest = &rest[idx + needle.len()..];
            let end = rest
                .find('"')
                .unwrap_or_else(|| panic!("Unterminated {tag} name attribute"));
            names.insert(rest[..end].to_string());
            rest = &rest[end + 1..];
        }
        names
    }

    let expected_signals: std::collections::BTreeSet<String> = [
        "ProfileChanged",
        "ModeReapplyPendingChanged",
        "PowerStateChanged",
        "PowerPolicyChanged",
        "PowerDeviceStatusChanged",
        "LightbarSettingsChanged",
        "WaterCoolerStatusChanged",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    // Verify all 122 baseline methods from dbus-status.json + 8 post-baseline methods = 130 total
    let json_bytes = include_bytes!("../../../../docs/rust/execution/dbus-status.json");
    let json: serde_json::Value =
        serde_json::from_slice(json_bytes).expect("Failed to parse dbus-status.json");
    let mut expected_methods: std::collections::BTreeSet<String> = json["methods"]
        .as_array()
        .expect("methods field is not an array")
        .iter()
        .map(|m| m["name"].as_str().expect("name must be string").to_string())
        .collect();
    for extra in [
        "GetHotkeyActionsJSON",
        "GetModeButtonAction",
        "GetMuxStateJSON",
        "HasTemporaryFanCurves",
        "SetHotkeyAction",
        "SetModeButtonAction",
        "SetMuxBootMode",
        "SetWebcam",
        "GetCapabilitiesJSON",
        "ExecuteActionJSON",
        "GetActiveLeasesJSON",
        "GetDiagnosticsJSON",
        "TriggerLightbarNotification",
        "GetLightbarPowerLimitPercent",
        "SetLightbarPowerLimitPercent",
        "GetHardwareBootLightingJSON",
        "SaveHardwareBootLightingJSON",
    ] {
        expected_methods.insert(extra.to_string());
    }
    assert_eq!(
        expected_methods.len(),
        139,
        "expected exactly 139 D-Bus methods (130 legacy + 4 additive M16 + 1 notification DND + 2 lightbar power limit + 2 boot flash lighting)"
    );

    let v2_ec_methods: std::collections::BTreeSet<String> = [
        "GetEcExtendedStatusJSON",
        "GetEcDiagnosticsJSON",
        "GetCpuLoadL2JSON",
        "GetHasDiscreteGpuEc",
        "GetWinKeyLock",
        "SetWinKeyLock",
        "GetTouchpadLocked",
        "SetTouchpadLocked",
        "GetTypeCPowerPriority",
        "SetTypeCPowerPriority",
        "GetAcAutoBoot",
        "SetAcAutoBoot",
        "GetLightbarBatteryStateJSON",
        "SetLightbarBatteryStateJSON",
        "GetStorageDrainJSON",
        "SetStorageDrainJSON",
        "GetFanSwitchSpeedJSON",
        "SetFanSwitchSpeed",
        "GetTccTargetTempAmd",
        "SetTccTargetTempAmd",
        "SetTurboMode0x1A",
        "GetDGpuTuningJSON",
        "SetDGpuTuningJSON",
        "ResetDGpuTuning",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let expected_primary_methods: std::collections::BTreeSet<String> =
        expected_methods.union(&v2_ec_methods).cloned().collect();
    assert_eq!(
        expected_primary_methods.len(),
        163,
        "expected exactly 163 primary D-Bus methods (139 legacy + 21 v2 EC + 3 dGPU tuning)"
    );

    let mut actual_by_iface = std::collections::BTreeMap::new();
    for iface in ["com.uniwill.uccd", "de.uniwill.uccd"] {
        let block = extract_interface_block(&xml, iface);
        let actual_signals = extract_tag_names(block, "signal");
        assert_eq!(
            actual_signals, expected_signals,
            "{iface} introspection signals mismatch"
        );
        let actual_methods = extract_tag_names(block, "method");
        let expected = if iface == "com.uniwill.uccd" {
            &expected_primary_methods
        } else {
            &expected_methods
        };
        assert_eq!(
            actual_methods, *expected,
            "{iface} introspection methods mismatch"
        );
        actual_by_iface.insert(iface, actual_methods);
    }
    assert!(
        actual_by_iface["de.uniwill.uccd"].is_subset(&actual_by_iface["com.uniwill.uccd"]),
        "legacy (de.uniwill.uccd) must be a subset of primary (com.uniwill.uccd)"
    );
}

#[tokio::test]
async fn test_dbus_legacy_path_introspection_and_method_call() {
    assert_eq!(DBUS_PATH_ALT, "/de/uniwill/uccd");

    let unique_id = std::process::id();
    let service_name = format!("com.uniwill.uccd.legacyalt{unique_id}");

    let daemon = crate::common::PrivateDbusDaemon::spawn().await;
    let server_conn = daemon
        .builder()
        .name(service_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let backend = Arc::new(DefaultUccdBackend::new());
    let authorizer = Arc::new(AllowAllAuthorizer);
    register_uccd_service(&server_conn, backend, authorizer)
        .await
        .unwrap();

    let client_conn = daemon.connect().await;

    // Introspect the legacy object path /de/uniwill/uccd
    let introspect_proxy = zbus::fdo::IntrospectableProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(DBUS_PATH_ALT)
        .unwrap()
        .build()
        .await
        .unwrap();

    let xml = introspect_proxy.introspect().await.unwrap();
    assert!(
        xml.contains("interface name=\"com.uniwill.uccd\""),
        "Missing com.uniwill.uccd interface on legacy path {DBUS_PATH_ALT}"
    );
    assert!(
        xml.contains("interface name=\"de.uniwill.uccd\""),
        "Missing de.uniwill.uccd interface on legacy path {DBUS_PATH_ALT}"
    );
    assert!(
        xml.contains("method name=\"GetDeviceName\""),
        "Missing GetDeviceName method on legacy path {DBUS_PATH_ALT}"
    );
    assert!(
        xml.contains("signal name=\"ProfileChanged\""),
        "Missing ProfileChanged signal on legacy path {DBUS_PATH_ALT}"
    );

    // Invoke methods on /de/uniwill/uccd via legacy interface (de.uniwill.uccd)
    let legacy_proxy = UccdLegacyProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(DBUS_PATH_ALT)
        .unwrap()
        .build()
        .await
        .unwrap();

    assert_eq!(
        legacy_proxy.get_device_name().await.unwrap(),
        "ucc-rusted Laptop"
    );
    assert_eq!(legacy_proxy.get_power_state().await.unwrap(), "power_ac");
    assert!(legacy_proxy.set_display_brightness(70).await.unwrap());

    // Invoke methods on /de/uniwill/uccd via primary interface (com.uniwill.uccd)
    let primary_alt_proxy = UccdProxy::builder(&client_conn)
        .destination(service_name.as_str())
        .unwrap()
        .path(DBUS_PATH_ALT)
        .unwrap()
        .build()
        .await
        .unwrap();

    assert_eq!(
        primary_alt_proxy.get_device_name().await.unwrap(),
        "ucc-rusted Laptop"
    );
    assert!(primary_alt_proxy.is_device_supported().await.unwrap());
}
